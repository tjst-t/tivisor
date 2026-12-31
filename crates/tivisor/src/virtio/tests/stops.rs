//! Stops of all devices, as when the VM is saved. The test is also the only vCPU, so the
//! guest does nothing while the devices are stopped, unless a test says so.

use std::collections::{BTreeMap, VecDeque};
use std::sync::mpsc::{Receiver, channel};

use super::requests::{LoneDisk, lone_disk};
use super::*;
use crate::devices::{NotStopped, StoppedDevices, Unfinished};
use crate::host_work::{HostWork, StopCompletion, StopResult, Wake};
use crate::pci::PciFunction;
use crate::virtqueue::{Position, QueueState, Random};

pub(super) const RUNNING: u8 = ACKNOWLEDGE | DRIVER | FEATURES_OK | DRIVER_OK;
/// A limit for stops that must fail. The result does not depend on it.
pub(super) const SHORT: Duration = Duration::from_millis(20);

/// A disk, whose I/O the test controls, and an entropy device.
pub(super) fn two_devices() -> (Machine, Arc<DiskState>, Devices) {
    let (disk, state) = Disk::device();
    let (machine, devices) = Machine::with_devices([disk, rng()]);
    (machine, state, devices)
}

/// What the guest and the devices can see and change.
fn snapshot(machine: &Machine) -> Vec<u8> {
    let mut ram = vec![0; 8 * QUEUE_RAM as usize];
    machine.memory.read(QUEUES, &mut ram).unwrap();
    ram
}

/// Watches that nothing works for a moment.
#[track_caller]
pub(super) fn assert_quiet(machine: &Machine) {
    assert_quiet_during(machine, &[SLOT, SLOT + 1], || {});
}

/// Watches for a moment that the devices in these slots do not work, while `act` can use the
/// others. A running device may write to its rings and send interrupts at any time, also without
/// a request.
#[track_caller]
pub(super) fn assert_quiet_during(machine: &Machine, slots: &[u8], act: impl FnOnce()) {
    const LEN: usize = 4 * QUEUE_RAM as usize;
    let messages = |slot: u8| -> Vec<u32> {
        let log = &machine.logs[usize::from(slot - SLOT)];
        let messages = log.messages.lock().unwrap();
        messages.iter().map(|m| m.data).collect()
    };
    let ram = snapshot(machine);
    let before: Vec<_> = slots.iter().map(|&slot| messages(slot)).collect();
    act();
    std::thread::sleep(WATCH);
    let new_ram = snapshot(machine);
    for (&slot, before) in slots.iter().zip(before) {
        let start = usize::from(slot - SLOT) * LEN;
        let changes: Vec<_> = (start..start + LEN)
            .filter(|&at| ram[at] != new_ram[at])
            .map(|at| {
                let address = QUEUES + at as u64;
                format!("{address:#x}: {:#x} -> {:#x}", ram[at], new_ram[at])
            })
            .collect();
        let first = &changes[..changes.len().min(16)];
        assert!(
            changes.is_empty(),
            "RAM of slot {slot} changed in {} bytes: {first:?}",
            changes.len()
        );
        assert_eq!(messages(slot), before, "slot {slot} sent an interrupt");
    }
}

pub(super) fn unfinished(result: Result<StoppedDevices, NotStopped>) -> Vec<Unfinished> {
    match result {
        Err(NotStopped::Unfinished(list)) => list,
        other => panic!("{other:?}"),
    }
}

pub(super) type GuestParts = (DriverQueue, VecDeque<u16>, usize, usize);

/// The driver of a disk. It knows which requests the device has.
pub(super) struct Guest<'a> {
    pub(super) device: Device<'a>,
    pub(super) queue: DriverQueue,
    free: VecDeque<u16>,
    pub(super) offered: usize,
    pub(super) returned: usize,
}

impl<'a> Guest<'a> {
    pub(super) fn new(device: Device<'a>) -> Self {
        let queue = device.start();
        let free = (0..queue.size).collect();
        Self {
            device,
            queue,
            free,
            offered: 0,
            returned: 0,
        }
    }

    /// What the driver knows. It stays the same if the VM moves.
    pub(super) fn into_parts(self) -> GuestParts {
        (self.queue, self.free, self.offered, self.returned)
    }

    /// The same driver in another VM, which has a copy of the RAM.
    pub(super) fn from_parts(device: Device<'a>, parts: GuestParts) -> Self {
        let (queue, free, offered, returned) = parts;
        Self {
            device,
            queue: queue.moved(device.machine),
            free,
            offered,
            returned,
        }
    }

    pub(super) fn offer(&mut self, count: usize) {
        for _ in 0..count {
            let Some(head) = self.free.pop_front() else {
                break;
            };
            let buffer = self.queue.buffer(head);
            self.device.machine.memory.guest_write(buffer, &[0; 4]);
            self.queue.offer_buffer(head, 64);
            self.offered += 1;
        }
        self.device.notify(0);
    }

    /// Takes the requests that the device has returned.
    pub(super) fn collect(&mut self) {
        while self.queue.used_index() != self.queue.next_used {
            let (head, len) = self.queue.wait_for_used();
            let head = head as u16;
            assert!(!self.free.contains(&head), "{head} was returned twice");
            assert_eq!(len, 4);
            assert_eq!(self.queue.read_buffer(head), *b"done");
            self.free.push_back(head);
            self.returned += 1;
        }
    }

    /// Returns when nothing is missing.
    pub(super) fn finish(&mut self, state: &DiskState) {
        wait_until("all requests", || {
            (0..state.in_flight()).for_each(|_| state.finish_one());
            self.collect();
            self.returned == self.offered
        });
        assert_eq!(state.begun.load(Ordering::SeqCst), self.offered, "repeated");
    }
}

/// When the synchronization was broken on purpose, 34 stops or fewer were enough to find it. On
/// a busy host, there are about 10 per second.
///
/// No request goes back to the queue here, because those that wait for a limit begin when the
/// device stops. `moves_lose_and_repeat_no_request`,
/// `requests_that_were_put_back_begin_again_in_the_new_vm` and
/// `results_without_bus_master_can_be_saved` test requests that go back.
#[test]
fn stops_lose_and_repeat_no_request() {
    stop_and_continue(500);
}

#[test]
#[ignore = "takes minutes"]
fn stops_lose_and_repeat_no_request_long() {
    stop_and_continue(10_000);
}

/// Requests wait for a limit, are in flight or were not taken when the devices stop.
fn stop_and_continue(rounds: usize) {
    let (machine, state, mut devices) = two_devices();
    let ending = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let kernel = scope.spawn(|| {
            let mut random = Random(1);
            while !ending.load(Ordering::SeqCst) {
                if state.in_flight() > 0 {
                    state.finish_one();
                }
                (0..random.within(0..20)).for_each(|_| std::thread::yield_now());
            }
        });
        let end = OnDrop(|| ending.store(true, Ordering::SeqCst));
        let random = &mut Random(2);
        let mut guest = Guest::new(machine.first());
        let mut other = machine.device(SLOT + 1).start();
        let mut kinds = [0; 2];
        for round in 0..rounds {
            // On a busy host, the threads may never leave requests, or always. So these rounds
            // do not depend on them.
            let leaves = [Some(false), Some(true)].get(round % 50).copied().flatten();
            if let Some(leaves) = leaves {
                state.limited.store(false, Ordering::SeqCst);
                guest.device.notify(0);
                wait_until("all requests", || {
                    guest.collect();
                    guest.returned == guest.offered
                });
                state.held.store(leaves, Ordering::SeqCst);
                // A turn that began before that could still take the next requests.
                let turns = state.turns.load(Ordering::SeqCst);
                guest.device.notify(0);
                wait_until("another turn", || {
                    state.turns.load(Ordering::SeqCst) > turns
                });
                guest.offer(2 * usize::from(leaves));
            } else {
                state.limited.store(random.one_in(2), Ordering::SeqCst);
                guest.offer(random.within(0..5) as usize);
            }
            other.offer_buffer(0, 64);
            machine.device(SLOT + 1).notify(0);
            (0..random.within(0..10)).for_each(|_| std::thread::yield_now());
            let before = guest.queue.next_used;
            let stopped = devices.stop(TIMEOUT).unwrap();
            assert_eq!(state.in_flight(), 0);
            assert!(state.waiting.lock().unwrap().is_empty());
            // The queues have returned everything that has ended (S-Q9).
            let states = machine.functions[0].queue_states();
            assert_eq!(states[0].as_ref().unwrap().ended, []);
            let ram = (round % 16 == 0).then(|| snapshot(&machine));
            // The guest hears of every result.
            guest.collect();
            let interrupts = guest.device.messages();
            assert!(interrupts.iter().all(|&data| data == 0x41));
            assert!(guest.queue.next_used == before || !interrupts.is_empty());
            let left = guest.free.len() < 8;
            kinds[usize::from(left)] += 1;
            assert!(leaves.is_none_or(|leaves| leaves == left));
            if let Some(ram) = ram {
                (0..100).for_each(|_| std::thread::yield_now());
                assert!(snapshot(&machine) == ram, "RAM changed during a stop");
            }
            state.held.store(false, Ordering::SeqCst);
            drop(stopped);
            if other.used_index() != other.next_used {
                other.wait_for_used();
            }
        }
        state.limited.store(false, Ordering::SeqCst);
        machine.first().notify(0);
        // From now on, only this thread ends I/O.
        drop(end);
        kernel.join().unwrap();
        guest.finish(&state);
        println!("without and with requests: {kinds:?}");
        assert!(!kinds.contains(&0), "{kinds:?}");
    });
}

/// Whatever else is asked of a stopped device, it does not touch RAM and sends nothing.
#[test]
fn a_stopped_device_does_nothing() {
    let (machine, state, mut devices) = two_devices();
    state.immediate.store(true, Ordering::SeqCst);
    let device = machine.first();
    let mut queue = device.start();
    // This interrupt waits because of the mask.
    let mask = pci::VECTOR_TABLE + 16 + 12;
    device.write32(mask, 1);
    queue.offer_buffer(0, 64);
    device.notify(0);
    queue.wait_for_used();
    let stopped = devices.stop(TIMEOUT).unwrap();
    assert_eq!(device.messages(), [0; 0]);
    device.write32(mask, 0);
    queue.offer_buffer(1, 64);
    device.notify(0);
    device.config_write(COMMAND, MEMORY);
    device.enable_pci();
    assert_quiet(&machine);
    assert_eq!(device.messages(), [0; 0]);
    assert_eq!(device.read32(pci::PENDING_BITS), 0b10);
    assert_eq!(device.status(), RUNNING);
    drop(stopped);
    assert_eq!(queue.wait_for_used(), (1, 0));
    wait_until("the interrupts", || !device.messages().is_empty());
}

/// The driver resets the device and starts it again, as far as that is possible.
#[test]
fn a_start_waits_until_the_devices_continue() {
    let (machine, state, mut devices) = two_devices();
    let device = machine.first();
    let mut guest = Guest::new(device);
    state.limited.store(true, Ordering::SeqCst);
    guest.offer(2);
    wait_until("the requests", || state.waiting.lock().unwrap().len() == 2);
    device.config_write(COMMAND, MEMORY);
    let stopped = devices.stop(TIMEOUT).unwrap();
    device.reset();
    assert_eq!(*state.features.lock().unwrap(), None);
    state.limited.store(false, Ordering::SeqCst);
    let mut queue = device.start();
    machine.memory.guest_store_u16(queue.used(), 0x5555);
    queue.offer_buffer(3, 64);
    device.notify(0);
    assert_quiet(&machine);
    assert_eq!(*state.features.lock().unwrap(), None);
    drop(stopped);
    wait_until("the request", || state.in_flight() == 1);
    state.finish_one();
    assert_eq!(queue.wait_for_used(), (3, 4));
    assert_eq!(state.progress(), (1, 1), "an old request began");
}

/// One device does not stop in time. All continue, however often that is tried.
#[test]
fn devices_continue_if_one_does_not_stop() {
    let (disk, state) = Disk::device();
    let (other, other_state) = Disk::device();
    let (machine, mut devices) = Machine::with_devices([disk, other, rng()]);
    let mut guest = Guest::new(machine.first());
    let mut other = Guest::new(machine.device(SLOT + 1));
    let start = Instant::now();
    guest.offer(1);
    wait_until("the request", || state.in_flight() == 1);
    let begun = Instant::now();
    guest.offer(2);
    wait_until("the requests", || state.in_flight() == 3);
    // These requests go back to the queue, or begin because of the stop.
    other_state.limited.store(true, Ordering::SeqCst);
    let mut random = machine.device(SLOT + 2).start();
    for round in 0..20 {
        if round % 2 == 0 {
            other.offer(3);
        }
        let list = unfinished(devices.stop(SHORT));
        let slots: Vec<_> = list.iter().map(|device| device.slot).collect();
        assert!(
            slots.starts_with(&[SLOT.into()]) && slots.len() <= 2,
            "{slots:?}"
        );
        let since = list[0].since.unwrap();
        assert!(start <= since && since <= begun);
        let error = NotStopped::Unfinished(list).to_string();
        assert!(error.contains("PCI slot 1 ("), "{error}");
        machine.device(SLOT + 2).read_random(&mut random);
        let count = other_state.in_flight();
        (0..count).for_each(|_| other_state.finish_one());
        other.collect();
    }
    other_state.limited.store(false, Ordering::SeqCst);
    machine.device(SLOT + 1).notify(0);
    other.finish(&other_state);
    // The first device takes new requests too.
    guest.offer(2);
    wait_until("the requests", || state.in_flight() == 5);
    guest.finish(&state);
    drop(devices.stop(TIMEOUT).unwrap());
}

/// The thread that waits for the I/O panics. The kernel could still use the RAM, so the device
/// never stops.
#[test]
fn a_device_with_lost_io_does_not_stop() {
    let (machine, state, mut devices) = two_devices();
    let mut guest = Guest::new(machine.first());
    guest.offer(2);
    wait_until("the requests", || state.in_flight() == 2);
    let (_, io) = state.in_flight.lock().unwrap().remove(0);
    let lost = std::thread::spawn(move || {
        let _io = io;
        panic!("expected in this test");
    });
    assert!(lost.join().is_err());
    state.finish_one();
    assert_eq!(guest.queue.wait_for_used(), (1, 4));
    for _ in 0..2 {
        let list = unfinished(devices.stop(SHORT));
        assert!(matches!(
            list[..],
            [Unfinished {
                slot: PCI_SLOT,
                since: Some(_)
            }]
        ));
    }
}

/// How a test ends a request.
#[derive(Debug, Clone, Copy, PartialEq)]
enum IoResult {
    /// The kernel has written to the buffer itself.
    Direct,
    /// The kernel has written to memory of the VMM.
    Copied,
    /// The kernel has read less than was asked for, and then failed.
    Short,
    Failed,
}

impl IoResult {
    const DATA: usize = 63;

    /// Data, the status byte after it, and the length for the guest.
    fn expected(self) -> ([u8; 64], u32) {
        let (len, status, used) = match self {
            Self::Direct | Self::Copied => (Self::DATA, 0, 64),
            Self::Short => (10, 1, 10),
            Self::Failed => (0, 1, 0),
        };
        let mut data = [0; 64];
        data[..len].fill(0xa0 | self as u8);
        data[Self::DATA] = status;
        (data, used)
    }

    /// What a thread for I/O does.
    fn finish(self, mut io: IoInFlight) {
        let (data, used_len) = self.expected();
        let len = data.iter().take(Self::DATA).filter(|&&b| b != 0).count();
        let request = io.parts().0;
        let written = 0..len as u64;
        if self == Self::Copied {
            request.write(0, &data[..len]).unwrap();
        } else {
            let buffers = request.kernel_writes(0, Self::DATA as u64, 8).unwrap();
            let mut left = &data[..len];
            for range in buffers.ranges() {
                let (now, later) = left.split_at(left.len().min(range.iov_len));
                // SAFETY: the range is RAM of the guest, and the request exists.
                unsafe {
                    std::ptr::copy_nonoverlapping(now.as_ptr(), range.iov_base.cast(), now.len());
                };
                left = later;
            }
        }
        request
            .write(Self::DATA as u64, &data[Self::DATA..])
            .unwrap();
        let written = match self {
            Self::Direct => Written::Ranges(std::slice::from_ref(&written)),
            Self::Copied => Written::Ranges(&[]),
            Self::Short | Self::Failed => Written::Unknown,
        };
        io.finish(written, used_len);
    }
}

/// The guest forbids access to RAM while requests are in flight, and does not allow it again.
/// The devices stop, and what is saved is enough for the guest to get every result.
#[test]
fn results_without_bus_master_can_be_saved() {
    const RESULTS: [IoResult; 4] = [
        IoResult::Direct,
        IoResult::Copied,
        IoResult::Short,
        IoResult::Failed,
    ];
    for then in ["enable while stopped", "enable later", "restore"] {
        let (machine, state, mut devices) = two_devices();
        let device = machine.first();
        let mut queue = device.start();
        (0..4).for_each(|head| queue.offer_buffer(head, 64));
        device.notify(0);
        wait_until("the requests", || state.in_flight() == 4);
        // These two wait for something else.
        state.limited.store(true, Ordering::SeqCst);
        (4..6).for_each(|head| queue.offer_buffer(head, 64));
        device.notify(0);
        wait_until("the others", || state.waiting.lock().unwrap().len() == 2);
        std::thread::scope(|scope| {
            let write = scope.spawn(|| machine.first().config_write(COMMAND, MEMORY));
            // Before that, the device thread can still write to the used ring.
            device.wait_for_stop_during_io();
            machine.memory.start_recording();
            let _ = machine.memory.take_changed_pages();
            // In another order than they came.
            for (index, position) in [(2, 2), (0, 0), (3, 1), (1, 0)] {
                let (_, io) = state.in_flight.lock().unwrap().remove(position);
                RESULTS[index].finish(io);
            }
            write.join().unwrap();
        });
        // The record has the pages of the results, which are all in the buffers.
        let changed = machine.memory.take_changed_pages();
        let pages: Vec<_> = changed.iter().flat_map(|c| c.addresses()).collect();
        assert_eq!(
            pages,
            [queue.buffer(0)],
            "the used ring is at {:#x}",
            queue.used()
        );
        let stopped = devices.stop(TIMEOUT).unwrap();
        assert_eq!(queue.used_index(), 0);
        assert_eq!(device.messages(), [0; 0]);
        let states = machine.functions[0].queue_states();
        let position = Position {
            next_available: 4,
            next_used: 0,
        };
        let expected = QueueState {
            position,
            put_back: vec![],
            ended: vec![(2, 10), (0, 64), (3, 0), (1, 64)],
        };
        assert_eq!(states, [Some(expected), None]);
        // Exists until the results are checked.
        let _new;
        if then == "restore" {
            let mut moved = moves::restore(&Saved::of(&machine));
            queue = queue.moved(&moved.machine);
            moved.restored.resume_for_test();
            assert_quiet(&moved.machine);
            // Another stop does not write the results either.
            drop(moved.devices.stop(TIMEOUT).unwrap());
            assert_eq!(queue.used_index(), 0);
            moved.machine.first().enable_pci();
            // The device takes the others again.
            wait_until("the others", || moved.state.in_flight() == 2);
            _new = Some((moved.machine, moved.state));
        } else if then == "enable later" {
            drop(stopped);
            assert_quiet(&machine);
            device.enable_pci();
        } else {
            device.enable_pci();
            assert_quiet(&machine);
            assert_eq!(queue.used_index(), 0);
            drop(stopped);
        }
        let results: BTreeMap<_, _> = (0..4).map(|_| queue.wait_for_used()).collect();
        for (head, result) in (0..).zip(RESULTS) {
            let (data, len) = result.expected();
            assert_eq!(results[&u32::from(head)], len, "{result:?}");
            assert_eq!(queue.read_buffer(head), data, "{result:?}");
        }
        assert_eq!(queue.used_index(), 4);
    }
}

/// A stop on another thread, which waits for a request that is in flight.
fn stop_waits<'s>(
    scope: &'s std::thread::Scope<'s, '_>,
    mut devices: Devices,
    state: &DiskState,
) -> Receiver<Option<NotStopped>> {
    let (sender, result) = channel();
    let stops = state.stops.load(Ordering::SeqCst);
    scope.spawn(move || sender.send(devices.stop(TIMEOUT * 5).err()));
    wait_until("the stop", || state.stops.load(Ordering::SeqCst) != stops);
    result
}

/// The stop waits without a lock that anybody else needs.
#[test]
fn a_stop_that_waits_delays_nothing_else() {
    let (machine, state, devices) = two_devices();
    let device = machine.first();
    let mut guest = Guest::new(device);
    guest.offer(1);
    wait_until("the request", || state.in_flight() == 1);
    std::thread::scope(|scope| {
        let result = stop_waits(scope, devices, &state);
        assert_eq!(device.status(), RUNNING);
        assert_eq!(device.config_read(COMMAND) & BUS_MASTER, BUS_MASTER);
        // The control thread moves the BAR of another device.
        machine.device(SLOT + 1).move_bar();
        machine.device(SLOT + 1).enable_pci();
        // The reset waits for the I/O like the stop.
        let reset = scope.spawn(|| machine.first().set_status(0));
        device.wait_for_reset_during_io();
        std::thread::sleep(WATCH);
        assert!(!reset.is_finished());
        assert!(result.try_recv().is_err());
        state.finish_one();
        reset.join().unwrap();
        assert_eq!(result.recv_timeout(TIMEOUT), Ok(None));
    });
    assert_eq!(device.status(), 0);
    assert_eq!(guest.queue.used_index(), 0);
}

/// The operator ends or resets the VM. In both cases the devices are gone.
#[test]
fn the_vm_can_end_during_a_stop() {
    // While the stop waits.
    let (machine, state, devices) = two_devices();
    Guest::new(machine.first()).offer(1);
    wait_until("the request", || state.in_flight() == 1);
    std::thread::scope(|scope| {
        let result = stop_waits(scope, devices, &state);
        assert_eq!(machine.end().0, ControlEnd::Unused);
        assert_eq!(result.recv_timeout(TIMEOUT), Ok(Some(NotStopped::Ended)));
    });
    state.finish_one();

    // After it.
    let (machine, _, mut devices) = two_devices();
    machine.first().start();
    let stopped = devices.stop(TIMEOUT).unwrap();
    let log = Arc::downgrade(&machine.logs[0]);
    let start = Instant::now();
    let (end, memory) = machine.end();
    println!("the VM ended after {:?}", start.elapsed());
    assert_eq!(end, ControlEnd::Unused);
    // The stop keeps nothing.
    assert_eq!(Arc::strong_count(&memory), 1);
    assert!(log.upgrade().is_none());
    drop(stopped);
    assert_eq!(devices.stop(TIMEOUT).err(), Some(NotStopped::Ended));
}

/// The queues of the device do not exist any more, but its I/O does.
#[test]
fn a_device_that_has_failed_waits_for_its_io() {
    let (machine, state, mut devices) = two_devices();
    let mut guest = Guest::new(machine.first());
    guest.offer(1);
    wait_until("the request", || state.in_flight() == 1);
    state.panic_in("process");
    machine.first().notify(0);
    wait_until("the failure", || {
        machine.first().status() & NEEDS_RESET != 0
    });
    let list = unfinished(devices.stop(SHORT));
    assert_eq!(list.len(), 1);
    state.finish_one();
    let stopped = devices.stop(TIMEOUT).unwrap();
    assert!(machine.functions[0].queue_states().is_empty());
    drop(stopped);
    assert_eq!(guest.queue.used_index(), 0);
}

/// A backend with a bug ends as a failure of its device. The stop succeeds.
#[test]
fn a_bug_during_the_stop_is_a_failure_of_the_device() {
    for forgets in [false, true] {
        let (machine, state, mut devices) = two_devices();
        let device = machine.first();
        let mut guest = Guest::new(device);
        state.limited.store(true, Ordering::SeqCst);
        guest.offer(1);
        wait_until("the request", || state.waiting.lock().unwrap().len() == 1);
        if forgets {
            state.waiting.lock().unwrap().clear();
        } else {
            state.panic_in("stop");
        }
        let stopped = devices.stop(TIMEOUT).unwrap();
        assert_eq!(device.status(), RUNNING | NEEDS_RESET);
        drop(stopped);
        // A reset helps.
        state.panic_in(None);
        state.limited.store(false, Ordering::SeqCst);
        device.reset();
        let mut guest = Guest::new(device);
        guest.offer(1);
        guest.finish(&state);
        let mut other = machine.device(SLOT + 1).start();
        machine.device(SLOT + 1).read_random(&mut other);
    }
}

/// The last I/O ends during the stop, but its interrupt cannot be sent because of a bug.
#[test]
fn a_bug_at_the_end_of_the_stop_is_a_failure_of_the_device() {
    let (machine, state, mut devices) = two_devices();
    let device = machine.first();
    let mut guest = Guest::new(device);
    guest.offer(1);
    wait_until("the request", || state.in_flight() == 1);
    let stopped = std::thread::scope(|scope| {
        let stop = scope.spawn(|| devices.stop(TIMEOUT));
        wait_until("the stop", || state.stops.load(Ordering::SeqCst) == 1);
        machine.logs[0].panic_in_send.store(true, Ordering::SeqCst);
        state.finish_one();
        stop.join().unwrap().unwrap()
    });
    assert_eq!(device.status(), RUNNING | NEEDS_RESET);
    machine.logs[0].panic_in_send.store(false, Ordering::SeqCst);
    drop(stopped);
    // A reset helps.
    device.reset();
    let mut guest = Guest::new(device);
    guest.offer(1);
    wait_until("the next request", || state.in_flight() == 1);
    state.finish_one();
    assert_eq!(guest.queue.wait_for_used(), (0, 4));
}

/// There is one guest, so only one can save it at a time.
#[test]
fn only_one_caller_can_stop_the_devices() {
    let (machine, state, mut devices) = two_devices();
    let mut others = machine.others.lock().unwrap();
    let mut guest = Guest::new(machine.first());
    for round in 0..2 {
        guest.offer(1);
        wait_until("the request", || state.in_flight() == 1);
        std::thread::scope(|scope| {
            let stops = state.stops.load(Ordering::SeqCst);
            let first = scope.spawn(|| devices.stop(TIMEOUT));
            wait_until("the stop", || state.stops.load(Ordering::SeqCst) != stops);
            assert_eq!(others.stop(TIMEOUT).err(), Some(NotStopped::InUse));
            state.finish_one();
            let stopped = first.join().unwrap().unwrap();
            assert_eq!(others.stop(TIMEOUT).err(), Some(NotStopped::InUse));
            // The first stop is still valid.
            guest.offer(1);
            assert_quiet(&machine);
            assert_eq!(state.in_flight(), 0);
            drop(stopped);
        });
        // The devices continue, also if the last stop did not succeed.
        guest.finish(&state);
        guest.offer(1);
        wait_until("the request", || state.in_flight() == 1);
        if round == 0 {
            assert_eq!(unfinished(devices.stop(SHORT)).len(), 1);
        }
        guest.finish(&state);
        drop(others.stop(TIMEOUT).unwrap());
    }
}

/// When the stop returns, the guest has everything that ended until then (S-Q9). Whatever the
/// device still had in its lists would have to be saved.
#[test]
fn results_are_in_the_queue_when_the_stop_returns() {
    let (machine, state, devices) = two_devices();
    let mut guest = Guest::new(machine.first());
    guest.offer(3);
    wait_until("the requests", || state.in_flight() == 3);
    std::thread::scope(|scope| {
        let (sender, result) = channel();
        let stops = state.stops.load(Ordering::SeqCst);
        let (machine, state) = (&machine, &state);
        scope.spawn(move || {
            let mut devices = devices;
            let stopped = devices.stop(TIMEOUT).unwrap();
            let states = machine.functions[0].queue_states();
            sender.send((states, machine.first().messages())).unwrap();
            drop(stopped);
        });
        wait_until("the stop", || state.stops.load(Ordering::SeqCst) != stops);
        (0..3).for_each(|_| state.finish_one());
        let (states, messages) = result.recv_timeout(TIMEOUT).unwrap();
        let position = Position {
            next_available: 3,
            next_used: 3,
        };
        let expected = QueueState {
            position,
            ..QueueState::default()
        };
        assert_eq!(states, [Some(expected), None]);
        assert!(messages.iter().all(|&data| data == 0x41));
        assert!(!messages.is_empty());
    });
    guest.finish(&state);
}

/// Requests whose I/O failed stay in the queue until the host works again (S-J5). In the
/// meantime the device can stop and continue, or be reset.
#[test]
fn failed_requests_stay_during_stops_and_resets() {
    for (reset, bus_master) in [(false, true), (false, false), (true, true), (true, false)] {
        let (machine, state, mut devices) = two_devices();
        let device = machine.first();
        let mut guest = Guest::new(device);
        guest.offer(4);
        wait_until("the requests", || state.in_flight() == 4);
        if bus_master {
            state.fail_one();
            state.finish_one();
            // These two end while the device stops.
            std::thread::scope(|scope| {
                let result = {
                    let (sender, result) = channel();
                    let stops = state.stops.load(Ordering::SeqCst);
                    let devices = &mut devices;
                    scope.spawn(move || sender.send(devices.stop(TIMEOUT).err()));
                    wait_until("the stop", || state.stops.load(Ordering::SeqCst) != stops);
                    result
                };
                state.fail_one();
                state.finish_one();
                assert_eq!(result.recv_timeout(TIMEOUT), Ok(None));
            });
        } else {
            std::thread::scope(|scope| {
                let write = scope.spawn(|| machine.first().config_write(COMMAND, MEMORY));
                device.wait_for_stop_during_io();
                machine.memory.start_recording();
                let _ = machine.memory.take_changed_pages();
                for _ in 0..2 {
                    state.fail_one();
                    state.finish_one();
                }
                write.join().unwrap();
            });
            let changed = machine.memory.take_changed_pages();
            let pages: Vec<_> = changed.iter().flat_map(|c| c.addresses()).collect();
            assert_eq!(pages, [guest.queue.buffer(0)], "only the buffers");
        }
        for _ in 0..2 {
            let stopped = devices.stop(TIMEOUT).unwrap();
            let states = machine.functions[0].queue_states();
            let ended = if bus_master {
                vec![]
            } else {
                vec![(1, 4), (3, 4)]
            };
            let expected = QueueState {
                position: Position {
                    // The last request is not one of those that failed.
                    next_available: 4,
                    next_used: if bus_master { 2 } else { 0 },
                },
                put_back: vec![0, 2],
                ended,
            };
            assert_eq!(states, [Some(expected), None]);
            drop(stopped);
        }
        assert_eq!(state.progress(), (4, 4), "tried again too early");
        if reset {
            device.reset();
            state.held.store(false, Ordering::SeqCst);
            state.begun.store(0, Ordering::SeqCst);
            guest = Guest::new(device);
            guest.offer(1);
            guest.finish(&state);
            continue;
        }
        device.enable_pci();
        // Neither the guest nor another failure makes the device try again.
        for attempt in 0..3 {
            let turns = state.turns.load(Ordering::SeqCst);
            device.notify(0);
            wait_until("a turn", || state.turns.load(Ordering::SeqCst) > turns);
            assert_eq!(state.progress().0, 4 + 2 * attempt, "tried again too early");
            // The operator lets the device continue.
            state.held.store(false, Ordering::SeqCst);
            device.notify(0);
            wait_until("the next attempts", || state.in_flight() == 2);
            if attempt < 2 {
                (0..2).for_each(|_| state.fail_one());
            }
        }
        (0..2).for_each(|_| state.finish_one());
        // Each request ends once for the guest, with the result of its last attempt.
        let ends: Vec<_> = (0..4).map(|_| guest.queue.wait_for_used()).collect();
        assert_eq!(ends, [(1, 4), (3, 4), (0, 4), (2, 4)]);
        assert_eq!(&guest.queue.read_buffer::<4>(0), b"done");
        assert!(devices.stop(TIMEOUT).is_ok());
        assert_eq!(guest.queue.used_index(), 4);
    }
}

/// The VM ends while a request has failed. Nothing keeps the RAM.
#[test]
fn failed_requests_keep_nothing_of_the_vm() {
    for end_first in [false, true] {
        let (machine, state, _) = two_devices();
        let mut guest = Guest::new(machine.first());
        guest.offer(2);
        wait_until("the requests", || state.in_flight() == 2);
        state.fail_one();
        if !end_first {
            state.fail_one();
        }
        drop(guest);
        let (_, memory) = machine.end();
        if end_first {
            state.fail_one();
        }
        assert_eq!(Arc::strong_count(&memory), 1);
    }
}

/// Requests that have ended reach the guest before older ones begin again.
#[test]
fn results_come_before_requests_that_were_put_back() {
    let (machine, state, mut devices) = two_devices();
    let device = machine.first();
    let mut queue = device.start();
    state.limited.store(true, Ordering::SeqCst);
    queue.offer_buffer(0, 64);
    device.notify(0);
    wait_until("the first request", || {
        state.waiting.lock().unwrap().len() == 1
    });
    // The first one waits. `process` must not begin it before the others are in flight.
    let first = std::mem::take(&mut *state.waiting.lock().unwrap());
    state.limited.store(false, Ordering::SeqCst);
    (1..3).for_each(|head| queue.offer_buffer(head, 64));
    device.notify(0);
    wait_until("the other requests", || state.in_flight() == 2);
    state.limited.store(true, Ordering::SeqCst);
    *state.waiting.lock().unwrap() = first;
    std::thread::scope(|scope| {
        let write = scope.spawn(|| machine.first().config_write(COMMAND, MEMORY));
        device.wait_for_stop_during_io();
        (0..2).for_each(|_| state.finish_one());
        write.join().unwrap();
    });
    let stopped = devices.stop(TIMEOUT).unwrap();
    let states = machine.functions[0].queue_states();
    let queue_state = states[0].as_ref().unwrap();
    assert_eq!(queue_state.put_back, [0]);
    assert_eq!(queue_state.ended, [(1, 4), (2, 4)]);
    state.limited.store(false, Ordering::SeqCst);
    // From now on, a request ends as soon as it is taken.
    state.immediate.store(true, Ordering::SeqCst);
    device.enable_pci();
    drop(stopped);
    let used = [(); 3].map(|()| queue.wait_for_used());
    assert_eq!(used, [(1, 4), (2, 4), (0, 0)]);
}

/// While a vCPU waits for the end of the I/O, a stop begins no more of it. Another vCPU has
/// allowed it again.
#[test]
fn a_stop_does_not_extend_a_wait_for_io() {
    let mut disk = LoneDisk::with_request();
    let state = Arc::clone(&disk.state);
    state.limited.store(true, Ordering::SeqCst);
    disk.add_request(1);
    wait_until("the second request", || {
        state.waiting.lock().unwrap().len() == 1
    });
    disk.stop();
    disk.device.bus_master_enabled(&mut disk.work.operations);
    let (sender, stopped) = channel();
    disk.device.stop(StopCompletion::new(SLOT.into(), sender));
    assert_eq!(state.progress(), (1, 0), "a request began");
    assert!(state.waiting.lock().unwrap().is_empty());
    state.finish_one();
    assert_eq!(
        stopped.recv_timeout(TIMEOUT).unwrap().1,
        StopResult::Stopped
    );
    assert!(disk.work.io[0].is_done());
    let states = disk.device.queue_states();
    let position = Position {
        next_available: 1,
        next_used: 1,
    };
    let expected = QueueState {
        position,
        ..QueueState::default()
    };
    assert_eq!(states, [Some(expected), None]);
}

/// The last I/O ends just when a stop looks for it. Whoever learns that the device has stopped
/// can rely on it that the end of the I/O was reported for the vCPUs that wait for it.
#[test]
fn a_stop_is_complete_only_after_the_waits_for_io() {
    /// Notes whether the stop was complete when a vCPU was told to continue.
    struct Vcpu {
        stopped: Mutex<Receiver<(PciSlot, StopResult)>>,
        came_first: AtomicBool,
    }
    impl Wake for Vcpu {
        fn wake(&self) {
            let is_empty = self.stopped.lock().unwrap().try_recv().is_err();
            self.came_first.store(is_empty, Ordering::SeqCst);
        }
    }

    for (is_reset, ends_later) in [(false, false), (false, true), (true, false), (true, true)] {
        let mut disk = LoneDisk::from(lone_disk());
        disk.begin_request();
        // The thread does not do what is missing.
        let device = Arc::clone(&disk.device);
        let blocked = device.block_thread_for_test();

        let (sender, stopped) = channel();
        let vcpu = Arc::new(Vcpu {
            stopped: Mutex::new(stopped),
            came_first: AtomicBool::new(false),
        });
        disk.work = HostWork::new(Arc::<Vcpu>::downgrade(&vcpu) as _);
        if is_reset {
            assert!(disk.write(common::STATUS, &[0]));
            disk.apply_registers();
        } else {
            disk.stop();
        }
        let io = disk.device.io_for_test();
        let end_io = || {
            let state = Arc::clone(&disk.state);
            io.before_next_look_for_test(move || state.finish_one());
        };
        if !ends_later {
            end_io();
        }
        disk.device.stop(StopCompletion::new(SLOT.into(), sender));
        if ends_later {
            assert!(!disk.work.io[0].is_done());
            end_io();
            disk.device.run_for_test();
        }
        assert!(disk.work.io[0].is_done(), "the vCPU still waits");
        assert!(vcpu.came_first.load(Ordering::SeqCst), "the order is wrong");
        let stopped = vcpu.stopped.lock().unwrap().try_recv();
        assert_eq!(stopped.unwrap().1, StopResult::Stopped);
        // The reset waited for the I/O too.
        let mut status = [0];
        disk.device.bar_read(pci::BAR, common::STATUS, &mut status);
        assert_eq!(status == [0], is_reset, "{status:?}");
        drop(blocked);
    }
}

/// The operator changes the device while it is saved. The driver sees that afterwards.
#[test]
fn changes_of_the_configuration_wait_for_the_end_of_a_stop() {
    let (machine, _, mut devices) = two_devices();
    let device = machine.first();
    let _queue = device.start();
    let config = || device.read_bytes::<4>(pci::CONFIG);
    let generation = || device.read8(common::GENERATION);
    let first = generation();
    let stopped = devices.stop(TIMEOUT).unwrap();
    let change = |change: fn(&mut [u8])| machine.functions[0].change_config(change);
    change(|config| config[0] = 7);
    change(|config| config[2] += 7);
    assert_eq!((config(), generation()), ([0, 1, 2, 3], first));
    assert_eq!(device.read8(pci::ISR), 0);
    assert_quiet(&machine);
    drop(stopped);
    assert_eq!(config(), [7, 1, 9, 3]);
    assert_ne!(generation(), first);
    assert_eq!(device.messages(), [0x40]);
    assert_eq!(device.read8(pci::ISR), 0b10);
    // Only once.
    drop(devices.stop(TIMEOUT).unwrap());
    assert_eq!(config(), [7, 1, 9, 3]);
    assert_eq!(device.messages(), [0; 0]);
}

/// A device ends requests while it stops, but the guest does not allow access to RAM.
#[test]
fn requests_that_end_in_the_stop_wait_for_access_to_ram() {
    let (machine, state, mut devices) = two_devices();
    let device = machine.first();
    let mut guest = Guest::new(device);
    state.limited.store(true, Ordering::SeqCst);
    guest.offer(2);
    wait_until("the requests", || state.waiting.lock().unwrap().len() == 2);
    device.config_write(COMMAND, MEMORY);
    state.immediate.store(true, Ordering::SeqCst);
    let ram = snapshot(&machine);
    let stopped = devices.stop(TIMEOUT).unwrap();
    assert!(snapshot(&machine) == ram, "RAM changed");
    assert_eq!(device.messages(), [0; 0]);
    let states = machine.functions[0].queue_states();
    assert_eq!(states[0].as_ref().unwrap().ended, [(0, 0), (1, 0)]);
    drop(stopped);
    assert_quiet(&machine);
    device.enable_pci();
    assert_eq!(
        [(); 2].map(|()| guest.queue.wait_for_used()),
        [(0, 0), (1, 0)]
    );
    wait_until("the interrupt", || !device.messages().is_empty());
}

/// Only what the kernel has counts, and not what waits in the device or for the guest.
#[test]
fn the_oldest_io_is_known_without_a_stop() {
    let (mut disk, state) = Disk::device();
    // Nothing has this type, so the saved configuration has no name for it.
    disk.0.device_type = 0x3f;
    let (machine, devices) = Machine::with_devices([disk, rng()]);
    let oldest = || {
        let facts = devices.facts().unwrap();
        let slots: Vec<_> = facts.iter().map(|f| f.slot).collect();
        assert_eq!(slots, [0, SLOT, SLOT + 1].map(PciSlot::from));
        let saveable: Vec<_> = facts.iter().map(|f| f.is_saveable).collect();
        assert_eq!(saveable, [true, false, true]);
        assert_eq!([facts[0].oldest_io, facts[2].oldest_io], [None; 2]);
        facts[1].oldest_io
    };
    let device = machine.first();
    let mut guest = Guest::new(device);
    assert_eq!(oldest(), None);

    // The limit of the disk is reached.
    state.limited.store(true, Ordering::SeqCst);
    guest.offer(1);
    wait_until("the request", || state.waiting.lock().unwrap().len() == 1);
    assert_eq!(oldest(), None);
    state.limited.store(false, Ordering::SeqCst);

    let before = Instant::now();
    guest.offer(1);
    wait_until("both requests", || state.in_flight() == 2);
    let first = oldest().unwrap();
    assert!(first > before && first < Instant::now());
    state.finish_one();
    // The other one can have begun at the same time.
    assert!(oldest().unwrap() >= first);

    // The device has failed, but the kernel still works. The queues do not exist any more.
    state.panic_in("process");
    device.notify(0);
    wait_until("the failure", || device.status() & NEEDS_RESET != 0);
    assert!(oldest().is_some());
    state.finish_one();
    assert_eq!(oldest(), None);
    state.panic_in(None);

    // The guest does not let the device write the result.
    device.reset();
    let mut guest = Guest::new(device);
    guest.offer(1);
    wait_until("the request", || state.in_flight() == 1);
    std::thread::scope(|scope| {
        let turn_off = scope.spawn(|| machine.first().config_write(COMMAND, MEMORY));
        wait_until("the bus master", || {
            machine.functions[0].io_for_test().wants_end()
        });
        assert!(oldest().is_some());
        state.finish_one();
        turn_off.join().unwrap();
    });
    assert_eq!(guest.queue.used_index(), 0);
    assert_eq!(oldest(), None);

    machine.end();
    assert_eq!(devices.facts(), Err(NotStopped::Ended));
}
