//! What can happen at the same time as the start of a restored VM (S-L5).

use std::fs::File;
use std::os::fd::FromRawFd;
use std::sync::mpsc::{Receiver, channel};

use super::hook::{self, Point};
use super::pause::{assert_requested, image_with, run, wait_until};
use super::*;
use crate::clock::GuestTime;
use crate::restore::Restored;
use crate::save::SaveFiles;
use crate::saved::SavedState;
use crate::vmgenid::OnRestore;

const TIMEOUT: Duration = Duration::from_secs(120);

// Sends the letter `A` once after each start, and then the letter `b` forever.
machine_code!(
    letters,
    "mov edx, 0x3f8",
    "mov al, 0x41",
    "out dx, al",
    "mov al, 0x62",
    "1: out dx, al",
    "mov ecx, 1000",
    "2: pause",
    "dec ecx",
    "jnz 2b",
    "jmp 1b",
);

#[derive(Clone, Default)]
pub(super) struct Text(pub(super) Arc<Mutex<Vec<u8>>>);

impl Write for Text {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend(data);
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Text {
    pub(super) fn len(&self) -> usize {
        self.0.lock().unwrap().len()
    }

    /// How often a guest began from the kernel.
    fn starts(&self) -> usize {
        let text = self.0.lock().unwrap();
        text.iter().filter(|&&letter| letter == b'A').count()
    }
}

pub(super) fn letters_config(text: &Text) -> Config {
    let mut config = config(&image_with(letters()), b"");
    config.ram_allocation = RamAllocation::OnDemand;
    config.serial = Box::new(text.clone());
    config
}

pub(super) fn memory_file() -> File {
    // SAFETY: the name is a valid string, and the result is a new descriptor.
    unsafe {
        let fd = libc::memfd_create(c"saved".as_ptr(), libc::MFD_CLOEXEC);
        assert!(fd >= 0, "{}", io::Error::last_os_error());
        File::from_raw_fd(fd)
    }
}

fn saved_vm() -> (SavedState, File) {
    let [state, ram] = [(); 2].map(|()| memory_file());
    let text = Text::default();
    let machine = Machine::new(Host::open().unwrap(), letters_config(&text)).unwrap();
    let handle = machine.handle();
    let result = run(machine);
    wait_until("the guest runs", || text.len() > 10);
    let files = SaveFiles {
        state: &state,
        ram: &ram,
    };
    handle.save(&files, TIMEOUT, &|| false).unwrap();
    handle.end();
    assert_requested(&result);
    (SavedState::read_from_file(&state).unwrap(), ram)
}

struct Restoring {
    machine: Machine,
    text: Text,
    events: Receiver<(u64, Event)>,
    input: SerialInput,
}

fn restoring(waits: bool) -> Restoring {
    let (state, ram) = saved_vm();
    let text = Text::default();
    let mut config = letters_config(&text);
    let input = config.serial_input.clone();
    let (sender, events) = channel();
    config.on_event = Box::new(move |boot, event| {
        if !matches!(
            event,
            Event::HugePagesMissing(_) | Event::HugePagesUnknown(_)
        ) {
            let _ = sender.send((boot, event));
        }
    });
    let saved = SavedVm {
        state,
        ram: &ram,
        generation_id: OnRestore::New,
        waits,
        time: GuestTime::Saved,
    };
    let machine = Machine::restore(Host::open().unwrap(), config, saved, &|| false).unwrap();
    Restoring {
        machine,
        text,
        events,
        input,
    }
}

/// Runs the machine, and calls `act` when its thread reaches the point.
pub(super) fn run_with(
    mut machine: Machine,
    point: Point,
    act: impl FnOnce(&MachineHandle) + Send + 'static,
) -> Receiver<(Machine, Result<End, MachineError>)> {
    let (sender, result) = channel();
    thread::spawn(move || {
        let handle = machine.handle();
        hook::set(point, move || act(&handle));
        let result = machine.run();
        // The test can have failed already.
        let _ = sender.send((machine, result));
    });
    result
}

/// The machine, after the operator has ended it.
#[track_caller]
pub(super) fn ended(result: &Receiver<(Machine, Result<End, MachineError>)>) -> Machine {
    let (machine, result) = result.recv_timeout(TIMEOUT).unwrap();
    assert_eq!(result.unwrap(), End::Requested);
    machine
}

/// The guest that continues is not the new one that somebody wants who asks for a reset.
#[test]
fn a_reset_during_the_start_is_not_lost() {
    for point in [Point::Starting, Point::Announced] {
        let Restoring {
            machine,
            text,
            events,
            ..
        } = restoring(false);
        let handle = machine.handle();
        let result = run_with(machine, point, |handle| {
            assert_eq!(handle.state(), VmState::Running);
            assert_eq!(handle.reset(), Ok(1));
            assert_eq!(handle.reset(), Ok(1));
        });
        wait_until("the next VM runs", || text.len() > 10);
        assert_eq!(handle.status().boot, 1);
        handle.end();
        ended(&result);
        // The saved guest has done nothing, or the letter would not be the first.
        assert_eq!(text.0.lock().unwrap()[0], b'A');
        assert_eq!(text.starts(), 1);
        let events: Vec<_> = events.try_iter().collect();
        let is_expected = matches!(
            &events[..],
            [
                (0, Event::Restored(_)),
                (0, Event::NewGenerationId(_)),
                (0, Event::Started { paused: false, .. }),
                (1, Event::Reset(ResetReason::Operator)),
                (1, Event::Started { paused: false, .. }),
            ]
        );
        assert!(is_expected, "{point:?}: {events:?}");
    }
}

#[test]
fn an_end_during_the_start_lets_no_guest_run() {
    for point in [Point::Starting, Point::Announced] {
        let Restoring { machine, text, .. } = restoring(false);
        let result = run_with(machine, point, |handle| {
            handle.end();
            // The end is more important.
            assert_eq!(handle.reset(), Err(OperationError::Ended));
        });
        let machine = ended(&result);
        // A new start would not be what the operator has given up.
        let error = run(machine).recv_timeout(TIMEOUT).unwrap().unwrap_err();
        assert!(matches!(error, MachineError::SavedVmIsGone), "{error}");
        assert_eq!(text.len(), 0);
    }
}

/// Runs a VM that waits, and resumes it. At the point, `act` is called.
fn resume_and(
    point: Point,
    act: impl FnOnce(&MachineHandle) + Send + 'static,
) -> (Result<(), OperationError>, Text) {
    let Restoring { machine, text, .. } = restoring(true);
    let handle = machine.handle();
    let result = run_with(machine, point, act);
    wait_until("the VM waits", || handle.state() == VmState::Prepared);
    let resumed = handle.resume(TIMEOUT);
    ended(&result);
    (resumed, text)
}

/// The VM is reset before it continues, so its devices do nothing. But the next one runs, and also
/// ends, before the thread that resumes the VM looks for it.
#[test]
fn whoever_resumes_a_vm_learns_that_the_next_one_has_run() {
    let Restoring { machine, text, .. } = restoring(true);
    let handle = machine.handle();
    let result = run_with(machine, Point::Announced, |handle| {
        assert_eq!(handle.reset(), Ok(1));
    });
    wait_until("the VM waits", || handle.state() == VmState::Prepared);
    let for_hook = handle.clone();
    let for_look = text.clone();
    hook::set(Point::ResumeWanted, move || {
        wait_until("the next VM runs", || for_look.len() > 10);
        assert!(for_hook.end());
        wait_until("the machine ends", || {
            matches!(for_hook.0.lock().phase, Phase::Finished)
        });
    });
    let interrupted = Err(OperationError::ResumeInterrupted);
    assert_eq!(handle.resume(TIMEOUT), interrupted);
    ended(&result);
    assert_eq!(text.starts(), 1);
}

/// Until the devices continue, nothing is lost with the VM. After that, only the guest can end it
/// without a loss, although it has not executed anything yet.
#[test]
fn only_the_guest_ends_a_restored_vm_whose_devices_have_continued() {
    for point in [Point::Starting, Point::Announced] {
        let (resumed, text) = resume_and(point, |handle| {
            assert!(!handle.cancel_operations());
            assert!(!handle.end_unless_started());
        });
        assert_eq!(resumed, Err(OperationError::Ended), "{point:?}");
        assert_eq!(text.len(), 0);
    }
    let (resumed, text) = resume_and(Point::Restored, |handle| {
        assert!(!handle.cancel_operations());
        assert!(handle.end_unless_started());
        // Whoever asks the guest tries it again until there is one that can react. Others can rely
        // on that as soon as the VM has started.
        assert!(!handle.has_started());
        assert_eq!(handle.ask_to_turn_off(), Err(PowerButtonError::Starting));
        assert!(!handle.0.lock().end);
        assert!(handle.end());
    });
    assert_eq!(resumed, Err(OperationError::ResumeInterrupted));
    assert_eq!(text.len(), 0);
}

/// There is no moment when the VM could be reset, or when somebody who wants to pause it blocks
/// those who resume it.
#[test]
fn a_vm_is_prepared_from_the_beginning() {
    let Restoring {
        machine,
        text,
        events,
        ..
    } = restoring(true);
    let handle = machine.handle();
    let result = run_with(machine, Point::Begun, |handle| {
        let refused = OperationError::NotAllowed(VmState::Prepared);
        assert_eq!(handle.reset(), Err(refused.clone()));
        // This thread must not pause a VM.
        let pausing = handle.clone();
        let paused = thread::spawn(move || pausing.pause(TIMEOUT)).join();
        assert_eq!(paused.unwrap(), Err(refused));
        // This is not lost.
        let resuming = handle.clone();
        thread::spawn(move || resuming.resume(TIMEOUT));
        wait_until("the VM continues", || continues(handle));
    });
    wait_until("the guest runs", || text.len() > 10);
    handle.end();
    ended(&result);
    assert_eq!(text.starts(), 0);
    assert!(events.try_iter().all(|(boot, _)| boot == 0));
}

/// As for any other VM, the pause then comes before the first instruction.
#[test]
fn a_pause_during_the_start_stops_the_guest_before_it_continues() {
    let Restoring {
        machine,
        text,
        events,
        ..
    } = restoring(false);
    let handle = machine.handle();
    let result = paused_during_the_start(machine);
    assert_eq!(text.len(), 0);
    handle.resume(TIMEOUT).unwrap();
    wait_until("the guest runs", || text.len() > 10);
    handle.end();
    ended(&result);
    assert_eq!(text.starts(), 0);
    let events: Vec<_> = events.try_iter().map(|(_, event)| event).collect();
    let is_expected = matches!(
        &events[..],
        [
            Event::Restored(_),
            Event::NewGenerationId(_),
            Event::Started { paused: false, .. },
            Event::Paused,
            Event::Resumed,
        ]
    );
    assert!(is_expected, "{events:?}");
}

/// Pauses the VM before its guest can continue, and returns when it is paused.
pub(super) fn paused_during_the_start(
    machine: Machine,
) -> Receiver<(Machine, Result<End, MachineError>)> {
    let handle = machine.handle();
    let (sender, paused) = channel();
    let result = run_with(machine, Point::Starting, move |handle| {
        let pausing = handle.clone();
        thread::spawn(move || sender.send(pausing.pause(TIMEOUT)));
        wait_until("the pause begins", || handle.0.lock().hold == Hold::Wanted);
    });
    assert_eq!(paused.recv_timeout(TIMEOUT), Ok(Ok(())));
    assert_eq!(handle.state(), VmState::Paused);
    result
}

/// The operator gives the saved guest up here too, but only after the start.
#[test]
fn an_end_during_the_first_pause_lets_no_guest_run() {
    let Restoring { machine, text, .. } = restoring(false);
    let handle = machine.handle();
    let result = paused_during_the_start(machine);
    handle.end();
    let mut machine = ended(&result);
    for _ in 0..2 {
        let result = run_with(machine, Point::Begun, |_| {});
        let result = result.recv_timeout(TIMEOUT);
        let error;
        (machine, error) = result.expect("no guest runs");
        let error = error.unwrap_err();
        assert!(matches!(error, MachineError::SavedVmIsGone), "{error}");
    }
    assert_eq!(text.len(), 0);
}

/// Whoever asks for a reset wants a new guest, so it is not lost with the saved one. Before that,
/// the guest has either run or not.
#[test]
fn a_machine_can_be_used_again_after_a_reset() {
    for has_run in [false, true] {
        let Restoring { machine, text, .. } = restoring(false);
        let handle = machine.handle();
        let result = paused_during_the_start(machine);
        if has_run {
            handle.resume(TIMEOUT).unwrap();
            wait_until("the saved guest runs", || text.len() > 10);
            handle.pause(TIMEOUT).unwrap();
        }
        assert_eq!(handle.reset(), Ok(1));
        wait_until("the next VM is paused", || {
            let state = handle.0.lock();
            state.statistics.count == 1 && state.announced_vcpus().is_some()
        });
        handle.end();
        let machine = ended(&result);
        assert_eq!(text.starts(), 0);
        let result = run(machine);
        wait_until("a new guest runs", || text.starts() == 1);
        handle.end();
        assert_requested(&result);
    }
}

/// The saved guest has done something, so another start is like one after a power off.
#[test]
fn a_machine_can_be_used_again_after_the_guest_has_run() {
    let Restoring { machine, text, .. } = restoring(false);
    let handle = machine.handle();
    let result = paused_during_the_start(machine);
    handle.resume(TIMEOUT).unwrap();
    wait_until("the saved guest runs", || text.len() > 10);
    handle.pause(TIMEOUT).unwrap();
    handle.end();
    let machine = ended(&result);
    assert_eq!(text.starts(), 0);
    let result = run(machine);
    wait_until("a new guest runs", || text.starts() == 1);
    handle.end();
    assert_requested(&result);
}

/// A machine whose restored VM waits, but that no thread runs.
fn prepared() -> MachineHandle {
    let phase = Phase::Prepared { continues: false };
    let shared = Shared::new(phase, Arc::default(), RamStatus::default());
    shared.lock().ids = vec![0, 1];
    MachineHandle(shared)
}

fn continues(handle: &MachineHandle) -> bool {
    matches!(handle.0.lock().phase, Phase::Prepared { continues: true })
}

/// Nobody can resume a VM twice, or do anything else, until it runs.
#[test]
fn only_one_thread_resumes_a_prepared_vm() {
    let handle = prepared();
    let resuming = handle.clone();
    let first = thread::spawn(move || resuming.resume(Duration::MAX));
    wait_until("the VM continues", || continues(&handle));
    assert_eq!(handle.status().activity, Some(Activity::Resuming));
    for result in [handle.resume(TIMEOUT), handle.pause(TIMEOUT)] {
        assert_eq!(result, Err(OperationError::Busy));
    }
    handle.end();
    assert_eq!(first.join().unwrap(), Err(OperationError::Ended));
}

/// The VM is not as before, because nobody can take the request back.
#[test]
fn a_prepared_vm_can_continue_after_the_time_is_over() {
    let handle = prepared();
    let late = Err(OperationError::ResumedLate(vec![0, 1]));
    assert_eq!(handle.resume(Duration::from_millis(1)), late);
    assert!(continues(&handle));
    let refused = OperationError::NotAllowed(VmState::Prepared);
    assert_eq!(handle.pause(TIMEOUT), Err(refused));
}

/// It was reset, and no other VM can follow. That is decided before the machine has a result, and the
/// result can come between two looks at it.
#[test]
fn a_prepared_vm_without_a_next_one_is_not_late() {
    // The guest or a device has only run in the second case.
    for (has_continued, error) in [
        (false, OperationError::Ended),
        (true, OperationError::ResumeInterrupted),
    ] {
        let handle = prepared();
        let for_hook = handle.clone();
        hook::set(Point::ResumeWanted, move || {
            let mut state = for_hook.0.lock();
            state.next_vm_failed = true;
            state.has_continued = has_continued;
        });
        assert_eq!(handle.resume(Duration::from_millis(1)), Err(error));

        let operation = Operation::begin(&handle.0, Action::Resume).unwrap();
        let mut state = handle.0.lock();
        state.next_vm_failed = false;
        let late = OperationError::ResumedLate(state.ids.clone());
        assert_eq!(operation.resumed_late(&state), late);
        state.phase = Phase::Finished;
        let interrupted = OperationError::ResumeInterrupted;
        assert_eq!(operation.resumed_late(&state), interrupted);
        drop(state);
    }
}

/// Before somebody wants the VM to continue, the guest never runs. After that, nobody can stop it.
#[test]
fn a_cancellation_does_not_stop_a_restored_vm_that_continues() {
    let handle = prepared();
    assert!(handle.cancel_operations());
    assert_eq!(handle.resume(TIMEOUT), Err(OperationError::Canceled));
    assert!(!continues(&handle));

    let handle = prepared();
    let resuming = handle.clone();
    let resume = thread::spawn(move || resuming.resume(Duration::from_millis(300)));
    wait_until("the VM continues", || continues(&handle));
    assert!(!handle.cancel_operations());
    let late = Err(OperationError::ResumedLate(vec![0, 1]));
    assert_eq!(resume.join().unwrap(), late);
}

/// The event tells what a log needs.
#[test]
fn the_event_belongs_to_the_saved_data() {
    let (state, ram) = saved_vm();
    let id = state.id;
    let (sender, events) = channel::<Restored>();
    let mut config = letters_config(&Text::default());
    config.on_event = Box::new(move |_, event| {
        if let Event::Restored(restored) = event {
            sender.send(*restored).unwrap();
        }
    });
    let saved = SavedVm {
        state,
        ram: &ram,
        generation_id: OnRestore::New,
        waits: false,
        time: GuestTime::Saved,
    };
    let machine = Machine::restore(Host::open().unwrap(), config, saved, &|| false).unwrap();
    let handle = machine.handle();
    let result = run(machine);
    assert_eq!(events.recv_timeout(TIMEOUT).unwrap().id, id);
    handle.end();
    assert_requested(&result);
}

fn assert_takes_nothing(input: &SerialInput) {
    assert!(!input.wait(Duration::ZERO));
    assert_eq!(input.send(b"x"), 0);
}

fn assert_takes_a_byte(input: &SerialInput) {
    assert!(input.wait(TIMEOUT));
    assert_eq!(input.send(b"x"), 1);
}

/// Keeps the UART of the VM. Without it, the input would take nothing for that reason alone.
fn source(handle: &MachineHandle) -> Option<Arc<Source>> {
    match &handle.0.lock().phase {
        Phase::Running { source, .. } => Some(Arc::clone(source)),
        _ => None,
    }
}

/// What a VM takes that never runs its guest would be lost.
#[test]
fn a_vm_takes_no_input_until_nothing_can_prevent_its_start() {
    for is_restored in [false, true] {
        for point in [Point::Begun, Point::Starting, Point::Announced] {
            let (machine, input) = if is_restored {
                let Restoring { machine, input, .. } = restoring(false);
                (machine, input)
            } else {
                let config = letters_config(&Text::default());
                let input = config.serial_input.clone();
                let machine = Machine::new(Host::open().unwrap(), config).unwrap();
                (machine, input)
            };
            let sender = input.clone();
            let (ends, had) = channel();
            let result = run_with(machine, point, move |handle| {
                assert_takes_nothing(&sender);
                ends.send(source(handle)).unwrap();
                handle.end();
            });
            let machine = ended(&result);
            let source = had.recv().unwrap();
            assert_eq!(source.is_some(), point != Point::Begun);
            assert_takes_nothing(&input);
            drop(source);
            if !is_restored {
                // The next VM gets it.
                let handle = machine.handle();
                let result = run(machine);
                assert_takes_a_byte(&input);
                handle.end();
                assert_requested(&result);
            }
        }
    }
}

/// The devices can fail, at first and after each reset.
#[test]
fn a_vm_takes_no_input_while_it_is_built() {
    let text = Text::default();
    let mut config = letters_config(&text);
    let input = config.serial_input.clone();
    let (sender, builds) = channel();
    let while_built = input.clone();
    config.add_devices = Box::new(move |_, _, _| {
        assert_takes_nothing(&while_built);
        sender.send(()).unwrap();
        Ok(())
    });
    let machine = Machine::new(Host::open().unwrap(), config).unwrap();
    let handle = machine.handle();
    assert_takes_nothing(&input);
    let result = run(machine);
    for boot in 1..=4 {
        wait_until("the guest runs", || text.starts() == boot);
        assert_takes_a_byte(&input);
        if boot < 4 {
            assert_eq!(handle.reset(), Ok(boot as u64));
        }
    }
    handle.end();
    assert_requested(&result);
    assert_eq!(builds.try_iter().count(), 4);
}

/// The guest reads it when it continues. A save has it too.
#[test]
fn a_vm_that_is_paused_from_the_beginning_takes_input() {
    for is_reset in [false, true] {
        let Restoring { machine, input, .. } = restoring(false);
        let handle = machine.handle();
        let result = paused_during_the_start(machine);
        if is_reset {
            assert_eq!(handle.reset(), Ok(1));
            wait_until("the next VM is paused", || {
                let state = handle.0.lock();
                state.statistics.count == 1 && state.announced_vcpus().is_some()
            });
        }
        assert_takes_a_byte(&input);
        let [state, ram] = [(); 2].map(|()| memory_file());
        let files = SaveFiles {
            state: &state,
            ram: &ram,
        };
        handle.save(&files, TIMEOUT, &|| false).unwrap();
        handle.end();
        ended(&result);
        let saved = SavedState::read_from_file(&state).unwrap();
        assert_eq!(saved.contents.serial.received, b"x");
    }
}

/// What it took would be neither in the saved state nor reach the guest.
#[test]
fn a_saved_vm_takes_nothing_while_it_ends() {
    let text = Text::default();
    let config = letters_config(&text);
    let input = config.serial_input.clone();
    let machine = Machine::new(Host::open().unwrap(), config).unwrap();
    let handle = machine.handle();
    let result = run(machine);
    wait_until("the guest runs", || text.len() > 10);
    // Until the save, it has a place.
    assert!(input.wait(TIMEOUT));
    let [state, ram] = [(); 2].map(|()| memory_file());
    let files = SaveFiles {
        state: &state,
        ram: &ram,
    };
    handle.save(&files, TIMEOUT, &|| false).unwrap();
    let source = source(&handle);
    assert!(source.is_some());
    handle.end();
    assert_requested(&result);
    // If the end had let the input continue, it would take something until its UART is gone.
    assert_takes_nothing(&input);
    drop(source);
}
