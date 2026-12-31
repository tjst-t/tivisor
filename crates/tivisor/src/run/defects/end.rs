//! How the process ends, for each reason and each moment (10.1 in
//! `docs/spec/02-management-api/02-vmm-socket.md`). The table there is the same as [`CASES`],
//! except for its rows about the process with the UEFI variables. Those are in
//! `tests/variables_command.rs`.
//!
//! The process waits much longer than usual, so nothing changes only because the host is busy.

use std::cell::Cell;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::net::UnixStream;
use std::sync::OnceLock;
use std::sync::atomic::AtomicU32;
use std::time::SystemTime;

use tivisor::clock::GuestTime;
use tivisor::config_space::Decoding;
use tivisor::devices::Health;
use tivisor::linux::Kernel;
use tivisor::machine::{End, FailedWrites};
use tivisor::ownership::{
    Contents, FileStore, Generations, HostId, LockError, Owner, Record, RecordStore, Usage,
};
use tivisor::pci::{
    FailureReporter, FlushCompletion, IoCompletion, PciFunction, Saveable, SlowOperations,
    StopCompletion,
};
use tivisor::range_map::AddressRange;
use tivisor::save::{Progress, SaveFiles};
use tivisor::saved::SavedId;
use tivisor::virtio::{Disk, DiskOptions};

use super::descriptors::send_descriptors;
use super::power_off::{Files, send, try_wait_for, wait_for};
use super::saved::{DO_NOT_REPEAT, NOTHING_CHANGED};
use super::state::{add_socket, connect_before_the_kernel, make_pipe, write_to_reader};
use super::*;

/// The test below that is the process.
const PROCESS: &str = "run::defects::end::process_that_ends";
/// The same for a process that stops when it is restricted.
const RESTRICTED: &str = "run::defects::end::process_that_is_restricted";
/// The file with the name of the [`Moment`].
const MOMENT: &str = "moment";
/// If this is there, the process tells how long it waits for the reader of the output.
const PATIENCE: &str = "patience";
/// If this is there, the VM comes from it.
const SAVED: &str = "saved";
/// If this is there, it is the ownership record of the VM.
const RECORD: &str = "record";
/// If this is there, nobody waits long for the record.
const GIVES_UP_RECORD_FILE: &str = "gives-up-record";

/// The I/O of a device never ends if this is there.
const KEEPS_IO_FILE: &str = "keeps-io";
/// The thread that has the I/O of a device panics if this is there.
const LOSES_IO_FILE: &str = "loses-io";
/// A thread has a device of the VM for ever if this is there, or for a second after the VM.
const KEEPS_DEVICE_FILE: &str = "keeps-device";
const SLOW_DEVICE_FILE: &str = "slow-device";

static KEEPS_IO: AtomicBool = AtomicBool::new(false);
static LOSES_IO: AtomicBool = AtomicBool::new(false);
static KEEPS_DEVICE: AtomicBool = AtomicBool::new(false);
static SLOW_DEVICE: AtomicBool = AtomicBool::new(false);
static SHARED: OnceLock<Arc<Mutex<Interruption>>> = OnceLock::new();
static HAS_MANY_EVENTS: AtomicBool = AtomicBool::new(false);
static WAITS_IN_RESET: AtomicBool = AtomicBool::new(false);
/// A save stops when it has written some of the RAM, until somebody has asked for the end.
static SAVE_WAITS: AtomicBool = AtomicBool::new(false);
/// The save stops there for ever.
static SAVE_HANGS: AtomicBool = AtomicBool::new(false);
/// The main thread does not wait long for that.
static GIVES_UP_SAVE: AtomicBool = AtomicBool::new(false);
/// Nobody waits long for the record.
static GIVES_UP_RECORD: AtomicBool = AtomicBool::new(false);
/// The control thread stops when the VM is resumed.
static CONTROL_WAITS: AtomicBool = AtomicBool::new(false);
static CONTROL_STOPS: AtomicBool = AtomicBool::new(false);
/// The main thread stops before it writes that the VM is in use, until it is decided how the process
/// ends.
static WAITS_FOR_RECORD: AtomicBool = AtomicBool::new(false);
/// The same, but only until somebody has asked for the end.
static IS_ASKED_IN_RECORD: AtomicBool = AtomicBool::new(false);
/// The main thread stops before it runs a VM, or before it lets a restored one continue.
static WAITS_PREPARED: AtomicBool = AtomicBool::new(false);
static WAITS_BEFORE_DEVICES: AtomicBool = AtomicBool::new(false);
/// The same, but the first device continues already.
static WAITS_IN_DEVICE: AtomicBool = AtomicBool::new(false);
/// Until a restored VM may not get the real time any more.
static WAITS_TOO_LONG: AtomicBool = AtomicBool::new(false);
/// How many seconds a VM that has failed waits for the operator.
static FAILURE_TIMEOUT: AtomicU32 = AtomicU32::new(0);
/// How many seconds the guest gets after a signal.
static GUEST_TIMEOUT: AtomicU32 = AtomicU32::new(0);
/// As with `--paused`.
static BEGINS_PAUSED: AtomicBool = AtomicBool::new(false);
/// A disk keeps a write that has failed. No guest here can cause one, so only its slot is known.
static DISK_WAITS: AtomicBool = AtomicBool::new(false);
static DISK_WAS_RESET: AtomicBool = AtomicBool::new(false);
static DISK_WAS_REMOVED: AtomicBool = AtomicBool::new(false);
/// The same disk tries it again.
static DISK_TRIES: AtomicBool = AtomicBool::new(false);
static MAIN_WAITS: AtomicBool = AtomicBool::new(false);
static MAIN_IS_FIRST: AtomicBool = AtomicBool::new(false);

/// Waits until somebody has asked for the end. The test ends the process if this takes too long.
fn wait_for_request() {
    print_mark();
    wait_until(Interruption::was_asked);
}

/// The test ends the process if this takes too long. The thread for signals may call this.
fn wait_until(condition: impl Fn(&Interruption) -> bool) {
    let shared = SHARED.get().unwrap();
    while !condition(&lock(shared)) {
        thread::park_timeout(Duration::from_millis(1));
    }
}

/// Whether the control thread has stopped in [`on_event`].
pub(super) fn control_stops() -> bool {
    CONTROL_STOPS.load(Ordering::SeqCst)
}

/// Whether somebody has asked for the end.
pub(super) fn was_asked() -> bool {
    SHARED.get().is_some_and(|shared| lock(shared).was_asked())
}

/// Until somebody has asked for the end, the control thread does not learn what the guest does.
pub(super) fn on_event(event: &Event) {
    if *event == Event::Resumed && CONTROL_WAITS.load(Ordering::SeqCst) {
        CONTROL_STOPS.store(true, Ordering::SeqCst);
        wait_until(Interruption::was_asked);
    }
    if matches!(event, Event::Started { .. }) && WAITS_BEFORE_DEVICES.load(Ordering::SeqCst) {
        wait_for_request();
    }
}

/// Stops when it continues, if the test wants that. Otherwise, it is the other function.
struct Watched(
    Arc<dyn PciFunction>,
    #[expect(dead_code, reason = "only its end matters")] mpsc::Sender<()>,
);

pub(super) fn watch(function: Arc<dyn PciFunction>) -> Arc<dyn PciFunction> {
    let (sender, receiver) = mpsc::channel::<()>();
    if KEEPS_DEVICE.load(Ordering::SeqCst) {
        std::mem::forget(Arc::clone(&function));
    } else if SLOW_DEVICE.load(Ordering::SeqCst) {
        let function = Arc::clone(&function);
        thread::spawn(move || {
            // The VM has dropped the sender.
            receiver.recv().unwrap_err();
            let start = Instant::now();
            while start.elapsed() < Duration::from_secs(1) {
                thread::park_timeout(Duration::from_millis(10));
            }
            drop(function);
        });
    }
    Arc::new(Watched(function, sender))
}

impl PciFunction for Watched {
    fn config_read(&self, offset: usize, data: &mut [u8]) {
        self.0.config_read(offset, data);
    }
    fn config_write(&self, offset: usize, data: &[u8]) -> Option<ConfigChange> {
        self.0.config_write(offset, data)
    }
    fn decoding(&self) -> Decoding {
        self.0.decoding()
    }
    fn bar_read(&self, bar: u8, offset: u64, data: &mut [u8]) -> Option<ConfigChange> {
        self.0.bar_read(bar, offset, data)
    }
    fn bar_write(&self, bar: u8, offset: u64, data: &[u8]) -> Option<ConfigChange> {
        self.0.bar_write(bar, offset, data)
    }
    fn attach_bar(&self, bar: u8, range: AddressRange, o: &mut SlowOperations) -> io::Result<()> {
        self.0.attach_bar(bar, range, o)
    }
    fn detach_bar(&self, bar: u8, range: AddressRange, o: &mut SlowOperations) -> io::Result<()> {
        self.0.detach_bar(bar, range, o)
    }
    fn bars_attached(&self) {
        self.0.bars_attached();
    }
    fn bus_master_enabled(&self, operations: &mut SlowOperations) {
        self.0.bus_master_enabled(operations);
    }
    fn bus_master_disabled(&self, operations: &mut SlowOperations, io: IoCompletion) {
        self.0.bus_master_disabled(operations, io);
    }
    fn vm_ended(&self, operations: &mut SlowOperations, work: IoCompletion) {
        if KEEPS_IO.load(Ordering::SeqCst) {
            std::mem::forget(work);
        } else if LOSES_IO.load(Ordering::SeqCst) {
            // The panic would drop it like this.
            drop(work);
        } else {
            self.0.vm_ended(operations, work);
        }
    }
    fn apply_registers(
        &self,
        operations: &mut SlowOperations,
        wait_for_io: &mut dyn FnMut() -> IoCompletion,
    ) {
        self.0.apply_registers(operations, wait_for_io);
    }
    fn connect(&self, failures: FailureReporter) {
        self.0.connect(failures);
    }
    fn stop(&self, stopped: StopCompletion) {
        self.0.stop(stopped);
    }
    fn flush(&self, done: FlushCompletion) {
        self.0.flush(done);
    }
    fn resume(&self, operations: &mut SlowOperations) {
        self.0.resume(operations);
        if WAITS_IN_DEVICE.load(Ordering::SeqCst) {
            wait_for_request();
        }
    }
    fn oldest_io(&self) -> Option<Instant> {
        self.0.oldest_io()
    }
    fn failed_io(&self) -> Option<Instant> {
        self.0.failed_io()
    }
    fn retry_failed_io(&self) {
        self.0.retry_failed_io();
    }
    fn health(&self) -> Health {
        self.0.health()
    }
    fn saveable(&self) -> Option<&dyn Saveable> {
        self.0.saveable()
    }
}

/// Whether a save was canceled, which it asks again and again.
pub(in crate::run) fn during_save(progress: &Progress, canceled: &dyn Fn() -> bool) -> bool {
    if SAVE_WAITS.load(Ordering::SeqCst) && progress.done() > 0 {
        static IS_KNOWN: AtomicBool = AtomicBool::new(false);
        if !IS_KNOWN.swap(true, Ordering::SeqCst) {
            print_mark();
        }
        while SAVE_HANGS.load(Ordering::SeqCst) {
            thread::park();
        }
        wait_until(|interruption| interruption.was_asked() || canceled());
    }
    canceled()
}

/// How long the main thread waits for the end of a save, if that is not as for everything else.
pub(in crate::run) fn save_timeout() -> Option<Duration> {
    let gives_up = GIVES_UP_SAVE.load(Ordering::SeqCst);
    gives_up.then_some(Duration::from_millis(100))
}

/// How long the process waits for the record, if that is not as for everything else.
pub(in crate::run) fn record_timeout() -> Option<Duration> {
    let gives_up = GIVES_UP_RECORD.load(Ordering::SeqCst);
    gives_up.then_some(Duration::from_millis(100))
}

/// The disks that have failed, if that is not what the VM tells.
pub(in crate::run) fn failed_writes() -> Option<FailedWrites> {
    let flags = [&DISK_WAITS, &DISK_TRIES, &DISK_WAS_RESET, &DISK_WAS_REMOVED];
    let slots = flags.map(|flag| match flag.load(Ordering::SeqCst) {
        true => vec![2.into()],
        false => vec![],
    });
    let [waiting, unknown, dropped, removed] = slots;
    let writes = FailedWrites {
        waiting,
        unknown,
        dropped,
        removed,
    };
    (writes != FailedWrites::default()).then_some(writes)
}

pub(super) fn before_report() {
    if MAIN_WAITS.load(Ordering::SeqCst) {
        print_mark();
        wait_until(Interruption::is_over);
    }
}

pub(super) fn before_end_by_signal() {
    // Until the main thread has found an error, or none.
    while WAITS_FOR_RECORD.load(Ordering::SeqCst) {
        thread::park_timeout(Duration::from_millis(1));
    }
    if MAIN_IS_FIRST.load(Ordering::SeqCst) {
        // The main thread also needs this if there is no VM yet.
        while SHARED.get().is_none() {
            thread::park_timeout(Duration::from_millis(1));
        }
        wait_until(Interruption::is_finishing);
    }
}

/// The process has just begun to receive signals.
pub(super) fn after_start(interruption: &Arc<Mutex<Interruption>>) {
    let _ = SHARED.set(Arc::clone(interruption));
}

pub(super) fn before_record(interruption: &Mutex<Interruption>) {
    if WAITS_FOR_RECORD.load(Ordering::SeqCst) {
        print_mark();
        wait_until(match IS_ASKED_IN_RECORD.load(Ordering::SeqCst) {
            false => Interruption::is_over,
            true => Interruption::was_asked,
        });
        // Whoever learns that the VM has ended would find a record that says something else.
        if !lock(interruption).ownership.is_in_use() {
            process::abort();
        }
        WAITS_FOR_RECORD.store(false, Ordering::SeqCst);
    }
}

pub(super) fn before_start(interruption: &Arc<Mutex<Interruption>>) {
    if WAITS_PREPARED.load(Ordering::SeqCst) {
        wait_for_request();
    }
    if WAITS_TOO_LONG.load(Ordering::SeqCst) {
        print_mark();
        thread::sleep(MAX_STOPPED + Duration::from_millis(100));
    }
    if HAS_MANY_EVENTS.load(Ordering::SeqCst) {
        // No guest can cause so many in a short time. The clients come first.
        let events = lock(interruption).events.clone();
        thread::spawn(move || {
            while events.last() < 4 {
                thread::sleep(Duration::from_millis(1));
            }
            // With a pause, or the API would skip most of them.
            loop {
                (0..10).for_each(|_| events.add(0, &Event::Paused, &[]));
                thread::sleep(Duration::from_millis(1));
            }
        });
    }
}

/// The main thread adds the devices to a VM. The first one is there already if this is a reset.
pub(super) fn in_vm() {
    static VMS: AtomicU32 = AtomicU32::new(0);
    if VMS.fetch_add(1, Ordering::SeqCst) == 1 && WAITS_IN_RESET.load(Ordering::SeqCst) {
        wait_for_request();
    }
}

#[test]
#[ignore = "another test runs this"]
fn process_with_many_events() {
    HAS_MANY_EVENTS.store(true, Ordering::SeqCst);
    if let Some(directory) = std::env::var_os(VARIABLE) {
        run_process(Path::new(&directory));
    }
}

#[test]
#[ignore = "another test runs this"]
fn process_that_ends() {
    let Some(directory) = std::env::var_os(VARIABLE).map(PathBuf::from) else {
        return;
    };
    IS_PATIENT.store(true, Ordering::SeqCst);
    REPORTS_END.store(true, Ordering::SeqCst);
    let moment = fs::read_to_string(directory.join(MOMENT)).unwrap();
    MAIN_IS_FIRST.store(moment.ends_with("AndMainIsFirst"), Ordering::SeqCst);
    let flag = match &*moment {
        "EndingAndMainIsFirst" => Some(&MAIN_WAITS),
        "Pausing" => Some(&MARKS_BLOCK),
        "Resetting" | "Resuming" => Some(&WAITS_IN_RESET),
        "TurnedOff" => Some(&CONTROL_WAITS),
        "StoppingForSave" => Some(&MARKS_BLOCK),
        name if name.starts_with("Sav") => {
            SAVE_HANGS.store(name.starts_with("SaveHangs"), Ordering::SeqCst);
            GIVES_UP_SAVE.store(name == "SaveHangs", Ordering::SeqCst);
            Some(&SAVE_WAITS)
        }
        "Ending" | "RestoredAndEnding" => Some(&STOP_BEFORE_REPORT),
        "RestoredAndEnded" => {
            BEGINS_PAUSED.store(true, Ordering::SeqCst);
            Some(&STOP_AFTER_ENDED)
        }
        "RestoredAndTold" => {
            BEGINS_PAUSED.store(true, Ordering::SeqCst);
            Some(&STOP_AFTER_LAST_EVENT)
        }
        "Decided" => Some(&STOP_BEFORE_FINISH),
        "RestoredAndDecided" => {
            BEGINS_PAUSED.store(true, Ordering::SeqCst);
            Some(&STOP_BEFORE_FINISH)
        }
        "InRecord" => Some(&WAITS_FOR_RECORD),
        "AskedInRecord" => {
            IS_ASKED_IN_RECORD.store(true, Ordering::SeqCst);
            Some(&WAITS_FOR_RECORD)
        }
        "ResumedAndAskedInRecord" => {
            BEGINS_PAUSED.store(true, Ordering::SeqCst);
            IS_ASKED_IN_RECORD.store(true, Ordering::SeqCst);
            Some(&WAITS_FOR_RECORD)
        }
        "Prepared" | "PreparedWithDisk" => Some(&WAITS_PREPARED),
        "BeforeDevicesWithDisk" => Some(&WAITS_BEFORE_DEVICES),
        "InDevice" | "InDeviceWithDisk" | "InDeviceAndShort" => Some(&WAITS_IN_DEVICE),
        "BeginsPaused" | "RestoredAndWaits" => Some(&BEGINS_PAUSED),
        "EndsBeforePause" | "RestoredAndEndsBeforePause" => {
            BEGINS_PAUSED.store(true, Ordering::SeqCst);
            Some(&WAITS_PREPARED)
        }
        "BeginsPausedAndEnding" | "SetBackAndEnding" => {
            BEGINS_PAUSED.store(true, Ordering::SeqCst);
            Some(&STOP_BEFORE_REPORT)
        }
        "DiskWaits" | "RunningAndDiskWaits" => Some(&DISK_WAITS),
        "DiskWasReset" | "RunningAndDiskWasReset" => Some(&DISK_WAS_RESET),
        "DiskWasRemoved" | "RunningAndDiskWasRemoved" => Some(&DISK_WAS_REMOVED),
        "DiskTries" | "RunningAndDiskTries" => Some(&DISK_TRIES),
        "EndingAndDiskWaits" => {
            STOP_BEFORE_REPORT.store(true, Ordering::SeqCst);
            Some(&DISK_WAITS)
        }
        "TooLate" => Some(&WAITS_TOO_LONG),
        "TooLateAndMainStops" => {
            STOP_BEFORE_REPORT.store(true, Ordering::SeqCst);
            Some(&WAITS_TOO_LONG)
        }
        _ => None,
    };
    let failure_timeout = match &*moment {
        "FailedForASecond" => 1,
        name if name.contains("Failed") || name == "RunningUntilAsked" => 3600,
        _ => 0,
    };
    FAILURE_TIMEOUT.store(failure_timeout, Ordering::SeqCst);
    let guest_timeout = match &*moment {
        "RunningAndShort" | "InDeviceAndShort" => 1,
        "RunningAndLong" => 86_400,
        // On a busy host, everything can take longer.
        _ => TIMEOUT.as_secs() as u32,
    };
    GUEST_TIMEOUT.store(guest_timeout, Ordering::SeqCst);
    if let Some(flag) = flag {
        flag.store(true, Ordering::SeqCst);
    }
    REPORTS_PATIENCE.store(directory.join(PATIENCE).exists(), Ordering::SeqCst);
    let gives_up = directory.join(GIVES_UP_RECORD_FILE).exists();
    GIVES_UP_RECORD.store(gives_up, Ordering::SeqCst);
    KEEPS_IO.store(directory.join(KEEPS_IO_FILE).exists(), Ordering::SeqCst);
    LOSES_IO.store(directory.join(LOSES_IO_FILE).exists(), Ordering::SeqCst);
    KEEPS_DEVICE.store(directory.join(KEEPS_DEVICE_FILE).exists(), Ordering::SeqCst);
    SLOW_DEVICE.store(directory.join(SLOW_DEVICE_FILE).exists(), Ordering::SeqCst);
    // Without a VM, nothing else takes time before the end.
    SLOW_REPLY.store(moment.starts_with("Creating"), Ordering::SeqCst);
    run_process(&directory);
}

/// With a record, another VM can use the disks after the last event, but never if something of this
/// one is left. Without one, nobody waits for that.
#[test]
fn the_disks_stay_locked_as_long_as_anything_can_use_them() {
    for (left, has_record, is_locked) in [
        (None, true, false),
        (Some(KEEPS_IO_FILE), false, true),
        (Some(KEEPS_IO_FILE), true, true),
        (Some(LOSES_IO_FILE), false, true),
        (Some(LOSES_IO_FILE), true, true),
    ] {
        let name = format!("disks-{left:?}-{has_record}").replace(['"', '(', ')'], "");
        let files = Files::new(&name, &boot::bzimage(TurnsOff.code()));
        files.add(MOMENT, format!("{Decided:?}").as_bytes());
        if let Some(left) = left {
            files.add(left, b"");
        }
        if has_record {
            create_record(&files.0.join(RECORD), None);
            if left.is_some() {
                files.add(GIVES_UP_RECORD_FILE, b"");
            }
        }
        let (_directory, socket) = add_socket(&files);
        let (process, lines, _errors) = files.start_test(PROCESS, false);
        // The process stops when it has told the end.
        wait_for(&lines, MARK.trim_end());
        wait_for_status(&socket, ENDED);
        let disk = DiskArgument::new(files.0.join("disk"), DiskKind::Writable);
        let error = disk
            .open(disk.find().unwrap().as_ref(), &[], WriteErrors::Report)
            .err();
        assert_eq!(error.is_some(), is_locked, "{name}: {error:?}");
        drop(process);
        // Another test can start a process at the same moment. Until that has its program, it has a copy
        // of the descriptor from above, with the lock.
        let start = Instant::now();
        while let Err(e) = disk.open(disk.find().unwrap().as_ref(), &[], WriteErrors::Report) {
            assert!(start.elapsed() < TIMEOUT, "{name}: {e}");
            thread::sleep(Duration::from_millis(1));
        }
    }
}

#[test]
#[ignore = "another test runs this"]
fn process_that_is_restricted() {
    if let Some(directory) = std::env::var_os(VARIABLE) {
        STOP_BEFORE_VM.store(true, Ordering::SeqCst);
        run_process(Path::new(&directory));
    }
}

/// The saved data can come from an attacker, so nothing looks at them before (D-41). If something did,
/// this process would end with an error instead of getting there.
#[test]
fn the_saved_state_is_not_looked_at_before_the_process_is_restricted() {
    let files = Files::new("damaged-state", &boot::bzimage(Waits.code()));
    fs::create_dir(files.0.join(SAVED)).unwrap();
    for name in [crate::saved_files::STATE, crate::saved_files::RAM] {
        files.add(&format!("{SAVED}/{name}"), b"damaged");
    }
    let (_directory, _socket) = add_socket(&files);
    let (process, lines, errors) = files.start_test(RESTRICTED, false);
    let result = try_wait_for(&lines, MARK.trim_end());
    let lists = result.is_ok().then(|| {
        let own = lists::number_of_lists(process::id(), None);
        // The thread of the test has the first 15 bytes of its name.
        let name = Some(&RESTRICTED[..15]);
        lists::number_of_lists(process.0.id(), name) - own
    });
    drop(process);
    let errors = errors.join().unwrap();
    assert_eq!(result, Ok(()), "{errors}");
    assert_eq!(lists, Some(1), "{errors}");
}

/// How long the guest of [`Moment::TooLate`] may be stopped after the start of the process. The host
/// has to prepare the VM in this time.
const MAX_STOPPED: Duration = Duration::from_secs(10);

/// The VM is a saved one if there is one.
fn source(directory: &Path) -> VmSource {
    let saved = directory.join(SAVED);
    let Ok(state) = saved.join(crate::saved_files::STATE).metadata() else {
        return new_vm(2, 64 << 20);
    };
    let time = match WAITS_TOO_LONG.load(Ordering::SeqCst) {
        false => GuestTime::Saved,
        true => {
            // The state is written after the VM has stopped, so not all of the time is in this.
            let passed = SystemTime::now().duration_since(state.modified().unwrap());
            GuestTime::Real {
                max: passed.unwrap() + MAX_STOPPED,
            }
        }
    };
    VmSource::Saved(SavedArguments {
        files: SavedSource::Directory(saved),
        max_ram: None,
        time,
        keeps_generation_id: false,
    })
}

fn run_process(directory: &Path) -> ! {
    let moment = fs::read_to_string(directory.join(MOMENT)).unwrap_or_default();
    let was_set_back = moment == "SetBackAndEnding";
    let disk = directory.join("disk");
    let disks = disk
        .exists()
        .then_some(DiskArgument::new(disk, DiskKind::Writable));
    let api = fs::read(directory.join("api")).unwrap();
    let code = exit_code_of(Arguments {
        api: Some(socket::Arguments::at(OsString::from_vec(api))),
        paused: BEGINS_PAUSED.load(Ordering::SeqCst),
        disks: disks.into_iter().collect(),
        nics: Vec::new(),
        boot: Boot::Kernel {
            kernel: directory.join("kernel"),
            initramfs: None,
            command_line: OsString::new(),
        },
        source: source(directory),
        allocation: RamAllocation::OnDemand,
        isolation: true,
        ownership: ownership::Arguments::for_test(directory.join(RECORD), was_set_back),
        variables: None,
        failure_timeout: Duration::from_secs(FAILURE_TIMEOUT.load(Ordering::SeqCst).into()),
        shutdown_timeout: Duration::from_secs(GUEST_TIMEOUT.load(Ordering::SeqCst).into()),
        write_errors: WriteErrors::Report,
    });
    process::exit(code.into());
}

machine_code!(
    turn_off,
    "mov edx, 0x605",
    "mov al, 0x20",
    "out dx, al",
    "2: hlt",
    "jmp 2b",
);

machine_code!(
    turn_off_later,
    "mov edx, 0x318",
    "3: in al, dx",
    "test al, al",
    "je 3b",
    "mov edx, 0x605",
    "mov al, 0x20",
    "out dx, al",
    "2: hlt",
    "jmp 2b",
);

// Only the guest that is saved waits here, because its VM has nothing at this port.
machine_code!(
    turn_off_restored,
    "mov edx, 0x319",
    "3: in al, dx",
    "cmp al, 0xff",
    "je 3b",
    "mov edx, 0x605",
    "mov al, 0x20",
    "out dx, al",
    "2: hlt",
    "jmp 2b",
);

machine_code!(
    panic_vcpu_restored,
    "mov edx, 0x319",
    "3: in al, dx",
    "cmp al, 0xff",
    "je 3b",
    "mov edx, 0x312",
    "in al, dx",
    "2: hlt",
    "jmp 2b",
);

machine_code!(
    panic_main_restored,
    "mov edx, 0x319",
    "3: in al, dx",
    "cmp al, 0xff",
    "je 3b",
    "mov edx, 0x313",
    "in al, dx",
    "mov al, 0xfe",
    "out 0x64, al",
    "2: hlt",
    "jmp 2b",
);

machine_code!(
    panic_main_and_stop_restored,
    "mov edx, 0x319",
    "3: in al, dx",
    "cmp al, 0xff",
    "je 3b",
    "mov edx, 0x315",
    "in al, dx",
    "mov al, 0xfe",
    "out 0x64, al",
    "2: hlt",
    "jmp 2b",
);

machine_code!(
    panic_vcpu_once,
    "mov edx, 0x31a",
    "in al, dx",
    "2: hlt",
    "jmp 2b",
);

machine_code!(
    panic_vcpu_when_asked,
    "mov edx, 0x319",
    "3: in al, dx",
    "test al, al",
    "je 3b",
    "mov edx, 0x312",
    "in al, dx",
    "2: hlt",
    "jmp 2b",
);

machine_code!(block, "mov edx, 0x310", "in al, dx", "2: hlt", "jmp 2b",);

machine_code!(
    reset_once,
    "mov al, 0xfe",
    "out 0x64, al",
    "2: hlt",
    "jmp 2b",
);

/// What the guest does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Guest {
    Waits,
    TurnsOff,
    /// After the control thread has stopped.
    TurnsOffLater,
    /// A device blocks its vCPU for ever.
    Blocks,
    Resets,
    PanicsVcpu,
    /// Only in the first VM.
    PanicsVcpuOnce,
    /// When somebody has asked for the end.
    PanicsVcpuWhenAsked,
    /// During a reset.
    PanicsMain,
    /// The same, but the thread stops while it drops its variables.
    PanicsMainAndStops,
    /// When it continues.
    RestoredTurnsOff,
    RestoredPanicsVcpu,
    RestoredPanicsMain,
    RestoredPanicsMainAndStops,
}
use Guest::{
    Blocks, PanicsMain, PanicsMainAndStops, PanicsVcpu, PanicsVcpuOnce, PanicsVcpuWhenAsked,
    Resets, RestoredPanicsMain, RestoredPanicsMainAndStops, RestoredPanicsVcpu, RestoredTurnsOff,
    TurnsOff, TurnsOffLater, Waits,
};

impl Guest {
    fn code(self) -> &'static [u8] {
        match self {
            Waits => only_wait(),
            TurnsOff => turn_off(),
            TurnsOffLater => turn_off_later(),
            Blocks => block(),
            Resets => reset_once(),
            PanicsVcpu => panic_vcpu(),
            PanicsVcpuOnce => panic_vcpu_once(),
            PanicsVcpuWhenAsked => panic_vcpu_when_asked(),
            PanicsMain => panic_main(),
            PanicsMainAndStops => panic_main_and_stop(),
            RestoredTurnsOff => turn_off_restored(),
            RestoredPanicsVcpu => panic_vcpu_restored(),
            RestoredPanicsMain => panic_main_restored(),
            RestoredPanicsMainAndStops => panic_main_and_stop_restored(),
        }
    }
}

/// When the steps begin. The process stops there until they have an effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Moment {
    /// The process waits for the content of the kernel.
    Creating,
    /// The VM runs, or ends by itself.
    Running,
    /// The same with a disk that the guest can write to.
    RunningWithDisk,
    /// The same, and the guest gets only a second after a signal (`--shutdown-timeout`).
    RunningAndShort,
    /// The same, but the guest gets a day, the longest time that is possible.
    RunningAndLong,
    /// The same as [`Moment::RunningWithDisk`], and after a failure, the VM would wait for the operator.
    RunningUntilAsked,
    /// The VM has failed, and waits for the operator.
    Failed,
    /// The same, but not for long.
    FailedForASecond,
    /// The same as [`Moment::Failed`] for a VM that was restored.
    RestoredAndFailed,
    /// The same as [`Moment::RunningWithDisk`] after a reset, so this is the second VM.
    ResetWithDisk,
    Paused,
    /// The same with a disk that the guest can write to.
    PausedWithDisk,
    /// The same, and the disk keeps a write that has failed.
    DiskWaits,
    /// The same, but the VM is not paused, as after a signal.
    RunningAndDiskWaits,
    /// The VM is paused. Before, the guest has reset the disk while it kept such a write.
    DiskWasReset,
    /// The same, but the VM is not paused, as after a signal.
    RunningAndDiskWasReset,
    /// The VM is paused. Before, a disk with such a write was removed.
    DiskWasRemoved,
    /// The same, but the VM is not paused.
    RunningAndDiskWasRemoved,
    /// The VM is paused. The disk tries such a write again, and does not have the result yet.
    DiskTries,
    /// The same, but the VM is not paused.
    RunningAndDiskTries,
    /// The VM waits for somebody who resumes it for the first time. There is such a disk.
    BeginsPaused,
    /// The same, but the main thread stops as with [`Moment::Ending`].
    BeginsPausedAndEnding,
    /// The same, but the user says that the disks were set back, and the record has saved data.
    SetBackAndEnding,
    /// The VM would wait like that, but the main thread stops just before, and somebody asks for the end.
    EndsBeforePause,
    /// A vCPU does not answer, so a pause waits for it. There is such a disk.
    Pausing,
    /// The paused VM is reset, and a resume waits for the next one. There is such a disk.
    Resuming,
    Resetting,
    /// The VM is saved. The save has not written everything when the steps begin.
    Saving,
    /// The same with a disk that the guest can write to.
    SavingWithDisk,
    /// The same, but the VM was paused before.
    SavingPaused,
    /// Like [`Moment::Pausing`], but for a save.
    StoppingForSave,
    /// Like [`Moment::Saving`], but the save never ends.
    SaveHangs,
    /// The same, and the main thread waits for it as long as for everything else.
    SaveHangsAndNobodyGivesUp,
    /// The guest has turned its power off, and the control thread does not know that yet. So the VM
    /// has no result.
    TurnedOff,
    /// The VM has ended, or ends because of the steps. The main thread stops before it tells how, so
    /// only a further signal ends the process.
    Ending,
    /// The same, and a disk keeps a write that has failed.
    EndingAndDiskWaits,
    /// The same as [`Moment::Ending`], but the main thread stops after that.
    Decided,
    /// Like [`Moment::Creating`], but the thread for signals waits before it ends the process, until
    /// the main thread does that.
    CreatingAndMainIsFirst,
    /// The same for [`Moment::Ending`]. The main thread goes on when the end is decided.
    EndingAndMainIsFirst,
    /// The VM is restored and runs, or ends by itself. So are those below.
    Restored,
    /// The VM waits for somebody who resumes it. There is a disk that the guest can write to.
    RestoredAndWaits,
    /// Like [`Moment::EndsBeforePause`].
    RestoredAndEndsBeforePause,
    /// The same as [`Moment::Ending`].
    RestoredAndEnding,
    /// The main thread stops when everything is ready, and the VM still has not continued.
    Prepared,
    /// The same with a disk that the guest can write to.
    PreparedWithDisk,
    /// The main thread stops just before the first device continues. There is such a disk.
    BeforeDevicesWithDisk,
    /// The first device continues, and the main thread stops before the vCPUs do.
    InDevice,
    /// The same with a disk that the guest can write to.
    InDeviceWithDisk,
    /// The same, and the guest gets only a second after a signal.
    InDeviceAndShort,
    /// When the VM should continue, more time has passed than the guest may miss.
    TooLate,
    /// The same, but the main thread stops before it tells that, so that a signal does it.
    TooLateAndMainStops,
}

impl Moment {
    fn is_restored(self) -> bool {
        matches!(
            self,
            Restored
                | RestoredAndEnding
                | RestoredAndFailed
                | RestoredAndWaits
                | RestoredAndEndsBeforePause
                | Prepared
                | PreparedWithDisk
                | BeforeDevicesWithDisk
                | InDevice
                | InDeviceWithDisk
                | InDeviceAndShort
                | TooLate
                | TooLateAndMainStops
        )
    }

    fn save_hangs(self) -> bool {
        matches!(self, SaveHangs | SaveHangsAndNobodyGivesUp)
    }

    fn has_disk(self) -> bool {
        matches!(
            self,
            RunningWithDisk
                | RunningAndShort
                | RunningAndLong
                | RunningUntilAsked
                | ResetWithDisk
                | PausedWithDisk
                | DiskWaits
                | RunningAndDiskWaits
                | DiskWasReset
                | RunningAndDiskWasReset
                | DiskWasRemoved
                | RunningAndDiskWasRemoved
                | DiskTries
                | RunningAndDiskTries
                | BeginsPaused
                | BeginsPausedAndEnding
                | SetBackAndEnding
                | RestoredAndWaits
                | Pausing
                | Resuming
                | PreparedWithDisk
                | BeforeDevicesWithDisk
                | InDeviceWithDisk
                | InDeviceAndShort
                | SavingWithDisk
                | SavingPaused
                | StoppingForSave
        )
    }
}

#[derive(Debug, Clone, Copy)]
enum Step {
    /// Then the API tells this state and activity. After the last step, the process can have ended
    /// before that, so there is nothing to wait for.
    Signal(libc::c_int, Option<&'static str>),
    /// Then the reply has this state and activity, or the VM has already ended.
    Terminate(&'static str),
    /// The content of the kernel arrives, and is none.
    WrongKernel,
    /// The content of the kernel arrives.
    RightKernel,
    /// A save ends like this. Its files cannot grow if it should fail.
    Save(&'static str),
    /// The save that runs is canceled, and ends.
    CancelJob,
    Resume,
    /// Then the next VM runs.
    Reset,
    /// The VM has ended, so nothing lets it run again.
    CannotRun,
}
use Moment::{
    BeforeDevicesWithDisk, BeginsPaused, BeginsPausedAndEnding, Creating, CreatingAndMainIsFirst,
    Decided, DiskTries, DiskWaits, DiskWasRemoved, DiskWasReset, Ending, EndingAndDiskWaits,
    EndingAndMainIsFirst, EndsBeforePause, Failed, FailedForASecond, InDevice, InDeviceAndShort,
    InDeviceWithDisk, Paused, PausedWithDisk, Pausing, Prepared, PreparedWithDisk, ResetWithDisk,
    Resetting, Restored, RestoredAndEnding, RestoredAndEndsBeforePause, RestoredAndFailed,
    RestoredAndWaits, Resuming, Running, RunningAndDiskTries, RunningAndDiskWaits,
    RunningAndDiskWasRemoved, RunningAndDiskWasReset, RunningAndLong, RunningAndShort,
    RunningUntilAsked, RunningWithDisk, SaveHangs, SaveHangsAndNobodyGivesUp, Saving, SavingPaused,
    SavingWithDisk, SetBackAndEnding, StoppingForSave, TooLate, TooLateAndMainStops, TurnedOff,
};
use Step::{
    CancelJob, CannotRun, Reset, Resume, RightKernel, Save, Signal, Terminate, WrongKernel,
};

/// The main thread or the one for signals ends the process.
const EITHER: &str = "";

struct Case {
    moment: Moment,
    guest: Guest,
    steps: &'static [Step],
    code: i32,
    /// The thread that ends the process.
    by: &'static str,
    /// The messages of the process.
    messages: &'static [&'static str],
}

const VM: &str = "io.github.tjst-t.tivisor.vm0";
const INT: libc::c_int = libc::SIGINT;
const TERM: libc::c_int = libc::SIGTERM;
const ENDED: &str = r#""state":"ended","pause"#;
const ENDING: &str = r#""state":"running","activity":"ending""#;
const PAUSED_AND_ENDING: &str = r#""state":"paused","activity":"ending""#;
const PREPARED_AND_ENDING: &str = r#""state":"prepared","activity":"ending""#;
const SHUTTING_DOWN: &str = r#""state":"running","activity":"shutting_down""#;
const FAILED_AND_ENDING: &str = r#""state":"failed","activity":"ending""#;
const BY_API: &str = "the VM was ended through the API";
const BY_INT: &str = "SIGINT ended the VM";
const BY_TERM: &str = "SIGTERM ended the VM";
const WITHOUT_GUEST: &str = "SIGTERM ended the VM, without waiting for the guest";
const SHORT_REQUEST: &str = "SIGTERM: waiting up to 1 seconds for the guest";
const LATE_GUEST: &str = "warning: the guest did not turn its power off within 1 seconds";
const LONG_REQUEST: &str = "SIGTERM: waiting up to 86400 seconds for the guest";
const RESTARTED: &str = "the VM was restarted 1 times";
const RESTARTS: &str = "the guest restarts the VM";
const RESTARTS_BY_API: &str = "tivisor: the VM restarts";

const CASES: &[Case] = &[
    case(
        Creating,
        Waits,
        &[Signal(TERM, None)],
        143,
        "signals",
        &[BY_TERM],
    ),
    case(
        Creating,
        Waits,
        &[Signal(INT, None)],
        130,
        "signals",
        &[BY_INT],
    ),
    case(
        Creating,
        Waits,
        &[Terminate(ENDED)],
        0,
        "signals",
        &[BY_API],
    ),
    case(Creating, Waits, &[WrongKernel], 1, "main", &[NOT_STARTED]),
    //
    case(Running, TurnsOff, &[], 0, "main", &[LONG_WAIT]),
    case(
        Running,
        Waits,
        &[Signal(TERM, None)],
        143,
        "main",
        &[BY_TERM],
    ),
    case(Running, Waits, &[Terminate(ENDING)], 0, "main", &[BY_API]),
    case(Running, PanicsVcpu, &[], 3, "main", &[FAILED]),
    // The guest does not react to the power button.
    case(
        RunningWithDisk,
        Waits,
        &[Terminate(ENDING)],
        0,
        "main",
        &[BY_API],
    ),
    case(
        RunningWithDisk,
        Waits,
        &[Signal(TERM, Some(SHUTTING_DOWN)), Terminate(ENDING)],
        143,
        "main",
        &["SIGTERM: waiting up to ", BY_TERM],
    ),
    case(
        RunningWithDisk,
        Waits,
        &[Signal(TERM, Some(SHUTTING_DOWN)), Signal(INT, None)],
        143,
        "signals",
        &["SIGTERM: waiting up to ", WITHOUT_GUEST],
    ),
    case(
        RunningWithDisk,
        Waits,
        &[Signal(INT, Some(SHUTTING_DOWN)), Terminate(ENDING)],
        130,
        "main",
        &["SIGINT: waiting up to ", BY_INT],
    ),
    case(
        ResetWithDisk,
        Waits,
        &[Signal(TERM, Some(SHUTTING_DOWN)), Terminate(ENDING)],
        143,
        "main",
        &[RESTARTS_BY_API, "SIGTERM: waiting up to ", BY_TERM],
    ),
    // Only the time that the user has chosen counts, and everything else ends it as before.
    case(
        RunningAndShort,
        Waits,
        &[Signal(TERM, None)],
        143,
        "main",
        &[SHORT_REQUEST, LATE_GUEST, BY_TERM],
    ),
    case(
        RunningAndLong,
        Waits,
        &[Signal(TERM, Some(SHUTTING_DOWN)), Signal(INT, None)],
        143,
        "signals",
        &[LONG_REQUEST, WITHOUT_GUEST],
    ),
    case(
        RunningAndLong,
        Waits,
        &[Signal(TERM, Some(SHUTTING_DOWN)), Terminate(ENDING)],
        143,
        "main",
        &[LONG_REQUEST, BY_TERM],
    ),
    case(
        RunningAndLong,
        PanicsVcpuWhenAsked,
        &[Signal(TERM, None)],
        3,
        "main",
        &[LONG_REQUEST, FAILED],
    ),
    //
    // The guest cannot turn its power off any more, and nobody can reset the VM.
    case(
        RunningUntilAsked,
        PanicsVcpuWhenAsked,
        &[Signal(TERM, None)],
        3,
        "main",
        &["SIGTERM: waiting up to ", FAILED],
    ),
    case(
        Failed,
        PanicsVcpu,
        &[Signal(TERM, None)],
        3,
        "main",
        &[WAITS_AFTER_FAILURE, FAILED],
    ),
    case(
        Failed,
        PanicsVcpu,
        &[Terminate(FAILED_AND_ENDING)],
        3,
        "main",
        &[WAITS_AFTER_FAILURE, FAILED],
    ),
    case(
        FailedForASecond,
        PanicsVcpu,
        &[],
        3,
        "main",
        &[WAITS_AFTER_FAILURE, FAILED],
    ),
    // The next VM ends like every other.
    case(
        Failed,
        PanicsVcpuOnce,
        &[Reset, Terminate(ENDING)],
        0,
        "main",
        &[WAITS_AFTER_FAILURE, RESTARTS_BY_API, BY_API],
    ),
    case(
        RestoredAndFailed,
        RestoredPanicsVcpu,
        &[Signal(TERM, None)],
        3,
        "main",
        &[WAITS_AFTER_FAILURE, FAILED, DO_NOT_REPEAT],
    ),
    //
    case(
        Paused,
        Waits,
        &[Signal(TERM, None)],
        143,
        "main",
        &[BY_TERM],
    ),
    case(
        Paused,
        Waits,
        &[Terminate(PAUSED_AND_ENDING)],
        0,
        "main",
        &[BY_API],
    ),
    // The guest is not asked, because it cannot react.
    case(
        PausedWithDisk,
        Waits,
        &[Signal(TERM, None)],
        143,
        "main",
        &[BY_TERM],
    ),
    case(
        PausedWithDisk,
        Waits,
        &[Terminate(PAUSED_AND_ENDING)],
        0,
        "main",
        &[BY_API],
    ),
    // The guest still waits for the write, so whoever ends the VM has to know that it is lost.
    case(
        DiskWaits,
        Waits,
        &[Signal(TERM, None)],
        143,
        "main",
        &[BY_TERM, WRITE_WAITS],
    ),
    case(
        DiskWaits,
        Waits,
        &[Signal(INT, None)],
        130,
        "main",
        &[BY_INT, WRITE_WAITS],
    ),
    case(
        DiskWaits,
        Waits,
        &[Terminate(PAUSED_AND_ENDING)],
        5,
        "main",
        &[BY_API, WRITE_WAITS],
    ),
    // A guest does not have to wait for its writes. That is no error, but the user has to know it.
    case(DiskWaits, TurnsOff, &[], 0, "main", &[WRITE_WAITS]),
    case(
        DiskWaits,
        PanicsVcpu,
        &[],
        3,
        "main",
        &[FAILED, WRITE_WAITS],
    ),
    case(
        DiskWaits,
        PanicsMain,
        &[],
        3,
        "main",
        &[RESTARTS, MAIN_PANICKED, WRITE_WAITS],
    ),
    // The guest cannot turn its power off if it needs the disk for that.
    case(
        RunningAndDiskWaits,
        Waits,
        &[Signal(TERM, Some(SHUTTING_DOWN)), Signal(INT, None)],
        143,
        "signals",
        &["SIGTERM: waiting up to ", WITHOUT_GUEST, WRITE_WAITS],
    ),
    case(
        EndingAndDiskWaits,
        Waits,
        &[Signal(TERM, Some(ENDED)), Signal(INT, None)],
        143,
        "signals",
        &[BY_TERM, WRITE_WAITS],
    ),
    // A guest that has reset the disk does not wait for the write any more, but it is lost as well.
    case(
        RunningAndDiskWasReset,
        TurnsOff,
        &[],
        0,
        "main",
        &[WRITE_DROPPED],
    ),
    case(
        DiskWasReset,
        Waits,
        &[Signal(TERM, None)],
        143,
        "main",
        &[BY_TERM, WRITE_DROPPED],
    ),
    // The guest can have worked for a long time after that, so the exit code is the usual one.
    case(
        DiskWasReset,
        Waits,
        &[Terminate(PAUSED_AND_ENDING)],
        0,
        "main",
        &[BY_API, WRITE_DROPPED],
    ),
    // The same for a disk that is not there any more.
    case(
        RunningAndDiskWasRemoved,
        TurnsOff,
        &[],
        0,
        "main",
        &[WRITE_REMOVED],
    ),
    case(
        DiskWasRemoved,
        Waits,
        &[Signal(TERM, None)],
        143,
        "main",
        &[BY_TERM, WRITE_REMOVED],
    ),
    // The saved data do not have it.
    case(
        DiskWasRemoved,
        Waits,
        &[Save("succeeded"), Terminate(PAUSED_AND_ENDING)],
        0,
        "main",
        &[BY_API, WRITE_REMOVED],
    ),
    // Nobody knows whether these writes were successful. The guest does not either.
    case(
        RunningAndDiskTries,
        TurnsOff,
        &[],
        0,
        "main",
        &[WRITE_UNKNOWN],
    ),
    case(
        RunningAndDiskTries,
        PanicsVcpu,
        &[],
        3,
        "main",
        &[FAILED, WRITE_UNKNOWN],
    ),
    case(
        DiskTries,
        Waits,
        &[Signal(TERM, None)],
        143,
        "main",
        &[BY_TERM, WRITE_UNKNOWN],
    ),
    case(
        DiskTries,
        Waits,
        &[Terminate(PAUSED_AND_ENDING)],
        0,
        "main",
        &[BY_API, WRITE_UNKNOWN],
    ),
    // The restored VM tries it again.
    case(
        DiskTries,
        Waits,
        &[Save("succeeded"), Terminate(PAUSED_AND_ENDING)],
        0,
        "main",
        &[BY_API],
    ),
    case(
        DiskTries,
        Waits,
        &[Save("succeeded"), Signal(TERM, None)],
        143,
        "main",
        &[BY_TERM],
    ),
    // But not if the VM has continued.
    case(
        DiskTries,
        Waits,
        &[Save("succeeded"), Resume, Terminate(ENDING)],
        0,
        "main",
        &[BY_API, WRITE_UNKNOWN],
    ),
    // The saved data do not have it.
    case(
        DiskWasReset,
        Waits,
        &[Save("succeeded"), Terminate(PAUSED_AND_ENDING)],
        0,
        "main",
        &[BY_API, WRITE_DROPPED],
    ),
    // The warning has both reasons.
    case(
        DiskWaits,
        Waits,
        &[Save("failed"), Terminate(PAUSED_AND_ENDING)],
        5,
        "main",
        &[NOT_SAVED, BY_API, WRITE_WAITS_AND_AFTER_FAILURE],
    ),
    // Only the save is the reason for the exit code.
    case(
        DiskTries,
        Waits,
        &[Save("failed"), Terminate(PAUSED_AND_ENDING)],
        5,
        "main",
        &[NOT_SAVED, BY_API, AFTER_FAILURE, WRITE_UNKNOWN],
    ),
    case(
        DiskWasReset,
        Waits,
        &[Save("failed"), Terminate(PAUSED_AND_ENDING)],
        5,
        "main",
        &[NOT_SAVED, BY_API, AFTER_FAILURE, WRITE_DROPPED],
    ),
    // It has not even begun.
    case(
        BeginsPaused,
        Waits,
        &[Signal(TERM, None)],
        143,
        "main",
        &[WAITS_FOR_RESUME, BY_TERM],
    ),
    case(
        BeginsPaused,
        Waits,
        &[Terminate(PAUSED_AND_ENDING)],
        0,
        "main",
        &[WAITS_FOR_RESUME, BY_API],
    ),
    case(
        BeginsPaused,
        Waits,
        &[Save("failed"), Terminate(PAUSED_AND_ENDING)],
        5,
        "main",
        &[WAITS_FOR_RESUME, NOT_SAVED, BY_API, AFTER_FAILURE],
    ),
    // It never waits, so nothing tells that.
    case(
        EndsBeforePause,
        Waits,
        &[Signal(TERM, None)],
        143,
        "main",
        &[BY_TERM],
    ),
    case(
        EndsBeforePause,
        Waits,
        &[Terminate("")],
        0,
        "main",
        &[BY_API],
    ),
    // Its disks fit to what was saved, although it has never continued. If they were not really set back,
    // they also fit to what the record has.
    case(
        SetBackAndEnding,
        Waits,
        &[
            Save("succeeded"),
            Signal(TERM, Some(ENDED)),
            Signal(INT, None),
        ],
        143,
        "signals",
        &[WAITS_FOR_RESUME, BY_TERM],
    ),
    case(
        BeginsPausedAndEnding,
        Waits,
        &[
            Save("succeeded"),
            Signal(TERM, Some(ENDED)),
            Signal(INT, None),
        ],
        143,
        "signals",
        &[WAITS_FOR_RESUME, BY_TERM],
    ),
    case(
        BeginsPaused,
        TurnsOff,
        &[Resume],
        0,
        "main",
        &[WAITS_FOR_RESUME, LONG_WAIT],
    ),
    // The guest still runs, so it is asked, and the pause ends without an effect.
    case(
        Pausing,
        Blocks,
        &[Signal(TERM, Some(SHUTTING_DOWN)), Signal(INT, None)],
        143,
        "signals",
        &["SIGTERM: waiting up to ", WITHOUT_GUEST],
    ),
    //
    // The vCPU never ends, so nobody waits for it after the signal.
    case(
        Pausing,
        Blocks,
        &[Terminate(ENDING), Signal(INT, None)],
        0,
        "signals",
        &[BY_API],
    ),
    // The VM stays paused, so its guest is not asked.
    case(
        Resuming,
        Waits,
        &[Signal(TERM, None)],
        143,
        "main",
        &[RESTARTS_BY_API, BY_TERM],
    ),
    case(
        Resuming,
        Waits,
        &[Terminate(PAUSED_AND_ENDING)],
        0,
        "main",
        &[RESTARTS_BY_API, BY_API],
    ),
    case(
        Resetting,
        Resets,
        &[Signal(TERM, None)],
        143,
        "main",
        &[RESTARTS, BY_TERM],
    ),
    case(
        Resetting,
        Resets,
        &[Terminate(ENDING)],
        0,
        "main",
        &[RESTARTS, BY_API],
    ),
    case(
        Running,
        PanicsMain,
        &[],
        3,
        "main",
        &[RESTARTS, MAIN_PANICKED],
    ),
    //
    // The main thread still waits for the output, but not for long after a signal.
    case(
        TurnedOff,
        TurnsOffLater,
        &[Signal(TERM, None)],
        0,
        "main",
        &[SHORT_WAIT],
    ),
    case(
        TurnedOff,
        TurnsOffLater,
        &[Terminate(ENDING)],
        0,
        "main",
        &[LONG_WAIT],
    ),
    case(
        Ending,
        Waits,
        &[Signal(TERM, Some(ENDED)), Signal(INT, None)],
        143,
        "signals",
        &[BY_TERM],
    ),
    case(
        Ending,
        Waits,
        &[
            Save("succeeded"),
            Signal(TERM, Some(ENDED)),
            Signal(INT, None),
        ],
        143,
        "signals",
        &[BY_TERM],
    ),
    case(
        Ending,
        Waits,
        &[Terminate(""), Signal(TERM, None)],
        0,
        "signals",
        &[BY_API],
    ),
    case(
        Ending,
        Waits,
        &[Terminate(""), Terminate(""), Signal(INT, None)],
        0,
        "signals",
        &[BY_API],
    ),
    case(
        Ending,
        Waits,
        &[
            Signal(TERM, Some(ENDED)),
            Terminate(ENDED),
            Signal(INT, None),
        ],
        143,
        "signals",
        &[BY_TERM],
    ),
    case(
        Ending,
        TurnsOff,
        &[Terminate(ENDED), Signal(TERM, None)],
        0,
        "signals",
        &[],
    ),
    case(
        Ending,
        PanicsVcpu,
        &[Terminate(ENDED), Signal(TERM, None)],
        3,
        "signals",
        &[FAILED],
    ),
    // The main thread stops while it drops its variables.
    case(
        Running,
        PanicsMainAndStops,
        &[Terminate(ENDING), Signal(TERM, None)],
        3,
        "signals",
        &[RESTARTS, MAIN_PANICKED, "error: the main thread panicked"],
    ),
    //
    case(
        Decided,
        TurnsOff,
        &[Terminate(ENDED), Signal(TERM, None)],
        0,
        "signals",
        &[],
    ),
    case(
        Decided,
        Waits,
        &[Terminate(""), Signal(TERM, None)],
        0,
        "signals",
        &[BY_API],
    ),
    case(
        Decided,
        Waits,
        &[
            Signal(TERM, Some(ENDED)),
            Terminate(ENDED),
            Signal(INT, None),
        ],
        143,
        "signals",
        &[BY_TERM],
    ),
    case(
        Decided,
        PanicsVcpu,
        &[Terminate(ENDED), Signal(TERM, None)],
        3,
        "signals",
        &[FAILED],
    ),
    // Both threads want to end the process, and nothing is said or done twice.
    case(
        CreatingAndMainIsFirst,
        Waits,
        &[Terminate(ENDED), RightKernel],
        0,
        "main",
        &[BY_API],
    ),
    case(
        CreatingAndMainIsFirst,
        Waits,
        &[Signal(TERM, Some(ENDED)), WrongKernel],
        143,
        "main",
        &[BY_TERM],
    ),
    case(
        EndingAndMainIsFirst,
        Waits,
        &[Terminate(""), Signal(TERM, None)],
        0,
        "main",
        &[BY_API],
    ),
    // What was saved stays the last state, although the main thread has not looked at that yet.
    case(
        EndingAndMainIsFirst,
        Waits,
        &[
            Save("succeeded"),
            Terminate(""),
            CannotRun,
            Signal(TERM, None),
        ],
        0,
        "main",
        &[BY_API],
    ),
    case(
        EndingAndMainIsFirst,
        PanicsVcpu,
        &[Terminate(ENDED), Signal(TERM, None)],
        3,
        "main",
        &[FAILED],
    ),
    //
    // A restored VM.
    case(Restored, RestoredTurnsOff, &[], 0, "main", &[]),
    case(Restored, Waits, &[Terminate(ENDING)], 0, "main", &[BY_API]),
    // The guest and the devices may have changed the disks.
    case(
        Restored,
        RestoredPanicsVcpu,
        &[],
        3,
        "main",
        &[FAILED, DO_NOT_REPEAT],
    ),
    case(
        Restored,
        RestoredPanicsMain,
        &[],
        3,
        "main",
        &[RESTARTS, MAIN_PANICKED, DO_NOT_REPEAT],
    ),
    case(
        Restored,
        RestoredPanicsMainAndStops,
        &[Signal(TERM, None)],
        3,
        "signals",
        &[
            RESTARTS,
            MAIN_PANICKED,
            "error: the main thread panicked",
            DO_NOT_REPEAT,
        ],
    ),
    // They have done nothing.
    case(
        TooLate,
        Waits,
        &[],
        1,
        "main",
        &[NOT_RESTORED, NOTHING_CHANGED],
    ),
    // The thread for signals only has the text of the error, so it has no advice.
    case(
        TooLateAndMainStops,
        Waits,
        &[Signal(TERM, None)],
        1,
        "signals",
        &[NOT_RESTORED, NOTHING_CHANGED],
    ),
    // It was saved again, so its disks do not fit any more to what it was restored from.
    case(
        RestoredAndEnding,
        Waits,
        &[
            Save("succeeded"),
            Signal(TERM, Some(ENDED)),
            Signal(INT, None),
        ],
        143,
        "signals",
        &[BY_TERM],
    ),
    // Nobody has resumed the VM, so the saved data stay as they are.
    case(
        RestoredAndWaits,
        Waits,
        &[Signal(TERM, None)],
        143,
        "main",
        &[WAITS_FOR_RESUME, BY_TERM],
    ),
    case(
        RestoredAndWaits,
        Waits,
        &[Terminate(PREPARED_AND_ENDING)],
        0,
        "main",
        &[WAITS_FOR_RESUME, BY_API],
    ),
    case(
        RestoredAndWaits,
        Waits,
        &[Resume, Terminate(ENDING)],
        0,
        "main",
        &[WAITS_FOR_RESUME, BY_API],
    ),
    case(
        RestoredAndWaits,
        RestoredTurnsOff,
        &[Resume],
        0,
        "main",
        &[WAITS_FOR_RESUME, LONG_WAIT],
    ),
    case(
        RestoredAndEndsBeforePause,
        Waits,
        &[Signal(TERM, None)],
        143,
        "main",
        &[BY_TERM],
    ),
    case(
        RestoredAndEndsBeforePause,
        Waits,
        &[Terminate("")],
        0,
        "main",
        &[BY_API],
    ),
    // The guest has not continued, so it is not asked.
    case(
        Prepared,
        Waits,
        &[Signal(TERM, None)],
        143,
        "main",
        &[BY_TERM],
    ),
    case(Prepared, Waits, &[Terminate("")], 0, "main", &[BY_API]),
    case(
        PreparedWithDisk,
        Waits,
        &[Signal(TERM, None)],
        143,
        "main",
        &[BY_TERM],
    ),
    case(
        PreparedWithDisk,
        Waits,
        &[Terminate("")],
        0,
        "main",
        &[BY_API],
    ),
    case(
        BeforeDevicesWithDisk,
        Waits,
        &[Signal(TERM, None)],
        143,
        "main",
        &[BY_TERM],
    ),
    case(
        BeforeDevicesWithDisk,
        Waits,
        &[Terminate("")],
        0,
        "main",
        &[BY_API],
    ),
    case(
        InDevice,
        Waits,
        &[Signal(TERM, None)],
        143,
        "main",
        &[BY_TERM],
    ),
    case(InDevice, Waits, &[Terminate("")], 0, "main", &[BY_API]),
    // The devices may have written something, so the guest is asked, although it has not run yet.
    case(
        InDeviceWithDisk,
        Waits,
        &[Signal(TERM, Some(SHUTTING_DOWN)), Terminate(ENDING)],
        143,
        "main",
        &["SIGTERM: waiting up to ", BY_TERM],
    ),
    case(
        InDeviceAndShort,
        Waits,
        &[Signal(TERM, None)],
        143,
        "main",
        &[SHORT_REQUEST, LATE_GUEST, BY_TERM],
    ),
    case(
        InDeviceWithDisk,
        Waits,
        &[Terminate(ENDING)],
        0,
        "main",
        &[BY_API],
    ),
    //
    // The files of the save are not complete, or the guest is asked after the save was given up.
    case(
        Saving,
        Waits,
        &[Terminate("")],
        5,
        "main",
        &[BY_API, IN_SAVE],
    ),
    case(
        Saving,
        Waits,
        &[Signal(TERM, None)],
        143,
        "main",
        &[BY_TERM],
    ),
    case(
        Saving,
        Waits,
        &[CancelJob, Terminate(ENDING)],
        0,
        "main",
        &[BY_API],
    ),
    case(
        SavingWithDisk,
        Waits,
        &[Signal(TERM, Some(SHUTTING_DOWN)), Signal(INT, None)],
        143,
        "signals",
        &["SIGTERM: waiting up to ", WITHOUT_GUEST],
    ),
    case(
        SavingWithDisk,
        Waits,
        &[Signal(TERM, Some(SHUTTING_DOWN)), Terminate(ENDING)],
        143,
        "main",
        &["SIGTERM: waiting up to ", BY_TERM],
    ),
    case(
        SavingPaused,
        Waits,
        &[Signal(TERM, None)],
        143,
        "main",
        &[BY_TERM],
    ),
    case(
        SavingPaused,
        Waits,
        &[Terminate(PAUSED_AND_ENDING)],
        5,
        "main",
        &[BY_API, IN_SAVE],
    ),
    // The vCPU never stops.
    case(
        StoppingForSave,
        Blocks,
        &[Terminate(""), Signal(INT, None)],
        5,
        "signals",
        &[BY_API, IN_SAVE],
    ),
    // The save does not notice that it was canceled, as if its storage did not answer.
    case(
        SaveHangs,
        Waits,
        &[Terminate("")],
        5,
        "main",
        &[BY_API, IN_SAVE],
    ),
    case(
        SaveHangsAndNobodyGivesUp,
        Waits,
        &[Terminate(""), Signal(INT, None)],
        5,
        // The signal decides the end, and this wakes the main thread, which can be faster.
        EITHER,
        &[BY_API, IN_SAVE],
    ),
    case(
        SaveHangsAndNobodyGivesUp,
        Waits,
        &[Signal(TERM, Some(PAUSED_AND_ENDING)), Signal(INT, None)],
        143,
        // The signal decides the end, and this wakes the main thread, which can be faster.
        EITHER,
        &[BY_TERM],
    ),
    // The last result counts, unless somebody has gone on after it.
    case(
        Running,
        Waits,
        &[Save("succeeded"), Terminate(PAUSED_AND_ENDING)],
        0,
        "main",
        &[BY_API],
    ),
    case(
        Running,
        Waits,
        &[Save("failed"), Terminate(ENDING)],
        5,
        "main",
        &[NOT_SAVED, BY_API, AFTER_FAILURE],
    ),
    case(
        Running,
        Waits,
        &[Save("failed"), Signal(TERM, None)],
        143,
        "main",
        &[NOT_SAVED, BY_TERM],
    ),
    case(
        Running,
        Waits,
        &[
            Save("failed"),
            Save("succeeded"),
            Terminate(PAUSED_AND_ENDING),
        ],
        0,
        "main",
        &[NOT_SAVED, BY_API],
    ),
    case(
        Running,
        Waits,
        &[Save("failed"), Reset, Terminate(ENDING)],
        0,
        "main",
        &[NOT_SAVED, RESTARTS_BY_API, BY_API],
    ),
    case(
        Paused,
        Waits,
        &[Save("failed"), Terminate(PAUSED_AND_ENDING)],
        5,
        "main",
        &[NOT_SAVED, BY_API, AFTER_FAILURE],
    ),
    case(
        Paused,
        Waits,
        &[Save("failed"), Resume, Terminate(ENDING)],
        0,
        "main",
        &[NOT_SAVED, BY_API],
    ),
];
/// The start of the warnings for exit code 5.
const LOSS: &str = "warning: data can be lost: ";
const IN_SAVE: &str =
    "warning: data can be lost: it ended during a save, so the files of that are not usable";
const AFTER_FAILURE: &str = "warning: data can be lost: the last save has failed, ";
const WRITE_WAITS: &str = "warning: data can be lost: the host could not write to the disk in PCI \
                           slot 2, and the guest still waited for that";
const WRITE_WAITS_AND_AFTER_FAILURE: &str = "warning: data can be lost: the host could not write to the disk in PCI slot 2, and the guest \
     still waited for that; the last save has failed, ";
const WRITE_DROPPED: &str = "warning: data can be lost: the host could not write to the disk in PCI \
                             slot 2, and the guest has reset the disk before the write was repeated successfully";
const WRITE_REMOVED: &str = "warning: data can be lost: the host could not write to the disk in PCI \
                             slot 2, and the disk was removed before it was known that the write was repeated \
                             successfully";
const WRITE_UNKNOWN: &str = "warning: data can be lost: the host could not write to the disk in PCI \
                             slot 2, and it is not known whether another attempt was successful";
const NOT_SAVED: &str = "warning: the VM was not saved: ";
const SHORT_WAIT: &str = "test: the patience for the output is 1s";
const LONG_WAIT: &str = "test: the patience for the output is 10s";
const NOT_STARTED: &str = "error: cannot start the VM: ";
const NOT_RESTORED: &str = "error: cannot restore the VM: ";
const FAILED: &str = "error: the VM cannot continue: the thread of vCPU 0 panicked";
const WAITS_FOR_RESUME: &str = "the VM waits for tivisor resume";
const WAITS_AFTER_FAILURE: &str = "warning: the VM has failed, and waits up to ";
const MAIN_PANICKED: &str =
    "error in TiVisor: thread 'run::defects::end::process_that_ends' panicked";

const fn case(
    moment: Moment,
    guest: Guest,
    steps: &'static [Step],
    code: i32,
    by: &'static str,
    messages: &'static [&'static str],
) -> Case {
    Case {
        moment,
        guest,
        steps,
        code,
        by,
        messages,
    }
}

fn connect(socket: &Path) -> io::Result<BufReader<UnixStream>> {
    let client = UnixStream::connect(socket)?;
    client.set_read_timeout(Some(TIMEOUT))?;
    Ok(BufReader::new(client))
}

/// With more time than usual.
const PAUSE: &str = r#"Pause","parameters":{"timeout_ms":600000}}"#;
const RESUME: &str = r#"Resume","parameters":{"timeout_ms":600000}}"#;

/// An error if the process has ended before the reply.
fn call(client: &mut BufReader<UnixStream>, method: &str) -> io::Result<String> {
    let end = if method.ends_with('}') { "" } else { "\"}" };
    let request = format!("{{\"method\":\"{VM}.{method}{end}\0");
    client.get_mut().write_all(request.as_bytes())?;
    let mut reply = Vec::new();
    client.read_until(0, &mut reply)?;
    match reply.last() {
        Some(0) => Ok(String::from_utf8(reply).unwrap()),
        _ => Err(ErrorKind::UnexpectedEof.into()),
    }
}

/// Asks for a save with two new files.
fn save(socket: &Path, can_grow: bool) -> String {
    static COUNT: AtomicU32 = AtomicU32::new(0);
    let files = [(); 2].map(|()| {
        // SAFETY: the name is a valid string, and the results are new descriptors.
        unsafe {
            let fd = libc::memfd_create(c"saved".as_ptr(), libc::MFD_ALLOW_SEALING);
            assert!(fd >= 0);
            if !can_grow {
                assert_eq!(libc::fcntl(fd, libc::F_ADD_SEALS, libc::F_SEAL_GROW), 0);
            }
            OwnedFd::from_raw_fd(fd)
        }
    });
    let id = COUNT.fetch_add(1, Ordering::Relaxed);
    let request = format!(
        "{{\"method\":\"{VM}.Save\",\"parameters\":{{\"request_id\":\"{id}\",\"timeout_ms\":600000,\
         \"state_descriptor\":0,\"ram_descriptor\":1}}}}\0"
    );
    let mut client = connect(socket).unwrap();
    let files = files.each_ref().map(AsRawFd::as_raw_fd);
    let sent = send_descriptors(client.get_ref(), request.as_bytes(), &files).unwrap();
    assert_eq!(sent, request.len());
    let mut reply = Vec::new();
    client.read_until(0, &mut reply).unwrap();
    let reply = String::from_utf8(reply).unwrap();
    let (_, job) = reply.split_once(r#"{"job":{"id":""#).expect(&reply);
    job.split_once('"').unwrap().0.into()
}

#[track_caller]
fn wait_for_job(socket: &Path, id: &str, state: &str) {
    let start = Instant::now();
    let get = format!(r#"GetJob","parameters":{{"id":"{id}"}}}}"#);
    loop {
        let job = ask(socket, &get).unwrap();
        if job.contains(&format!(r#""state":"{state}""#)) {
            return;
        }
        let is_running = job.contains(r#""state":"running""#) && start.elapsed() < TIMEOUT;
        assert!(is_running, "{state}: {job}");
        thread::sleep(Duration::from_millis(1));
    }
}

/// The same on a connection of its own.
fn ask(socket: &Path, method: &str) -> io::Result<String> {
    call(&mut connect(socket)?, method)
}

#[track_caller]
pub(super) fn wait_for_status(socket: &Path, expected: &str) {
    wait_for_any_status(socket, &[expected]);
}

#[track_caller]
fn wait_for_any_status(socket: &Path, expected: &[&str]) {
    let start = Instant::now();
    loop {
        let status = ask(socket, "GetStatus");
        if status
            .as_ref()
            .is_ok_and(|status| expected.iter().any(|text| status.contains(text)))
        {
            return;
        }
        assert!(start.elapsed() < TIMEOUT, "{expected:?}: {status:?}");
        thread::sleep(Duration::from_millis(1));
    }
}

/// Waits until the guest runs, which is a little later than the state `running`. Before that, it is
/// not asked to turn its power off. It must not have enabled the power button.
pub(super) fn wait_for_guest(socket: &Path) {
    let start = Instant::now();
    loop {
        let reply = ask(socket, "PressPowerButton");
        if reply.as_ref().is_ok_and(|r| r.contains("not_enabled")) {
            return;
        }
        assert!(start.elapsed() < TIMEOUT, "{reply:?}");
        thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn every_end_is_as_in_the_table() {
    check_all(false);
}

/// The record tells the same as the exit code, and changes nothing else.
#[test]
fn every_end_is_in_the_ownership_record() {
    check_all(true);
}

/// The user can want the end at any time, also while the main thread writes that the VM is in use. The
/// record must not stay like that, because the guest has not run.
#[test]
fn the_process_does_not_end_while_the_record_changes() {
    for signals in [[TERM, INT], [INT, TERM]] {
        for is_restored in [false, true] {
            let name = format!("in-record-{}-{is_restored}", signals[0]);
            let end = |process: &Process, socket: &Path| {
                for signal in signals {
                    send(process, signal);
                    if signal == signals[0] {
                        wait_for_status(socket, r#""activity":"ending""#);
                    }
                }
            };
            end_in_record(&name, "InRecord", is_restored, 128 + signals[0], end);
        }
    }
}

/// With one request, the main thread goes on and finds it only after the record is written.
#[test]
fn a_restored_vm_does_not_continue_if_it_should_end_while_the_record_changes() {
    for is_resumed in [false, true] {
        for by_signal in [false, true] {
            let name = format!("asked-in-record-{is_resumed}-{by_signal}");
            let moment = match is_resumed {
                false => "AskedInRecord",
                true => "ResumedAndAskedInRecord",
            };
            let end = |process: &Process, socket: &Path| {
                // Nobody can stop a VM that continues, and it does not matter what it was before.
                let reply = ask(socket, PAUSE).unwrap();
                match is_resumed {
                    false => assert!(reply.contains(&format!("{VM}.NotAllowed")), "{reply}"),
                    true => assert!(reply.contains(r#""operation":"resume""#), "{reply}"),
                }
                match by_signal {
                    true => send(process, TERM),
                    false => {
                        let reply = ask(socket, "Terminate").unwrap();
                        assert!(reply.starts_with(r#"{"parameters""#), "{reply}");
                    }
                }
            };
            end_in_record(&name, moment, true, if by_signal { 143 } else { 0 }, end);
        }
    }
    let end = |process: &Process, _: &Path| send(process, TERM);
    end_in_record("asked-in-record-new", "AskedInRecord", false, 143, end);
}

/// Whoever learns that a restored VM has ended without continuing can restore it again at once. The
/// record does not know about this VM, but its lock was there.
#[test]
fn after_the_last_event_nothing_has_the_lock_of_a_vm_that_has_waited() {
    let files = Files::new("lock-after-ended", &boot::bzimage(Waits.code()));
    files.add(MOMENT, b"RestoredAndEnded");
    let saved = save_vm(&files.0, Waits);
    create_record(&files.0.join(RECORD), Some(saved));
    let (_directory, socket) = add_socket(&files);
    let (mut process, lines, errors) = files.start_test(PROCESS, false);
    wait_for_status(&socket, r#""state":"prepared""#);
    let store = FileStore::open(&files.0.join(RECORD)).unwrap();
    assert!(matches!(store.lock(), Err(LockError::Running)));
    send(&process, TERM);
    wait_for(&lines, MARK.trim_end());
    let result = store.lock();
    process.0.kill().unwrap();
    process.wait();
    let errors = errors.join().unwrap();
    assert!(result.is_ok(), "{result:?}: {errors}");
}

/// The same for somebody who waits for the event, also if the VM needs some time to end. The process
/// stops right after the event, so a lock that goes later stays.
#[test]
fn the_last_event_comes_after_the_lock_of_a_vm_that_has_waited() {
    let files = Files::new("lock-before-event", &boot::bzimage(Waits.code()));
    files.add(MOMENT, b"RestoredAndTold");
    files.add(SLOW_DEVICE_FILE, b"");
    let saved = save_vm(&files.0, Waits);
    create_record(&files.0.join(RECORD), Some(saved));
    let (_directory, socket) = add_socket(&files);
    let (mut process, _lines, errors) = files.start_test(PROCESS, false);
    let mut events = open_subscription(&socket);
    wait_for_status(&socket, r#""state":"prepared""#);
    let store = FileStore::open(&files.0.join(RECORD)).unwrap();
    assert!(matches!(store.lock(), Err(LockError::Running)));
    send(&process, TERM);
    let mut event = Vec::new();
    while !String::from_utf8_lossy(&event).contains(r#""kind":"ended""#) {
        event.clear();
        assert!(events.read_until(0, &mut event).unwrap() > 0);
    }
    let result = store.lock().map(drop);
    process.0.kill().unwrap();
    process.wait();
    let errors = errors.join().unwrap();
    assert!(result.is_ok(), "{result:?}: {errors}");
}

/// As the disks. The process waits for the end, but not forever, and then the lock stays as long as the
/// process is there.
#[test]
fn the_lock_of_a_vm_that_has_waited_stays_as_long_as_something_is_left() {
    for (left, is_locked) in [(SLOW_DEVICE_FILE, false), (KEEPS_DEVICE_FILE, true)] {
        let files = Files::new(&format!("lock-{left}"), &boot::bzimage(Waits.code()));
        files.add(MOMENT, b"RestoredAndDecided");
        files.add(left, b"");
        if is_locked {
            files.add(GIVES_UP_RECORD_FILE, b"");
        }
        let saved = save_vm(&files.0, Waits);
        create_record(&files.0.join(RECORD), Some(saved));
        let (_directory, socket) = add_socket(&files);
        let (mut process, lines, errors) = files.start_test(PROCESS, false);
        wait_for_status(&socket, r#""state":"prepared""#);
        send(&process, TERM);
        // The main thread has left its function then.
        wait_for(&lines, MARK.trim_end());
        wait_for_status(&socket, ENDED);
        let store = FileStore::open(&files.0.join(RECORD)).unwrap();
        let result = store.lock().map(drop);
        process.0.kill().unwrap();
        process.wait();
        let errors = errors.join().unwrap();
        let is_running = matches!(result, Err(LockError::Running));
        assert_eq!(is_running, is_locked, "{left}: {result:?}: {errors}");
        assert_eq!(result.is_ok(), !is_locked, "{left}: {result:?}: {errors}");
        assert!(store.lock().is_ok(), "{left}");
    }
}

/// Ends the process while the record gets its new content. It has to be as before then.
#[track_caller]
fn end_in_record(
    name: &str,
    moment: &str,
    is_restored: bool,
    code: i32,
    end: impl FnOnce(&Process, &Path),
) {
    let files = Files::new(name, &boot::bzimage(Waits.code()));
    files.add(MOMENT, moment.as_bytes());
    let saved = is_restored.then(|| save_vm(&files.0, Waits));
    let mut before = create_record(&files.0.join(RECORD), saved);
    if !is_restored {
        // Otherwise, the record would look the same if the VM had run and had ended.
        before.usage = Usage::InUse;
        let store = FileStore::open(&files.0.join(RECORD)).unwrap();
        let old = store.read().unwrap().unwrap();
        let record = Record::new(before.clone()).unwrap();
        store.replace(Some(old.revision()), &record).unwrap();
    }
    let (_directory, socket) = add_socket(&files);
    let (mut process, lines, errors) = files.start_test(PROCESS, false);
    let resuming = moment.starts_with("Resumed").then(|| {
        wait_for_status(&socket, r#""state":"prepared""#);
        let socket = socket.clone();
        thread::spawn(move || ask(&socket, RESUME))
    });
    wait_for(&lines, MARK.trim_end());
    end(&process, &socket);
    let result = process.wait().code();
    let errors = errors.join().unwrap();
    assert_eq!(result, Some(code), "{name}: {errors}");
    assert!(!errors.contains("warning: --ownership"), "{name}: {errors}");
    if let Some(resuming) = resuming {
        let reply = resuming.join().unwrap().unwrap();
        assert!(reply.contains(&format!("{VM}.Ending")), "{name}: {reply}");
    }
    let store = FileStore::open(&files.0.join(RECORD)).unwrap();
    let after = store.read().unwrap().unwrap().contents().clone();
    assert_eq!(after, before, "{name}");
}

fn check_all(has_record: bool) {
    // Most of them only wait.
    let next = AtomicU32::new(0);
    thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                while let Some((i, case)) = CASES
                    .iter()
                    .enumerate()
                    .nth(next.fetch_add(1, Ordering::SeqCst) as usize)
                {
                    check_case(i, case, has_record);
                }
            });
        }
    });
}

/// Saves a VM with the same devices as those of the process.
fn save_vm(directory: &Path, guest: Guest) -> SavedId {
    let saved = directory.join(SAVED);
    fs::create_dir(&saved).unwrap();
    let boot = BootSource::Kernel(Kernel::new(boot::bzimage(guest.code())));
    let topology = Topology::one_package(2);
    let mut config = Config::new(topology, 64 << 20, boot, Duration::ZERO);
    let mut options = fs::File::options();
    options.read(true).write(true).custom_flags(libc::O_DIRECT);
    let disk = options.open(directory.join("disk")).ok();
    let disk = disk.map(|file| Disk::new(file.into(), DiskOptions::default()).unwrap());
    config.add_devices = Box::new(move |vm, root, _| {
        root.add(RNG_SLOT, VirtioPci::rng(vm)?)?;
        if let Some(disk) = &disk {
            root.add(RNG_SLOT + 1, VirtioPci::disk(vm, disk)?)?;
        }
        Ok(())
    });
    let mut machine = Machine::new(Host::open().unwrap(), config).unwrap();
    let handle = machine.handle();
    let running = thread::spawn(move || {
        assert_eq!(machine.run().unwrap(), End::Requested);
        // The process needs the lock of the disk.
        machine.wait_until_unused(TIMEOUT).unwrap();
    });
    let start = Instant::now();
    while !handle.has_started() {
        assert!(start.elapsed() < TIMEOUT);
        thread::sleep(Duration::from_millis(1));
    }
    let create = |name| fs::File::create(saved.join(name)).unwrap();
    let files = SaveFiles {
        state: &create(crate::saved_files::STATE),
        ram: &create(crate::saved_files::RAM),
    };
    let saved = handle.save(&files, TIMEOUT, &|| false).unwrap();
    assert!(handle.end());
    running.join().unwrap();
    saved.id
}

impl Case {
    /// The main thread never writes how the VM has ended, or something of the VM is left for ever.
    fn never_stops(&self) -> bool {
        self.moment.save_hangs()
            || matches!(
                self.moment,
                Ending
                    | BeginsPausedAndEnding
                    | SetBackAndEnding
                    | EndingAndDiskWaits
                    | RestoredAndEnding
                    | TooLateAndMainStops
            )
            || matches!(
                self.guest,
                Blocks | PanicsMainAndStops | RestoredPanicsMainAndStops
            )
    }

    /// What the record says after the process, if `before` is what it said before. `saved` are the
    /// data of a save that the process has made.
    fn record_after(&self, before: &Contents, saved: Option<SavedId>) -> Contents {
        let is_created = !matches!(self.moment, Creating | CreatingAndMainIsFirst);
        // Until its first device continues, a restored VM does not use its disks.
        let has_waited = match self.moment {
            Prepared | PreparedWithDisk | BeforeDevicesWithDisk => true,
            RestoredAndEndsBeforePause => true,
            RestoredAndWaits => !matches!(self.steps, [Resume, ..]),
            _ => false,
        };
        if !is_created || has_waited || (self.code == 1 && !self.never_stops()) {
            return before.clone();
        }
        let is_stopped = self.code != 3 && !self.never_stops();
        Contents {
            usage: match is_stopped {
                true => Usage::Stopped,
                false => Usage::InUse,
            },
            saved_state: saved.filter(|_| is_stopped),
            ..before.clone()
        }
    }
}

pub(super) fn create_record(directory: &Path, saved: Option<SavedId>) -> Contents {
    fs::create_dir(directory).unwrap();
    let contents = Contents {
        owner: Owner {
            host: HostId::of_this_host().unwrap(),
            number: 1,
        },
        generations: Generations::default(),
        variables_chosen: false,
        usage: Usage::Stopped,
        generation_id: [7; 16],
        rollback: None,
        saved_state: saved,
    };
    let record = Record::new(contents.clone()).unwrap();
    let store = FileStore::open(directory).unwrap();
    store.replace(None, &record).unwrap();
    contents
}

fn check_case(i: usize, case: &Case, has_record: bool) {
    let moment = case.moment;
    let name = format!("{i}: {moment:?}, {:?}, {has_record}", case.steps);
    let files = Files::new(
        &format!("end-{i}-{has_record}"),
        &boot::bzimage(case.guest.code()),
    );
    files.add(MOMENT, format!("{moment:?}").as_bytes());
    if !moment.has_disk() {
        fs::remove_file(files.0.join("disk")).unwrap();
    }
    let saved = moment.is_restored().then(|| save_vm(&files.0, case.guest));
    let other = (moment == SetBackAndEnding).then(|| SavedId::random().unwrap());
    let record = has_record.then(|| create_record(&files.0.join(RECORD), saved.or(other)));
    if case.never_stops() {
        files.add(GIVES_UP_RECORD_FILE, b"");
    }
    let has_wait = |message: &&str| [SHORT_WAIT, LONG_WAIT].contains(message);
    if case.messages.iter().any(has_wait) {
        files.add(PATIENCE, b"");
    }
    let kernel = files.0.join("kernel");
    files.replace("kernel", make_pipe);
    let (_directory, socket) = add_socket(&files);
    let (mut process, lines, errors) = files.start_test(PROCESS, false);
    let errors = Cell::new(Some(errors));
    let wait_for_mark = || {
        try_wait_for(&lines, MARK.trim_end()).unwrap_or_else(|e| {
            // The process has ended, or the time is over and the test will end it.
            let errors = errors.take().filter(|errors| errors.is_finished());
            let errors = errors.map(|errors| errors.join().unwrap());
            panic!("{name}: {e}, {}", errors.unwrap_or_default());
        })
    };
    // The VM does not start before this, so no event is too early.
    let events = subscribe(&socket);
    if !matches!(moment, Creating | CreatingAndMainIsFirst) {
        write_to_reader(&kernel, &boot::bzimage(case.guest.code()));
    }
    // The guest does nothing, so the main thread only stops because of the first step.
    let mut must_stop = false;
    let mut waiting = None;
    match (moment, case.guest) {
        (Creating | CreatingAndMainIsFirst, _) => wait_for_status(&socket, r#""state":"creating""#),
        // If the process has already refused the data before this, that is not what this case is for.
        (TooLate, _) => wait_for_mark(),
        (TooLateAndMainStops, _) => {
            wait_for_mark();
            wait_for_mark();
        }
        // They end by themselves.
        _ if case.steps.is_empty() => {}
        (Resetting, _) | (_, PanicsMainAndStops | RestoredPanicsMainAndStops) => wait_for_mark(),
        (Paused | PausedWithDisk | DiskWaits | DiskWasReset | DiskWasRemoved | DiskTries, _) => {
            wait_for_status(&socket, r#""state":"running""#);
            let reply = ask(&socket, PAUSE).unwrap();
            assert!(reply.contains(r#""state":"paused""#), "{name}: {reply}");
        }
        (Resuming, _) => {
            wait_for_status(&socket, r#""state":"running""#);
            for method in [PAUSE, "Reset"] {
                let reply = ask(&socket, method).unwrap();
                assert!(reply.starts_with(r#"{"parameters""#), "{name}: {reply}");
            }
            wait_for_mark();
            let path = socket.clone();
            waiting = Some(thread::spawn(move || ask(&path, RESUME)));
            // This is refused in any case, and tells whether the other thread has the resume.
            let start = Instant::now();
            while !ask(&socket, PAUSE)
                .unwrap()
                .contains(r#""operation":"resume""#)
            {
                assert!(start.elapsed() < TIMEOUT, "{name}");
                thread::sleep(Duration::from_millis(1));
            }
        }
        (TurnedOff, _) => {
            wait_for_status(&socket, r#""state":"running""#);
            let reply = ask(&socket, PAUSE).unwrap();
            assert!(reply.starts_with(r#"{"parameters""#), "{name}: {reply}");
            // The guest can be so fast that this only learns that the VM ends.
            let reply = ask(&socket, RESUME).unwrap();
            let is_known = [
                r#"{"parameters""#,
                r#"{"error":"io.github.tjst-t.tivisor.vm0.ResumeInterrupted""#,
            ]
            .iter()
            .any(|start| reply.starts_with(start));
            assert!(is_known, "{name}: {reply}");
            wait_for_status(&socket, ENDING);
        }
        (Pausing, _) => {
            wait_for_mark();
            let path = socket.clone();
            waiting = Some(thread::spawn(move || ask(&path, PAUSE)));
            wait_for_status(&socket, r#""activity":"pausing""#);
        }
        (StoppingForSave, _) => {
            wait_for_mark();
            save(&socket, true);
            wait_for_status(&socket, r#""activity":"saving""#);
        }
        (Saving | SavingWithDisk | SavingPaused | SaveHangs | SaveHangsAndNobodyGivesUp, _) => {
            wait_for_status(&socket, r#""state":"running""#);
            if moment == SavingPaused {
                ask(&socket, PAUSE).unwrap();
            } else {
                wait_for_guest(&socket);
            }
            save(&socket, true);
            wait_for_mark();
            let saving = r#""state":"paused","activity":"saving""#;
            wait_for_status(&socket, saving);
        }
        (
            Ending | EndingAndDiskWaits | RestoredAndEnding | Decided | EndingAndMainIsFirst,
            Waits,
        ) => {
            wait_for_status(&socket, r#""state":"running""#);
            must_stop = true;
        }
        (Ending | EndingAndDiskWaits | Decided | EndingAndMainIsFirst, guest) => {
            if guest == PanicsVcpu {
                // The panic has its own.
                wait_for_mark();
            }
            wait_for_mark();
        }
        (
            Prepared
            | PreparedWithDisk
            | EndsBeforePause
            | RestoredAndEndsBeforePause
            | BeforeDevicesWithDisk
            | InDevice
            | InDeviceWithDisk
            | InDeviceAndShort,
            _,
        ) => wait_for_mark(),
        (
            RunningWithDisk | RunningAndShort | RunningAndLong | RunningAndDiskWaits
            | RunningUntilAsked,
            _,
        ) => wait_for_guest(&socket),
        (BeginsPaused | BeginsPausedAndEnding | SetBackAndEnding, _) => {
            wait_for_status(&socket, r#""state":"paused","pause_reasons":["operator"]"#);
            must_stop = moment != BeginsPaused;
        }
        (RestoredAndWaits, _) => {
            wait_for_status(&socket, r#""state":"prepared","pause"#);
            for (method, error) in [
                (PAUSE, "NotAllowed"),
                ("Reset", "NotAllowed"),
                ("PressPowerButton", "NotAllowed"),
            ] {
                let reply = ask(&socket, method).unwrap();
                let expected = format!(r#"{{"error":"{VM}.{error}""#);
                assert!(reply.starts_with(&expected), "{name}: {method}: {reply}");
            }
        }
        (Failed | RestoredAndFailed, _) => wait_for_status(&socket, r#""state":"failed","pause"#),
        (ResetWithDisk, _) => {
            wait_for_status(&socket, r#""state":"running""#);
            let reply = ask(&socket, "Reset").unwrap();
            assert!(reply.starts_with(r#"{"parameters""#), "{name}: {reply}");
            let next = r#""state":"running","pause_reasons":[],"boot":1,"#;
            wait_for_status(&socket, next);
            wait_for_guest(&socket);
        }
        _ => wait_for_status(&socket, r#""state":"running""#),
    }
    for step in case.steps {
        match *step {
            Signal(signal, expected) => {
                send(&process, signal);
                if let Some(expected) = expected {
                    // The VM can end before anybody sees the state before that.
                    wait_for_any_status(&socket, &[expected, ENDED]);
                }
            }
            Terminate(expected) => {
                let reply = ask(&socket, "Terminate").unwrap_or_else(|e| panic!("{name}: {e}"));
                let is_expected = reply.contains(expected) || reply.contains(ENDED);
                assert!(is_expected, "{name}: {reply}");
            }
            WrongKernel => write_to_reader(&kernel, &[b'x'; 4096]),
            RightKernel => {
                write_to_reader(&kernel, &boot::bzimage(case.guest.code()));
            }
            Save(state) => {
                let id = save(&socket, state == "succeeded");
                wait_for_job(&socket, &id, state);
            }
            CancelJob => {
                let cancel = r#"CancelJob","parameters":{"id":"job-1"}}"#;
                ask(&socket, cancel).unwrap();
                wait_for_job(&socket, "job-1", "canceled");
            }
            Resume => {
                let reply = ask(&socket, RESUME).unwrap();
                // A guest that turns its power off at once can be faster than the reply.
                let is_fast = matches!(case.guest, TurnsOff | RestoredTurnsOff)
                    && reply.contains("ResumeInterrupted");
                let is_expected = reply.starts_with(r#"{"parameters""#) || is_fast;
                assert!(is_expected, "{name}: {reply}");
            }
            CannotRun => {
                for method in [RESUME, "Reset", PAUSE] {
                    let reply = ask(&socket, method).unwrap();
                    assert!(reply.starts_with(r#"{"error":"#), "{name}: {reply}");
                }
            }
            Reset => {
                let reply = ask(&socket, "Reset").unwrap();
                assert!(reply.starts_with(r#"{"parameters""#), "{name}: {reply}");
                let next = r#""state":"running","pause_reasons":[],"boot":1,"#;
                wait_for_status(&socket, next);
            }
        }
        if !matches!(step, Save(_)) && std::mem::take(&mut must_stop) {
            wait_for_mark();
        }
        // Long before its time is over.
        if let Some(waiting) = waiting.take() {
            let reply = waiting.join().unwrap().unwrap();
            assert!(reply.contains(&format!("{VM}.Ending")), "{name}: {reply}");
        }
    }
    let code = process.wait().code();
    let errors = errors.take().unwrap().join().unwrap();
    assert_eq!(code, Some(case.code), "{name}: {errors}");
    assert!(!socket.exists(), "{name}: {errors}");
    let beginnings = errors.matches("cannot restore the VM").count();
    assert!(beginnings <= 1, "{name}: {errors}");
    let mut left: Vec<_> = errors.lines().collect();
    // Only one thread ends the process. With a record, the one for signals waits for the main thread,
    // and then either of them can be first.
    let is_known = !has_record || moment == Decided || case.never_stops();
    let by = match case.by {
        "signals" if !is_known => EITHER,
        by => by,
    };
    let by = format!("tivisor: {FINISHES}{by}");
    for expected in iter::once(&*by).chain(case.messages.iter().copied()) {
        let index = left.iter().position(|line| line.contains(expected));
        let index = index.unwrap_or_else(|| panic!("{name}: {expected:?} is missing: {errors}"));
        left.remove(index);
    }
    // They depend on the host, or are not about the end.
    let others = [
        RESTARTED,
        "as the test wants",
        "thread 'vcpu-0' panicked at",
        "hint: ",
        "TiVisor runs as root",
        "2 MiB page",
        "of the guest has --disk",
        "restored the saved VM",
        "tivisor: the saved VM in ",
        "the guest had been stopped for",
        // After a claim that the disks were set back.
        "the VM gets a new VM Generation ID",
    ];
    // The VM can also end before it begins to wait.
    if moment == RunningUntilAsked {
        left.retain(|line| !line.contains(WAITS_AFTER_FAILURE));
    }
    let is_warned = left
        .iter()
        .any(|line| line.contains("warning: --ownership"));
    let fits = crate::run::ownership::DISKS_FIT;
    let advice = left.iter().find(|line| line.contains(fits));
    let told_data = advice.map(|line| {
        let is_given = line.contains("that this tivisor restore was given");
        assert_ne!(
            is_given,
            line.contains("the saved data with the ID "),
            "{line}"
        );
        is_given
    });
    if has_record {
        // The main thread tells what became of the record if the other one has warned first.
        let is_late = |line: &&str| line.contains("so the record still says that the VM is in use");
        let late = left.iter().filter(|line| is_late(line)).count();
        assert!(late <= usize::from(is_warned), "{name}: {errors}");
        left.retain(|line| !is_late(line));
        left.retain(|line| !line.contains("warning: --ownership") && !line.contains(fits));
        // After the other advice, and only if the record can still have it.
        let is_other = |line: &&str| line.contains("warning: If the disks are from");
        let told: Vec<_> = left.iter().copied().filter(is_other).collect();
        assert_eq!(told.len(), usize::from(other.is_some()), "{name}: {errors}");
        if let Some(id) = other {
            assert!(
                told[0].contains(&format!("with the ID {id} ")),
                "{name}: {errors}"
            );
        }
        left.retain(|line| !is_other(line));
    }
    left.retain(|line| !others.iter().any(|other| line.contains(other)));
    assert_eq!(left, [""; 0], "{name}: {errors}");
    check_events(&name, case, &events.join().unwrap(), &errors);
    let Some(before) = record else {
        return;
    };
    let store = FileStore::open(&files.0.join(RECORD)).unwrap();
    let after = store.read().unwrap().unwrap().contents().clone();
    // The ID of a save is only in the files of the save, which are gone here.
    let has_saved = matches!(
        case.steps,
        [.., Save("succeeded"), Terminate(_) | Signal(TERM, None)]
            | [Save("succeeded"), Terminate(_), CannotRun, ..]
    );
    let saved = after.saved_state.filter(|_| has_saved);
    assert_eq!(saved.is_some(), has_saved, "{name}: {after:?}");
    let mut expected = case.record_after(&before, saved);
    // A restored VM gets another one when the record says that it is in use.
    if (moment.is_restored() || other.is_some()) && expected != before {
        assert_ne!(after.generation_id, before.generation_id, "{name}");
        expected.generation_id = after.generation_id;
    }
    assert_eq!(after, expected, "{name}: {errors}");
    // Nobody tells it after a panic of the main thread, if the process then ends by itself.
    let panics = matches!(case.guest, PanicsMain | RestoredPanicsMain);
    let is_told = match moment {
        // The signal wakes the main thread, which can be too late.
        SaveHangsAndNobodyGivesUp => is_warned,
        _ => expected.usage == Usage::InUse && !panics,
    };
    assert_eq!(is_warned, is_told, "{name}: {errors}");
    let is_saved = matches!(case.steps, [Save("succeeded"), Signal(..), ..]);
    // The restored VM has done nothing.
    let is_given = moment == TooLateAndMainStops;
    let expected = (is_told && (is_saved || is_given)).then_some(is_given);
    assert_eq!(told_data, expected, "{name}: {errors}");
}

/// Follows the events until the process closes the connection.
fn subscribe(socket: &Path) -> thread::JoinHandle<Vec<String>> {
    let client = open_subscription(socket);
    thread::spawn(move || {
        let replies = client.split(0).map(|reply| reply.unwrap());
        replies
            .map(|reply| String::from_utf8(reply).unwrap())
            .collect()
    })
}

/// How many bytes wait in the socket.
fn received(client: &BufReader<UnixStream>) -> usize {
    let mut size: libc::c_int = 0;
    // SAFETY: the call writes one integer.
    let result = unsafe { libc::ioctl(client.get_ref().as_raw_fd(), libc::FIONREAD, &mut size) };
    assert_eq!(result, 0);
    size as usize
}

/// Subscribes before there is an event. The first reply is taken.
fn open_subscription(socket: &Path) -> BufReader<UnixStream> {
    let start = Instant::now();
    let mut client = loop {
        match connect(socket) {
            Ok(client) => break client,
            Err(e) => assert!(start.elapsed() < TIMEOUT, "{e}"),
        }
        thread::sleep(Duration::from_millis(1));
    };
    let request = format!("{{\"method\":\"{VM}.Subscribe\",\"more\":true}}\0");
    client.get_mut().write_all(request.as_bytes()).unwrap();
    let mut first = Vec::new();
    client.read_until(0, &mut first).unwrap();
    let first = String::from_utf8(first).unwrap();
    assert!(first.contains(r#""events":[]"#), "{first}");
    client
}

/// The last event tells how the process ends, and there is only one of these. `errors` are the
/// messages of the process.
#[track_caller]
fn check_events(name: &str, case: &Case, replies: &[String], errors: &str) {
    let all = replies.concat();
    let count = |text: &str| all.matches(text).count();
    let reason = match case.code {
        0 if matches!(case.guest, TurnsOff | TurnsOffLater | RestoredTurnsOff) => "powered_off",
        0 | 5 => "terminated",
        130 | 143 => "signal",
        _ => "error",
    };
    assert_eq!(count(r#""kind":"ended""#), 1, "{name}: {all}");
    let last = replies.last().unwrap();
    let (_, end) = last.rsplit_once(r#""kind":"#).unwrap();
    let expected = format!(r#""ended","code":"{reason}""#);
    assert!(end.starts_with(&expected), "{name}: {last}");
    // It tells the same as the first line of the message, without the advice for the user of the
    // command, which is on the next one.
    let message = end.split_once(r#""message":""#).map(|(_, message)| {
        let (message, _) = message.rsplit_once(r#""}]"#).unwrap();
        message
    });
    // What can be lost comes before everything else, unless it is the reason for the exit code.
    let mut message = message.unwrap_or_default();
    for line in [WRITE_WAITS, WRITE_UNKNOWN, WRITE_DROPPED, WRITE_REMOVED] {
        let is_reason = case.code == 5 && line == WRITE_WAITS;
        if case.messages.contains(&line) && !is_reason {
            let loss = line.strip_prefix("warning: ").unwrap();
            let rest = message.strip_prefix(loss);
            let rest = rest.unwrap_or_else(|| panic!("{name}: {loss} is not in {last}"));
            message = rest.strip_prefix("; ").unwrap_or(rest);
        }
    }
    let error = |start| {
        let lines = errors.lines().filter_map(|line| line.split_once(start));
        lines.map(|(_, error)| error).next().unwrap()
    };
    let expected = match case.code {
        0 => None,
        130 => Some(BY_INT),
        143 => Some(BY_TERM),
        1 if case.moment.is_restored() => Some(error(NOT_RESTORED)),
        1 => Some(error(NOT_STARTED)),
        5 => Some(error(LOSS)),
        // The rest is a backtrace, or the thread stops before it.
        _ => {
            assert_ne!(message, "", "{name}: {last}");
            let is_known = errors.contains(message) || message == "the main thread panicked";
            assert!(is_known, "{name}: {last}");
            Some(message)
        }
    };
    assert_eq!(message, expected.unwrap_or_default(), "{name}: {last}");
    // Only the last reply is not followed by another one.
    assert_eq!(
        count(r#""continues":true"#),
        replies.len() - 1,
        "{name}: {all}"
    );
    assert!(!last.contains("continues"), "{name}: {last}");
    // None is missing, and none comes twice.
    let sequences = all.split(r#""sequence":"#).skip(1).map(|rest| {
        let end = rest.find(|c: char| !c.is_ascii_digit()).unwrap();
        rest[..end].parse::<usize>().unwrap()
    });
    assert!(sequences.eq(1..=count(r#""sequence":"#)), "{name}: {all}");
    // Both events are about the VM that ends. No case has more than one reset.
    let is_reset = |message: &&str| [RESTARTS, RESTARTS_BY_API].contains(message);
    let boot = case.messages.iter().filter(|m| is_reset(m)).count();
    let has_boot = |start: &str| start.ends_with(&format!(r#""boot":{boot},"#));
    assert!(
        has_boot(last.rsplit_once(r#""kind":"#).unwrap().0),
        "{name}: {last}"
    );
    let shutting_down: Vec<_> = all.split(r#""kind":"shutting_down","#).collect();
    for (before, after) in shutting_down.iter().zip(&shutting_down[1..]) {
        assert!(has_boot(before), "{name}: {all}");
        let first = case.steps.iter().find_map(|step| match step {
            Signal(signal, _) => Some(*signal),
            _ => None,
        });
        let code = match first {
            Some(INT) => r#""code":"sigint"}"#,
            _ => r#""code":"sigterm"}"#,
        };
        assert!(after.starts_with(code), "{name}: {all}");
    }
    let asks_guest = case.messages.iter().any(|m| m.contains("waiting up to"));
    let count_of_requests = shutting_down.len() - 1;
    assert_eq!(count_of_requests, usize::from(asks_guest), "{name}: {all}");
    let waits = usize::from(case.messages.contains(&WAITS_AFTER_FAILURE));
    if case.moment != RunningUntilAsked {
        assert_eq!(count(r#""kind":"failed""#), waits, "{name}: {all}");
    }
    // Whoever waits for a job learns its end, also if that is only decided now.
    let jobs = |code| count(&format!(r#""kind":"job","code":"{code}""#));
    let ends = ["succeeded", "failed", "canceled"].map(jobs);
    assert_eq!(jobs("running"), ends.iter().sum(), "{name}: {all}");
    let has_save = |step: &Step| matches!(step, Save(_));
    if format!("{:?}", case.moment).contains("Sav") {
        assert_eq!(ends, [0, 0, 1], "{name}: {all}");
    } else {
        let saves = case.steps.iter().filter(|step| has_save(step)).count();
        assert_eq!(jobs("running"), saves, "{name}: {all}");
    }
    let resets = usize::from(case.messages.contains(&RESTARTS));
    assert_eq!(
        count(r#""kind":"reset","code":"guest""#),
        resets,
        "{name}: {all}"
    );
}

/// The VM and the others go on, and the process does not wait for long at its end.
#[test]
fn subscribers_that_read_nothing_stop_nobody() {
    // On a busy host, everything can take longer. After 60 seconds, the API gives up the clients, and
    // there is nobody to wait for any more. Another attempt follows in both cases.
    let is_fast = (0..10).any(|i| {
        let files = Files::new(&format!("many-events-{i}"), &boot::bzimage(reset_once()));
        fs::remove_file(files.0.join("disk")).unwrap();
        let kernel = files.0.join("kernel");
        files.replace("kernel", make_pipe);
        let (_directory, socket) = add_socket(&files);
        let name = "run::defects::end::process_with_many_events";
        let (mut process, _lines, errors) = files.start_test(name, false);
        let mut stuck: Vec<_> = (0..12).map(|_| open_subscription(&socket)).collect();
        write_to_reader(&kernel, &boot::bzimage(reset_once()));
        // There is little room for more connections. While another test starts a process, that one
        // can have the last connections too, so the VMM does not see that they are closed.
        let ask = |method: &str| {
            let start = Instant::now();
            loop {
                match ask(&socket, method) {
                    Ok(reply) => return reply,
                    Err(e) => assert!(start.elapsed() < TIMEOUT, "{method}: {e}"),
                }
                thread::sleep(Duration::from_millis(1));
            }
        };
        let number = |name: &str| {
            let status = ask("GetStatus");
            let (_, rest) = status.split_once(&format!("\"{name}\":")).unwrap();
            let end = rest.find(|c: char| !c.is_ascii_digit()).unwrap();
            rest[..end].parse::<usize>().unwrap()
        };
        let wait_for_more = |name: &str, more: usize| {
            let start = Instant::now();
            while number(name) < more {
                assert!(start.elapsed() < TIMEOUT, "{name}");
                thread::sleep(Duration::from_millis(1));
            }
        };
        // Each reply comes after the API has looked at all clients. If one of them has not got more
        // although there are new events, its socket is full.
        for client in &stuck {
            let start = Instant::now();
            let mut unchanged = 0;
            let mut last = 0;
            while unchanged < 5 {
                assert!(start.elapsed() < TIMEOUT);
                wait_for_more("sequence", number("sequence") + 1);
                number("sequence");
                let now = received(client);
                unchanged = if now == last { unchanged + 1 } else { 0 };
                last = now;
            }
            assert!(last > 10_000, "{last}");
        }
        // Whoever has lost events can learn from the status what they have changed.
        let mut late = stuck.pop().unwrap();
        let reply = loop {
            let mut reply = Vec::new();
            if late.read_until(0, &mut reply).unwrap() == 0 {
                println!("the API has given up the client");
                return false;
            }
            let reply = String::from_utf8(reply).unwrap();
            if reply.contains(r#""missed":true"#) {
                break reply;
            }
        };
        for name in ["sequence", "boot"] {
            let (_, last) = reply.rsplit_once(&format!("\"{name}\":")).unwrap();
            let end = last.find(|c: char| !c.is_ascii_digit()).unwrap();
            let last: usize = last[..end].parse().unwrap();
            assert!(number(name) >= last, "{name}: {reply}");
        }
        drop(late);
        // The main thread adds the events of the VM, and does not wait for a client.
        let boot = number("boot");
        wait_for_more("boot", boot + 2);

        let start = Instant::now();
        // There can be no reply if the host is busy, because the process does not wait for long.
        while self::ask(&socket, "Terminate").is_err() && socket.exists() {
            assert!(start.elapsed() < TIMEOUT);
            thread::sleep(Duration::from_millis(1));
        }
        let code = process.wait().code();
        let took = start.elapsed();
        let errors = errors.join().unwrap();
        assert_eq!(code, Some(0), "{errors}");
        // The sockets were full, so these do not have the end, and the process did wait.
        for client in &mut stuck {
            let mut all = Vec::new();
            let _ = client.read_to_end(&mut all);
            let all = String::from_utf8(all).unwrap();
            assert!(all.contains(r#""events":[{"#), "{all}");
            assert!(!all.contains(r#""kind":"ended""#), "{errors}");
        }
        println!("{took:?}");
        (Duration::from_secs(1)..Duration::from_secs(5)).contains(&took)
    });
    assert!(
        is_fast,
        "the process does not wait for the clients, or too long"
    );
}

/// The process ends with 0, so the status must not look like a failure. This takes 30 seconds, until
/// the VM gives up the other vCPU.
#[test]
fn what_is_left_of_a_vm_without_power_is_no_error() {
    let files = Files::new("left", &boot::bzimage(stop_after_power_off()));
    files.add(MOMENT, b"Running");
    let (_directory, socket) = add_socket(&files);
    let (mut process, lines, errors) = files.start_test(PROCESS, false);
    wait_for(&lines, MARK.trim_end());
    let status = ask(&socket, "GetStatus").unwrap();
    assert!(status.contains(ENDED), "{status}");
    assert!(!status.contains("cannot end the VM"), "{status}");
    send(&process, TERM);
    let code = process.wait().code();
    let errors = errors.join().unwrap();
    assert_eq!(code, Some(0), "{errors}");
    assert!(errors.contains("its end is not complete"), "{errors}");
}

/// The guest has already turned its power off, so its last output is as important as without the
/// request. This takes 30 seconds, until the VM gives up the other vCPU.
#[test]
fn a_request_after_the_power_is_off_does_not_shorten_the_wait_for_the_output() {
    for (name, kernel, patience) in [
        ("late-request", block_and_power_off(), "10s"),
        ("request", only_wait(), "1s"),
    ] {
        let files = Files::new(name, &boot::bzimage(kernel));
        fs::remove_file(files.0.join("disk")).unwrap();
        files.add(MOMENT, b"Running");
        files.add(PATIENCE, b"");
        let (_directory, socket) = add_socket(&files);
        let (mut process, _lines, errors) = files.start_test(PROCESS, false);
        let has_power = kernel == only_wait();
        let state = match has_power {
            true => r#""state":"running","pause"#,
            false => ENDING,
        };
        wait_for_status(&socket, state);
        ask(&socket, "Terminate").unwrap();
        let code = process.wait().code();
        let errors = errors.join().unwrap();
        assert_eq!(code, Some(0), "{errors}");
        assert_eq!(errors.contains(BY_API), has_power, "{errors}");
        let expected = format!("{WAITS_FOR_OUTPUT}{patience}\n");
        assert!(errors.contains(&expected), "{errors}");
    }
}

/// Nobody reads the messages, so the process waits at its end, and the API can still tell why.
#[test]
fn the_status_tells_that_the_main_thread_has_panicked() {
    let files = Files::new("main-panics", b"");
    let (_directory, socket) = add_socket(&files);
    // The socket is removed before the process waits, so this needs a connection from before. The
    // process gets the kernel only then.
    let (_process, _errors, client) = connect_before_the_kernel(&files, &socket);
    write_to_reader(&files.0.join("kernel"), &boot::bzimage(panic_main()));
    let mut client = BufReader::new(client);
    let start = Instant::now();
    let mut status = String::new();
    while !status.contains(ENDED) {
        assert!(start.elapsed() < TIMEOUT, "{status}");
        status = call(&mut client, "GetStatus").unwrap();
        thread::sleep(Duration::from_millis(1));
    }
    assert!(
        status.contains(r#""error":"the main thread panicked""#),
        "{status}"
    );
    // The VM knows how often it was reset, but it has no vCPU any more.
    assert!(status.contains(r#""vcpus":[]"#), "{status}");
    assert!(status.contains(r#""boot":1"#), "{status}");
}
