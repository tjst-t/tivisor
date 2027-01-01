//! How the management API names the devices of the VM (5 in `docs/spec/04-devices/07-hotplug.md`).

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::pci::PciSlot;

/// One device, also after it has gone. Another one can get the same slot and the same ID later, but
/// never the same number.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceId {
    /// For example `disks/disk0`.
    pub id: String,
    /// Counts all devices of the process. The first one is 1.
    pub number: u64,
}

#[derive(Debug, Default)]
struct Names {
    devices: Vec<(PciSlot, DeviceId)>,
    /// How many there were.
    count: u64,
}

/// The names of the devices that the VM has now. All copies are the same list.
///
/// Whoever changes a device has to change this before the change is complete
/// ([`MachineHandle::save`] waits for that, and only then reads the names of what it saves).
///
/// Nobody waits for anything while they have the lock of this. All others can be held before it.
///
/// [`MachineHandle::save`]: crate::machine::MachineHandle::save
#[derive(Debug, Clone, Default)]
pub struct DeviceNames(Arc<Mutex<Names>>);

impl DeviceNames {
    fn lock(&self) -> MutexGuard<'_, Names> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The slot has this device from now on, and no other one. Returns its name with the new number.
    pub fn add(&self, slot: PciSlot, id: impl Into<String>) -> DeviceId {
        let device = self.reserve(id);
        self.add_reserved(slot, device.clone());
        device
    }

    /// Chooses the number of a device that the VM does not have yet. It is not among [`Self::all`] before
    /// [`Self::add_reserved`]. The number is not used for another one, also if this one never comes.
    pub fn reserve(&self, id: impl Into<String>) -> DeviceId {
        let mut names = self.lock();
        names.count += 1;
        DeviceId {
            id: id.into(),
            number: names.count,
        }
    }

    /// As [`Self::add`], for a device that [`Self::reserve`] has returned.
    pub fn add_reserved(&self, slot: PciSlot, device: DeviceId) {
        let mut names = self.lock();
        names.devices.retain(|(s, _)| *s != slot);
        names.devices.push((slot, device));
    }

    /// The device of this slot has gone.
    pub fn remove(&self, slot: PciSlot) {
        self.lock().devices.retain(|(s, _)| *s != slot);
    }

    /// Those of all devices, with their PCI slots.
    pub fn all(&self) -> Vec<(PciSlot, DeviceId)> {
        self.lock().devices.clone()
    }
}

/// The devices in the tests of the API are all different ones.
#[cfg(test)]
impl<T: Into<String>> From<T> for DeviceId {
    fn from(id: T) -> Self {
        Self {
            id: id.into(),
            number: 1,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_two_devices_have_the_same_number() {
        let names = DeviceNames::default();
        let slot = PciSlot::from(2);
        assert_eq!(names.add(1.into(), "rng/rng0").number, 1);
        let first = names.add(slot, "disks/disk0");
        assert_eq!((&*first.id, first.number), ("disks/disk0", 2));
        let copy = names.clone();
        copy.remove(slot);
        assert_eq!(names.all().len(), 1);
        let second = names.add(slot, "disks/disk0");
        assert_eq!(second.number, 3);
        assert_eq!(copy.all()[1], (slot, second));
        // Also without a removal, the slot has one device.
        let third = names.add(slot, "nics/nic0");
        assert_eq!(names.all()[1..], [(slot, third)]);

        // One that comes later has its number before others.
        let reserved = names.reserve("disks/disk1");
        let abandoned = copy.reserve("disks/disk2");
        assert_eq!(names.all().len(), 2);
        let next = names.add(3.into(), "disks/disk3");
        assert_eq!([reserved.number, abandoned.number, next.number], [5, 6, 7]);
        names.add_reserved(slot, reserved.clone());
        assert_eq!(names.all()[1..], [(3.into(), next), (slot, reserved)]);
    }
}
