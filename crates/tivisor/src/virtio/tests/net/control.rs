//! Commands of the driver.

use std::sync::atomic::fence;

use super::*;
use crate::host_work::HostWork;
use crate::pci::PciFunction as _;

const OFFLOADS_FEATURE: u64 = 1 << 2;
const ANNOUNCE_FEATURE: u64 = 1 << 21;
const GUEST_TSO6: u64 = 1 << 8;
/// Everything that the commands need.
pub(super) const COMMANDS: u64 = CONTROL_QUEUE
    | OFFLOADS_FEATURE
    | ANNOUNCE_FEATURE
    | GUEST_CHECKSUM
    | GUEST_TSO4
    | GUEST_TSO6
    | MERGEABLE;

pub(super) const OK: u8 = 0;
pub(super) const ERROR: u8 = 1;
/// Where the result was not written yet.
const NOTHING: u8 = 0xee;

/// Enough to add requests at almost every moment of a turn.
const ROUNDS: u32 = 3000;

pub(super) fn offloads(bits: u64) -> Offloads {
    Offloads {
        checksum: bits & GUEST_CHECKSUM != 0,
        tcp4: bits & GUEST_TSO4 != 0,
        tcp6: bits & GUEST_TSO6 != 0,
    }
}

pub(super) fn set_offloads(bits: u64) -> Vec<u8> {
    [&[5, 0][..], &bits.to_le_bytes()].concat()
}

impl Driver<'_> {
    fn commands(&mut self) -> &mut DriverQueue {
        self.control.as_mut().unwrap()
    }

    /// Offers a command. `head` is from 0 to 31.
    pub(super) fn command(&mut self, head: u16, command: &[u8]) {
        let queue = self.commands();
        let (address, result) = (queue.buffer(2 * head), queue.buffer(2 * head + 1));
        queue.memory.guest_write(address, command);
        queue.memory.guest_write(result, &[NOTHING; 2]);
        // The next one is always the one with the following number.
        let mut bytes = [0; 32];
        bytes[..8].copy_from_slice(&address.to_le_bytes());
        bytes[8..12].copy_from_slice(&(command.len() as u32).to_le_bytes());
        bytes[12..14].copy_from_slice(&NEXT.to_le_bytes());
        bytes[14..16].copy_from_slice(&(2 * head + 1).to_le_bytes());
        bytes[16..24].copy_from_slice(&result.to_le_bytes());
        bytes[24..28].copy_from_slice(&1u32.to_le_bytes());
        bytes[28..30].copy_from_slice(&WRITE.to_le_bytes());
        let descriptor = queue.descriptors() + u64::from(2 * head) * 16;
        queue.memory.guest_write(descriptor, &bytes);
        queue.offer(2 * head);
        self.settle();
    }

    /// Waits for the result of the next command. Returns its head too.
    #[track_caller]
    pub(super) fn result(&mut self) -> (u16, u8) {
        let queue = self.commands();
        let (head, len) = queue.wait_for_used();
        assert_eq!(len, 1);
        let head = head as u16;
        let [result, next] = queue.read_buffer(head + 1);
        assert_eq!(next, NOTHING, "more than the result was written");
        (head / 2, result)
    }

    /// The same for several commands, sorted by their heads. The device executes them in their
    /// order, but may return them in another one.
    #[track_caller]
    fn results(&mut self, count: usize) -> Vec<(u16, u8)> {
        let mut results: Vec<_> = (0..count).map(|_| self.result()).collect();
        results.sort();
        results
    }

    #[track_caller]
    pub(super) fn execute(&mut self, command: &[u8]) -> u8 {
        self.command(0, command);
        let (head, result) = self.result();
        assert_eq!(head, 0);
        result
    }

    pub(super) fn has_result(&mut self) -> bool {
        let queue = self.commands();
        queue.used_index() != queue.next_used
    }
}

#[test]
fn the_driver_changes_the_offloads() {
    let (nic, tap) = nic();
    let (machine, _) = machine(&nic);
    let mut driver = Driver::new(&machine, &tap, COMMANDS);
    driver.offer(0..80, 1000);
    let all = GUEST_CHECKSUM | GUEST_TSO4 | GUEST_TSO6;
    let large = large_frame(5000, 1);
    let mut needs_checksum = frame(60, 2);
    needs_checksum[0] = 1;
    for (bits, changes, gets_large, gets_partial) in [
        (all, false, true, true),
        (0, true, false, false),
        (0, false, false, false),
        (GUEST_CHECKSUM, true, false, true),
        (GUEST_CHECKSUM | GUEST_TSO6, true, false, true),
        (GUEST_CHECKSUM | GUEST_TSO4, true, true, true),
    ] {
        let before = tap.network().offloads.len();
        assert_eq!(driver.execute(&set_offloads(bits)), OK);
        assert_eq!(tap.network().offloads.last(), Some(&offloads(bits)));
        let count = tap.network().offloads.len() - before;
        assert_eq!(count, usize::from(changes), "{bits:#x}");
        driver.arrive([large.clone(), needs_checksum.clone(), frame(60, 3)]);
        if gets_large {
            assert_eq!(driver.received_frame().as_ref(), Some(&large), "{bits:#x}");
        }
        if gets_partial {
            assert_eq!(driver.received_frame().as_ref(), Some(&needs_checksum));
        }
        assert_eq!(driver.received_frame(), Some(frame(60, 3)), "{bits:#x}");
    }
    // The next driver begins with what it has chosen.
    driver.reset();
    let mut driver = Driver::new(&machine, &tap, COMMANDS);
    assert_eq!(tap.network().offloads.last(), Some(&offloads(all)));
    assert_eq!(driver.execute(&set_offloads(all)), OK);
}

/// The device has read the frame already when the driver no longer allows it.
#[test]
fn a_frame_that_waits_is_checked_again_after_a_change() {
    let (nic, tap) = nic();
    let (machine, _) = machine(&nic);
    let mut driver = Driver::new(&machine, &tap, COMMANDS);
    driver.offer([0], 1000);
    driver.arrive([large_frame(3000, 1), frame(60, 2)]);
    assert_eq!(tap.network().incoming.len(), 1);
    assert_eq!(driver.received(), None);
    assert_eq!(driver.execute(&set_offloads(0)), OK);
    driver.settle();
    assert_eq!(driver.received_frame(), Some(frame(60, 2)));
    assert_eq!(nic.statistics().dropped_received, 1);
}

#[test]
fn wrong_commands_get_an_error() {
    let (nic, tap) = nic();
    let (machine, _) = machine(&nic);
    let allowed = set_offloads(GUEST_CHECKSUM);
    // Without the feature for one direction of TCP, so that not everything is allowed.
    let mut driver = Driver::new(&machine, &tap, COMMANDS & !GUEST_TSO6);
    let before = tap.network().offloads.len();
    let long = vec![5; 0x8000];
    for command in [
        &[][..],
        &[5],
        &[5, 0],
        &allowed[..9],
        &[&allowed[..], &[0]].concat(),
        &set_offloads(GUEST_CHECKSUM | GUEST_TSO6),
        &set_offloads(GUEST_TSO4),
        &set_offloads(GUEST_CHECKSUM | HOST_CHECKSUM),
        &set_offloads(GUEST_CHECKSUM | 1 << 63),
        // Other commands of the same class, and those that need other features.
        &[&[5, 1], &allowed[2..]].concat(),
        &[0, 0, 1],
        &[1, 1, 0, 0],
        &[2, 0, 1, 0],
        &[4, 0, 1, 0],
        &[3, 1],
        &[3, 0, 0],
        &[0xff, 0xff],
        &long,
    ] {
        assert_eq!(
            driver.execute(command),
            ERROR,
            "{:x?}",
            &command[..command.len().min(12)]
        );
    }
    assert_eq!(driver.execute(&[3, 0]), OK);
    assert_eq!(tap.network().offloads.len(), before);
    assert_eq!(driver.execute(&allowed), OK);
    driver.reset();

    // Each command needs its feature.
    let mut driver = Driver::new(&machine, &tap, COMMANDS & !ANNOUNCE_FEATURE);
    assert_eq!(driver.execute(&[3, 0]), ERROR);
    assert_eq!(driver.execute(&allowed), OK);
    driver.reset();
    let mut driver = Driver::new(&machine, &tap, COMMANDS & !OFFLOADS_FEATURE);
    assert_eq!(driver.execute(&[3, 0]), OK);
    assert_eq!(driver.execute(&allowed), ERROR);
}

#[test]
fn a_command_that_is_too_long_gets_an_error() {
    let (nic, tap) = nic();
    let (machine, _) = machine(&nic);
    let mut driver = Driver::new(&machine, &tap, COMMANDS);
    // The buffers of a chain may overlap.
    let queue = driver.commands();
    let result = queue.buffer(1);
    queue.memory.guest_write(result, &[NOTHING; 2]);
    queue.descriptor(0, FRAMES, 1 << 16, NEXT);
    let next = queue.descriptors() + 14;
    queue.memory.guest_write(next, &1u16.to_le_bytes());
    queue.descriptor(1, result, 1, WRITE);
    queue.offer(0);
    driver.settle();
    assert_eq!(driver.result(), (0, ERROR));
    assert_eq!(driver.execute(&[3, 0]), OK);
}

#[test]
fn a_command_without_a_place_for_the_result_stops_the_device() {
    let (nic, tap) = nic();
    let (machine, _) = machine(&nic);
    // The second one takes time, so its result comes from another thread.
    for command in [vec![3, 0], set_offloads(0)] {
        let mut driver = Driver::new(&machine, &tap, COMMANDS);
        let before = tap.network().offloads.len();
        let queue = driver.commands();
        queue.memory.guest_write(queue.buffer(0), &command);
        queue.descriptor(0, queue.buffer(0), command.len() as u32, 0);
        queue.offer(0);
        driver.settle();
        assert_ne!(driver.device.status() & NEEDS_RESET, 0);
        assert_eq!(tap.network().offloads.len(), before);
        driver.reset();
    }
    let mut driver = Driver::new(&machine, &tap, COMMANDS);
    assert_eq!(driver.execute(&[3, 0]), OK);
}

/// The queue exists for every driver, but means nothing without its feature.
#[test]
fn without_the_feature_the_queue_is_ignored() {
    let (nic, tap) = nic();
    let (machine, _) = machine(&nic);
    let device = machine.first();
    device.enable_pci();
    device.enable_msix();
    device.negotiate(VERSION_1);
    let mut receive = device.enable_queue(RECEIVE, 8);
    let mut control = device.enable_queue(CONTROL, 8);
    device.set_status(ACKNOWLEDGE | DRIVER | FEATURES_OK | DRIVER_OK);
    control.offer_buffer(0, 4);
    device.notify(CONTROL);
    receive.descriptor(0, FRAMES, 2000, WRITE);
    receive.offer(0);
    wait_until("the start", || {
        machine.functions[0].run_for_test();
        tap.network().reads > 0
    });
    tap.network().incoming.push_back(frame(60, 1));
    machine.functions[0].run_for_test();
    assert_eq!(receive.wait_for_used(), (0, 72));
    assert_eq!(control.used_index(), 0);
}

/// The driver adds a request just when the device stops looking for more of them. It sends a
/// notification only if the device wants one.
#[test]
fn a_request_without_a_notification_is_not_lost() {
    fn offer(queue: &mut DriverQueue, device: Device<'_>, index: u16) {
        const NO_NOTIFY: u16 = 1;
        queue.offer(0);
        fence(Ordering::SeqCst);
        if queue.memory.guest_load_u16(queue.used()) & NO_NOTIFY == 0 {
            device.notify(index);
        }
    }

    let (nic, tap) = nic();
    let (machine, _) = machine(&nic);
    let mut driver = Driver::new(&machine, &tap, COMMANDS);
    assert_eq!(driver.execute(&[3, 0]), OK);
    driver.prepare(0, &frame(60, 1), &[]);
    driver
        .receive
        .descriptor(0, Driver::buffer(0), 1 << 17, WRITE);
    let device = driver.device;
    let mut control = driver.control.take().unwrap();
    // One queue at a time, because the others would cause turns too.
    for _ in 0..ROUNDS {
        offer(&mut control, device, CONTROL);
        assert_eq!(control.wait_for_used(), (0, 1));
    }
    for _ in 0..ROUNDS {
        offer(&mut driver.transmit, device, TRANSMIT);
        assert_eq!(driver.transmit.wait_for_used(), (0, 0));
    }
    for _ in 0..ROUNDS {
        // The device gets no event for it.
        tap.network().incoming.push_back(frame(60, 1));
        offer(&mut driver.receive, device, RECEIVE);
        assert_eq!(driver.receive.wait_for_used(), (0, 72));
    }
}

#[test]
fn a_slow_change_delays_only_the_other_commands() {
    let (nic, tap) = nic();
    let (machine, mut devices) = machine(&nic);
    let mut driver = Driver::new(&machine, &tap, COMMANDS);
    driver.offer(0..80, 1000);
    let before = tap.network().offloads.len();
    let busy = tap.busy.lock().unwrap();
    driver.command(0, &set_offloads(GUEST_CHECKSUM | GUEST_TSO6));
    driver.command(1, &[3, 0]);
    wait_until("the change", || tap.network().offloads.len() > before);

    // Frames are only what both settings allow.
    let mut needs_checksum = frame(60, 2);
    needs_checksum[0] = 1;
    driver.arrive([large_frame(5000, 1), needs_checksum.clone()]);
    assert_eq!(driver.received_frame(), Some(needs_checksum.clone()));
    driver.send(0, &frame(60, 3), &[]);
    assert_eq!(driver.sent(), [0]);
    assert!(!driver.has_result());

    // The device cannot stop yet.
    assert!(devices.stop(WATCH).is_err());
    driver.settle();
    assert!(!driver.has_result());
    drop(busy);
    assert_eq!(driver.results(2), [(0, OK), (1, OK)]);

    // A failed one changes nothing, and can be repeated.
    tap.network().refuses_offloads = Some(libc::EINVAL);
    assert_eq!(driver.execute(&set_offloads(0)), ERROR);
    driver.arrive([needs_checksum.clone()]);
    assert_eq!(driver.received_frame(), Some(needs_checksum.clone()));
    tap.network().refuses_offloads = None;
    let before = tap.network().offloads.len();
    // The tap can have anything now, so this is a change too.
    let old = GUEST_CHECKSUM | GUEST_TSO6;
    assert_eq!(driver.execute(&set_offloads(old)), OK);
    assert_eq!(tap.network().offloads[before..], [offloads(old)]);
    assert_eq!(driver.execute(&set_offloads(0)), OK);
    driver.arrive([needs_checksum.clone()]);
    assert_eq!(driver.received_frame(), None);

    // What is new comes only after the result.
    let before = tap.network().offloads.len();
    let busy = tap.busy.lock().unwrap();
    driver.command(0, &set_offloads(GUEST_CHECKSUM));
    wait_until("the change", || tap.network().offloads.len() > before);
    driver.arrive([needs_checksum.clone(), frame(60, 4)]);
    assert_eq!(driver.received_frame(), Some(frame(60, 4)));
    drop(busy);
    assert_eq!(driver.result(), (0, OK));
    driver.arrive([needs_checksum.clone()]);
    assert_eq!(driver.received_frame(), Some(needs_checksum.clone()));

    // What is no longer allowed ends before the result.
    let before = tap.network().offloads.len();
    let busy = tap.busy.lock().unwrap();
    driver.command(0, &set_offloads(0));
    wait_until("the change", || tap.network().offloads.len() > before);
    driver.arrive([needs_checksum, frame(60, 5)]);
    assert_eq!(driver.received_frame(), Some(frame(60, 5)));
    drop(busy);
    assert_eq!(driver.result(), (0, OK));
}

/// The last command decides, however long the others take.
#[test]
fn commands_take_effect_in_their_order() {
    let (nic, tap) = nic();
    let (machine, _) = machine(&nic);
    let mut driver = Driver::new(&machine, &tap, COMMANDS);
    driver.offer(0..80, 1000);
    let mut needs_checksum = frame(60, 1);
    needs_checksum[0] = 1;
    let large = GUEST_CHECKSUM | GUEST_TSO4;
    // Each one is a change, and the last ones have different results.
    for [first, last] in [[large, 0], [GUEST_CHECKSUM, large], [0, GUEST_CHECKSUM]] {
        let before = tap.network().offloads.len();
        let busy = tap.busy.lock().unwrap();
        driver.command(0, &set_offloads(first));
        driver.command(1, &[3, 0]);
        driver.command(2, &set_offloads(last));
        driver.command(3, &[3, 0]);
        wait_until("the change", || tap.network().offloads.len() > before);
        driver.settle();
        // None overtakes the first one.
        assert!(!driver.has_result());
        drop(busy);
        assert_eq!(driver.results(4), [(0, OK), (1, OK), (2, OK), (3, OK)]);
        let expected = [offloads(first), offloads(last)];
        assert_eq!(tap.network().offloads[before..], expected);

        // The device follows the last one too.
        driver.arrive([large_frame(5000, 2), needs_checksum.clone(), frame(60, 3)]);
        if last == large {
            assert_eq!(driver.received_frame(), Some(large_frame(5000, 2)));
        }
        if last != 0 {
            assert_eq!(driver.received_frame().as_ref(), Some(&needs_checksum));
        }
        assert_eq!(driver.received_frame(), Some(frame(60, 3)));
    }
}

#[test]
fn a_reset_and_the_end_wait_for_a_change() {
    let (nic, tap) = nic();
    let (machine, _) = machine(&nic);
    let mut driver = Driver::new(&machine, &tap, COMMANDS);
    for refuses in [None, Some(libc::EIO)] {
        let before = tap.network().offloads.len();
        tap.network().refuses_offloads = refuses;
        let busy = tap.busy.lock().unwrap();
        driver.command(0, &set_offloads(0));
        wait_until("the change", || tap.network().offloads.len() > before);
        let has_reset = AtomicBool::new(false);
        std::thread::scope(|scope| {
            // Before a panic of this thread waits for the other one.
            let busy = busy;
            let device = driver.device;
            let has_reset = &has_reset;
            let reset = scope.spawn(move || {
                device.reset();
                has_reset.store(true, Ordering::SeqCst);
            });
            std::thread::sleep(WATCH);
            assert!(!has_reset.load(Ordering::SeqCst));
            drop(busy);
            reset.join().unwrap();
        });
        tap.network().refuses_offloads = None;
        // The next driver finds nothing of it.
        driver = Driver::new(&machine, &tap, COMMANDS);
        let all = GUEST_CHECKSUM | GUEST_TSO4 | GUEST_TSO6;
        assert_eq!(tap.network().offloads.last(), Some(&offloads(all)));
        driver.offer(0..80, 1000);
        driver.arrive([large_frame(5000, 1)]);
        assert_eq!(driver.received_frame(), Some(large_frame(5000, 1)));
        assert_eq!(driver.execute(&[3, 0]), OK);
    }
}

/// The limit is the same for all interfaces, and what exceeds it is only delayed.
#[test]
fn the_changes_of_all_interfaces_have_one_limit() {
    let limit = OffloadLimit::new();
    let (nics, taps): (Vec<_>, Vec<_>) = (0..2).map(|_| nic_with(limit.clone())).unzip();
    let (machine, mut devices) = machine_with([&nics[0], &nics[1]]);
    let mut drivers = [0, 1].map(|i| {
        let device = machine.device(SLOT + i);
        device.enable_pci();
        let tap = &taps[usize::from(i)];
        Driver::of(device, tap, COMMANDS, 256)
    });
    // The starts have counted too.
    limit.clear_for_test();
    let start = Instant::now();
    let changes = |index: u16| {
        set_offloads(if index.is_multiple_of(2) {
            0
        } else {
            GUEST_CHECKSUM
        })
    };
    for index in 0..10 {
        for driver in &mut drivers {
            driver.command(index, &changes(index));
        }
    }
    wait_until("the limit", || {
        let done = |driver: &mut Driver<'_>| driver.commands().used_index();
        drivers.iter_mut().map(done).sum::<u16>() >= 10
    });
    drivers.iter().for_each(Driver::settle);
    // Those that wait are in the queue after a stop, and nothing is lost.
    drop(devices.stop(TIMEOUT).unwrap());
    let expected: Vec<_> = (0..10).map(|index| (index, OK)).collect();
    for driver in &mut drivers {
        assert_eq!(driver.results(10), expected);
    }
    // 10 of the 20 are free, and each of the others costs 100 ms.
    let time = start.elapsed();
    assert!(time >= Duration::from_millis(1000), "{time:?}");
    for tap in &taps {
        // One from the start.
        assert_eq!(tap.network().offloads.len(), 11);
    }

    // A command that waits does not outlive a reset, and what does not change the tap does not
    // wait. Neither does a reset make new changes possible.
    let [first, mut second] = drivers;
    let mut first = first;
    for index in 10..32 {
        first.command(index, &changes(index));
    }
    assert_eq!(second.execute(&[3, 0]), OK);
    assert_eq!(second.execute(&set_offloads(GUEST_CHECKSUM)), OK);
    first.reset();
    let mut first = Driver::new(&machine, &taps[0], COMMANDS);
    assert_eq!(first.execute(&[3, 0]), OK);
    assert!(!first.has_result());
}

/// Whatever the driver writes, each command gets a result, and the tap only offloads that the
/// driver has chosen.
#[test]
fn random_commands() {
    let limit = OffloadLimit::new();
    let (nic, tap) = nic_with(limit.clone());
    let (machine, _) = machine(&nic);
    let random = &mut Random(0x33);
    let (mut succeeded, mut failed) = (0, 0);
    for _ in 0..20 {
        let features = COMMANDS & !if random.one_in(2) { GUEST_TSO6 } else { 0 };
        limit.clear_for_test();
        let mut driver = Driver::new(&machine, &tap, features);
        for _ in 0..50 {
            limit.clear_for_test();
            let bits = random.next() & (COMMANDS | if random.one_in(8) { u64::MAX } else { 0 });
            let bits = bits & !(CONTROL_QUEUE | OFFLOADS_FEATURE | ANNOUNCE_FEATURE | MERGEABLE);
            let mut command = set_offloads(bits);
            if random.one_in(4) {
                command[random.within(0..2) as usize] = random.within(0..7) as u8;
            }
            if random.one_in(8) {
                command.truncate(random.within(0..11) as usize);
            }
            let before = tap.network().offloads.len();
            match driver.execute(&command) {
                OK if command[0] == 5 => {
                    succeeded += 1;
                    assert_eq!(bits & !features, 0, "{command:x?}");
                    assert_eq!(tap.network().offloads.last(), Some(&offloads(bits)));
                }
                OK => assert_eq!(command, [3, 0]),
                result => {
                    failed += 1;
                    assert_eq!(result, ERROR, "{command:x?}");
                    assert_eq!(tap.network().offloads.len(), before);
                }
            }
        }
        driver.reset();
    }
    assert!(succeeded > 100 && failed > 100, "{succeeded} {failed}");
}

/// The operator learns that the host does not answer, also if the thread for the change has ended
/// because of a bug. A command that ends in time is no event.
#[test]
fn a_command_that_does_not_end_is_reported_once() {
    std::thread::scope(|scope| {
        for panics in [false, true] {
            scope.spawn(move || check_unfinished_command(panics));
        }
    });
}

fn check_unfinished_command(panics: bool) {
    let (nic, tap) = nic();
    let (machine, _) = machine(&nic);
    let events = machine.events.lock().unwrap();
    let mut driver = Driver::new(&machine, &tap, COMMANDS);
    assert_eq!(driver.execute(&set_offloads(GUEST_CHECKSUM)), OK);
    tap.network().refuses_offloads = Some(libc::EIO);
    assert_eq!(driver.execute(&set_offloads(0)), ERROR);
    // If one of these was left, its event would come too early.
    std::thread::sleep(Duration::from_secs(1));

    let before = tap.network().offloads.len();
    tap.network().panics = panics;
    let busy = (!panics).then(|| tap.busy.lock().unwrap());
    let start = Instant::now();
    driver.command(0, &set_offloads(GUEST_CHECKSUM));
    wait_until("the change", || tap.network().offloads.len() > before);
    let event = events.recv_timeout(TIMEOUT);
    let time = start.elapsed();
    assert_eq!(event, Ok(Event::IoNotFinished { slot: SLOT.into() }));
    assert!(time >= Duration::from_secs(30), "{time:?}");
    // It is no failure, and the device goes on with everything else.
    assert_eq!(driver.device.status() & NEEDS_RESET, 0);
    assert!(!driver.has_result());
    driver.offer([0], 2000);
    driver.arrive([frame(60, 1)]);
    assert_eq!(driver.received_frame(), Some(frame(60, 1)));

    let mut work = HostWork::without_control();
    let io = work.wait_for_io(SLOT.into());
    machine.functions[0].vm_ended(&mut work.operations, io);
    // Whoever creates the next VM learns which device it is.
    assert!(!work.io[0].is_done());
    if let Some(busy) = busy {
        drop(busy);
        wait_until("the end of the change", || work.io[0].is_done());
    }
    assert!(events.try_recv().is_err());
}

/// The host still works on the change when the VM is gone.
#[test]
fn the_end_of_the_vm_does_not_wait_for_a_change() {
    let (nic, tap) = nic();
    let before = {
        let (machine, _) = machine(&nic);
        let mut driver = Driver::new(&machine, &tap, COMMANDS);
        let before = tap.network().offloads.len();
        let busy = tap.busy.lock().unwrap();
        driver.command(0, &set_offloads(0));
        wait_until("the change", || tap.network().offloads.len() > before);
        let _ = driver;
        drop(machine);
        drop(busy);
        before
    };
    // The next VM waits for it, and then sets its own.
    let (machine, _) = machine(&nic);
    let mut driver = Driver::new(&machine, &tap, COMMANDS);
    assert_eq!(tap.network().offloads.len(), before + 2);
    assert_eq!(driver.execute(&[3, 0]), OK);
}
