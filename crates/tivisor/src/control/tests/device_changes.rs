//! What the control thread does when a device behind a root port comes or goes (6.1 in
//! `07-hotplug.md`). The tests of the machine look at whoever stops the devices.

use std::mem;

use super::*;
use crate::address_map::PCI_CONFIG;
use crate::hotplug::{End, Ports};
use crate::machine::FailedWrites;
use crate::pci::NotBehindPort;

const PORTS: [u8; 2] = [1, 2];
/// Slot 3 has no port.
const NO_PORT: u8 = 3;
/// The device behind this one stays.
const FIXED_PORT: u8 = 5;

/// The changes that may begin, and the ports whose changes have ended.
#[derive(Default)]
struct Queue {
    changes: Mutex<Vec<Change>>,
    ended: Mutex<Vec<u8>>,
    root: OnceLock<Weak<PciRoot>>,
    /// For each of `ended`, whether there was a device behind the port at that moment.
    had_device: Mutex<Vec<bool>>,
}

impl Ports for Queue {
    fn change_ended(&self, port: u8) {
        self.ended.lock().unwrap().push(port);
        let root = self.root.get().unwrap().upgrade();
        let is_there = |slot: PciSlot| slot != port.into() && slot.device() == port;
        let has_device = root.is_some_and(|root| {
            let list = root.list();
            list.functions().any(|(slot, _)| is_there(slot))
        });
        self.had_device.lock().unwrap().push(has_device);
    }
}

type Endpoint = Arc<Function<Constant>>;

struct Machine {
    /// Those that the VM starts with.
    functions: [Endpoint; 2],
    root: Arc<PciRoot>,
    bus: DeviceBus,
    handle: ControlHandle,
    queue: Arc<Queue>,
    disks: PausingDisks,
    events: mpsc::Receiver<Event>,
    ended: mpsc::Receiver<ControlEnd>,
}

fn endpoint(value: u8) -> Endpoint {
    let function = Function::new(Constant(value));
    let mut space = function.space.lock().unwrap();
    space.make_express(ExpressKind::Endpoint);
    drop(space);
    function
}

/// The place of a register in MMCONFIG. The guest has numbered the buses like the ports.
fn at(bus: u8, slot: u8, register: usize) -> u64 {
    PCI_CONFIG.start() + (u64::from(bus) << 20 | u64::from(slot) << 15 | register as u64)
}

impl Machine {
    fn new() -> Self {
        let functions = PORTS.map(endpoint);
        let map = AddressMap::direct_boot(2 << 20, 46).unwrap();
        let mut root = PciRoot::new();
        for (port, function) in PORTS.into_iter().zip(&functions) {
            root.add_hotplug_port(port, vec![Arc::clone(function) as _])
                .unwrap();
        }
        root.add(NO_PORT, Function::new(Constant(9))).unwrap();
        root.add_behind_port(FIXED_PORT, vec![endpoint(FIXED_PORT) as _])
            .unwrap();
        root.configure(&map).unwrap();
        let (bus, mut editor) = DeviceBus::new(map);
        root.attach(&mut editor).unwrap();
        let (handle, mut control) = Control::new(editor);
        let (sender, events) = mpsc::channel();
        control.on_event(move |event| {
            let _ = sender.send(event);
        });
        let queue = Arc::<Queue>::default();
        let begun = Arc::clone(&queue);
        control.on_device_changes(move || mem::take(&mut *begun.changes.lock().unwrap()));
        let root = Arc::clone(control.editor.pci.as_ref().unwrap().root());
        queue.root.set(Arc::downgrade(&root)).unwrap();
        let disks = control.pausing_disks();
        let machine = Self {
            functions,
            root,
            bus,
            handle,
            queue,
            disks,
            events,
            ended: spawn(move || control.run()),
        };
        for port in PORTS {
            machine.set_command(at(0, port, COMMAND), 0b110);
            machine.set_command(at(port, 0, COMMAND), 0b110);
            assert_eq!(machine.values(port), [port; 2]);
        }
        machine
    }

    /// Writes a byte as a vCPU does. If it has to wait, the result comes later.
    fn write(&self, address: u64, data: &[u8]) -> Option<mpsc::Receiver<Outcome>> {
        let change = self.bus.mmio_write(address, data)?;
        Some(send(&self.handle, change))
    }

    #[track_caller]
    fn set_command(&self, address: u64, value: u8) {
        if let Some(result) = self.write(address, &[value]) {
            assert_eq!(result.recv_timeout(TIMEOUT), Ok(Outcome::Done));
        }
    }

    fn address(&self, port: u8) -> u32 {
        let mut base = [0; 4];
        // The window of the port begins where its only BAR is.
        let _ = self.bus.mmio_read(at(0, port, 0x20), &mut base);
        (u32::from_le_bytes(base) & 0xfff0) << 16
    }

    /// What the guest reads behind the port: in the BAR, and in the configuration space, where there is
    /// a device if the value is not 0xff.
    fn values(&self, port: u8) -> [u8; 2] {
        let mut header = [0xff];
        let _ = self.bus.mmio_read(at(port, 0, 0x0e), &mut header);
        let is_there = header != [0xff];
        let bar = read(&self.bus, self.address(port));
        [bar, if is_there { bar } else { 0xff }]
    }

    fn begin(&self, changes: impl IntoIterator<Item = (u8, Wanted)>) -> Vec<mpsc::Receiver<End>> {
        let mut results = Vec::new();
        let mut queue = self.queue.changes.lock().unwrap();
        for (port, wanted) in changes {
            let (reply, result) = mpsc::channel();
            let ports = Arc::downgrade(&self.queue) as Weak<dyn Ports>;
            let in_use = PortInUse::new(port, ports);
            queue.push(Change {
                port,
                wanted,
                reply,
                in_use,
            });
            results.push(result);
        }
        drop(queue);
        self.handle.look_at_device_changes();
        results
    }

    fn add(&self, port: u8, function: &Endpoint) -> End {
        let wanted = Wanted::Add(vec![Arc::clone(function) as _]);
        let results = self.begin([(port, wanted)]);
        results[0].recv_timeout(TIMEOUT).unwrap()
    }

    fn remove(&self, port: u8) -> mpsc::Receiver<End> {
        self.begin([(port, Wanted::Remove)]).remove(0)
    }

    /// The ports whose changes have ended since the last call.
    fn ended(&self) -> Vec<u8> {
        mem::take(&mut *self.queue.ended.lock().unwrap())
    }

    /// As the guest does when it has found a device.
    fn use_device(&self, port: u8) {
        let address = self.address(port).to_le_bytes();
        self.write(at(port, 0, BAR), &address);
        self.set_command(at(port, 0, COMMAND), 0b110);
    }
}

#[track_caller]
fn removed(result: &mpsc::Receiver<End>) -> RemovedDevice {
    match result.recv_timeout(TIMEOUT).unwrap() {
        End::Removed(device) => device,
        end => panic!("{end:?}"),
    }
}

#[track_caller]
fn has_no_result(result: &mpsc::Receiver<End>) {
    let result = result.recv_timeout(WATCH);
    assert!(
        matches!(result, Err(RecvTimeoutError::Timeout)),
        "{result:?}"
    );
}

/// The other port never notices anything.
#[test]
fn a_device_goes_and_another_one_comes() {
    let machine = Machine::new();
    let mut last = Arc::clone(&machine.functions[0]);
    for value in 3..6 {
        let device = removed(&machine.remove(1));
        assert_eq!(machine.values(1), [0xff; 2]);
        assert_eq!(machine.values(2), [2; 2]);
        let [function] = device.functions() else {
            panic!("there was one function");
        };
        assert!(std::ptr::addr_eq(Arc::as_ptr(function), Arc::as_ptr(&last)));
        assert!(!device.vm_has_ended);
        // Whoever has it has the only reference besides the test, which has two of the first one.
        let of_test = if value == 3 { 2 } else { 1 };
        assert_eq!(Arc::strong_count(&last), of_test + 1);
        assert_eq!(machine.ended(), []);
        drop(device);
        assert_eq!(machine.ended(), [1]);

        last = endpoint(value);
        assert!(matches!(machine.add(1, &last), End::Added));
        assert_eq!(machine.ended(), [1]);
        // Whoever learns that the port is free finds what the change has done.
        let had_device = mem::take(&mut *machine.queue.had_device.lock().unwrap());
        assert_eq!(had_device, [false, true]);
        // It has no address yet.
        assert_eq!(machine.values(1), [0xff, 0xff]);
        let mut id = [0xff];
        let _ = machine.bus.mmio_read(at(1, 0, 0x0e), &mut id);
        assert_eq!(id, [0]);
        machine.use_device(1);
        assert_eq!(machine.values(1), [value; 2]);
    }
    assert_eq!(machine.values(2), [2; 2]);
}

/// The new device begins after the stops of its port, and nobody waits for those of an earlier one.
/// Its own are waited for, also if the port is stopped.
#[test]
fn a_new_device_begins_after_the_stops_of_its_port() {
    let machine = Machine::new();
    for _ in 0..3 {
        machine.set_command(at(0, 1, COMMAND), 0b010);
        machine.set_command(at(0, 1, COMMAND), 0b110);
    }
    drop(removed(&machine.remove(1)));
    // Without a device too.
    machine.set_command(at(0, 1, COMMAND), 0b010);
    let new = endpoint(3);
    new.busy.store(true, Ordering::SeqCst);
    assert!(matches!(machine.add(1, &new), End::Added));
    // It was never a bus master, so it has no I/O.
    assert!(
        machine
            .write(at(1, 0, COMMAND), &[0b010])
            .is_none_or(|result| result.recv_timeout(TIMEOUT) == Ok(Outcome::Done))
    );
    assert_eq!(new.in_flight.lock().unwrap().len(), 0);
    machine.set_command(at(0, 1, COMMAND), 0b110);
    machine.use_device(1);
    for place in [at(0, 1, COMMAND), at(1, 0, COMMAND)] {
        let stop = machine.write(place, &[0b010]).expect("the vCPU waits");
        wait_until(|| new.in_flight.lock().unwrap().len() == 1);
        assert!(is_waiting(&stop));
        // The same write again does not return earlier.
        let again = machine.write(place, &[0b010]).expect("the vCPU waits");
        assert!(is_waiting(&again));
        new.finish_io();
        for result in [stop, again] {
            assert_eq!(result.recv_timeout(TIMEOUT), Ok(Outcome::Done));
        }
        machine.set_command(place, 0b110);
    }
    new.busy.store(false, Ordering::SeqCst);
    drop(removed(&machine.remove(1)));
}

/// A save or a vCPU can still have the list. The control thread does its other work meanwhile.
#[test]
fn a_device_is_not_passed_on_before_everybody_has_forgotten_it() {
    let machine = Machine::new();
    let old = machine.root.list();
    let first = machine.remove(1);
    has_no_result(&first);
    assert_eq!(machine.values(1), [0xff; 2]);
    // The other device was in that list too, and the newer one does not matter to the first.
    let newer = machine.root.list();
    let second = machine.remove(2);
    has_no_result(&second);
    drop(old);
    let first = removed(&first);
    has_no_result(&second);
    drop(newer);
    let second = removed(&second);
    assert_eq!(machine.ended(), []);
    drop((first, second));
    assert_eq!(machine.ended(), [1, 2]);
}

/// The vCPU that has stopped the device waits for the same I/O.
#[test]
fn a_device_is_not_passed_on_before_its_io_has_ended() {
    let machine = Machine::new();
    let function = &machine.functions[0];
    function.busy.store(true, Ordering::SeqCst);
    let stop = machine.write(at(1, 0, COMMAND), &[0b010]).unwrap();
    wait_until(|| function.in_flight.lock().unwrap().len() == 1);
    let result = machine.remove(1);
    has_no_result(&result);
    // The guest cannot reach it any more, although it can still read and write.
    assert_eq!(machine.values(1), [0xff; 2]);
    // Another device goes meanwhile.
    drop(removed(&machine.remove(2)));
    // First the I/O from before the end, and then the rest.
    let io = function.in_flight.lock().unwrap().remove(0);
    io.complete();
    assert_eq!(stop.recv_timeout(TIMEOUT), Ok(Outcome::Done));
    has_no_result(&result);
    function.finish_io();
    drop(removed(&result));
    assert_eq!(machine.ended(), [2, 1]);
}

#[test]
fn a_change_is_refused_and_given_back() {
    let machine = Machine::new();
    drop(removed(&machine.remove(2)));
    machine.ended();
    let new = endpoint(3);
    let no_express = Function::new(Constant(3));
    // As much as every port has addresses for is not too much.
    let large = |size: u64| {
        let mut space = ConfigSpace::new(&Identity::default());
        let kind = BarKind::Memory32;
        space.add_bar(1, Bar { kind, size });
        space.add_bar(
            2,
            Bar {
                kind,
                size: 1 << 20,
            },
        );
        space.make_express(ExpressKind::Endpoint);
        vec![Arc::new(Mutex::new(space)) as Arc<dyn PciFunction>]
    };
    let one = || vec![Arc::clone(&new) as _];
    let stopped = NotChanged::Stopped;
    let add = |port, functions, expected| (port, Wanted::Add(functions), expected);
    let remove = |port, expected| (port, Wanted::Remove, expected);
    let changes: Vec<(u8, Wanted, NotChanged)> = vec![
        add(1, one(), NotChanged::InUse),
        add(NO_PORT, one(), NotChanged::NoPort),
        add(4, one(), NotChanged::NoPort),
        add(FIXED_PORT, one(), NotChanged::NoPort),
        remove(FIXED_PORT, NotChanged::NoPort),
        add(255, one(), NotChanged::NoPort),
        add(
            2,
            vec![],
            NotChanged::Device(NotBehindPort::FunctionCount(0)),
        ),
        add(
            2,
            vec![no_express],
            NotChanged::Device(NotBehindPort::NotExpress(0)),
        ),
        add(
            2,
            vec![endpoint(3) as _, endpoint(4) as _],
            NotChanged::Device(NotBehindPort::OneFunctionOnly(2)),
        ),
        add(
            2,
            large(2 << 20),
            NotChanged::Device(NotBehindPort::TooLarge(2 << 20)),
        ),
        remove(2, NotChanged::Empty),
        remove(NO_PORT, NotChanged::NoPort),
        remove(255, NotChanged::NoPort),
    ];
    let check = |changes: Vec<(u8, Wanted, NotChanged)>| {
        let ports: Vec<_> = changes.iter().map(|(port, ..)| *port).collect();
        let sizes = |wanted: &Wanted| match wanted {
            Wanted::Add(functions) => Some(functions.len()),
            Wanted::Remove => None,
        };
        let expected: Vec<_> = changes.iter().map(|(_, w, e)| (sizes(w), *e)).collect();
        let results = machine.begin(changes.into_iter().map(|(port, wanted, _)| (port, wanted)));
        for (result, (size, reason)) in results.iter().zip(expected) {
            match result.recv_timeout(TIMEOUT).unwrap() {
                End::NotMade(NotMade::Refused(e), wanted) => {
                    assert_eq!((e, sizes(&wanted)), (reason, size));
                }
                end => panic!("{end:?}"),
            }
        }
        assert_eq!(machine.ended(), ports);
        assert_eq!(machine.values(1), [1; 2]);
        assert_eq!(machine.values(2), [0xff; 2]);
    };
    check(changes);
    // Nobody lets a change begin then. If somebody does, nothing happens.
    assert!(machine.root.begin_stop());
    check(vec![add(2, one(), stopped), remove(1, stopped)]);
    machine.root.end_stop();
    assert!(matches!(machine.add(2, &new), End::Added));
    drop(removed(&machine.remove(2)));
    let results = machine.begin([(2, Wanted::Add(large(1 << 20)))]);
    let end = results[0].recv_timeout(TIMEOUT).unwrap();
    assert!(matches!(end, End::Added), "{end:?}");
}

/// The registers of the port say whether there is a device, and that this has changed until the guest has
/// seen it (2.1 in `07-hotplug.md`). A saved VM has the same values.
#[test]
fn a_port_shows_whether_it_has_a_device() {
    const LINK_STATUS: usize = 0x40 + 0x12;
    const SLOT_STATUS: usize = 0x40 + 0x1a;
    const WITH_DEVICE: [u16; 2] = [0x2011, 0x0040];
    const WITHOUT_DEVICE: [u16; 2] = [0x0011, 0];
    const CHANGED: u16 = 0x0108;
    let machine = Machine::new();
    let read = |port: u8| {
        [LINK_STATUS, SLOT_STATUS].map(|register| {
            let mut data = [0; 2];
            let _ = machine.bus.mmio_read(at(0, port, register), &mut data);
            u16::from_le_bytes(data)
        })
    };
    let clear = |port: u8, bits: u16| {
        assert!(
            machine
                .write(at(0, port, SLOT_STATUS), &bits.to_le_bytes())
                .is_none()
        );
    };
    let changed = |[link, slot]: [u16; 2]| [link, slot | CHANGED];
    // Nothing has changed at the start.
    assert_eq!(PORTS.map(read), [WITH_DEVICE; 2]);
    let state = machine.handle.pci_state().unwrap();
    for round in 0..2 {
        drop(removed(&machine.remove(1)));
        assert_eq!(read(1), changed(WITHOUT_DEVICE));
        // Ones clear the bits, and only those.
        clear(1, 0);
        assert_eq!(read(1), changed(WITHOUT_DEVICE));
        clear(1, 0x0100);
        assert_eq!(read(1), [0x0011, 0x0008]);
        clear(1, 0xffff);
        assert_eq!(read(1), WITHOUT_DEVICE);
        // What is refused changes nothing.
        let results = machine.begin([(1, Wanted::Remove)]);
        let end = results[0].recv_timeout(TIMEOUT).unwrap();
        assert!(matches!(end, End::NotMade(..)), "{end:?}");
        assert_eq!(read(1), WITHOUT_DEVICE);

        assert!(matches!(machine.add(1, &endpoint(1)), End::Added));
        assert_eq!(read(1), changed(WITH_DEVICE));
        if round == 0 {
            clear(1, 0xffff);
            assert_eq!(read(1), WITH_DEVICE);
        }
        assert_eq!(read(2), WITH_DEVICE);
    }

    // The next VM gets the device from the start, and the same registers as this one.
    let restored = |state: &PciState, has_device: bool| {
        let mut root = PciRoot::new();
        for port in PORTS {
            let device = (port != 1 || has_device).then(|| endpoint(port) as _);
            root.add_hotplug_port(port, Vec::from_iter(device)).unwrap();
        }
        root.add(NO_PORT, Function::new(Constant(9))).unwrap();
        root.add_behind_port(FIXED_PORT, vec![endpoint(FIXED_PORT) as _])
            .unwrap();
        let map = AddressMap::direct_boot(2 << 20, 46).unwrap();
        root.restore(&map, state).map(|_| ())
    };
    let status = |state: &PciState, register: usize| {
        let mut functions = state.functions.iter();
        let port = functions.find(|function| function.slot == 1.into());
        let registers = &port.unwrap().registers;
        u16::from_le_bytes([registers[register], registers[register + 1]])
    };
    let with = machine.handle.pci_state().unwrap();
    assert_eq!(status(&with, SLOT_STATUS), 0x0148);
    assert_eq!(status(&state, SLOT_STATUS), 0x0040);
    restored(&with, true).unwrap();
    restored(&state, true).unwrap();
    drop(removed(&machine.remove(1)));
    let without = machine.handle.pci_state().unwrap();
    assert_eq!(status(&without, LINK_STATUS), 0x0011);
    restored(&without, false).unwrap();
    // The device that has gone is not needed, and must not be there.
    restored(&without, true).unwrap_err();
    restored(&with, false).unwrap_err();
}

/// The VM has to end if the host does not remove a BAR. The device stays in the list, and no other
/// change begins.
#[test]
fn a_bar_that_stays_ends_the_vm() {
    let machine = Machine::new();
    *machine.functions[0].operations.lock().unwrap() = Err(0);
    let results = machine.begin([(1, Wanted::Remove), (2, Wanted::Remove)]);
    for result in &results {
        let end = result.recv_timeout(TIMEOUT).unwrap();
        assert!(
            matches!(end, End::NotMade(NotMade::VmFailed, Wanted::Remove)),
            "{end:?}"
        );
    }
    let end = machine.ended.recv_timeout(TIMEOUT);
    assert_eq!(end, Ok(ControlEnd::BarNotRemoved));
    assert_eq!(machine.ended(), [1, 2]);
    let is_reported = |event| matches!(event, Event::BarNotRemoved { bar, .. } if bar.slot == PciSlot::behind_port(1, 0));
    assert!(machine.events.try_iter().any(is_reported));
    assert_eq!(machine.root.list().functions().count(), 8);
}

/// Whoever waits gets the device at the end of the VM too, and knows that something can still use it.
#[test]
fn the_end_of_the_vm_ends_a_removal() {
    let machine = Machine::new();
    machine.functions[0].busy.store(true, Ordering::SeqCst);
    let with_io = machine.remove(1);
    let list = machine.root.list();
    let with_user = machine.remove(2);
    has_no_result(&with_io);
    has_no_result(&with_user);
    machine.handle.request(ConfigChange::Reset);
    for result in [with_io, with_user] {
        assert!(removed(&result).vm_has_ended);
    }
    assert_eq!(machine.ended(), [1, 2]);
    drop(list);
    machine.functions[0].finish_io();
}

/// The limits for the events are about a device and not about its place.
#[test]
fn the_events_of_a_new_device_do_not_wait_for_those_of_the_last_one() {
    let machine = Machine::new();
    for value in 3..6 {
        drop(removed(&machine.remove(1)));
        let new = endpoint(value);
        *new.operations.lock().unwrap() = Err(0);
        assert!(matches!(machine.add(1, &new), End::Added));
        for _ in 0..2 {
            machine.set_command(at(1, 0, COMMAND), 0b100);
            machine.use_device(1);
        }
        let events = machine.events.try_iter();
        let failed = events.filter(|event| matches!(event, Event::BarFailed { .. }));
        assert_eq!(failed.count(), 1);
        *new.operations.lock().unwrap() = Ok(0);
    }
}

/// Nor is a device affected by one that did not get its place.
#[test]
fn a_refused_device_does_not_change_the_limits_for_the_events() {
    let machine = Machine::new();
    let slow_down = || {
        machine.set_command(at(1, 0, COMMAND), 0b100);
        *machine.functions[0].operations.lock().unwrap() = Err(0);
        machine.use_device(1);
        *machine.functions[0].operations.lock().unwrap() = Ok(0);
        let events = machine.events.try_iter();
        let failed = events.filter(|event| matches!(event, Event::BarFailed { .. }));
        failed.count()
    };
    assert_eq!(slow_down(), 1);
    assert_eq!(slow_down(), 0);
    let end = machine.add(1, &endpoint(3));
    let expected = NotMade::Refused(NotChanged::InUse);
    assert!(matches!(end, End::NotMade(e, _) if e == expected));
    assert_eq!(slow_down(), 0);
}

/// The devices report failures from the moment when they come until they are removed. After that, they
/// only report what is lost.
#[test]
fn a_new_device_reports_failures_and_a_removed_one_only_losses() {
    fn fail(device: &Endpoint) {
        let reporter = device.failures.get().expect("it is connected");
        reporter.report_waiting_disk("no space".into(), WaitCause::NoSpace);
        reporter.pause_for_disk();
    }
    let machine = Machine::new();
    let slot = PciSlot::behind_port(1, 0);
    let next_event = || loop {
        let event = machine.events.recv_timeout(TIMEOUT).unwrap();
        if let Event::DeviceFailed { .. } | Event::DiskWaits { .. } | Event::DiskError { .. } =
            event
        {
            return event;
        }
    };
    let writes = |waiting: &[PciSlot], dropped: &[PciSlot]| FailedWrites {
        waiting: waiting.into(),
        unknown: Vec::new(),
        dropped: dropped.into(),
    };
    let mut device = Arc::clone(&machine.functions[0]);
    let mut dropped: &[PciSlot] = &[];
    for value in 3..6 {
        let reporter = device.failures.get().expect("it is connected");
        reporter.report("broken".into());
        let event = next_event();
        assert!(
            matches!(event, Event::DeviceFailed { slot: s, .. } if s == slot),
            "{event:?}"
        );
        reporter.recovered();
        fail(&device);
        let event = next_event();
        assert!(
            matches!(event, Event::DiskWaits { slot: s, .. } if s == slot),
            "{event:?}"
        );
        assert_eq!(machine.disks.failed_writes(), writes(&[slot], dropped));
        if value == 4 {
            // Then only the later failure is a loss.
            reporter.disk_tries_again();
            reporter.disk_works();
        }
        let result = machine.remove(1);
        let removed = removed(&result);
        dropped = std::slice::from_ref(&slot);
        assert_eq!(machine.disks.failed_writes(), writes(&[], dropped));
        fail(&device);
        let event = next_event();
        assert!(
            matches!(event, Event::DiskError { slot: s, .. } if s == slot),
            "{event:?}"
        );
        assert_eq!(machine.disks.failed_writes(), writes(&[], dropped));
        drop(removed);
        device = endpoint(value);
        assert!(matches!(machine.add(1, &device), End::Added));
    }
}

/// The guest always finds a device while the port says that there is one, or it sees that this has changed
/// again.
#[test]
fn a_device_is_there_while_the_port_says_so() {
    const SLOT_STATUS: usize = 0x40 + 0x1a;
    const CHANGED: u16 = 0x0108;
    const PRESENT: u16 = 0x0040;
    let machine = Machine::new();
    let is_over = AtomicBool::new(false);
    thread::scope(|scope| {
        let reader = scope.spawn(|| {
            let status = || {
                let mut data = [0; 2];
                let _ = machine.bus.mmio_read(at(0, 1, SLOT_STATUS), &mut data);
                u16::from_le_bytes(data)
            };
            let mut found = 0_u64;
            let mut wrong = 0_u64;
            while !is_over.load(Ordering::Relaxed) {
                let clear = CHANGED.to_le_bytes();
                let _ = machine.bus.mmio_write(at(0, 1, SLOT_STATUS), &clear);
                let is_present = status() & PRESENT != 0;
                let mut vendor = [0; 2];
                let _ = machine.bus.mmio_read(at(1, 0, 0), &mut vendor);
                if is_present && status() & CHANGED == 0 {
                    found += 1;
                    wrong += u64::from(vendor == [0xff; 2]);
                }
            }
            (found, wrong)
        });
        for _ in 0..3000 {
            drop(removed(&machine.remove(1)));
            assert!(matches!(machine.add(1, &endpoint(1)), End::Added));
        }
        is_over.store(true, Ordering::Relaxed);
        let (found, wrong) = reader.join().unwrap();
        println!("found {found} times, {wrong} times not");
        assert!(found > 0);
        assert_eq!(wrong, 0);
    });
}
