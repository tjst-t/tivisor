//! The LPC bridge of the Q35 family, where firmware looks for the power management
//! registers (S-F2).
//!
//! It is only a configuration space, whose registers come from the data sheet of the Intel I/O
//! Controller Hub 9, chapter 13.1. The devices that are behind it on a real machine are at
//! fixed ports here and do not depend on it.

use std::sync::Mutex;

use crate::config_space::{ConfigSpace, Identity};
use crate::power::{PM1_EVENT, SCI_INPUT};

/// The place of the bridge on bus 0. Firmware does not look for it elsewhere.
pub(crate) const SLOT: u8 = 0x1f;

/// Port of the power management registers.
const PMBASE: usize = 0x40;
/// Bit of [`PMBASE`]: the address is that of a port. It is always set.
const PORTS: u32 = 1 << 0;

/// Whether the power management registers respond, and the interrupt input of the SCI.
const ACPI_CNTL: usize = 0x44;
const ACPI_ENABLE: u8 = 1 << 7;
/// The value 0 of the lowest three bits stands for this input.
const _: () = assert!(SCI_INPUT == 9);

/// To which interrupts of the PIC the pins A to D and E to H go.
const PIRQ: [usize; 2] = [0x60, 0x68];
/// To none.
const NOT_ROUTED: u8 = 1 << 7;

/// Creates the bridge as it is after a reset.
///
/// The power management registers never move and always respond, and machines that start from
/// UEFI have no PIC. So the registers that say this are read-only. The one for the address of the
/// chipset registers (RCBA, 0xF0) is too. Its value of 0 says that they do not respond. Firmware
/// writes to all of them, which has no effect.
pub(crate) fn bridge() -> Mutex<ConfigSpace> {
    let mut space = ConfigSpace::new(&Identity {
        vendor: 0x8086,
        device: 0x2918,
        class: [0x06, 0x01, 0x00],
        ..Identity::default()
    });
    space.set(PMBASE, (u32::from(PM1_EVENT) | PORTS).to_le_bytes());
    space.set(ACPI_CNTL, [ACPI_ENABLE]);
    for register in PIRQ {
        space.set(register, [NOT_ROUTED; 4]);
    }
    Mutex::new(space)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::address_map::AddressMap;
    use crate::bars::Placement;
    use crate::bus::ConfigChange;
    use crate::pci::{DeviceItem, PciFunction, PciNotRestored, PciRoot};
    use crate::pci_state;

    const COMMAND: usize = 0x04;
    const INTERRUPT_LINE: usize = 0x3c;
    const RCBA: usize = 0xf0;

    fn read<const N: usize>(bridge: &dyn PciFunction, offset: usize) -> [u8; N] {
        let mut data = [0xff; N];
        bridge.config_read(offset, &mut data);
        data
    }

    /// All registers, read as the guest does it.
    fn registers(bridge: &dyn PciFunction) -> Vec<u8> {
        let offsets = (0..256).step_by(4);
        offsets.flat_map(|o| read::<4>(bridge, o)).collect()
    }

    fn command(bridge: &dyn PciFunction) -> u16 {
        u16::from_le_bytes(read(bridge, COMMAND))
    }

    #[test]
    fn firmware_finds_what_it_expects() {
        let mut expected = [0; 256];
        expected[..4].copy_from_slice(&[0x86, 0x80, 0x18, 0x29]);
        // A bridge from PCI to ISA.
        expected[0x09..0x0c].copy_from_slice(&[0x00, 0x01, 0x06]);
        // The port 0x600, enabled, with the SCI at input 9.
        expected[0x40..0x44].copy_from_slice(&[0x01, 0x06, 0, 0]);
        expected[0x44] = 0x80;
        expected[0x60..0x64].fill(0x80);
        expected[0x68..0x6c].fill(0x80);
        assert_eq!(registers(&bridge()), expected);
    }

    #[test]
    fn three_bits_of_the_command_register_can_be_read_back() {
        let bridge = bridge();
        for value in (0..8).chain((0..8).rev()) {
            // No other bit of the register stays.
            let _ = bridge.config_write(COMMAND, &(value | !7u16).to_le_bytes());
            assert_eq!(command(&bridge), value);
            assert_eq!(bridge.decoding().bus_master, value & 4 != 0);
        }
        let change = bridge.config_write(COMMAND, &[7, 0]);
        assert_eq!(change, Some(ConfigChange::UpdatePci(None)));
    }

    /// Only the command and the interrupt line change, whatever is written elsewhere.
    #[test]
    fn writes_to_other_registers_are_ignored() {
        let bridge = bridge();
        let mut expected = registers(&bridge);
        for value in [0xff, 0, 0x55, 0xaa] {
            for register in [PMBASE, ACPI_CNTL, PIRQ[0], PIRQ[1], RCBA] {
                assert_eq!(bridge.config_write(register, &[value; 4]), None);
                assert_eq!(registers(&bridge), expected, "{register:#x}");
            }
            for offset in 0..256 {
                let _ = bridge.config_write(offset, &[value]);
            }
            expected[COMMAND] = value & 7;
            expected[INTERRUPT_LINE] = value;
            assert_eq!(registers(&bridge), expected, "{value:#x}");
        }
    }

    #[test]
    fn a_state_continues_in_a_new_bridge() {
        let bus = |bridge: &Arc<Mutex<ConfigSpace>>| {
            let mut root = PciRoot::new();
            root.add(SLOT, Arc::<Mutex<_>>::clone(bridge)).unwrap();
            root
        };
        let map = AddressMap::direct_boot(1 << 30, 46).unwrap();
        let old = Arc::new(bridge());
        let _ = old.config_write(COMMAND, &[7, 0]);
        let _ = old.config_write(INTERRUPT_LINE, &[0x5a]);
        let mut state = {
            let bus = bus(&old);
            pci_state::state(&bus, &bus.list(), &Placement::default()).unwrap()
        };
        assert_eq!(state.functions[1].slot, 31.into());

        let new = Arc::new(bridge());
        assert_ne!(registers(&*new), registers(&*old));
        let _restored = bus(&new).restore(&map, &state).unwrap();
        assert_eq!(registers(&*new), registers(&*old));
        assert_eq!(command(&*new), 7);

        // A state from a file cannot move the power management registers.
        state.functions[1].registers[PMBASE + 1] = 7;
        let error = bus(&Arc::new(bridge())).restore(&map, &state).unwrap_err();
        let expected = PciNotRestored::OtherDevice {
            slot: SLOT.into(),
            item: DeviceItem::ReadOnly(0x41),
            saved: 7,
            device: 6,
        };
        assert_eq!(error, expected);
    }
}
