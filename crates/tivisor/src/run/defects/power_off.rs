//! What `tivisor run` does if a signal comes while the guest can write to a disk.

use super::boot::{cpio, elf, kernel, restart_on_button};
use super::*;
use std::os::unix::ffi::OsStringExt;

/// The process of these tests.
pub(super) const PROCESS: &str = "run::defects::power_off::process_with_a_disk";
/// The process waits before the first start of the VM until a signal had its effect.
const WAIT_BEFORE_START: &str = "wait-before-start";
/// The guest has only a second to turn its power off.
const SHORT: &str = "short";

static WAITS_BEFORE_START: AtomicBool = AtomicBool::new(false);

pub(super) fn before_start(interruption: &Mutex<Interruption>) {
    if !WAITS_BEFORE_START.load(Ordering::SeqCst) {
        return;
    }
    print_mark();
    let has_effect = || {
        let interruption = lock(interruption);
        interruption.was_asked()
    };
    // The test ends the process if this takes too long.
    while !has_effect() {
        thread::sleep(Duration::from_millis(1));
    }
}

/// The value is a directory with the files for the VM. The process is a patient one.
#[test]
#[ignore = "another test runs this"]
fn process_with_a_disk() {
    let Some(directory) = std::env::var_os(VARIABLE) else {
        return;
    };
    let directory = PathBuf::from(directory);
    IS_PATIENT.store(true, Ordering::SeqCst);
    WAITS_BEFORE_START.store(directory.join(WAIT_BEFORE_START).exists(), Ordering::SeqCst);
    SHORT_POWER_OFF.store(directory.join(SHORT).exists(), Ordering::SeqCst);
    let initramfs = directory.join("initramfs");
    let code = exit_code_of(Arguments {
        api: fs::read(directory.join("api"))
            .ok()
            .map(|path| OsString::from_vec(path).into()),
        disks: vec![DiskArgument {
            path: directory.join("disk"),
            read_only: false,
        }],
        boot: Boot::Kernel {
            kernel: directory.join("kernel"),
            initramfs: initramfs.exists().then_some(initramfs),
            command_line: "console=ttyS0 panic=-1".into(),
        },
        cpus: 2,
        memory: 256 << 20,
        allocation: RamAllocation::OnDemand,
        identity: SystemIdentity::default(),
        isolation: true,
        nics: Vec::new(),
    });
    process::exit(code.into());
}

/// The files for one process.
pub(super) struct Files(pub(super) PathBuf);

impl Files {
    pub(super) fn new(name: &str, kernel: &[u8]) -> Self {
        // Next to this program, because the directory for temporary files can be on a file
        // system without direct I/O.
        let program = std::env::current_exe().unwrap();
        let name = format!("tivisor-{name}-{}", process::id());
        let files = Self(program.with_file_name(name));
        fs::create_dir(&files.0).unwrap();
        files.add("kernel", kernel);
        files.add("disk", &[0; 4096]);
        files
    }

    pub(super) fn add(&self, name: &str, content: &[u8]) {
        fs::write(self.0.join(name), content).unwrap();
    }

    /// Lets `create` make another file with this name.
    pub(super) fn replace(&self, name: &str, create: impl FnOnce(&Path)) {
        let path = self.0.join(name);
        fs::remove_file(&path).unwrap();
        create(&path);
    }

    /// Returns the process, the lines of the guest, and the messages.
    pub(super) fn start(&self) -> (Process, mpsc::Receiver<String>, thread::JoinHandle<String>) {
        self.start_test(PROCESS, false)
    }

    /// As `start`, with another test as the process. The user can ask for backtraces.
    pub(super) fn start_test(
        &self,
        test: &str,
        backtrace: bool,
    ) -> (Process, mpsc::Receiver<String>, thread::JoinHandle<String>) {
        self.start_test_with_arenas(test, backtrace, "1")
    }

    /// As `start_test`, with another value of `MALLOC_ARENA_MAX`.
    pub(super) fn start_test_with_arenas(
        &self,
        test: &str,
        backtrace: bool,
        arenas: &str,
    ) -> (Process, mpsc::Receiver<String>, thread::JoinHandle<String>) {
        let (output, stdout) = io::pipe().unwrap();
        let (errors, stderr) = io::pipe().unwrap();
        let process = Process::start_with_arenas(
            test,
            self.0.as_os_str(),
            stdout.into(),
            stderr.into(),
            backtrace,
            arenas.as_ref(),
        );
        let (sender, lines) = mpsc::channel();
        thread::spawn(move || {
            let mut output = BufReader::new(output);
            let mut line = Vec::new();
            while output.read_until(b'\n', &mut line).is_ok_and(|len| len > 0) {
                let _ = sender.send(String::from_utf8_lossy(&line).trim_end().into());
                line.clear();
            }
        });
        (process, lines, read(errors))
    }
}

impl Drop for Files {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub(super) fn send(process: &Process, signal: libc::c_int) {
    // SAFETY: nobody has waited for the process yet, so the ID is still its own.
    assert_eq!(unsafe { libc::kill(process.0.id() as i32, signal) }, 0);
}

pub(super) fn wait_for(lines: &mpsc::Receiver<String>, end: &str) {
    try_wait_for(lines, end).unwrap_or_else(|e| panic!("{e}"));
}

pub(super) fn try_wait_for(lines: &mpsc::Receiver<String>, end: &str) -> Result<(), String> {
    let mut all = Vec::new();
    loop {
        let line = lines.recv_timeout(TIMEOUT);
        let line = line.map_err(|e| format!("{e} before {end:?}: {all:#?}"))?;
        if line.ends_with(end) {
            return Ok(());
        }
        all.push(line);
    }
}

/// The first message after a signal.
fn waits() -> String {
    let seconds = TIMEOUT.as_secs();
    format!(
        "tivisor: SIGTERM: waiting up to {seconds} seconds for the guest to turn its power off; "
    )
}

// A program for Linux that turns the power off when the power button is pressed.
machine_code!(
    button_init,
    "mov eax, 165", // mount
    "lea rdi, [rip + 13f]",
    "lea rsi, [rip + 12f]",
    "mov rdx, rdi",
    "xor r10d, r10d",
    "xor r8d, r8d",
    "call 4f",
    "mov eax, 2", // open
    "lea rdi, [rip + 14f]",
    "xor esi, esi",
    "call 4f",
    "mov ebx, eax",
    "sub rsp, 4096",
    "mov eax, 1", // write
    "mov edi, 1",
    "lea rsi, [rip + 5f]",
    "mov edx, 16",
    "call 4f",
    "3: xor eax, eax", // read one event
    "mov edi, ebx",
    "mov rsi, rsp",
    "mov edx, 24",
    "call 4f",
    "cmp dword ptr [rsp + 16], 0x740001", // EV_KEY, KEY_POWER
    "jne 3b",
    "cmp dword ptr [rsp + 20], 1", // pressed
    "jne 3b",
    "mov eax, 169", // reboot
    "mov edi, 0xfee1dead",
    "mov esi, 672274793",
    "mov edx, 0x4321fedc", // LINUX_REBOOT_CMD_POWER_OFF
    "call 4f",
    "ud2",
    // Makes a system call and ends the program if it fails.
    "4: syscall",
    "test rax, rax",
    "js 9f",
    "ret",
    "9: neg eax",
    "mov edi, eax",
    "mov eax, 60", // exit
    "syscall",
    "5: .ascii \"TiVisor: ready.\\n\"",
    "12: .asciz \"/dev\"",
    "13: .asciz \"devtmpfs\"",
    "14: .asciz \"/dev/input/event0\"",
);

#[test]
fn linux_with_a_disk_can_turn_its_power_off_after_a_signal() {
    let files = Files::new("linux", &kernel());
    files.add("initramfs", &cpio("init", &elf(button_init())));
    let (mut process, lines, errors) = files.start();
    wait_for(&lines, "TiVisor: ready.");
    send(&process, libc::SIGTERM);
    let code = process.wait().code();
    let errors = errors.join().unwrap();
    assert_eq!(code, Some(0), "{errors}");
    assert!(errors.contains(&waits()), "{errors}");
}

/// The new VM does not know about the button, so it is pressed again.
#[test]
fn a_guest_that_restarts_after_a_signal_is_asked_again() {
    let files = Files::new("restart", &restart_on_button());
    let (mut process, lines, errors) = files.start();
    wait_for(&lines, "ready");
    send(&process, libc::SIGTERM);
    // Each of them only restarts because of the button.
    for _ in 0..3 {
        wait_for(&lines, "ready");
    }
    send(&process, libc::SIGINT);
    let code = process.wait().code();
    let errors = errors.join().unwrap();
    assert_eq!(code, Some(143), "{errors}");
    assert!(errors.contains(&waits()), "{errors}");
}

/// Sends the signal of the API to the process again and again, until this is dropped. Every program
/// of the user can do that.
struct Disturbance(Arc<AtomicBool>, Option<thread::JoinHandle<()>>);

impl Disturbance {
    /// The process must not be waited for before the drop.
    fn new(process: &Process) -> Self {
        let is_over = Arc::<AtomicBool>::default();
        let (process, stop) = (process.0.id() as i32, Arc::clone(&is_over));
        let thread = thread::spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                // SAFETY: nobody has waited for the process yet, so the ID is still its own.
                unsafe { libc::kill(process, tivisor::api::END_SIGNAL) };
                thread::sleep(Duration::from_millis(20));
            }
        });
        Self(is_over, Some(thread))
    }
}

impl Drop for Disturbance {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
        let _ = self.1.take().unwrap().join();
    }
}

/// The time for the guest and the next attempts do not depend on a moment without a signal.
#[test]
fn signals_that_mean_nothing_do_not_stop_the_wait_for_the_guest() {
    let files = Files::new("disturbed", &restart_on_button());
    let (_directory, _socket) = state::add_socket(&files);
    let (mut process, lines, errors) = files.start();
    wait_for(&lines, "ready");
    let disturbance = Disturbance::new(&process);
    send(&process, libc::SIGTERM);
    // Each VM is asked, because it has not reacted to a request before its start.
    for _ in 0..3 {
        wait_for(&lines, "ready");
    }
    drop(disturbance);
    send(&process, libc::SIGINT);
    assert_eq!(
        process.wait().code(),
        Some(143),
        "{}",
        errors.join().unwrap()
    );

    let files = Files::new("disturbed-late", &boot::bzimage(only_wait()));
    files.add(SHORT, b"");
    let (_directory, socket) = state::add_socket(&files);
    let (mut process, lines, errors) = files.start();
    end::wait_for_status(&socket, r#""state":"running""#);
    let disturbance = Disturbance::new(&process);
    send(&process, libc::SIGTERM);
    // The guest ignores the button. The output ends with the process.
    let end = loop {
        if let Err(e) = lines.recv_timeout(TIMEOUT) {
            break e;
        }
    };
    drop(disturbance);
    assert_eq!(end, mpsc::RecvTimeoutError::Disconnected);
    let code = process.wait().code();
    let errors = errors.join().unwrap();
    assert_eq!(code, Some(143), "{errors}");
    let late = "warning: the guest did not turn its power off within 1 seconds\n";
    assert!(errors.contains(late), "{errors}");
}

/// It has nothing to lose.
#[test]
fn a_guest_that_has_not_run_is_not_asked() {
    let files = Files::new("not-started", &restart_on_button());
    files.add(WAIT_BEFORE_START, b"");
    let (mut process, lines, errors) = files.start();
    wait_for(&lines, MARK.trim_end());
    send(&process, libc::SIGTERM);
    let code = process.wait().code();
    let errors = errors.join().unwrap();
    assert_eq!(code, Some(143), "{errors}");
    let end = "tivisor: SIGTERM ended the VM\n";
    assert!(
        errors.ends_with(end) && !errors.contains("waiting"),
        "{errors}"
    );
}
