use std::sync::atomic::{AtomicU32, Ordering::SeqCst};

use super::*;
use crate::address_map::AddressMap;
use crate::bus::{Bus, DeviceBus};
use crate::device_state::random_numbers;
use crate::host::Host;
use crate::pci::PciRoot;
use crate::power::{EVENT_BLOCK, GeneralEventState, PowerState};
use crate::topology::Topology;
use crate::vm::{Vm, VmBuilder};

/// The slots of the ports.
const PORTS: [u8; 3] = [3, 17, 31];
const NO_PORT: u8 = 4;
const EVENT_STATUS: u16 = EVENT_BLOCK;
const EVENT_ENABLE: u16 = EVENT_BLOCK + 2;
/// The bit of the event.
const EVENT: u16 = 1 << 1;

/// What a guest reaches of a VM without vCPUs.
struct Machine {
    bus: DeviceBus,
    registers: Arc<HotplugRegisters>,
    power: Arc<PowerManagement>,
    _editor: crate::bus::BusEditor,
    _vm: Vm,
}

impl Machine {
    /// The ports are empty.
    fn new(ports: &[u8]) -> Self {
        let host = Host::open().unwrap();
        let map = AddressMap::direct_boot(2 << 20, host.guest_address_bits().unwrap()).unwrap();
        let vm = VmBuilder::new(&host, &map, Topology::one_package(1));
        let vm = vm.unwrap().build();
        let (bus, mut editor) = DeviceBus::new(map);
        let power = PowerManagement::attach(vm.interrupts(), &mut editor).unwrap();
        let mut root = PciRoot::new();
        for &port in ports {
            root.add_hotplug_port(port, vec![]).unwrap();
        }
        root.attach(&mut editor).unwrap();
        let root = Arc::clone(editor.pci.as_ref().unwrap().root());
        Self {
            bus,
            registers: root.hotplug_registers(),
            power,
            _editor: editor,
            _vm: vm,
        }
    }

    fn read(&self, offset: u64) -> u32 {
        let mut data = [0xff; 4];
        let change = self.bus.port_read(PORT + offset as u16, &mut data);
        assert_eq!(change, None);
        u32::from_le_bytes(data)
    }

    fn write(&self, offset: u64, value: u32) -> Option<ConfigChange> {
        let port = PORT + offset as u16;
        self.bus.port_write(port, &value.to_le_bytes())
    }

    /// Reads 2 bytes of the registers for events.
    fn read_events(&self, port: u16) -> u16 {
        let mut data = [0xff; 2];
        assert_eq!(self.bus.port_read(port, &mut data), None);
        u16::from_le_bytes(data)
    }

    fn write_events(&self, port: u16, value: u16) {
        assert_eq!(self.bus.port_write(port, &value.to_le_bytes()), None);
    }

    /// Whether the guest was told something, since it has cleared the event.
    fn take_event(&self) -> bool {
        let happened = self.read_events(EVENT_STATUS) & EVENT != 0;
        self.write_events(EVENT_STATUS, EVENT);
        happened
    }
}

/// The table of 2.2 in `07-hotplug.md`.
#[test]
fn the_registers_are_the_documented_ones() {
    let machine = Machine::new(&PORTS);
    let values = || [CHECK, EJECT, PRESENT, REMOVE].map(|offset| machine.read(offset));
    assert_eq!(values(), [0; 4]);
    for slot in PORTS {
        machine.registers.change_presence(slot, true);
    }
    let all = 1 << 3 | 1 << 17 | 1 << 31;
    assert_eq!(values(), [0, 0, all, 0]);
    for slot in [3, 17] {
        assert!(machine.registers.ask_to_look(slot));
    }
    for slot in [17, 31] {
        assert!(machine.registers.ask_for_device(slot));
    }
    let (check, eject) = (1 << 3 | 1 << 17, 1 << 17 | 1 << 31);
    assert_eq!(values(), [check, eject, all, 0]);

    // Only 0 is written.
    for offset in [CHECK, EJECT, PRESENT, REMOVE] {
        assert_eq!(machine.write(offset, 0), None);
    }
    assert_eq!(machine.write(PRESENT, u32::MAX), None);
    assert_eq!(values(), [check, eject, all, 0]);
    // Each bit is cleared alone.
    assert_eq!(machine.write(CHECK, 1 << 17), None);
    assert_eq!(values(), [1 << 3, eject, all, 0]);
    assert_eq!(machine.write(EJECT, 1 << 31 | 1), None);
    assert_eq!(values(), [1 << 3, 1 << 17, all, 0]);
    // The request itself stays.
    let state = machine.registers.port_state(31);
    assert_eq!((state.eject_pending, state.is_removing), (false, true));

    // Only the devices that are there are given back, and the control thread does it.
    let seen = PORTS.len() as u64;
    let slots = 1 << 3 | 1 << 31;
    machine.registers.change_presence(17, false);
    assert_eq!(
        machine.write(REMOVE, u32::MAX),
        Some(ConfigChange::Eject { slots, seen })
    );
    assert_eq!(machine.write(REMOVE, !slots), None);
    assert_eq!(values(), [1 << 3, 0, slots, 0]);
}

#[test]
fn accesses_of_other_widths_do_nothing() {
    let machine = Machine::new(&PORTS);
    for slot in PORTS {
        machine.registers.change_presence(slot, true);
        machine.registers.ask_to_look(slot);
        machine.registers.ask_for_device(slot);
    }
    let values = || [CHECK, EJECT, PRESENT, REMOVE].map(|offset| machine.read(offset));
    let before = values();
    for len in 1..=8 {
        for offset in 0..=16 - len {
            if len == 4 && offset % 4 == 0 {
                continue;
            }
            let port = PORT + offset as u16;
            let mut data = vec![0xff; len];
            assert_eq!(machine.bus.port_read(port, &mut data), None);
            assert_eq!(data, vec![0; len], "{len} bytes at {offset}");
            assert_eq!(machine.bus.port_write(port, &vec![0xff; len]), None);
        }
    }
    assert_eq!(values(), before);
}

/// Other VMs have nothing at these ports, and cannot enable the event.
#[test]
fn only_a_vm_with_ports_has_the_registers() {
    for (ports, expected) in [(&[][..], [0xffff_ffff, 0]), (&PORTS, [0, EVENT.into()])] {
        let machine = Machine::new(ports);
        machine.write_events(EVENT_ENABLE, EVENT | 0xfffc);
        let enabled = machine.read_events(EVENT_ENABLE).into();
        assert_eq!([machine.read(CHECK), enabled], expected);
    }
}

/// S-W6: a request from before the guest is ready is not lost, although the guest clears all events
/// before it enables one. And whether it has ever been ready does not depend on the bit of now.
#[test]
fn a_guest_learns_old_requests_when_it_allows_the_event() {
    let machine = Machine::new(&PORTS);
    let registers = &machine.registers;
    let asks: [fn(&HotplugRegisters) -> bool; 2] = [|r| r.ask_to_look(3), |r| r.ask_for_device(3)];
    for (ask, offset) in asks.into_iter().zip([CHECK, EJECT]) {
        registers.change_presence(3, true);
        assert!(ask(registers));
        assert!(machine.take_event());
        assert!(!machine.take_event());
        for _ in 0..3 {
            machine.write_events(EVENT_ENABLE, EVENT);
            assert!(machine.take_event());
            assert!(registers.guest_was_ready());
            // It was enabled already, so this is nothing new.
            machine.write_events(EVENT_ENABLE, EVENT);
            assert!(!machine.take_event());
            machine.write_events(EVENT_ENABLE, 1);
            assert!(registers.guest_was_ready());
            assert!(!machine.take_event());
        }
        // The guest has handled it, so there is nothing to tell.
        assert_eq!(machine.write(offset, 1 << 3), None);
        machine.write_events(EVENT_ENABLE, EVENT);
        assert!(!machine.take_event());
        machine.write_events(EVENT_ENABLE, 0);
        registers.change_presence(3, false);
    }
}

/// Other events, and clearing this one, are not the permission for it.
#[test]
fn only_this_event_makes_the_guest_ready() {
    let machine = Machine::new(&PORTS);
    machine.write_events(EVENT_ENABLE, 1);
    machine.write_events(EVENT_ENABLE, !EVENT);
    machine.write_events(EVENT_STATUS, 0xffff);
    assert!(!machine.registers.guest_was_ready());
    // Only the byte with the bit.
    assert_eq!(machine.bus.port_write(EVENT_ENABLE, &[EVENT as u8]), None);
    assert!(machine.registers.guest_was_ready());
}

/// A device that goes takes everything with it that was about it.
#[test]
fn requests_end_with_the_device() {
    let machine = Machine::new(&PORTS);
    let registers = &machine.registers;
    registers.change_presence(17, true);
    registers.ask_for_device(17);
    registers.ask_to_look(17);
    let state = HotplugPortState {
        is_kept: true,
        leaves_boot_order: true,
        ..registers.port_state(17)
    };
    registers.set_port_state(17, &state).unwrap();
    // The operator asks again, so the next VM does not get it.
    registers.ask_for_device(17);
    assert!(!registers.port_state(17).is_kept);
    registers.set_port_state(17, &state).unwrap();
    registers.change_presence(17, false);
    let left = HotplugPortState {
        leaves_boot_order: true,
        ..Default::default()
    };
    assert_eq!(registers.port_state(17), left);

    // Nobody asks for a device that is not there.
    machine.take_event();
    for slot in [17, NO_PORT] {
        assert!(!registers.ask_for_device(slot));
        assert!(!registers.ask_to_look(slot));
    }
    assert!(!machine.take_event());
    assert_eq!(registers.port_state(17), left);
}

/// Between the write of the guest and the removal, another device can come to the same port.
#[test]
fn a_later_device_does_not_go_with_an_old_write() {
    let machine = Machine::new(&PORTS);
    let registers = &machine.registers;
    for slot in PORTS {
        registers.change_presence(slot, true);
    }
    let Some(ConfigChange::Eject { slots, seen }) = machine.write(REMOVE, u32::MAX) else {
        panic!("the guest gives all back");
    };
    assert_eq!(registers.still_there(slots, seen), slots);
    registers.change_presence(17, false);
    assert_eq!(registers.still_there(slots, seen), slots & !(1 << 17));
    registers.change_presence(17, true);
    assert_eq!(registers.still_there(slots, seen), slots & !(1 << 17));
    // The next write means the new one.
    let change = machine.write(REMOVE, 1 << 17);
    let seen = seen + 1;
    let slots = 1 << 17;
    assert_eq!(change, Some(ConfigChange::Eject { slots, seen }));
    assert_eq!(registers.still_there(slots, seen), slots);
}

/// All 64 combinations of the values for a port with a device and for one without.
#[test]
fn only_possible_states_are_restored() {
    for has_device in [false, true] {
        for bits in 0..64u8 {
            let is_set = |number: u8| bits & 1 << number != 0;
            let state = HotplugPortState {
                check_pending: is_set(0),
                eject_pending: is_set(1),
                is_removing: is_set(2),
                is_kept: is_set(3),
                leaves_boot_order: is_set(4),
                guest_was_ready: is_set(5),
            };
            // From 7.1 in the document, with the words of it.
            let needs_a_device =
                state.check_pending || state.eject_pending || state.is_removing || state.is_kept;
            let needs_a_request = state.eject_pending || state.is_kept;
            let is_possible =
                (has_device || !needs_a_device) && (state.is_removing || !needs_a_request);

            let registers = HotplugRegisters::default();
            registers.add_port(9, has_device);
            let before = registers.port_state(9);
            let result = registers.set_port_state(9, &state);
            assert_eq!(result.is_ok(), is_possible, "{has_device} {state:?}");
            let expected = if is_possible { state } else { before };
            assert_eq!(registers.port_state(9), expected);
        }
    }
}

/// The two parts of the state belong together, also if the file with them is not checked.
#[test]
fn the_event_is_only_enabled_after_the_guest_was_ready() {
    let state = |enable, status| PowerState {
        general: GeneralEventState { status, enable },
        ..PowerState::default()
    };
    let machine = Machine::new(&PORTS);
    machine.power.set_state(&state(0, EVENT)).unwrap();
    let before = machine.power.state();
    machine.power.set_state(&state(EVENT, 0)).unwrap_err();
    assert_eq!(machine.power.state(), before);
    let ready = HotplugPortState {
        guest_was_ready: true,
        ..HotplugPortState::default()
    };
    machine.registers.set_port_state(3, &ready).unwrap();
    machine.power.set_state(&state(EVENT, EVENT)).unwrap();
    assert_eq!(machine.power.state(), state(EVENT, EVENT));

    let machine = Machine::new(&[]);
    for bits in [(EVENT, 0), (0, EVENT)] {
        machine.power.set_state(&state(bits.0, bits.1)).unwrap_err();
    }
}

/// A model with one set for each number, and the event as the documents describe it.
#[derive(Default)]
struct Model {
    present: u32,
    check: u32,
    eject: u32,
    removing: u32,
    enable: u16,
    status: u16,
    was_ready: bool,
}

/// Whatever the guest writes, only what the documents say changes, and the VMM does not panic. At any
/// time, the state could be saved.
#[test]
fn random_accesses_agree_with_the_document() {
    let machine = Machine::new(&PORTS);
    let mut model = Model::default();
    let mut random = random_numbers(1);
    let mut counts = [0; 7];
    for _ in 0..200_000 {
        let (what, number) = (random() % 7, random());
        counts[what as usize] += 1;
        let slot = PORTS[(number % 3) as usize];
        let bit = 1u32 << slot;
        let has_device = model.present & bit != 0;
        match what {
            0 => {
                machine.registers.change_presence(slot, !has_device);
                model.present ^= bit;
                if has_device {
                    model.check &= !bit;
                    model.eject &= !bit;
                    model.removing &= !bit;
                }
            }
            1 => {
                assert_eq!(machine.registers.ask_to_look(slot), has_device);
                if has_device {
                    model.check |= bit;
                    model.status |= EVENT;
                }
            }
            2 => {
                assert_eq!(machine.registers.ask_for_device(slot), has_device);
                if has_device {
                    model.eject |= bit;
                    model.removing |= bit;
                    model.status |= EVENT;
                }
            }
            3 => {
                let len = 1 + number % 8;
                let offset = random() % (17 - len);
                let port = PORT + offset as u16;
                // Often the bits that matter.
                let value = match number >> 8 & 1 {
                    0 => random(),
                    _ => u64::from(bit),
                };
                let change = machine
                    .bus
                    .port_write(port, &value.to_le_bytes()[..len as usize]);
                let value = value as u32;
                let mut expected = None;
                match (len, offset) {
                    (4, CHECK) => model.check &= !value,
                    (4, EJECT) => model.eject &= !value,
                    (4, REMOVE) => expected = Some(value & model.present),
                    _ => {}
                }
                let removed = change.map(|change| match change {
                    ConfigChange::Eject { slots, .. } => slots,
                    other => panic!("{other:?}"),
                });
                assert_eq!(removed, expected.filter(|slots| *slots != 0));
            }
            4 => {
                machine.write_events(EVENT_STATUS, number as u16);
                model.status &= !(number as u16);
            }
            _ => {
                machine.write_events(EVENT_ENABLE, number as u16);
                let was_enabled = model.enable & EVENT != 0;
                model.enable = number as u16 & 0b11;
                if model.enable & EVENT != 0 {
                    model.was_ready = true;
                    if !was_enabled && model.check | model.eject != 0 {
                        model.status |= EVENT;
                    }
                }
            }
        }
        let values = [CHECK, EJECT, PRESENT, REMOVE].map(|offset| machine.read(offset));
        assert_eq!(values, [model.check, model.eject, model.present, 0]);
        let events = [EVENT_STATUS, EVENT_ENABLE].map(|port| machine.read_events(port));
        assert_eq!(events, [model.status, model.enable]);
        for slot in PORTS {
            let state = machine.registers.port_state(slot);
            assert_eq!(state.is_removing, model.removing & 1 << slot != 0);
            assert_eq!(state.guest_was_ready, model.was_ready);
            state.check(model.present & 1 << slot != 0).unwrap();
        }
    }
    assert!(counts.iter().all(|count| *count > 10_000), "{counts:?}");
}

/// The control thread has to look only once, whatever the guest repeats.
#[test]
fn only_the_first_permission_wakes_the_control_thread() {
    #[derive(Default)]
    struct Counter(AtomicU32);
    impl Wake for Counter {
        fn wake(&self) {
            self.0.fetch_add(1, SeqCst);
        }
    }
    let machine = Machine::new(&PORTS);
    let counter = Arc::new(Counter::default());
    let wake: Arc<dyn Wake> = Arc::clone(&counter) as _;
    machine.registers.wake_when_ready(&Arc::downgrade(&wake));
    machine.write_events(EVENT_ENABLE, !EVENT);
    assert_eq!(counter.0.load(SeqCst), 0, "another event");
    for _ in 0..3 {
        machine.write_events(EVENT_ENABLE, EVENT);
        machine.write_events(EVENT_ENABLE, 0);
        assert_eq!(counter.0.load(SeqCst), 1);
    }
}
