//! Drivers that break the rules, and a host that refuses something (S-Q5).

use super::requests::LoneDisk;
use super::*;
use crate::devices::Health;
use crate::host_work::{ReportedFailures, Wake};
use crate::pci::{PciFunction, SlowOperations};
use crate::range_map::AddressRange;

const READY: u8 = ACKNOWLEDGE | DRIVER | FEATURES_OK;
const RUNNING: u8 = READY | DRIVER_OK;

#[track_caller]
pub(super) fn failure(machine: &Machine) -> String {
    match machine.events.lock().unwrap().recv_timeout(TIMEOUT) {
        Ok(Event::DeviceFailed {
            slot: PCI_SLOT,
            error,
        }) => error,
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_violation_stops_only_this_device() {
    let machine = Machine::new([rng(), rng()]);
    let device = machine.first();
    let other = machine.device(SLOT + 1);
    let mut other_queue = other.start();
    for round in 0..3 {
        let mut queue = device.start();
        device.read_random(&mut queue);
        // The first request is good, and the second one does not exist.
        queue.offer_buffer(0, 64);
        queue.offer(100);
        device.notify(0);
        wait_until("NEEDS_RESET", || device.status() == RUNNING | NEEDS_RESET);
        // The guest can see the result of the first request, so it gets that interrupt too.
        assert_eq!(queue.wait_for_used(), (0, 64));
        let mut messages = Vec::new();
        wait_until("both interrupts", || {
            messages.extend(device.messages());
            messages.len() >= 2
        });
        assert_eq!(messages, [0x41, 0x40]);
        // The configuration interrupt also sets its bit with MSI-X.
        assert_eq!(device.read8(pci::ISR), 0b10);

        // The queue is not used any more.
        let content = queue.content();
        queue.offer_buffer(1, 64);
        let changed = queue.content();
        assert_ne!(changed, content);
        device.notify(0);
        std::thread::sleep(WATCH);
        assert_eq!(queue.content(), changed);
        assert_eq!(device.messages(), [0; 0]);

        // A driver that does not know the bit can write the status.
        device.set_status(RUNNING);
        assert_eq!(device.status(), RUNNING | NEEDS_RESET);
        other.read_random(&mut other_queue);

        // The operator is told once a minute at most.
        if round == 0 {
            let error = failure(&machine);
            assert!(error.contains("descriptor 100 does not exist"), "{error}");
        }
        device.reset();
    }
    device.read_random(&mut device.start());
    let more: Vec<_> = machine.events.lock().unwrap().try_iter().collect();
    assert_eq!(more, []);
}

#[test]
fn an_invalid_queue_cannot_be_enabled() {
    type Break = fn(&Device);
    let cases: [(Break, &str); 7] = [
        (|d| d.write16(common::QUEUE_SIZE, 0), "size 0"),
        (|d| d.write16(common::QUEUE_SIZE, 3), "size 3"),
        (|d| d.write16(common::QUEUE_SIZE, 16), "size 16"),
        (
            |d| d.write32(common::QUEUE_DESCRIPTORS, 0x1008),
            "not aligned",
        ),
        (
            |d| d.write32(common::QUEUE_AVAILABLE, 0x1001),
            "not aligned",
        ),
        (|d| d.write32(common::QUEUE_USED, 0x1002), "not aligned"),
        (
            |d| d.write32(common::QUEUE_USED + 4, 0xffff_ffff),
            "not RAM",
        ),
    ];
    for (break_it, expected) in cases {
        let machine = Machine::with_rng();
        let device = machine.first();
        device.enable_pci();
        device.enable_msix();
        device.write16(common::CONFIG_VECTOR, 0);
        device.negotiate(VERSION_1);
        for (field, address) in [
            (common::QUEUE_DESCRIPTORS, 0x10_0000),
            (common::QUEUE_AVAILABLE, 0x10_1000),
            (common::QUEUE_USED, 0x10_2000),
        ] {
            device.write32(field, address);
        }
        break_it(&device);
        device.write16(common::QUEUE_ENABLE, 1);
        assert_eq!(device.read16(common::QUEUE_ENABLE), 0);
        assert_eq!(device.status(), READY | NEEDS_RESET);
        let error = failure(&machine);
        assert!(error.contains(expected), "{error}");
        // It cannot start, and before DRIVER_OK there is no interrupt.
        device.set_status(RUNNING);
        assert_eq!(device.status(), RUNNING | NEEDS_RESET);
        device.notify(0);
        std::thread::sleep(WATCH);
        assert_eq!(device.messages(), [0; 0]);

        device.reset();
        device.read_random(&mut device.start());
    }
}

/// After a failure the driver finds nothing of the last attempt.
#[test]
fn a_device_that_cannot_start_needs_a_reset() {
    let (disk, state) = Disk::device();
    let machine = Machine::new([disk]);
    let device = machine.first();
    state.refuse_start.store(true, Ordering::SeqCst);
    let queue = device.start();
    assert_eq!(device.status(), RUNNING | NEEDS_RESET);
    assert_eq!(device.messages(), [0x40]);
    assert!(failure(&machine).contains("the host returned an error"));
    state.refuse_start.store(false, Ordering::SeqCst);
    drop(queue);

    device.reset();
    assert_eq!(device.read16(common::QUEUE_ENABLE), 0);
    assert_eq!(device.read16(common::QUEUE_VECTOR), NO_VECTOR);
    assert_eq!(device.read16(common::CONFIG_VECTOR), NO_VECTOR);
    device.write32(common::DRIVER_FEATURE_SELECT, 1);
    assert_eq!(device.read32(common::DRIVER_FEATURE), 0);
    let mut queue = device.start();
    queue.offer_buffer(0, 64);
    device.notify(0);
    wait_until("the request", || state.in_flight() == 1);
    state.finish_one();
    assert_eq!(queue.wait_for_used(), (0, 4));
}

#[test]
fn a_failed_device_keeps_the_reset_waiting_for_io() {
    let (disk, state) = Disk::device();
    let machine = &Machine::new([disk]);
    let device = machine.first();
    let mut queue = device.start();
    queue.offer_buffer(0, 64);
    device.notify(0);
    wait_until("the request", || state.in_flight() == 1);
    queue.offer(300);
    device.notify(0);
    wait_until("NEEDS_RESET", || device.status() & NEEDS_RESET != 0);
    std::thread::scope(|scope| {
        let reset = scope.spawn(|| machine.first().reset());
        device.wait_for_reset_during_io();
        std::thread::sleep(WATCH);
        assert!(!reset.is_finished());
        state.finish_one();
        reset.join().unwrap();
    });
    assert_eq!(queue.used_index(), 0);
}

#[test]
fn a_bug_in_a_backend_stops_only_this_device() {
    let (disk, state) = Disk::device();
    let machine = Machine::new([disk, rng()]);
    let device = machine.first();
    state.panic_in("process");
    let _queue = device.start();
    wait_until("NEEDS_RESET", || device.status() == RUNNING | NEEDS_RESET);
    assert_eq!(failure(&machine), "a bug in the VMM");
    let other = machine.device(SLOT + 1);
    other.read_random(&mut other.start());
    state.panic_in(None);
    device.reset();
    let mut queue = device.start();
    queue.offer_buffer(0, 64);
    device.notify(0);
    wait_until("the request", || state.in_flight() == 1);
    state.finish_one();
    queue.wait_for_used();
}

/// The code between the backend and the queues has a bug: the interrupt cannot be sent, also not the
/// one that tells the driver about the failure. The thread of the device continues.
#[test]
fn a_bug_outside_of_the_backend_stops_only_this_device() {
    let machine = Machine::new([rng(), rng()]);
    let device = machine.first();
    for _ in 0..2 {
        let mut queue = device.start();
        machine.logs[0].panic_in_send.store(true, Ordering::SeqCst);
        queue.offer_buffer(0, 64);
        device.notify(0);
        wait_until("NEEDS_RESET", || device.status() == RUNNING | NEEDS_RESET);
        wait_until("the failure", || {
            machine.functions[0].health() == Health::Failed("a bug in the VMM".into())
        });
        let other = machine.device(SLOT + 1);
        other.read_random(&mut other.start());
        other.reset();
        machine.logs[0].panic_in_send.store(false, Ordering::SeqCst);
        device.reset();
        device.messages();
        let mut queue = device.start();
        device.read_random(&mut queue);
        device.reset();
    }
    assert_eq!(failure(&machine), "a bug in the VMM");
}

/// Neither the interrupt nor the report of the failure can be sent. The thread of the device goes on all
/// the same, because a vCPU waits for it at the next reset.
#[test]
fn a_bug_in_the_report_of_a_failure_does_not_end_the_thread() {
    #[derive(Default)]
    struct Panics(AtomicBool);
    impl Wake for Panics {
        fn wake(&self) {
            self.0.store(true, Ordering::SeqCst);
            panic!("asked to panic");
        }
    }
    let control = Arc::new(Panics::default());
    let failures = ReportedFailures::default();
    let ((description, create), state) = Disk::device();
    let build: Build = {
        let nobody = Arc::downgrade(&control);
        let reporter = failures.reporter(SLOT.into(), nobody);
        Box::new(move |host| {
            let device = VirtioPci::new(host, &description, create)?;
            // The first one stays.
            device.connect(reporter);
            Ok(device)
        })
    };
    let (machine, ..) = Machine::build_from([build], None).unwrap();
    let device = machine.first();
    let mut queue = device.start();
    queue.offer_buffer(0, 64);
    queue.offer_buffer(1, 64);
    device.notify(0);
    wait_until("the requests", || state.in_flight() == 2);
    machine.logs[0].panic_in_send.store(true, Ordering::SeqCst);
    state.finish_one();
    wait_until("the report", || control.0.load(Ordering::SeqCst));
    machine.logs[0].panic_in_send.store(false, Ordering::SeqCst);
    std::thread::scope(|scope| {
        let reset = scope.spawn(|| machine.first().reset());
        device.wait_for_reset_during_io();
        state.finish_one();
        reset.join().unwrap();
    });
    let mut queue = device.start();
    queue.offer_buffer(0, 64);
    device.notify(0);
    wait_until("the request", || state.in_flight() == 1);
    state.finish_one();
    queue.wait_for_used();
}

/// The thread of the device has to complete the reset, and a vCPU waits for that.
#[test]
fn a_bug_during_a_reset_does_not_keep_the_vcpu() {
    let (disk, state) = Disk::device();
    let machine = Machine::new([disk, rng()]);
    let device = machine.first();
    let mut queue = device.start();
    queue.offer_buffer(0, 64);
    device.notify(0);
    wait_until("the request", || state.in_flight() == 1);
    std::thread::scope(|scope| {
        let reset = scope.spawn(|| machine.first().set_status(0));
        device.wait_for_reset_during_io();
        machine.functions[0].panic_in_next_reset_for_test();
        state.finish_one();
        reset.join().unwrap();
    });
    // As after a panic of the backend in its reset.
    assert!(failure(&machine).contains("only a reset of the VM helps"));
    for status in [0, RUNNING, 0] {
        assert_ne!(device.status() & NEEDS_RESET, 0);
        device.set_status(status);
    }
    let other = machine.device(SLOT + 1);
    other.read_random(&mut other.start());
    assert_eq!(machine.end().0, ControlEnd::Unused);
}

/// A signal would otherwise end the process with the exit code of a failure, although the VM
/// continues.
#[test]
fn a_bug_in_a_backend_is_not_recorded_for_the_thread() {
    let is_recorded = Arc::new(AtomicBool::new(false));
    let for_record = Arc::clone(&is_recorded);
    let mut disk = LoneDisk::started();
    crate::on_panic::set(move || for_record.store(true, Ordering::SeqCst));
    disk.state.panic_in("reset");
    assert!(disk.write(common::STATUS, &[0]));
    disk.apply_registers();
    assert!(!is_recorded.load(Ordering::SeqCst));
    // The next panic is one of the thread.
    crate::on_panic::record();
    assert!(is_recorded.load(Ordering::SeqCst));
}

#[test]
fn a_bug_during_the_start_stops_only_this_device() {
    for method in ["start", "queue_limits"] {
        let (disk, state) = Disk::device();
        let machine = Machine::new([disk, rng()]);
        let device = machine.first();
        state.panic_in(method);
        let queue = device.start();
        assert_eq!(device.status(), RUNNING | NEEDS_RESET);
        assert_eq!(device.messages(), [0x40]);
        assert_eq!(failure(&machine), "a bug in the VMM");
        drop(queue);
        let other = machine.device(SLOT + 1);
        other.read_random(&mut other.start());

        state.panic_in(None);
        device.reset();
        let mut queue = device.start();
        queue.offer_buffer(0, 64);
        device.notify(0);
        wait_until("the request", || state.in_flight() == 1);
        state.finish_one();
        assert_eq!(queue.wait_for_used(), (0, 4));
    }
}

/// Nobody knows what such a backend does next, so the guest never sees the end of the reset.
/// But the vCPU continues, because there is no I/O.
#[test]
fn a_device_whose_reset_fails_never_works_again() {
    let (disk, state) = Disk::device();
    let machine = Machine::new([disk, rng()]);
    let device = machine.first();
    device.start();
    state.panic_in("reset");
    device.set_status(0);
    assert_eq!(device.status(), RUNNING | NEEDS_RESET);
    assert!(failure(&machine).contains("only a reset of the VM helps"));
    state.panic_in(None);
    let turns = state.turns.load(Ordering::SeqCst);
    for status in [0, RUNNING, 0] {
        device.set_status(status);
        assert_eq!(device.status(), RUNNING | NEEDS_RESET);
    }
    device.enable_pci();
    device.notify(0);
    let other = machine.device(SLOT + 1);
    other.read_random(&mut other.start());
    // Neither does it keep the bus master bit from being turned off, nor the VM from ending.
    device.config_write(COMMAND, MEMORY);
    assert_eq!(state.turns.load(Ordering::SeqCst), turns);
    assert_eq!(machine.end().0, ControlEnd::Unused);
}

struct Nobody;

impl Wake for Nobody {
    fn wake(&self) {}
}

/// The control thread can become known at any time while a device reports a failure.
#[test]
fn no_failure_is_lost_while_the_device_is_connected() {
    /// Is formatted in the middle of the report. If somebody could connect then, this does.
    struct Error<'a>(&'a pci::Failures, FailureReporter);
    impl fmt::Display for Error<'_> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            if self.0.is_unlocked() {
                self.0.connect(self.1.clone());
            }
            write!(f, "an error")
        }
    }
    let all = ReportedFailures::default();
    let reporter = all.reporter(SLOT.into(), Weak::<Nobody>::new());
    let reported = || -> Vec<_> {
        let list = all.take(|_| true).into_iter();
        list.map(|failure| failure.error).collect()
    };
    let failures = pci::Failures::default();
    let error = Error(&failures, reporter.clone());
    failures.report(&error);
    assert_eq!(reported(), [""; 0]);
    failures.connect(reporter.clone());
    assert_eq!(reported(), ["an error"]);
    failures.report(&error);
    assert_eq!(reported(), ["an error"]);
}

/// A later one does not take the failures away. The errors of a disk follow the same rule.
#[test]
fn a_device_reports_to_whoever_was_connected_first() {
    let [first, second] = [(); 2].map(|()| ReportedFailures::default());
    let disk = LoneDisk::started();
    for failures in [&first, &second] {
        let nobody = Weak::<Nobody>::new();
        disk.device.connect(failures.reporter(SLOT.into(), nobody));
    }
    disk.state.panic_in("process");
    disk.write(pci::NOTIFY, &[0, 0]);
    let count = |failures: &ReportedFailures| failures.take(|_| true).len();
    let mut counts = [0; 2];
    wait_until("the failure", || {
        counts[0] += count(&first);
        counts[1] += count(&second);
        counts != [0; 2]
    });
    assert_eq!(counts, [1, 0]);
}

/// The operator does not have to know about a failure that is already over.
#[test]
fn a_reset_ends_a_failure() {
    let failures = ReportedFailures::default();
    let mut disk = LoneDisk::started();
    let nobody = Weak::<Nobody>::new();
    disk.device.connect(failures.reporter(SLOT.into(), nobody));
    for error in ["the VMM", "size 0"] {
        if error == "size 0" {
            // An error before the start.
            disk.write(common::STATUS, &[ACKNOWLEDGE | DRIVER]);
            disk.write(common::DRIVER_FEATURE_SELECT, &[1, 0, 0, 0]);
            disk.write(common::DRIVER_FEATURE, &[1, 0, 0, 0]);
            disk.write(common::STATUS, &[READY]);
            disk.write(common::QUEUE_SIZE, &[0, 0]);
            disk.write(common::QUEUE_ENABLE, &[1, 0]);
        } else {
            disk.state.panic_in("process");
            disk.write(pci::NOTIFY, &[0, 0]);
        }
        wait_until("the failure", || {
            assert_eq!(failures.take(|_| false).len(), 0);
            !failures.delayed().is_empty()
        });
        let Health::Failed(text) = disk.device.health() else {
            panic!("the device still works");
        };
        assert!(text.contains(error), "{text}");
        disk.state.panic_in(None);
        assert!(disk.write(common::STATUS, &[0]));
        disk.apply_registers();
        assert!(failures.delayed().is_empty());
        assert_eq!(disk.device.health(), Health::Works);
    }
}

#[test]
fn a_host_without_random_numbers_is_an_error() {
    fn works_once(bytes: &mut [u8]) -> io::Result<()> {
        match bytes.len() {
            1 => Ok(()),
            _ => Err(io::Error::from_raw_os_error(libc::ENOSYS)),
        }
    }
    fn never(_: &mut [u8]) -> io::Result<()> {
        Err(io::Error::from_raw_os_error(libc::EAGAIN))
    }
    let create: Create = Box::new(|signal, _| Ok(Box::new(Rng::with_source(works_once, signal)?)));
    let machine = Machine::new([(Rng::description(), create)]);
    let device = machine.first();
    let mut queue = device.start();
    queue.offer_buffer(0, 64);
    device.notify(0);
    wait_until("NEEDS_RESET", || device.status() == RUNNING | NEEDS_RESET);
    assert_eq!(queue.used_index(), 0);

    let log = Arc::new(Log::default());
    let host = log.host(&machine.memory);
    let result = VirtioPci::new(host, &Rng::description(), |signal, _| {
        Ok(Box::new(Rng::with_source(never, signal)?))
    });
    assert_eq!(result.unwrap_err().raw_os_error(), Some(libc::EAGAIN));
}

#[test]
fn notifications_reach_the_device_with_and_without_ioeventfds() {
    let (disk, state) = Disk::device();
    let machine = Machine::new([disk]);
    let device = machine.first();
    let log = &machine.logs[0];
    let registered = || log.ioeventfds.lock().unwrap().clone();
    // The host refuses all, the second one, and none.
    for left in 0..=2 {
        log.ioeventfds_left.store(left, Ordering::SeqCst);
        device.enable_pci();
        let first = device.bar + pci::NOTIFY;
        assert_eq!(registered(), &[first, first + 4][..left]);
        // This host never sends the signal itself, so the test uses the registers.
        let mut queue = device.start();
        queue.offer_buffer(0, 64);
        device.notify(0);
        wait_until("the request", || state.in_flight() == 1);
        state.finish_one();
        queue.wait_for_used();
        device.reset();
        device.config_write(COMMAND, 0);
        assert_eq!(registered(), [0; 0]);
    }
    let events: Vec<_> = machine.events.lock().unwrap().try_iter().collect();
    assert_eq!(events, []);
}

/// Every call of the host counts for the limit, also those that fail (D-28).
#[test]
fn slow_operations_are_counted() {
    let ((description, create), _) = Disk::device();
    let map = AddressMap::direct_boot(4 << 20, 46).unwrap();
    let memory = Arc::new(GuestMemory::new(&map.ram_ranges()).unwrap());
    let log = Arc::new(Log::default());
    let device = VirtioPci::new(log.host(&memory), &description, create).unwrap();
    let range = AddressRange::new(0x1_0000, 0x1_0000).unwrap();
    for (left, attach, detach) in [(9, 2, 2), (1, 2, 1), (0, 1, 0)] {
        log.ioeventfds_left.store(left, Ordering::SeqCst);
        let mut operations = SlowOperations::default();
        device.attach_bar(0, range, &mut operations).unwrap();
        assert_eq!(operations.count(), attach);
        let mut operations = SlowOperations::default();
        device.detach_bar(0, range, &mut operations).unwrap();
        assert_eq!(operations.count(), detach);
    }
    log.ioeventfds_left.store(2, Ordering::SeqCst);
    let mut operations = SlowOperations::default();
    device.attach_bar(0, range, &mut operations).unwrap();
    log.keep_ioeventfds.store(true, Ordering::SeqCst);
    device.detach_bar(0, range, &mut operations).unwrap_err();
    assert_eq!(operations.count(), 3);
}
