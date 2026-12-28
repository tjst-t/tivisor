//! How a restored VM ends that waits before it continues, or begins with that. The test does what the
//! main thread and the thread for signals do, because the moments are too short to find them from
//! outside. The table in `end.rs` has the cases of `tivisor restore`, also with `--paused`.

use std::fs::File;
use std::os::fd::FromRawFd;

use tivisor::api::{Operator, Vm};
use tivisor::clock::GuestTime;
use tivisor::config_space::{ConfigSpace, Decoding, Identity};
use tivisor::linux::Kernel;
use tivisor::machine::{
    Activity, ChangedSinceSave, End, OperationError, PauseReasons, PowerButtonError, SavedVm,
    VmState,
};
use tivisor::pci::{
    DeviceNotRestored, DeviceNotSaved, DeviceState, IoCompletion, PciFunction, Saveable,
    SlowOperations, StopCompletion,
};
use tivisor::save::{SaveFiles, SavedMoment};
use tivisor::saved::{DeviceKind, SavedState};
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

pub(in crate::run) fn config() -> Config {
    let boot = BootSource::Kernel(Kernel::new(boot::bzimage(only_wait())));
    Config::new(Topology::one_package(1), 32 << 20, boot, Duration::ZERO)
}

type Act = Box<dyn FnOnce() + Send>;

/// A device that calls a function when it continues.
struct ActsOnResume {
    space: Mutex<ConfigSpace>,
    act: Mutex<Option<Act>>,
}

impl ActsOnResume {
    fn add_to(config: &mut Config, act: Act) {
        let mut act = Some(act);
        config.add_devices = Box::new(move |_, root, _| {
            let device = Self {
                space: Mutex::new(ConfigSpace::new(&Identity::default())),
                act: Mutex::new(act.take()),
            };
            Ok(root.add(5, Arc::new(device))?)
        });
    }
}

impl PciFunction for ActsOnResume {
    fn config_read(&self, offset: usize, data: &mut [u8]) {
        self.space.config_read(offset, data);
    }
    fn config_write(&self, offset: usize, data: &[u8]) -> Option<ConfigChange> {
        self.space.config_write(offset, data)
    }
    fn decoding(&self) -> Decoding {
        PciFunction::decoding(&self.space)
    }
    fn bus_master_disabled(&self, _: &mut SlowOperations, io: IoCompletion) {
        io.complete();
    }
    fn stop(&self, stopped: StopCompletion) {
        stopped.complete();
    }
    fn resume(&self, _: &mut SlowOperations) {
        if let Some(act) = self.act.lock().unwrap().take() {
            act();
        }
    }
    fn oldest_io(&self) -> Option<Instant> {
        None
    }
    fn saveable(&self) -> Option<&dyn Saveable> {
        Some(self)
    }
}

impl Saveable for ActsOnResume {
    fn config_space(&self) -> &Mutex<ConfigSpace> {
        &self.space
    }
    // It has the state of no other device.
    fn kind(&self) -> Option<DeviceKind> {
        Some(DeviceKind::VirtioRng)
    }
    fn state(&self) -> Result<DeviceState, DeviceNotSaved> {
        Ok(DeviceState::Empty)
    }
    fn set_state(&self, _: &DeviceState) -> Result<(), DeviceNotRestored> {
        Ok(())
    }
}

fn save(files: &SaveFiles, config: Config) {
    let mut machine = Machine::new(Host::open().unwrap(), config).unwrap();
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

/// The advice is for the user of the command, as in the messages.
#[test]
fn the_status_of_a_vm_that_may_not_continue_has_no_advice() {
    let [state, ram] = [(); 2].map(|()| memory_file());
    let files = SaveFiles {
        state: &state,
        ram: &ram,
    };
    save(&files, config());
    let saved = SavedVm {
        state: SavedState::read_from_file(&state).unwrap(),
        ram: &ram,
        generation_id: OnRestore::New,
        waits: false,
        time: GuestTime::Saved,
    };
    let host = Host::open().unwrap();
    let mut machine = Machine::restore(host, config(), saved, &|| false).unwrap();
    // As the ownership record does it.
    machine.before_continuing(|| Err("the reason\nhint: the advice".into()));
    let error = machine.run().unwrap_err().to_string();
    assert!(error.ends_with("the reason\nhint: the advice"), "{error}");
    let (_, writer) = io::pipe().unwrap();
    let messages = Output::new(writer, Format::Raw, Line::default(), None).unwrap();
    let interruption = Arc::<Mutex<Interruption>>::default();
    lock(&interruption).machine = Some(machine.handle());
    let Vm::Created(vm) = Source::for_test(interruption, messages).status().vm else {
        panic!("there is a VM");
    };
    let error = vm.error.unwrap();
    assert!(error.ends_with("the reason"), "{error}");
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
        source.terminate(None).unwrap();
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
    let files = SaveFiles {
        state: &state,
        ram: &ram,
    };
    save(&files, config());
    for (by_signal, expected, message) in [
        (true, 143, "tivisor: SIGTERM ended the VM\n"),
        (false, 0, "tivisor: the VM was ended through the API\n"),
    ] {
        let state = SavedState::read_from_file(&state).unwrap();
        let (code, messages) = end_prepared(state, &ram, by_signal);
        assert_eq!((code, &*messages), (Some(expected), message));
    }
}

/// The devices can have changed the disks already, so the guest gets time to write the rest, although
/// it has not executed anything yet.
#[test]
fn the_guest_of_a_restored_vm_is_asked_from_the_moment_when_its_devices_continue() {
    let [state, ram] = [(); 2].map(|()| memory_file());
    let mut with_device = config();
    ActsOnResume::add_to(&mut with_device, Box::new(|| {}));
    let files = SaveFiles {
        state: &state,
        ram: &ram,
    };
    save(&files, with_device);

    let (reader, writer) = io::pipe().unwrap();
    let messages = Output::new(writer, Format::Raw, Line::default(), None).unwrap();
    let interruption = Arc::<Mutex<Interruption>>::default();
    let mut config = config();
    let (for_device, to) = (Arc::clone(&interruption), messages.clone());
    let signal = move || {
        // Only the guest can say that the VM has ended well.
        assert!(!lock(&for_device).signal(libc::SIGTERM, &to));
        assert!(lock(&for_device).is_waiting());
    };
    ActsOnResume::add_to(&mut config, Box::new(signal));
    let saved = SavedVm {
        state: SavedState::read_from_file(&state).unwrap(),
        ram: &ram,
        generation_id: OnRestore::New,
        waits: false,
        time: GuestTime::Saved,
    };
    let mut machine = Machine::restore(Host::open().unwrap(), config, saved, &|| false).unwrap();
    let handle = machine.handle();
    {
        let mut shared = lock(&interruption);
        shared.machine = Some(handle.clone());
        shared.asks_guest = true;
    }
    let source = Source::for_test(Arc::clone(&interruption), messages.clone());
    let main = thread::spawn(move || machine.run().map_err(|e| e.to_string()));
    let start = Instant::now();
    // The guest gets this far, and does not react to the button.
    while handle.ask_to_turn_off() != Err(PowerButtonError::NotEnabled) {
        assert!(start.elapsed() < TIMEOUT && !main.is_finished());
        thread::sleep(Duration::from_millis(1));
    }
    assert!(lock(&interruption).is_waiting());
    source.terminate(None).unwrap();
    let result = main.join().unwrap();
    lock(&interruption).report_end(&handle, result, &messages);
    let code = finish(&interruption, None, &messages, TIMEOUT);
    let mut text = [0; 4096];
    let length = (&reader).read(&mut text).unwrap();
    let text = String::from_utf8_lossy(&text[..length]);
    assert_eq!(code, Some(143), "{text}");
    let expected = ["SIGTERM: waiting up to ", "SIGTERM ended the VM"];
    assert!(expected.iter().all(|part| text.contains(part)), "{text}");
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
    source.terminate(None).unwrap();
    assert_eq!(main.join().unwrap(), Ok(End::Requested));
}

/// Somebody else can use the VM after its save. The process then does not end, or tells the client
/// that data are lost.
#[test]
fn a_saved_vm_only_ends_on_a_condition_if_it_has_not_continued() {
    for continues in [false, true] {
        let mut machine = Machine::new(Host::open().unwrap(), config()).unwrap();
        let handle = machine.handle();
        let (_reader, writer) = io::pipe().unwrap();
        let messages = Output::new(writer, Format::Raw, Line::default(), None).unwrap();
        let interruption = Arc::<Mutex<Interruption>>::default();
        let source = Source::for_test(Arc::clone(&interruption), messages.clone());
        // There is no VM yet, so it cannot be a saved one.
        let early = source.terminate(Some(SavedMoment::default()));
        assert_eq!(early, Err(ChangedSinceSave));
        assert!(!lock(&interruption).is_over());
        lock(&interruption).machine = Some(handle.clone());
        let main = thread::spawn(move || machine.run().map_err(|e| e.to_string()));
        let start = Instant::now();
        while !handle.has_started() {
            assert!(start.elapsed() < TIMEOUT);
            thread::sleep(Duration::from_millis(1));
        }
        let [state, ram] = [(); 2].map(|()| memory_file());
        let files = SaveFiles {
            state: &state,
            ram: &ram,
        };
        let moment = handle.save(&files, TIMEOUT, &|| false).unwrap().moment;
        let expected = match continues {
            false => Ok(()),
            true => {
                source.resume(PauseReasons::OPERATOR, TIMEOUT).unwrap();
                source.pause(TIMEOUT).unwrap();
                assert_eq!(source.terminate(Some(moment)), Err(ChangedSinceSave));
                assert!(!lock(&interruption).was_asked());
                assert_eq!(handle.state(), VmState::Paused);
                source.terminate(None).unwrap();
                Err(ChangedSinceSave)
            }
        };
        // The same answer while it ends, and after that.
        assert_eq!(source.terminate(Some(moment)), expected);
        assert_eq!(source.is_unchanged_since(moment), !continues);
        let result = main.join().unwrap();
        lock(&interruption).report_end(&handle, result, &messages);
        assert_eq!(source.terminate(Some(moment)), expected);
        assert_eq!(finish(&interruption, None, &messages, TIMEOUT), Some(0));
    }
}

/// Only the machine can say that nothing has happened, and it does not here.
#[test]
fn a_restore_with_an_unknown_effect_must_not_be_repeated() {
    let machine = Machine::new(Host::open().unwrap(), config()).unwrap();
    assert!(!machine.handle().has_started());
    let (reader, writer) = io::pipe().unwrap();
    let messages = Output::new(writer, Format::Raw, Line::default(), None).unwrap();
    let interruption = Mutex::<Interruption>::default();
    lock(&interruption).is_restored = true;
    let result = Err("the saved VM is gone".into());
    lock(&interruption).report_end(&machine.handle(), result, &messages);
    assert_eq!(finish(&interruption, None, &messages, TIMEOUT), Some(3));
    let mut text = [0; 4096];
    let length = (&reader).read(&mut text).unwrap();
    let text = String::from_utf8_lossy(&text[..length]);
    assert!(text.contains("the saved VM is gone\n"), "{text}");
    assert!(text.contains(crate::run::saved::DO_NOT_REPEAT), "{text}");
    assert!(!text.contains("has changed nothing"), "{text}");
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

/// The VM can have run, or somebody can still see how it ends.
#[test]
fn a_panic_with_a_vm_does_not_tell_that_saved_data_are_still_usable() {
    for has_vm in [false, true] {
        let machine = Machine::new(Host::open().unwrap(), config()).unwrap();
        let (reader, writer) = io::pipe().unwrap();
        let messages = Output::new(writer, Format::Raw, Line::default(), None).unwrap();
        let mut interruption = Interruption::default();
        interruption.if_not_run = Some(crate::run::ownership::IfNotRun::StillUsable);
        interruption.machine = has_vm.then(|| machine.handle());
        interruption.decide_panicked(&messages);
        messages.message("the end");
        messages.finish(TIMEOUT);
        let mut text = [0; 4096];
        let length = (&reader).read(&mut text).unwrap();
        let text = String::from_utf8_lossy(&text[..length]);
        let is_told = text.contains(crate::run::ownership::STILL_USABLE);
        assert_eq!(is_told, !has_vm, "{text}");
    }
}

/// The thread for signals tells this if the main thread needs too long for the record.
#[test]
fn the_record_can_still_have_other_saved_data_if_the_vm_has_not_run() {
    use crate::run::ownership::{IfNotRun, LastState, Others};
    let id = tivisor::saved::SavedId::random().unwrap();
    let others = Others::of_restore(id);
    let mut machine = Machine::new(Host::open().unwrap(), config()).unwrap();
    let handle = machine.handle();
    let mut interruption = Interruption::default();
    interruption.is_restored = true;
    interruption.if_not_run = Some(IfNotRun::OthersAreLast(others));
    assert_eq!(interruption.data_for_disks(), (None, None));
    interruption.machine = Some(handle.clone());
    let expected = (Some(LastState::Given), Some(others));
    assert_eq!(interruption.data_for_disks(), expected);
    let main = thread::spawn(move || machine.run().unwrap());
    let start = Instant::now();
    while !handle.has_started() {
        assert!(start.elapsed() < TIMEOUT);
        thread::sleep(Duration::from_millis(1));
    }
    handle.end();
    main.join().unwrap();
    assert_eq!(interruption.data_for_disks(), (None, None));
}
