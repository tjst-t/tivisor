//! A VM that cannot continue waits for the operator (S-L5, D-9).

use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::mpsc::{Receiver, Sender, channel};

use super::end::{Blocked, Next};
use super::pause::{Ram, counters, image_with, run, vm_is_paused, wait_until};
use super::*;
use crate::bus::{ConfigChange, Device};

const TIMEOUT: Duration = Duration::from_secs(120);
/// The guest fails when this port returns 1.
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

struct Fail(AtomicBool);

impl Device for Fail {
    fn read(&self, _: u64, data: &mut [u8]) -> Option<ConfigChange> {
        // Only once, so that the next VM runs.
        data.fill(u8::from(self.0.swap(false, SeqCst)));
        None
    }
    fn write(&self, _: u64, _: &[u8]) -> Option<ConfigChange> {
        None
    }
}

struct Guest {
    handle: MachineHandle,
    ram: Ram,
    events: Receiver<Event>,
    result: Receiver<Result<End, MachineError>>,
    fail: Arc<Fail>,
    /// Each VM after the first one waits for this, and its creation fails after `Err`.
    build: Sender<Result<(), &'static str>>,
}

impl Guest {
    fn new(failure_timeout: Duration) -> Self {
        let mut config = config(&image_with(can_fail()), b"");
        config.ram_allocation = RamAllocation::OnDemand;
        config.failure_timeout = failure_timeout;
        let (sender, events) = channel();
        config.on_event = Box::new(move |event| {
            let _ = sender.send(event);
        });
        let fail = Arc::new(Fail(AtomicBool::new(false)));
        let ram = Ram::default();
        let (build, builds) = channel();
        build.send(Ok(())).unwrap();
        let (for_guest, newest) = (Arc::clone(&fail), Arc::clone(&ram));
        config.add_devices = Box::new(move |vm, _, editor| {
            builds.recv_timeout(TIMEOUT)??;
            *newest.lock().unwrap() = Arc::downgrade(&vm.ram());
            editor.add_ports(FAIL, 1, Arc::clone(&for_guest) as _)?;
            Ok(())
        });
        let machine = Machine::new(Host::open().unwrap(), config).unwrap();
        let guest = Self {
            handle: machine.handle(),
            ram,
            events,
            result: run(machine),
            fail,
            build,
        };
        guest.wait_for(VmState::Running);
        guest
    }

    fn wait_for(&self, state: VmState) {
        wait_until("the state changes", || self.handle.state() == state);
    }

    fn assert_runs(&self) {
        self.wait_for(VmState::Running);
        let count = || Some(counters(&self.ram)?[0]);
        wait_until("the VM exists", || count().is_some_and(|n| n > 0));
        let before = count();
        wait_until("the guest runs", || count() != before);
    }

    fn fail(&self) {
        self.fail.0.store(true, SeqCst);
        self.wait_for(VmState::Failed);
    }

    /// The next event about a reset or an error.
    fn event(&self) -> Event {
        next_event(&self.events)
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
                wait_until("the resume waits", || handle.0.lock().operating);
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
