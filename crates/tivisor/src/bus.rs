//! Interface between vCPUs and emulated devices, and the table that finds the
//! device for an address (S-M5, D-5).
//!
//! Accesses use an immutable table. A change builds a new table, publishes it, and
//! waits until nothing uses the old one. Only [`BusEditor`] can do that, and it
//! belongs to the control thread ([`crate::control`]).
//!
//! A device that blocks a vCPU also blocks this wait. It ends without a result when the
//! vCPUs were asked to end and had enough time for it.

use std::convert::Infallible;
use std::fmt;
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, PoisonError, RwLock, Weak, mpsc};
use std::time::Instant;

use crate::address_map::AddressMap;
use crate::ending::Ending;
use crate::pci::PciSlot;
use crate::pci_layout::PciLayout;
use crate::power::PowerManagement;
use crate::range_map::{AddressRange, RangeError, RangeMap};
use crate::stop::REPEAT;
use crate::uefi_variables::VariableDevice;

/// A change of the VM that a device asks for but must not make itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigChange {
    /// Place the BARs and MMCONFIG again, because registers that decide about them or
    /// about a bus master have changed (S-E4). The control thread reads the registers
    /// itself.
    ///
    /// This contains the slot of the function that asks. The function does not know it,
    /// so it uses `None`, and [`crate::pci`] fills it in. The vCPU then waits until this
    /// function has finished the I/O that it must finish first (S-E7). With `None` it
    /// would wait for the I/O of all functions.
    UpdatePci(Option<PciSlot>),
    /// Reset the VM.
    Reset,
    /// End the VM, because the guest turned its power off.
    PowerOff,
    /// Change nothing, but tell the operator that the guest asked for a sleep type that is
    /// not offered (S-A5). A vCPU must not write messages itself, because it would stop
    /// when nobody reads them. A device asks for this only once, because the answer takes time
    /// and the operator is told only once.
    IgnoredSleep(u8),
    /// Take the devices behind some root ports away, because the guest gives them back (S-H3). The vCPU
    /// waits until nobody can find them any more, but not for their I/O.
    Eject {
        /// The slots of the ports, one bit for each.
        slots: u32,
        /// How many devices had come when the guest wrote this. Later ones stay.
        seen: u64,
    },
    /// Change nothing, but look for BARs that could not respond if the guest enabled them, and
    /// tell the operator about them (S-F4). The firmware has just finished giving addresses to all
    /// BARs. The vCPU waits, so that the registers are still those of the firmware.
    CheckBars,
    /// Change nothing, but wait for the reply of the process that keeps the UEFI variables, and give it
    /// to the guest. The vCPU does this itself, so the control thread does not wait for that process.
    /// Only the device for the variables asks for this.
    WaitForVariables,
}

impl ConfigChange {
    /// Adds which function asks for the change.
    pub(crate) fn asked_by(self, slot: PciSlot) -> Self {
        match self {
            Self::UpdatePci(_) => Self::UpdatePci(Some(slot)),
            Self::Reset
            | Self::PowerOff
            | Self::Eject { .. }
            | Self::IgnoredSleep(_)
            | Self::CheckBars
            | Self::WaitForVariables => self,
        }
    }
}

/// The two kinds of addresses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Space {
    Memory,
    Ports,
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
/// must not wait for the control thread, because changes wait for them. While a method
/// blocks, no device can move, and the VM ends only after a time limit. If it also holds a
/// lock that another method of the same device needs, the control thread can wait for that
/// lock without any limit. Dropping a device must not take long either, for the same reason:
/// the last reference can belong to the thread that ends the VM.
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
    /// The address map does not intend the range for this use.
    NotForDevices(AddressRange),
    /// The VM ends, but an access from before the change has not ended in time.
    StillInUse,
}

/// The VM ends, but an access that uses an old table has not ended in time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StillInUse;

impl From<StillInUse> for BusError {
    fn from(_: StillInUse) -> Self {
        Self::StillInUse
    }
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
            Self::StillInUse => write!(f, "an access to a device has not ended in time"),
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
            ending: Arc::new(Ending::new()),
            pci: None,
            variables: None,
            power: Weak::new(),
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
/// Every change is checked first and has no effect if that fails. When a method
/// returns, no access that used the previous table is still running, so the caller
/// can reuse the old range. Never call it from a [`Device`]: it would wait for itself.
///
/// The exception is `StillInUse`, which is only possible while the VM ends. The change is
/// then visible to new accesses, but an older one still uses the previous table, which
/// keeps its devices alive. The caller must not change anything any more.
pub struct BusEditor {
    map: AddressMap,
    current: Current,
    /// Disconnected once the current table is dropped.
    unused: mpsc::Receiver<Infallible>,
    /// Limits how long a change waits.
    pub(crate) ending: Arc<Ending>,
    /// The PCI functions, whose BARs come and go.
    pub(crate) pci: Option<PciLayout>,
    /// The device for the UEFI variables, if the VM has one.
    pub(crate) variables: Option<Arc<VariableDevice>>,
    /// The power management, after it was attached.
    pub(crate) power: Weak<PowerManagement>,
}

/// A range and what belongs there.
pub(crate) type Placed = (Space, AddressRange, Arc<dyn Device>);

impl BusEditor {
    /// Adds a device at `len` I/O ports from `start`. It stays there.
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
        if !self.map.accepts_fixed_ports(range) {
            return Err(BusError::NotForDevices(range));
        }
        self.insert([(Space::Ports, range, device)])
    }

    /// Adds a device at `len` guest physical addresses from `start`. It stays there.
    pub fn add_mmio(
        &mut self,
        start: u64,
        len: u64,
        device: Arc<dyn Device>,
    ) -> Result<(), BusError> {
        let range = AddressRange::new(start, len)?;
        if !self.map.accepts_fixed_device(range) {
            return Err(BusError::NotForDevices(range));
        }
        self.insert([(Space::Memory, range, device)])
    }

    pub(crate) fn map(&self) -> &AddressMap {
        &self.map
    }

    /// Adds devices at ranges that the caller has checked with the address map.
    pub(crate) fn insert(
        &mut self,
        devices: impl IntoIterator<Item = Placed>,
    ) -> Result<(), BusError> {
        let [mut mmio, mut ports] = self.copy();
        for (space, range, device) in devices {
            let table = match space {
                Space::Memory => &mut mmio,
                Space::Ports => &mut ports,
            };
            table.insert(range, device)?;
        }
        self.publish(ports, mmio)?;
        Ok(())
    }

    /// Removes the devices at these ranges.
    pub(crate) fn remove(
        &mut self,
        ranges: impl IntoIterator<Item = (Space, AddressRange)>,
    ) -> Result<(), StillInUse> {
        let [mut mmio, mut ports] = self.copy();
        for (space, range) in ranges {
            let table = match space {
                Space::Memory => &mut mmio,
                Space::Ports => &mut ports,
            };
            table.remove(range.start());
        }
        self.publish(ports, mmio)
    }

    /// Copies of the tables for memory and for ports.
    fn copy(&self) -> [DeviceMap; 2] {
        let table = table(&self.current);
        [table.mmio.clone(), table.ports.clone()]
    }

    /// Replaces the table and waits until the old one is not used any more. After an error
    /// it still is.
    fn publish(&mut self, ports: DeviceMap, mmio: DeviceMap) -> Result<(), StillInUse> {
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
        let old = std::mem::replace(&mut self.unused, unused);
        loop {
            // Nothing tells this thread when the end begins, so it looks from time to time.
            let next = self.ending.next_time();
            let wait = next.map_or(REPEAT, |t| t.saturating_duration_since(Instant::now()));
            // Nothing is ever sent. The last user of the table disconnects the channel.
            match old.recv_timeout(wait) {
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
                Err(RecvTimeoutError::Timeout) => {}
            }
            if self.ending.repeat(Instant::now()) {
                return Err(StillInUse);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::thread;
    use std::time::Duration;

    use super::*;
    use crate::ending::END_TIMEOUT;

    /// The region for the TPM, which has 6 pages.
    const TPM: u64 = 0xfed4_0000;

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
        DeviceBus::new(AddressMap::direct_boot(2 << 20, 46).unwrap())
    }

    fn mmio(bus: &DeviceBus, address: u64) -> [u8; 2] {
        let mut data = [0xff; 2];
        assert_eq!(bus.mmio_read(address, &mut data), None);
        data
    }

    #[test]
    fn only_accesses_inside_one_device_reach_it() {
        let (bus, mut editor) = bus();
        editor.add_mmio(TPM, 0x10, Arc::new(Offset)).unwrap();
        editor.add_mmio(TPM + 0x10, 8, Arc::new(Offset)).unwrap();
        assert_eq!(mmio(&bus, TPM + 0xe), [0xe; 2]);
        assert_eq!(mmio(&bus, TPM + 0x10), [0; 2]);
        for address in [TPM - 1, TPM + 0xf, TPM + 0x17, u64::MAX] {
            assert_eq!(mmio(&bus, address), [0xff; 2], "{address:#x}");
        }

        editor.add_ports(0xffc, 4, Arc::new(Offset)).unwrap();
        let mut data = [0xff; 2];
        assert_eq!(bus.port_read(0xffe, &mut data), None);
        assert_eq!(data, [2; 2]);
        let mut data = [0xff; 2];
        assert_eq!(bus.port_read(0xfff, &mut data), None);
        assert_eq!(data, [0xff; 2]);
    }

    #[test]
    fn failed_changes_have_no_effect() {
        let (bus, mut editor) = bus();
        editor.add_mmio(TPM, 0x1000, Arc::new(Offset)).unwrap();
        let mut fails = |start, len| {
            let error = editor.add_mmio(start, len, Arc::new(Offset));
            error.unwrap_err()
        };
        assert!(matches!(
            fails(TPM + 0x800, 0x1000),
            BusError::Range(RangeError::Overlap { .. })
        ));
        assert!(matches!(
            fails(u64::MAX - 1, 0x1000),
            BusError::Range(RangeError::Invalid { .. })
        ));
        // RAM, the window for BARs, MMCONFIG, and the addresses of the LAPIC and of KVM.
        for start in [0x1000, 0xc000_0000, 0xe000_0000, 0xfee0_0000, 0xfef0_0000] {
            assert!(
                matches!(fails(start, 0x1000), BusError::NotForDevices(_)),
                "{start:#x}"
            );
        }
        // The first is outside the address space, and the others are for BARs.
        for (start, len) in [(0xffff, 2), (0xffff, 1), (0xfff, 2)] {
            assert!(editor.add_ports(start, len, Arc::new(Offset)).is_err());
        }

        // The second of these overlaps the device, so the first is not added either.
        let range = |start| AddressRange::new(start, 0x1000).unwrap();
        let device = |start| (Space::Memory, range(start), Arc::new(Offset) as _);
        assert!(editor.insert([device(TPM + 0x1000), device(TPM)]).is_err());
        assert_eq!(mmio(&bus, TPM + 0x1004), [0xff; 2]);
        assert_eq!(mmio(&bus, TPM + 4), [4; 2]);
    }

    /// Adding a device publishes a new table too, and when that returns, the caller can
    /// rely on it that nobody uses the old one.
    #[test]
    fn every_change_waits_for_accesses_that_use_the_old_table() {
        /// Reads do not return until the test allows it.
        struct Slow(mpsc::Sender<()>, Mutex<mpsc::Receiver<()>>);
        impl Device for Slow {
            fn read(&self, _: u64, _: &mut [u8]) -> Option<ConfigChange> {
                self.0.send(()).unwrap();
                self.1.lock().unwrap().recv().unwrap();
                None
            }
            fn write(&self, _: u64, _: &[u8]) -> Option<ConfigChange> {
                None
            }
        }
        const TIMEOUT: Duration = Duration::from_secs(20);

        let (bus, mut editor) = bus();
        let (entered, is_reading) = mpsc::channel();
        let (leave, wait) = mpsc::channel();
        let slow = Slow(entered, Mutex::new(wait));
        editor.add_mmio(TPM, 0x1000, Arc::new(slow)).unwrap();
        let new = AddressRange::new(TPM + 0x1000, 0x1000).unwrap();
        let changes: [fn(&mut BusEditor, AddressRange); 2] = [
            |editor, range| {
                let device = (Space::Memory, range, Arc::new(Offset) as _);
                editor.insert([device]).unwrap();
            },
            |editor, range| editor.remove([(Space::Memory, range)]).unwrap(),
        ];
        for change in changes {
            let reader = bus.clone();
            thread::spawn(move || mmio(&reader, TPM));
            is_reading.recv_timeout(TIMEOUT).unwrap();
            let (sender, changed) = mpsc::channel();
            thread::spawn(move || {
                change(&mut editor, new);
                sender.send(editor).unwrap();
            });
            let result = changed.recv_timeout(Duration::from_millis(200));
            assert!(result.is_err(), "the access has not ended");
            leave.send(()).unwrap();
            editor = changed.recv_timeout(TIMEOUT).unwrap();
        }
    }

    /// The old table must not be freed while something uses it, also if nobody waits any more.
    #[test]
    fn a_change_gives_up_when_the_vm_ends() {
        // The time limit is 0 here, so a longer one is an error, and so is none.
        const LIMIT: Duration = Duration::from_secs(15);
        const { assert!(LIMIT.as_secs() * 2 <= END_TIMEOUT.as_secs()) };
        let (sender, finished) = mpsc::channel();
        thread::spawn(move || {
            gives_up();
            sender.send(())
        });
        finished.recv_timeout(LIMIT).expect("the test ends");
    }

    fn gives_up() {
        let (bus, mut editor) = bus();
        editor.ending.set_timeout_for_test(Duration::ZERO);
        let device = Arc::new(Offset);
        let range = AddressRange::new(TPM, 0x1000).unwrap();
        editor
            .add_mmio(TPM, 0x1000, Arc::clone(&device) as _)
            .unwrap();
        editor.ending.begin();
        let access = bus.table();
        assert_eq!(editor.remove([(Space::Memory, range)]), Err(StillInUse));
        assert_eq!(mmio(&bus, TPM), [0xff; 2]);
        assert_eq!(Arc::strong_count(&device), 2);
        let (_, offset) = find(&access.mmio, TPM + 1, 1).unwrap();
        assert_eq!(offset, 1);
        drop(access);
        assert_eq!(Arc::strong_count(&device), 1);

        // Without such an access, the end does not matter.
        let (bus, mut editor) = super::tests::bus();
        editor.ending.set_timeout_for_test(Duration::ZERO);
        editor.ending.begin();
        editor.add_mmio(TPM, 0x1000, device).unwrap();
        assert_eq!(mmio(&bus, TPM + 1), [1; 2]);
        let access = bus.table();
        let error = editor.add_mmio(TPM + 0x1000, 0x1000, Arc::new(Offset));
        assert_eq!(error, Err(BusError::StillInUse));
        drop(access);
    }

    #[test]
    fn a_range_can_be_used_again() {
        let (bus, mut editor) = bus();
        editor.add_mmio(TPM, 0x1000, Arc::new(Offset)).unwrap();
        let old = AddressRange::new(TPM, 0x1000).unwrap();
        editor.remove([(Space::Memory, old)]).unwrap();
        assert_eq!(mmio(&bus, TPM), [0xff; 2]);
        editor
            .add_mmio(TPM + 0x800, 0x1000, Arc::new(Offset))
            .unwrap();
        assert_eq!(mmio(&bus, TPM + 0x801), [1; 2]);
    }
}
