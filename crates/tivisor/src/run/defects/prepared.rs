//! How a restored VM ends that waits before it continues. No command restores a VM yet, so the test
//! does what the main thread and the thread for signals do.

use std::fs::File;
use std::os::fd::FromRawFd;

use tivisor::api::{Operator, Vm};
use tivisor::clock::GuestTime;
use tivisor::linux::Kernel;
use tivisor::machine::{Activity, End, OperationError, PowerButtonError, SavedVm, VmState};
use tivisor::save::SaveFiles;
use tivisor::saved::SavedState;
use tivisor::vmgenid::OnRestore;

use super::*;
use crate::run::end::finish;

fn memory_file() -> File {
    // SAFETY: the name is a valid string, and the result is a new descriptor.
    unsafe {
        let fd = libc::memfd_create(c"saved".as_ptr(), libc::MFD_CLOEXEC);
        assert!(fd >= 0, "{}", io::Error::last_os_error());
        File::from_raw_fd(fd)
    }
}

fn config() -> Config {
    let boot = BootSource::Kernel(Kernel::new(boot::bzimage(only_wait())));
    Config::new(Topology::one_package(1), 32 << 20, boot, Duration::ZERO)
}

fn save(files: &SaveFiles) {
    let mut machine = Machine::new(Host::open().unwrap(), config()).unwrap();
    let handle = machine.handle();
    let thread = thread::spawn(move || machine.run().unwrap());
    let start = Instant::now();
    while !handle.has_started() {
        assert!(start.elapsed() < TIMEOUT);
        thread::sleep(Duration::from_millis(1));
    }
    handle.save(files, TIMEOUT, &|| false).unwrap();
    handle.end();
    assert_eq!(thread.join().unwrap(), End::Requested);
}

/// Returns the exit code and the messages.
fn end_prepared(state: SavedState, ram: &File, by_signal: bool) -> (Option<u8>, String) {
    let saved = SavedVm {
        state,
        ram,
        generation_id: OnRestore::New,
        waits: true,
        time: GuestTime::Saved,
    };
    let host = Host::open().unwrap();
    let mut machine = Machine::restore(host, config(), saved, &|| false).unwrap();
    let handle = machine.handle();
    let (reader, writer) = io::pipe().unwrap();
    let messages = Output::new(writer, Format::Raw, Line::default(), None).unwrap();
    let interruption = Arc::<Mutex<Interruption>>::default();
    {
        let mut shared = lock(&interruption);
        shared.machine = Some(handle.clone());
        // The guest has a disk, but it cannot react.
        shared.asks_guest = true;
    }
    let source = Source::for_test(Arc::clone(&interruption), messages.clone());
    let state = || match source.status().vm {
        Vm::Created(vm) => (vm.state, vm.activity),
        Vm::Creating => panic!("there is a VM"),
    };
    let main = thread::spawn(move || machine.run().map_err(|e| e.to_string()));
    let start = Instant::now();
    while state() != (VmState::Prepared, None) {
        assert!(start.elapsed() < TIMEOUT, "{:?}", state());
        thread::sleep(Duration::from_millis(1));
    }
    if by_signal {
        assert!(!lock(&interruption).signal(libc::SIGTERM, &messages));
        assert!(!lock(&interruption).is_waiting());
    } else {
        source.terminate();
    }
    let after = state();
    assert!(
        [
            (VmState::Prepared, Some(Activity::Ending)),
            (VmState::Ended, None)
        ]
        .contains(&after),
        "{after:?}"
    );
    let result = main.join().unwrap();
    lock(&interruption).report_end(&handle, result, &messages);
    let code = finish(&interruption, None, &messages, TIMEOUT);
    // The thread for the messages keeps the pipe open.
    let mut text = [0; 4096];
    let length = (&reader).read(&mut text).unwrap();
    (code, String::from_utf8_lossy(&text[..length]).into_owned())
}

#[test]
fn a_prepared_vm_ends_at_once_and_its_guest_is_not_asked() {
    let [state, ram] = [(); 2].map(|()| memory_file());
    save(&SaveFiles {
        state: &state,
        ram: &ram,
    });
    for (by_signal, expected, message) in [
        (true, 143, "tivisor: SIGTERM ended the VM\n"),
        (false, 0, "tivisor: the VM was ended through the API\n"),
    ] {
        let state = SavedState::read_from_file(&state).unwrap();
        let (code, messages) = end_prepared(state, &ram, by_signal);
        assert_eq!((code, &*messages), (Some(expected), message));
    }
}

/// The state allowed it, and then the signal came first. The VM has to end in time.
#[test]
fn nobody_changes_a_vm_after_a_signal() {
    let mut machine = Machine::new(Host::open().unwrap(), config()).unwrap();
    let handle = machine.handle();
    let (_reader, writer) = io::pipe().unwrap();
    let messages = Output::new(writer, Format::Raw, Line::default(), None).unwrap();
    let interruption = Arc::<Mutex<Interruption>>::default();
    {
        let mut shared = lock(&interruption);
        shared.machine = Some(handle.clone());
        shared.asks_guest = true;
    }
    let source = Source::for_test(Arc::clone(&interruption), messages.clone());
    let main = thread::spawn(move || machine.run().map_err(|e| e.to_string()));
    let start = Instant::now();
    while !handle.has_started() {
        assert!(start.elapsed() < TIMEOUT);
        thread::sleep(Duration::from_millis(1));
    }
    // The guest has not enabled it.
    let button = source.press_power_button();
    assert_eq!(button, Err(PowerButtonError::NotEnabled));
    assert!(!lock(&interruption).signal(libc::SIGTERM, &messages));
    assert_eq!(handle.state(), VmState::Running);
    let button = source.press_power_button();
    assert_eq!(button, Err(PowerButtonError::NotRunning));
    assert_eq!(source.reset(), Err(OperationError::Ended));
    assert_eq!(source.pause(TIMEOUT), Err(OperationError::Canceled));
    source.terminate();
    assert_eq!(main.join().unwrap(), Ok(End::Requested));
}

/// The advice is for the user of the command. The clients of the API have other ways to change it.
#[test]
fn the_reason_of_a_vm_that_did_not_start_has_no_advice() {
    let machine = Machine::new(Host::open().unwrap(), config()).unwrap();
    let (reader, writer) = io::pipe().unwrap();
    let messages = Output::new(writer, Format::Raw, Line::default(), None).unwrap();
    let interruption = Mutex::<Interruption>::default();
    let result = Err("the reason\nhint: the advice".into());
    lock(&interruption).report_end(&machine.handle(), result, &messages);
    assert_eq!(lock(&interruption).end_message(), Some("the reason"));
    assert_eq!(finish(&interruption, None, &messages, TIMEOUT), Some(1));
    let mut text = [0; 4096];
    let length = (&reader).read(&mut text).unwrap();
    let text = String::from_utf8_lossy(&text[..length]);
    assert!(
        text.contains("the reason") && text.contains("hint: the advice"),
        "{text}"
    );
}
