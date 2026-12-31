//! What an operator can read about the VM, and that it fits to the events.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::OnceLock;
use std::sync::mpsc::{Receiver, channel};

use super::failed::Guest;
use super::hook::{self, Point};
use super::pause::{Ram, assert_requested, image_with, run};
use super::*;

const TIMEOUT: Duration = Duration::from_secs(120);

machine_code!(fault_at_once, "lidt [0xb000]", "int3");

fn shared(phase: Phase) -> (Arc<Shared>, MachineHandle) {
    let shared = Shared::new(phase, Arc::default(), RamStatus::default());
    (Arc::clone(&shared), MachineHandle(shared))
}

fn operating(action: Action) -> Option<Operating> {
    Some(Operating {
        action,
        since: Instant::now(),
        has_vm: false,
        lets_guest_run: false,
    })
}

#[test]
fn the_most_important_activity_is_reported() {
    let failed = || Phase::Failed {
        since: Instant::now(),
    };
    let (shared, handle) = shared(Phase::Starting);
    let check = |expected| assert_eq!(handle.status().activity, expected);
    for (action, expected) in [
        (Action::Pause, Activity::Pausing),
        (Action::Resume, Activity::Resuming),
        (Action::Save, Activity::Saving),
    ] {
        shared.lock().operating = operating(action);
        // This is the first start and no reset.
        shared.lock().statistics.count = 0;
        shared.set_phase(Phase::Starting);
        check(Some(expected));
        // The end of a VM can also be the end of all.
        shared.set_phase(Phase::Ending);
        check(Some(expected));
        let _ = shared.lock().begin_reset(ResetReason::Guest);
        check(Some(Activity::Resetting));
        shared.lock().end = true;
        check(Some(Activity::Ending));
        shared.lock().end = false;
        shared.set_phase(failed());
        check(Some(expected));
        // The time for the operator is over.
        shared.lock().over = true;
        check(Some(Activity::Ending));
        shared.lock().over = false;
        shared.set_phase(Phase::Finished);
        check(None);
    }
    shared.lock().operating = None;
    let prepared = Phase::Prepared { continues: false };
    for phase in [Phase::Created, prepared, Phase::Ending, failed()] {
        shared.set_phase(phase);
        check(None);
    }
}

/// Whoever waits for the wrong number waits for a VM that never comes.
#[test]
fn a_reset_tells_which_vm_to_wait_for() {
    let failed = Phase::Failed {
        since: Instant::now(),
    };
    for (phase, expected) in [
        // It begins just now.
        (Phase::Starting, 0),
        (Phase::Ending, 1),
        (failed, 1),
    ] {
        let (shared, handle) = shared(phase);
        assert_eq!(handle.reset(), Ok(expected));
        // Again, before anything has happened.
        assert_eq!(handle.reset(), Ok(expected));
        if expected == 1 {
            let _ = shared.lock().begin_reset(ResetReason::Operator);
        }
        assert_eq!(handle.reset(), Ok(expected));
        assert_eq!(handle.status().boot, expected);
    }
}

/// An event, its number, and what the machine says about itself at that moment.
type Reported = (u64, Event, MachineStatus);

/// A machine whose guest resets itself all the time, and its events. `act` is called at each start.
fn resetting_machine(
    act: impl Fn(&MachineHandle) + Send + 'static,
) -> (Machine, Receiver<Reported>) {
    let mut config = config(&image_with(fault_at_once()), b"");
    config.ram_allocation = RamAllocation::OnDemand;
    config.topology = Topology::one_package(3);
    let (sender, events) = channel();
    let handle = Arc::new(OnceLock::<MachineHandle>::new());
    let for_events = Arc::clone(&handle);
    config.on_event = Box::new(move |boot, event| {
        let handle = for_events.get().unwrap();
        if matches!(event, Event::Started { .. }) {
            act(handle);
        }
        // The first one depends on the host, and other tests have the second one.
        if !matches!(
            event,
            Event::HugePagesMissing(_) | Event::NewGenerationId(_)
        ) {
            let _ = sender.send((boot, event, handle.status()));
        }
    });
    let machine = Machine::new(Host::open().unwrap(), config).unwrap();
    let _ = handle.set(machine.handle());
    (machine, events)
}

fn next(events: &Receiver<Reported>) -> Reported {
    events.recv_timeout(TIMEOUT).unwrap()
}

/// Whoever knows the events up to some number and then reads the state misses nothing.
#[test]
fn the_state_is_never_older_than_the_event() {
    let (machine, events) = resetting_machine(|_| {});
    let handle = machine.handle();
    let before = handle.status();
    assert_eq!(before.state, VmState::NotStarted);
    assert!(!before.has_started);
    assert_eq!((before.boot, before.activity), (0, None));
    let result = run(machine);
    for number in 0..5 {
        let (boot, event, status) = next(&events);
        assert_eq!((boot, status.boot), (number, number));
        let Event::Started { threads, paused } = event else {
            panic!("{event:?}");
        };
        assert!(!paused);
        assert!(status.has_started);
        assert_eq!((status.state, status.activity), (VmState::Running, None));
        assert_eq!(status.vcpus, threads);
        let ids = threads.iter().map(|thread| thread.vcpu);
        assert!(ids.eq(0..3), "{threads:?}");
        assert_eq!(status.error, None);

        let (boot, event, status) = next(&events);
        assert_eq!(event, Event::Reset(ResetReason::TripleFault));
        assert_eq!((boot, status.boot), (number + 1, number + 1));
        assert_eq!(status.resets.count, number + 1);
        assert_eq!(status.resets.last, Some(ResetReason::TripleFault));
        assert!(status.resets.last_triple_fault.is_some());
        let resetting = Some(Activity::Resetting);
        assert_eq!(
            (status.state, status.activity),
            (VmState::Running, resetting)
        );
        assert_eq!(status.vcpus, []);
        assert_eq!(status.devices, []);
    }
    assert!(handle.end());
    assert_requested(&result);
    let after = handle.status();
    assert_eq!((after.state, after.activity), (VmState::Ended, None));
}

/// Between the state and the event, and between the event and the first instruction. A guest that
/// runs too early would reset itself.
#[test]
fn nothing_can_let_a_vm_run_before_its_start_was_announced() {
    for point in [Point::Starting, Point::Announced] {
        let (mut machine, events) = resetting_machine(|_| {});
        let handle = machine.handle();
        let (sender, seen) = channel();
        let result = {
            let handle = handle.clone();
            let (sender_of_result, result) = channel();
            thread::spawn(move || {
                let for_hook = handle.clone();
                hook::set(point, move || {
                    let handle = for_hook;
                    let status = handle.status();
                    assert_eq!((status.boot, status.vcpus.len()), (0, 3));
                    assert!(status.has_started);
                    let starting = Err(PowerButtonError::Starting);
                    assert_eq!(handle.press_power_button(), starting);
                    // This start is as new as a reset, so there is no other one.
                    assert_eq!(handle.reset(), Ok(0));
                    // From another thread, because this one runs the VM.
                    let for_thread = handle.clone();
                    let late = thread::spawn(move || for_thread.pause(Duration::from_millis(50)));
                    let late = late.join().unwrap();
                    let next_vm = OperationError::TimedOut(LateAnswer::NextVm);
                    assert_eq!(late, Err(next_vm));
                    let Phase::Running { vcpus, .. } = &handle.0.lock().phase else {
                        panic!("no VM");
                    };
                    assert!(vcpus.is_paused());
                    assert!(!vcpus.is_ending());
                    sender.send(()).unwrap();
                });
                sender_of_result.send(machine.run())
            });
            result
        };
        seen.recv_timeout(TIMEOUT).unwrap();
        let (_, first, _) = next(&events);
        assert!(matches!(first, Event::Started { paused: false, .. }));
        // It runs then.
        assert_eq!(next(&events).1, Event::Reset(ResetReason::TripleFault));
        assert!(handle.end());
        assert_requested(&result);
    }
}

/// As soon as a reset or the end is decided, no device goes any more, also when the vCPUs do not know the
/// decision. That is only so before the start is announced, when no guest can give anything back yet.
#[test]
fn a_decision_about_the_vm_keeps_its_devices() {
    let reset = |handle: &MachineHandle| assert_eq!(handle.reset(), Ok(0));
    let end = |handle: &MachineHandle| assert!(handle.end());
    for decide in [reset as fn(&_), end] {
        let (mut machine, events) = resetting_machine(|_| {});
        let handle = machine.handle();
        let (sender, seen) = channel();
        let (sender_of_result, result) = channel();
        let for_thread = handle.clone();
        thread::spawn(move || {
            hook::set(Point::Starting, move || {
                let goes = || for_thread.0.begin_removal_by_guest(6, None).is_some();
                let before = goes();
                decide(&for_thread);
                let _ = sender.send([before, goes()]);
            });
            sender_of_result.send(machine.run())
        });
        assert_eq!(seen.recv_timeout(TIMEOUT), Ok([true, false]));
        handle.end();
        assert_requested(&result);
        drop(events);
    }
}

/// The end is not lost either.
#[test]
fn a_vm_can_be_ended_before_its_start_was_announced() {
    let (machine, events) = resetting_machine(|handle| assert!(handle.end()));
    assert_requested(&run(machine));
    let (_, _, status) = next(&events);
    let ending = Some(Activity::Ending);
    assert_eq!((status.state, status.activity), (VmState::Running, ending));
    assert!(events.recv().is_err());
}

/// The VM ends between the look at its state and the one at its devices. The answer is then the one
/// of the time after that.
#[test]
fn a_vm_that_ends_meanwhile_has_neither_vcpus_nor_devices() {
    let guest = Guest::new(Duration::MAX);
    guest.assert_runs();
    let slots = |status: &MachineStatus| {
        let slots = status.devices.iter().map(|(slot, _)| *slot);
        slots.collect::<Vec<_>>()
    };
    let before = guest.handle.status();
    assert!(
        slots(&before).contains(&super::failed::SLOT.into()),
        "{before:?}"
    );
    let handle = guest.handle.clone();
    let ram: Ram = Arc::clone(&guest.ram);
    hook::set(Point::StatusRead, move || {
        assert_eq!(handle.reset(), Ok(1));
        super::pause::wait_until("the VM is gone", || ram.lock().unwrap().strong_count() == 0);
    });
    let status = guest.handle.status();
    assert_eq!(status.vcpus, []);
    assert_eq!(status.devices, []);
    // Between the two VMs, it may not be decided yet that another one follows.
    assert!(
        (status.boot, status.activity) == (0, None)
            || (status.boot, status.activity) == (1, Some(Activity::Resetting)),
        "{status:?}"
    );

    // The next one waits for the test, and until then there is no VM.
    assert_eq!(guest.handle.reset(), Ok(1));
    guest.build.send(Ok(())).unwrap();
    guest.assert_runs();
    let status = guest.handle.status();
    assert_eq!((status.boot, status.vcpus.len()), (1, 1));
    assert_eq!(slots(&status), slots(&before));
}

/// A new VM ends each time before its devices are looked at.
#[test]
fn a_guest_that_always_resets_itself_does_not_delay_the_status() {
    /// Resets the VM at every look, and waits for the next one.
    fn reset_at_every_look(guest: Rc<Guest>, looks: Rc<Cell<u32>>) {
        hook::set(Point::StatusRead, move || {
            looks.set(looks.get() + 1);
            assert!(looks.get() < 10, "it never answers");
            let boot = guest.handle.reset().unwrap();
            guest.build.send(Ok(())).unwrap();
            super::pause::wait_until("the reset", || {
                let status = guest.handle.status();
                status.boot == boot && !status.vcpus.is_empty()
            });
            guest.assert_runs();
            reset_at_every_look(Rc::clone(&guest), Rc::clone(&looks));
        });
    }
    let guest = Rc::new(Guest::new(Duration::MAX));
    guest.assert_runs();
    let looks = Rc::default();
    reset_at_every_look(Rc::clone(&guest), Rc::clone(&looks));
    let status = guest.handle.status();
    assert_eq!(looks.get(), 3);
    assert_eq!(
        (status.boot, &*status.vcpus, &*status.devices),
        (2, &[][..], &[][..])
    );
    // Otherwise the hook keeps the guest.
    hook::set(Point::StatusRead, || {});
}
