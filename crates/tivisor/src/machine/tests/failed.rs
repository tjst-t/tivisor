//! A VM that cannot continue waits for the operator (S-L5, D-9).

use std::fs::File;
use std::rc::Rc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::mpsc::{Receiver, Sender, channel};

use super::end::{Blocked, Next};
use super::hook::{self, Point};
use super::pause::{Ram, counters, image_with, run, vm_is_paused, wait_until};
use super::restore::run_with;
use super::*;
use crate::blockers::{Code, IO_LIMIT};
use crate::bus::{ConfigChange, Device};
use crate::config_space::{ConfigSpace, Decoding, Identity};
use crate::device_state::random_numbers;
use crate::pci::{FailureReporter, IoCompletion, PciFunction, SlowOperations, StopCompletion};
use crate::save::{SaveError, SaveFiles};

const TIMEOUT: Duration = Duration::from_secs(120);
/// The guest fails when this port returns 1. The port can also turn the power off.
const FAIL: u16 = 0x320;

machine_code!(
    can_fail,
    "1: inc dword ptr [0xa000]",
    "mov dx, 0x320",
    "in al, dx",
    "test al, al",
    "je 1b",
    "mov eax, 0xd0000000", // KVM cannot fetch instructions where there is no RAM
    "jmp rax",
);

/// Whether the guest fails, turns its power off, or resets itself.
#[derive(Default)]
struct Fail(AtomicBool, AtomicBool, AtomicBool);

impl Device for Fail {
    fn read(&self, _: u64, data: &mut [u8]) -> Option<ConfigChange> {
        // Only once, so that the next VM runs.
        data.fill(u8::from(self.0.swap(false, SeqCst)));
        let power_off = self.1.swap(false, SeqCst);
        let reset = self.2.swap(false, SeqCst);
        power_off
            .then_some(ConfigChange::PowerOff)
            .or(reset.then_some(ConfigChange::Reset))
    }
    fn write(&self, _: u64, _: &[u8]) -> Option<ConfigChange> {
        None
    }
}

/// The slot of [`Broken`].
pub(super) const SLOT: u8 = 5;
pub(super) const PCI_SLOT: PciSlot = PciSlot::on_bus_0(SLOT);

/// After the end of the VM, the test asks for a reset when it hears of this error.
const LATE: &str = "late";

/// A device that fails when the test wants it.
#[derive(Clone, Default)]
struct Broken {
    /// How the newest one reports that.
    failures: Arc<Mutex<Option<FailureReporter>>>,
    /// Whether it has I/O in flight, from the start to the end of the VM.
    is_busy: Arc<AtomicBool>,
    io: Arc<Mutex<Vec<IoCompletion>>>,
}

impl PciFunction for Broken {
    fn config_read(&self, _: usize, _: &mut [u8]) {}
    fn config_write(&self, _: usize, _: &[u8]) -> Option<ConfigChange> {
        None
    }
    fn decoding(&self) -> Decoding {
        ConfigSpace::new(&Identity::default()).decoding()
    }
    fn connect(&self, failures: FailureReporter) {
        *self.failures.lock().unwrap() = Some(failures);
    }
    fn bus_master_disabled(&self, _: &mut SlowOperations, io: IoCompletion) {
        if self.is_busy.load(SeqCst) {
            self.io.lock().unwrap().push(io);
        } else {
            io.complete();
        }
    }
    fn stop(&self, stopped: StopCompletion) {
        stopped.complete();
    }
    fn resume(&self, _: &mut SlowOperations) {}
    fn oldest_io(&self) -> Option<Instant> {
        None
    }
}

pub(super) struct Guest {
    pub(super) handle: MachineHandle,
    pub(super) ram: Ram,
    events: Receiver<Event>,
    /// Every event with its number, and what the machine says about itself at that moment.
    log: Arc<Mutex<Vec<(u64, Event, MachineStatus)>>>,
    result: Receiver<Result<End, MachineError>>,
    fail: Arc<Fail>,
    broken: Broken,
    /// The results of the resets that `resets_at` has caused.
    resets: Receiver<Result<u64, OperationError>>,
    /// Each VM after the first one waits for this, and its creation fails after `Err`.
    pub(super) build: Sender<Result<(), &'static str>>,
}

/// Every test of this file also checks that each event has the right number, and that the state
/// is not older.
impl Drop for Guest {
    fn drop(&mut self) {
        if thread::panicking() {
            return;
        }
        // The last VM that ran, and the one that the last other event was about.
        let (mut last, mut newest) = (0, 0);
        for (boot, event, status) in &*self.log.lock().unwrap() {
            let context = format!("{boot} {event:?} {status:?}");
            assert!(status.boot >= *boot, "{context}");
            match event {
                Event::DeviceFailed { .. } | Event::IoNotFinished { .. } => {
                    assert_eq!(*boot, last, "{context}");
                    continue;
                }
                Event::Started { threads, .. } => {
                    last = *boot;
                    assert_eq!(&status.vcpus, threads, "{context}");
                }
                Event::Reset(reason) => {
                    assert!(*boot > newest, "{context}");
                    assert_eq!(status.resets.last, Some(*reason), "{context}");
                    assert_ne!(status.activity, None, "{context}");
                }
                Event::Failed { error } => {
                    assert_eq!(status.state, VmState::Failed, "{context}");
                    assert_eq!(status.error.as_ref(), Some(error), "{context}");
                }
                _ => {}
            }
            assert!(*boot >= newest, "{context}");
            newest = *boot;
        }
    }
}

impl Guest {
    pub(super) fn new(failure_timeout: Duration) -> Self {
        Self::start(failure_timeout, |_| false, run)
    }

    /// Asks for a reset while the machine sends the events for which `resets_at` returns true.
    fn start(
        failure_timeout: Duration,
        resets_at: fn(&Event) -> bool,
        run: impl FnOnce(Machine) -> Receiver<Result<End, MachineError>>,
    ) -> Self {
        let mut config = config(&image_with(can_fail()), b"");
        config.ram_allocation = RamAllocation::OnDemand;
        config.failure_timeout = failure_timeout;
        let (sender, events) = channel();
        let handle = Arc::new(OnceLock::<MachineHandle>::new());
        let for_events = Arc::clone(&handle);
        let (for_resets, resets) = channel();
        let log = Arc::<Mutex<Vec<_>>>::default();
        let for_log = Arc::clone(&log);
        config.on_event = Box::new(move |boot, event| {
            let handle = for_events.get().unwrap();
            let status = handle.status();
            for_log.lock().unwrap().push((boot, event.clone(), status));
            if resets_at(&event) {
                let _ = for_resets.send(handle.reset());
            }
            let _ = sender.send(event);
        });
        let fail = Arc::new(Fail::default());
        let ram = Ram::default();
        let (build, builds) = channel();
        build.send(Ok(())).unwrap();
        let (for_guest, newest) = (Arc::clone(&fail), Arc::clone(&ram));
        let broken = Broken::default();
        let for_guests = broken.clone();
        config.add_devices = Box::new(move |vm, root, editor| {
            builds.recv_timeout(TIMEOUT)??;
            *newest.lock().unwrap() = Arc::downgrade(&vm.ram());
            editor.add_ports(FAIL, 1, Arc::clone(&for_guest) as _)?;
            root.add(SLOT, Arc::new(for_guests.clone()))?;
            Ok(())
        });
        let machine = Machine::new(Host::open().unwrap(), config).unwrap();
        let _ = handle.set(machine.handle());
        let guest = Self {
            handle: machine.handle(),
            ram,
            events,
            result: run(machine),
            log,
            fail,
            broken,
            resets,
            build,
        };
        guest.wait_for(VmState::Running);
        guest
    }

    fn wait_for(&self, state: VmState) {
        wait_until("the state changes", || self.handle.state() == state);
    }

    pub(super) fn assert_runs(&self) {
        self.wait_for(VmState::Running);
        let count = || Some(counters(&self.ram)?[0]);
        wait_until("the VM exists", || count().is_some_and(|n| n > 0));
        let before = count();
        wait_until("the guest runs", || count() != before);
    }

    fn fail_soon(&self) {
        self.fail.0.store(true, SeqCst);
    }

    fn fail(&self) {
        self.fail_soon();
        self.wait_for(VmState::Failed);
    }

    /// The next event about a reset or an error.
    fn event(&self) -> Event {
        next_event(&self.events)
    }

    /// The device fails.
    fn report(&self, error: &str) {
        let reporter = self.broken.failures.lock().unwrap();
        reporter.as_ref().unwrap().report(error.into());
    }

    /// The next event about an error. The one of the device is only its text.
    fn error(&self) -> Result<String, Event> {
        loop {
            match self.events.recv_timeout(TIMEOUT).unwrap() {
                Event::DeviceFailed {
                    slot: PCI_SLOT,
                    error,
                } => return Ok(error),
                event @ (Event::Failed { .. } | Event::Reset(_)) => return Err(event),
                _ => {}
            }
        }
    }

    fn assert_not_returned(&self) {
        assert!(self.result.try_recv().is_err());
    }
}

fn next_event(events: &Receiver<Event>) -> Event {
    use Event::{Failed, Paused, Reset, Resumed};
    loop {
        let event = events.recv_timeout(TIMEOUT).unwrap();
        if matches!(event, Reset(_) | Failed { .. } | Paused | Resumed) {
            return event;
        }
    }
}

fn assert_failed(result: &Receiver<Result<End, MachineError>>) {
    let error = result.recv_timeout(TIMEOUT).unwrap().unwrap_err();
    assert!(matches!(error, MachineError::Failed(_)), "{error}");
}

#[test]
fn a_failed_vm_waits_until_the_operator_resets_or_ends_it() {
    use OperationError::NotAllowed;
    let guest = Guest::new(Duration::MAX);
    let handle = &guest.handle;
    guest.assert_runs();
    for resets in 1..4 {
        guest.fail();
        let Event::Failed { error } = guest.event() else {
            panic!("no failure");
        };
        assert!(
            error.contains("KVM internal error") && error.contains("rip"),
            "{error}"
        );
        assert_eq!(handle.result(), Some(Err(error)));
        let refused = Err(NotAllowed(VmState::Failed));
        assert_eq!(handle.pause(TIMEOUT), refused);
        assert_eq!(handle.resume(TIMEOUT), refused);
        let not_running = PowerButtonError::NotRunning;
        assert_eq!(handle.press_power_button(), Err(not_running));
        assert_eq!(handle.ask_to_turn_off(), Err(not_running));
        // It can be examined, but does not run.
        let count = counters(&guest.ram).unwrap();
        thread::sleep(Duration::from_millis(20));
        assert_eq!(counters(&guest.ram), Some(count));
        guest.assert_not_returned();

        guest.build.send(Ok(())).unwrap();
        handle.reset().unwrap();
        assert_eq!(guest.event(), Event::Reset(ResetReason::Operator));
        guest.assert_runs();
        assert_eq!(handle.result(), None);
        assert_eq!(handle.reset_statistics().count, resets);
        // Nothing else is different from another VM.
        handle.pause(TIMEOUT).unwrap();
        handle.resume(TIMEOUT).unwrap();
        assert_eq!(
            [guest.event(), guest.event()],
            [Event::Paused, Event::Resumed]
        );
    }
    guest.fail();
    assert!(handle.end());
    assert_failed(&guest.result);
    guest.wait_for(VmState::Ended);
    assert!(matches!(handle.result(), Some(Err(_))));
    assert_eq!(handle.reset(), Err(NotAllowed(VmState::Ended)));
}

#[test]
fn a_failed_vm_ends_after_some_time() {
    for timeout in [Duration::ZERO, Duration::from_millis(300)] {
        let guest = Guest::new(timeout);
        guest.assert_runs();
        let start = Instant::now();
        guest.fail.0.store(true, SeqCst);
        assert_failed(&guest.result);
        assert!(start.elapsed() >= timeout);
        let failed = guest
            .events
            .try_iter()
            .filter(|event| matches!(event, Event::Failed { .. }));
        // The result of `run` tells it at once.
        assert_eq!(failed.count(), usize::from(!timeout.is_zero()));
    }
}

/// When it is decided that the machine ends, the RAM still exists, and freeing it can take long.
/// A reset would then get lost.
#[test]
fn a_reset_is_refused_from_the_decision_to_end() {
    let act: [(_, fn(&Guest)); 5] = [
        (Duration::from_millis(50), Guest::fail_soon),
        (Duration::ZERO, Guest::fail_soon),
        (Duration::MAX, |guest| {
            guest.fail();
            assert!(guest.handle.end());
        }),
        (Duration::MAX, |guest| assert!(guest.handle.end())),
        // The next VM cannot be created.
        (Duration::ZERO, |guest| {
            guest.build.send(Err("a part of the test")).unwrap();
            guest.handle.reset().unwrap();
        }),
    ];
    for (timeout, act) in act {
        let (sender, answers) = channel();
        let never = |_: &_| false;
        let guest = Guest::start(timeout, never, |mut machine| {
            let handle = machine.handle();
            let (for_result, result) = channel();
            thread::spawn(move || {
                hook::set(Point::Over, move || {
                    let count = handle.reset_statistics().count;
                    sender
                        .send((handle.state(), handle.reset(), count))
                        .unwrap();
                });
                for_result.send(machine.run())
            });
            result
        });
        guest.assert_runs();
        act(&guest);
        let (state, reset, count) = answers.recv_timeout(TIMEOUT).unwrap();
        assert_eq!(reset, Err(OperationError::Ended), "{state:?}, {timeout:?}");
        assert!(matches!(state, VmState::Failed | VmState::Running));
        let _ = guest.result.recv_timeout(TIMEOUT).unwrap();
        assert_eq!(guest.handle.reset_statistics().count, count);
    }
}

/// The next VM cannot be created, because the resume itself still keeps the last one, for longer than
/// the machine waits. So none runs after the resume. That is decided, but the machine has no result
/// yet.
#[test]
fn a_resume_is_interrupted_if_no_vm_can_follow() {
    let (for_test, is_over) = channel();
    let (go, wait) = channel::<()>();
    let guest = Guest::start(
        Duration::ZERO,
        |_| false,
        |mut machine| {
            machine.leave_timeout = Duration::from_millis(1);
            let result = run_with(machine, Point::Over, move |handle| {
                let _ = for_test.send(handle.result());
                let _ = wait.recv();
            });
            let (sender, only_result) = channel();
            thread::spawn(move || sender.send(result.recv().unwrap().1));
            only_result
        },
    );
    guest.assert_runs();
    guest.handle.pause(TIMEOUT).unwrap();
    let handle = guest.handle.clone();
    hook::set(Point::Resumed, move || {
        handle.reset().unwrap();
        assert_eq!(is_over.recv_timeout(TIMEOUT).unwrap(), None);
    });
    let resumed = guest.handle.resume(TIMEOUT);
    assert_eq!(resumed, Err(OperationError::ResumeInterrupted));
    go.send(()).unwrap();
    let error = guest.result.recv_timeout(TIMEOUT).unwrap().unwrap_err();
    assert!(matches!(error, MachineError::StillInUse), "{error}");
    assert_eq!(guest.handle.reset_statistics().count, 1);
}

/// Whether the time is over or not, a reset that was successful is done.
#[test]
fn a_reset_is_done_or_refused_when_the_time_is_over() {
    const LIMIT: Duration = Duration::from_millis(20);
    let (go, next) = channel::<()>();
    let never = |_: &_| false;
    let guest = Guest::start(LIMIT, never, |mut machine| {
        let (sender, result) = channel();
        thread::spawn(move || {
            loop {
                let _ = sender.send(machine.run());
                if next.recv().is_err() {
                    break;
                }
            }
        });
        result
    });
    let mut random = random_numbers(11);
    let mut counts = [0; 2];
    for _ in 0..100 {
        // For the next VM, whoever starts it.
        guest.build.send(Ok(())).unwrap();
        guest.wait_for(VmState::Running);
        guest.fail.0.store(true, SeqCst);
        assert!(matches!(guest.event(), Event::Failed { .. }));
        let wait = LIMIT.mul_f64((random() % 1000) as f64 / 600.0);
        let start = Instant::now();
        while start.elapsed() < wait {
            thread::yield_now();
        }
        match guest.handle.reset() {
            Ok(_) => {
                assert_eq!(guest.event(), Event::Reset(ResetReason::Operator));
                guest.assert_not_returned();
                counts[0] += 1;
            }
            Err(OperationError::Ended | OperationError::NotAllowed(VmState::Ended)) => {
                assert_failed(&guest.result);
                go.send(()).unwrap();
                counts[1] += 1;
            }
            Err(e) => panic!("{e}"),
        }
    }
    println!("resets that were done and refused: {counts:?}");
    guest.wait_for(VmState::Running);
    assert!(guest.handle.end());
    let end = guest.result.recv_timeout(TIMEOUT).unwrap();
    assert_eq!(end.unwrap(), End::Requested);
}

/// The limit for events delays the second failure of a device. It can be the reason why the VM
/// has failed, and a reset forgets it.
#[test]
fn delayed_failures_of_devices_are_reported_before_the_failure_of_the_vm() {
    let guest = Guest::new(Duration::MAX);
    guest.assert_runs();
    guest.report("first");
    assert_eq!(guest.error(), Ok("first".into()));
    for error in ["second", "third"] {
        guest.report(error);
        guest.fail();
        assert_eq!(guest.error(), Ok(error.into()));
        assert!(matches!(guest.error(), Err(Event::Failed { .. })));
        guest.build.send(Ok(())).unwrap();
        guest.handle.reset().unwrap();
        assert!(matches!(guest.error(), Err(Event::Reset(_))));
        guest.assert_runs();
    }
    guest.fail();
    assert!(matches!(guest.error(), Err(Event::Failed { .. })));
    // I/O can still fail while the VM waits for the operator.
    guest.report(LATE);
    assert!(guest.handle.end());
    assert_failed(&guest.result);
    assert_eq!(guest.error(), Ok(LATE.into()));
    assert!(guest.events.try_iter().next().is_none());
}

/// This event is the last one, and the VM does not exist any more.
#[test]
fn a_reset_is_refused_during_the_last_event() {
    let is_late = |event: &_| matches!(event, Event::DeviceFailed { error, .. } if error == LATE);
    let guest = Guest::start(Duration::MAX, is_late, run);
    guest.assert_runs();
    guest.report("first");
    assert_eq!(guest.error(), Ok("first".into()));
    guest.report(LATE);
    guest.fail.1.store(true, SeqCst);
    let end = guest.result.recv_timeout(TIMEOUT).unwrap();
    assert_eq!(end.unwrap(), End::PoweredOff);
    let resets: Vec<_> = guest.resets.try_iter().collect();
    assert_eq!(resets, [Err(OperationError::Ended)]);
}

/// I/O can end with an error after the VM has failed. The operator learns about it before the
/// reset, which forgets it.
#[test]
fn a_device_that_fails_after_the_vm_is_reported_once() {
    // While the VM waits for the operator.
    let guest = Guest::new(Duration::MAX);
    guest.assert_runs();
    guest.fail();
    assert!(matches!(guest.error(), Err(Event::Failed { .. })));
    guest.report("first");
    assert_eq!(guest.error(), Ok("first".into()));
    assert_eq!(guest.handle.state(), VmState::Failed);
    // The limit for events still applies.
    guest.report("second");
    guest.build.send(Ok(())).unwrap();
    guest.handle.reset().unwrap();
    assert!(matches!(guest.error(), Err(Event::Reset(_))));
    guest.assert_runs();

    // Or during the reset, which waits for the I/O. The guest can cause that one too.
    for operator in [true, false] {
        let guest = Guest::new(Duration::MAX);
        guest.assert_runs();
        guest.broken.is_busy.store(true, SeqCst);
        if operator {
            guest.fail();
            assert!(matches!(guest.error(), Err(Event::Failed { .. })));
            guest.handle.reset().unwrap();
        } else {
            guest.fail.2.store(true, SeqCst);
        }
        // Now nobody looks for failures until the I/O has ended.
        wait_until("the VM is gone", || {
            matches!(guest.handle.0.lock().phase, Phase::Starting)
        });
        guest.report("late");
        guest.broken.is_busy.store(false, SeqCst);
        let in_flight = std::mem::take(&mut *guest.broken.io.lock().unwrap());
        assert_eq!(in_flight.len(), 1);
        guest.build.send(Ok(())).unwrap();
        in_flight.into_iter().for_each(IoCompletion::complete);
        assert_eq!(guest.error(), Ok("late".into()));
        assert!(matches!(guest.error(), Err(Event::Reset(_))));
        guest.assert_runs();
        assert!(guest.handle.end());
        let end = guest.result.recv_timeout(TIMEOUT).unwrap();
        assert_eq!(end.unwrap(), End::Requested);
        let is_failure = |event: &Event| matches!(event, Event::DeviceFailed { .. });
        assert!(!guest.events.try_iter().any(|event| is_failure(&event)));
    }
}

/// The guest has not executed anything yet, so there is nothing to reset (D-8).
#[test]
fn a_reset_of_a_vm_that_starts_belongs_to_the_start() {
    let is_start = |event: &_| matches!(event, Event::Started { .. });
    let guest = Guest::start(Duration::MAX, is_start, run);
    guest.assert_runs();
    assert_eq!(guest.resets.recv_timeout(TIMEOUT), Ok(Ok(0)));
    assert_eq!(guest.handle.reset_statistics().count, 0);
    // The next one counts, but its start is asked for a reset too.
    guest.build.send(Ok(())).unwrap();
    guest.handle.reset().unwrap();
    assert_eq!(guest.event(), Event::Reset(ResetReason::Operator));
    assert_eq!(guest.resets.recv_timeout(TIMEOUT), Ok(Ok(1)));
    guest.assert_runs();
    assert!(guest.handle.end());
    let end = guest.result.recv_timeout(TIMEOUT).unwrap();
    assert_eq!(end.unwrap(), End::Requested);
    assert_eq!(guest.handle.reset_statistics().count, 1);
    let is_reset = |event| matches!(event, Event::Reset(_));
    assert!(!guest.events.try_iter().any(is_reset));
}

/// Nobody can decide anything any more, so there is no event that asks for it.
#[test]
fn a_failure_during_the_end_does_not_wait_for_the_operator() {
    let mut vm = Blocked::with_failure_timeout(TIMEOUT, Duration::MAX);
    assert!(vm.handle.end());
    vm.last(Next::Panic);
    vm.unblock.send(()).unwrap();
    assert_failed(&vm.result);
    let is_failure = |event: &Event| matches!(event, Event::Failed { .. });
    let failures: Vec<_> = vm.events.try_iter().filter(is_failure).collect();
    assert_eq!(failures, []);
}

/// After several attempts, the VM is still paused, because nobody has resumed it.
#[test]
fn a_reset_that_fails_can_be_repeated() {
    for is_paused in [false, true] {
        let guest = Guest::new(Duration::MAX);
        let handle = &guest.handle;
        guest.assert_runs();
        if is_paused {
            handle.pause(TIMEOUT).unwrap();
            assert_eq!(guest.event(), Event::Paused);
        }
        for _ in 0..3 {
            handle.reset().unwrap();
            assert_eq!(guest.event(), Event::Reset(ResetReason::Operator));
            let for_thread = handle.clone();
            let resume = thread::spawn(move || for_thread.resume(TIMEOUT));
            if is_paused {
                wait_until("the resume waits", || handle.0.lock().operating.is_some());
            }
            guest.build.send(Err("a part of the test")).unwrap();
            guest.wait_for(VmState::Failed);
            let error = "cannot add a device: a part of the test".into();
            assert_eq!(guest.event(), Event::Failed { error });
            let resumed = resume.join().unwrap();
            if is_paused {
                assert_eq!(resumed, Err(OperationError::Ended));
            }
            guest.assert_not_returned();
        }
        guest.build.send(Ok(())).unwrap();
        handle.reset().unwrap();
        assert_eq!(guest.event(), Event::Reset(ResetReason::Operator));
        let paused = loop {
            let event = guest.events.recv_timeout(TIMEOUT).unwrap();
            if let Event::Started { paused, .. } = event {
                break paused;
            }
        };
        assert_eq!(paused, is_paused);
        if is_paused {
            wait_until("the VM exists", || vm_is_paused(&handle.0.lock()));
            assert_eq!(counters(&guest.ram).unwrap()[0], 0);
            handle.resume(TIMEOUT).unwrap();
        }
        guest.assert_runs();
        assert_eq!(handle.reset_statistics().count, 4);
        assert!(handle.end());
        let end = guest.result.recv_timeout(TIMEOUT).unwrap();
        assert_eq!(end.unwrap(), End::Requested);
    }
}

/// A vCPU does not end in time. The guest wanted the end, or somebody wanted a reset.
#[test]
fn a_vcpu_that_does_not_end_is_a_failure_unless_the_power_is_off() {
    let limit = Duration::from_secs(1);
    let mut vm = Blocked::with_failure_timeout(limit, Duration::MAX);
    vm.last(Next::Ask(ConfigChange::PowerOff));
    let result = vm.result.recv_timeout(TIMEOUT).unwrap();
    assert!(matches!(result, Err(MachineError::NotEnded(_))));
    assert!(vm.handle.has_powered_off());

    let mut vm = Blocked::with_failure_timeout(limit, Duration::MAX);
    vm.last(Next::Ask(ConfigChange::Reset));
    assert!(matches!(next_event(&vm.events), Event::Failed { .. }));
    assert_eq!(vm.handle.state(), VmState::Failed);
    vm.unblock.send(()).unwrap();
    vm.handle.reset().unwrap();
    assert_eq!(next_event(&vm.events), Event::Reset(ResetReason::Operator));
    vm.unblock.send(()).unwrap();
    assert!(vm.handle.end());
    let end = vm.result.recv_timeout(TIMEOUT).unwrap();
    assert_eq!(end.unwrap(), End::Requested);
}

/// The operator has asked for the reset before the VM has failed, and does not know that. The
/// reset must not get lost.
#[test]
fn a_failure_does_not_prevent_a_reset() {
    let mut vm = Blocked::with_failure_timeout(TIMEOUT, Duration::MAX);
    vm.handle.reset().unwrap();
    vm.last(Next::Panic);
    vm.unblock.send(()).unwrap();
    // It is up to the threads whether the device still panics.
    let mut event = next_event(&vm.events);
    if let Event::Failed { .. } = event {
        event = next_event(&vm.events);
    }
    assert_eq!(event, Event::Reset(ResetReason::Operator));
    vm.unblock.send(()).unwrap();
    assert!(vm.handle.end());
    let end = vm.result.recv_timeout(TIMEOUT).unwrap();
    assert_eq!(end.unwrap(), End::Requested);
}

/// Waits until the VM has this result, although one of its vCPUs still exists.
fn wait_for_result(vm: &Blocked, is_expected: fn(&Result<End, String>) -> bool) {
    wait_until("the result", || {
        vm.handle.result().as_ref().is_some_and(is_expected)
    });
    assert!(vm.result.try_recv().is_err());
}

/// The reset of a VM is done, and the next one runs until the end.
fn assert_reset(vm: &Blocked) {
    let mut event = next_event(&vm.events);
    if let Event::Failed { .. } = event {
        event = next_event(&vm.events);
    }
    assert_eq!(event, Event::Reset(ResetReason::Operator));
    vm.unblock.send(()).unwrap();
    assert!(vm.handle.end());
    let end = vm.result.recv_timeout(TIMEOUT).unwrap();
    assert_eq!(end.unwrap(), End::Requested);
}

/// Whether the reset is possible is known before the other vCPUs have ended.
#[test]
fn a_failure_decides_about_a_reset_before_the_vm_has_ended() {
    for failure_timeout in [Duration::ZERO, Duration::MAX] {
        let mut vm = Blocked::with_failure_timeout(TIMEOUT * 10, failure_timeout);
        vm.last(Next::Panic);
        wait_for_result(&vm, Result::is_err);
        let reset = vm.handle.reset();
        vm.unblock.send(()).unwrap();
        if failure_timeout.is_zero() {
            assert_eq!(reset, Err(OperationError::Ended));
            assert_failed(&vm.result);
        } else {
            assert_eq!(reset, Ok(1));
            assert_reset(&vm);
        }
    }
}

/// The failure counts more than the power off, so the operator decides (S-V6).
#[test]
fn a_vm_that_fails_after_its_power_off_can_be_reset() {
    let mut vm = Blocked::with_failure_timeout(TIMEOUT * 10, Duration::MAX);
    let next = vm.next.as_ref().unwrap();
    next.send(Next::Ask(ConfigChange::PowerOff)).unwrap();
    wait_for_result(&vm, |result| *result == Ok(End::PoweredOff));
    assert_eq!(vm.handle.reset(), Err(OperationError::Ended));
    // The other vCPU is still at its device.
    vm.last(Next::Panic);
    wait_for_result(&vm, Result::is_err);
    vm.unblock.send(()).unwrap();
    wait_until("the VM waits", || vm.handle.state() == VmState::Failed);
    assert_eq!(vm.handle.reset(), Ok(1));
    assert_reset(&vm);
}

/// The reasons that belong to the whole VM come and go with its state. Those of the devices are
/// there whenever the VM is.
#[test]
fn the_reasons_against_a_save_follow_the_state() {
    let guest = Guest::new(Duration::MAX);
    let handle = &guest.handle;
    let blockers = || {
        let blockers = handle.blockers(IO_LIMIT);
        let since: Vec<_> = blockers.iter().map(|b| b.since).collect();
        let codes: Vec<_> = blockers.iter().map(|b| (b.code, b.slot)).collect();
        (codes, since)
    };
    let device = (Code::DeviceStateNotSaveable, Some(PCI_SLOT));
    let only_the_device = (vec![device], vec![None]);
    guest.assert_runs();
    assert_eq!(blockers(), only_the_device);
    handle.pause(TIMEOUT).unwrap();
    assert_eq!(blockers(), only_the_device);

    // The resume waits for the next VM, which does not exist yet.
    let before = Instant::now();
    handle.reset().unwrap();
    wait_until("the VM is gone", || blockers().0.is_empty());
    let for_thread = handle.clone();
    let resume = thread::spawn(move || for_thread.resume(TIMEOUT));
    wait_until("the resume waits", || !blockers().0.is_empty());
    let after = Instant::now();
    let (codes, since) = blockers();
    assert_eq!(codes, [(Code::Busy, None)]);
    assert!(since[0].is_some_and(|since| (before..=after).contains(&since)));
    guest.build.send(Ok(())).unwrap();
    resume.join().unwrap().unwrap();
    guest.assert_runs();
    assert_eq!(blockers(), only_the_device);

    let before = Instant::now();
    guest.fail();
    let after = Instant::now();
    let (codes, since) = blockers();
    assert_eq!(codes, [(Code::VmFailed, None)]);
    assert!(since[0].is_some_and(|since| (before..=after).contains(&since)));
    // To look does not change it.
    assert_eq!(blockers(), (codes, since));
    guest.build.send(Ok(())).unwrap();
    handle.reset().unwrap();
    wait_until("the next VM", || blockers() == only_the_device);
    guest.assert_runs();

    assert!(handle.end());
    guest.wait_for(VmState::Ended);
    assert_eq!(blockers(), (vec![], vec![]));
}

/// The devices are gone before the state tells that the VM has ended. The list then has to tell
/// what has followed, or it would be empty although the VM was never without a reason.
#[test]
fn the_reasons_against_a_save_are_there_when_the_vm_ends_meanwhile() {
    let guest = Rc::new(Guest::new(Duration::MAX));
    let handle = &guest.handle;
    let codes = |act: fn(&Guest)| {
        let for_hook = Rc::clone(&guest);
        hook::set(Point::StateRead, move || act(&for_hook));
        let blockers = handle.blockers(IO_LIMIT);
        blockers
            .iter()
            .map(|b| (b.code, b.slot))
            .collect::<Vec<_>>()
    };
    guest.assert_runs();
    assert_eq!(codes(Guest::fail), [(Code::VmFailed, None)]);
    // The next VM has reasons of its own.
    let device = (Code::DeviceStateNotSaveable, Some(PCI_SLOT));
    let reset: fn(&Guest) = |guest| {
        let count = guest.handle.reset_statistics().count;
        guest.build.send(Ok(())).unwrap();
        guest.handle.reset().unwrap();
        wait_until("the next VM", || {
            let state = guest.handle.0.lock();
            state.statistics.count > count && state.announced_vcpus().is_some()
        });
    };
    reset(&guest);
    assert_eq!(codes(reset), [device]);
    // Without an error, nothing prevents a save after the end, but there is no VM either.
    let end: fn(&Guest) = |guest| {
        assert!(guest.handle.end());
        guest.wait_for(VmState::Ended);
    };
    assert_eq!(codes(end), []);
}

/// One vCPU has failed, and another one can need 30 seconds until it ends. The state changes only
/// after that.
#[test]
fn a_vm_that_ends_because_of_a_failure_cannot_be_saved() {
    for failure_timeout in [Duration::ZERO, Duration::MAX] {
        let mut vm = Blocked::with_failure_timeout(TIMEOUT * 10, failure_timeout);
        let failed = |vm: &Blocked| {
            let blockers = vm.handle.blockers(IO_LIMIT);
            blockers.iter().any(|b| b.code == Code::VmFailed)
        };
        assert!(!failed(&vm));
        vm.last(Next::Panic);
        wait_for_result(&vm, Result::is_err);
        assert_eq!(vm.handle.state(), VmState::Running);
        assert!(failed(&vm));
        // A save tells this too, instead of only that the VM ends.
        let nothing = File::open("/dev/null").unwrap();
        let files = SaveFiles {
            state: &nothing,
            ram: &nothing,
        };
        let error = vm.handle.save(&files, TIMEOUT, &|| false).unwrap_err();
        assert!(
            matches!(&error, SaveError::Blocked(b) if b[0].code == Code::VmFailed),
            "{error:?}"
        );
        assert_eq!(vm.handle.state(), VmState::Running);
        vm.unblock.send(()).unwrap();
        if failure_timeout.is_zero() {
            assert_failed(&vm.result);
            assert_eq!(vm.handle.blockers(IO_LIMIT), []);
        } else {
            wait_until("the VM waits", || vm.handle.state() == VmState::Failed);
            assert!(failed(&vm));
            vm.handle.reset().unwrap();
            assert_reset(&vm);
        }
    }
}
