//! Interface between vCPUs and emulated devices, and the table that finds the
//! device for an address (S-M5, D-5).
//!
//! Accesses use an immutable table. A change builds a new table, publishes it, and
//! waits until nothing uses the old one. Only [`BusEditor`] can do that, and it
//! belongs to the control thread ([`crate::control`]).

use std::convert::Infallible;
use std::fmt;
use std::sync::{Arc, PoisonError, RwLock, mpsc};

use crate::address_map::AddressMap;
use crate::range_map::{AddressRange, RangeError, RangeMap};

/// A change of the VM that a device asks for but must not make itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigChange {
    /// Move the MMIO range that begins at `from` so that it begins at `to`.
    MoveMmio {
        /// Current first address.
        from: u64,
        /// New first address.
        to: u64,
    },
    /// Reset the VM.
    Reset,
    /// End the VM, because the guest turned its power off.
    PowerOff,
}

/// Receives port and MMIO accesses of the guest.
///
/// Every access is passed exactly as KVM reported it. One guest instruction can
/// cause several accesses, and their lengths are not always a power of two: an
/// access that crosses a page is split (S-V3). The guest chooses addresses and
/// lengths, so implementations must accept any of them without panicking (S-G4).
///
/// For reads, `data` is already filled with ones. Leaving it untouched gives the
/// value that S-V5 requires where no device exists.
///
/// The caller passes a returned change to the control thread and waits for it
/// before the guest continues. By then the method has returned, so none of its
/// locks are held (D-5).
pub trait Bus {
    /// Reads `data.len()` bytes from an I/O port.
    #[must_use = "the device needs this change"]
    fn port_read(&self, port: u16, data: &mut [u8]) -> Option<ConfigChange>;
    /// Writes `data` to an I/O port.
    #[must_use = "the device needs this change"]
    fn port_write(&self, port: u16, data: &[u8]) -> Option<ConfigChange>;
    /// Reads `data.len()` bytes from a guest physical address without RAM.
    #[must_use = "the device needs this change"]
    fn mmio_read(&self, address: u64, data: &mut [u8]) -> Option<ConfigChange>;
    /// Writes `data` to a guest physical address without RAM.
    #[must_use = "the device needs this change"]
    fn mmio_write(&self, address: u64, data: &[u8]) -> Option<ConfigChange>;
}

/// An emulated device, or one register range of it.
///
/// `offset` is relative to the start of the range, and the access is always
/// completely inside the range. Otherwise the rules of [`Bus`] apply.
///
/// Several vCPUs can call a device at the same time. Methods must return soon and
/// must not wait for the control thread, because changes wait for them.
pub trait Device: Send + Sync {
    /// Reads `data.len()` bytes.
    #[must_use = "the device needs this change"]
    fn read(&self, offset: u64, data: &mut [u8]) -> Option<ConfigChange>;
    /// Writes `data`.
    #[must_use = "the device needs this change"]
    fn write(&self, offset: u64, data: &[u8]) -> Option<ConfigChange>;
}

/// Why a device cannot be placed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BusError {
    /// The range is invalid or overlaps another device.
    Range(RangeError),
    /// The address map has no region for devices that contains the range.
    NotForDevices(AddressRange),
    /// No device begins at this address.
    NoDevice(u64),
}

impl From<RangeError> for BusError {
    fn from(e: RangeError) -> Self {
        Self::Range(e)
    }
}

impl fmt::Display for BusError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Range(e) => write!(f, "cannot place a device: {e}"),
            Self::NotForDevices(range) => write!(f, "{range} is not reserved for devices"),
            Self::NoDevice(address) => write!(f, "no device begins at {address:#x}"),
        }
    }
}

impl std::error::Error for BusError {}

type DeviceMap = RangeMap<Arc<dyn Device>>;

/// One version of the table.
struct Table {
    ports: DeviceMap,
    mmio: DeviceMap,
    /// Never used to send. Dropping it, which happens after the fields above are
    /// dropped, tells the editor that nothing uses this version any more.
    _in_use: mpsc::Sender<Infallible>,
}

/// The table in use. Readers hold the lock only to copy the inner `Arc`.
type Current = Arc<RwLock<Arc<Table>>>;

/// Passes accesses to the device whose range contains all of the access.
#[derive(Clone)]
pub struct DeviceBus(Current);

impl DeviceBus {
    /// Creates an empty bus and the only value that can change it.
    pub fn new(map: AddressMap) -> (Self, BusEditor) {
        let (in_use, unused) = mpsc::channel();
        let current = Arc::new(RwLock::new(Arc::new(Table {
            ports: RangeMap::new(),
            mmio: RangeMap::new(),
            _in_use: in_use,
        })));
        let editor = BusEditor {
            map,
            current: Arc::clone(&current),
            unused,
        };
        (Self(current), editor)
    }

    fn table(&self) -> Arc<Table> {
        table(&self.0)
    }
}

fn table(current: &Current) -> Arc<Table> {
    // The lock protects a single assignment, so poisoning cannot leave it half done.
    Arc::clone(&current.read().unwrap_or_else(PoisonError::into_inner))
}

/// Finds the device and the offset of an access.
fn find(devices: &DeviceMap, address: u64, len: usize) -> Option<(&dyn Device, u64)> {
    let (range, device) = devices.find(address, len as u64)?;
    Some((&**device, address - range.start()))
}

// Each method drops the table before it returns, so a vCPU that waits for a change
// does not hold back the release of the old table.
impl Bus for DeviceBus {
    fn port_read(&self, port: u16, data: &mut [u8]) -> Option<ConfigChange> {
        let table = self.table();
        let (device, offset) = find(&table.ports, port.into(), data.len())?;
        device.read(offset, data)
    }

    fn port_write(&self, port: u16, data: &[u8]) -> Option<ConfigChange> {
        let table = self.table();
        let (device, offset) = find(&table.ports, port.into(), data.len())?;
        device.write(offset, data)
    }

    fn mmio_read(&self, address: u64, data: &mut [u8]) -> Option<ConfigChange> {
        let table = self.table();
        let (device, offset) = find(&table.mmio, address, data.len())?;
        device.read(offset, data)
    }

    fn mmio_write(&self, address: u64, data: &[u8]) -> Option<ConfigChange> {
        let table = self.table();
        let (device, offset) = find(&table.mmio, address, data.len())?;
        device.write(offset, data)
    }
}

/// Changes the table of a [`DeviceBus`].
///
/// Every change is checked first and has no effect if it fails. When a method
/// returns, no access that used the previous table is still running, so the caller
/// can reuse the old range. Never call it from a [`Device`]: it would wait for itself.
pub struct BusEditor {
    map: AddressMap,
    current: Current,
    /// Disconnected once the current table is dropped.
    unused: mpsc::Receiver<Infallible>,
}

impl BusEditor {
    /// Adds a device at `len` I/O ports from `start`.
    pub fn add_ports(
        &mut self,
        start: u16,
        len: u32,
        device: Arc<dyn Device>,
    ) -> Result<(), BusError> {
        let range = AddressRange::new(start.into(), len.into())?;
        if range.end() > 1 << 16 {
            return Err(RangeError::TooHigh(range).into());
        }
        let table = table(&self.current);
        let mut ports = table.ports.clone();
        ports.insert(range, device)?;
        let mmio = table.mmio.clone();
        drop(table);
        self.publish(ports, mmio);
        Ok(())
    }

    /// Adds a device at `len` guest physical addresses from `start`.
    pub fn add_mmio(
        &mut self,
        start: u64,
        len: u64,
        device: Arc<dyn Device>,
    ) -> Result<(), BusError> {
        let range = AddressRange::new(start, len)?;
        self.edit_mmio(|map, mmio| insert_mmio(map, mmio, range, device))
    }

    /// Moves the MMIO range that begins at `from` to `to`.
    pub(crate) fn move_mmio(&mut self, from: u64, to: u64) -> Result<(), BusError> {
        self.edit_mmio(|map, mmio| {
            let (old, device) = mmio.remove(from).ok_or(BusError::NoDevice(from))?;
            insert_mmio(map, mmio, AddressRange::new(to, old.len())?, device)
        })
    }

    /// Publishes a changed copy of the MMIO table, unless `edit` fails.
    fn edit_mmio(
        &mut self,
        edit: impl FnOnce(&AddressMap, &mut DeviceMap) -> Result<(), BusError>,
    ) -> Result<(), BusError> {
        let table = table(&self.current);
        let mut mmio = table.mmio.clone();
        edit(&self.map, &mut mmio)?;
        let ports = table.ports.clone();
        drop(table);
        self.publish(ports, mmio);
        Ok(())
    }

    /// Replaces the table and waits until the old one is not used any more.
    fn publish(&mut self, ports: DeviceMap, mmio: DeviceMap) {
        let (in_use, unused) = mpsc::channel();
        let new = Arc::new(Table {
            ports,
            mmio,
            _in_use: in_use,
        });
        let old = {
            let mut current = self.current.write().unwrap_or_else(PoisonError::into_inner);
            std::mem::replace(&mut *current, new)
        };
        drop(old);
        // Nothing is ever sent, so this returns when the last user drops the table.
        let Err(mpsc::RecvError) = std::mem::replace(&mut self.unused, unused).recv();
    }
}

fn insert_mmio(
    map: &AddressMap,
    mmio: &mut DeviceMap,
    range: AddressRange,
    device: Arc<dyn Device>,
) -> Result<(), BusError> {
    if !map.accepts_device(range) {
        return Err(BusError::NotForDevices(range));
    }
    Ok(mmio.insert(range, device)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    const WINDOW: u64 = 0xc000_0000;

    /// Reads return the offset.
    struct Offset;

    impl Device for Offset {
        fn read(&self, offset: u64, data: &mut [u8]) -> Option<ConfigChange> {
            data.fill(offset as u8);
            None
        }
        fn write(&self, _: u64, _: &[u8]) -> Option<ConfigChange> {
            None
        }
    }

    fn bus() -> (DeviceBus, BusEditor) {
        DeviceBus::new(AddressMap::direct_boot(2 << 20).unwrap())
    }

    fn mmio(bus: &DeviceBus, address: u64) -> [u8; 2] {
        let mut data = [0xff; 2];
        assert_eq!(bus.mmio_read(address, &mut data), None);
        data
    }

    #[test]
    fn only_accesses_inside_one_device_reach_it() {
        let (bus, mut editor) = bus();
        editor.add_mmio(WINDOW, 0x10, Arc::new(Offset)).unwrap();
        editor.add_mmio(WINDOW + 0x10, 8, Arc::new(Offset)).unwrap();
        assert_eq!(mmio(&bus, WINDOW + 0xe), [0xe; 2]);
        assert_eq!(mmio(&bus, WINDOW + 0x10), [0; 2]);
        for address in [WINDOW - 1, WINDOW + 0xf, WINDOW + 0x17, u64::MAX] {
            assert_eq!(mmio(&bus, address), [0xff; 2], "{address:#x}");
        }

        editor.add_ports(0xfffc, 4, Arc::new(Offset)).unwrap();
        let mut data = [0xff; 2];
        assert_eq!(bus.port_read(0xfffe, &mut data), None);
        assert_eq!(data, [2; 2]);
        let mut data = [0xff; 2];
        assert_eq!(bus.port_read(0xffff, &mut data), None);
        assert_eq!(data, [0xff; 2]);
    }

    #[test]
    fn failed_changes_have_no_effect() {
        let (bus, mut editor) = bus();
        editor.add_mmio(WINDOW, 0x1000, Arc::new(Offset)).unwrap();
        editor
            .add_mmio(WINDOW + 0x1000, 0x1000, Arc::new(Offset))
            .unwrap();

        let mut fails = |to| editor.move_mmio(WINDOW, to).unwrap_err();
        assert!(matches!(
            fails(WINDOW + 0x800),
            BusError::Range(RangeError::Overlap { .. })
        ));
        assert!(matches!(
            fails(u64::MAX - 1),
            BusError::Range(RangeError::Invalid { .. })
        ));
        for to in [0x1000, 0xdfff_f800, 0xfee0_0000, 0xfef0_0000] {
            assert!(matches!(fails(to), BusError::NotForDevices(_)), "{to:#x}");
        }
        assert_eq!(editor.move_mmio(5, WINDOW), Err(BusError::NoDevice(5)));
        assert!(editor.add_ports(0xffff, 2, Arc::new(Offset)).is_err());

        assert_eq!(mmio(&bus, WINDOW + 4), [4; 2]);
        assert_eq!(mmio(&bus, WINDOW + 0x1004), [4; 2]);
    }

    #[test]
    fn a_range_can_move_over_its_old_place() {
        let (bus, mut editor) = bus();
        editor.add_mmio(WINDOW, 0x1000, Arc::new(Offset)).unwrap();
        editor.move_mmio(WINDOW, WINDOW + 0x800).unwrap();
        assert_eq!(mmio(&bus, WINDOW), [0xff; 2]);
        assert_eq!(mmio(&bus, WINDOW + 0x1001), [1; 2]);
        // The old range is free again.
        editor.add_mmio(WINDOW, 0x800, Arc::new(Offset)).unwrap();
    }
}
