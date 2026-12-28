//! Several vCPUs write to the bus master bit of the same device while its I/O is in
//! flight (S-E7).

use super::*;
use crate::address_map::PCI_CONFIG;
use crate::virtqueue::Random;

/// Limit for the test with random writes, which needs less than a second on an idle host.
const LONG_TIMEOUT: Duration = Duration::from_secs(300);

/// Two devices in the slots 1 and 2, which are bus masters with I/O in flight.
struct Machine {
    functions: [Arc<Function<Constant>>; 2],
    bus: DeviceBus,
    handle: ControlHandle,
    _ended: mpsc::Receiver<ControlEnd>,
}

impl Machine {
    fn new() -> Self {
        Self::with(|_| {})
    }

    fn with(prepare: impl FnOnce(&mut Control)) -> Self {
        let functions = [1, 2].map(|n| Function::new(Constant(n)));
        let (bus, handle, mut control) = control(functions.each_ref().map(|f| Arc::clone(f) as _));
        prepare(&mut control);
        let machine = Self {
            functions,
            bus,
            handle,
            _ended: spawn(move || control.run()),
        };
        for (function, slot) in machine.functions.iter().zip(1..) {
            function.busy.store(true, Ordering::SeqCst);
            let request = machine.send(slot, BUS_MASTER);
            assert_eq!(request.recv_timeout(TIMEOUT), Ok(Outcome::Done));
        }
        machine
    }

    /// Writes to the command register, as the guest does.
    fn write(&self, slot: u8, command: [u8; 1]) -> Option<ConfigChange> {
        let address = 1 << 31 | u32::from(slot) << 11 | COMMAND as u32;
        assert_eq!(self.bus.port_write(0xcf8, &address.to_le_bytes()), None);
        self.bus.port_write(0xcfc, &command)
    }

    /// Writes to the command register, which must be a reason for a request, and sends it.
    #[track_caller]
    fn send(&self, slot: u8, command: [u8; 1]) -> mpsc::Receiver<Outcome> {
        let change = self.write(slot, command);
        send(&self.handle, change.expect("the vCPU has to wait"))
    }

    /// Waits until the device was told so often to stop.
    fn wait_for_stops(&self, slot: u8, count: usize) {
        let function = &self.functions[usize::from(slot) - 1];
        wait_until(|| function.in_flight.lock().unwrap().len() == count);
    }

    /// Ends the I/O from before one of the stops.
    fn finish(&self, slot: u8, stop: usize) {
        let function = &self.functions[usize::from(slot) - 1];
        let io = function.in_flight.lock().unwrap().remove(stop);
        io.complete();
    }
}

#[track_caller]
fn all_wait(requests: &[mpsc::Receiver<Outcome>]) {
    thread::sleep(WATCH);
    let state = requests.iter().map(mpsc::Receiver::try_recv);
    let waiting = state.filter(|r| *r == Err(mpsc::TryRecvError::Empty));
    assert_eq!(waiting.count(), requests.len(), "a vCPU did not wait");
}

#[track_caller]
fn all_continue(requests: Vec<mpsc::Receiver<Outcome>>) {
    for request in requests {
        assert_eq!(request.recv_timeout(TIMEOUT), Ok(Outcome::Done));
    }
}

/// The registers and the layout agree already, but the vCPU is still in its instruction.
#[test]
fn the_state_is_not_taken_while_a_vcpu_waits() {
    let machine = Machine::new();
    assert!(machine.handle.pci_state().is_ok());
    let request = machine.send(1, [0]);
    machine.wait_for_stops(1, 1);
    assert_eq!(machine.handle.pci_state(), Err(PciNotSaved::Changing));
    machine.finish(1, 0);
    all_continue(vec![request]);
    assert!(machine.handle.pci_state().is_ok());

    // Another vCPU makes the control thread see the register before this one has asked for it.
    let change = machine.write(2, [0]).unwrap();
    let other = send(&machine.handle, ConfigChange::UpdatePci(Some(1.into())));
    all_continue(vec![other]);
    assert_eq!(machine.handle.pci_state(), Err(PciNotSaved::Changing));
    let request = send(&machine.handle, change);
    machine.finish(2, 0);
    all_continue(vec![request]);
    assert!(machine.handle.pci_state().is_ok());

    // Here it waits only because of the limit for slow operations.
    *machine.functions[0].operations.lock().unwrap() = Ok(100_000);
    assert_eq!(machine.functions[0].set_address(A), None);
    let request = machine.send(1, ENABLED);
    wait_until(|| read(&machine.bus, A) == 1);
    assert_eq!(machine.handle.pci_state(), Err(PciNotSaved::Changing));
    machine.handle.allow_delays(false);
    all_continue(vec![request]);
    assert!(machine.handle.pci_state().is_ok());
}

/// Another vCPU sets the bit again before the control thread has seen that it was off.
#[test]
fn a_stop_counts_although_the_bit_is_set_again() {
    for on_is_first in [false, true] {
        let machine = Machine::new();
        let mut changes = [[0], BUS_MASTER].map(|c| machine.write(1, c).unwrap());
        if on_is_first {
            changes.reverse();
        }
        let requests: Vec<_> = changes.map(|c| send(&machine.handle, c)).into();
        all_wait(&requests);
        machine.wait_for_stops(1, 1);
        machine.finish(1, 0);
        all_continue(requests);
        // The device works again, so the next stop has I/O to wait for too.
        let next = [machine.send(1, [0])];
        all_wait(&next);
        machine.wait_for_stops(1, 1);
        machine.finish(1, 0);
        all_continue(next.into());
    }
}

/// The bit is 0 already, but that does not say that the I/O has finished.
#[test]
fn a_second_stop_waits_for_the_first() {
    let machine = Machine::new();
    // The control thread does not know about the first write yet.
    let changes = [[0]; 2].map(|c| machine.write(1, c));
    let mut requests: Vec<_> = changes
        .map(|c| send(&machine.handle, c.expect("the vCPU has to wait")))
        .into();
    all_wait(&requests);
    // Now it does.
    machine.wait_for_stops(1, 1);
    requests.push(machine.send(1, [0]));
    all_wait(&requests);
    // Other registers and other devices have nothing to do with it.
    assert_eq!(machine.functions[0].write(0x3c, &[5]), None);
    all_continue(vec![send(
        &machine.handle,
        ConfigChange::UpdatePci(Some(2.into())),
    )]);
    machine.finish(1, 0);
    all_continue(requests);
    // There is nothing left to wait for.
    assert_eq!(machine.write(1, [0]), None);
}

/// Stop, start and stop again, so that two groups of I/O are in flight.
#[test]
fn a_vcpu_waits_for_all_earlier_io_of_its_device() {
    for first in [0, 1] {
        let machine = Machine::new();
        let mut requests = Vec::new();
        for (command, stops) in [([0], 1), (BUS_MASTER, 1), ([0], 2)] {
            requests.push(machine.send(1, command));
            machine.wait_for_stops(1, stops);
            // A request that changes nothing shows that the last one was handled.
            all_continue(vec![send(
                &machine.handle,
                ConfigChange::UpdatePci(Some(2.into())),
            )]);
        }
        all_wait(&requests);
        machine.finish(1, first);
        if first == 0 {
            // The first request has nothing to do with the I/O that began after it. The second may
            // have come after the third, because each has its own thread.
            all_continue(vec![requests.remove(0)]);
            all_wait(&requests[1..]);
        } else {
            all_wait(&requests);
        }
        machine.finish(1, 0);
        all_continue(requests);
    }
}

#[test]
fn each_vcpu_waits_only_for_its_device() {
    for slots in [[1, 2], [2, 1]] {
        let machine = Machine::new();
        let [first, second] = slots.map(|slot| {
            let request = machine.send(slot, [0]);
            machine.wait_for_stops(slot, 1);
            request
        });
        let mut requests = vec![first, second];
        all_wait(&requests);
        // In the order in which they began, and in the other one.
        for slot in [1, 2] {
            machine.finish(slot, 0);
            let index = usize::from(requests.len() == 2 && slots[1] == slot);
            all_continue(vec![requests.remove(index)]);
            all_wait(&requests);
        }
    }
}

/// The events come from the running control thread, for each device on its own.
#[test]
fn slow_io_of_each_device_is_reported_once() {
    let (sender, events) = mpsc::channel();
    let machine = Machine::with(|control| {
        control.io_timeout = Duration::from_millis(20);
        control.on_event(move |event| sender.send(event).unwrap());
    });
    let mut requests = Vec::new();
    for slot in [1, 2] {
        requests.push(machine.send(slot, [0]));
        // The time until the next event of the same device is longer than this.
        const { assert!(EVENT_INTERVAL.as_secs() > TIMEOUT.as_secs()) };
        let event = events.recv_timeout(TIMEOUT);
        assert_eq!(event, Ok(Event::IoNotFinished { slot: slot.into() }));
    }
    all_wait(&requests);
    assert_eq!(events.try_recv(), Err(mpsc::TryRecvError::Empty));
    machine.finish(1, 0);
    machine.finish(2, 0);
    all_continue(requests);
}

/// A device that begins I/O all the time while it may, and while no vCPU waits for a stop.
/// The oldest ends first.
struct Streaming {
    space: Mutex<ConfigSpace>,
    io: Mutex<Stream>,
}

#[derive(Default)]
struct Stream {
    enabled: bool,
    begun: u64,
    ended: u64,
    /// Each waits until so much I/O has ended.
    waiting: Vec<(u64, IoCompletion)>,
}

impl Stream {
    fn complete(&mut self) {
        let ended = self.ended;
        for (_, io) in self.waiting.extract_if(.., |(count, _)| *count <= ended) {
            io.complete();
        }
    }
}

impl Streaming {
    /// Begins or ends some I/O.
    fn step(&self, random: &mut Random) {
        let mut io = self.io.lock().unwrap();
        let may_begin = io.enabled && io.waiting.is_empty();
        if may_begin && io.begun < io.ended + 4 && random.one_in(2) {
            io.begun += 1;
        } else if io.begun > io.ended {
            io.ended += 1;
            io.complete();
        }
    }
}

impl PciFunction for Streaming {
    fn config_read(&self, offset: usize, data: &mut [u8]) {
        self.space.config_read(offset, data);
    }
    fn config_write(&self, offset: usize, data: &[u8]) -> Option<ConfigChange> {
        self.space.config_write(offset, data)
    }
    fn decoding(&self) -> Decoding {
        self.space.decoding()
    }
    fn bus_master_enabled(&self, _: &mut SlowOperations) {
        self.io.lock().unwrap().enabled = true;
    }
    fn bus_master_disabled(&self, _: &mut SlowOperations, completion: IoCompletion) {
        let mut io = self.io.lock().unwrap();
        io.enabled = false;
        let begun = io.begun;
        io.waiting.push((begun, completion));
        io.complete();
    }

    fn stop(&self, stopped: StopCompletion) {
        stopped.complete();
    }

    fn resume(&self, _: &mut SlowOperations) {}

    fn oldest_io(&self) -> Option<Instant> {
        None
    }
}

/// When a write of 0 returns, everything that had begun before it has ended.
#[test]
fn no_stop_of_four_vcpus_returns_too_early() {
    stop_from_four_vcpus(false);
}

/// The same for a function and its root port, which are written in any order.
#[test]
fn no_stop_of_a_root_port_returns_too_early() {
    stop_from_four_vcpus(true);
}

fn stop_from_four_vcpus(behind_port: bool) {
    const VCPUS: u64 = 4;
    /// The vCPUs continue until this number of stops had I/O to wait for,
    const STOPS: u64 = 1000;
    /// or until this time is over and there were enough of them. With one CPU, all of them
    /// need minutes.
    const TIME: Duration = Duration::from_secs(10);
    const ENOUGH_STOPS: u64 = 50;
    const FUNCTION: u64 = 1 << 20;
    const SLOT_1: u64 = 1 << 15;
    let mut space = ConfigSpace::new(&Identity::default());
    if behind_port {
        space.make_express(ExpressKind::Endpoint);
    }
    let device = Arc::new(Streaming {
        space: Mutex::new(space),
        io: Mutex::default(),
    });
    let map = AddressMap::direct_boot(2 << 20, 46).unwrap();
    let mut root = PciRoot::new();
    let places = if behind_port {
        root.add_behind_port(1, vec![Arc::clone(&device) as _])
            .unwrap();
        [SLOT_1, FUNCTION]
    } else {
        root.add(1, Arc::clone(&device) as _).unwrap();
        [SLOT_1; 2]
    };
    root.configure(&map).unwrap();
    let (bus, mut editor) = DeviceBus::new(map);
    root.attach(&mut editor).unwrap();
    let (handle, control) = Control::new(editor);
    spawn(move || control.run());

    let finished = Arc::new(AtomicBool::new(false));
    let (for_io, stop) = (Arc::clone(&device), Arc::clone(&finished));
    let io_thread = spawn(move || {
        let mut random = Random(99);
        while !stop.load(Ordering::SeqCst) {
            for_io.step(&mut random);
            thread::yield_now();
        }
    });
    let stops = Arc::new(AtomicU64::new(0));
    let start = Instant::now();
    let vcpus: Vec<_> = (0..VCPUS)
        .map(|vcpu| {
            let (bus, handle, device) = (bus.clone(), handle.clone(), Arc::clone(&device));
            let stops = Arc::clone(&stops);
            spawn(move || {
                let mut random = Random(vcpu + 1);
                let mut early = 0;
                loop {
                    let stops_now = stops.load(Ordering::SeqCst);
                    let is_late = start.elapsed() >= TIME;
                    if stops_now >= STOPS || is_late && stops_now >= ENOUGH_STOPS {
                        break;
                    }
                    let command = [[0], BUS_MASTER][random.within(0..2) as usize];
                    let place = places[random.within(0..2) as usize];
                    let (begun, busy) = {
                        let io = device.io.lock().unwrap();
                        (io.begun, io.ended < io.begun)
                    };
                    let address = PCI_CONFIG.start() + place + COMMAND as u64;
                    if let Some(change) = bus.mmio_write(address, &command) {
                        assert_eq!(handle.request(change), Outcome::Done);
                    }
                    let ended = device.io.lock().unwrap().ended;
                    if command == [0] {
                        stops.fetch_add(busy.into(), Ordering::SeqCst);
                        early += u32::from(ended < begun);
                    }
                }
                early
            })
        })
        .collect();
    let results = vcpus
        .into_iter()
        .map(|v| v.recv_timeout(LONG_TIMEOUT).unwrap());
    let early: u32 = results.sum();
    finished.store(true, Ordering::SeqCst);
    io_thread.recv_timeout(TIMEOUT).unwrap();
    let stops = stops.load(Ordering::SeqCst);
    println!("{stops} stops during I/O in {:?}", start.elapsed());
    assert_eq!(early, 0, "of {stops} stops during I/O");
}
