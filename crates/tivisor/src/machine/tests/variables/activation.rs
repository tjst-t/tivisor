//! Nothing of a VM runs before the other process uses the generation of this start, and it is asked
//! only once, whatever else happens meanwhile (7.2).

use std::panic::{AssertUnwindSafe, catch_unwind};

use tivisor_common::variables::{Note, Outcome, Refusal};

use super::*;

/// Long enough for a guest that wrongly runs to do something.
const MOMENT: Duration = Duration::from_millis(100);

/// The other process waits for the test before it answers.
pub(super) struct Held {
    pub(super) asked: Receiver<()>,
    answer: Sender<()>,
}

/// `reply` gets the usual answer.
pub(super) fn held(reply: impl FnOnce(Reply) -> Reply + Send + 'static) -> (Activate, Held) {
    let (sender, asked) = channel();
    let (answer, wait) = channel::<()>();
    let activate = move |usual| {
        let _ = sender.send(());
        let _ = wait.recv();
        reply(usual)
    };
    (Box::new(activate), Held { asked, answer })
}

impl Held {
    pub(super) fn wait_until_asked(&self) {
        self.asked.recv_timeout(TIMEOUT).expect("it is asked");
    }

    pub(super) fn answer(&self) {
        self.answer.send(()).unwrap();
    }
}

/// A VM that waits for the answer.
fn waiting(options: Options) -> (Guest, Held) {
    let (activate, held) = held(|reply| reply);
    let guest = Options {
        activate,
        ..options
    }
    .start();
    held.wait_until_asked();
    (guest, held)
}

fn paused() -> Options {
    Options {
        is_paused: true,
        ..Options::default()
    }
}

impl Guest {
    #[track_caller]
    fn assert_has_not_run(&self) {
        thread::sleep(MOMENT);
        assert_eq!(self.orders.reads.load(SeqCst), 0);
    }
}

#[track_caller]
fn assert_fault(result: &Result<End, MachineError>, expected: VariablesFault) {
    let is_expected =
        matches!(result, Err(MachineError::VariablesFailed(fault)) if *fault == expected);
    assert!(is_expected, "{result:?}");
}

pub(super) fn resets(requests: &[Request]) -> usize {
    let is_reset = |request: &&Request| matches!(request, Request::Reset);
    requests.iter().filter(is_reset).count()
}

#[test]
fn the_guest_runs_after_the_answer() {
    let (guest, held) = waiting(Options {
        vcpus: 4,
        ..Options::default()
    });
    guest.assert_has_not_run();
    assert!(guest.handle.has_continued());
    held.answer();
    guest.assert_works();
    // Later VMs and pauses need no other answer.
    guest.handle.reset().unwrap();
    wait_until("the next VM", || guest.handle.reset_statistics().count == 1);
    guest.handle.pause(TIMEOUT).unwrap();
    guest.handle.resume(TIMEOUT).unwrap();
    guest.assert_works();
    guest.handle.end();
    assert_requested(&guest.result);
    guest.end();
}

/// A VM that waits for the operator has changed nothing, also after a reset.
#[test]
fn a_paused_vm_asks_only_after_the_resume() {
    let (activate, held) = held(|reply| reply);
    let guest = Options {
        activate,
        ..paused()
    }
    .start();
    wait_until("the VM is there", || guest.handle.has_started());
    guest.handle.reset().unwrap();
    wait_until("the next VM", || {
        let status = guest.handle.status();
        status.boot == 1 && status.activity.is_none()
    });
    guest.assert_has_not_run();
    assert!(held.asked.try_recv().is_err());
    assert!(!guest.handle.has_continued());

    let handle = guest.handle.clone();
    let resume = thread::spawn(move || handle.resume(TIMEOUT));
    held.wait_until_asked();
    guest.assert_has_not_run();
    assert!(!resume.is_finished());
    held.answer();
    resume.join().unwrap().unwrap();
    guest.assert_works();
    guest.handle.end();
    assert_requested(&guest.result);
    assert_eq!(resets(&guest.end()), 1);
}

/// Nothing is asked if the VM ends first, so the generation of the last start stays.
#[test]
fn a_paused_vm_can_end_without_asking() {
    let (activate, held) = held(|reply| reply);
    let guest = Options {
        activate,
        ..paused()
    }
    .start();
    wait_until("the VM is there", || guest.handle.has_started());
    assert!(guest.handle.cancel_operations());
    let resumed = guest.handle.resume(TIMEOUT);
    assert_eq!(resumed, Err(OperationError::Canceled));
    guest.handle.end();
    assert_requested(&guest.result);
    assert!(!guest.handle.has_continued());
    assert!(held.asked.try_recv().is_err());
    guest.end();
}

#[test]
fn a_reset_before_the_answer_starts_the_next_vm() {
    let (guest, held) = waiting(Options::default());
    guest.handle.reset().unwrap();
    guest.assert_has_not_run();
    held.answer();
    guest.assert_works();
    assert_eq!(guest.handle.reset_statistics().count, 1);
    guest.handle.end();
    assert_requested(&guest.result);
    assert_eq!(resets(&guest.end()), 1);
}

/// A pause does not wait for the other process, and the answer does not end it.
#[test]
fn a_pause_before_the_answer_stays() {
    for resumes_first in [false, true] {
        let (guest, held) = waiting(Options::default());
        let start = Instant::now();
        guest.handle.pause(TIMEOUT).unwrap();
        assert!(start.elapsed() < SOON);
        assert_eq!(guest.handle.state(), VmState::Paused);
        if resumes_first {
            // It continues as soon as there is an answer. Nobody has to repeat this.
            let resumed = guest.handle.resume(MOMENT);
            assert_eq!(resumed, Err(OperationError::ResumedLate(vec![0])));
            guest.assert_has_not_run();
            held.answer();
        } else {
            held.answer();
            wait_until("the answer is known", || {
                !guest.handle.0.lock().waits_for_variables()
            });
            guest.assert_has_not_run();
            guest.handle.resume(TIMEOUT).unwrap();
        }
        guest.assert_works();
        guest.handle.end();
        assert_requested(&guest.result);
        guest.end();
    }
}

/// Whoever was told that the guest does not run can rely on it, whenever the answer comes.
#[test]
fn nothing_runs_after_a_cancellation() {
    for resumes in [false, true] {
        let (activate, held) = held(|reply| reply);
        let guest = Options {
            activate,
            is_paused: resumes,
            ..Options::default()
        }
        .start();
        let handle = guest.handle.clone();
        wait_until("the VM is there", || handle.has_started());
        let resume = resumes.then(|| thread::spawn(move || handle.resume(TIMEOUT)));
        held.wait_until_asked();
        assert!(guest.handle.cancel_operations());
        if let Some(resume) = resume {
            let start = Instant::now();
            let resumed = resume.join().unwrap();
            assert_eq!(resumed, Err(OperationError::ResumeInterrupted));
            assert!(start.elapsed() < SOON);
        }
        held.answer();
        wait_until("the answer is known", || {
            guest.handle.0.lock().activation == Activation::DoneTooLate
        });
        assert!(guest.handle.cancel_operations());
        guest.assert_has_not_run();
        assert!(!guest.handle.end_unless_started());
        assert_requested(&guest.result);
        assert!(guest.handle.has_continued());
        assert_eq!(guest.orders.reads.load(SeqCst), 0);
        guest.end();
    }
}

/// The end does not wait for the answer. The next request waits for it, but not for longer than it may.
#[test]
fn an_end_does_not_wait_for_the_answer() {
    for is_answered in [true, false] {
        let (guest, held) = waiting(Options::default());
        let start = Instant::now();
        assert!(!guest.handle.end_unless_started());
        assert_requested(&guest.result);
        assert!(start.elapsed() < SOON);
        if is_answered {
            held.answer();
        }
        let limit = Instant::now() + Duration::from_secs(if is_answered { 60 } else { 1 });
        let reply = guest.variables.call(Request::Finish, Some(limit), || false);
        assert_eq!(matches!(reply, Ok(Reply::Finished(_))), is_answered);
        assert!(start.elapsed() < SOON);
        drop(held);
        assert_eq!(guest.orders.reads.load(SeqCst), 0);
        guest.end();
    }
}

#[test]
fn without_an_answer_nothing_runs() {
    // The connection ends, and the time is over.
    for ends in [true, false] {
        let timeouts = Timeouts {
            storing: Duration::from_millis(300),
            ..Timeouts::USUAL
        };
        let (guest, held) = waiting(Options {
            timeouts,
            failure_timeout: Duration::MAX,
            ..Options::default()
        });
        if ends {
            guest.cut();
        }
        let handle = guest.handle.clone();
        let orders = Arc::clone(&guest.orders);
        drop(held.asked);
        let result = guest.result();
        assert!(handle.has_continued());
        assert_eq!(orders.reads.load(SeqCst), 0);
        let fault = match ends {
            true => Fault::Closed,
            false => Fault::TimedOut,
        };
        assert_fault(&result, VariablesFault::Connection(fault));
        guest.assert_no_other_vm();
        drop(held.answer);
        guest.end();
    }
}

/// Whatever the other process says about its reason, it counts as unknown. The user gets the note.
#[test]
fn a_refusal_ends_the_vm() {
    for outcome in [Outcome::Unchanged, Outcome::Unknown] {
        for resumes in [false, true] {
            let (activate, held) = held(move |_| {
                Reply::Refused(Refusal {
                    outcome,
                    note: Note::new("the disk is full"),
                })
            });
            let guest = Options {
                activate,
                is_paused: resumes,
                failure_timeout: Duration::MAX,
                ..Options::default()
            }
            .start();
            let handle = guest.handle.clone();
            wait_until("the VM is there", || handle.has_started());
            let resume = resumes.then(|| thread::spawn(move || handle.resume(TIMEOUT)));
            held.wait_until_asked();
            held.answer();
            if let Some(resume) = resume {
                let resumed = resume.join().unwrap();
                assert_eq!(resumed, Err(OperationError::ResumeInterrupted));
            }
            assert_fault(&guest.result(), VariablesFault::Refused);
            assert!(guest.handle.has_continued());
            assert_eq!(guest.orders.reads.load(SeqCst), 0);
            let events = guest.assert_no_other_vm();
            let position = |is_it: &dyn Fn(&Event) -> bool| events.iter().position(is_it).unwrap();
            let note = Event::VariablesNote(Note::new("the disk is full"));
            let failed = position(&|event| matches!(event, Event::VariablesFailed { .. }));
            assert!(position(&|event| *event == note) < failed);
            guest.end();
        }
    }
}

/// The note arrives also if there is no VM at that moment, and then only once.
#[test]
fn a_note_with_the_answer_is_told() {
    // Whether there is a reset meanwhile, whether another VM can be built then, and whether the machine
    // waits for the operator if not.
    for (is_reset, can_be_built, waits) in [
        (false, true, false),
        (true, true, false),
        (true, false, false),
        (true, false, true),
    ] {
        let (activate, held) = held(|_| Reply::Activated {
            note: Note::new("a file is damaged"),
        });
        let guest = Options {
            activate,
            failure_timeout: if waits { Duration::MAX } else { Duration::ZERO },
            ..Options::default()
        }
        .start();
        held.wait_until_asked();
        if is_reset {
            guest.orders.cannot_be_built.store(!can_be_built, SeqCst);
            guest.handle.reset().unwrap();
            // The next one waits for the reply to the reset, which comes after this answer.
            wait_until("the last VM has gone", || {
                guest.handle.0.lock().announced_vcpus().is_none()
            });
        }
        held.answer();
        let note = Event::VariablesNote(Note::new("a file is damaged"));
        // Not only at the end.
        let is_early = can_be_built || waits;
        if is_early {
            while guest.events.recv_timeout(TIMEOUT).unwrap() != note {}
        }
        if waits {
            assert!(guest.result.try_recv().is_err());
            guest.handle.end();
        }
        if can_be_built {
            guest.assert_works();
            guest.handle.end();
            assert_requested(&guest.result);
        } else {
            assert!(guest.result().is_err());
        }
        let others = guest.events.try_iter().filter(|e| *e == note).count();
        assert_eq!(others, usize::from(!is_early));
        guest.end();
    }
}

/// The note is told once, whatever else ends at that moment, and before what it is about.
#[test]
fn a_note_is_not_lost_with_a_vm_that_ends() {
    let rounds = std::env::var("TIVISOR_STRESS_ROUNDS").map_or(150, |n| n.parse().unwrap());
    // The number of notes that the machine has told only after its end.
    let mut late = 0;
    for round in 0..rounds {
        let mut random = random_numbers(round + 3441);
        let (is_refused, resets) = (round % 2 == 0, random().is_multiple_of(2));
        let (activate, held) = held(move |_| {
            let note = Note::new("the disk is full");
            let outcome = Outcome::Unknown;
            match is_refused {
                true => Reply::Refused(Refusal { outcome, note }),
                false => Reply::Activated { note },
            }
        });
        let (is_finished, finished) = channel::<()>();
        let guest = Options {
            activate,
            ..Options::default()
        }
        .start_with(|mut machine, sender| {
            thread::spawn(move || {
                sender.send(machine.run()).unwrap();
                let _ = finished.recv();
                machine.report_variables_note();
                drop((machine, sender));
            });
        });
        held.wait_until_asked();
        let act = || match resets {
            true => drop(guest.handle.reset()),
            false => drop(guest.handle.end()),
        };
        let order = random() % 5;
        if order < 2 {
            held.answer();
            thread::sleep(Duration::from_micros(random() % 300));
            act();
        } else {
            act();
            thread::sleep(Duration::from_micros(random() % 300));
            // Sometimes, the machine has ended before there is an answer.
            if order < 4 || resets {
                held.answer();
            }
        }
        if resets && !is_refused {
            guest.assert_works();
            guest.handle.end();
        }
        let result = guest.result();
        if order == 4 && !resets {
            held.answer();
        }
        assert!(result.is_ok() || is_refused, "{result:?}");
        let is_note = |event: &Event| matches!(event, Event::VariablesNote(_));
        let mut events: Vec<_> = guest.events.try_iter().collect();
        late += u32::from(!events.iter().any(is_note));
        // After a refusal, there is no answer.
        let _ = guest.variables.call(Request::Finish, None, || false);
        is_finished.send(()).unwrap();
        assert!(guest.result.recv_timeout(TIMEOUT).is_err());
        events.extend(guest.events.try_iter());
        let notes = events.iter().filter(|e| is_note(e)).count();
        assert_eq!(notes, 1, "round {round}: {events:?}");
        let is_fault = |event: &Event| matches!(event, Event::VariablesFailed { .. });
        if let Some(fault) = events.iter().position(is_fault) {
            assert!(events[..fault].iter().any(is_note), "{events:?}");
        }
        guest.end();
    }
    println!("told after the end: {late} of {rounds}");
    assert!(late > 0);
}

/// The control thread is busy with another event when the VM ends, so it never handles the note.
#[test]
fn a_note_that_the_control_thread_leaves_is_told() {
    for is_gone in [false, true] {
        let (activate, held) = held(|_| Reply::Activated {
            note: Note::new("a file is damaged"),
        });
        let guest = Options {
            activate,
            ..Options::default()
        }
        .start();
        held.wait_until_asked();
        let vcpus = {
            let state = guest.handle.0.lock();
            state.announced_vcpus().unwrap().clone()
        };
        {
            // Nobody else changes anything while this has the lock.
            let mut state = guest.handle.0.lock();
            if is_gone {
                // The VM still seems to be there.
                vcpus.end();
            }
            *state.variables_note.lock() = Some(Note::new("a file is damaged"));
            state.announced_vcpus().unwrap().report_variables_note();
            guest.handle.0.end(&mut state);
        }
        assert_requested(&guest.result);
        let is_note = |event: &Event| matches!(event, Event::VariablesNote(_));
        assert_eq!(guest.events.try_iter().filter(is_note).count(), 1);
        drop(held);
        guest.end();
    }
}

/// The threads of the VM have already lost their connection, but nobody has told that they end.
#[test]
fn a_vm_that_cannot_ask_leaves_that_to_the_next_one() {
    let guest = paused().start();
    wait_until("the VM is there", || guest.handle.has_started());
    {
        let state = guest.handle.0.lock();
        let vcpus = state.announced_vcpus().unwrap().clone();
        vcpus.end();
        let asked = vcpus.activate_variables(generation(2));
        assert_eq!(asked, Ok(false));
    }
    guest.handle.end();
    assert_requested(&guest.result);
    guest.end();
}

/// The generation is the one that the ownership record has.
#[test]
fn the_generation_cannot_be_replaced() {
    let guest = Options::default().start_with(|mut machine, sender| {
        machine.use_variables(generation(7));
        assert_eq!(
            machine.shared.lock().activation,
            Activation::Prepared(generation(2))
        );
        thread::spawn(move || sender.send(machine.run()));
    });
    guest.assert_works();
    guest.handle.end();
    assert_requested(&guest.result);
    guest.end();
}

/// There is no next VM that the resume could wait for.
#[test]
fn a_resume_does_not_wait_if_there_is_no_next_vm() {
    let (activate, held) = held(|reply| reply);
    let guest = Options {
        activate,
        ..paused()
    }
    .start();
    wait_until("the VM is there", || guest.handle.has_started());
    let handle = guest.handle.clone();
    let resume = thread::spawn(move || handle.resume(TIMEOUT));
    held.wait_until_asked();
    let start = Instant::now();
    guest.handle.0.lock().next_vm_failed = true;
    guest.handle.0.changed.notify_all();
    let interrupted = Err(OperationError::ResumeInterrupted);
    assert_eq!(resume.join().unwrap(), interrupted);
    assert!(start.elapsed() < SOON);
    held.answer();
    guest.handle.end();
    assert_requested(&guest.result);
    guest.end();
}

/// Before there is a VM, too: it is built, but the other process is not even asked.
#[test]
fn a_cancellation_before_the_vm_exists_asks_nobody() {
    let (activate, held) = held(|reply| reply);
    let guest = Options {
        activate,
        ..Options::default()
    }
    .start_with(|mut machine, sender| {
        thread::spawn(move || {
            let handle = machine.handle();
            hook::set(Point::Begun, move || assert!(handle.cancel_operations()));
            sender.send(machine.run())
        });
    });
    wait_until("the VM is there", || guest.handle.has_started());
    guest.assert_has_not_run();
    assert!(held.asked.try_recv().is_err());
    assert!(!guest.handle.has_continued());
    assert!(!guest.handle.end_unless_started());
    assert_requested(&guest.result);
    guest.end();
}

/// A VM that ends does not need the generation, so this start changes nothing.
#[test]
fn a_vm_that_ends_asks_nobody() {
    let guest = paused().start();
    wait_until("the VM is there", || guest.handle.has_started());
    {
        let mut state = guest.handle.0.lock();
        let vcpus = state.announced_vcpus().unwrap().clone();
        guest.handle.0.end(&mut state);
        assert!(vcpus.is_ending());
        state.run_vcpus(&vcpus);
        assert!(matches!(state.activation, Activation::Prepared(_)));
        assert!(!state.has_continued);
    }
    assert_requested(&guest.result);
    guest.end();
}

/// The answer was too late for one run of the machine. The next run needs no other one.
#[test]
fn the_machine_can_run_again_after_a_late_answer() {
    let (activate, held) = held(|reply| reply);
    let guest = Options {
        activate,
        ..Options::default()
    }
    .start_with(|mut machine, sender| {
        thread::spawn(move || {
            for _ in 0..2 {
                sender.send(machine.run()).unwrap();
            }
        });
    });
    held.wait_until_asked();
    assert!(guest.handle.cancel_operations());
    held.answer();
    wait_until("the answer is known", || {
        guest.handle.0.lock().activation == Activation::DoneTooLate
    });
    assert!(!guest.handle.end_unless_started());
    assert_requested(&guest.result);
    guest.assert_works();
    guest.handle.end();
    assert_requested(&guest.result);
    guest.end();
}

#[test]
fn a_panic_before_the_answer_lets_nothing_run() {
    let (activate, held) = held(|reply| reply);
    let guest = Options {
        activate,
        panics_at_pause: true,
        ..Options::default()
    }
    .start_with(|mut machine, sender| {
        thread::spawn(move || {
            let result = catch_unwind(AssertUnwindSafe(|| machine.run()));
            assert!(result.is_err());
            drop(sender);
        });
    });
    held.wait_until_asked();
    let _ = guest.handle.pause(TIMEOUT);
    held.answer();
    guest.assert_has_not_run();
    // The thread of the machine has nothing to tell.
    assert!(guest.result.recv_timeout(TIMEOUT).is_err());
    guest.end();
}

#[test]
fn a_machine_without_a_generation_does_not_run() {
    let guest = Options {
        is_prepared: false,
        ..Options::default()
    }
    .start();
    assert_fault(&guest.result(), VariablesFault::NotPrepared);
    assert!(!guest.handle.has_continued());
    assert!(!guest.handle.has_started());
    guest.assert_no_other_vm();
    guest.end();
}

/// For example a signal while the other process prepares them. That is no fault.
#[test]
fn a_machine_that_ends_before_that_needs_no_generation() {
    for is_paused in [false, true] {
        let guest = Options {
            is_prepared: false,
            is_paused,
            ..Options::default()
        }
        .start_with(|mut machine, result| {
            machine.handle().end();
            thread::spawn(move || result.send(machine.run()));
        });
        assert_requested(&guest.result);
        guest.assert_has_not_run();
        assert!(!guest.handle.has_continued());
        assert!(!guest.handle.has_started());
        assert!(!guest.handle.variables_have_failed());
        guest.end();
    }
}

/// The other process ends after somebody has asked for the end, and before the machine runs. The first
/// one is the reason.
#[test]
fn a_fault_after_the_end_was_asked_for_is_not_the_reason() {
    for is_prepared in [false, true] {
        let mut waiting = None;
        let guest = Options {
            is_prepared,
            ..Options::default()
        }
        .start_with(|machine, result| waiting = Some((machine, result)));
        guest.handle.end();
        guest.cut_and_wait();
        let (mut machine, result) = waiting.unwrap();
        thread::spawn(move || result.send(machine.run()));
        assert_requested(&guest.result);
        guest.assert_has_not_run();
        assert!(!guest.handle.has_continued());
    }
}

/// The other way round: the fault is the reason, although somebody asks for the end before the machine runs.
#[test]
fn a_fault_before_the_end_was_asked_for_is_the_reason() {
    for is_prepared in [false, true] {
        let mut waiting = None;
        let guest = Options {
            is_prepared,
            ..Options::default()
        }
        .start_with(|machine, result| waiting = Some((machine, result)));
        guest.cut_and_wait();
        guest.handle.end();
        let (mut machine, result) = waiting.unwrap();
        thread::spawn(move || result.send(machine.run()));
        let result = guest.result();
        assert!(
            matches!(result, Err(MachineError::VariablesFailed(_))),
            "{result:?}"
        );
        guest.assert_has_not_run();
        assert!(!guest.handle.has_continued());
    }
}

/// All of it at random moments. The guest itself checks that nothing runs too early.
#[test]
fn random_operations_before_the_answer() {
    let rounds = std::env::var("TIVISOR_STRESS_ROUNDS").map_or(60, |n| n.parse().unwrap());
    let mut counts = [0u32; 4];
    for round in 0..rounds {
        let mut random = random_numbers(round + 3440);
        let wait = Duration::from_micros(random() % 6000);
        let guest = Options {
            vcpus: [1, 4][round as usize % 2],
            is_paused: random().is_multiple_of(2),
            activate: Box::new(move |reply| {
                thread::sleep(wait);
                reply
            }),
            failure_timeout: Duration::MAX,
            ..Options::default()
        }
        .start();
        let handle = guest.handle.clone();
        for _ in 0..random() % 8 {
            thread::sleep(Duration::from_micros(random() % 1000));
            let limit = Duration::from_micros(random() % 4000);
            match random() % 5 {
                0 => drop(handle.reset()),
                1 | 2 => drop(handle.pause(limit)),
                _ => drop(handle.resume(limit)),
            }
        }
        match random() % 4 {
            0 => {
                counts[0] += 1;
                if handle.cancel_operations() {
                    let reads = guest.orders.reads.load(SeqCst);
                    thread::sleep(Duration::from_millis(10));
                    assert_eq!(guest.orders.reads.load(SeqCst), reads);
                }
                handle.end();
                assert_requested(&guest.result);
            }
            1 => {
                counts[1] += 1;
                guest.cut();
                guest.assert_failed();
                continue;
            }
            _ => {
                counts[2] += 1;
                wait_until("the VM is there", || {
                    handle.state() == VmState::Running || handle.resume(TIMEOUT).is_ok()
                });
                guest.assert_works();
                handle.end();
                assert_requested(&guest.result);
            }
        }
        counts[3] += u32::from(guest.orders.reads.load(SeqCst) == 0);
        guest.end();
    }
    println!("canceled, faults, worked, never ran: {counts:?}");
}
