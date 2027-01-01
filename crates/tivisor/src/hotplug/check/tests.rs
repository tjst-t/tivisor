//! Checks with real files on real threads, which have their lists of system calls. Some hang or panic.

use std::os::fd::OwnedFd;
use std::sync::mpsc::{self, Receiver as Results, channel};
use std::sync::{Condvar, MutexGuard};
use std::thread;

use super::super::ready::tests::{
    disk, is_direct, is_locked, new_file, open_again, wait_until_unlocked,
};
use super::super::{Cleaner, cleaner::NotBegun};
use super::*;
use crate::device_files::NotRegistered;
use crate::host::Host;
use crate::isolation::{Isolation, Uses};
use crate::seccomp::tests::THREADS_LEFT;
use crate::virtio::{NicOptions, OffloadLimit};

const TIMEOUT: Duration = Duration::from_secs(60);
/// How long to watch something that must not happen.
const WATCH: Duration = Duration::from_millis(20);
/// For a check that hangs. It has to reach that place before, also on a busy host.
const SHORT: Duration = Duration::from_secs(2);

/// Where a check is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Step {
    /// On the thread `hotplug`, before it creates the other one.
    Create,
    /// Twice for a disk: before the flag and before the lock.
    BeforeChange,
    /// Or after an error.
    AfterLock,
}

/// Keeps checks in a step.
#[derive(Default)]
struct Gate {
    /// How many checks have reached it, and whether they can go on.
    state: Mutex<(usize, bool)>,
    changed: Condvar,
}

impl Gate {
    fn lock(&self) -> MutexGuard<'_, (usize, bool)> {
        self.state.lock().unwrap()
    }

    fn pass(&self) {
        let mut state = self.lock();
        state.0 += 1;
        self.changed.notify_all();
        drop(self.changed.wait_while(state, |state| !state.1).unwrap());
    }

    fn wait_for(&self, count: usize) {
        let wait = |state: &mut (usize, bool)| state.0 < count;
        let result = self.changed.wait_timeout_while(self.lock(), TIMEOUT, wait);
        assert!(!result.unwrap().1.timed_out());
    }

    fn open(&self) {
        self.lock().1 = true;
        self.changed.notify_all();
    }
}

struct Test {
    cleaner: Cleaner,
    files: DeviceFiles,
}

type Ready = Results<Result<ReadyDevice, NotReady>>;

/// Passes the result to the test, which wants every device.
fn receiver() -> (Receiver, Ready) {
    let (sender, results) = channel();
    let receiver = move |result: Result<ReadyDevice, NotReady>| match sender.send(result) {
        Ok(()) => None,
        Err(mpsc::SendError(result)) => result.ok(),
    };
    (Box::new(receiver), results)
}

fn wait_until(what: &str, mut is_true: impl FnMut() -> bool) {
    let end = Instant::now() + TIMEOUT;
    while !is_true() {
        assert!(Instant::now() < end, "{what}");
        thread::sleep(Duration::from_millis(1));
    }
}

impl Test {
    fn new() -> Self {
        Self {
            cleaner: Cleaner::new().unwrap(),
            files: DeviceFiles::default(),
        }
    }

    fn check(&self, file: OwnedFd) -> Ready {
        let (receiver, result) = receiver();
        let device = disk(file, false);
        self.cleaner
            .check(device, &self.files, receiver, Box::new(|| {}))
            .unwrap();
        result
    }

    /// As [`Self::check`], with a limit, and with `act` in each step.
    fn watched(
        &self,
        file: OwnedFd,
        limit: Duration,
        act: impl Fn(Step) + Send + 'static,
    ) -> (Ready, Check) {
        let (receiver, result) = receiver();
        let slot = self.cleaner.take_slot_for_test().unwrap();
        let files = self.files.clone();
        let (mut checking, check) =
            Checking::new(disk(file, false), files, receiver, Box::new(|| {}), slot);
        checking.until = Instant::now() + limit;
        checking.on_step = Some(Box::new(act));
        (result, self.cleaner.begin_check((checking, check)))
    }

    /// As [`Self::watched`], and the check stays in this step until the gate opens.
    fn held(&self, file: OwnedFd, limit: Duration, step: Step) -> (Ready, Check, Arc<Gate>) {
        let gate = Arc::<Gate>::default();
        let for_check = Arc::clone(&gate);
        let (result, check) = self.watched(file, limit, move |reached| {
            if reached == step {
                for_check.pass();
            }
        });
        (result, check, gate)
    }

    fn has_checks(&self) -> usize {
        self.cleaner.checks_for_test()
    }

    fn wait_for_end(&self) {
        wait_until("the checks end", || self.has_checks() == 0);
    }
}

fn result(results: &Ready) -> Result<ReadyDevice, NotReady> {
    results.recv_timeout(TIMEOUT).unwrap()
}

#[test]
fn a_disk_is_ready_after_its_check() {
    let test = Test::new();
    let file = new_file();
    let device = result(&test.check(open_again(&file, false))).unwrap();
    assert!(is_locked(&file));
    test.wait_for_end();
    // The thread is gone, and the device is still there.
    assert!(is_locked(&file));
    let error = result(&test.check(open_again(&file, false))).unwrap_err();
    let NotReady::Registration(NotRegistered::SameDisk) = error else {
        panic!("{error}");
    };
    drop(device);
    wait_until_unlocked(&file);
    let device = result(&test.check(open_again(&file, false))).unwrap();
    drop(device);
    test.wait_for_end();
    assert_eq!(test.files.len(), 0);
}

/// Somebody else has the lock, for example another process.
#[test]
fn a_locked_disk_is_never_ready() {
    let test = Test::new();
    let file = new_file();
    let other = open_again(&file, false);
    crate::virtio::Disk::lock(std::os::fd::AsFd::as_fd(&other), false).unwrap();
    let error = result(&test.check(open_again(&file, false))).unwrap_err();
    assert!(error.to_string().contains("somebody else uses it"));
    test.wait_for_end();
    assert_eq!(test.files.len(), 0);
}

/// For example because the VM has ended. The close can take long, so it is not on the thread that says so.
#[test]
fn the_thread_closes_what_nobody_wants() {
    let test = Test::new();
    let file = new_file();
    let (sender, names) = channel();
    let receiver = move |result: Result<ReadyDevice, _>| {
        let name = thread::current().name().map(String::from);
        sender.send(name).unwrap();
        result.ok()
    };
    let device = disk(open_again(&file, false), false);
    test.cleaner
        .check(device, &test.files, Box::new(receiver), Box::new(|| {}))
        .unwrap();
    let name = names.recv_timeout(TIMEOUT).unwrap();
    assert_eq!(name.as_deref(), Some("hotplug-check"));
    test.wait_for_end();
    wait_until_unlocked(&file);
    assert_eq!(test.files.len(), 0);
}

/// The storage does not answer before the lock. Everything else goes on, and the file is never locked.
#[test]
fn checks_that_hang_have_a_limit() {
    let test = Test::new();
    let files = [(); MOST_CHECKS].map(|()| new_file());
    let held = files.each_ref().map(|file| {
        let file = open_again(file, false);
        test.held(file, SHORT, Step::BeforeChange)
    });
    for (results, ..) in &held {
        assert!(matches!(result(results), Err(NotReady::TimedOut)));
    }
    for (_, _, gate) in &held {
        gate.wait_for(1);
    }
    // They still keep their files and threads.
    assert_eq!((test.files.len(), test.has_checks()), (4, 4));
    let another = new_file();
    let device = disk(open_again(&another, false), false);
    let result_of = test
        .cleaner
        .check(device, &test.files, receiver().0, Box::new(|| {}));
    let Err(NotBegun::TooMany(_)) = result_of else {
        panic!("it has begun");
    };
    assert_eq!(test.files.len(), 4);

    let [first, .., last] = &held;
    first.2.open();
    wait_until("the first one ends", || test.has_checks() == 3);
    wait_until_unlocked(&files[0]);
    // Now another one can come, but not for a disk that somebody still has open.
    let error = result(&test.check(open_again(&files[3], false))).unwrap_err();
    assert!(matches!(
        error,
        NotReady::Registration(NotRegistered::SameDisk)
    ));
    wait_until("it ends", || test.has_checks() == 3);
    drop(result(&test.check(open_again(&files[0], false))).unwrap());
    for (_, _, gate) in &held {
        gate.open();
    }
    test.wait_for_end();
    assert_eq!(test.files.len(), 0);
    files.iter().for_each(wait_until_unlocked);
    // There was only one result.
    assert!(last.0.recv_timeout(WATCH).is_err());
    drop(result(&test.check(open_again(&files[3], false))).unwrap());
}

/// A duplicate shows whether the thread changes the open file after nobody wants it any more.
#[test]
fn a_late_check_does_not_lock_or_change_the_file() {
    let test = Test::new();
    for is_canceled in [false, true] {
        let file = new_file();
        let duplicate = file.try_clone().unwrap();
        let limit = if is_canceled { TIMEOUT } else { SHORT };
        let (results, check, gate) = test.held(file, limit, Step::BeforeChange);
        gate.wait_for(1);
        if is_canceled {
            assert!(check.cancel());
            assert!(!check.cancel());
            // The receiver is gone already.
            assert!(results.recv().is_err());
        } else {
            assert!(matches!(result(&results), Err(NotReady::TimedOut)));
            assert!(!check.cancel());
        }
        assert_eq!(test.files.len(), 1);
        gate.open();
        test.wait_for_end();
        assert_eq!(test.files.len(), 0);
        assert!(!is_direct(&duplicate));
        wait_until_unlocked(&duplicate);
    }
}

/// The storage does not answer after the lock. The lock stays as long as the file is open.
#[test]
fn a_lock_ends_after_a_check_that_hangs() {
    let test = Test::new();
    let file = new_file();
    let ours = open_again(&file, false);
    let (results, _, gate) = test.held(ours, SHORT, Step::AfterLock);
    gate.wait_for(1);
    assert!(matches!(result(&results), Err(NotReady::TimedOut)));
    assert!(is_locked(&file));
    let error = result(&test.check(open_again(&file, false))).unwrap_err();
    assert!(matches!(
        error,
        NotReady::Registration(NotRegistered::SameDisk)
    ));
    gate.open();
    test.wait_for_end();
    wait_until_unlocked(&file);
    drop(result(&test.check(open_again(&file, false))).unwrap());
}

#[test]
fn a_panic_ends_only_its_check() {
    let test = Test::new();
    for step in [Step::BeforeChange, Step::AfterLock] {
        let file = new_file();
        let ours = open_again(&file, false);
        let (results, _) = test.watched(ours, TIMEOUT, move |reached| {
            assert!(reached != step, "a part of the test");
        });
        assert!(matches!(result(&results), Err(NotReady::Panicked)));
        // The file was closed by the panic.
        assert_eq!(test.files.len(), 0);
        wait_until_unlocked(&file);
        drop(result(&test.check(file)).unwrap());
    }
    test.wait_for_end();
}

/// Whoever waits learns it at once. Another thread closes the file later, when there are some again.
#[test]
fn a_host_without_threads_fails_only_the_check() {
    let test = Test::new();
    let file = new_file();
    let duplicate = file.try_clone().unwrap();
    let count = Mutex::new(0);
    let (results, _) = test.watched(file, TIMEOUT, move |step| {
        if step == Step::Create {
            let mut count = count.lock().unwrap();
            *count += 1;
            THREADS_LEFT.set(if *count == 1 { 0 } else { usize::MAX });
        }
    });
    let error = result(&results).unwrap_err();
    assert!(matches!(error, NotReady::NoThread(_)), "{error}");
    assert!(error.to_string().contains("`hotplug-check`"), "{error}");
    test.wait_for_end();
    assert!(!is_direct(&duplicate));
    wait_until_unlocked(&duplicate);
    drop(result(&test.check(duplicate)).unwrap());
}

/// The receiver can need a lock that somebody has who cancels the check.
#[test]
fn a_check_can_be_canceled_with_the_lock_of_its_receiver() {
    let test = Test::new();
    for _ in 0..50 {
        let file = new_file();
        let state = Arc::new(Mutex::new(0));
        let for_receiver = Arc::clone(&state);
        let receiver = move |result: Result<ReadyDevice, _>| {
            *for_receiver.lock().unwrap() += 1;
            result.ok()
        };
        let guard = state.lock().unwrap();
        let device = disk(open_again(&file, false), false);
        let check = test
            .cleaner
            .check(device, &test.files, Box::new(receiver), Box::new(|| {}))
            .unwrap();
        let is_canceled = check.cancel();
        drop(guard);
        test.wait_for_end();
        assert_eq!(*state.lock().unwrap(), i32::from(!is_canceled));
        assert_eq!(test.files.len(), 0);
    }
}

/// Whatever a receiver keeps can use the check when it is dropped.
#[test]
fn a_receiver_is_dropped_without_the_lock() {
    struct Cancels(Arc<Mutex<Option<Check>>>, mpsc::Sender<bool>);

    impl Drop for Cancels {
        fn drop(&mut self) {
            let check = self.0.lock().unwrap().take().unwrap();
            self.1.send(check.cancel()).unwrap();
        }
    }

    let (sender, results) = channel();
    let own = Arc::<Mutex<_>>::default();
    let cancels = Cancels(Arc::clone(&own), sender);
    let receiver = move |result: Result<ReadyDevice, _>| {
        let _cancels = &cancels;
        result.ok()
    };
    let slot = Slots::default().take().unwrap();
    let device = disk(new_file(), false);
    let files = DeviceFiles::default();
    let (_checking, check) =
        Checking::new(device, files, Box::new(receiver), Box::new(|| {}), slot);
    *own.lock().unwrap() = Some(check.clone());
    // With the mistake, only this thread hangs, and not the test.
    let canceled = thread::spawn(move || check.cancel());
    assert!(!results.recv_timeout(TIMEOUT).unwrap());
    assert!(canceled.join().unwrap());
}

#[test]
fn a_check_has_half_a_minute() {
    let slot = Slots::default().take().unwrap();
    let device = disk(new_file(), false);
    let limit = Duration::from_secs(30);
    let before = Instant::now();
    let (checking, _) = Checking::new(
        device,
        DeviceFiles::default(),
        receiver().0,
        Box::new(|| {}),
        slot,
    );
    assert!(checking.until() >= before + limit);
    assert!(checking.until() <= Instant::now() + limit);
}

/// The process gives up everything else before that, as `tivisor run` does.
#[test]
fn a_restricted_process_can_check_disks() {
    crate::isolation::tests::alone(
        module_path!(),
        "a_restricted_process_can_check_disks",
        || {
            let (file, used) = (new_file(), new_file());
            let ours = [&file, &used, &used].map(|file| open_again(file, false));
            let (tap, _other) = std::os::unix::net::UnixStream::pair().unwrap();
            let uses = Uses {
                new_disks: true,
                ..Uses::default()
            };
            let isolation = Isolation::begin(&uses).unwrap();
            isolation.restrict(&mut Host::open().unwrap()).unwrap();
            let test = Test::new();
            let [first, second, third] = ours;
            let device = result(&test.check(first)).unwrap();
            drop(result(&test.check(second)).unwrap());
            test.wait_for_end();
            let again = result(&test.check(third)).unwrap();
            test.wait_for_end();
            assert_eq!(test.files.len(), 2);
            drop((device, again));
            assert_eq!(test.files.len(), 0);

            // The list of this process is not for that, so a thread would end it.
            let nic = NewDevice::Nic {
                tap: tap.into(),
                options: NicOptions {
                    mac: [2, 0, 0, 0, 0, 1],
                    mtu: 1500,
                },
                limit: OffloadLimit::new(),
            };
            let result = test
                .cleaner
                .check(nic, &test.files, receiver().0, Box::new(|| {}));
            assert!(matches!(result, Err(NotBegun::NotAllowed(_))));
            assert_eq!(test.has_checks(), 0);
        },
    );
}

/// Whoever learns that a check is over can rely on it: nothing of the file is left, and another check can
/// begin. It learns that once, in whatever way the check ends.
#[test]
fn the_end_of_a_check_comes_after_its_file() {
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Way {
        NobodyWants,
        Used,
        Fails,
        Canceled,
        Panics,
    }
    for way in [
        Way::NobodyWants,
        Way::Used,
        Way::Fails,
        Way::Canceled,
        Way::Panics,
    ] {
        println!("{way:?}");
        let test = Test::new();
        let file = new_file();
        let other = open_again(&file, false);
        if way == Way::Fails {
            crate::virtio::Disk::lock(std::os::fd::AsFd::as_fd(&other), false).unwrap();
        }
        let (ends, has_ended) = channel();
        let (files, slots) = (test.files.clone(), test.cleaner.slots_for_test());
        let on_closed = Box::new(move || {
            let _ = ends.send((files.len(), slots.len_for_test()));
        });
        let (receiver, results) = receiver();
        let receiver: Receiver = match way {
            Way::NobodyWants => Box::new(|result: Result<ReadyDevice, _>| result.ok()),
            _ => receiver,
        };
        let slot = test.cleaner.take_slot_for_test().unwrap();
        let device = disk(open_again(&file, false), false);
        let (mut checking, check) =
            Checking::new(device, test.files.clone(), receiver, on_closed, slot);
        let for_step = check.clone();
        checking.on_step = Some(Box::new(move |step| match (way, step) {
            (Way::Canceled, Step::BeforeChange) => _ = for_step.cancel(),
            (Way::Panics, Step::BeforeChange) => panic!("a part of the test"),
            _ => {}
        }));
        test.cleaner.begin_check((checking, check));
        let (files, slots) = has_ended.recv_timeout(TIMEOUT).unwrap();
        assert_eq!(slots, 0);
        match way {
            Way::Used => {
                let device = result(&results).unwrap();
                assert_eq!(files, 1);
                assert!(is_locked(&file));
                drop(device);
            }
            _ => assert_eq!(files, 0),
        }
        assert!(has_ended.recv_timeout(WATCH).is_err(), "it ends once");
    }
}
