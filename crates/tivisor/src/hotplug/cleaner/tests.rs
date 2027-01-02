//! The end of removed devices whose steps hang, panic or take long, without a VM.

use std::fs::File;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use super::*;
use crate::bus::ConfigChange;
use crate::config_space::Decoding;
use crate::device_names::DeviceNames;
use crate::host_work::UnfinishedIo;
use crate::hotplug::ready_tests::new_file;
use crate::hotplug::{
    FlushFailure, Flushed, Gone, LeftOpen, LostWrites, OpenFile, PortDevice, PortInUse,
    ReadyDevice, Reference, Removed,
};
use crate::lists;
use crate::pci::{IoCompletion, PciFunction, Saveable, SlowOperations, StopCompletion};
use crate::seccomp::tests::THREADS_LEFT;
use crate::virtio::tests::net::unused_nic;
use crate::virtio::{Disk, DiskOptions};

const TIMEOUT: Duration = Duration::from_secs(60);
/// How long to watch something that must not happen.
const WATCH: Duration = Duration::from_millis(20);

#[test]
fn the_lists_are_known() {
    let all = Tasks {
        flush: true,
        check_disks: true,
        check_nics: true,
    };
    lists::check("hotplug", &allowed(all), &[]);
    let only_flush = Tasks {
        flush: true,
        ..Tasks::default()
    };
    lists::check("hotplug without new devices", &allowed(only_flush), &[]);
    let nothing = Tasks::default();
    lists::check("hotplug without disks", &allowed(nothing), &[]);
    let file = File::open("/dev/null").unwrap();
    let known = [(file.as_raw_fd(), "DISK")];
    lists::check(
        "hotplug-cleanup",
        &cleanup::allowed(Some(file.as_raw_fd())),
        &known,
    );
    // The kernel ends the process if the thread needs more than the one that creates it.
    let missing = allowed(only_flush).missing(&cleanup::allowed(Some(file.as_raw_fd())));
    assert_eq!(missing, [""; 0]);
    let missing = allowed(nothing).missing(&cleanup::allowed(None));
    assert_eq!(missing, [""; 0]);
}

/// What happens to a device, in this order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    /// On the thread `hotplug`.
    Find,
    Drop,
    Flush,
    Close,
    Lost,
    /// The machine learns about the lost writes.
    Tell,
    /// The port can be used again.
    Free,
    /// Whoever waits for the same file can close it.
    Leave,
    /// Nothing is left of a device that was never behind its port.
    Discarded,
}

const STEPS: [Step; 7] = [
    Step::Find,
    Step::Drop,
    Step::Flush,
    Step::Close,
    Step::Lost,
    Step::Tell,
    Step::Free,
];

#[derive(Default)]
struct Log {
    steps: Vec<(u8, Step)>,
    events: Vec<Event>,
    hangs: Vec<(u8, Step)>,
    /// Each one panics once.
    panics: Vec<(u8, Step)>,
    /// The next event causes a panic.
    refuses_event: bool,
}

/// All devices of a test.
#[derive(Default)]
struct World {
    log: Mutex<Log>,
    changed: Condvar,
}

impl World {
    fn lock(&self) -> MutexGuard<'_, Log> {
        self.log.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn reach(&self, port: u8, step: Step) {
        let this = (port, step);
        let mut log = self.lock();
        log.steps.push(this);
        if let Some(index) = log.panics.iter().position(|other| *other == this) {
            log.panics.remove(index);
            drop(log);
            panic!("a part of the test");
        }
        while log.hangs.contains(&this) {
            log = self.changed.wait(log).unwrap();
        }
    }

    fn release(&self) {
        self.lock().hangs.clear();
        self.changed.notify_all();
    }

    fn steps(&self, port: u8) -> Vec<Step> {
        let log = self.lock();
        let own = log.steps.iter().filter(|(p, _)| *p == port);
        own.map(|(_, step)| *step).collect()
    }

    fn count(&self, port: u8, step: Step) -> usize {
        self.steps(port).iter().filter(|s| **s == step).count()
    }

    fn wait_for(&self, port: u8, step: Step) {
        let end = Instant::now() + TIMEOUT;
        while self.count(port, step) == 0 {
            assert!(Instant::now() < end, "{step:?} of {port} does not come");
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn events(&self) -> Vec<Event> {
        self.lock().events.clone()
    }
}

impl Ports for World {
    fn change_ended(&self, port: u8, _: Option<Gone>) {
        self.reach(port, Step::Free);
    }
    fn discard_ended(&self, port: u8, _: Option<u64>) {
        self.reach(port, Step::Discarded);
    }
    fn has_lost_writes(&self, slot: PciSlot) {
        self.reach(slot.device(), Step::Tell);
    }
    fn report(&self, event: Event) {
        let mut log = self.lock();
        log.events.push(event);
        if std::mem::take(&mut log.refuses_event) {
            drop(log);
            panic!("a part of the test");
        }
    }
}

/// How a file behaves.
#[derive(Clone)]
struct Options {
    needs_flush: bool,
    flush: Result<(), FlushFailure>,
    /// Until then, somebody else has the file too.
    is_shared_until: Option<Instant>,
    /// Somebody else has it and wants to be the last.
    is_wanted: bool,
    /// No threads can be created at first.
    has_no_threads: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            needs_flush: true,
            flush: Ok(()),
            is_shared_until: None,
            is_wanted: false,
            has_no_threads: false,
        }
    }
}

struct Device {
    world: Arc<World>,
    port: u8,
    /// The threads may not open files.
    file: Arc<File>,
    options: Options,
}

struct DeviceFile {
    world: Arc<World>,
    port: u8,
    file: Arc<File>,
    options: Options,
}

impl Drop for Device {
    fn drop(&mut self) {
        self.world.reach(self.port, Step::Drop);
    }
}

impl PciFunction for Device {
    fn config_read(&self, _: usize, _: &mut [u8]) {}
    fn config_write(&self, _: usize, _: &[u8]) -> Option<ConfigChange> {
        None
    }
    fn decoding(&self) -> Decoding {
        unreachable!("nobody can find it any more")
    }
    fn bus_master_disabled(&self, _: &mut SlowOperations, _: IoCompletion) {}
    fn stop(&self, _: StopCompletion) {}
    fn resume(&self, _: &mut SlowOperations) {}
    fn oldest_io(&self) -> Option<Instant> {
        None
    }
    fn saveable(&self) -> Option<&dyn Saveable> {
        None
    }
    fn left_open(&self) -> Option<LeftOpen> {
        if self.options.has_no_threads {
            let is_first = self.world.count(self.port, Step::Find) == 0;
            THREADS_LEFT.set(if is_first { 0 } else { usize::MAX });
        }
        self.world.reach(self.port, Step::Find);
        Some(LeftOpen::new(DeviceFile {
            world: Arc::clone(&self.world),
            port: self.port,
            file: Arc::clone(&self.file),
            options: self.options.clone(),
        }))
    }
}

impl OpenFile for DeviceFile {
    fn to_flush(&self) -> Option<BorrowedFd<'_>> {
        self.options.needs_flush.then(|| self.file.as_fd())
    }
    fn flush(&mut self) -> Result<(), FlushFailure> {
        self.world.reach(self.port, Step::Flush);
        self.options.flush.clone()
    }
    fn close(&mut self) -> bool {
        self.world.reach(self.port, Step::Close);
        let end = self.options.is_shared_until;
        !self.options.is_wanted && end.is_none_or(|end| end <= Instant::now())
    }
    fn leave_to_others(&mut self) {
        self.world.reach(self.port, Step::Leave);
        self.options.is_wanted = false;
    }
    fn lost(&self) -> LostWrites {
        self.world.reach(self.port, Step::Lost);
        lost(self.port)
    }
}

/// Another value for each port.
fn lost(port: u8) -> LostWrites {
    LostWrites {
        failed: port.into(),
        unknown: 1,
    }
}

type Results = Receiver<End>;

struct Test {
    world: Arc<World>,
    cleaner: Cleaner,
}

impl Test {
    fn new() -> Self {
        Self {
            world: Arc::default(),
            cleaner: Cleaner::new().unwrap(),
        }
    }

    fn device(&self, port: u8, options: Options, report_at: Instant) -> RemovedDevice {
        let world = Arc::clone(&self.world);
        let device = Device {
            world,
            port,
            file: Arc::new(File::open("/dev/null").unwrap()),
            options,
        };
        let ports = Arc::downgrade(&self.world) as Weak<dyn Ports>;
        let in_use = PortInUse::new(port, ports);
        RemovedDevice::new(vec![Arc::new(device)], report_at, in_use)
    }

    fn clean(&self, device: RemovedDevice) -> Results {
        let (reply, result) = channel();
        self.cleaner.clean(device, reply);
        result
    }

    fn remove(&self, port: u8, options: Options) -> Results {
        self.clean(self.device(port, options, Instant::now() + TIMEOUT))
    }

    #[track_caller]
    fn check(&self, port: u8, result: &Results, flushed: &Flushed) {
        let end = result.recv_timeout(TIMEOUT).unwrap();
        let expected = Removed {
            flushed: flushed.clone(),
            lost: lost(port),
        };
        assert!(
            matches!(&end, End::Removed(removed) if *removed == expected),
            "{end:?}"
        );
        // The port is free before the result comes.
        assert_eq!(self.world.steps(port).last(), Some(&Step::Free));
        assert_eq!(self.world.count(port, Step::Free), 1);
    }
}

#[test]
fn a_device_ends_before_its_file() {
    let test = Test::new();
    let result = test.remove(6, Options::default());
    test.check(6, &result, &Flushed::Done);
    assert_eq!(test.world.steps(6), STEPS);

    // I/O of a VM that has ended can still write.
    let mut device = test.device(7, Options::default(), Instant::now() + TIMEOUT);
    let ((first, a), (second, b)) = (UnfinishedIo::begin(7.into()), UnfinishedIo::begin(7.into()));
    device.io = vec![a, b];
    let result = test.clean(device);
    test.world.wait_for(7, Step::Drop);
    for io in [first, second] {
        thread::sleep(WATCH);
        assert_eq!(test.world.steps(7), STEPS[..2]);
        io.complete();
    }
    test.check(7, &result, &Flushed::Done);
    assert_eq!(test.world.steps(7), STEPS);
    assert_eq!(test.world.events(), []);
}

#[test]
fn a_flush_can_fail_or_not_be_needed() {
    let test = Test::new();
    for (port, flush, is_new) in [(6, "new", true), (7, "known", false)] {
        let error = String::from(flush);
        let options = Options {
            flush: Err(FlushFailure { error, is_new }),
            ..Options::default()
        };
        let result = test.remove(port, options);
        // The file is closed all the same.
        test.check(port, &result, &Flushed::Failed(flush.into()));
        assert_eq!(test.world.steps(port), STEPS);
    }
    let events = test.world.events();
    let [Event::DiskError { slot, error }] = &events[..] else {
        panic!("{events:?}");
    };
    assert_eq!(*slot, PciSlot::behind_port(6, 0));
    assert!(error.contains("after its removal: new"), "{error}");

    let options = Options {
        needs_flush: false,
        ..Options::default()
    };
    let result = test.remove(8, options);
    test.check(8, &result, &Flushed::NotNeeded);
    assert_eq!(test.world.count(8, Step::Flush), 0);
}

/// Whoever removes a device does not wait, and the other devices do not either. The operator learns it
/// once.
#[test]
fn a_step_that_hangs_delays_nothing_else() {
    let steps = [Step::Drop, Step::Flush, Step::Close];
    let test = Test::new();
    let mut results = Vec::new();
    let (io, unfinished) = UnfinishedIo::begin(9.into());
    for (port, step) in (6..).zip(steps) {
        test.world.lock().hangs.push((port, step));
        let device = test.device(port, Options::default(), Instant::now() + WATCH);
        results.push(test.clean(device));
    }
    // The I/O takes long.
    let mut device = test.device(9, Options::default(), Instant::now() + WATCH);
    device.io = vec![unfinished];
    results.push(test.clean(device));
    for port in 20..25 {
        let result = test.remove(port, Options::default());
        test.check(port, &result, &Flushed::Done);
    }
    let end = Instant::now() + TIMEOUT;
    while test.world.events().len() < 4 {
        assert!(Instant::now() < end, "{:?}", test.world.events());
        thread::sleep(WATCH);
    }
    for result in &results {
        assert!(matches!(
            result.recv_timeout(WATCH),
            Err(RecvTimeoutError::Timeout)
        ));
    }
    let mut events = test.world.events();
    events.sort_by_key(|event| match event {
        Event::IoNotFinished { slot } => slot.device(),
        event => panic!("{event:?}"),
    });
    let slots = (6..10).map(|port| PciSlot::behind_port(port, 0));
    let expected: Vec<_> = slots.map(|slot| Event::IoNotFinished { slot }).collect();
    assert_eq!(events, expected);

    test.world.release();
    io.complete();
    for (port, result) in (6..).zip(results) {
        test.check(port, &result, &Flushed::Done);
        assert_eq!(test.world.steps(port), STEPS);
    }
    assert_eq!(test.world.events().len(), 4);
}

/// Someone who has told it already does not want it again.
#[test]
fn a_known_delay_is_not_reported() {
    let test = Test::new();
    test.world.lock().hangs.push((6, Step::Close));
    let mut device = test.device(6, Options::default(), Instant::now());
    device.report_at = None;
    let result = test.clean(device);
    test.world.wait_for(6, Step::Close);
    thread::sleep(WATCH);
    assert_eq!(test.world.events(), []);
    test.world.release();
    test.check(6, &result, &Flushed::Done);
}

/// Another thread goes on where the last one has stopped. Only the flush is not repeated, because it
/// could wrongly succeed then.
#[test]
fn a_panic_in_any_step_loses_no_job() {
    let steps = [
        Step::Find,
        Step::Drop,
        Step::Flush,
        Step::Close,
        Step::Lost,
        Step::Tell,
    ];
    let test = Test::new();
    let mut results = Vec::new();
    for (port, step) in (6..).zip(steps) {
        test.world.lock().panics.push((port, step));
        results.push(test.remove(port, Options::default()));
    }
    for ((port, step), result) in (6..).zip(steps).zip(results) {
        let expected = match step {
            Step::Flush => Flushed::Failed("the flush has panicked".into()),
            _ => Flushed::Done,
        };
        test.check(port, &result, &expected);
        for (once, count) in [(Step::Drop, 1), (Step::Flush, 1)] {
            assert_eq!(test.world.count(port, once), count, "{step:?}");
        }
    }
    assert_eq!(test.world.lock().panics, []);
    let events = test.world.events();
    let is_expected = |event: &Event| {
        matches!(event, Event::DiskError { slot, error }
            if *slot == PciSlot::behind_port(8, 0) && error.contains("panicked"))
    };
    assert!(events.len() == 1 && is_expected(&events[0]), "{events:?}");
}

#[test]
fn a_job_waits_for_a_thread() {
    let test = Test::new();
    let options = Options {
        has_no_threads: true,
        ..Options::default()
    };
    let result = test.remove(6, options);
    test.check(6, &result, &Flushed::Done);
    let expected: Vec<_> = [Step::Find].into_iter().chain(STEPS).collect();
    assert_eq!(test.world.steps(6), expected);
}

/// Nobody tells when the last reference is gone. The question does not need the CPU all the time.
#[test]
fn a_file_that_others_use_is_rarely_asked_for() {
    let test = Test::new();
    let end = Instant::now() + Duration::from_millis(600);
    let options = Options {
        is_shared_until: Some(end),
        ..Options::default()
    };
    let result = test.remove(6, options);
    test.check(6, &result, &Flushed::Done);
    assert!(Instant::now() >= end);
    let count = test.world.count(6, Step::Close);
    assert!((2..=12).contains(&count), "{count}");
}

/// The machine ends, but its last device is still being cleaned up. That goes on, and then the thread
/// ends.
#[test]
fn the_thread_ends_after_the_last_job() {
    let world = Arc::<World>::default();
    let (orders, receiver) = channel();
    let mut jobs = Jobs::new(receiver, orders.clone());
    let runner = thread::spawn(move || {
        jobs.run();
        jobs.known.len()
    });
    let test = Test {
        world,
        cleaner: Cleaner {
            orders,
            tasks: Tasks::default(),
            checks: Slots::default(),
        },
    };
    test.world.lock().hangs.push((6, Step::Flush));
    let result = test.remove(6, Options::default());
    let Test { world, cleaner } = test;
    drop(cleaner);
    world.wait_for(6, Step::Flush);
    thread::sleep(WATCH);
    assert!(!runner.is_finished());
    world.release();
    assert!(result.recv_timeout(TIMEOUT).is_ok());
    assert_eq!(runner.join().unwrap(), 0);
    assert_eq!(world.steps(6), STEPS);
}

/// If the machine is gone, there is nobody to tell anything.
#[test]
fn nobody_needs_to_know_the_result() {
    let test = Test::new();
    let world = Arc::<World>::default();
    let options = Options {
        flush: Err(FlushFailure {
            error: "new".into(),
            is_new: true,
        }),
        ..Options::default()
    };
    let mut device = test.device(6, options, Instant::now());
    device.in_use = PortInUse::new(6, Weak::<World>::new());
    drop(test.clean(device));
    test.world.wait_for(6, Step::Lost);
    drop(world);
}

/// Nobody can say then whether the port is free. But the device is gone, and whoever waits learns that.
#[test]
fn a_panic_when_the_port_is_freed_does_not_keep_the_result() {
    let test = Test::new();
    test.world.lock().panics.push((6, Step::Free));
    let result = test.remove(6, Options::default());
    test.check(6, &result, &Flushed::Done);
    assert_eq!(test.world.steps(6), STEPS);
    let result = test.remove(7, Options::default());
    test.check(7, &result, &Flushed::Done);
}

/// The next thread knows the result of the flush.
#[test]
fn a_panic_with_the_event_does_not_repeat_the_flush() {
    let test = Test::new();
    test.world.lock().refuses_event = true;
    let error = String::from("new");
    let options = Options {
        flush: Err(FlushFailure {
            error,
            is_new: true,
        }),
        ..Options::default()
    };
    let result = test.remove(6, options);
    test.check(6, &result, &Flushed::Failed("new".into()));
    assert_eq!(test.world.count(6, Step::Flush), 1);
    assert_eq!(test.world.events().len(), 1);
}

/// Another device can be behind the port, so nothing may look like a failure of that one: there is no flush,
/// no event and no lost write. But whoever wants all files waits until this one is closed.
#[test]
fn a_device_that_was_never_there_only_goes() {
    let test = Test::new();
    let discard = |port, options| {
        let mut device = test.device(port, options, Instant::now());
        // The change that this has begun with must not end the one of the other device.
        device.in_use.is_discarded = true;
        device.report_at = None;
        test.clean(device)
    };
    let fails = || Options {
        flush: Err(FlushFailure {
            error: "it was not even written".into(),
            is_new: true,
        }),
        ..Options::default()
    };
    // So the thread may not flush it either.
    for is_discarded in [false, true] {
        let mut device = test.device(5, Options::default(), Instant::now());
        device.in_use.is_discarded = is_discarded;
        let mut cleaning = Cleaning::new(device, channel().0);
        cleaning.find_files();
        assert_eq!(cleaning.file_to_flush().is_none(), is_discarded);
    }

    let result = discard(6, fails());
    result.recv_timeout(TIMEOUT).unwrap();
    let expected = [Step::Find, Step::Drop, Step::Close, Step::Discarded];
    assert_eq!(test.world.steps(6), expected);

    // The threads of the device can need a moment.
    let end = Instant::now() + WATCH;
    let options = Options {
        is_shared_until: Some(end),
        ..fails()
    };
    discard(7, options).recv_timeout(TIMEOUT).unwrap();
    assert!(Instant::now() >= end);
    assert_eq!(test.world.count(7, Step::Leave), 0);

    // Two that wait for each other would wait forever.
    let options = Options {
        is_wanted: true,
        ..fails()
    };
    discard(8, options).recv_timeout(TIMEOUT).unwrap();
    let steps = test.world.steps(8);
    assert_eq!(
        steps[steps.len() - 3..],
        [Step::Leave, Step::Close, Step::Discarded]
    );
    for port in 6..9 {
        for step in [Step::Flush, Step::Lost, Step::Tell, Step::Free] {
            assert_eq!(test.world.count(port, step), 0, "{port} {step:?}");
        }
    }
    assert_eq!(test.world.events(), []);
}

#[test]
fn only_the_last_reference_gets_the_value() {
    let value = Arc::new(1);
    let mut first = Reference::Own(Arc::clone(&value));
    let mut second = Reference::Own(Arc::clone(&value));
    drop(value);
    assert!(first.take().is_err());
    assert!(second.take().is_err());
    first.leave_to_others();
    assert!(first.take().is_err());
    assert!(matches!(second.take(), Ok(Some(1))));
    for reference in [&mut first, &mut second] {
        assert!(matches!(reference.take(), Ok(None)));
    }

    // It can also be the last after all.
    let value = Arc::new(2);
    let mut last = Reference::Own(Arc::clone(&value));
    last.leave_to_others();
    // Asking changes nothing.
    for _ in 0..2 {
        assert!(last.take().is_err());
    }
    drop(value);
    assert!(matches!(last.take(), Ok(None)));
}

/// Two clean-ups have the same real device, and one of them cannot end its `close`. The other one must not
/// tell that the file is closed, although nobody can get it any more.
#[test]
fn nobody_says_that_a_file_is_closed_while_another_one_closes_it() {
    for is_disk in [true, false] {
        println!("disk: {is_disk}");
        let files = DeviceFiles::default();
        let (ready, device) = if is_disk {
            let disk = Disk::new(direct(new_file()), DiskOptions::default()).unwrap();
            let device = disk.watch_for_test();
            (ReadyDevice::from_disk(disk, &files), device)
        } else {
            let nic = unused_nic();
            let device = nic.watch_for_test();
            (ReadyDevice::from_nic(nic, true, &files), device)
        };
        let ready = Arc::new(PortDevice {
            ready: ready.unwrap(),
            name: DeviceNames::default().reserve("one"),
        });
        let test = Test::new();
        // Nobody can close the file now.
        let held = files.hold_for_test();
        for port in [6, 7] {
            let ports = Arc::downgrade(&test.world) as Weak<dyn Ports>;
            let in_use = PortInUse::discarded(port, None, ports);
            let mut removed = RemovedDevice::new(Vec::new(), Instant::now(), in_use)
                .with_ready(Some(Arc::clone(&ready)));
            removed.report_at = None;
            test.cleaner.clean(removed, channel().0);
        }
        drop(ready);
        let end = Instant::now() + TIMEOUT;
        while device.strong_count() != 0 {
            assert!(Instant::now() < end, "nobody begins to close it");
            thread::sleep(Duration::from_millis(1));
        }
        // The other one looks at least twice in this time.
        thread::sleep(Duration::from_millis(1100));
        for port in [6, 7] {
            assert_eq!(test.world.count(port, Step::Discarded), 0, "{port}");
        }
        drop(held);
        for port in [6, 7] {
            test.world.wait_for(port, Step::Discarded);
        }
        assert_eq!(files.len(), 0);
    }
}

fn direct(file: std::os::fd::OwnedFd) -> std::os::fd::OwnedFd {
    // SAFETY: the descriptor is open.
    let result = unsafe {
        let flags = libc::O_RDWR | libc::O_DIRECT;
        libc::fcntl(file.as_raw_fd(), libc::F_SETFL, flags)
    };
    assert_eq!(result, 0);
    file
}
