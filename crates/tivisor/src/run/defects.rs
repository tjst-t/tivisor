//! `tivisor run` with defects that only exist in the tests of this program.

use std::ffi::OsString;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};
use std::{fs, iter, process, thread};

use tivisor::bus::{BusEditor, BusError, ConfigChange, Device};
use tivisor::ownership::{FileStore, RecordStore, Usage};
use tivisor::pci::PciFunction;
use tivisor::vm::RamAllocation;

use super::*;
use crate::disk_file::DiskKind;
use crate::test_process::{Process, TIMEOUT, VARIABLE, fill, full_pipe, read};

#[macro_use]
#[path = "../../tests/common/mod.rs"]
mod common;
#[path = "../../tests/common/boot.rs"]
mod boot;
#[path = "../../tests/common/descriptors.rs"]
mod descriptors;
#[path = "../../tests/common/directory.rs"]
mod directory;
#[path = "../../tests/common/efi.rs"]
mod efi;
pub(super) mod end;
mod lists;
mod no_files;
mod power_off;
pub(super) mod prepared;
mod state;

/// The guest reads these ports.
const PORTS: u16 = 0x310;
const BLOCK: u64 = 0;
const IS_BLOCKED: u64 = 1;
const PANIC: u64 = 2;
const PANIC_LATER: u64 = 3;
/// The next one stops at [`before_report`].
const STOP_LATER: u64 = 4;
/// Like [`PANIC_LATER`], but the main thread stops while it drops its variables.
const PANIC_AND_STOP_LATER: u64 = 5;
/// Like [`PANIC`], but [`before_backtrace`] stops.
const PANIC_WITH_SLOW_BACKTRACE: u64 = 6;
/// Like [`PANIC`], but the thread stops at [`in_panic_hook`].
const PANIC_AND_STOP: u64 = 7;
/// Whether the control thread stops, see [`end::on_event`].
const CONTROL_STOPS: u64 = 8;
/// Whether somebody has asked for the end, see [`end::was_asked`].
const IS_ASKED: u64 = 9;
/// Like [`PANIC`], but only the first time.
const PANIC_ONCE: u64 = 10;
/// One more than the ones above. The guest reads 0 there.
const PORT_COUNT: u32 = 12;

/// The test that is the process. Its thread has the same name.
const PROCESS: &str = "run::defects::process_with_defects";
/// The same with longer limits, see [`is_patient`].
const PATIENT_PROCESS: &str = "run::defects::patient_process_with_defects";
/// What the process prints just before a panic of a vCPU, or before it stops. The threads with a
/// list of system calls can only write this number of bytes, because an eventfd needs it.
const MARK: &str = "reached\n";
const _: () = assert!(MARK.len() == 8);

/// The message of [`finishes`], before the name of the thread.
const FINISHES: &str = "test: the process is ended by ";

/// The message of [`waits_for_output`], before the time.
const WAITS_FOR_OUTPUT: &str = "test: the patience for the output is ";

static BLOCKED: AtomicBool = AtomicBool::new(false);
static MARKS_BLOCK: AtomicBool = AtomicBool::new(false);
static HAS_PANICKED: AtomicBool = AtomicBool::new(false);
static PANIC_IN_NEXT_VM: AtomicBool = AtomicBool::new(false);
static STOP_AFTER_PANIC: AtomicBool = AtomicBool::new(false);
static STOP_BEFORE_REPORT: AtomicBool = AtomicBool::new(false);
static STOP_AFTER_ENDED: AtomicBool = AtomicBool::new(false);
static STOP_AFTER_LAST_EVENT: AtomicBool = AtomicBool::new(false);
static STOP_BEFORE_BACKTRACE: AtomicBool = AtomicBool::new(false);
static STOP_IN_HOOK: AtomicBool = AtomicBool::new(false);
static IS_PATIENT: AtomicBool = AtomicBool::new(false);
static FORBIDS_FILES: AtomicBool = AtomicBool::new(false);
static SLOW_NAMES: AtomicBool = AtomicBool::new(false);
static REPORTS_END: AtomicBool = AtomicBool::new(false);
static STOP_BEFORE_FINISH: AtomicBool = AtomicBool::new(false);
static SLOW_REPLY: AtomicBool = AtomicBool::new(false);
static REPORTS_PATIENCE: AtomicBool = AtomicBool::new(false);
static SHORT_POWER_OFF: AtomicBool = AtomicBool::new(false);
static STOP_BEFORE_VM: AtomicBool = AtomicBool::new(false);
static STOP_BEFORE_SIGNAL_CHECK: AtomicBool = AtomicBool::new(false);
static IS_RESTRICTED: AtomicBool = AtomicBool::new(false);

fn print_mark() {
    let _ = io::stdout().write_all(MARK.as_bytes());
}

/// Tells the test and never returns, as if this took very long.
fn stop() -> ! {
    print_mark();
    loop {
        thread::park();
    }
}

/// The signals can be handled, and there is no VM yet.
pub(super) fn after_start(interruption: &Arc<Mutex<Interruption>>) {
    end::after_start(interruption);
}

/// The signals can be handled, and the guest has not run yet.
pub(super) fn before_start(interruption: &Arc<Mutex<Interruption>>) {
    power_off::before_start(interruption);
    end::before_start(interruption);
}

/// Nobody has written that the VM is in use yet, but its end waits for the record now.
pub(super) fn before_record(interruption: &Mutex<Interruption>) {
    end::before_record(interruption);
}

/// The control thread of the VM tells what has happened.
pub(super) fn on_event(event: &Event) {
    end::on_event(event);
}

/// Lets a test stop when this device of a restored VM continues.
pub(super) fn watch(function: Arc<dyn PciFunction>) -> Arc<dyn PciFunction> {
    end::watch(function)
}

/// The main thread knows how the VM has ended, and nobody else does yet.
pub(super) fn before_report() {
    if STOP_BEFORE_REPORT.load(Ordering::SeqCst) {
        stop();
    }
    end::before_report();
}

/// The end is requested, and the client of the API has no reply yet.
pub(super) fn before_reply() {
    if SLOW_REPLY.load(Ordering::SeqCst) {
        thread::park_timeout(Duration::from_millis(300));
    }
}

/// The thread for signals has decided how the process ends, and is about to end it.
pub(super) fn before_end_by_signal() {
    end::before_end_by_signal();
}

/// This thread does what ends the process.
pub(super) fn finishes(messages: &Output) {
    if REPORTS_END.load(Ordering::SeqCst) {
        let thread = thread::current();
        let name = match thread.name() {
            Some("signals") => "signals",
            _ => "main",
        };
        messages.message(&format!("{FINISHES}{name}"));
    }
}

/// The main thread waits for the output as long as somebody takes something in each `patience`.
pub(super) fn waits_for_output(patience: Duration, messages: &Output) {
    if REPORTS_PATIENCE.load(Ordering::SeqCst) {
        messages.message(&format!("{WAITS_FOR_OUTPUT}{patience:?}"));
    }
}

/// The clients know that the VM has ended, and the main thread has not left its function.
pub(super) fn after_ended() {
    if STOP_AFTER_ENDED.load(Ordering::SeqCst) {
        stop();
    }
}

/// Whoever has subscribed learns now that the VM has ended.
pub(super) fn after_last_event() {
    if STOP_AFTER_LAST_EVENT.load(Ordering::SeqCst) {
        stop();
    }
}

/// How long the guest can take to turn its power off, if a test wants another time than usual.
pub(super) fn power_off_timeout() -> Option<Duration> {
    SHORT_POWER_OFF
        .load(Ordering::SeqCst)
        .then_some(Duration::from_secs(1))
}

/// It is decided how the process ends, and nobody has begun to end it.
pub(super) fn before_finish() {
    if STOP_BEFORE_FINISH.load(Ordering::SeqCst) {
        stop();
    }
}

/// Called before the names of the functions in a backtrace are looked up.
pub(crate) fn before_backtrace() {
    if STOP_BEFORE_BACKTRACE.load(Ordering::SeqCst) {
        stop();
    }
}

/// Called before the thread for backtraces looks up the first names, and is restricted.
pub(crate) fn before_names() {
    if SLOW_NAMES.load(Ordering::SeqCst) {
        thread::sleep(Duration::from_secs(2));
    }
}

/// Called when the panic of the VM or the main thread should be known.
pub(crate) fn in_panic_hook() {
    if STOP_IN_HOOK.load(Ordering::SeqCst) {
        stop();
    }
}

/// Whether the process waits longer than usual for everything. For tests of what happens before
/// these limits, on a busy host.
pub(super) fn is_patient() -> bool {
    IS_PATIENT.load(Ordering::SeqCst)
}

/// The process is about to find out whether it can stop a vCPU.
pub(super) fn before_signal_check() {
    if STOP_BEFORE_SIGNAL_CHECK.load(Ordering::SeqCst) {
        stop();
    }
}

/// Everything in the process is restricted now. Ends the process with SIGSYS as soon as it opens a
/// file, or stops, if its test wants that.
pub(super) fn before_vm() {
    IS_RESTRICTED.store(true, Ordering::SeqCst);
    if STOP_BEFORE_VM.load(Ordering::SeqCst) {
        stop();
    }
    if FORBIDS_FILES.load(Ordering::SeqCst) {
        no_files::forbid();
    }
}

/// Called before the state of a saved VM is read. Also finds code that reads it too early, but
/// reports the error later.
pub(crate) fn before_state() {
    let is_restricted = IS_RESTRICTED.load(Ordering::SeqCst);
    assert!(is_restricted, "the state is read before the restrictions");
}

struct StopIfPanicking;

impl Drop for StopIfPanicking {
    fn drop(&mut self) {
        if thread::panicking() && STOP_AFTER_PANIC.load(Ordering::SeqCst) {
            stop();
        }
    }
}

struct Defects;

impl Device for Defects {
    fn read(&self, offset: u64, data: &mut [u8]) -> Option<ConfigChange> {
        data.fill(0);
        match offset {
            BLOCK => {
                BLOCKED.store(true, Ordering::SeqCst);
                if MARKS_BLOCK.load(Ordering::SeqCst) {
                    print_mark();
                }
                loop {
                    thread::park();
                }
            }
            IS_BLOCKED => data.fill(BLOCKED.load(Ordering::SeqCst).into()),
            CONTROL_STOPS => data.fill(end::control_stops().into()),
            IS_ASKED => data.fill(end::was_asked().into()),
            PANIC_ONCE if HAS_PANICKED.swap(true, Ordering::SeqCst) => {}
            PANIC | PANIC_ONCE => {
                print_mark();
                panic!("a vCPU, as the test wants");
            }
            PANIC_LATER => PANIC_IN_NEXT_VM.store(true, Ordering::SeqCst),
            STOP_LATER => STOP_BEFORE_REPORT.store(true, Ordering::SeqCst),
            PANIC_AND_STOP_LATER => {
                STOP_AFTER_PANIC.store(true, Ordering::SeqCst);
                PANIC_IN_NEXT_VM.store(true, Ordering::SeqCst);
            }
            PANIC_WITH_SLOW_BACKTRACE => {
                STOP_BEFORE_BACKTRACE.store(true, Ordering::SeqCst);
                panic!("a vCPU, as the test wants");
            }
            PANIC_AND_STOP => {
                STOP_IN_HOOK.store(true, Ordering::SeqCst);
                panic!("a vCPU, as the test wants");
            }
            _ => {}
        }
        None
    }

    fn write(&self, _: u64, _: &[u8]) -> Option<ConfigChange> {
        None
    }
}

/// Adds the device above to every VM. The main thread calls this.
pub(super) fn add_device(editor: &mut BusEditor) -> Result<(), BusError> {
    let _stop = StopIfPanicking;
    end::in_vm();
    assert!(
        !PANIC_IN_NEXT_VM.load(Ordering::SeqCst),
        "the main thread, as the test wants"
    );
    editor.add_ports(PORTS, PORT_COUNT, Arc::new(Defects))
}

/// What the tests below run in a process of its own.
#[test]
#[ignore = "another test runs this"]
fn process_with_defects() {
    if let Some(kernel) = std::env::var_os(VARIABLE) {
        process::exit(run_vm(&kernel).into());
    }
}

#[test]
#[ignore = "another test runs this"]
fn patient_process_with_defects() {
    IS_PATIENT.store(true, Ordering::SeqCst);
    process_with_defects();
}

#[test]
#[ignore = "another test runs this"]
fn process_with_slow_names() {
    SLOW_NAMES.store(true, Ordering::SeqCst);
    STOP_BEFORE_VM.store(true, Ordering::SeqCst);
    process_with_defects();
}

#[test]
#[ignore = "another test runs this"]
fn process_that_stops_before_the_signal_check() {
    STOP_BEFORE_SIGNAL_CHECK.store(true, Ordering::SeqCst);
    process_with_defects();
}

/// The end of the name of the ownership record of a VM, if it has one.
const RECORD: &str = "record";

fn new_vm(cpus: u32, memory: u64) -> VmSource {
    VmSource::New(NewVm {
        cpus,
        memory,
        identity: SystemIdentity::default(),
    })
}

fn exit_code_of(arguments: Arguments) -> u8 {
    exit_code(&arguments, arguments.find_files(), Vec::new())
}

fn run_vm(kernel: &OsString) -> u8 {
    exit_code_of(Arguments {
        disks: Vec::new(),
        nics: Vec::new(),
        api: None,
        boot: Boot::Kernel {
            kernel: kernel.into(),
            initramfs: None,
            command_line: OsString::new(),
        },
        source: new_vm(2, 64 << 20),
        allocation: RamAllocation::OnDemand,
        isolation: true,
        ownership: ownership::Arguments::for_test(Path::new(kernel).with_extension(RECORD), false),
        variables: None,
        failure_timeout: Duration::ZERO,
        write_errors: WriteErrors::Report,
        paused: false,
    })
}

/// A file with a kernel, which is deleted at the end.
struct Kernel(PathBuf);

impl Kernel {
    fn new(name: &str, code: &[u8]) -> Self {
        let path = std::env::temp_dir().join(format!("tivisor-{name}-{}", process::id()));
        fs::write(&path, boot::bzimage(code)).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        Self(path)
    }

    fn start(&self, stdout: Stdio, stderr: Stdio) -> Process {
        Process::start(PROCESS, self.0.as_os_str(), stdout, stderr)
    }

    /// Starts the process and waits until it has printed [`MARK`].
    fn start_and_wait_for_mark(&self, stderr: Stdio, backtrace: bool) -> Process {
        self.start_other_and_wait_for_mark(PROCESS, stderr, backtrace)
    }

    fn start_other_and_wait_for_mark(&self, name: &str, stderr: Stdio, backtrace: bool) -> Process {
        let (output, stdout) = io::pipe().unwrap();
        let value = self.0.as_os_str();
        let process = Process::start_with(name, value, stdout.into(), stderr, backtrace);
        let (sender, marked) = mpsc::channel();
        thread::spawn(move || {
            let lines = BufReader::new(output).lines();
            for line in lines.map_while(Result::ok) {
                if line.ends_with(MARK.trim_end()) {
                    let _ = sender.send(());
                }
            }
        });
        marked.recv_timeout(TIMEOUT).unwrap();
        process
    }

    /// Returns the exit code and the messages.
    fn run(&self) -> (Option<i32>, String) {
        let (reader, writer) = io::pipe().unwrap();
        let mut process = self.start(Stdio::null(), writer.into());
        let errors = read(reader);
        let code = process.wait().code();
        (code, errors.join().unwrap())
    }
}

impl Drop for Kernel {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
        // Most tests have none.
        let _ = fs::remove_dir_all(self.0.with_extension(RECORD));
    }
}

machine_code!(only_wait, "2: hlt", "jmp 2b");

machine_code!(
    panic_vcpu,
    "mov edx, 0x312",
    "in al, dx",
    "2: hlt",
    "jmp 2b",
);

// The main thread adds the devices again after the reset.
machine_code!(
    panic_main,
    "mov edx, 0x313",
    "in al, dx",
    "mov al, 0xfe",
    "out 0x64, al",
    "2: hlt",
    "jmp 2b",
);

// Starts the other vCPU, which a device then blocks, and turns the power off.
macro_rules! block_and_power_off {
    ($name:ident $(, $first:literal)*) => {
        machine_code!(
            $name,
            $($first,)*
            "lea rsi, [rip + 5f]",
            "mov edi, 0x9000",
            "mov ecx, 8",
            "rep movsb",
            "mov ecx, 0x1b", // the x2APIC mode
            "rdmsr",
            "or eax, 1 << 10",
            "wrmsr",
            "xor edx, edx",
            "mov ecx, 0x80f",
            "mov eax, 0x1ff",
            "wrmsr",
            "mov ecx, 0x830", // INIT and SIPI to all others
            "mov eax, 0xc4500",
            "wrmsr",
            "mov eax, 0xc4609",
            "wrmsr",
            "mov edx, 0x311",
            "3: in al, dx",
            "test al, al",
            "je 3b",
            "mov edx, 0x605",
            "mov al, 0x20",
            "out dx, al",
            "2: hlt",
            "jmp 2b",
            // In real mode: mov dx, 0x310; in al, dx; hlt; jmp to the hlt
            "5: .byte 0xba, 0x10, 0x03, 0xec, 0xf4, 0xeb, 0xfd, 0",
        );
    };
}

block_and_power_off!(block_and_power_off);
block_and_power_off!(stop_after_power_off, "mov edx, 0x314", "in al, dx");

machine_code!(
    panic_main_and_stop,
    "mov edx, 0x315",
    "in al, dx",
    "mov al, 0xfe",
    "out 0x64, al",
    "2: hlt",
    "jmp 2b",
);

machine_code!(
    panic_vcpu_with_slow_backtrace,
    "mov edx, 0x316",
    "in al, dx",
    "2: hlt",
    "jmp 2b",
);

machine_code!(
    panic_vcpu_and_stop,
    "mov edx, 0x317",
    "in al, dx",
    "2: hlt",
    "jmp 2b",
);

/// Also shows that `run` reports panics as messages.
#[test]
fn a_panic_has_the_exit_code_of_a_failure() {
    for (name, code, thread, what) in [
        ("panic-vcpu", panic_vcpu(), "vcpu-0", "a vCPU"),
        ("panic-main", panic_main(), PROCESS, "the main thread"),
    ] {
        let (code, errors) = Kernel::new(name, code).run();
        assert_eq!(code, Some(3), "{errors}");
        let begin = format!("tivisor: error in TiVisor: thread '{thread}' panicked at ");
        assert!(errors.contains(&begin), "{errors}");
        let reason = format!("\ntivisor: {what}, as the test wants\n");
        assert!(errors.contains(&reason), "{errors}");
        assert!(
            errors.lines().all(|l| l.starts_with("tivisor: ")),
            "{errors}"
        );
    }
}

/// The thread for backtraces is not restricted while it looks up names. The main thread has to wait
/// for that, because nothing else would tell that it was too early.
#[test]
fn all_threads_are_restricted_before_the_vm() {
    let kernel = Kernel::new("slow-names", panic_vcpu());
    let name = "run::defects::process_with_slow_names";
    let process = kernel.start_other_and_wait_for_mark(name, Stdio::inherit(), false);
    let own = lists::number_of_lists(process::id(), None);
    let of = |name| lists::number_of_lists(process.0.id(), Some(name));
    // One for all threads of the process, and one for this thread.
    assert_eq!(of("signals"), own + 2);
    assert_eq!(of("backtraces"), own + 2);
}

/// The restrictions could refuse the signal, and a check before them would not notice that.
#[test]
fn the_signal_is_checked_with_all_restrictions() {
    let kernel = Kernel::new("signal-check", only_wait());
    let name = "run::defects::process_that_stops_before_the_signal_check";
    let process = kernel.start_other_and_wait_for_mark(name, Stdio::inherit(), false);
    let own = lists::number_of_lists(process::id(), None);
    // The thread of the test is the main one of the product. The kernel cuts its name.
    let main = lists::number_of_lists(process.0.id(), Some(&name[..15]));
    assert_eq!(main, own + 1);
}

/// The VM has a result, although one of its threads never ends. This takes 30 seconds.
#[test]
fn a_vcpu_that_does_not_end_does_not_change_that_the_power_is_off() {
    let kernel = Kernel::new("block", block_and_power_off());
    let record = kernel.0.with_extension(RECORD);
    end::create_record(&record, None);
    let (code, errors) = kernel.run();
    assert_eq!(code, Some(0), "{errors}");
    let warning = "warning: the power of the VM is off, but its end is not complete: \
                   cannot end the VM: vCPUs [1] did not answer in time";
    assert!(errors.contains(warning), "{errors}");
    // The record cannot say that it was stopped, because the vCPU could still use the disks.
    let reason = "the guest has turned the power off, but a part of the VM did not end in time; the \
                  record can now say that the VM was not stopped properly";
    assert!(errors.contains(reason), "{errors}");
    let store = FileStore::open(&record).unwrap();
    let contents = store.read().unwrap().unwrap().contents().clone();
    assert_eq!(contents.usage, Usage::InUse);
}

/// Nobody reads the messages, so the message of the panic has to wait. That must not delay
/// what the VM knows about the failure.
#[test]
fn two_signals_after_a_panic_do_not_hide_the_failure() {
    let kernel = Kernel::new("signals", panic_vcpu());
    let (_errors, full) = full_pipe();
    let mut process = kernel.start_and_wait_for_mark(full.into(), false);
    // Until the thread has ended, or waits for something for longer than it needs.
    let start = Instant::now();
    let mut waits = 0;
    while let Some(state) = state_of_thread(process.0.id(), "vcpu-0")
        && waits < 100
    {
        assert!(start.elapsed() < TIMEOUT, "the vCPU does not end");
        waits = if state == 'S' { waits + 1 } else { 0 };
        thread::sleep(Duration::from_millis(1));
    }
    send_two_signals(&process);
    assert_eq!(process.wait().code(), Some(3));
}

fn send_two_signals(process: &Process) {
    for signal in [libc::SIGINT, libc::SIGTERM] {
        // SAFETY: nobody has waited for the process yet, so the ID is still its own.
        assert_eq!(unsafe { libc::kill(process.0.id() as i32, signal) }, 0);
    }
}

/// The process stops where it already knows the result, but has not said so yet.
#[test]
fn two_signals_do_not_change_a_result_that_is_known() {
    for (name, code, expected, message) in [
        (
            "slow-backtrace",
            panic_vcpu_with_slow_backtrace(),
            3,
            "error: the VM cannot continue: the thread of vCPU 0 panicked\n",
        ),
        (
            "stop-in-hook",
            panic_vcpu_and_stop(),
            3,
            "error: the VM cannot continue: the thread of vCPU 0 panicked\n",
        ),
        (
            "stop-main",
            panic_main_and_stop(),
            3,
            "error: the main thread panicked\n",
        ),
        // This takes 30 seconds, until the VM gives up the other vCPU.
        (
            "stop-report",
            stop_after_power_off(),
            0,
            "warning: the power of the VM is off, but its end is not complete: ",
        ),
    ] {
        let kernel = Kernel::new(name, code);
        let (reader, writer) = io::pipe().unwrap();
        let mut process = kernel.start_and_wait_for_mark(writer.into(), true);
        let errors = read(reader);
        send_two_signals(&process);
        let code = process.wait().code();
        let errors = errors.join().unwrap();
        assert_eq!(code, Some(expected), "{name}: {errors}");
        assert!(errors.contains(message), "{name}: {errors}");
    }
}

/// The names come from another thread, and the process waits for it at the end.
#[test]
fn a_backtrace_is_a_message() {
    let kernel = Kernel::new("backtrace", panic_vcpu());
    let (reader, writer) = io::pipe().unwrap();
    let writer = writer.into();
    let mut process = kernel.start_other_and_wait_for_mark(PATIENT_PROCESS, writer, true);
    let errors = read(reader);
    assert_eq!(process.wait().code(), Some(3));
    let errors = errors.join().unwrap();
    let begin = "tivisor: backtrace of thread 'vcpu-0' at ";
    let (_, backtrace) = errors.split_once(begin).expect(&errors);
    assert!(backtrace.contains("Defects"), "{errors}");
    assert!(
        errors.lines().all(|l| l.starts_with("tivisor: ")),
        "{errors}"
    );
}

/// The state of the first thread with this name, for example `S` if it waits.
fn state_of_thread(process: u32, name: &str) -> Option<char> {
    let tasks = fs::read_dir(format!("/proc/{process}/task")).ok()?;
    tasks.flatten().find_map(|task| {
        let stat = fs::read_to_string(task.path().join("stat")).ok()?;
        let (begin, rest) = stat.rsplit_once(") ")?;
        begin
            .ends_with(&format!("({name}"))
            .then(|| rest.chars().next())?
    })
}
