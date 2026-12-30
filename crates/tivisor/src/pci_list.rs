//! What is on the PCI buses of a VM (D-29), in versions that never change.
//!
//! The devices behind a root port can be replaced while the VM runs. vCPUs read the list for each access
//! to the configuration space, and other threads look at the devices, so all of them get a version that
//! stays as it is. The control thread replaces it and learns later when nobody uses the old one any more.
//! It never waits for that, because a thread that looks at a device can take long.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};

use crate::bars::{BarId, Requirements};
use crate::config_space::{BridgeWindows, Decoding};
use crate::host_work::Wake;
use crate::pci::{PciFunction, PciSlot, SLOTS};
use crate::root_port::RootPort;

/// A function, and what the bus knows about it.
#[derive(Clone)]
pub(crate) struct Function {
    pub(crate) function: Arc<dyn PciFunction>,
    /// How many of its stops as a bus master ([`Decoding::bus_master_stops`], with those of the
    /// port) are complete: their I/O has finished. All versions of the list share it.
    finished_stops: Arc<AtomicU64>,
}

impl Function {
    pub(crate) fn new(function: Arc<dyn PciFunction>) -> Self {
        Self {
            function,
            finished_stops: Arc::new(AtomicU64::new(0)),
        }
    }
}

/// What is in a slot of bus 0.
#[derive(Clone)]
pub(crate) struct Slot {
    /// Function 0. No device on bus 0 has more functions.
    pub(crate) first: Function,
    /// If that is a root port, what is behind it.
    pub(crate) port: Option<Behind>,
}

#[derive(Clone)]
pub(crate) struct Behind {
    pub(crate) port: Arc<RootPort>,
    /// The functions of the only device on the bus. They are numbered without gaps. Only a port for
    /// hotplug can have none.
    pub(crate) functions: Vec<Function>,
}

pub(crate) type Slots = [Option<Slot>; SLOTS];

/// A function with what its registers say, and those of the port before it.
pub(crate) struct Decoded<'a> {
    pub(crate) slot: PciSlot,
    pub(crate) function: &'a Arc<dyn PciFunction>,
    /// The function is a bus master only if its port is one too (S-E7), so the stops of both count.
    pub(crate) decoding: Decoding,
    /// What the port before the function passes on. `None` on bus 0.
    pub(crate) behind: Option<BridgeWindows>,
    finished_stops: &'a AtomicU64,
}

impl Slot {
    fn functions(&self, device: u8) -> impl Iterator<Item = (PciSlot, &Function)> {
        let behind = self.port.iter().flat_map(|port| &port.functions);
        let behind = (0..).zip(behind);
        let behind = behind.map(move |(number, f)| (PciSlot::behind_port(device, number), f));
        std::iter::once((PciSlot::on_bus_0(device), &self.first)).chain(behind)
    }

    /// All functions, with what their registers say now.
    fn decoded(&self, device: u8) -> impl Iterator<Item = Decoded<'_>> {
        let port = self.first.function.decoding();
        self.functions(device).map(move |(slot, function)| {
            let (decoding, behind) = if slot.function().is_none() {
                (port, None)
            } else {
                let own = function.function.decoding();
                let decoding = Decoding {
                    bus_master: own.bus_master && port.bus_master,
                    // Whenever `bus_master` becomes false, this grows. If it grows more often,
                    // `bus_master` was false already.
                    bus_master_stops: own.bus_master_stops + port.bus_master_stops,
                    ..own
                };
                (decoding, port.windows)
            };
            Decoded {
                slot,
                function: &function.function,
                decoding,
                behind,
                finished_stops: &function.finished_stops,
            }
        })
    }
}

/// Who learns that an old list has no user any more. It is set once, and all versions share it.
pub(crate) type ControlOfLists = Arc<OnceLock<Weak<dyn Wake>>>;

/// One version of what is on the buses.
pub(crate) struct List {
    slots: Slots,
    /// The functions in all slots, in the order of these. Each save and each change of a register
    /// needs this several times.
    functions: Vec<(PciSlot, Arc<dyn PciFunction>)>,
    /// The last field, so that the references above are gone when it is dropped.
    in_use: InUse,
}

struct InUse {
    is_gone: Arc<AtomicBool>,
    control: ControlOfLists,
}

impl Drop for InUse {
    fn drop(&mut self) {
        self.is_gone.store(true, Ordering::Release);
        // Without a control thread nobody waits.
        if let Some(control) = self.control.get().and_then(Weak::upgrade) {
            control.wake();
        }
    }
}

/// Knows whether somebody still uses a list that was replaced.
#[derive(Debug, Clone)]
pub(crate) struct OldList(Arc<AtomicBool>);

impl OldList {
    pub(crate) fn is_gone(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

impl List {
    pub(crate) fn new(slots: Slots, control: &ControlOfLists) -> Arc<Self> {
        let functions = occupied(&slots).flat_map(|(device, slot)| slot.functions(device));
        let functions = functions.map(|(slot, f)| (slot, Arc::clone(&f.function)));
        Arc::new(Self {
            functions: functions.collect(),
            slots,
            in_use: InUse {
                is_gone: Arc::default(),
                control: Arc::clone(control),
            },
        })
    }

    pub(crate) fn watch(&self) -> OldList {
        OldList(Arc::clone(&self.in_use.is_gone))
    }

    pub(crate) fn slots(&self) -> &Slots {
        &self.slots
    }

    pub(crate) fn occupied(&self) -> impl Iterator<Item = (u8, &Slot)> {
        occupied(&self.slots)
    }

    /// All functions with their slots, in the order of these.
    pub(crate) fn functions(&self) -> impl Iterator<Item = (PciSlot, &Arc<dyn PciFunction>)> {
        let functions = self.functions.iter();
        functions.map(|(slot, function)| (*slot, function))
    }

    /// As [`Self::functions`], with what the registers say now.
    pub(crate) fn decoded(&self) -> impl Iterator<Item = Decoded<'_>> {
        self.occupied()
            .flat_map(|(device, slot)| slot.decoded(device))
    }

    /// What needs addresses: the BARs of all functions, and the ports for hotplug.
    pub(crate) fn requirements(&self) -> Requirements {
        let mut bars = Vec::new();
        for (slot, function) in self.functions() {
            for (index, bar) in (0..).zip(function.decoding().bars) {
                bars.extend(bar.map(|(bar, _)| (BarId { slot, bar: index }, bar)));
            }
        }
        let is_for_hotplug =
            |slot: &Slot| slot.port.as_ref().is_some_and(|b| b.port.is_for_hotplug());
        let ports = self.occupied().filter(|(_, slot)| is_for_hotplug(slot));
        Requirements {
            bars,
            hotplug_ports: ports.map(|(device, _)| device).collect(),
        }
    }

    /// Notes that the I/O from before this stop of the bus master, and from before all earlier
    /// ones, has finished.
    pub(crate) fn finish_stops(&self, slot: PciSlot, count: u64) {
        let content = self.slots[usize::from(slot.device())].as_ref();
        let mut functions = content
            .into_iter()
            .flat_map(|content| content.functions(slot.device()));
        if let Some((_, function)) = functions.find(|(s, _)| *s == slot) {
            function.finished_stops.store(count, Ordering::Release);
        }
    }

    /// Whether I/O can still be in flight from before the last stop of this bus master. For a root
    /// port, that is the one of all functions behind it.
    pub(crate) fn has_unfinished_stop(&self, slot: PciSlot) -> bool {
        let content = self.slots[usize::from(slot.device())].as_ref();
        let mut stopped = content.into_iter().flat_map(|c| c.decoded(slot.device()));
        stopped.any(|f| {
            let finished = f.finished_stops.load(Ordering::Acquire);
            slot.includes(f.slot) && finished < f.decoding.bus_master_stops
        })
    }

    /// Finds the slot, the function and the register for an offset in MMCONFIG. Nothing
    /// is found where no function exists and for accesses that are not allowed.
    ///
    /// The number of a bus behind a root port is what the guest has written to the port. If it has
    /// given the same number to several, the first port gets the access.
    pub(crate) fn find(&self, offset: u64, len: usize) -> Option<Found<'_>> {
        let register = (offset & 0xfff) as usize;
        if !matches!(len, 1 | 2 | 4) || register % 4 + len > 4 {
            return None;
        }
        let number = (offset >> 12 & 0b111) as u8;
        let device = (offset >> 15 & 0b1_1111) as u8;
        let bus = u8::try_from(offset >> 20).ok()?;
        if bus == 0 {
            let content = self.slots[usize::from(device)].as_ref()?;
            return (number == 0).then_some(Found {
                slot: PciSlot::on_bus_0(device),
                function: &*content.first.function,
                register,
                has_more_functions: false,
            });
        }
        let mut ports = self.occupied().filter_map(|(slot, content)| {
            let behind = content.port.as_ref()?;
            behind.port.leads_to_bus(bus).then_some((slot, behind))
        });
        let (port, Behind { functions, .. }) = ports.next()?;
        // The link has only one device at its other end.
        if device != 0 {
            return None;
        }
        Some(Found {
            slot: PciSlot::behind_port(port, number),
            function: &*functions.get(usize::from(number))?.function,
            register,
            has_more_functions: functions.len() > 1,
        })
    }
}

fn occupied(slots: &Slots) -> impl Iterator<Item = (u8, &Slot)> {
    let slots = (0..).zip(slots);
    slots.filter_map(|(device, slot)| Some((device, slot.as_ref()?)))
}

/// The function that an access to the configuration space reaches.
pub(crate) struct Found<'a> {
    pub(crate) slot: PciSlot,
    pub(crate) function: &'a dyn PciFunction,
    pub(crate) register: usize,
    /// Its device has more functions than this one.
    pub(crate) has_more_functions: bool,
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::root_port::RootPort;

    /// Whoever learns that nobody uses a list any more must find that its devices are free.
    #[test]
    fn the_devices_are_gone_before_the_list_is() {
        struct Watcher {
            port: Weak<RootPort>,
            list: OnceLock<OldList>,
            seen: Mutex<Vec<(bool, bool)>>,
        }
        impl Wake for Watcher {
            fn wake(&self) {
                let is_gone = self.list.get().unwrap().is_gone();
                let has_device = self.port.strong_count() > 0;
                self.seen.lock().unwrap().push((is_gone, has_device));
            }
        }
        let port = Arc::new(RootPort::new(1));
        let watcher = Arc::new(Watcher {
            port: Arc::downgrade(&port),
            list: OnceLock::new(),
            seen: Mutex::default(),
        });
        let control = ControlOfLists::default();
        let weak = Arc::<Watcher>::downgrade(&watcher);
        assert!(control.set(weak).is_ok());
        let mut slots: Slots = std::array::from_fn(|_| None);
        slots[1] = Some(Slot {
            first: Function::new(port),
            port: None,
        });
        let list = List::new(slots, &control);
        watcher.list.set(list.watch()).unwrap();
        let user = Arc::clone(&list);
        drop(list);
        assert!(!watcher.list.get().unwrap().is_gone());
        assert_eq!(*watcher.seen.lock().unwrap(), []);
        drop(user);
        assert_eq!(*watcher.seen.lock().unwrap(), [(true, false)]);
    }
}
