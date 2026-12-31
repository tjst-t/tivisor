//! Root ports behind which devices can come and go: what a guest finds in their registers (2.1 in
//! `07-hotplug.md`). Here, nothing changes while the VM runs. The tests of the control thread do that.

use super::*;
use tivisor::pci::{DeviceItem, DeviceNotRestored, DeviceState, HotplugPortState};

/// A fixed port is in slot [`PORT`]. These two are for hotplug, with a device from the start and
/// without one.
const FULL: u8 = 29;
const EMPTY: u8 = 30;

/// The only capability of a port begins here.
const START: u16 = 0x40;
/// Its length.
const LEN: u16 = 0x3c;
/// Offsets in it.
const LINK: u16 = 0x0c;
const LINK_STATUS: u16 = 0x12;
const SLOT_CONTROL: u16 = 0x18;

/// What is in slot [`FULL`], in slot [`EMPTY`] and in another one.
#[derive(Clone, Copy)]
enum Port {
    None,
    Fixed,
    Empty,
    WithDevice,
}

fn parts_with(ports: &[(u8, Port)]) -> (PciRoot, Vec<Arc<Function>>) {
    let functions = functions();
    let mut root = PciRoot::new();
    root.add(PLAIN, Arc::<Function>::clone(&functions[0]))
        .unwrap();
    root.add_behind_port(PORT, behind(&functions[1..3]))
        .unwrap();
    let last = || behind(&functions[3..4]);
    for &(slot, port) in ports {
        match port {
            Port::None => {}
            Port::Fixed => root.add_behind_port(slot, last()).unwrap(),
            Port::Empty => root.add_hotplug_port(slot, vec![]).unwrap(),
            Port::WithDevice => root.add_hotplug_port(slot, last()).unwrap(),
        }
    }
    (root, functions)
}

const PORTS: [(u8, Port); 2] = [(FULL, Port::WithDevice), (EMPTY, Port::Empty)];

fn machine() -> Machine {
    let (root, functions) = parts_with(&PORTS);
    root.configure(&map()).unwrap();
    Machine::with(root, functions)
}

/// All registers that both ways reach, byte by byte.
fn registers(machine: &Machine, (bus, device, function): (u8, u8, u8)) -> Vec<u8> {
    let registers = (0..0x100).step_by(4);
    registers
        .flat_map(|register| {
            machine
                .read((bus, device, function, register))
                .to_le_bytes()
        })
        .collect()
}

/// The registers of the ports, of all functions and of the host bridge.
fn everything(machine: &Machine, [full, empty]: [u8; 2]) -> Vec<Vec<u8>> {
    let mut places = vec![(1, 0, 0), (1, 0, 1), (full, 0, 0)];
    places.extend([0, PLAIN, PORT, FULL, EMPTY].map(|slot| (0, slot, 0)));
    assert_ne!(full, empty);
    places
        .into_iter()
        .map(|place| registers(machine, place))
        .collect()
}

/// **A restore refuses other read-only bits, so nobody may change these values after a release.** They
/// are the table in 2.1 of `07-hotplug.md`, which also says what they were compared with.
#[test]
fn the_registers_are_the_documented_ones() {
    let machine = machine();
    for (slot, has_device) in [(FULL, true), (EMPTY, false)] {
        let present = |bit: u32| if has_device { bit } else { 0 };
        let number = u32::from(slot);
        // Offsets, and the values before and after a write of ones. The rest stays 0.
        let link = 0x0050_0011 | number << 24;
        let link_status = 0x0011_0000 | present(0x2000_0000);
        let slot_status = present(0x0040_0000);
        let known = [
            (0x00, 0x0142_0010, 0x0142_0010),
            (0x04, 0x0000_8000, 0x0000_8000),
            (0x08, 0, 0x000f),
            (LINK, link, link),
            (0x10, link_status, link_status | 0x00c3),
            (0x14, 0x0004_0040 | number << 19, 0x0004_0040 | number << 19),
            (SLOT_CONTROL, slot_status, slot_status | 0x1028),
            (0x1c, 0, 0x000f),
            (0x2c, 2, 2),
        ];
        let at = |register| (0, slot, 0, register);
        assert_eq!(machine.read(at(0x34)), START.into());
        for offset in (0..LEN).step_by(4) {
            let known = known.iter().find(|(register, ..)| *register == offset);
            let &(_, before, after) = known.unwrap_or(&(offset, 0, 0));
            let place = at(START + offset);
            assert_eq!(machine.read(place), before, "{place:x?}");
            machine.write(place, u32::MAX);
            assert_eq!(machine.read(place), after, "{place:x?}");
            machine.write(place, 0);
            assert_eq!(machine.read(place), before, "{place:x?}");
        }
        // Two bits are 0 only because the link has one lane and 2.5 GT/s, and nobody could compare them:
        // bit 21 here, and the target speed at +0x30. Whoever makes the link wider or faster has to look
        // at both again.
        let link = machine.read(at(START + LINK));
        assert_eq!((link & 0xf, link >> 4 & 0x3f, link >> 21 & 1), (1, 1, 0));
        assert_eq!(machine.read(at(START + 0x30)), 0);
    }
}

/// Everything else is as in the fixed port, which has kept its own values.
#[test]
fn the_other_registers_are_those_of_a_fixed_port() {
    let (root, functions) = parts_with(&PORTS);
    let machine = Machine::after_reset_with(root, functions);
    let others = (0..START).chain(START + LEN..0x1000).step_by(4);
    for register in others {
        for value in [None, Some(u32::MAX), Some(0)] {
            let values = [PORT, FULL, EMPTY].map(|slot| {
                let place = (0, slot, 0, register);
                if let Some(value) = value {
                    machine.write(place, value);
                }
                machine.read(place)
            });
            assert_eq!(values, [values[0]; 3], "{register:#x} {value:x?}");
        }
    }
}

/// A write of any size changes only its own bytes, and one to another function changes nothing (S-E1).
#[test]
fn a_write_reaches_only_its_own_bytes() {
    let machine = machine();
    for slot in [FULL, EMPTY] {
        let now = || registers(&machine, (0, slot, 0));
        let before = now();
        let capability = START..START + LEN;
        for offset in capability.clone().step_by(4) {
            machine.write((0, slot, 0, offset), u32::MAX);
        }
        let ones = now();
        for offset in capability.clone().step_by(4) {
            machine.write((0, slot, 0, offset), 0);
        }
        assert_eq!(now(), before);
        assert_ne!(ones, before);
        type Write<'a> = &'a dyn Fn(Place, &[u8]);
        let write: [Write; 2] = [
            &|place, data| machine.write_part(place, data),
            &|place, data| machine.write_through_ports(place, data),
        ];
        for (way, write) in write.iter().enumerate() {
            for len in [1, 2, 4] {
                for offset in capability.clone().step_by(len) {
                    let place = (0, slot, 0, offset);
                    let bytes = usize::from(offset)..usize::from(offset) + len;
                    write(place, &[0xff; 4][..len]);
                    let mut expected = before.clone();
                    expected[bytes.clone()].copy_from_slice(&ones[bytes]);
                    assert_eq!(now(), expected, "{way} {len} {place:x?}");
                    write(place, &[0; 4][..len]);
                    assert_eq!(now(), before, "{way} {len} {place:x?}");
                }
                for function in 1..8 {
                    for offset in (0..0x100).step_by(len) {
                        write((0, slot, function, offset), &[0xff; 4][..len]);
                    }
                    assert_eq!(registers(&machine, (0, slot, function)), [0xff; 0x100]);
                }
                assert_eq!(now(), before, "{way} {len}");
            }
        }
    }
}

/// The guest reads ones behind an empty port, whatever number it has given to the bus there, and its
/// writes change nothing.
#[test]
fn nothing_is_behind_an_empty_port() {
    let machine = machine();
    machine.enable_memory();
    machine.write((0, EMPTY, 0, COMMAND), MEMORY);
    machine.write((0, FULL, 0, COMMAND), MEMORY);
    let device = (3, 0);
    let check = |full: u8, empty: u8| {
        let before = everything(&machine, [full, empty]);
        assert_eq!(machine.read((full, 0, 0, 0)), 0x5678_1234);
        for slot in 0..32 {
            for function in 0..8 {
                assert_eq!(registers(&machine, (empty, slot, function)), [0xff; 0x100]);
                for register in (0..0x100).step_by(4) {
                    let place = (empty, slot, function, register);
                    machine.write(place, u32::MAX);
                    machine.write_through_ports(place, &[0]);
                }
            }
        }
        assert_eq!(everything(&machine, [full, empty]), before);
        assert_eq!(machine.at(machine.address(device)), name(device));
    };
    check(2, 3);
    let set = |slot: u8, bus: u8| {
        machine.write(
            (0, slot, 0, BUSES),
            u32::from(bus) << 16 | u32::from(bus) << 8,
        );
    };
    // Nothing is left at the old numbers.
    let is_gone = |bus: u8| {
        assert_eq!(registers(&machine, (bus, 0, 0)), [0xff; 0x100]);
        machine.write((bus, 0, 0, COMMAND), 0);
        assert_eq!(machine.at(machine.address(device)), name(device));
    };
    set(EMPTY, 7);
    is_gone(3);
    check(2, 7);
    set(FULL, 9);
    is_gone(2);
    check(9, 7);
    // The number of the other one. The first port has priority while both have it.
    set(EMPTY, 9);
    assert_eq!(machine.read((9, 0, 0, 0)), 0x5678_1234);
    is_gone(7);
    set(FULL, 7);
    check(7, 9);

    // Nor does the memory in its window respond.
    let window = u64::from(machine.read((0, EMPTY, 0, WINDOW)));
    let (first, last) = ((window & 0xfff0) << 16, window & 0xfff0_0000 | 0xf_ffff);
    assert_eq!(last + 1 - first, 2 * MIB);
    for address in [first, first + MIB, last - 3] {
        assert_eq!(machine.bus.mmio_write(address, &[0; 4]), None);
        assert_eq!(machine.read_memory(address), [0xff; 4]);
    }
}

#[test]
fn only_one_function_can_be_behind_a_port_for_hotplug() {
    let function = |space: ConfigSpace| Arc::new(Mutex::new(space)) as Arc<dyn PciFunction>;
    let good = || function(endpoint(&[(0, PREFETCHABLE, 0x1000)]));
    let add = |slot, functions| PciRoot::new().add_hotplug_port(slot, functions);
    assert_eq!(add(1, vec![]), Ok(()));
    assert_eq!(add(31, vec![good()]), Ok(()));
    let error = add(1, vec![good(), good()]);
    assert_eq!(error, Err(NotBehindPort::OneFunctionOnly(2)));
    let conventional = function(space(&[]));
    let error = add(1, vec![conventional]);
    assert_eq!(error, Err(NotBehindPort::NotExpress(0)));
    let ports = function(endpoint(&[(0, BarKind::Ports, 8)]));
    assert_eq!(add(1, vec![ports]), Err(NotBehindPort::Ports(0)));
    // What is there from the start can be larger than what could come later.
    let large = function(endpoint(&[(0, BarKind::Memory32, 8 * MIB)]));
    assert_eq!(add(1, vec![large]), Ok(()));
    let mut root = PciRoot::new();
    root.add_hotplug_port(5, vec![]).unwrap();
    for slot in [0, 5, 32, 255] {
        for functions in [vec![], vec![good()]] {
            let error = root.add_hotplug_port(slot, functions);
            assert_eq!(error, Err(NotBehindPort::Port(SlotUnavailable(slot))));
        }
        let error = root.add_behind_port(slot, vec![good()]);
        assert_eq!(error, Err(NotBehindPort::Port(SlotUnavailable(slot))));
    }
}

/// What the guest has written stays, and the restored VM can be saved again.
#[test]
fn a_restore_keeps_the_registers_of_the_ports() {
    let machine = machine();
    machine.write((0, FULL, 0, START + SLOT_CONTROL), 0x1028);
    machine.write((0, EMPTY, 0, START + SLOT_CONTROL), 0x0020);
    machine.write((0, EMPTY, 0, BUSES), 0x0009_0900);
    let state = machine.handle().pci_state().unwrap();
    let mut last = machine;
    for _ in 0..2 {
        let new = Machine::restored_to(parts_with(&PORTS), &state).unwrap();
        assert_eq!(new.handle().pci_state().as_ref(), Ok(&state));
        let numbers = [2, 9];
        assert_eq!(everything(&new, numbers), everything(&last, numbers));
        assert_eq!(new.read((9, 0, 0, 0)), u32::MAX);
        last = new;
    }
}

/// All six values that a port remembers come back, and only a port for hotplug takes them.
#[test]
fn a_restore_keeps_what_a_port_for_hotplug_remembers() {
    let state = machine().handle().pci_state().unwrap();
    let with = |port: u8, new: DeviceState| {
        let mut state = state.clone();
        let mut functions = state.functions.iter_mut();
        let port = functions.find(|f| f.slot == port.into()).unwrap();
        port.device = new;
        state
    };
    let one = |number: u32| {
        let is = |other| number == other;
        DeviceState::HotplugPort(HotplugPortState {
            check_pending: is(0),
            eject_pending: is(1),
            // Without this, the restore refuses the two others about a removal.
            is_removing: is(1) || is(2) || is(3),
            is_kept: is(3),
            leaves_boot_order: is(4),
            guest_was_ready: is(5),
        })
    };
    for port in [FULL, EMPTY] {
        for number in 0..6 {
            let mut state = with(port, one(number));
            // The same for the whole VM.
            for function in &mut state.functions {
                if let DeviceState::HotplugPort(port) = &mut function.device {
                    port.guest_was_ready = number == 5;
                }
            }
            let new = Machine::restored_to(parts_with(&PORTS), &state);
            if port == EMPTY && number < 4 {
                // There is no device that a request could be about.
                let error = new.map(|_| ()).unwrap_err();
                assert!(matches!(
                    error,
                    PciNotRestored::Device { slot, error: DeviceNotRestored::Invalid(_) }
                        if slot == port.into()
                ));
                continue;
            }
            let new = new.unwrap();
            assert_eq!(new.handle().pci_state().as_ref(), Ok(&state));
        }
    }
    for (port, wrong) in [
        (PORT, one(6)),
        (FULL, DeviceState::Empty),
        (EMPTY, DeviceState::Empty),
    ] {
        let result = Machine::restored_to(parts_with(&PORTS), &with(port, wrong));
        let error = result.map(|_| ()).unwrap_err();
        let PciNotRestored::Device { slot, error } = error else {
            panic!("{error}");
        };
        assert_eq!(slot, port.into());
        assert_eq!(error, DeviceNotRestored::OtherKind);
    }
}

/// The number of the ports, their places and their kinds have to be the same, and so has the device behind
/// each.
#[test]
fn a_restore_refuses_other_ports() {
    use Port::{Empty, Fixed, None as Nothing, WithDevice};
    let state = machine().handle().pci_state().unwrap();
    let missing = |slot| PciNotRestored::MissingDevice { slot };
    let extra = |slot| PciNotRestored::ExtraDevice { slot };
    let behind = PciSlot::behind_port;
    // The first register that differs is the one that says whether there is a slot.
    let other = |slot: u8, register, saved, device| PciNotRestored::OtherDevice {
        slot: slot.into(),
        item: DeviceItem::ReadOnly(START + register),
        saved,
        device,
    };
    // The link is up.
    let gone = other(FULL, LINK_STATUS + 1, 0x20, 0);
    let cases = [
        // Fewer or more, or at another place.
        (&[(FULL, WithDevice)][..], missing(EMPTY.into())),
        (&[(EMPTY, Empty)], missing(FULL.into())),
        (
            &[(FULL, WithDevice), (EMPTY, Empty), (28, Empty)],
            extra(28.into()),
        ),
        (
            &[(FULL, WithDevice), (EMPTY, Empty), (31, Empty)],
            extra(31.into()),
        ),
        (&[(FULL, WithDevice), (28, Empty)], extra(28.into())),
        (&[(FULL, WithDevice), (31, Empty)], extra(31.into())),
        // Another content.
        (&[(FULL, Empty), (EMPTY, Empty)], gone),
        (
            &[(FULL, Empty), (EMPTY, WithDevice)],
            extra(behind(EMPTY, 0)),
        ),
        // The other kind.
        (&[(FULL, Fixed), (EMPTY, Empty)], other(FULL, 3, 0x01, 0x00)),
        (&[(FULL, Nothing), (EMPTY, Empty)], missing(FULL.into())),
    ];
    let refused = |state: &PciState, ports: &[(u8, Port)]| {
        let (root, functions) = parts_with(ports);
        let error = Machine::restored_to((root, functions.clone()), state);
        let error = error.map(|_| ()).unwrap_err();
        // The registers of the new devices can have changed, but no device has done anything.
        assert!(functions.iter().all(|f| f.take_told().is_empty()));
        error
    };
    for (ports, expected) in cases {
        assert_eq!(refused(&state, ports), expected);
    }
    // The other way round: the device was behind a fixed port.
    let (root, functions) = parts_with(&[(FULL, Fixed), (EMPTY, Empty)]);
    root.configure(&map()).unwrap();
    let fixed = Machine::with(root, functions);
    let fixed = fixed.handle().pci_state().unwrap();
    assert_eq!(refused(&fixed, &PORTS), other(FULL, 3, 0x00, 0x01));
}
