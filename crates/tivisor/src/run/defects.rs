//! `tivisor run` with defects that only exist in the tests of this program.

use std::ffi::OsString;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use std::{fs, process, thread};

use tivisor::bus::{BusEditor, BusError, ConfigChange, Device};
use tivisor::vm::RamAllocation;

use super::*;
use crate::test_process::{Process, TIMEOUT, VARIABLE, full_pipe, read};

#[macro_use]
#[path = "../../tests/common/mod.rs"]
mod common;
#[path = "../../tests/common/boot.rs"]
mod boot;

/// The guest reads these ports.
const PORTS: u16 = 0x310;
const BLOCK: u64 = 0;
const IS_BLOCKED: u64 = 1;
const PANIC: u64 = 2;
const PANIC_LATER: u64 = 3;
const PORT_COUNT: u32 = 4;

/// The test that is the process. Its thread has the same name.
const PROCESS: &str = "run::defects::process_with_defects";
/// What the process prints just before a panic of a vCPU.
const MARK: &str = "now\n";

static BLOCKED: AtomicBool = AtomicBool::new(false);
static PANIC_IN_NEXT_VM: AtomicBool = AtomicBool::new(false);

struct Defects;

impl Device for Defects {
    fn read(&self, offset: u64, data: &mut [u8]) -> Option<ConfigChange> {
        data.fill(0);
        match offset {
            BLOCK => {
                BLOCKED.store(true, Ordering::SeqCst);
                loop {
                    thread::park();
                }
            }
            IS_BLOCKED => data.fill(BLOCKED.load(Ordering::SeqCst).into()),
            PANIC => {
                let _ = io::stdout().write_all(MARK.as_bytes());
                panic!("a vCPU, as the test wants");
            }
            PANIC_LATER => PANIC_IN_NEXT_VM.store(true, Ordering::SeqCst),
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

fn run_vm(kernel: &OsString) -> u8 {
    exit_code(&Arguments {
        disks: Vec::new(),
        kernel: kernel.into(),
        initramfs: None,
        command_line: OsString::new(),
        cpus: 2,
        memory: 64 << 20,
        allocation: RamAllocation::OnDemand,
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
    }
}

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
machine_code!(
    block_and_power_off,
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

/// The VM has a result, although one of its threads never ends. This takes 30 seconds.
#[test]
fn a_vcpu_that_does_not_end_does_not_change_that_the_power_is_off() {
    let (code, errors) = Kernel::new("block", block_and_power_off()).run();
    assert_eq!(code, Some(0), "{errors}");
    let warning = "warning: the power of the VM is off, but its end is not complete: \
                   vCPUs [1] did not answer in time";
    assert!(errors.contains(warning), "{errors}");
}

/// Nobody reads the messages, so the message of the panic has to wait. That must not delay
/// what the VM knows about the failure.
#[test]
fn two_signals_after_a_panic_do_not_hide_the_failure() {
    let kernel = Kernel::new("signals", panic_vcpu());
    let (_errors, full) = full_pipe();
    let (output, stdout) = io::pipe().unwrap();
    let mut process = kernel.start(stdout.into(), full.into());
    let (sender, marked) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let lines = BufReader::new(output).lines();
        for line in lines.map_while(Result::ok) {
            if line.ends_with(MARK.trim_end()) {
                let _ = sender.send(());
            }
        }
    });
    marked.recv_timeout(TIMEOUT).unwrap();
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
    for signal in [libc::SIGINT, libc::SIGTERM] {
        // SAFETY: the process was not waited for yet, so the ID is still its own.
        assert_eq!(unsafe { libc::kill(process.0.id() as i32, signal) }, 0);
    }
    assert_eq!(process.wait().code(), Some(3));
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
