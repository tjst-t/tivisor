//! Pauses because of a disk that keeps a write that has failed (S-J5), together with everything that
//! an operator can want at the same time.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{MutexGuard, OnceLock, Weak};

use super::hook::{self, Point};
use super::pause::{
    Choice, Function, Ram, assert_requested, busy_config, counters, image_with, run, vm_is_paused,
    wait_for_progress, wait_until,
};
#[cfg(not(miri))]
use super::port_devices::Steps;
use super::restore::{Text, memory_file};
use super::restore_disk::writes_and_flushes;
use super::*;
use crate::blockers::Code;
use crate::bus::ConfigChange;
use crate::config_space::Decoding;
use crate::device_state::random_numbers;
use crate::devices::Health;
use crate::host_work::{FailureReporter, WaitCause};
use crate::hotplug::ready_tests::{disk, new_file};
use crate::machine::HotplugConfig;
use crate::machine::devices::{Failure, Phase as JobPhase, Step};
use crate::pci::{IoCompletion, PciFunction, SlowOperations, StopCompletion};
use crate::save::{SaveError, SaveFiles};
use crate::virtio::tests::OnDrop;
use crate::virtio::tests::disk::{
    Call, DIRECT, FakeHost, THREAD_COUNTS, options_with, unblock_at_the_end,
};
use crate::virtio::{DiskOptions, VirtioPci, WriteErrors};

const TIMEOUT: Duration = Duration::from_secs(120);
/// Longer than anything that must not happen would need.
const WATCH: Duration = Duration::from_millis(50);
/// Those of the two disks.
const SLOTS: [u8; 2] = [7, 8];
const NONE: PauseReasons = PauseReasons {
    operator: false,
    disk_error: false,
};
const OPERATOR: PauseReasons = PauseReasons::OPERATOR;
const DISK: PauseReasons = PauseReasons::DISK_ERROR;
const BOTH: PauseReasons = PauseReasons {
    operator: true,
    disk_error: true,
};

/// A disk whose writes fail when the test wants it.
pub(super) struct FakeDisk {
    function: Function,
    reporter: OnceLock<FailureReporter>,
    /// It keeps a request that has failed. As with a real one, whoever changes this has the lock until
    /// the reporter knows it.
    waits: Mutex<bool>,
    /// Every attempt fails.
    is_full: Arc<AtomicBool>,
    /// No attempt has a result as long as this is set.
    is_held: AtomicBool,
    attempts: AtomicU64,
    /// Those whose result is not known yet.
    unfinished: AtomicU64,
    this: Weak<Self>,
}

impl FakeDisk {
    pub(super) fn new(is_full: &Arc<AtomicBool>) -> Arc<Self> {
        Arc::new_cyclic(|this| Self {
            function: Function::new(),
            reporter: OnceLock::new(),
            waits: Mutex::new(false),
            is_full: Arc::clone(is_full),
            is_held: AtomicBool::new(false),
            attempts: AtomicU64::new(0),
            unfinished: AtomicU64::new(0),
            this: this.clone(),
        })
    }

    pub(super) fn fail(&self) {
        let mut waits = self.waits.lock().unwrap();
        *waits = true;
        let reporter = self.reporter.get().unwrap();
        reporter.report_waiting_disk("no space".into(), WaitCause::NoSpace);
        reporter.pause_for_disk();
    }

    /// The guest resets the disk.
    fn reset(&self) {
        let mut waits = self.waits.lock().unwrap();
        let reporter = self.reporter.get().unwrap();
        if std::mem::take(&mut *waits) {
            reporter.disk_lost_requests();
        }
        reporter.disk_continues();
    }
}

impl PciFunction for FakeDisk {
    fn config_read(&self, offset: usize, data: &mut [u8]) {
        self.function.config_read(offset, data);
    }
    fn config_write(&self, offset: usize, data: &[u8]) -> Option<ConfigChange> {
        self.function.config_write(offset, data)
    }
    fn decoding(&self) -> Decoding {
        self.function.decoding()
    }
    fn connect(&self, failures: FailureReporter) {
        assert!(self.reporter.set(failures).is_ok());
    }
    fn bus_master_disabled(&self, _: &mut SlowOperations, io: IoCompletion) {
        io.complete();
    }
    fn stop(&self, stopped: StopCompletion) {
        stopped.complete();
    }
    fn resume(&self, _: &mut SlowOperations) {}
    fn oldest_io(&self) -> Option<Instant> {
        None
    }
    fn failed_io(&self) -> Option<Instant> {
        self.waits.lock().unwrap().then(Instant::now)
    }
    fn retry_failed_io(&self) {
        let mut waits = self.waits.lock().unwrap();
        if !std::mem::take(&mut *waits) {
            return;
        }
        self.attempts.fetch_add(1, SeqCst);
        self.unfinished.fetch_add(1, SeqCst);
        self.reporter.get().unwrap().disk_tries_again();
        let this = self.this.upgrade().unwrap();
        thread::spawn(move || {
            // The host needs longer than the vCPUs.
            thread::sleep(Duration::from_millis(3));
            while this.is_held.load(SeqCst) {
                thread::sleep(Duration::from_millis(1));
            }
            match this.is_full.load(SeqCst) {
                true => this.fail(),
                false => this.reporter.get().unwrap().disk_works(),
            }
            this.unfinished.fetch_sub(1, SeqCst);
        });
    }
    fn health(&self) -> Health {
        Health::Works
    }
}

type NewestDisks = Arc<Mutex<Vec<Weak<FakeDisk>>>>;

/// A machine with a guest that runs on all vCPUs, and with two disks.
struct Guest {
    handle: MachineHandle,
    choice: Arc<Choice>,
    ram: Ram,
    events: Receiver<Event>,
    disks: NewestDisks,
    are_full: [Arc<AtomicBool>; 2],
    result: Receiver<Result<End, MachineError>>,
}

impl Guest {
    fn start() -> Self {
        Self::start_and(|_| {})
    }

    /// `prepare` runs on the thread of the machine, before it.
    fn start_and(prepare: impl FnOnce(&MachineHandle) + Send + 'static) -> Self {
        Self::start_with(|_| {}, prepare)
    }

    fn start_with(
        change: impl FnOnce(&mut Config),
        prepare: impl FnOnce(&MachineHandle) + Send + 'static,
    ) -> Self {
        let choice = Choice::new(false);
        // No BAR moves. The control thread would wait for the vCPU that a test holds.
        *choice.random.lock().unwrap() = Box::new(|| 0);
        let are_full = [(); 2].map(|()| Arc::new(AtomicBool::new(false)));
        let disks = NewestDisks::default();
        let (mut config, ram, events) = busy_config(&choice, |_| Arc::new(Function::new()));
        let for_devices = (Arc::clone(&disks), are_full.clone());
        config.add_devices = {
            let mut add = config.add_devices;
            Box::new(move |vm, root, editor| {
                let (disks, are_full) = &for_devices;
                add(vm, root, editor)?;
                let new = are_full.each_ref().map(FakeDisk::new);
                *disks.lock().unwrap() = new.iter().map(Arc::downgrade).collect();
                for (slot, disk) in SLOTS.into_iter().zip(new) {
                    root.add(slot, disk)?;
                }
                Ok(())
            })
        };
        change(&mut config);
        let mut machine = Machine::new(Host::open().unwrap(), config).unwrap();
        let handle = machine.handle();
        let (sender, result) = channel();
        thread::spawn(move || {
            prepare(&machine.handle());
            sender.send(machine.run())
        });
        let guest = Self {
            handle,
            choice,
            ram,
            events,
            disks,
            are_full,
            result,
        };
        wait_until("the machine runs", || guest.handle.has_started());
        wait_for_progress(&guest.ram);
        guest
    }

    fn disk(&self, i: usize) -> Arc<FakeDisk> {
        self.disks.lock().unwrap()[i].upgrade().unwrap()
    }

    fn reasons(&self) -> PauseReasons {
        self.handle.status().pause_reasons
    }

    fn wait_for(&self, reasons: PauseReasons) {
        wait_until("the reasons are there", || self.reasons() == reasons);
    }

    /// Whether the vCPUs do what the reasons mean.
    #[track_caller]
    fn check(&self, reasons: PauseReasons) {
        let status = self.handle.status();
        assert_eq!((status.pause_reasons, status.activity), (reasons, None));
        let is_paused = !reasons.is_empty();
        let state = match is_paused {
            true => VmState::Paused,
            false => VmState::Running,
        };
        assert_eq!(status.state, state);
        assert_eq!(vm_is_paused(&self.handle.0.lock()), is_paused);
    }

    /// The next ones about pauses. Another thread sends them, so they can come a little later than the
    /// change.
    #[track_caller]
    fn expect(&self, expected: &[Event]) {
        let mut events = Vec::new();
        wait_until("there are enough events", || {
            events.extend(self.pauses());
            events.len() >= expected.len()
        });
        assert_eq!(events, expected);
    }

    /// Those about pauses since the last call, up to this one. It can come a little later, as in
    /// [`Self::expect`].
    fn pauses_until(&self, is_last: impl Fn(&Event) -> bool) -> Vec<Event> {
        let mut events = Vec::new();
        wait_until("the last event comes", || {
            events.extend(self.pauses());
            events.last().is_some_and(&is_last)
        });
        events
    }

    /// Those about pauses since the last call.
    fn pauses(&self) -> Vec<Event> {
        let is_pause = |event: &Event| {
            use Event::{PauseReasonsChanged, Paused, PausedForDisk, Resumed, Started};
            matches!(
                event,
                Paused | PausedForDisk | Resumed | PauseReasonsChanged(_) | Started { .. }
            )
        };
        self.events.try_iter().filter(is_pause).collect()
    }

    /// As long as this exists, at least one vCPU does not pause, and one is in the way.
    fn hold(&self) -> MutexGuard<'_, Box<dyn FnMut() -> u64 + Send>> {
        let held = self.choice.random.lock().unwrap();
        wait_until("a vCPU waits", || self.choice.is_waited_for());
        held
    }

    fn end(self) {
        assert!(self.handle.end());
        assert_requested(&self.result);
    }
}

/// Everything that can add or remove a reason, in every state. This compares the VM with a model, and
/// the events with the changes.
#[test]
fn the_reasons_come_and_go_in_every_order() {
    let guest = Guest::start();
    guest.pauses_until(|event| matches!(event, Event::Started { .. }));
    let mut random = random_numbers(11);
    let mut now = NONE;
    let mut found = BTreeMap::new();
    for _ in 0..600 {
        let before = now;
        let is_full = random().is_multiple_of(3);
        guest.are_full[0].store(is_full, SeqCst);
        let action = random() % 5;
        *found
            .entry((now.operator, now.disk_error, action, is_full))
            .or_insert(0) += 1;
        let mut resume = |reasons: PauseReasons| {
            let result = guest.handle.resume_from(reasons, TIMEOUT);
            if !reasons.overlaps(now) {
                assert_eq!(
                    result,
                    Err(OperationError::NotAllowed(guest.handle.state()))
                );
                return vec![now];
            }
            assert_eq!(result, Ok(()));
            let left = PauseReasons {
                operator: now.operator && !reasons.operator,
                disk_error: now.disk_error && !reasons.disk_error,
            };
            // The disk still fails, and whoever asks for the state next has to see that.
            let fails = now.disk_error && reasons.disk_error && is_full;
            now = PauseReasons {
                disk_error: left.disk_error || fails,
                ..left
            };
            vec![left, now]
        };
        let steps = match action {
            0 => {
                guest.disk(0).fail();
                now.disk_error = true;
                guest.wait_for(now);
                vec![now]
            }
            1 => {
                let expected = match now.operator {
                    true => Err(OperationError::NotAllowed(VmState::Paused)),
                    false => Ok(()),
                };
                assert_eq!(guest.handle.pause(TIMEOUT), expected);
                now.operator = true;
                vec![now]
            }
            2 => resume(OPERATOR),
            3 => resume(DISK),
            _ => resume(BOTH),
        };
        guest.check(now);
        let mut last = before;
        let mut expected = Vec::new();
        for reasons in steps {
            if reasons != last {
                expected.push(match (last.is_empty(), reasons) {
                    (_, NONE) => Event::Resumed,
                    (true, OPERATOR) => Event::Paused,
                    (true, DISK) => Event::PausedForDisk,
                    _ => Event::PauseReasonsChanged(reasons),
                });
                last = reasons;
            }
        }
        guest.expect(&expected);
        if now.is_empty() && random().is_multiple_of(10) {
            wait_for_progress(&guest.ram);
        }
    }
    assert_eq!(found.len(), 4 * 5 * 2, "{found:?}");
    guest.end();
}

/// One pause is enough for all of them, and one resume lets all of them try again.
#[test]
fn several_disks_fail_at_the_same_time() {
    let guest = Guest::start();
    guest.pauses_until(|event| matches!(event, Event::Started { .. }));
    for round in 0..50 {
        let disks = [0, 1].map(|i| guest.disk(i));
        thread::scope(|scope| {
            for disk in &disks {
                scope.spawn(|| disk.fail());
            }
        });
        guest.wait_for(DISK);
        wait_until("both wait", || {
            guest.handle.failed_writes().waiting.len() == 2
        });
        assert_eq!(
            guest.handle.failed_writes().waiting,
            [7, 8].map(PciSlot::from)
        );
        guest.expect(&[Event::PausedForDisk]);
        // The second one still has no space.
        guest.are_full[1].store(true, SeqCst);
        guest.handle.resume_from(DISK, TIMEOUT).unwrap();
        guest.check(DISK);
        assert_eq!(guest.handle.failed_writes().waiting, [8].map(PciSlot::from));
        guest.expect(&[Event::Resumed, Event::PausedForDisk]);
        guest.are_full[1].store(false, SeqCst);
        guest.handle.resume_from(DISK, TIMEOUT).unwrap();
        guest.check(NONE);
        assert_eq!(guest.handle.failed_writes().waiting, []);
        guest.expect(&[Event::Resumed]);
        let attempts = disks.map(|disk| disk.attempts.load(SeqCst));
        assert_eq!(attempts, [round + 1, 2 * (round + 1)]);
    }
    guest.end();
}

/// A vCPU does not pause yet when somebody else wants something.
#[test]
fn a_pause_for_a_disk_is_not_complete_when_something_else_happens() {
    let guest = Guest::start();
    let handle = &guest.handle;
    guest.pauses_until(|event| matches!(event, Event::Started { .. }));
    let begin = || {
        let held = guest.hold();
        guest.disk(0).fail();
        let activity = || handle.status().activity;
        wait_until("the pause begins", || activity() == Some(Activity::Pausing));
        assert_eq!(guest.reasons(), NONE);
        assert_eq!(handle.state(), VmState::Running);
        held
    };
    let is_over = || handle.status().activity.is_none();
    // There is nothing to try again any more, so nobody would know why the VM does not run.
    let held = begin();
    guest.disk(0).reset();
    drop(held);
    wait_until("the pause is over", is_over);
    guest.check(NONE);
    wait_for_progress(&guest.ram);
    guest.expect(&[]);

    let held = begin();
    let not_paused = Err(OperationError::NotAllowed(VmState::Running));
    assert_eq!(handle.resume(TIMEOUT), not_paused);
    assert_eq!(handle.resume_from(DISK, TIMEOUT), not_paused);
    // Only the pause of the operator is given up.
    let pause = handle.pause(Duration::from_millis(20));
    assert!(
        matches!(pause, Err(OperationError::TimedOut(_))),
        "{pause:?}"
    );
    drop(held);
    guest.wait_for(DISK);
    guest.check(DISK);
    guest.expect(&[Event::PausedForDisk]);
    handle.resume_from(DISK, TIMEOUT).unwrap();
    guest.check(NONE);
    guest.expect(&[Event::Resumed]);

    let held = begin();
    thread::scope(|scope| {
        let pause = scope.spawn(|| handle.pause(TIMEOUT));
        wait_until("the other pause begins", || {
            handle.0.lock().hold == Hold::Wanted
        });
        drop(held);
        assert_eq!(pause.join().unwrap(), Ok(()));
    });
    guest.wait_for(BOTH);
    guest.check(BOTH);
    handle.resume_from(BOTH, TIMEOUT).unwrap();
    guest.check(NONE);
    guest.pauses_until(|event| *event == Event::Resumed);

    // Its requests are among what the state could not have.
    let held = begin();
    let [state, ram] = [(); 2].map(|()| memory_file());
    let files = SaveFiles {
        state: &state,
        ram: &ram,
    };
    let error = handle.save(&files, TIMEOUT, &|| false).unwrap_err();
    let SaveError::Blocked(blockers) = &error else {
        panic!("{error}");
    };
    assert!(blockers.iter().any(|b| b.code == Code::FailedIoHeld));
    // The next VM has other disks.
    assert_eq!(handle.reset(), Ok(1));
    drop(held);
    wait_until("the next VM runs", || {
        handle.status().boot == 1 && handle.status().activity.is_none()
    });
    guest.check(NONE);
    wait_for_progress(&guest.ram);
    let events = guest.pauses_until(|event| matches!(event, Event::Started { .. }));
    assert!(
        matches!(events[..], [Event::Started { paused: false, .. }]),
        "{events:?}"
    );

    // What is lost does not change any more, although the devices are gone soon.
    let held = begin();
    assert_eq!(handle.failed_writes().waiting, [7].map(PciSlot::from));
    assert!(handle.end());
    drop(held);
    assert_requested(&guest.result);
    assert_eq!(handle.failed_writes().waiting, [7].map(PciSlot::from));
}

/// The VM cannot continue without the operator, so a reset has to end the pause. The one of the
/// operator stays.
#[test]
fn a_reset_ends_the_pause_for_a_disk() {
    let guest = Guest::start();
    guest.pauses_until(|event| matches!(event, Event::Started { .. }));
    for (boot, reasons) in (1..).zip([DISK, BOTH]) {
        guest.disk(0).fail();
        guest.wait_for(DISK);
        if reasons.operator {
            guest.handle.pause(TIMEOUT).unwrap();
        }
        match reasons {
            DISK => guest.expect(&[Event::PausedForDisk]),
            _ => guest.expect(&[Event::PausedForDisk, Event::PauseReasonsChanged(BOTH)]),
        }
        assert_eq!(guest.handle.reset(), Ok(boot));
        let left = PauseReasons {
            disk_error: false,
            ..reasons
        };
        wait_until("the next VM exists", || {
            let status = guest.handle.status();
            status.boot == boot && status.activity.is_none()
        });
        guest.wait_for(left);
        wait_until("the vCPUs know that", || {
            vm_is_paused(&guest.handle.0.lock()) == left.operator
        });
        guest.check(left);
        assert_eq!(guest.handle.failed_writes().waiting, []);
        let events = guest.pauses_until(|event| matches!(event, Event::Started { .. }));
        let [Event::Started { paused, .. }] = &events[..] else {
            panic!("{events:?}");
        };
        assert_eq!(*paused, left.operator);
    }
    guest.handle.resume(TIMEOUT).unwrap();
    wait_for_progress(&guest.ram);
    guest.end();
}

/// After a signal, the guest needs its vCPUs to turn its power off. But a guest that a disk has
/// paused already does not run again, as with every pause.
#[test]
fn no_disk_pauses_a_vm_that_has_to_end_soon() {
    // Nothing is paused before.
    let guest = Guest::start();
    assert!(!guest.handle.cancel_operations());
    guest.disk(0).fail();
    thread::sleep(WATCH);
    guest.check(NONE);
    wait_for_progress(&guest.ram);
    assert_eq!(guest.handle.failed_writes().waiting, [7].map(PciSlot::from));
    // The time for the guest is over.
    let handle = guest.handle.clone();
    guest.end();
    assert_eq!(handle.failed_writes().waiting, [7].map(PciSlot::from));

    // The pause has begun.
    let guest = Guest::start();
    let held = guest.hold();
    guest.disk(0).fail();
    wait_until("the pause begins", || {
        guest.handle.0.lock().disk_hold == Hold::Wanted
    });
    assert!(!guest.handle.cancel_operations());
    drop(held);
    wait_for_progress(&guest.ram);
    guest.check(NONE);
    guest.end();

    // It is complete.
    let guest = Guest::start();
    guest.disk(0).fail();
    guest.wait_for(DISK);
    assert!(guest.handle.cancel_operations());
    guest.check(DISK);
    let before = counters(&guest.ram);
    thread::sleep(WATCH);
    assert_eq!(counters(&guest.ram), before);
    guest.end();

    // A resume lets the VM run already, so another failure changes nothing.
    let guest = Guest::start();
    guest.handle.pause(TIMEOUT).unwrap();
    let (handle, disk) = (guest.handle.clone(), guest.disk(0));
    hook::set(Point::Resumed, move || {
        assert!(!handle.cancel_operations());
        disk.fail();
    });
    let result = guest.handle.resume(TIMEOUT);
    assert!(
        matches!(result, Ok(()) | Err(OperationError::Canceled)),
        "{result:?}"
    );
    thread::sleep(WATCH);
    guest.check(NONE);
    wait_for_progress(&guest.ram);
    guest.end();
}

/// Whoever ends the process has to tell that the writes are lost, but the devices are gone then.
#[test]
fn a_guest_can_turn_its_power_off_without_its_writes() {
    for is_asked in [false, true] {
        let guest = Guest::start();
        // As after a signal, so the guest still runs when the disk has failed. Otherwise it only has
        // the time until its vCPUs pause.
        let held = guest.hold();
        if is_asked {
            assert!(!guest.handle.cancel_operations());
        }
        guest.choice.power_off.store(true, SeqCst);
        guest.disk(0).fail();
        assert_eq!(guest.handle.failed_writes().waiting, [7].map(PciSlot::from));
        drop(held);
        let end = guest.result.recv_timeout(TIMEOUT).unwrap();
        assert!(matches!(end, Ok(End::PoweredOff)), "{end:?}");
        assert_eq!(guest.handle.failed_writes().waiting, [7].map(PciSlot::from));
    }
}

/// The requests are gone with the reset, but not the loss.
#[test]
fn a_guest_can_reset_a_disk_and_turn_its_power_off() {
    for is_asked in [false, true] {
        let guest = Guest::start();
        let held = guest.hold();
        if is_asked {
            assert!(!guest.handle.cancel_operations());
        }
        guest.choice.power_off.store(true, SeqCst);
        assert_eq!(guest.handle.failed_writes().dropped, []);
        guest.disk(0).fail();
        assert_eq!(guest.handle.failed_writes().dropped, []);
        guest.disk(0).reset();
        // This one has nothing to lose.
        guest.disk(1).reset();
        assert_eq!(guest.handle.failed_writes().dropped, [7].map(PciSlot::from));
        drop(held);
        let end = guest.result.recv_timeout(TIMEOUT).unwrap();
        assert!(matches!(end, Ok(End::PoweredOff)), "{end:?}");
        assert_eq!(guest.handle.failed_writes().waiting, []);
        assert_eq!(guest.handle.failed_writes().dropped, [7].map(PciSlot::from));
    }

    // The next VM has lost nothing.
    let guest = Guest::start();
    assert!(!guest.handle.cancel_operations());
    guest.disk(0).fail();
    guest.disk(0).reset();
    assert_eq!(guest.handle.failed_writes().dropped, [7].map(PciSlot::from));
    assert_eq!(guest.handle.reset(), Ok(1));
    wait_until("the next VM exists", || {
        let status = guest.handle.status();
        status.boot == 1 && status.activity.is_none()
    });
    assert_eq!(guest.handle.failed_writes().dropped, []);
    let handle = guest.handle.clone();
    guest.end();
    assert_eq!(handle.failed_writes().dropped, []);
}

/// A disk has failed again, but the control thread is late, for example on a busy host. The resume must
/// not say that the VM runs, only because it does not wait longer than that for the disks.
#[test]
fn a_resume_does_not_miss_a_failure_that_is_known() {
    let guest = Guest::start();
    guest.are_full[0].store(true, SeqCst);
    guest.disk(0).fail();
    guest.wait_for(DISK);
    *guest.handle.0.disk_pause_delay.lock().unwrap() = DISK_ANSWER + Duration::from_millis(500);
    guest.handle.resume_from(DISK, TIMEOUT).unwrap();
    guest.check(DISK);

    guest.are_full[0].store(false, SeqCst);
    guest.handle.resume_from(DISK, TIMEOUT).unwrap();
    guest.check(NONE);
    guest.end();
}

/// Nothing pauses the VM any more after these, so there is nothing to wait for. The resume waits either
/// for a result, or for the pause because of a failure that is known.
#[test]
fn a_resume_does_not_wait_for_disks_when_the_vm_cannot_pause_any_more() {
    type Request = fn(&MachineHandle);
    // Returns how long the resume has waited after `action`, or how long it took if there is none.
    let wait = |has_result: bool, action: Option<Request>| {
        let guest = Guest::start();
        guest.are_full[0].store(true, SeqCst);
        let disk = guest.disk(0);
        disk.fail();
        guest.wait_for(DISK);
        disk.is_held.store(!has_result, SeqCst);
        // The control thread does not pause the VM before that.
        *guest.handle.0.disk_pause_delay.lock().unwrap() = 3 * DISK_ANSWER;
        let (sender, waits) = channel();
        let time = thread::scope(|scope| {
            let mut start = Instant::now();
            let resume = scope.spawn(|| {
                hook::set(Point::WaitsForDisks, move || sender.send(()).unwrap());
                guest.handle.resume_from(DISK, 10 * DISK_ANSWER).unwrap();
                Instant::now()
            });
            // Before that, the resume would end in another way.
            waits.recv().unwrap();
            wait_until("the attempt", || {
                disk.attempts.load(SeqCst) == 1 && guest.handle.0.lock().disk_waits() == has_result
            });
            if let Some(action) = action {
                start = Instant::now();
                action(&guest.handle);
            }
            resume.join().unwrap().saturating_duration_since(start)
        });
        disk.is_held.store(false, SeqCst);
        drop(disk);
        guest.handle.end();
        assert_requested(&guest.result);
        time
    };
    // Otherwise the rest would show nothing.
    assert!(wait(false, None) > DISK_ANSWER / 2);
    let actions: [(&str, Request); 3] = [
        ("reset", |handle| {
            handle.reset().unwrap();
        }),
        ("cancel", |handle| {
            assert!(!handle.cancel_operations());
        }),
        ("end", |handle| assert!(handle.end())),
    ];
    for has_result in [false, true] {
        for (name, action) in actions {
            // On a busy host, everything can take longer.
            let is_fast = (0..5).any(|_| wait(has_result, Some(action)) < DISK_ANSWER / 2);
            assert!(is_fast, "{name}, has a result: {has_result}");
        }
    }
}

/// Somebody can want to end the VM when it has just ended by itself. That must not hide what is lost.
#[test]
fn an_end_that_comes_too_late_does_not_hide_lost_writes() {
    for is_reset in [false, true] {
        let guest = Guest::start_and(|handle| {
            let handle = handle.clone();
            hook::set(Point::Forgotten, move || assert!(handle.end()));
        });
        assert!(!guest.handle.cancel_operations());
        let held = guest.hold();
        guest.disk(0).fail();
        if is_reset {
            guest.disk(0).reset();
        }
        guest.choice.power_off.store(true, SeqCst);
        drop(held);
        let end = guest.result.recv_timeout(TIMEOUT).unwrap();
        assert!(matches!(end, Ok(End::PoweredOff)), "{end:?}");
        let lists = (
            guest.handle.failed_writes().waiting,
            guest.handle.failed_writes().dropped,
        );
        let expected = match is_reset {
            false => (vec![7.into()], vec![]),
            true => (vec![], vec![7.into()]),
        };
        assert_eq!(lists, expected);
    }
}

/// What counts is the moment of the decision, whatever the disks do until the vCPUs stop. Otherwise one
/// write could be in both lists, and the result would depend on when somebody asks.
#[test]
fn what_fails_after_the_decision_does_not_count() {
    let guest = Guest::start();
    assert!(!guest.handle.cancel_operations());
    let held = guest.hold();
    guest.disk(0).fail();
    let disks = [0, 1].map(|i| guest.disk(i));
    assert!(guest.handle.end());
    disks[0].reset();
    disks[1].fail();
    drop(disks);
    let expected = FailedWrites {
        waiting: vec![7.into()],
        ..FailedWrites::default()
    };
    assert_eq!(guest.handle.failed_writes(), expected);
    drop(held);
    assert_requested(&guest.result);
    assert_eq!(guest.handle.failed_writes(), expected);

    // Also if nothing had failed.
    let guest = Guest::start();
    assert!(!guest.handle.cancel_operations());
    let held = guest.hold();
    assert!(guest.handle.end());
    guest.disk(0).fail();
    assert_eq!(guest.handle.failed_writes(), FailedWrites::default());
    drop(held);
    assert_requested(&guest.result);
    assert_eq!(guest.handle.failed_writes(), FailedWrites::default());
}

/// Whoever ends the VM while a disk tries its failed writes again cannot know whether they are written.
#[test]
fn an_end_during_another_attempt_tells_that_the_result_is_not_known() {
    let unknown = |slots| FailedWrites {
        unknown: slots,
        ..FailedWrites::default()
    };
    for is_asked in [true, false] {
        let guest = Guest::start();
        assert!(!guest.handle.cancel_operations());
        let held = guest.hold();
        let disk = guest.disk(0);
        disk.fail();
        assert_eq!(guest.handle.failed_writes().waiting, [7].map(PciSlot::from));
        let reporter = disk.reporter.get().unwrap();
        reporter.disk_tries_again();
        assert_eq!(guest.handle.failed_writes(), unknown(vec![7.into()]));
        if is_asked {
            assert!(guest.handle.end());
            // The result comes too late.
            reporter.disk_works();
        } else {
            guest.choice.power_off.store(true, SeqCst);
        }
        drop(disk);
        drop(held);
        let end = guest.result.recv_timeout(TIMEOUT).unwrap();
        assert!(end.is_ok(), "{end:?}");
        assert_eq!(guest.handle.failed_writes(), unknown(vec![7.into()]));
    }
}

/// All of it at once. Whatever has happened, the operator can always let the VM continue.
#[test]
fn random_failures_and_requests_leave_a_vm_that_can_continue() {
    let guest = Guest::start();
    let is_over = AtomicBool::new(false);
    let count = AtomicU64::new(0);
    let refused = |result: Result<(), OperationError>| {
        use OperationError::{Busy, NotAllowed, ResumedLate, TimedOut};
        match result {
            Ok(()) => drop(count.fetch_add(1, SeqCst)),
            Err(Busy | NotAllowed(_) | TimedOut(_) | ResumedLate(_)) => {}
            Err(e) => panic!("{e}"),
        }
    };
    thread::scope(|scope| {
        // The other threads have to end after a failure too.
        let _end = OnDrop(|| is_over.store(true, SeqCst));
        for seed in 1..=2 {
            let (handle, is_over, refused) = (&guest.handle, &is_over, &refused);
            scope.spawn(move || {
                let mut random = random_numbers(seed);
                while !is_over.load(SeqCst) {
                    let timeout = match random() % 4 {
                        0 => Duration::from_micros(random() % 300),
                        _ => TIMEOUT,
                    };
                    match random() % 4 {
                        0 => refused(handle.pause(timeout)),
                        1 => refused(handle.resume_from(OPERATOR, timeout)),
                        2 => refused(handle.resume_from(DISK, timeout)),
                        _ => refused(handle.resume_from(BOTH, timeout)),
                    }
                }
            });
        }
        let start = Instant::now();
        let mut random = random_numbers(3);
        let mut resets = 0;
        while start.elapsed() < Duration::from_secs(4) {
            let i = random() as usize % 2;
            guest.are_full[i].store(random().is_multiple_of(3), SeqCst);
            let disk = guest.disks.lock().unwrap()[i].upgrade();
            match (random() % 100, disk) {
                (0, _) if start.elapsed() > Duration::from_secs(resets) => {
                    guest.handle.reset().unwrap();
                    resets += 1;
                }
                // It can be too new to have a reporter.
                (1..70, Some(disk)) if disk.reporter.get().is_some() => disk.fail(),
                (70..80, Some(disk)) if disk.reporter.get().is_some() => disk.reset(),
                _ => {}
            }
            thread::sleep(Duration::from_micros(random() % 500));
        }
        assert!(resets > 1);
    });
    // Far fewer than usual, for a busy host.
    assert!(count.load(SeqCst) > 5, "{count:?}");
    for is_full in &guest.are_full {
        is_full.store(false, SeqCst);
    }
    // One that has seen the full disk can still fail, and that would pause the VM again later.
    wait_until("the last attempts have ended", || {
        let disks = guest.disks.lock().unwrap();
        let mut disks = disks.iter().filter_map(Weak::upgrade);
        disks.all(|disk| disk.unfinished.load(SeqCst) == 0)
    });
    wait_until("the VM continues", || {
        let _ = guest.handle.resume_from(BOTH, TIMEOUT);
        let status = guest.handle.status();
        // A disk that has just failed can still pause it.
        let is_done = guest.handle.failed_writes().waiting.is_empty();
        is_done && status.state == VmState::Running && status.activity.is_none()
    });
    // If it does not, this tells why.
    thread::sleep(WATCH);
    guest.check(NONE);
    wait_for_progress(&guest.ram);

    // The events tell the same, but another thread sends them, so the last one can come later.
    let mut last = NONE;
    let mut follow = |event| {
        let next = match event {
            Event::Started { paused, .. } => {
                assert!(paused || !last.operator);
                last = if paused { OPERATOR } else { NONE };
                return last;
            }
            Event::Paused if last.is_empty() => OPERATOR,
            Event::PausedForDisk if last.is_empty() => DISK,
            Event::Resumed => NONE,
            Event::PauseReasonsChanged(reasons) if !last.is_empty() => {
                assert!(!reasons.is_empty());
                reasons
            }
            event => panic!("{event:?} after {last:?}"),
        };
        assert_ne!(next, last);
        last = next;
        last
    };
    wait_until("the events tell that the VM continues", || {
        let events = guest.pauses();
        events.into_iter().map(&mut follow).last() == Some(NONE)
    });
    guest.end();
}

/// A VM whose guest writes to a real device with a host that has no space.
struct Writer {
    handle: MachineHandle,
    text: Text,
    events: Receiver<Event>,
    result: Receiver<Result<End, MachineError>>,
}

impl Writer {
    fn start(host: &Arc<FakeHost>) -> Self {
        Self::start_with(host, THREAD_COUNTS[0])
    }

    fn start_with(host: &Arc<FakeHost>, threads: usize) -> Self {
        let disk = host.disk(DiskOptions {
            write_errors: WriteErrors::Pause,
            ..options_with(threads)
        });
        let text = Text::default();
        let mut config = config(&image_with(writes_and_flushes()), b"");
        config.ram_allocation = RamAllocation::OnDemand;
        config.serial = Box::new(text.clone());
        let (sender, events) = std::sync::mpsc::channel();
        config.on_event = Box::new(move |_, event| {
            let _ = sender.send(event);
        });
        config.add_devices = Box::new(move |vm, root, _| {
            root.add(2, VirtioPci::disk(vm, &disk)?)?;
            Ok(())
        });
        let machine = Machine::new(Host::open().unwrap(), config).unwrap();
        Self {
            handle: machine.handle(),
            text,
            events,
            result: run(machine),
        }
    }

    fn wait_for(&self, reasons: PauseReasons) {
        wait_until("the reasons are there", || {
            self.handle.status().pause_reasons == reasons
        });
    }

    /// Lets the VM continue. The guest has got no error, and the disk has everything.
    fn check_result(self, host: &FakeHost) {
        wait_until("the guest has all results", || {
            // A write that was in flight can still fail with the old error, and pause the VM again.
            let _ = self.handle.resume_from(DISK, TIMEOUT);
            self.text.len() > 0
        });
        assert_eq!(*self.text.0.lock().unwrap(), b"D");
        let content = host.content();
        for n in 0..64u32 {
            assert_eq!(content[n as usize * 512..][..4], (n + 1).to_le_bytes());
        }
        assert!(host.durable() == content, "the flush did nothing");
        assert!(self.handle.end());
        assert_requested(&self.result);
    }
}

#[test]
fn a_guest_does_not_notice_that_the_host_had_no_space() {
    for threads in THREAD_COUNTS {
        let host = FakeHost::new(DIRECT);
        host.lock().full = true;
        let writer = Writer::start_with(&host, threads);
        writer.wait_for(DISK);
        // The reason comes first.
        let mut events = Vec::new();
        wait_until("the event about the pause", || {
            events.extend(writer.events.try_iter());
            events.contains(&Event::PausedForDisk)
        });
        let position = |is: fn(&Event) -> bool| events.iter().position(is);
        let waits = position(|e| {
            matches!(
                e,
                Event::DiskWaits {
                    slot,
                    cause: WaitCause::NoSpace,
                    ..
                } if *slot == 2.into()
            )
        });
        let paused = position(|e| *e == Event::PausedForDisk);
        assert!(waits.is_some() && waits < paused, "{events:?}");
        // Whoever resumes the VM too early always learns that.
        for _ in 0..50 {
            writer.handle.resume_from(DISK, TIMEOUT).unwrap();
            assert_eq!(writer.handle.status().pause_reasons, DISK);
        }
        assert_eq!(writer.text.len(), 0);
        let writes = host.calls().len();
        assert!(writes >= 20, "{writes}");
        host.lock().full = false;
        writer.check_result(&host);
    }
}

/// The answer to a resume waits for the result of the writes, but not longer.
#[test]
fn a_resume_does_not_wait_after_the_writes_have_succeeded() {
    // Other tests can make one of them slow.
    let fastest = (0..5).map(|_| {
        let host = FakeHost::new(DIRECT);
        host.lock().full = true;
        let writer = Writer::start(&host);
        writer.wait_for(DISK);
        host.lock().full = false;
        let begin = Instant::now();
        writer.handle.resume_from(DISK, TIMEOUT).unwrap();
        let duration = begin.elapsed();
        writer.check_result(&host);
        duration
    });
    let fastest = fastest.min().unwrap();
    assert!(fastest < Duration::from_millis(500), "{fastest:?}");
}

/// The host has no space when the save waits for the writes. The state could not have them, so there
/// is none, and the VM waits as without a save.
#[test]
fn a_write_that_fails_during_a_save_ends_only_the_save() {
    for threads in THREAD_COUNTS {
        let host = FakeHost::new(DIRECT);
        let _unblock = unblock_at_the_end(&host);
        host.block();
        let writer = Writer::start_with(&host, threads);
        wait_until("the host has writes", || host.lock().blocked == threads);
        let [state, ram] = [(); 2].map(|()| memory_file());
        let files = SaveFiles {
            state: &state,
            ram: &ram,
        };
        let error = thread::scope(|scope| {
            let save = scope.spawn(|| writer.handle.save(&files, TIMEOUT, &|| false).unwrap_err());
            wait_until("the save has paused the VM", || {
                writer.handle.status().pause_reasons.operator
            });
            // Or a little later, when it stops the devices. Both are possible.
            thread::sleep(WATCH);
            host.lock().full = true;
            host.unblock();
            save.join().unwrap()
        });
        assert!(
            matches!(error, SaveError::Devices(_) | SaveError::Blocked(_)),
            "{error}"
        );
        assert_eq!(state.metadata().unwrap().len(), 0);
        writer.wait_for(DISK);
        assert_eq!(writer.handle.state(), VmState::Paused);
        assert_eq!(writer.text.len(), 0);
        host.lock().full = false;
        writer.check_result(&host);
    }
}

/// The save would take back only its own pause, so the guest cannot do anything for the end.
#[test]
fn a_vm_that_a_disk_pauses_during_a_save_stays_paused_at_the_end() {
    for threads in THREAD_COUNTS {
        let host = FakeHost::new(DIRECT);
        let _unblock = unblock_at_the_end(&host);
        host.block();
        let writer = Writer::start_with(&host, threads);
        wait_until("the host has writes", || host.lock().blocked == threads);
        let [state, ram] = [(); 2].map(|()| memory_file());
        let files = SaveFiles {
            state: &state,
            ram: &ram,
        };
        let (handle, for_hook) = (writer.handle.clone(), Arc::clone(&host));
        hook::set(Point::VcpusPaused, move || {
            for_hook.lock().full = true;
            for_hook.unblock();
            wait_until("the disk pauses the VM", || {
                handle.0.lock().disk_hold == Hold::Complete
            });
            assert!(handle.cancel_operations());
        });
        let error = writer.handle.save(&files, TIMEOUT, &|| false).unwrap_err();
        assert!(
            matches!(
                error,
                SaveError::Canceled
                    | SaveError::Operation(OperationError::Canceled)
                    | SaveError::Blocked(_)
            ),
            "{error:?}"
        );
        let status = writer.handle.status();
        assert_eq!(
            (status.state, status.pause_reasons),
            (VmState::Paused, DISK)
        );
        assert!(vm_is_paused(&writer.handle.0.lock()));
        assert!(writer.handle.end());
        assert_requested(&writer.result);
        assert_eq!(
            writer.handle.failed_writes().waiting,
            [2].map(PciSlot::from)
        );
    }
}

/// The devices of a saved VM continue before its vCPUs, so a disk can pause it while somebody resumes
/// it. If the signal comes then, the guest needs its vCPUs to turn its power off.
#[test]
fn a_signal_during_a_resume_ends_the_pause_for_a_disk() {
    // Usually the first one works, but the disk can also do all writes before it stops.
    let saved = (0..100).find_map(|_| {
        let host = FakeHost::new(DIRECT);
        let unblock = unblock_at_the_end(&host);
        host.block();
        let writer = Writer::start(&host);
        wait_until("the host has writes", || host.lock().blocked > 0);
        let [state, ram] = [(); 2].map(|()| memory_file());
        let files = SaveFiles {
            state: &state,
            ram: &ram,
        };
        let for_hook = Arc::clone(&host);
        hook::set(Point::VcpusPaused, move || {
            thread::spawn(move || {
                thread::sleep(WATCH);
                for_hook.unblock();
            });
        });
        writer.handle.save(&files, TIMEOUT, &|| false).unwrap();
        if host
            .calls()
            .iter()
            .filter(|call| matches!(call, Call::Write(..)))
            .count()
            < 64
        {
            return Some((host, unblock, writer));
        }
        assert!(writer.handle.end());
        assert_requested(&writer.result);
        None
    });
    let (host, _unblock, writer) = saved.unwrap();
    host.lock().full = true;
    let handle = writer.handle.clone();
    hook::set(Point::Resumed, move || {
        wait_until("the disk pauses the VM", || {
            handle.0.lock().disk_hold == Hold::Complete
        });
        assert!(!handle.cancel_operations());
    });
    writer.handle.resume(TIMEOUT).unwrap();
    let status = writer.handle.status();
    assert_eq!(
        (status.state, status.pause_reasons),
        (VmState::Running, NONE)
    );
    wait_until("the vCPUs run", || !vm_is_paused(&writer.handle.0.lock()));
    assert_eq!(
        writer.handle.failed_writes().waiting,
        [2].map(PciSlot::from)
    );
    assert!(writer.handle.end());
    assert_requested(&writer.result);
}

/// From the moment when a disk wants a pause, the guest has no time to do its part for a new device. It has
/// it again when the VM goes on, also if nobody resumes it.
#[cfg(not(miri))] // The disk is a real one.
#[test]
fn a_pause_for_a_disk_takes_no_time_from_a_guest_that_gets_a_device() {
    const LIMIT: Duration = Duration::from_secs(2);
    const PORT: u8 = 20;
    // On a busy host, the time of the guest can be over before the pause. Then this has shown nothing.
    let was_in_time = (0..10).any(|_| {
        let hotplug = HotplugConfig {
            ports: vec![(PORT, None)],
            ..HotplugConfig::default()
        };
        let names = hotplug.names.clone();
        let guest = Guest::start_with(|config| config.hotplug = hotplug, |_| {});
        let (listener, steps) = Steps::new();
        let device = disk(new_file(), false);
        let name = names.reserve("new");
        let start = Instant::now();
        let result = guest.handle.add_device(PORT, device, name, LIMIT, listener);
        assert!(result.is_ok());
        steps.expect_phases(&[JobPhase::Checking, JobPhase::WaitingForOs]);
        // The pause cannot be complete, because a vCPU waits for this.
        let busy = guest.choice.random.lock().unwrap();
        guest.disk(0).fail();
        wait_until("the disk wants a pause", || {
            guest.handle.0.lock().disk_hold == Hold::Wanted
        });
        let is_in_time = start.elapsed() < LIMIT;
        if is_in_time {
            // Nothing may happen in this time.
            thread::sleep(LIMIT + Duration::from_millis(500));
            steps.expect_nothing();
        }
        // There is no reason any more, so the VM goes on by itself.
        guest.disk(0).reset();
        drop(busy);
        steps.expect_end(Step::Failed(Failure::GuestNotStarted));
        guest.handle.end();
        assert_requested(&guest.result);
        is_in_time
    });
    assert!(was_in_time);
}
