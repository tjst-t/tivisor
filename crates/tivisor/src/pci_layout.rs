//! Makes the BARs of the PCI functions and MMCONFIG appear and disappear (S-E5, D-28).

use std::fmt;
use std::io;
use std::sync::Arc;

use crate::address_map::PCI_CONFIG;
use crate::bars::{BarId, Placement, Wanted, place};
use crate::bus::{BusEditor, ConfigChange, Device, Space};
use crate::config_space::Decoding;
use crate::pci::{Mmconfig, PciFunction, PciRoot, SLOTS};
use crate::range_map::AddressRange;

/// The host could not remove what belongs to a BAR, so it is unknown what the guest
/// reaches at the old address. The VM cannot continue (S-E5).
#[derive(Debug)]
pub(crate) struct NotDetached {
    pub(crate) bar: BarId,
    pub(crate) error: io::Error,
}

/// The PCI functions of a VM and what the guest can reach of them now.
pub(crate) struct PciLayout {
    root: Arc<PciRoot>,
    placement: Placement,
    mmconfig: bool,
    /// What each function was told last.
    bus_masters: [bool; SLOTS],
    /// BARs that the host refused since the last call of `take_failures`.
    failures: Vec<(BarId, io::Error)>,
}

impl PciLayout {
    /// Nothing is visible until the first update.
    pub(crate) fn new(root: Arc<PciRoot>) -> Self {
        Self {
            root,
            placement: Placement::default(),
            mmconfig: false,
            bus_masters: [false; SLOTS],
            failures: Vec::new(),
        }
    }

    /// Makes the VM agree with the registers of all functions. Returns how many slow
    /// operations of the host kernel this needed.
    ///
    /// If a register changes while this runs, its function asks for another update.
    pub(crate) fn update(&mut self, editor: &mut BusEditor) -> Result<u32, NotDetached> {
        let root = Arc::clone(&self.root);
        let functions: Vec<_> = root
            .functions()
            .map(|(slot, function)| (slot, function, function.decoding()))
            .collect();
        self.tell_bus_masters(&functions, false);
        let operations = self.move_bars(&functions, editor)?;
        self.tell_bus_masters(&functions, true);
        Ok(operations)
    }

    /// The BARs that the host refused since the last call.
    pub(crate) fn take_failures(&mut self) -> Vec<(BarId, io::Error)> {
        std::mem::take(&mut self.failures)
    }

    /// The BARs that the guest enabled but that cannot respond.
    pub(crate) fn hidden(&self) -> impl Iterator<Item = BarId> {
        self.placement.hidden()
    }

    /// Tells the functions whose bus master bit has changed to `enabled`.
    fn tell_bus_masters(&mut self, functions: &[Function], enabled: bool) {
        for (slot, function, decoding) in functions {
            let told = &mut self.bus_masters[usize::from(*slot)];
            if decoding.bus_master == enabled && *told != enabled {
                *told = enabled;
                function.bus_master_changed(enabled);
            }
        }
    }

    fn move_bars(
        &mut self,
        functions: &[Function],
        editor: &mut BusEditor,
    ) -> Result<u32, NotDetached> {
        let find = |id: BarId| {
            let mut functions = functions.iter();
            let found = functions.find(|(slot, ..)| *slot == id.slot);
            found.expect("a function is never removed").1
        };
        let windows = editor.map().pci_windows();
        let memory: Vec<_> = windows
            .memory_32
            .into_iter()
            .chain(windows.memory_64)
            .collect();
        let ports = [windows.ports];
        let wanted = wanted(functions, &memory, &ports);
        let mut operations = 0u32;
        loop {
            let mut next = place(&wanted, &self.placement);
            let mmconfig = self.root.mmconfig_enabled();

            let gone = self.placement.visible_only_here(&next);
            for &(id, _, range) in &gone {
                let result = find(id).detach_bar(id.bar, range);
                let count = result.map_err(|error| NotDetached { bar: id, error })?;
                operations = operations.saturating_add(count);
            }
            let mut ranges: Vec<_> = gone.iter().map(|&(_, space, r)| (space, r)).collect();
            if self.mmconfig && !mmconfig {
                ranges.push((Space::Memory, PCI_CONFIG));
            }
            if !ranges.is_empty() {
                // This waits for accesses that still use the old places. Only then can
                // the addresses be used for something else.
                editor.remove(ranges);
            }

            let mut refused = false;
            let mut moved = Vec::new();
            let mut devices = Vec::new();
            for (id, space, range) in next.visible_only_here(&self.placement) {
                let function = find(id);
                match function.attach_bar(id.bar, range) {
                    Ok(count) => {
                        operations = operations.saturating_add(count);
                        let function = Arc::clone(function);
                        let bar = id.bar;
                        devices.push((space, range, Arc::new(BarDevice { function, bar }) as _));
                        if moved.last() != Some(&id.slot) {
                            moved.push(id.slot);
                        }
                    }
                    Err(error) => {
                        refused = true;
                        next.set_failed(id);
                        self.failures.push((id, error));
                    }
                }
            }
            if mmconfig && !self.mmconfig {
                let device = Arc::new(Mmconfig(Arc::clone(&self.root)));
                devices.push((Space::Memory, PCI_CONFIG, device as _));
            }
            if !devices.is_empty() {
                editor
                    .insert(devices)
                    .expect("visible BARs do not overlap, and nothing else is in the windows");
            }
            self.placement = next;
            self.mmconfig = mmconfig;
            for slot in moved {
                find(BarId { slot, bar: 0 }).bars_attached();
            }
            // Another BAR may be able to use the place of one that was refused.
            if !refused {
                return Ok(operations);
            }
        }
    }
}

type Function<'a> = (u8, &'a Arc<dyn PciFunction>, Decoding);

/// The enabled BARs of all functions. This is the only place that knows how a function
/// is connected, so the windows of bridges belong here too.
fn wanted<'a>(
    functions: &[Function],
    memory: &'a [AddressRange],
    ports: &'a [AddressRange],
) -> Vec<Wanted<'a>> {
    let mut wanted = Vec::new();
    for (slot, _, decoding) in functions {
        for (index, bar) in (0..).zip(decoding.bars) {
            if let Some((bar, Some(address))) = bar {
                wanted.push(Wanted {
                    id: BarId {
                        slot: *slot,
                        bar: index,
                    },
                    space: bar.space(),
                    address,
                    size: bar.size,
                    windows: match bar.space() {
                        Space::Memory => memory,
                        Space::Ports => ports,
                    },
                });
            }
        }
    }
    wanted
}

/// Connects a visible BAR to its function.
struct BarDevice {
    function: Arc<dyn PciFunction>,
    bar: u8,
}

impl Device for BarDevice {
    fn read(&self, offset: u64, data: &mut [u8]) -> Option<ConfigChange> {
        self.function.bar_read(self.bar, offset, data)
    }

    fn write(&self, offset: u64, data: &[u8]) -> Option<ConfigChange> {
        self.function.bar_write(self.bar, offset, data)
    }
}

impl fmt::Debug for PciLayout {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PciLayout")
            .field("placement", &self.placement)
            .field("mmconfig", &self.mmconfig)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Mutex, MutexGuard};

    use super::*;
    use crate::address_map::AddressMap;
    use crate::bus::{Bus, DeviceBus};
    use crate::config_space::{Bar, BarKind, ConfigSpace, Identity};

    const LOW: u64 = 0xc000_0000;
    const SIZE: u64 = 0x1000;

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Call {
        Attach(u8, u64),
        Detach(u8, u64),
        Attached(u8),
        BusMaster(u8, bool),
    }
    use Call::{Attach, Attached, BusMaster, Detach};

    /// What the functions were asked to do, and what the host will refuse.
    #[derive(Default)]
    struct Host {
        calls: Vec<Call>,
        refuse_attach: Vec<u64>,
        refuse_detach: bool,
        /// Used to see which devices respond during a call.
        bus: Option<DeviceBus>,
        responding: Vec<(Call, Vec<u8>)>,
    }

    /// A function whose BAR reads as its slot.
    struct Fake {
        slot: u8,
        space: Mutex<ConfigSpace>,
        host: Arc<Mutex<Host>>,
    }

    impl Fake {
        fn record(&self, call: Call) -> MutexGuard<'_, Host> {
            let mut host = self.host.lock().unwrap();
            if let Some(bus) = &host.bus {
                let responding = [LOW, LOW + SIZE].map(|address| {
                    let mut data = [0xff];
                    let _ = bus.mmio_read(address, &mut data);
                    data[0]
                });
                host.responding.push((call.clone(), responding.to_vec()));
            }
            host.calls.push(call);
            host
        }
    }

    impl PciFunction for Fake {
        fn config_read(&self, offset: usize, data: &mut [u8]) {
            self.space.lock().unwrap().read(offset, data);
        }
        fn config_write(&self, offset: usize, data: &[u8]) -> Option<ConfigChange> {
            self.space.lock().unwrap().write(offset, data)
        }
        fn decoding(&self) -> Decoding {
            self.space.lock().unwrap().decoding()
        }
        fn bar_read(&self, _: u8, _: u64, data: &mut [u8]) -> Option<ConfigChange> {
            data.fill(self.slot);
            None
        }
        fn attach_bar(&self, _: u8, range: AddressRange) -> io::Result<u32> {
            let host = self.record(Attach(self.slot, range.start()));
            if host.refuse_attach.contains(&range.start()) {
                return Err(io::Error::from_raw_os_error(libc::ENOSPC));
            }
            Ok(3)
        }
        fn detach_bar(&self, _: u8, range: AddressRange) -> io::Result<u32> {
            let host = self.record(Detach(self.slot, range.start()));
            if host.refuse_detach {
                return Err(io::Error::from_raw_os_error(libc::EIO));
            }
            Ok(2)
        }
        fn bars_attached(&self) {
            drop(self.record(Attached(self.slot)));
        }
        fn bus_master_changed(&self, enabled: bool) {
            drop(self.record(BusMaster(self.slot, enabled)));
        }
    }

    struct Machine {
        functions: Vec<Arc<Fake>>,
        host: Arc<Mutex<Host>>,
        bus: DeviceBus,
        editor: BusEditor,
    }

    impl Machine {
        /// Two functions, in slots 1 and 2.
        fn new() -> Self {
            let host = Arc::<Mutex<Host>>::default();
            let mut root = PciRoot::new();
            let functions: Vec<_> = [1, 2]
                .map(|slot| {
                    let mut space = ConfigSpace::new(&Identity::default());
                    let kind = BarKind::Memory64 { prefetchable: true };
                    space.add_bar(0, Bar { kind, size: SIZE });
                    let function = Arc::new(Fake {
                        slot,
                        space: Mutex::new(space),
                        host: Arc::clone(&host),
                    });
                    root.add(slot, Arc::<Fake>::clone(&function)).unwrap();
                    function
                })
                .into();
            let (bus, mut editor) = DeviceBus::new(AddressMap::direct_boot(2 << 20, 46).unwrap());
            root.attach(&mut editor).unwrap();
            Self {
                functions,
                host,
                bus,
                editor,
            }
        }

        fn update(&mut self) -> Result<u32, NotDetached> {
            let mut layout = self.editor.pci.take().unwrap();
            let result = layout.update(&mut self.editor);
            self.editor.pci = Some(layout);
            result
        }

        /// Sets the command and the address of a function, and returns the calls that
        /// an update makes and the number of operations.
        fn set(&mut self, slot: u8, command: u8, address: u64) -> (Vec<Call>, u32) {
            let function = &self.functions[usize::from(slot) - 1];
            let _ = function.config_write(0x04, &[command]);
            let [low, high] = [address as u32, (address >> 32) as u32];
            let _ = function.config_write(0x10, &low.to_le_bytes());
            let _ = function.config_write(0x14, &high.to_le_bytes());
            let operations = self.update().unwrap();
            let calls = std::mem::take(&mut self.host.lock().unwrap().calls);
            (calls, operations)
        }

        fn read(&self, address: u64) -> u8 {
            let mut data = [0xff];
            assert_eq!(self.bus.mmio_read(address, &mut data), None);
            data[0]
        }

        fn failures(&mut self) -> Vec<u8> {
            let failures = self.editor.pci.as_mut().unwrap().take_failures();
            failures.iter().map(|(id, _)| id.slot).collect()
        }
    }

    const MEMORY: u8 = 0b010;

    #[test]
    fn bars_leave_before_others_arrive() {
        let mut machine = Machine::new();
        let (a, b) = (LOW, LOW + SIZE);
        assert_eq!(
            machine.set(1, MEMORY, a),
            (vec![Attach(1, a), Attached(1)], 3)
        );
        assert_eq!(
            machine.set(2, MEMORY, b),
            (vec![Attach(2, b), Attached(2)], 3)
        );
        assert_eq!(machine.set(1, MEMORY, b), (vec![Detach(1, a)], 2));
        assert_eq!((machine.read(a), machine.read(b)), (0xff, 2));

        // Moving the second BAR also makes the first appear.
        machine.host.lock().unwrap().bus = Some(machine.bus.clone());
        let calls = [
            Detach(2, b),
            Attach(1, b),
            Attach(2, a),
            Attached(1),
            Attached(2),
        ];
        assert_eq!(machine.set(2, MEMORY, a), (calls.to_vec(), 8));
        assert_eq!((machine.read(a), machine.read(b)), (2, 1));
        // The old place is free before any host resource is registered for a new one,
        // and both BARs respond before the devices look for missed notifications.
        let seen = std::mem::take(&mut machine.host.lock().unwrap().responding);
        let seen: Vec<_> = seen.iter().map(|(_, r)| &r[..]).collect();
        assert_eq!(
            seen,
            [
                &[0xff, 2][..],
                &[0xff, 0xff],
                &[0xff, 0xff],
                &[2, 1],
                &[2, 1]
            ]
        );
        assert_eq!(machine.set(2, MEMORY, a), (vec![], 0), "nothing changes");
        assert_eq!(machine.set(2, 0, a), (vec![Detach(2, a)], 2));
        assert_eq!((machine.read(a), machine.read(b)), (0xff, 1));
    }

    #[test]
    fn a_refused_bar_stays_away_and_makes_room() {
        let mut machine = Machine::new();
        machine.set(2, MEMORY, LOW + SIZE);
        machine.set(1, MEMORY, LOW + SIZE);
        // The first BAR now waits for this place. The second cannot use its new one.
        machine.host.lock().unwrap().refuse_attach = vec![LOW + SIZE];
        let (calls, _) = machine.set(2, MEMORY, LOW);
        assert_eq!(
            calls,
            [
                Detach(2, LOW + SIZE),
                Attach(1, LOW + SIZE),
                Attach(2, LOW),
                Attached(2)
            ]
        );
        assert_eq!(machine.failures(), [1]);
        assert_eq!((machine.read(LOW), machine.read(LOW + SIZE)), (2, 0xff));
        // The registers still have the address, and it is not tried again.
        assert_eq!(
            machine.functions[0].decoding().bars[0].unwrap().1,
            Some(LOW + SIZE)
        );
        assert_eq!(machine.set(1, MEMORY, LOW + SIZE), (vec![], 0));
        assert_eq!(machine.failures(), []);

        // Another BAR gets the place of one that is refused in the same update.
        let mut machine = Machine::new();
        let function = &machine.functions[1];
        for (offset, data) in [(0x04, u32::from(MEMORY)), (0x10, LOW as u32)] {
            let _ = function.config_write(offset, &data.to_le_bytes());
        }
        machine.host.lock().unwrap().refuse_attach = vec![LOW];
        let (calls, _) = machine.set(1, MEMORY, LOW);
        assert_eq!(calls, [Attach(1, LOW), Attach(2, LOW)]);
        assert_eq!(machine.failures(), [1, 2]);
        // A new address is tried.
        let next = LOW + SIZE;
        assert_eq!(
            machine.set(1, MEMORY, next).0,
            [Attach(1, next), Attached(1)]
        );
        assert_eq!(machine.read(next), 1);
    }

    #[test]
    fn a_bar_that_cannot_be_removed_is_an_error() {
        let mut machine = Machine::new();
        machine.set(1, MEMORY, LOW);
        machine.host.lock().unwrap().refuse_detach = true;
        let _ = machine.functions[0].config_write(0x04, &[0]);
        let error = machine.update().unwrap_err();
        assert_eq!((error.bar.slot, error.bar.bar), (1, 0));
        assert_eq!(error.error.raw_os_error(), Some(libc::EIO));
    }

    #[test]
    fn functions_learn_about_their_bus_master_bit() {
        const BUS_MASTER: u8 = 0b100;
        let mut machine = Machine::new();
        let on = |slot| BusMaster(slot, true);
        // A device starts to work only after its BAR responds, and stops before it goes.
        let calls = [Attach(1, LOW), Attached(1), on(1)];
        assert_eq!(machine.set(1, BUS_MASTER | MEMORY, LOW).0, calls);
        assert_eq!(machine.set(2, BUS_MASTER, 0).0, [on(2)]);
        assert_eq!(machine.set(2, BUS_MASTER, 0).0, []);
        let calls = [BusMaster(1, false), Detach(1, LOW)];
        assert_eq!(machine.set(1, 0, LOW).0, calls);
        assert_eq!(machine.set(1, BUS_MASTER, LOW).0, [on(1)]);
    }
}
