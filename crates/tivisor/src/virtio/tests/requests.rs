//! Requests, and resets and pauses while some are in progress.

use std::sync::OnceLock;

use super::*;
use crate::host_work::{HostWork, Wake};
use crate::pci::PciFunction;
use crate::virtqueue::Random;

/// Limit for a test with thousands of steps on several threads. It needs less than a second
/// on an idle host.
const LONG_TIMEOUT: Duration = Duration::from_secs(300);

const RUNNING: u8 = ACKNOWLEDGE | DRIVER | FEATURES_OK | DRIVER_OK;

#[test]
fn the_guest_reads_random_numbers() {
    let machine = Machine::with_rng();
    let device = machine.first();
    let mut seen = Vec::new();
    for _ in 0..20 {
        let mut queue = device.start();
        for _ in 0..5 {
            seen.push(device.read_random(&mut queue));
        }
        device.reset();
        assert_eq!(device.messages(), [0; 0]);
    }
    let count = seen.len();
    seen.sort_unstable();
    seen.dedup();
    assert_eq!(seen.len(), count, "the same numbers came twice");
}

#[test]
fn random_numbers_have_a_limit_for_each_request() {
    const WRITE: u16 = 2;
    let machine = Machine::with_rng();
    let device = machine.first();
    let mut queue = device.start();
    let buffer = 0x20_0000;
    let limit = rng::MAX_BYTES as u32;
    for (len, expected) in [
        (1, 1),
        (limit - 1, limit - 1),
        (limit, limit),
        (limit + 1, limit),
        (1 << 20, limit),
    ] {
        machine.memory.guest_write(buffer, &vec![0; 2 << 20]);
        queue.descriptor(3, buffer, len, WRITE);
        queue.offer(3);
        device.notify(0);
        assert_eq!(queue.wait_for_used(), (3, expected));
        let mut data = vec![0; 2 << 20];
        machine.memory.read(buffer, &mut data).unwrap();
        let (written, rest) = data.split_at(expected as usize);
        assert!(rest.iter().all(|&b| b == 0));
        // 16 zeros in a row do not happen by chance.
        assert!(written.as_chunks::<16>().0.iter().all(|c| *c != [0; 16]));
    }
    // A request without space for a result is returned too.
    queue.descriptor(3, buffer, 64, 0);
    queue.offer(3);
    device.notify(0);
    assert_eq!(queue.wait_for_used(), (3, 0));
    assert_eq!(device.status(), RUNNING);
}

/// There are more requests than a device may process at once, and only one notification.
#[test]
fn one_notification_is_enough_for_any_number_of_requests() {
    let (disk, state) = Disk::device();
    state.immediate.store(true, Ordering::SeqCst);
    let machine = Machine::new([disk]);
    let device = machine.first();
    device.enable_pci();
    device.negotiate(VERSION_1);
    let mut queues = [0, 1].map(|index| device.enable_queue(index, 256));
    device.set_status(RUNNING);
    for _ in 0..3 {
        for queue in &mut queues {
            (0..200).for_each(|head| queue.offer_buffer(head, 16));
        }
        device.notify(1);
        for queue in &mut queues {
            (0..200).for_each(|head| assert_eq!(queue.wait_for_used(), (head, 0)));
        }
    }
}

#[test]
fn every_turn_begins_with_another_queue() {
    let mut queues = Queues {
        list: vec![None, None, None],
        first: 0,
    };
    for expected in [[1, 2, 0], [2, 0, 1], [0, 1, 2], [1, 2, 0]] {
        queues.next_turn();
        assert!(queues.order().eq(expected));
    }
    let mut empty = Queues::default();
    empty.next_turn();
    assert_eq!(empty.order().count(), 0);
}

/// Requests from before DRIVER_OK are not lost, although nothing follows.
#[test]
fn a_start_processes_all_queues() {
    let (disk, state) = Disk::device();
    let machine = Machine::new([disk]);
    let device = machine.first();
    device.enable_pci();
    device.negotiate(VERSION_1);
    // Only the second queue is used.
    let mut queue = device.enable_queue(1, 8);
    queue.offer_buffer(0, 64);
    device.notify(1);
    std::thread::sleep(WATCH);
    assert_eq!(state.in_flight(), 0, "used before DRIVER_OK");
    device.set_status(RUNNING);
    wait_until("the request", || state.in_flight() == 1);
    assert_eq!(state.in_flight.lock().unwrap()[0].0, 1);
    state.finish_one();
    assert_eq!(queue.wait_for_used(), (0, 4));
}

/// A disk, whose I/O the test controls, and an entropy device.
fn two_devices() -> (Machine, Arc<DiskState>) {
    let (disk, state) = Disk::device();
    (Machine::new([disk, rng()]), state)
}

/// Each device has a thread of its own, so one whose turn takes long does not delay the others.
#[test]
fn a_device_whose_turn_does_not_end_delays_no_other() {
    let ((first, state), (second, others)) = (Disk::device(), Disk::device());
    let machine = Machine::new([first, second, rng()]);
    let [mut queue, mut other] = [SLOT, SLOT + 1].map(|slot| machine.device(slot).start());
    // Its turns stop at this lock.
    let blocked = state.waiting.lock().unwrap();
    let turns = state.turns.load(Ordering::SeqCst);
    queue.offer_buffer(0, 64);
    machine.first().notify(0);
    wait_until("the turn", || state.turns.load(Ordering::SeqCst) > turns);
    for head in 0..3 {
        other.offer_buffer(head, 64);
        machine.device(SLOT + 1).notify(0);
        wait_until("the request", || others.in_flight() == 1);
        others.finish_one();
        assert_eq!(other.wait_for_used().0, u32::from(head));
    }
    let random = machine.device(SLOT + 2);
    random.read_random(&mut random.start());
    assert_eq!(state.in_flight(), 0);
    drop(blocked);
    wait_until("the first device", || state.in_flight() == 1);
    state.finish_one();
}

/// Starts the disk with this number of requests in progress.
fn start_busy(device: &Device, state: &DiskState, count: u16) -> DriverQueue {
    let mut queue = device.start();
    (0..count).for_each(|head| queue.offer_buffer(head, 64));
    device.notify(0);
    wait_until("the requests", || state.in_flight() == usize::from(count));
    queue
}

#[test]
fn a_reset_waits_for_io() {
    let (machine, state) = two_devices();
    let machine = &machine;
    let device = machine.first();
    for _ in 0..5 {
        let queue = start_busy(&device, &state, 2);
        std::thread::scope(|scope| {
            let resets = [(); 2].map(|()| scope.spawn(|| machine.first().set_status(0)));
            device.wait_for_reset_during_io();
            std::thread::sleep(WATCH);
            assert!(resets.iter().all(|r| !r.is_finished()));
            assert_eq!(device.status(), RUNNING);

            // Other writes have no effect now, and another device works.
            device.set_status(RUNNING | FAILED);
            device.write32(common::DEVICE_FEATURE_SELECT, 1);
            assert_eq!(device.status(), RUNNING);
            assert_eq!(device.read32(common::DEVICE_FEATURE_SELECT), 0);
            let other = machine.device(SLOT + 1);
            other.read_random(&mut other.start());
            other.reset();

            state.finish_one();
            std::thread::sleep(WATCH);
            assert!(resets.iter().all(|r| !r.is_finished()));
            state.finish_one();
            resets.into_iter().for_each(|r| r.join().unwrap());
        });
        // After the reset the device neither writes to RAM nor sends an interrupt.
        assert_eq!(device.status(), 0);
        let content = queue.content();
        device.notify(0);
        std::thread::sleep(WATCH);
        assert_eq!(queue.content(), content);
        assert_eq!(queue.used_index(), 0);
        assert_eq!(device.messages(), [0; 0]);
    }
    let mut queue = start_busy(&device, &state, 1);
    state.finish_one();
    assert_eq!(queue.wait_for_used(), (0, 4));
}

/// An interrupt that waits because of a mask does not survive a reset.
#[test]
fn a_reset_discards_pending_interrupts() {
    let machine = Machine::with_rng();
    let device = machine.first();
    let mut queue = device.start();
    let mask = pci::VECTOR_TABLE + 16 + 12;
    device.write32(mask, 1);
    queue.offer_buffer(0, 64);
    device.notify(0);
    wait_until("a pending interrupt", || {
        device.read32(pci::PENDING_BITS) == 0b10
    });
    device.reset();
    assert_eq!(device.read32(pci::PENDING_BITS), 0);
    device.write32(mask, 0);
    assert_eq!(device.messages(), [0; 0]);
    // The table is still there.
    assert_eq!(device.read32(pci::VECTOR_TABLE + 16 + 8), 0x41);
}

/// A driver resets the device right after a request, while it may be sending an interrupt. Then it
/// goes away and comes back, with the same steps as in Linux. The vectors can belong to others in
/// between, so no step may send anything.
#[test]
fn no_interrupt_follows_a_reset() {
    const ROUNDS: u32 = 200;
    let machine = Machine::with_rng();
    let device = machine.first();
    let control = device.config_read(device.msix()) & !(1 << 31);
    for round in 0..ROUNDS {
        let mut queue = device.start();
        assert_eq!(device.messages(), [0; 0], "the driver starts");
        queue.offer_buffer(0, 64);
        device.notify(0);
        device.reset();
        // The reset can also prevent the interrupt.
        let messages = device.messages();
        assert!(matches!(messages[..], [] | [0x41]), "{messages:?}");
        let step = |name: &str, write: &dyn Fn()| {
            write();
            assert_eq!(device.messages(), [0; 0], "{name}");
        };
        for vector in 0..2 {
            let mask = pci::VECTOR_TABLE + vector * 16 + 12;
            step("a masked vector", &|| device.write32(mask, 1));
        }
        step("MSI-X is off", &|| {
            device.config_write(device.msix(), control);
        });
        if round % 50 == 0 {
            step("some time later", &|| std::thread::sleep(WATCH));
        }
    }
    // The device still works.
    device.read_random(&mut device.start());
}

/// The guest removes the mask of a vector while the device may send nothing.
#[test]
fn a_pending_interrupt_waits_for_the_bus_master_bit() {
    let machine = Machine::with_rng();
    let device = machine.first();
    let mut queue = device.start();
    let mask = pci::VECTOR_TABLE + 16 + 12;
    for _ in 0..3 {
        device.write32(mask, 1);
        queue.offer_buffer(0, 64);
        device.notify(0);
        let is_pending = || device.read32(pci::PENDING_BITS) == 0b10;
        wait_until("a pending interrupt", is_pending);
        device.config_write(COMMAND, MEMORY);
        device.write32(mask, 0);
        assert_eq!(device.messages(), [0; 0]);
        assert!(is_pending());
        device.enable_pci();
        assert_eq!(device.messages(), [0x41]);
    }
}

/// The bit of a root port has the same effect on everything behind it: no access to RAM and no
/// interrupt, not even one that was pending. One pending interrupt comes once when the bit is back.
#[test]
fn the_bus_master_bit_of_a_root_port_stops_interrupts_too() {
    let machine = Machine::behind_port([rng(), rng()]);
    let devices = [SLOT, SLOT + 1].map(|slot| machine.device(slot));
    let mut queues = devices.map(|device| device.start());
    let [device, other] = &devices;
    let [queue, other_queue] = &mut queues;
    device.read_random(queue);
    assert_eq!((device.messages(), other.messages()), (vec![], vec![]));
    let mask = pci::VECTOR_TABLE + 16 + 12;
    for round in 0..3 {
        device.write32(mask, 1);
        queue.offer_buffer(0, 64);
        device.notify(0);
        let is_pending = || device.read32(pci::PENDING_BITS) == 0b10;
        wait_until("a pending interrupt", is_pending);
        queue.wait_for_used();
        machine.set_port(MEMORY);
        // The device itself still has the bit.
        assert_ne!(device.config_read(COMMAND) & BUS_MASTER, 0);
        device.write32(mask, 0);
        assert_eq!(device.messages(), [0; 0]);
        assert!(is_pending());
        // A new request waits, too, for both functions.
        queue.offer_buffer(0, 64);
        device.notify(0);
        other_queue.offer_buffer(0, 64);
        other.notify(0);
        let indices = (queue.used_index(), other_queue.used_index());
        std::thread::sleep(WATCH);
        assert_eq!((queue.used_index(), other_queue.used_index()), indices);
        assert_eq!((device.messages(), other.messages()), (vec![], vec![]));
        if round == 1 {
            // The bit of the function alone changes nothing now.
            device.config_write(COMMAND, MEMORY);
            device.enable_pci();
            assert_eq!(device.messages(), [0; 0]);
        }
        machine.set_port(MEMORY | BUS_MASTER);
        queue.wait_for_used();
        other_queue.wait_for_used();
        let mut messages = Vec::new();
        wait_until("both interrupts", || {
            messages.extend(device.messages());
            messages.len() >= 2
        });
        // One for the request from before, and one for the new one.
        assert_eq!(messages, [0x41, 0x41]);
        wait_until("the other interrupt", || other.messages() == [0x41]);
        assert!(!is_pending());
    }
}

#[test]
fn bus_master_stops_everything() {
    let (machine, state) = two_devices();
    let machine = &machine;
    let device = machine.first();
    let mut queue = start_busy(&device, &state, 2);
    let content = std::thread::scope(|scope| {
        let stop = scope.spawn(|| machine.first().config_write(COMMAND, MEMORY));
        device.wait_for_stop_during_io();
        std::thread::sleep(WATCH);
        assert!(!stop.is_finished());
        // The control thread works while the vCPU waits.
        let other = machine.device(SLOT + 1);
        other.read_random(&mut other.start());
        state.finish_one();
        state.finish_one();
        stop.join().unwrap();
        // From now on, the device does not write to RAM.
        assert_eq!(queue.used_index(), 0);
        queue.content()
    });
    // The results wait, and nothing new begins.
    std::thread::sleep(WATCH);
    assert_eq!(queue.content(), content);
    assert_eq!(device.messages(), [0; 0]);
    queue.offer_buffer(2, 64);
    device.notify(0);
    std::thread::sleep(WATCH);
    assert_eq!(state.in_flight(), 0);

    // All of it continues without another notification.
    device.enable_pci();
    assert_eq!(queue.wait_for_used(), (0, 4));
    assert_eq!(queue.wait_for_used(), (1, 4));
    assert_eq!(queue.read_buffer(0), *b"done");
    wait_until("the third request", || state.in_flight() == 1);
    wait_until("an interrupt", || device.messages() == [0x41]);
    state.finish_one();
    assert_eq!(queue.wait_for_used(), (2, 4));

    // A reset instead of the continuation.
    queue.offer_buffer(0, 64);
    device.notify(0);
    wait_until("the request", || state.in_flight() == 1);
    std::thread::scope(|scope| {
        let stop = scope.spawn(|| machine.first().config_write(COMMAND, MEMORY));
        device.wait_for_stop_during_io();
        state.finish_one();
        stop.join().unwrap();
    });
    device.reset();
    let content = queue.content();
    device.enable_pci();
    device.notify(0);
    std::thread::sleep(WATCH);
    assert_eq!(queue.content(), content);
}

/// Other vCPUs turn the bus master bit on and off and add requests all the time. The device
/// begins none of them before the I/O from before the first stop has ended, which would
/// otherwise never be the case.
#[test]
fn new_requests_do_not_extend_a_stop() {
    const ROUNDS: u16 = 5;
    let mut disk = LoneDisk::with_request();
    for request in 1..=ROUNDS {
        disk.stop();
        disk.device.bus_master_enabled(&mut disk.work.operations);
        disk.add_request(request);
    }
    std::thread::sleep(WATCH);
    assert_eq!(disk.state.progress(), (1, 0), "a request began");
    assert!(disk.work.io.iter().all(|io| !io.is_done()));
    disk.state.finish_one();
    wait_until("the end of all stops", || {
        disk.work.io.iter().all(UnfinishedIo::is_done)
    });
    // The others begin without another notification.
    wait_until("the other requests", || {
        disk.state.progress() == (1 + usize::from(ROUNDS), 1)
    });
    (0..ROUNDS).for_each(|_| disk.state.finish_one());
}

/// The next VM waits for every stop, so the last I/O of each device completes all of them,
/// although the devices do not exist any more. It does not matter if the reset of one device
/// panics.
#[test]
fn io_after_the_end_of_the_vm_completes_every_stop() {
    for first_panics in [false, true] {
        let mut disks = [(); 2].map(|()| LoneDisk::from(lone_disk()));
        for disk in &mut disks {
            disk.begin_request();
            disk.stop();
            disk.device.bus_master_enabled(&mut disk.work.operations);
            disk.stop();
        }
        if first_panics {
            let disk = &mut disks[0];
            disk.write(common::STATUS, &[0]);
            disk.apply_registers();
            assert_eq!(disk.work.io.len(), 3);
            disk.state.panic_in("reset");
            disk.state.finish_one();
            let io = &disk.work.io;
            wait_until("the reset", || io.iter().all(UnfinishedIo::is_done));
        }
        let disks = disks.map(|disk| {
            let file = disk.state.file.lock().unwrap().clone();
            drop(disk.device);
            (disk.state, disk.work.io, file)
        });
        for (number, (state, io, file)) in disks.iter().enumerate() {
            if number == 1 || !first_panics {
                assert!(io.iter().all(|io| !io.is_done()));
                assert!(file.upgrade().is_some(), "the I/O uses the file");
                state.finish_one();
            }
            assert!(io.iter().all(UnfinishedIo::is_done), "device {number}");
            assert!(file.upgrade().is_none());
        }
    }
}

/// The next VM also waits for the I/O of the functions behind a root port. Otherwise it could use a
/// disk while the last one still writes to it.
#[test]
fn the_end_of_the_vm_leaves_the_io_behind_a_root_port() {
    let (disks, states): (Vec<_>, Vec<_>) = (0..3).map(|_| Disk::device()).unzip();
    let machine = Machine::behind_port(disks);
    let _queues = [0, 2].map(|function: u8| {
        let state = &states[usize::from(function)];
        start_busy(&machine.device(SLOT + function), state, 1)
    });
    let (end, _memory, io) = machine.end_with_io();
    assert_eq!(end, ControlEnd::Unused);
    // The second function has no I/O.
    let slots: Vec<_> = io.iter().map(|io| io.slot).collect();
    assert_eq!(slots, [0, 2].map(|f| PciSlot::behind_port(SLOT, f)));
    for (number, function) in [0, 2].into_iter().enumerate() {
        assert!(io[number..].iter().all(|io| !io.is_done()));
        states[function].finish_one();
        assert!(io[number].is_done(), "function {function}");
    }
}

/// The file of a saved VM has room for no more.
#[test]
#[should_panic(expected = "a device with 4 queues")]
fn a_device_cannot_have_more_queues_than_the_saved_state() {
    let ((mut description, create), _) = Disk::device();
    description.queue_sizes = vec![Disk::QUEUE_SIZE; 4];
    Machine::new([(description, create)]);
}

/// The I/O ends at the same time as the VM. Whoever comes last completes the stops.
#[test]
fn io_that_ends_with_the_vm_completes_every_stop() {
    for round in 0..200 {
        let mut disk = LoneDisk::with_request();
        disk.stop();
        let state = Arc::clone(&disk.state);
        let kernel = std::thread::spawn(move || state.finish_one());
        (0..round % 8).for_each(|_| std::thread::yield_now());
        drop(disk.device);
        kernel.join().unwrap();
        assert!(disk.work.io[0].is_done());
    }
}

/// The I/O has ended, but the device thread has not completed the stops before the VM ends.
#[test]
fn the_end_of_the_vm_completes_stops_whose_io_has_ended() {
    let tracker = IoTracker::new(Signal::new().unwrap(), Arc::new(()));
    let mut work = HostWork::without_control();
    (0..2).for_each(|_| tracker.wait(work.wait_for_io(SLOT.into())));
    assert!(work.io.iter().all(|io| !io.is_done()));
    tracker.close();
    assert!(work.io.iter().all(UnfinishedIo::is_done));
}

/// I/O that does not end is not hidden by an older request that makes progress, and how long a
/// stop waits is not hidden by anything.
#[test]
fn only_a_request_that_continues_counts_from_later() {
    let tracker = IoTracker::new(Signal::new().unwrap(), Arc::new(()));
    let file: Arc<DeviceFile> = Arc::new(File::open("/dev/null").unwrap().into());
    let begin = || {
        let disk = LoneDisk::started();
        disk.state.limited.store(true, Ordering::SeqCst);
        disk.add_request(0);
        let waiting = &disk.state.waiting;
        wait_until("the request", || !waiting.lock().unwrap().is_empty());
        let request = waiting.lock().unwrap().pop().unwrap().1;
        let before = Instant::now();
        let io = tracker.begin(request, &file);
        (io, before, Instant::now())
    };
    let (first, before, after) = begin();
    let (second, second_before, second_after) = begin();
    assert!((before..=after).contains(&tracker.oldest_io().unwrap()));
    assert!(first.steps().continues());
    let oldest = tracker.oldest_io().unwrap();
    assert!((second_before..=second_after).contains(&oldest));

    tracker.set_stopping(true);
    assert!(!second.steps().continues());
    assert_eq!(tracker.oldest_io(), Some(oldest));
    tracker.set_stopping(false);
    second.put_back(Written::Unknown);
    assert!(tracker.oldest_io().unwrap() >= second_after);
    first.put_back(Written::Unknown);
    assert_eq!(tracker.oldest_io(), None);
}

/// Without a result, the kernel could still use the RAM and the file.
#[test]
fn io_without_an_end_keeps_everything() {
    let mut disk = LoneDisk::with_request();
    disk.stop();
    let file = disk.state.file.lock().unwrap().clone();
    let memory = Arc::downgrade(disk.device.memory_for_test());
    drop(disk.device);
    disk.state.in_flight.lock().unwrap().clear();
    assert!(!disk.work.io[0].is_done());
    assert!(file.upgrade().is_some());
    assert!(memory.upgrade().is_some());
}

/// As above, but the device still runs. Neither a reset nor a stop may ever end.
#[test]
fn io_without_an_end_keeps_a_running_device_waiting() {
    let stop: fn(&mut LoneDisk) = LoneDisk::stop;
    let reset: fn(&mut LoneDisk) = |disk| {
        assert!(disk.write(common::STATUS, &[0]));
        disk.apply_registers();
    };
    for (act, lost_first) in [(stop, false), (stop, true), (reset, false), (reset, true)] {
        let mut disk = LoneDisk::from(lone_disk());
        disk.begin_request();
        let lose = |disk: &LoneDisk| disk.state.in_flight.lock().unwrap().clear();
        if lost_first {
            lose(&disk);
        }
        act(&mut disk);
        lose(&disk);
        disk.device.run_for_test();
        assert!(!disk.work.io[0].is_done());
        let mut status = [0];
        disk.device.bar_read(pci::BAR, common::STATUS, &mut status);
        assert_eq!(status, [RUNNING]);
    }
}

/// Whoever waits for the end of an old VM looks for its RAM and for KVM. Neither may go before
/// the backend, which still has the disk open.
#[test]
fn a_device_closes_its_files_before_the_vm_is_gone() {
    struct Last {
        budget: Arc<DataBudget>,
        vm: Weak<Log>,
        memory: Weak<GuestMemory>,
        /// Whether both existed at the end.
        existed: mpsc::Sender<(bool, bool)>,
    }
    impl Backend for Last {
        fn queue_limits(&self, _: usize) -> QueueLimits {
            QueueLimits {
                max_request: u64::MAX,
                budget: Arc::clone(&self.budget),
            }
        }
        fn process(&mut self, _: &mut Queues, _: &mut Batch) -> Result<Turn, Fault> {
            Ok(Turn::Finished)
        }
        fn stop(&mut self, _: &mut Queues, _: bool) -> Result<(), Fault> {
            Ok(())
        }
    }
    impl Drop for Last {
        fn drop(&mut self) {
            let existed = (self.vm.strong_count() > 0, self.memory.strong_count() > 0);
            self.existed.send(existed).unwrap();
        }
    }

    let map = AddressMap::direct_boot(4 << 20, 46).unwrap();
    let memory = Arc::new(GuestMemory::new(&map.ram_ranges()).unwrap());
    let log = Arc::new(Log::default());
    let (existed, result) = mpsc::channel();
    let host = log.host(&memory);
    let backend = Last {
        budget: DataBudget::new(1, || {}),
        vm: Arc::downgrade(&log),
        memory: Arc::downgrade(&memory),
        existed,
    };
    drop((log, memory));
    let device = VirtioPci::new(host, &Rng::description(), |_, _| Ok(Box::new(backend)));
    drop(device.unwrap());
    assert_eq!(result.try_recv(), Ok((true, true)));
}

/// Until the last moment, the I/O counts as in flight. A reset could follow at once, and must
/// find the request to drop it. The next VM could, and must be able to open the file.
#[test]
fn io_ends_after_everything_it_used_is_released() {
    /// Looks at something when the VM is released.
    struct Vm {
        sender: mpsc::Sender<(bool, usize, bool)>,
        tracker: Arc<OnceLock<IoTracker>>,
        file: Weak<DeviceFile>,
    }
    impl Drop for Vm {
        fn drop(&mut self) {
            let tracker = self.tracker.get().unwrap();
            let ended = tracker.take_ended().len();
            let is_closed = self.file.strong_count() == 0;
            let state = (tracker.has_io(), ended, is_closed);
            self.sender.send(state).unwrap();
        }
    }
    /// Looks at the file when the waits end.
    struct Waiter(mpsc::Sender<bool>, Weak<DeviceFile>);
    impl Wake for Waiter {
        fn wake(&self) {
            self.0.send(self.1.strong_count() == 0).unwrap();
        }
    }

    let request = {
        let disk = LoneDisk::started();
        disk.state.limited.store(true, Ordering::SeqCst);
        disk.add_request(0);
        let waiting = &disk.state.waiting;
        wait_until("the request", || !waiting.lock().unwrap().is_empty());
        waiting.lock().unwrap().pop().unwrap().1
    };
    let tracker = Arc::<OnceLock<_>>::default();
    let (has_io, had_io) = mpsc::channel();
    let file: Arc<DeviceFile> = Arc::new(File::open("/dev/null").unwrap().into());
    let vm = Arc::new(Vm {
        sender: has_io,
        tracker: Arc::clone(&tracker),
        file: Arc::downgrade(&file),
    });
    let tracker = tracker.get_or_init(|| IoTracker::new(Signal::new().unwrap(), vm));
    let (closed, was_closed) = mpsc::channel();
    let waiter = Arc::new(Waiter(closed, Arc::downgrade(&file)));
    let weak: Weak<dyn Wake> = Arc::<Waiter>::downgrade(&waiter);
    let mut work = HostWork::new(weak);
    let io = tracker.begin(request, &file);
    drop(file);
    tracker.wait(work.wait_for_io(SLOT.into()));
    // Now the I/O has the last references.
    tracker.close();
    io.finish(Written::Ranges(&[]), 0);
    assert_eq!(had_io.try_recv(), Ok((true, 1, true)));
    assert_eq!(was_closed.try_recv(), Ok(true));
    assert!(work.io[0].is_done());
}

/// Several vCPUs turn the bus master bit on and off, while the driver has requests all the
/// time. When a write of 0 returns, every request from before it has ended.
#[test]
fn no_stop_of_several_vcpus_returns_too_early() {
    const VCPUS: u64 = 4;
    /// The vCPUs continue until this number of stops had I/O to wait for.
    const STOPS: usize = 200;
    const REQUESTS: u16 = 4;
    /// If no vCPU has begun a write for this time, most likely all of them wait for I/O. That is
    /// much longer than a write that does not wait. If a vCPU only got no CPU, some I/O ends too
    /// early to count, and the test takes a little longer.
    const QUIET: Duration = Duration::from_millis(5);
    let (disk, state) = Disk::device();
    let (machine, state) = (&Machine::new([disk]), &state);
    let device = machine.first();
    let mut queue = start_busy(&device, state, REQUESTS);
    let running = &AtomicUsize::new(VCPUS as usize);
    let stops = &AtomicUsize::new(0);
    let writes = &AtomicUsize::new(0);
    let start = Instant::now();
    let early: usize = std::thread::scope(|scope| {
        let vcpus = (0..VCPUS).map(|vcpu| {
            scope.spawn(move || {
                // Also after a panic, because the other thread waits for this.
                let _end = OnDrop(|| {
                    running.fetch_sub(1, Ordering::SeqCst);
                });
                let mut random = Random(vcpu + 1);
                let device = machine.first();
                let mut early = 0;
                while stops.load(Ordering::SeqCst) < STOPS && start.elapsed() < LONG_TIMEOUT {
                    let stop = random.one_in(2);
                    let (begun, ended) = state.progress();
                    let bit = if stop { 0 } else { BUS_MASTER };
                    writes.fetch_add(1, Ordering::SeqCst);
                    device.config_write(COMMAND, MEMORY | bit);
                    if stop && ended < begun {
                        stops.fetch_add(1, Ordering::SeqCst);
                    }
                    early += usize::from(stop && state.progress().1 < begun);
                }
                early
            })
        });
        let vcpus: Vec<_> = vcpus.collect();
        // The driver and the kernel. Half of the I/O goes on until all vCPUs wait for it, so that
        // there is I/O to wait for, however long the device needs to begin it. The other half can
        // end at any moment of a stop.
        let mut random = Random(VCPUS + 1);
        let mut goes_on = None;
        let mut last_write = (0, Instant::now());
        while running.load(Ordering::SeqCst) > 0 {
            let count = writes.load(Ordering::SeqCst);
            if count != last_write.0 {
                last_write = (count, Instant::now());
            }
            if state.in_flight() > 0 {
                let goes_on_now = *goes_on.get_or_insert_with(|| random.one_in(2));
                if !goes_on_now || last_write.1.elapsed() >= QUIET {
                    state.finish_one();
                    goes_on = None;
                }
            }
            if queue.used_index() != queue.next_used {
                let (head, _) = queue.wait_for_used();
                // Without new requests, every wait ends, so that a failure ends the test.
                if start.elapsed() < LONG_TIMEOUT {
                    queue.offer_buffer(head as u16, 64);
                    device.notify(0);
                }
            }
            std::thread::yield_now();
        }
        vcpus.into_iter().map(|v| v.join().unwrap()).sum()
    });
    let stops = stops.load(Ordering::SeqCst);
    assert_eq!(early, 0, "of {stops} stops during I/O");
    assert!(stops >= STOPS, "only {stops} stops during I/O");
    // Nothing is lost.
    (0..state.in_flight()).for_each(|_| state.finish_one());
    device.enable_pci();
    let mut finished = 0;
    wait_until("the rest of the requests", || {
        (0..state.in_flight()).for_each(|_| state.finish_one());
        while queue.used_index() != queue.next_used {
            queue.wait_for_used();
            finished += 1;
        }
        finished == REQUESTS
    });
}

/// Without the bus master bit, the start itself has to wait, because it writes to RAM.
#[test]
fn a_start_without_bus_master_happens_later() {
    let (disk, state) = Disk::device();
    let machine = Machine::new([disk]);
    let device = machine.first();
    let mut queue = {
        device.config_write(COMMAND, MEMORY);
        device.negotiate(VERSION_1);
        device.enable_queue(0, 8)
    };
    // The device sets this to 0 when it starts.
    machine.memory.guest_store_u16(queue.used(), 0x5555);
    queue.offer_buffer(0, 64);
    let content = queue.content();
    device.set_status(RUNNING);
    device.notify(0);
    std::thread::sleep(WATCH);
    assert_eq!(device.status(), RUNNING);
    assert_eq!(queue.content(), content);
    assert_eq!(*state.features.lock().unwrap(), None);

    device.enable_pci();
    wait_until("the request", || state.in_flight() == 1);
    state.finish_one();
    assert_eq!(queue.wait_for_used(), (0, 4));

    // A reset forgets a start that has not happened yet.
    device.config_write(COMMAND, MEMORY);
    device.reset();
    device.negotiate(VERSION_1);
    let queue = device.enable_queue(0, 8);
    machine.memory.guest_store_u16(queue.used(), 0x5555);
    device.set_status(RUNNING);
    device.reset();
    device.enable_pci();
    std::thread::sleep(WATCH);
    assert_eq!(machine.memory.guest_load_u16(queue.used()), 0x5555);
}

/// The I/O keeps what it needs, but not the thread that ends the VM.
#[test]
fn the_end_of_the_vm_does_not_wait_for_io() {
    let (machine, state) = two_devices();
    let mut queue = start_busy(&machine.first(), &state, 1);
    // Every request that uses the RAM or the VM keeps this.
    let log = Arc::downgrade(&machine.logs[0]);
    let (result, memory) = machine.end();
    assert_eq!(result, ControlEnd::Unused);
    queue.offer_buffer(1, 64);
    drop(queue);
    std::thread::sleep(WATCH);
    assert_eq!(state.progress(), (1, 0), "a request began");
    assert!(log.upgrade().is_some(), "the I/O uses the VM");
    assert!(Arc::strong_count(&memory) > 1, "the I/O uses the RAM");
    state.finish_one();
    assert_eq!(Arc::strong_count(&memory), 1, "something of the VM is left");
    assert!(log.upgrade().is_none());
}

#[test]
fn a_change_of_the_configuration_reaches_the_driver() {
    let (device, _) = lone_disk();
    let isr = || {
        let mut data = [0xff];
        assert_eq!(device.bar_read(pci::BAR, pci::ISR, &mut data), None);
        data[0]
    };
    let write = |offset, data: &[u8]| device.bar_write(pci::BAR, offset, data);
    // Before DRIVER_OK the driver reads the configuration anyway.
    device.change_config(|config| config[0] = 7);
    assert_eq!(isr(), 0);
    assert_eq!(write(common::DRIVER_FEATURE_SELECT, &[1, 0, 0, 0]), None);
    assert_eq!(write(common::DRIVER_FEATURE, &[1, 0, 0, 0]), None);
    assert!(write(common::STATUS, &[RUNNING]).is_some());
    device.change_config(|config| config[0] = 8);
    let mut data = [0];
    assert_eq!(device.bar_read(pci::BAR, pci::CONFIG, &mut data), None);
    assert_eq!(data, [8]);
    // Without MSI-X, the PCI status register says the same.
    let pci_status = || {
        let mut data = [0xff];
        device.config_read(0x06, &mut data);
        data[0] & 1 << 3 != 0
    };
    assert!(pci_status());
    let enable = |value| device.config_write(0x9b, &[value]);
    assert_eq!(enable(1 << 7), None);
    assert!(!pci_status());
    assert_eq!(enable(0), None);
    assert!(pci_status());
    assert_eq!(isr(), 0b10);
    assert_eq!(isr(), 0);
    assert!(!pci_status());
}

/// A device without a machine. The caller takes the place of the control thread.
pub(super) fn lone_disk() -> (Arc<VirtioPci>, Arc<DiskState>) {
    let ((description, create), state) = Disk::device();
    let map = AddressMap::direct_boot(4 << 20, 46).unwrap();
    let memory = Arc::new(GuestMemory::new(&map.ram_ranges()).unwrap());
    let host = Arc::new(Log::default()).host(&memory);
    let device = VirtioPci::new(host, &description, create);
    (device.unwrap(), state)
}

/// A device that works on its first request. The test takes the place of the control thread.
pub(super) struct LoneDisk {
    pub(super) device: Arc<VirtioPci>,
    pub(super) state: Arc<DiskState>,
    pub(super) work: HostWork,
}

impl LoneDisk {
    pub(super) fn with_request() -> Self {
        let disk = Self::started();
        disk.begin_request();
        disk
    }

    /// Adds the first request and waits until the kernel has it.
    pub(super) fn begin_request(&self) {
        self.add_request(0);
        wait_until("the request", || self.state.in_flight() == 1);
    }

    /// Its first queue has 256 entries.
    pub(super) fn started() -> Self {
        Self::from(lone_disk())
    }

    /// Starts a device that was just created.
    pub(super) fn from((device, state): (Arc<VirtioPci>, Arc<DiskState>)) -> Self {
        let work = HostWork::without_control();
        let mut disk = Self {
            device,
            state,
            work,
        };
        disk.device.bus_master_enabled(&mut disk.work.operations);
        disk.start();
        disk
    }

    /// The steps of a driver after a reset.
    pub(super) fn start(&mut self) {
        let disk = self;
        disk.write(common::DRIVER_FEATURE_SELECT, &[1, 0, 0, 0]);
        disk.write(common::DRIVER_FEATURE, &[1, 0, 0, 0]);
        disk.write(common::STATUS, &[ACKNOWLEDGE | DRIVER | FEATURES_OK]);
        for (field, address) in [
            (common::QUEUE_DESCRIPTORS, 0x10_0000u64),
            (common::QUEUE_AVAILABLE, 0x10_4000),
            (common::QUEUE_USED, 0x10_6000),
        ] {
            disk.write(field, &address.to_le_bytes());
        }
        disk.write(common::QUEUE_ENABLE, &[1, 0]);
        assert!(disk.write(common::STATUS, &[RUNNING]));
        disk.apply_registers();
    }

    /// Returns whether the control thread has something to do.
    pub(super) fn write(&self, offset: u64, data: &[u8]) -> bool {
        self.device.bar_write(pci::BAR, offset, data).is_some()
    }

    pub(super) fn apply_registers(&mut self) {
        let (operations, mut wait_for_io) = self.work.for_function(SLOT.into());
        self.device.apply_registers(operations, &mut wait_for_io);
    }

    /// Adds the request with this number, counted from 0, and notifies the device.
    pub(super) fn add_request(&self, number: u16) {
        // All use the same unused RAM as their buffer.
        let descriptor = 0x10_0000 + 16 * u64::from(number);
        let memory = self.device.memory_for_test();
        memory.guest_write(descriptor, &0x10_8000u64.to_le_bytes());
        memory.guest_write(descriptor + 8, &[64, 0, 0, 0, 2, 0]);
        memory.guest_store_u16(0x10_4004 + 2 * u64::from(number), number);
        memory.guest_store_u16(0x10_4002, number + 1);
        self.write(pci::NOTIFY, &[0, 0]);
    }

    pub(super) fn stop(&mut self) {
        let io = self.work.wait_for_io(SLOT.into());
        self.device
            .bus_master_disabled(&mut self.work.operations, io);
    }
}

/// While a reset waits, changes of other devices do not make it wait for more. The guest
/// could otherwise fill the memory of the host with them.
#[test]
fn a_reset_waits_only_once() {
    let mut disk = LoneDisk::with_request();
    assert!(disk.write(common::STATUS, &[0]));
    for _ in 0..10 {
        disk.apply_registers();
    }
    assert_eq!(disk.work.io.len(), 1);
    assert!(!disk.work.io[0].is_done());
    disk.state.finish_one();
    wait_until("the reset", || disk.work.io[0].is_done());
}
