//! The VM Generation ID tells the guest that it continues from an earlier state, or that
//! there can be copies of it (S-A7, S-L6).
//!
//! The guest then replaces what must be unique, such as the seed of its random numbers. The
//! interface is described in UAPI.14 "VMGenID" and in "Virtual Machine Generation ID" of
//! Microsoft: 16 bytes in memory, whose address the ACPI tables tell, and a notification.
//!
//! Whoever creates or restores a VM decides whether the value changes.

use std::fmt;

use crate::power::{GeneralEvent, PowerManagement};
use crate::vm::{Vm, VmError};

/// Where the value is in guest RAM.
///
/// Nothing else is in this page, which is just below the ACPI tables. Memory maps report it
/// as reserved. The guest searches this area for option ROMs, which begin at multiples of
/// 2 KiB, so the value, which is random, has another place.
pub(crate) const ADDRESS: u64 = 0xd_f010;
const _: () = assert!(ADDRESS.is_multiple_of(8));

/// The number of the notification that the value has changed.
pub(crate) const CHANGED: u8 = 0x80;

/// The value of a VM Generation ID. Only whether it is the same as before has a meaning.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct GenerationId([u8; 16]);

impl GenerationId {
    /// Uses these bytes, in the order in which the guest sees them.
    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    /// The bytes in the order in which the guest sees them.
    pub const fn to_bytes(self) -> [u8; 16] {
        self.0
    }
}

impl fmt::Display for GenerationId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}

impl fmt::Debug for GenerationId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "GenerationId({self})")
    }
}

/// Writes the value without telling the guest.
///
/// This is for the time before the vCPUs run: when a VM starts or is reset, and when it is
/// restored. A restored VM then needs [`notify`] after its devices have their state (S-L6).
///
/// The guest only looks for the value if [`LinuxBoot::generation_id`] was given.
///
/// [`LinuxBoot::generation_id`]: crate::linux::LinuxBoot::generation_id
pub fn set(vm: &Vm, id: GenerationId) -> Result<(), VmError> {
    vm.write_ram(ADDRESS, &id.to_bytes())
}

/// Tells the guest to look at the value again. If it is the same as before, the guest does
/// nothing.
pub fn notify(power: &PowerManagement) {
    power.raise(GeneralEvent::GenerationId);
}

/// Writes a new value and tells the guest.
///
/// The vCPUs can run. A guest that looks at the value at this moment can see parts of both
/// values, but it looks again after the notification.
///
/// If this happens again before the guest has noticed, the guest may see only the last value.
pub fn change(vm: &Vm, power: &PowerManagement, id: GenerationId) -> Result<(), VmError> {
    set(vm, id)?;
    notify(power);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acpi;
    use crate::address_map::{AddressMap, PAGE_SIZE, RegionKind};
    use crate::bus::DeviceBus;
    use crate::host::Host;
    use crate::topology::Topology;
    use crate::vm::VmBuilder;

    #[test]
    fn the_value_has_a_reserved_page_for_itself() {
        let map = AddressMap::direct_boot(2 << 20, 46).unwrap();
        let page = ADDRESS - ADDRESS % PAGE_SIZE;
        let region = map.regions().find(|r| r.range.contains(page, PAGE_SIZE));
        assert_eq!(region.unwrap().kind, RegionKind::LegacyRam);
        assert!(page + PAGE_SIZE <= acpi::START);
        assert!(ADDRESS + 16 <= page + PAGE_SIZE);
    }

    #[test]
    fn only_a_change_tells_the_guest() {
        let host = Host::open().unwrap();
        let map = AddressMap::direct_boot(2 << 20, host.guest_address_bits().unwrap()).unwrap();
        let vm = VmBuilder::new(&host, &map, Topology::one_package(1));
        let vm = vm.unwrap().build();
        let (_bus, mut editor) = DeviceBus::new(map);
        let power = PowerManagement::attach(vm.interrupts(), &mut editor).unwrap();
        let bytes: [u8; 16] = std::array::from_fn(|i| i as u8 + 1);
        let first = GenerationId::from_bytes(bytes);
        assert_eq!(first.to_string(), "0102030405060708090a0b0c0d0e0f10");
        let value = || {
            // With what is around it.
            let mut data = [0xff; 32];
            vm.read_ram(ADDRESS - 8, &mut data).unwrap();
            assert_eq!((&data[..8], &data[24..]), (&[0; 8][..], &[0; 8][..]));
            data[8..24].to_vec()
        };
        set(&vm, first).unwrap();
        assert_eq!(value(), bytes);
        assert_eq!(power.state().general.status, 0);
        let second = GenerationId::from_bytes([0xab; 16]);
        change(&vm, &power, second).unwrap();
        assert_eq!(value(), second.to_bytes());
        assert_eq!(power.state().general.status, 1);
    }
}
