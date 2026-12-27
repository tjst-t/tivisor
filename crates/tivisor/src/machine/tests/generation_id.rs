//! Who can change the VM Generation ID, and when (S-A7).

use std::fs::File;
use std::sync::mpsc::{Receiver, channel};

use super::hook::{self, Point};
use super::pause::{assert_requested, image_with, run, wait_until};
use super::restore::{Text, ended, letters_config, memory_file, run_with};
use super::*;
use crate::clock::GuestTime;
use crate::save::{SaveError, SaveFiles};
use crate::saved::SavedState;
use crate::vmgenid::OnRestore;

const TIMEOUT: Duration = Duration::from_secs(120);
/// All steps of a save during which the VM exists.
const DURING_SAVE: [Point; 7] = [
    Point::PauseWanted,
    Point::VcpusPaused,
    Point::ClocksRead,
    Point::DevicesStopped,
    Point::VcpusRead,
    Point::DevicesRead,
    Point::Written,
];

fn id(byte: u8) -> GenerationId {
    GenerationId::from_bytes([byte; 16])
}

/// The VM Generation IDs of the events, with the number of the VM.
fn new_ids(config: &mut Config) -> Receiver<(u64, GenerationId)> {
    let (sender, ids) = channel();
    config.on_event = Box::new(move |boot, event| {
        if let Event::NewGenerationId(id) = event {
            let _ = sender.send((boot, id));
        }
    });
    ids
}

/// The value that the guest finds, and whether an event is there that it has not noticed.
fn seen_by_guest(handle: &MachineHandle) -> (GenerationId, bool) {
    let state = handle.0.lock();
    let Phase::Running { source, .. } = &state.phase else {
        panic!("there is no VM");
    };
    let is_raised = source.power.state().general.status != 0;
    (vmgenid::get(&source.vm).unwrap(), is_raised)
}

fn save(handle: &MachineHandle, files: &[File; 2]) -> Result<(), SaveError> {
    let [state, ram] = files;
    handle
        .save(&SaveFiles { state, ram }, TIMEOUT, &|| false)
        .map(drop)
}

/// A guest that ignores the notification, and the event about its first value.
fn running(given: Option<GenerationId>) -> (Machine, Text, Receiver<(u64, GenerationId)>) {
    let text = Text::default();
    let mut config = letters_config(&text);
    config.generation_id = given;
    let ids = new_ids(&mut config);
    let machine = Machine::new(Host::open().unwrap(), config).unwrap();
    (machine, text, ids)
}

/// Otherwise the data could have the new value, but not that the guest has to look at it.
#[test]
fn a_save_and_a_change_exclude_each_other() {
    let (machine, text, ids) = running(Some(id(1)));
    let handle = machine.handle();
    let result = run(machine);
    wait_until("the guest runs", || text.len() > 10);
    let files = [memory_file(), memory_file()];
    for point in DURING_SAVE {
        let (sender, answer) = channel();
        let for_hook = handle.clone();
        hook::set(point, move || {
            let change = for_hook.change_generation_id(id(2));
            sender.send((change, for_hook.generation_id())).unwrap();
        });
        save(&handle, &files).unwrap();
        let expected = (Err(OperationError::Busy), id(1));
        assert_eq!(answer.try_recv(), Ok(expected), "{point:?}");
        assert_eq!(seen_by_guest(&handle), (id(1), false), "{point:?}");
        let state = SavedState::read_from_file(&files[0]).unwrap();
        assert_eq!(state.contents.power.general.status, 0, "{point:?}");
        handle.resume(TIMEOUT).unwrap();
    }
    // A save after the change has both.
    handle.change_generation_id(id(2)).unwrap();
    save(&handle, &files).unwrap();
    let state = SavedState::read_from_file(&files[0]).unwrap();
    assert_eq!(state.contents.power.general.status, 1);
    // The files are complete now, so this VM can be changed, although it is paused.
    handle.change_generation_id(id(3)).unwrap();
    assert_eq!(seen_by_guest(&handle), (id(3), true));
    handle.end();
    assert_requested(&result);
    let ids: Vec<_> = ids.try_iter().collect();
    assert_eq!(ids, [(0, id(2)), (0, id(3))]);

    // Also if the restore itself changes nothing.
    for (choice, new) in [(OnRestore::Keep, id(2)), (OnRestore::Set(id(4)), id(4))] {
        assert_eq!(seen_at_restore(&files, choice), (new, true), "{choice:?}");
    }
}

/// What a guest finds that is restored and has not executed anything yet.
fn seen_at_restore([state, ram]: &[File; 2], generation_id: OnRestore) -> (GenerationId, bool) {
    let text = Text::default();
    let saved = SavedVm {
        state: SavedState::read_from_file(state).unwrap(),
        ram,
        generation_id,
        waits: false,
        time: GuestTime::Saved,
    };
    let host = Host::open().unwrap();
    let machine = Machine::restore(host, letters_config(&text), saved, &|| false).unwrap();
    let (sender, seen) = channel();
    let result = run_with(machine, Point::Restored, move |handle| {
        sender.send((seen_by_guest(handle), text.len())).unwrap();
        handle.end();
    });
    let (seen, len) = seen.recv_timeout(TIMEOUT).unwrap();
    assert_eq!(len, 0);
    ended(&result);
    seen
}

/// A guest that runs before the notification could use the same random numbers as another one.
#[test]
fn a_restored_guest_is_told_before_it_runs() {
    let (machine, text, _ids) = running(Some(id(1)));
    let handle = machine.handle();
    let result = run(machine);
    wait_until("the guest runs", || text.len() > 10);
    let files = [memory_file(), memory_file()];
    save(&handle, &files).unwrap();
    handle.end();
    assert_requested(&result);
    let (new, is_told) = seen_at_restore(&files, OnRestore::New);
    assert!(is_told);
    assert_ne!(new, id(1));
    // There is nothing to tell.
    assert_eq!(seen_at_restore(&files, OnRestore::Keep), (id(1), false));
}

// Resets the VM when the first byte of the VM Generation ID changes from 1 to 2, and waits
// otherwise. Prints a letter when it has seen the 1. The next VM has 2 from the beginning.
machine_code!(
    resets_at_a_change,
    "1: cmp byte ptr [0xdf010], 1",
    "jne 1b",
    "mov dx, 0x3f8",
    "mov al, 0x41",
    "out dx, al",
    "2: cmp byte ptr [0xdf010], 2",
    "jne 2b",
    "mov dx, 0xcf9",
    "mov al, 6",
    "out dx, al",
    "3: hlt",
    "jmp 3b",
);

/// The next VM has the new value, so whoever stores it must learn of it.
#[test]
fn the_event_is_not_lost_when_the_guest_resets_the_vm() {
    let mut config = config(&image_with(resets_at_a_change()), b"");
    let text = Text::default();
    config.serial = Box::new(text.clone());
    config.generation_id = Some(id(1));
    let ids = new_ids(&mut config);
    let machine = Machine::new(Host::open().unwrap(), config).unwrap();
    let handle = machine.handle();
    let result = run(machine);
    wait_until("the guest has seen the first value", || text.len() == 1);
    let (source, ending) = {
        let state = handle.0.lock();
        let Phase::Running { source, .. } = &state.phase else {
            panic!("there is no VM");
        };
        let progress = state.progress.as_ref().unwrap();
        (Arc::clone(source), Arc::clone(&progress.ending))
    };
    thread::scope(|scope| {
        // The change is accepted, but not complete. The guest sees the value and asks for the
        // reset, so nobody handles the event.
        let hold = source.power.hold();
        let change = scope.spawn(|| handle.change_generation_id(id(2)));
        wait_until("the control thread ends", || ending.control().is_some());
        drop(hold);
        assert_eq!(change.join().unwrap(), Ok(()));
    });
    drop(source);
    wait_until("the next VM runs", || {
        let status = handle.status();
        status.boot == 1 && !status.vcpus.is_empty()
    });
    assert_eq!(seen_by_guest(&handle), (id(2), false));
    assert_eq!(ids.try_iter().collect::<Vec<_>>(), [(0, id(2))]);
    handle.end();
    assert_requested(&result);
    assert_eq!(ids.try_iter().count(), 0);
}

/// Two at the same time could leave a mixture of both values.
#[test]
fn a_change_waits_for_another_one() {
    let (machine, text, ids) = running(Some(id(1)));
    let handle = machine.handle();
    let result = run(machine);
    wait_until("the guest runs", || text.len() > 10);
    let source = {
        let state = handle.0.lock();
        let Phase::Running { source, .. } = &state.phase else {
            panic!("there is no VM");
        };
        Arc::clone(source)
    };
    thread::scope(|scope| {
        // The first change has to wait in its middle.
        let hold = source.power.hold();
        let first = scope.spawn(|| handle.change_generation_id(id(2)));
        let value = || vmgenid::get(&source.vm).unwrap();
        wait_until("the first change has begun", || value() == id(2));
        let (sender, begins) = channel();
        let change = &handle;
        let second = scope.spawn(move || {
            sender.send(()).unwrap();
            change.change_generation_id(id(3))
        });
        begins.recv().unwrap();
        // Nothing is expected here, so a slow host cannot make this fail.
        thread::sleep(Duration::from_millis(200));
        let seen = value();
        drop(hold);
        assert_eq!(first.join().unwrap(), Ok(()));
        assert_eq!(second.join().unwrap(), Ok(()));
        assert_eq!(seen, id(2), "the second change did not wait");
        assert_eq!(value(), id(3));
    });
    drop(source);
    assert_eq!(handle.generation_id(), id(3));
    handle.end();
    assert_requested(&result);
    let ids: Vec<_> = ids.try_iter().collect();
    assert_eq!(ids, [(0, id(2)), (0, id(3))]);
}

#[test]
fn a_change_needs_a_vm_that_does_not_start_or_end() {
    let (machine, text, ids) = running(None);
    let handle = machine.handle();
    let first = handle.generation_id();
    let refused = |state| Err(OperationError::NotAllowed(state));
    let change = |handle: &MachineHandle| handle.change_generation_id(id(2));
    assert_eq!(change(&handle), refused(VmState::NotStarted));
    let (sender, answers) = channel();
    let result = run_with(machine, Point::Starting, move |handle| {
        sender.send(change(handle)).unwrap();
    });
    assert_eq!(
        answers.recv_timeout(TIMEOUT),
        Ok(Err(OperationError::Busy)),
        "the value of the event would not be the last one"
    );
    wait_until("the guest runs", || text.len() > 10);
    // The next VM has the value of the last change.
    change(&handle).unwrap();
    assert_eq!(seen_by_guest(&handle), (id(2), true));
    handle.reset().unwrap();
    wait_until("the next VM runs", || {
        let status = handle.status();
        status.boot == 1 && !status.vcpus.is_empty()
    });
    // It is as after a start, so there is nothing to notice.
    assert_eq!(seen_by_guest(&handle), (id(2), false));
    assert_eq!(handle.generation_id(), id(2));
    handle.end();
    let (mut machine, end) = result.recv_timeout(TIMEOUT).unwrap();
    assert_eq!(end.unwrap(), End::Requested);
    assert_eq!(change(&handle), refused(VmState::Ended));
    // Also after the power was off.
    machine.wait_until_unused(TIMEOUT).unwrap();
    let result = run(machine);
    wait_until("the VM runs again", || {
        handle.status().state == VmState::Running
    });
    wait_until("the VM is there", || !handle.status().vcpus.is_empty());
    assert_eq!(seen_by_guest(&handle), (id(2), false));
    handle.end();
    assert_eq!(change(&handle), Err(OperationError::Ended));
    assert_requested(&result);
    // Each value is told once.
    let ids: Vec<_> = ids.try_iter().collect();
    assert_eq!(ids, [(0, first), (0, id(2))]);
}

/// The value that a failed attempt could have shown to somebody is never used again.
#[test]
fn each_attempt_to_restore_has_another_value() {
    let (machine, text, _ids) = running(Some(id(1)));
    let handle = machine.handle();
    let result = run(machine);
    wait_until("the guest runs", || text.len() > 10);
    let files = [memory_file(), memory_file()];
    save(&handle, &files).unwrap();
    handle.end();
    assert_requested(&result);
    let state = SavedState::read_from_file(&files[0]).unwrap();

    let attempt = |generation_id, fails: bool| {
        let (sender, found) = channel();
        let mut config = letters_config(&Text::default());
        let ids = new_ids(&mut config);
        // Not used, because the guest is not a new one.
        config.generation_id = Some(id(9));
        config.add_devices = Box::new(move |vm, _, _| {
            // The RAM is complete now, but nothing else.
            let _ = sender.send(vmgenid::get(vm).unwrap());
            if fails {
                Err("no device".into())
            } else {
                Ok(())
            }
        });
        let saved = SavedVm {
            state: state.clone(),
            ram: &files[1],
            generation_id,
            waits: true,
            time: GuestTime::Saved,
        };
        let machine = Machine::restore(Host::open().unwrap(), config, saved, &|| false);
        assert_eq!(machine.is_err(), fails);
        (found.recv().unwrap(), machine.ok(), ids)
    };
    let (first, ..) = attempt(OnRestore::New, true);
    let (second, machine, ids) = attempt(OnRestore::New, false);
    let (third, ..) = attempt(OnRestore::New, false);
    let values = [id(1), id(9), first, second, third];
    for (i, value) in values.iter().enumerate() {
        assert!(!values[..i].contains(value), "{values:?}");
    }
    assert_eq!(attempt(OnRestore::Keep, false).0, id(1));
    assert_eq!(attempt(OnRestore::Set(id(5)), false).0, id(5));

    // The guest would not notice this one, and the caller does not know that.
    let mut config = letters_config(&Text::default());
    config.add_devices = Box::new(|_, _, _| panic!("the value is wrong"));
    let saved = SavedVm {
        state: state.clone(),
        ram: &files[1],
        generation_id: OnRestore::Set(id(1)),
        waits: true,
        time: GuestTime::Saved,
    };
    let error = Machine::restore(Host::open().unwrap(), config, saved, &|| false).unwrap_err();
    let text = error.to_string();
    assert!(text.contains(&id(1).to_string()), "{text}");
    assert!(text.contains("would not notice"), "{text}");

    // Until it continues, nobody else can decide something else.
    let machine = machine.unwrap();
    let handle = machine.handle();
    assert_eq!(handle.generation_id(), second);
    let result = run(machine);
    wait_until("it waits", || handle.state() == VmState::Prepared);
    assert_eq!(
        handle.change_generation_id(id(6)),
        Err(OperationError::NotAllowed(VmState::Prepared))
    );
    assert_eq!(ids.try_iter().count(), 0);
    handle.resume(TIMEOUT).unwrap();
    assert_eq!(seen_by_guest(&handle), (second, true));
    handle.end();
    assert_requested(&result);
    assert_eq!(ids.try_iter().collect::<Vec<_>>(), [(0, second)]);
}

/// As a VM without firmware. `tests/uefi.rs` has a guest that finds the value.
#[test]
fn a_vm_with_firmware_has_a_value_from_the_start() {
    let image = vec![0xf4; Firmware::IMAGE_SIZE as usize];
    let boot = BootSource::Firmware(Firmware::new(image));
    let topology = Topology::one_package(1);
    let mut config = Config::new(topology, 256 << 20, boot, Duration::ZERO);
    let ids = new_ids(&mut config);
    let machine = Machine::new(Host::open().unwrap(), config).unwrap();
    let handle = machine.handle();
    let first = handle.generation_id();
    assert_ne!(first, id(0));
    let result = run(machine);
    wait_until("the VM runs", || handle.has_started());
    assert_eq!(seen_by_guest(&handle), (first, false));
    handle.change_generation_id(id(2)).unwrap();
    assert_eq!(seen_by_guest(&handle), (id(2), true));
    handle.end();
    assert_requested(&result);
    let ids: Vec<_> = ids.try_iter().map(|(_, id)| id).collect();
    assert_eq!(ids, [first, id(2)]);
}
