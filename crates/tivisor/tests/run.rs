//! The command `tivisor run`, as a process.

use std::ffi::{CString, OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::mem;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, ExitStatus, Stdio};
use std::ptr;
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[macro_use]
mod common;
#[macro_use]
#[path = "common/long_request.rs"]
mod long_request;
#[path = "common/boot.rs"]
mod boot;
#[path = "common/descriptors.rs"]
mod descriptors;
#[path = "common/directory.rs"]
mod directory;
#[path = "common/efi.rs"]
mod efi;
#[path = "common/failing_writes.rs"]
mod failing_writes;
#[path = "common/only_descriptors.rs"]
mod only_descriptors;
#[path = "common/pass.rs"]
mod pass;
#[path = "run/received.rs"]
mod received;
#[path = "common/refuse.rs"]
mod refuse;
#[path = "common/root_disk.rs"]
mod root_disk;
#[path = "common/stuck.rs"]
mod stuck;
#[path = "common/unlocked.rs"]
mod unlocked;
#[path = "common/wait.rs"]
mod wait;
use boot::{bzimage, cpio, elf, kernel, program_output, restart_on_button};
use directory::Directory;
use failing_writes::Writes;
use refuse::{refuse, refuse_with};

/// Only for something that has gone wrong. On a busy host, a boot of Linux can take minutes.
const TIMEOUT: Duration = Duration::from_secs(600);

impl Directory {
    fn new() -> Self {
        Self::new_in(&std::env::temp_dir())
    }

    fn file(&self, name: &str, content: &[u8]) -> PathBuf {
        let path = self.0.join(name);
        fs::write(&path, content).unwrap();
        path
    }
}

fn tivisor(arguments: &[&str]) -> Command {
    program(env!("CARGO_BIN_EXE_tivisor").as_ref(), arguments)
}

fn program(path: &Path, arguments: &[&str]) -> Command {
    let mut command = Command::new(path);
    command
        .args(arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

/// Begins the warning that appears if the host gives no 2 MiB pages, which most tests do not
/// depend on.
const RAM_WARNING: &str = "warning: the host gave no 2 MiB page";

/// Begins the warning that appears if root runs the tests, as is usual in a container.
const ROOT_WARNING: &str = "warning: TiVisor runs as root and does not need that; ";

/// Whether root runs the test, which then may not be able to make what it needs fail.
fn is_root(why: &str) -> bool {
    // SAFETY: the call has no memory operand.
    let is_root = unsafe { libc::geteuid() } == 0;
    if is_root {
        println!("NOT TESTED, because {why}");
    }
    is_root
}

/// Removes the name of the program, which begins every line, and the warning about root.
fn messages(errors: &[u8]) -> String {
    let errors = String::from_utf8_lossy(errors);
    let lines = errors.split_inclusive('\n');
    lines
        .map(|l| l.strip_prefix("tivisor: ").unwrap_or_else(|| panic!("{l}")))
        .filter(|l| !l.starts_with(ROOT_WARNING))
        .collect()
}

/// Nothing else is removed, so that no test misses another message.
#[test]
fn only_the_warning_about_root_is_no_message() {
    let root = "tivisor: warning: TiVisor runs as root and does not need that; if a guest\n";
    let errors = format!("tivisor: warning: one\n{root}tivisor: hint: two\n");
    assert_eq!(messages(errors.as_bytes()), "warning: one\nhint: two\n");
}

fn without_ram_warning(errors: &str) -> String {
    let lines = errors.split_inclusive('\n');
    lines.filter(|l| !l.starts_with(RAM_WARNING)).collect()
}

fn run(kernel: &Path, cpus: u32) -> Command {
    let mut command = tivisor(&["run", "--memory-mib=64"]);
    command.arg(format!("--cpus={cpus}"));
    command.arg("--kernel").arg(kernel);
    command
}

/// A process that is killed if the test fails.
struct Process(Child);

impl Process {
    fn start(command: &mut Command) -> Self {
        Self(command.spawn().unwrap())
    }

    fn signal(&self, signal: libc::c_int) {
        // SAFETY: the process was not waited for yet, so the ID is still its own.
        assert_eq!(unsafe { libc::kill(self.0.id() as i32, signal) }, 0);
    }

    fn wait(&mut self) -> ExitStatus {
        let start = Instant::now();
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                return status;
            }
            assert!(start.elapsed() < TIMEOUT, "the process does not end");
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// Reads both outputs and waits for the end. The warning about the RAM is removed.
    fn finish(self) -> (Option<i32>, String, String) {
        let (code, output, errors) = self.finish_with_warning();
        (code, output, without_ram_warning(&errors))
    }

    fn finish_with_warning(self) -> (Option<i32>, String, String) {
        let (code, output, errors) = self.finish_with_bytes();
        let output = String::from_utf8_lossy(&output).into_owned();
        (code, output, messages(&errors))
    }

    fn finish_with_bytes(mut self) -> (Option<i32>, Vec<u8>, Vec<u8>) {
        let output = self.0.stdout.take().map(read);
        let errors = self.0.stderr.take().map(read);
        let code = self.wait().code();
        let data = |thread: Option<_>| thread.map(join).unwrap_or_default();
        (code, data(output), data(errors))
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn join<T>(thread: JoinHandle<T>) -> T {
    wait::join(thread, TIMEOUT)
}

fn read(mut from: impl Read + Send + 'static) -> JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut data = Vec::new();
        // The end of a terminal is an error.
        let _ = from.read_to_end(&mut data);
        data
    })
}

// Prints and turns the power off.
machine_code!(
    power_off,
    "lea rsi, [rip + 5f]",
    "mov ecx, 15",
    "mov edx, 0x3f8",
    "rep outsb",
    "mov edx, 0x605",
    "mov al, 0x20",
    "out dx, al",
    "2: hlt",
    "jmp 2b",
    "5: .ascii \"red: \\x1b[31m \\xff\\r\\n\\0\\0\"",
);

// Prints and waits forever.
machine_code!(
    wait,
    "lea rsi, [rip + 5f]",
    "mov ecx, 6",
    "mov edx, 0x3f8",
    "rep outsb",
    "2: hlt",
    "jmp 2b",
    "5: .ascii \"ready\\n\"",
);

// Prints without an end.
machine_code!(
    print_forever,
    "mov edx, 0x3f8",
    "2: mov esi, 0x200000",
    "mov ecx, 0x100000",
    "rep outsb",
    "jmp 2b",
);

// Prints more than all buffers can hold and turns the power off.
machine_code!(
    print_and_power_off,
    "mov edx, 0x3f8",
    "mov esi, 0x200000",
    "mov ecx, 0x60000",
    "rep outsb",
    "mov edx, 0x605",
    "mov al, 0x20",
    "out dx, al",
    "2: hlt",
    "jmp 2b",
);

// Prints four pages and turns the power off.
machine_code!(
    print_a_little_and_power_off,
    "mov edx, 0x3f8",
    "mov esi, 0x200000",
    "mov ecx, 0x4000",
    "rep outsb",
    "mov edx, 0x605",
    "mov al, 0x20",
    "out dx, al",
    "2: hlt",
    "jmp 2b",
);

// Prints more than all buffers can hold, and continues at an address without RAM.
machine_code!(
    print_and_fail,
    "mov edx, 0x3f8",
    "mov esi, 0x200000",
    "mov ecx, 0x60000",
    "rep outsb",
    "mov eax, 0xd0000000",
    "jmp rax",
);

// Asks for a sleep state that does not exist, prints and waits forever.
machine_code!(
    sleep_and_wait,
    "mov edx, 0x605",
    "mov al, 0x24",
    "out dx, al",
    "lea rsi, [rip + 5f]",
    "mov ecx, 6",
    "mov edx, 0x3f8",
    "rep outsb",
    "2: hlt",
    "jmp 2b",
    "5: .ascii \"ready\\n\"",
);

// Prints characters that move the cursor back, and turns the power off.
machine_code!(
    move_back,
    "lea rsi, [rip + 5f]",
    "mov ecx, 12",
    "mov edx, 0x3f8",
    "rep outsb",
    "mov edx, 0x605",
    "mov al, 0x20",
    "out dx, al",
    "2: hlt",
    "jmp 2b",
    "5: .ascii \"one\\x08\\rtwo\\r\\n\\r.\"",
);

// Prints 6 bytes of the command line, whose address is in the zero page, and turns the power
// off.
machine_code!(
    print_command_line,
    "mov esi, [rsi + 0x228]",
    "mov ecx, 6",
    "mov edx, 0x3f8",
    "rep outsb",
    "mov edx, 0x605",
    "mov al, 0x20",
    "out dx, al",
    "2: hlt",
    "jmp 2b",
);

// Prints and continues at an address without RAM, which KVM cannot emulate.
machine_code!(
    fail,
    "lea rsi, [rip + 5f]",
    "mov ecx, 6",
    "mov edx, 0x3f8",
    "rep outsb",
    "mov eax, 0xd0000000",
    "jmp rax",
    "5: .ascii \"ready\\n\"",
);

// As above, but the line has no end.
machine_code!(
    fail_in_a_line,
    "lea rsi, [rip + 5f]",
    "mov ecx, 5",
    "mov edx, 0x3f8",
    "rep outsb",
    "mov eax, 0xd0000000",
    "jmp rax",
    "5: .ascii \"ready\"",
);

// Prints and causes a triple fault.
machine_code!(
    triple_fault,
    "lea rsi, [rip + 5f]",
    "mov ecx, 6",
    "mov edx, 0x3f8",
    "rep outsb",
    "ud2",
    "5: .ascii \"ready\\n\"",
);

// Enables the power button, prints, and turns the power off when the button is pressed.
machine_code!(
    react,
    "mov edx, 0x602",
    "mov eax, 0x100",
    "out dx, ax",
    "lea rsi, [rip + 5f]",
    "mov ecx, 6",
    "mov edx, 0x3f8",
    "rep outsb",
    "3: pause",
    "mov edx, 0x600",
    "in ax, dx",
    "test ax, 0x100",
    "jz 3b",
    "mov edx, 0x605",
    "mov al, 0x20",
    "out dx, al",
    "4: hlt",
    "jmp 4b",
    "5: .ascii \"ready\\n\"",
);

// Prints and enables the power button only a second later. If the button was pressed before, this
// is printed. Turns the power off when the button is pressed.
machine_code!(
    react_late,
    "lea rsi, [rip + 5f]",
    "mov ecx, 6",
    "mov edx, 0x3f8",
    "rep outsb",
    "mov edx, 0x608",
    "in eax, dx",
    "mov ebx, eax",
    "2: pause",
    "in eax, dx",
    "sub eax, ebx",
    "and eax, 0xffffff",
    "cmp eax, 3579545",
    "jb 2b",
    "mov edx, 0x600",
    "in ax, dx",
    "test ax, 0x100",
    "jz 7f",
    "lea rsi, [rip + 6f]",
    "mov ecx, 6",
    "mov edx, 0x3f8",
    "rep outsb",
    "7:",
    "mov edx, 0x602",
    "mov eax, 0x100",
    "out dx, ax",
    "3: pause",
    "mov edx, 0x600",
    "in ax, dx",
    "test ax, 0x100",
    "jz 3b",
    "mov edx, 0x605",
    "mov al, 0x20",
    "out dx, al",
    "4: hlt",
    "jmp 4b",
    "5: .ascii \"ready\\n\"",
    "6: .ascii \"early\\n\"",
);

// As `react`, but prints when the button is pressed, and waits 2 seconds before the power off.
machine_code!(
    react_slowly,
    "mov edx, 0x602",
    "mov eax, 0x100",
    "out dx, ax",
    "lea rsi, [rip + 5f]",
    "mov ecx, 6",
    "mov edx, 0x3f8",
    "rep outsb",
    "3: pause",
    "mov edx, 0x600",
    "in ax, dx",
    "test ax, 0x100",
    "jz 3b",
    "lea rsi, [rip + 6f]",
    "mov ecx, 8",
    "mov edx, 0x3f8",
    "rep outsb",
    "mov edx, 0x608",
    "in eax, dx",
    "mov ebx, eax",
    "2: pause",
    "in eax, dx",
    "sub eax, ebx",
    "and eax, 0xffffff",
    "cmp eax, 7159090",
    "jb 2b",
    "mov edx, 0x605",
    "mov al, 0x20",
    "out dx, al",
    "4: hlt",
    "jmp 4b",
    "5: .ascii \"ready\\n\"",
    "6: .ascii \"pressed\\n\"",
);

// As `react`, but waits 18 times 2 seconds before the power off, which is longer than a guest gets
// without `--shutdown-timeout`.
machine_code!(
    react_after_36_seconds,
    "mov edx, 0x602",
    "mov eax, 0x100",
    "out dx, ax",
    "lea rsi, [rip + 5f]",
    "mov ecx, 6",
    "mov edx, 0x3f8",
    "rep outsb",
    "3: pause",
    "mov edx, 0x600",
    "in ax, dx",
    "test ax, 0x100",
    "jz 3b",
    "mov edi, 18",
    "mov edx, 0x608",
    "6: in eax, dx",
    "mov ebx, eax",
    "2: pause",
    "in eax, dx",
    "sub eax, ebx",
    "and eax, 0xffffff",
    "cmp eax, 7159090",
    "jb 2b",
    "dec edi",
    "jnz 6b",
    "mov edx, 0x605",
    "mov al, 0x20",
    "out dx, al",
    "4: hlt",
    "jmp 4b",
    "5: .ascii \"ready\\n\"",
);

// As `react`, but prints when the button is pressed, and then `PRINTED` bytes before the power off:
// less than TiVisor keeps, and more than a small pipe holds.
machine_code!(
    react_and_print,
    "mov edx, 0x602",
    "mov eax, 0x100",
    "out dx, ax",
    "lea rsi, [rip + 5f]",
    "mov ecx, 6",
    "mov edx, 0x3f8",
    "rep outsb",
    "3: pause",
    "mov edx, 0x600",
    "in ax, dx",
    "test ax, 0x100",
    "jz 3b",
    "lea rsi, [rip + 6f]",
    "mov ecx, 8",
    "mov edx, 0x3f8",
    "rep outsb",
    "mov esi, 0x200000",
    "mov ecx, 0x6000",
    "rep outsb",
    "mov edx, 0x605",
    "mov al, 0x20",
    "out dx, al",
    "4: hlt",
    "jmp 4b",
    "5: .ascii \"ready\\n\"",
    "6: .ascii \"pressed\\n\"",
);

// Enables the power button, prints, and prints again whenever the button is pressed.
machine_code!(
    ignore,
    "mov edx, 0x602",
    "mov eax, 0x100",
    "out dx, ax",
    "lea rsi, [rip + 5f]",
    "mov ecx, 6",
    "mov edx, 0x3f8",
    "rep outsb",
    "3: pause",
    "mov edx, 0x600",
    "in ax, dx",
    "test ax, 0x100",
    "jz 3b",
    "mov eax, 0x100",
    "out dx, ax",
    "lea rsi, [rip + 6f]",
    "mov ecx, 8",
    "mov edx, 0x3f8",
    "rep outsb",
    "jmp 3b",
    "5: .ascii \"ready\\n\"",
    "6: .ascii \"pressed\\n\"",
);

// A program for Linux that prints and turns the power off.
machine_code!(
    linux_init,
    "mov eax, 1", // write
    "mov edi, 1",
    "lea rsi, [rip + 5f]",
    "mov edx, 13",
    "syscall",
    "mov eax, 16", // ioctl
    "mov edi, 1",
    "mov esi, 0x5409", // TCSBRK, with an argument that means tcdrain
    "mov edx, 1",
    "syscall",
    "mov eax, 169", // reboot
    "mov edi, 0xfee1dead",
    "mov esi, 672274793",
    "mov edx, 0x4321fedc", // LINUX_REBOOT_CMD_POWER_OFF
    "syscall",
    "ud2",
    "5: .ascii \"init: hello.\\n\"",
);

#[test]
fn linux_boots_and_turns_the_power_off() {
    let files = Directory::new();
    let kernel = files.file("kernel", &kernel());
    let initramfs = files.file("initramfs", &cpio("init", &elf(linux_init())));
    let mut command = tivisor(&["run", "--cpus", "2", "--memory-mib", "256"]);
    command.args(["--cmdline", "console=ttyS0 panic=-1"]);
    command.arg("--kernel").arg(kernel);
    command.arg("--initramfs").arg(initramfs);
    let (code, output, errors) = Process::start(&mut command).finish();
    assert_eq!((code, &*errors), (Some(0), ""), "{output}");
    assert!(output.contains("Brought up 1 node, 2 CPUs"), "{output}");
    // Every VM has a virtio-rng.
    assert!(output.contains("pci 0000:00:01.0: [1af4:1044]"), "{output}");
    assert!(program_output(&output).contains("init: hello."), "{output}");
    // Linux gets the addresses of a start without firmware.
    let window = "root bus resource [mem 0xc0000000-0xdfffffff window]";
    assert!(output.contains(window), "{output}");
}

/// The saved data are those of a VM that has just been built, with a kernel that has done nothing.
#[test]
fn linux_boots_from_a_save_before_its_first_instruction() {
    let files = Directory::for_sockets();
    let kernel = files.file("kernel", &kernel());
    let initramfs = files.file("initramfs", &cpio("init", &elf(linux_init())));
    let [socket, saved] = ["api", "saved"].map(|name| files.0.join(name));
    let with_files = |mut command: Command| {
        command.args(["--cmdline", "console=ttyS0 panic=-1"]);
        command.arg("--kernel").arg(&kernel);
        command.arg("--initramfs").arg(&initramfs);
        command
    };
    let mut command = with_files(tivisor(&["run", "--cpus", "2", "--memory-mib", "256"]));
    command.arg("--paused").arg("--api").arg(&socket);
    let process = Process::start(&mut command);
    let client = |name: &str, more: &[&OsStr]| {
        let mut command = tivisor(&[name, "--api"]);
        let output = command.arg(&socket).args(more).output().unwrap();
        let text = String::from_utf8([output.stdout, output.stderr].concat()).unwrap();
        (output.status.code(), text)
    };
    let start = Instant::now();
    while !client("status", &["--json".as_ref()])
        .1
        .contains(r#""state":"paused""#)
    {
        assert!(start.elapsed() < TIMEOUT);
        thread::sleep(Duration::from_millis(10));
    }
    let (code, text) = client("save", &["--terminate".as_ref(), saved.as_ref()]);
    assert_eq!(code, Some(0), "{text}");
    let (code, output, errors) = process.finish();
    assert_eq!((code, &*output), (Some(0), ""), "{errors}");

    let mut command = with_files(tivisor(&["restore"]));
    let (code, output, errors) = Process::start(command.arg(&saved)).finish();
    assert_eq!(code, Some(0), "{errors}{output}");
    assert!(output.contains("Linux version"), "{output}");
    assert!(output.contains("Brought up 1 node, 2 CPUs"), "{output}");
    assert!(program_output(&output).contains("init: hello."), "{output}");
}

#[test]
fn the_output_is_unchanged_in_a_pipe_and_escaped_on_a_terminal() {
    let files = Directory::new();
    let kernel = files.file("kernel", &bzimage(power_off()));
    let (code, output, errors) = Process::start(&mut run(&kernel, 1)).finish_with_bytes();
    assert_eq!(code, Some(0));
    assert_eq!(output, b"red: \x1b[31m \xff\r\n\0");
    assert_eq!(without_ram_warning(&messages(&errors)), "");

    // The terminal itself adds a carriage return.
    assert_eq!(on_a_terminal(&kernel), b"red: ^[[31m M-^?\r\r\n^@");
    let kernel = files.file("kernel", &bzimage(move_back()));
    assert_eq!(on_a_terminal(&kernel), b"one^H^Mtwo\r\r\n^M.");
}

/// What a terminal receives while the VM runs.
fn on_a_terminal(kernel: &Path) -> Vec<u8> {
    let (mut ours, mut theirs) = (0, 0);
    // SAFETY: the first two pointers are valid, and the others may be null.
    let result = unsafe {
        libc::openpty(
            &mut ours,
            &mut theirs,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
        )
    };
    assert_eq!(result, 0);
    // SAFETY: both descriptors are new and have no other owner.
    let (ours, theirs) = unsafe { (File::from_raw_fd(ours), OwnedFd::from_raw_fd(theirs)) };
    let terminal = read(ours);
    // Together with the command, this drops the last descriptor of our side.
    let process = Process::start(run(kernel, 1).stdout(theirs));
    assert_eq!(process.finish().0, Some(0));
    join(terminal)
}

#[test]
fn paths_and_the_command_line_can_be_any_bytes() {
    let files = Directory::new();
    let name = OsStr::from_bytes(b"kernel\xff \x1b[2J\n");
    let kernel = files.0.join(name);
    let command = || {
        let mut command = run(&kernel, 1);
        command
            .arg("--cmdline")
            .arg(OsStr::from_bytes(b"a\xff \xc3=b"));
        command
    };
    let (code, _, errors) = Process::start(&mut command()).finish();
    assert_eq!(code, Some(1), "{errors}");
    // It must not change the terminal or begin a line.
    let expected = r#"kernel\xFF \u{1b}[2J\n": No such file"#;
    assert!(errors.contains(expected), "{errors}");
    fs::write(&kernel, bzimage(print_command_line())).unwrap();
    let (code, output, _) = Process::start(&mut command()).finish_with_bytes();
    assert_eq!(code, Some(0));
    assert_eq!(output, b"a\xff \xc3=b");
}

#[test]
fn a_vm_that_cannot_start_has_its_own_exit_code() {
    let files = Directory::new();
    let good = files.file("good", &bzimage(wait()));
    let empty = files.file("empty", b"");
    let text = files.file("text", &[b'x'; 5000]);
    let large = files.0.join("large");
    File::create(&large)
        .unwrap()
        .set_len((64 << 20) + 1)
        .unwrap();
    let filling = files.0.join("filling");
    File::create(&filling).unwrap().set_len(60 << 20).unwrap();
    let missing = files.0.join("missing");
    let long = "x".repeat(3000);

    let check = |change: [&OsStr; 2], expected: &[&str]| {
        let mut arguments: Vec<(&OsStr, &OsStr)> = vec![
            ("--kernel".as_ref(), good.as_ref()),
            ("--cpus".as_ref(), "1".as_ref()),
            ("--memory-mib".as_ref(), "64".as_ref()),
        ];
        arguments.retain(|(name, _)| *name != change[0]);
        arguments.push((change[0], change[1]));
        let mut command = tivisor(&["run"]);
        for (name, value) in arguments {
            command.arg(name).arg(value);
        }
        let (code, output, errors) = Process::start(&mut command).finish();
        assert_eq!((code, &*output), (Some(1), ""), "{change:?}: {errors}");
        assert!(
            errors.starts_with("error: cannot start the VM: "),
            "{errors}"
        );
        for part in expected {
            assert!(errors.contains(part), "{change:?}: {errors}");
        }
    };
    let name = |path: &'static str| OsStr::new(path);
    for option in ["--kernel", "--initramfs"].map(name) {
        check([option, missing.as_ref()], &["missing\": No such file"]);
        check([option, files.0.as_ref()], &["Is a directory"]);
        check([option, empty.as_ref()], &["is empty"]);
        check([option, large.as_ref()], &["does not fit", "--memory-mib"]);
        check([option, name("/dev/zero")], &["does not fit"]);
    }
    let (kernel, initramfs) = (name("--kernel"), name("--initramfs"));
    check([kernel, text.as_ref()], &["not a valid bzImage", "hint: "]);
    check(
        [initramfs, filling.as_ref()],
        &["hint: increase --memory-mib"],
    );
    check(
        [name("--cmdline"), long.as_ref()],
        &["hint: change --cmdline"],
    );
    for cpus in ["0", "256", "4294967295"].map(name) {
        check([name("--cpus"), cpus], &["vCPU", "hint: change --cpus"]);
    }
    let memory = name("--memory-mib");
    check([memory, name("0")], &["RAM size", "increase --memory-mib"]);
    check(
        [memory, name("2")],
        &["the kernel needs", "increase --memory-mib"],
    );
    check([memory, name("4294967296")], &["less RAM"]);
}

#[test]
fn a_wrong_command_line_has_its_own_exit_code() {
    for arguments in [
        &[][..],
        &["start"],
        &["check", "all"],
        &["run"],
        &["run", "--kernel=k", "--cpus=two", "--memory-mib=64"],
        &["run", "--firmware=f", "--cpus=1", "--memory-mib=256"],
        &[
            "run",
            "--kernel=k",
            "--cpus=1",
            "--memory-mib=64",
            "--no-such-option=d",
        ],
    ] {
        let (code, output, errors) = Process::start(&mut tivisor(arguments)).finish();
        assert_eq!((code, &*output), (Some(2), ""), "{arguments:?}");
        assert!(errors.starts_with("error: "), "{errors}");
    }
}

/// The text of each one is checked in `src/help.rs`.
#[test]
fn every_command_shows_its_help() {
    let help = |arguments: &[&str]| {
        let (code, output, errors) = Process::start(&mut tivisor(arguments)).finish();
        assert_eq!((code, &*errors), (Some(0), ""), "{arguments:?}");
        output
    };
    assert!(help(&["run", "--help"]).contains("Exit codes of run and restore:"));
    let all = help(&["help"]);
    assert_eq!(help(&["--help"]), all);
    let mut count = 0;
    for name in all.lines().filter_map(|line| line.strip_prefix("  ")) {
        let Some((name, _)) = name.split_once("  ").filter(|(name, _)| !name.is_empty()) else {
            continue;
        };
        count += 1;
        let words: Vec<_> = name.split(' ').collect();
        let text = help(&[&words[..], &["--help"]].concat());
        assert!(
            text.starts_with(&format!("Usage: tivisor {name}")),
            "{text}"
        );
        assert_eq!(help(&[&words[..], &["-h"]].concat()), text);
        assert_eq!(help(&[&["help"], &words[..]].concat()), text);
        // Nothing happens, whatever follows.
        let more = ["--help", "--api", "/nonexistent", "--no-such-option"];
        assert_eq!(help(&[&words[..], &more].concat()), text);
    }
    assert_eq!(count, 18, "{all}");

    for (arguments, advice) in [
        // Later, it can be a value or a name.
        (&["save", "saved", "--help"][..], "tivisor save --help"),
        (
            &["terminate", "--api=/nonexistent", "--help"],
            "tivisor terminate --help",
        ),
        (&["ownership", "create"], "tivisor ownership create --help"),
        (&["ownership", "delete"], "tivisor ownership --help"),
        (&["check", "all"], "tivisor check --help"),
        (&["delete", "--help"], "tivisor help"),
        (&["help", "delete"], "tivisor help"),
        (&[], "tivisor help"),
    ] {
        let (code, output, errors) = Process::start(&mut tivisor(arguments)).finish();
        assert_eq!((code, &*output), (Some(2), ""), "{arguments:?}");
        assert!(errors.ends_with(&format!("\ntry '{advice}'\n")), "{errors}");
    }
}

/// Two hints with the same meaning would look like two problems (#402).
#[test]
fn a_host_without_access_to_kvm_has_one_hint() {
    let files = Directory::new();
    let kernel = files.file("kernel", &bzimage(power_off()));
    let read_and_write = (libc::O_RDWR | libc::O_CLOEXEC) as u32;
    for (error, hint) in [
        (libc::EACCES, "the group kvm"),
        (libc::EPERM, "whether it allows /dev/kvm"),
        (libc::ENOENT, "turn on the virtualization"),
    ] {
        let mut command = run(&kernel, 1);
        refuse_with(&mut command, libc::SYS_openat, Some(read_and_write), error);
        let (code, _, errors) = Process::start(&mut command).finish();
        assert_eq!(code, Some(1), "{errors}");
        assert!(errors.contains("cannot open /dev/kvm"), "{errors}");
        assert_eq!(errors.matches("hint: ").count(), 1, "{errors}");
        assert!(errors.contains(hint), "{errors}");
        let is_about_the_file = error == libc::EACCES;
        assert_eq!(errors.contains("group"), is_about_the_file, "{errors}");
    }
}

#[test]
fn the_check_shows_what_guests_do_not_see() {
    let (code, output, errors) = Process::start(&mut tivisor(&["check"])).finish();
    assert_eq!((code, &*errors), (Some(0), ""));
    for title in ["that TiVisor hides", "does not know"] {
        assert_eq!(output.matches(title).count(), 1, "{output}");
    }
}

#[test]
fn a_vm_that_cannot_continue_has_its_own_exit_code() {
    let files = Directory::new();
    let kernel = files.file("kernel", &bzimage(fail()));
    let (code, output, errors) = Process::start(&mut run(&kernel, 2)).finish();
    assert_eq!((code, &*output), (Some(3), "ready\n"), "{errors}");
    assert!(
        errors.starts_with("error: the VM cannot continue: vCPU 0"),
        "{errors}"
    );
    assert!(errors.contains("KVM internal error"), "{errors}");
}

const SIGNALS: [(libc::c_int, i32, &str); 2] = [
    (libc::SIGINT, 130, "SIGINT ended the VM\n"),
    (libc::SIGTERM, 143, "SIGTERM ended the VM\n"),
];

/// Reads lines until the guest has printed `count` times that it is ready.
fn wait_until_ready(process: &mut Process, count: usize) -> JoinHandle<Vec<u8>> {
    let mut output = BufReader::new(process.0.stdout.take().unwrap());
    let (sender, lines) = mpsc::channel();
    let reading = thread::spawn(move || {
        for _ in 0..count {
            let mut line = String::new();
            output.read_line(&mut line).unwrap();
            // The test can have failed already.
            let _ = sender.send(line);
        }
        read(output).join().unwrap()
    });
    for _ in 0..count {
        let line = lines.recv_timeout(TIMEOUT).expect("the guest is not ready");
        assert_eq!(line, "ready\n");
    }
    reading
}

#[test]
fn a_signal_ends_the_vm() {
    let files = Directory::new();
    let waiting = files.file("wait", &bzimage(wait()));
    // After 10 restarts, most of the time there is no VM.
    let restarting = files.file("restart", &bzimage(triple_fault()));
    for (signal, code, message) in SIGNALS {
        for (kernel, count) in [(&waiting, 1), (&restarting, 12)] {
            let mut process = Process::start(&mut run(kernel, 4));
            let output = wait_until_ready(&mut process, count);
            process.signal(signal);
            let (result, _, errors) = process.finish();
            join(output);
            assert_eq!(result, Some(code), "{errors}");
            assert!(errors.ends_with(message), "{errors}");
            if count > 1 {
                assert!(errors.contains("the last triple fault: vCPU 0"), "{errors}");
                let restarts = errors.matches("restarts after a triple fault").count();
                assert!(restarts < 5, "{errors}");
            }
        }
    }
}

fn limit(command: &mut Command, resource: libc::__rlimit_resource_t, value: u64) {
    let limit = libc::rlimit {
        rlim_cur: value,
        rlim_max: value,
    };
    // SAFETY: the function only makes one system call, which is allowed after a fork, and
    // the pointer is valid.
    unsafe {
        command.pre_exec(move || match libc::setrlimit(resource, &limit) {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        })
    };
}

/// There are enough addresses for everything but the stacks of the threads of all vCPUs.
///
/// The stacks are large, so that hundreds of MiB are left when one does not fit. Otherwise a
/// small allocation of another thread can fail too, which ends the process at once.
#[test]
fn a_guest_that_never_ran_could_not_start() {
    let files = Directory::new();
    let kernel = files.file("kernel", &bzimage(wait()));
    let mut command = run(&kernel, 255);
    command.env("RUST_MIN_STACK", (1 << 30).to_string());
    // The C library would reserve more addresses for each thread.
    command.env("MALLOC_ARENA_MAX", "1");
    limit(&mut command, libc::RLIMIT_AS, (20 << 30) + (512 << 20));
    let (code, output, errors) = Process::start(&mut command).finish();
    assert_eq!((code, &*output), (Some(1), ""), "{errors}");
    let expected = "error: cannot start the VM: cannot start a thread";
    assert!(errors.starts_with(expected), "{errors}");
}

#[test]
fn a_limit_for_the_size_of_files_is_an_ordinary_error() {
    const LIMIT: u64 = 64 << 20;
    let files = Directory::new();
    let kernel = files.file("kernel", &bzimage(print_and_power_off()));
    let path = files.0.join("output");
    let mut output = File::create(&path).unwrap();
    // The RAM is a file too, so the limit cannot be smaller than it.
    output.seek(SeekFrom::Start(LIMIT - 100_000)).unwrap();
    let mut command = run(&kernel, 1);
    limit(command.stdout(output), libc::RLIMIT_FSIZE, LIMIT);
    let (code, _, errors) = Process::start(&mut command).finish();
    assert_eq!(code, Some(0), "{errors}");
    assert!(errors.contains("File too large"), "{errors}");
    assert!(errors.contains("were lost"), "{errors}");
    assert_eq!(fs::metadata(&path).unwrap().len(), LIMIT);

    let mut command = run(&kernel, 1);
    limit(&mut command, libc::RLIMIT_FSIZE, LIMIT - 0x1000);
    let (code, _, errors) = Process::start(&mut command).finish();
    assert_eq!(code, Some(1), "{errors}");
    assert!(errors.contains("File too large"), "{errors}");
    assert!(errors.contains("ulimit -f"), "{errors}");
}

#[test]
fn a_full_disk_does_not_end_the_vm_but_fails_other_commands() {
    let full = || File::options().write(true).open("/dev/full").unwrap();
    let files = Directory::new();
    let kernel = files.file("kernel", &bzimage(power_off()));
    let process = Process::start(run(&kernel, 1).stdout(full()));
    let (code, _, errors) = process.finish();
    assert_eq!(code, Some(0), "{errors}");
    assert_eq!(errors.matches("No space left").count(), 1, "{errors}");
    assert!(errors.contains("15 bytes of the output"), "{errors}");
    for command in ["help", "check", "version"] {
        let process = Process::start(tivisor(&[command]).stdout(full()));
        let (code, _, errors) = process.finish();
        assert_eq!(code, Some(1), "{errors}");
        assert!(errors.contains("No space left"), "{errors}");
    }
}

#[test]
fn the_version_is_one_line() {
    for argument in ["version", "--version", "-V"] {
        let output = tivisor(&[argument]).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let expected = concat!("tivisor ", env!("CARGO_PKG_VERSION"), "\n");
        assert_eq!(String::from_utf8(output.stdout).unwrap(), expected);
    }
    let output = tivisor(&["--version", "run"]).output().unwrap();
    assert_eq!(output.status.code(), Some(2), "{output:?}");
}

/// Forbids 2 MiB pages for the process, whatever the settings of the host are.
fn forbid_huge_pages(command: &mut Command) {
    // SAFETY: the function only makes one system call, which is allowed after a fork. The
    // call has no memory operand.
    unsafe {
        command.pre_exec(|| match libc::prctl(libc::PR_SET_THP_DISABLE, 1, 0, 0, 0) {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        })
    };
}

#[test]
fn a_vm_without_2_mib_pages_warns_once() {
    let files = Directory::new();
    let kernel = files.file("kernel", &bzimage(triple_fault()));
    let mut command = run(&kernel, 1);
    forbid_huge_pages(&mut command);
    let mut process = Process::start(&mut command);
    let output = wait_until_ready(&mut process, 4);
    process.signal(libc::SIGTERM);
    let (code, _, errors) = process.finish_with_warning();
    join(output);
    assert_eq!(code, Some(143), "{errors}");
    assert!(errors.starts_with(RAM_WARNING), "{errors}");
    assert_eq!(errors.matches("2 MiB page").count(), 1, "{errors}");
}

fn prepared(kernel: &Path, memory_mib: u64) -> Command {
    let mut command = tivisor(&["run", "--cpus=1", "--memory-allocation=prepared"]);
    command.arg(format!("--memory-mib={memory_mib}"));
    command.arg("--kernel").arg(kernel);
    command
}

/// A value of a file in `/proc`, in KiB.
fn kib(path: &str, name: &str) -> Option<u64> {
    let text = fs::read_to_string(path).ok()?;
    let value = text.lines().find_map(|l| l.strip_prefix(name))?;
    value.trim().strip_suffix(" kB")?.parse().ok()
}

/// Waits for the end of the process, and returns the most memory that it has used, in KiB. The
/// process still has to be waited for as usual.
fn most_memory(process: &Process) -> u64 {
    // SAFETY: zeros are valid for these types.
    let (mut info, mut usage) = unsafe { mem::zeroed::<(libc::siginfo_t, libc::rusage)>() };
    wait_until("the process ends", || {
        // The function of the C library does not return the usage.
        // SAFETY: the call writes only to these two variables.
        let result = unsafe {
            libc::syscall(
                libc::SYS_waitid,
                libc::P_PID,
                process.0.id(),
                &raw mut info,
                libc::WEXITED | libc::WNOWAIT | libc::WNOHANG,
                &raw mut usage,
            )
        };
        assert_eq!(result, 0, "{}", io::Error::last_os_error());
        // SAFETY: the call has set this member, also if the process still runs.
        unsafe { info.si_pid() != 0 }
    });
    usage.ru_maxrss as u64
}

/// The shared memory that a process uses, in KiB. This number is not exact. It is the RAM, and also
/// the program if that is on a tmpfs, so compare it with [`used_when_ready`] of a VM that does not
/// prepare its RAM. `/proc/PID/smaps` tells them apart, but the process forbids to read it before it
/// has RAM.
fn shared_memory(process: &Process) -> Option<u64> {
    kib(&format!("/proc/{}/status", process.0.id()), "RssShmem:")
}

/// [`shared_memory`] when the guest runs.
fn used_when_ready(mut command: Command) -> u64 {
    let mut process = Process::start(&mut command);
    let output = wait_until_ready(&mut process, 1);
    let used = shared_memory(&process).unwrap();
    process.signal(libc::SIGTERM);
    assert_eq!(process.finish().0, Some(143));
    join(output);
    used
}

#[test]
fn prepared_ram_is_in_use_from_the_beginning() {
    let files = Directory::new();
    let kernel = files.file("kernel", &bzimage(wait()));
    let all = used_when_ready(prepared(&kernel, 64));
    let least = used_when_ready(run(&kernel, 1));
    assert!(all > least + (32 << 10), "{all} and {least} KiB");
}

/// The process is still allocating, so there is no VM yet.
#[test]
fn a_signal_ends_the_process_while_the_ram_is_prepared() {
    const RAM_MIB: u64 = 512;
    /// For each signal.
    const CHECKS: usize = 8;
    /// In all checks. The host can still be too busy to end the process in time.
    const MAX_LATE: usize = 2;
    let files = Directory::new();
    let kernel = files.file("kernel", &bzimage(wait()));
    // More than this is RAM that the process prepares. Before that, it is not ready for a signal.
    let least = used_when_ready(run(&kernel, 1));
    let mut late = Vec::new();
    for (signal, code, message) in SIGNALS {
        let mut checks = 0;
        let mut attempts = 0;
        while checks < CHECKS {
            attempts += 1;
            assert!(attempts <= 100, "this test always looked too late");
            let process = Process::start(&mut prepared(&kernel, RAM_MIB));
            let status = format!("/proc/{}/status", process.0.id());
            let used = || shared_memory(&process).unwrap_or(0).saturating_sub(least);
            wait_until("the process uses its RAM", || used() > 0);
            // Nothing changes between this look and the signal.
            process.signal(libc::SIGSTOP);
            wait_until("the process stops", || {
                fs::read_to_string(&status).unwrap().contains("State:\tT")
            });
            // Most of the work is left. This number is not exact.
            let is_preparing = used() < (RAM_MIB << 10) / 4;
            // Of all threads that prepare the RAM. The one for the signals then does not have to
            // wait for them on a busy host. None of them can be created or end now.
            let mut preparing = 0;
            for thread in fs::read_dir(format!("/proc/{}/task", process.0.id())).unwrap() {
                let thread = thread.unwrap();
                if fs::read_to_string(thread.path().join("comm")).unwrap() == "signals\n" {
                    continue;
                }
                let id = thread.file_name().into_string().unwrap().parse().unwrap();
                // SAFETY: the call has no memory operand.
                let result = unsafe { libc::setpriority(libc::PRIO_PROCESS, id, 19) };
                assert_eq!(result, 0);
                preparing += 1;
            }
            assert!(preparing >= 1);
            process.signal(signal);
            process.signal(libc::SIGCONT);
            let used = most_memory(&process);
            let (result, output, errors) = process.finish();
            assert_eq!(result, Some(code), "{errors}");
            // This number is not exact either.
            let is_late = used > (RAM_MIB << 10) / 16 * 15;
            if is_preparing && !is_late {
                assert_eq!((&*output, &*errors), ("", message));
            } else {
                // All of the RAM was there before the signal had an effect. So there can be the
                // warning about its pages, and the guest can have run.
                assert!("ready\n".starts_with(&output), "{output}");
                let warning = errors.strip_suffix(message).expect(&errors);
                assert!(
                    warning.is_empty() || warning.starts_with("warning: the host gave 2 MiB pages"),
                    "{errors}"
                );
            }
            if is_preparing {
                checks += 1;
                if is_late {
                    late.push(used);
                }
            }
        }
    }
    assert!(
        late.len() <= MAX_LATE,
        "the process did not end while it prepared the RAM: {late:?} KiB"
    );
}

/// The state of the pages is then unknown, and the warning must not say that they are
/// missing.
#[test]
fn a_program_that_cannot_read_its_page_map_says_so() {
    if is_root("root can read every file") {
        return;
    }
    let files = Directory::new();
    let kernel = files.file("kernel", &bzimage(power_off()));
    // The kernel protects the files in /proc of a process whose program is not readable.
    let copy = files.0.join("tivisor");
    // Other tests start processes at the same time, and those would inherit a descriptor of
    // this one for writing. The copy could not be started while they have it.
    let mut command = Command::new("cp");
    command.args([env!("CARGO_BIN_EXE_tivisor").as_ref(), copy.as_os_str()]);
    assert!(Process::start(&mut command).wait().success());
    fs::set_permissions(&copy, fs::Permissions::from_mode(0o111)).unwrap();
    assert!(File::open(&copy).is_err());
    for allocation in ["on-demand", "prepared"] {
        let mut command = program(&copy, &["run", "--cpus=1", "--memory-mib=64"]);
        command.arg(format!("--memory-allocation={allocation}"));
        command.arg("--kernel").arg(&kernel);
        let (code, _, errors) = Process::start(&mut command).finish_with_warning();
        assert_eq!(code, Some(0), "{errors}");
        assert!(
            errors.starts_with("warning: cannot check whether"),
            "{errors}"
        );
        assert!(errors.contains("Permission denied"), "{errors}");
        assert_eq!(errors.lines().count(), 1, "{errors}");
    }
}

/// The available memory is checked again after each reset. If that did not work, the VM would end.
/// The limit is only for safety.
#[test]
fn prepared_ram_is_possible_after_a_reset() {
    let files = Directory::new();
    let kernel = files.file("kernel", &bzimage(triple_fault()));
    // With 1 GiB, several threads do it, which are restricted like the others.
    for (memory_mib, limit_gib) in [(64, 2), (1024, 4)] {
        let mut command = prepared(&kernel, memory_mib);
        limit(&mut command, libc::RLIMIT_AS, limit_gib << 30);
        let mut process = Process::start(&mut command);
        let output = wait_until_ready(&mut process, 4);
        process.signal(libc::SIGTERM);
        let (code, _, errors) = process.finish();
        join(output);
        assert_eq!(code, Some(143), "{errors}");
        assert!(!errors.contains("error:"), "{errors}");
    }
}

/// With several, threads open files of the host while the VM runs. A choice of the user is kept.
///
/// Each arena besides the first one has 64 MiB of addresses. The process protects its memory, so
/// that only the sum of all its addresses is visible.
#[test]
fn there_is_one_arena_unless_the_user_wants_more() {
    let files = Directory::new();
    let kernel = files.file("kernel", &bzimage(wait()));
    let tunables = |value| Some(("GLIBC_TUNABLES", value));
    let mut with_one = None;
    for (variable, limit) in [
        (Some(("MALLOC_ARENA_MAX", "1")), 1),
        (None, 1),
        (Some(("MALLOC_ARENA_MAX", "8")), 8),
        (tunables("glibc.malloc.arena_max=8"), 8),
        // The C library ignores these, and would calculate a number.
        (Some(("MALLOC_ARENA_MAX", "08")), 8),
        (tunables("glibc.malloc.arena_max=08"), 8),
        (tunables("glibc.malloc.arena_max=8:bad"), 8),
        (
            tunables("glibc.malloc.arena_max=1:glibc.malloc.arena_max=1=2"),
            1,
        ),
    ] {
        // More threads than arenas.
        let mut command = run(&kernel, 24);
        command.env_remove("MALLOC_ARENA_MAX");
        command.env_remove("GLIBC_TUNABLES");
        command.envs(variable);
        let mut process = Process::start(&mut command);
        let output = wait_until_ready(&mut process, 1);
        let status = format!("/proc/{}/status", process.0.id());
        let addresses = kib(&status, "VmSize:").unwrap();
        let with_one = *with_one.get_or_insert(addresses);
        // The rest differs by much less.
        let count = (addresses + (32 << 10)).saturating_sub(with_one) / (64 << 10);
        assert_eq!(count > 0, limit > 1, "{variable:?}: {count}");
        assert!(count < limit, "{variable:?}: {count}");
        process.signal(libc::SIGTERM);
        // The C library can write a warning about the variable.
        assert_eq!(process.finish_with_bytes().0, Some(143));
        join(output);
    }
}

/// Gives the process a copy of a descriptor with this number.
///
/// The new process first has all descriptors of this one, also those of tests that run at the
/// same time. The number must be higher than all of them, or it could replace one that is needed.
fn inherit(command: &mut Command, descriptor: OwnedFd, number: i32) {
    const UNUSED: i32 = 900;
    assert!(number >= UNUSED && descriptor.as_raw_fd() < UNUSED);
    // SAFETY: the function only makes one system call, which is allowed after a fork. Nothing
    // uses the number, because the kernel gives the lowest free ones, and those are lower.
    unsafe {
        command.pre_exec(move || match libc::dup2(descriptor.as_raw_fd(), number) {
            -1 => Err(io::Error::last_os_error()),
            _ => Ok(()),
        })
    };
}

/// Whoever starts the process can have forgotten to close something.
#[test]
fn inherited_descriptors_are_closed() {
    let files = Directory::new();
    let kernel = files.file("kernel", &bzimage(wait()));
    let mut command = run(&kernel, 1);
    let mut readers = Vec::new();
    for number in [900, 901, 950] {
        let (reader, writer) = io::pipe().unwrap();
        inherit(&mut command, writer.into(), number);
        readers.push(reader);
    }
    let mut process = Process::start(&mut command);
    // It contains the other descriptors for writing.
    drop(command);
    let output = wait_until_ready(&mut process, 1);
    for reader in readers {
        assert_eq!(join(read(reader)), []);
    }
    process.signal(libc::SIGTERM);
    assert_eq!(process.finish().0, Some(143));
    join(output);
}

/// Shells give such paths for `--kernel <(command)`. They work, and nothing is left of them.
#[test]
fn paths_can_mean_inherited_descriptors() {
    let files = disk_directory();
    let path = files.file("disk", &[0; 4096]);
    let descriptors =
        |process: &Process| fs::metadata(format!("/proc/{}/fd", process.0.id())).unwrap();

    // The same with other paths.
    let mut command = run(&files.file("kernel", &bzimage(wait())), 1);
    for _ in 0..3 {
        command.arg("--read-only-disk").arg(&path);
    }
    let mut process = Process::start(&mut command);
    let output = wait_until_ready(&mut process, 1);
    let expected = descriptors(&process).len();
    process.signal(libc::SIGTERM);
    assert_eq!(process.finish().0, Some(143));
    join(output);

    let disk = File::open(path).unwrap();
    let (reader, mut writer) = io::pipe().unwrap();
    let mut command = run("/dev/fd/960".as_ref(), 1);
    // One is given twice, and the next number is needed too.
    for path in ["/proc/self/fd/950", "/dev/fd/951", "/dev/fd/950"] {
        command.args(["--read-only-disk", path]);
    }
    inherit(&mut command, reader.into(), 960);
    inherit(&mut command, disk.try_clone().unwrap().into(), 951);
    inherit(&mut command, disk.into(), 950);
    let (reader, unused) = io::pipe().unwrap();
    inherit(&mut command, unused.into(), 955);
    let mut process = Process::start(&mut command);
    drop(command);
    writer.write_all(&bzimage(wait())).unwrap();
    drop(writer);
    let output = wait_until_ready(&mut process, 1);
    assert_eq!(join(read(reader)), []);
    assert_eq!(descriptors(&process).len(), expected);
    process.signal(libc::SIGTERM);
    let (code, _, errors) = process.finish();
    assert_eq!(code, Some(143), "{errors}");
    join(output);
}

/// Whoever writes to a named pipe can be done before the process begins. Then nobody can open the
/// pipe any more without waiting for another writer.
#[test]
fn a_named_pipe_can_be_read_after_its_writer_has_ended() {
    let files = Directory::new();
    let image = bzimage(power_off());
    let file = files.file("kernel", &image);
    for option in ["--kernel", "--initramfs"] {
        for path in [
            "/dev/fd/950",
            "/proc/self/fd/950",
            "/dev/fd/0",
            "/dev/stdin",
        ] {
            let mut command = tivisor(&["run", "--cpus=1", "--memory-mib=64", option, path]);
            if option != "--kernel" {
                command.arg("--kernel").arg(&file);
            }
            let name = files.0.join("pipe");
            let reader = new_named_pipe(&name);
            let mut writer = File::options().write(true).open(&name).unwrap();
            fs::remove_file(name).unwrap();
            // This does not wait, because it fits into the pipe.
            assert!(image.len() < 65536);
            writer.write_all(&image).unwrap();
            drop(writer);
            if path.ends_with("950") {
                inherit(&mut command, reader.into(), 950);
            } else {
                command.stdin(reader);
            }
            let (code, output, errors) = Process::start(&mut command).finish();
            assert_eq!((code, &*errors), (Some(0), ""), "{option} {path}");
            assert!(output.starts_with("red: "), "{output:?}");
        }
    }
}

/// Whoever writes to the pipe can also come later than the process.
#[test]
fn a_named_pipe_is_not_empty_before_it_has_a_writer() {
    let files = Directory::new();
    let path = files.0.join("pipe");
    let mut command = run("/dev/stdin".as_ref(), 1);
    command.stdin(new_named_pipe(&path));
    let process = Process::start(&mut command);
    // Until the process waits, or has ended because of the mistake.
    let main = Task(format!("/proc/{}", process.0.id()).into());
    wait_until("the pipe", || "SZ".contains(main.state_and_time().0));
    thread::sleep(Duration::from_millis(100));
    let mut writer = File::options().write(true).open(path).unwrap();
    writer.write_all(&bzimage(power_off())).unwrap();
    drop(writer);
    let (code, _, errors) = process.finish();
    assert_eq!((code, &*errors), (Some(0), ""));
}

/// Data never comes out of the end for writing, so a wait for it would not end.
#[test]
fn the_wrong_end_of_a_pipe_is_an_error() {
    let files = disk_directory();
    let disk = files.file("disk", &[0; 4096]);
    for option in ["--kernel", "--firmware"] {
        for path in [
            "/dev/fd/950",
            "/dev/stdin",
            // The test reads from these, as `| cat` does.
            "/dev/stdout",
            "/dev/fd/1",
            "/dev/stderr",
            "/proc/self/fd/2",
        ] {
            let mut command = tivisor(&["run", "--cpus=1", "--memory-mib=256", option, path]);
            command.arg("--read-only-disk").arg(&disk);
            // Somebody can still read from it.
            let (_reader, writer) = io::pipe().unwrap();
            match path {
                "/dev/stdin" => {
                    command.stdin(writer);
                }
                "/dev/fd/950" => inherit(&mut command, writer.into(), 950),
                _ => {}
            }
            let (code, _, errors) = Process::start(&mut command).finish();
            assert_eq!(code, Some(1), "{errors}");
            for part in [option, "can only be written to"] {
                assert!(errors.contains(part), "{option} {path}: {errors}");
            }
        }
    }
}

/// A new named pipe, open for reading. Reads wait.
fn new_named_pipe(path: &Path) -> File {
    let name = CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: the name is a valid string.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    // With this flag, the first one does not wait for the second one.
    let reader = File::options()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .unwrap();
    // SAFETY: the call has no memory operand.
    let result = unsafe { libc::fcntl(reader.as_raw_fd(), libc::F_SETFL, 0) };
    assert_eq!(result, 0);
    reader
}

/// An inherited pipe has the flags that somebody else has chosen, and no end.
#[test]
fn an_inherited_pipe_is_read_with_a_limit_even_if_it_does_not_wait() {
    let image = bzimage(power_off());
    for (is_endless, expected) in [(false, 0), (true, 1)] {
        let (reader, mut writer) = io::pipe().unwrap();
        // SAFETY: the call has no memory operand.
        let result = unsafe { libc::fcntl(reader.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) };
        assert_eq!(result, 0);
        let mut command = run("/dev/fd/950".as_ref(), 1);
        inherit(&mut command, reader.into(), 950);
        let process = Process::start(&mut command);
        drop(command);
        // Until the process waits for data.
        let main = Task(format!("/proc/{}", process.0.id()).into());
        wait_until("the pipe", || main.state_and_time().0 == 'S');
        for part in image.chunks(1000) {
            writer.write_all(part).unwrap();
            thread::sleep(Duration::from_millis(1));
        }
        if is_endless {
            // Until the process does not read any more.
            while writer.write_all(&[0; 65536]).is_ok() {}
        }
        drop(writer);
        let (code, _, errors) = process.finish();
        assert_eq!(code, Some(expected), "{errors}");
        assert_eq!(
            errors.contains("does not fit into the 64 MiB"),
            is_endless,
            "{errors}"
        );
    }
}

/// The number of a closed descriptor is used again, first for the standard output. If that is a file,
/// it must not become the disk or the kernel.
#[test]
fn paths_that_mean_another_file_later_are_errors() {
    let files = disk_directory();
    let image = bzimage(power_off());
    let kernel = files.file("kernel", &image);
    let link = files.0.join("link");
    std::os::unix::fs::symlink("/dev/fd/3", &link).unwrap();
    let other = "it became another file while TiVisor started";
    for (path, redirection, expected) in [
        (Path::new("/proc/thread-self/fd/3"), "3<>\"$0\"", other),
        (&link, "3<>\"$0\"", other),
        // The standard output does not get this number before the path is looked up.
        (Path::new("/dev/fd/3"), "3>&-", "No such file or directory"),
    ] {
        for option in ["--disk", "--read-only-disk", "--kernel", "--initramfs"] {
            // Everything is usable as any of them, so that nothing else is the reason.
            let file = files.file("file", &image);
            let log = files.file("log", &image);
            // The shell can replace a descriptor with such a low number, unlike `inherit`.
            let mut command = program("sh".as_ref(), &["-c"]);
            command.arg(format!("exec \"$@\" {redirection}"));
            command.arg(&file).arg(env!("CARGO_BIN_EXE_tivisor"));
            command.args(["run", "--memory-mib=64", "--cpus=1", option]);
            command.arg(path);
            if option != "--kernel" {
                command.arg("--kernel").arg(&kernel);
            }
            let output = File::options().read(true).append(true).open(&log);
            command.stdout(output.unwrap());
            let (code, _, errors) = Process::start(&mut command).finish();
            assert_eq!(code, Some(1), "{option} {path:?}: {errors}");
            let what = match option {
                "--kernel" | "--initramfs" => format!("cannot read {option} {path:?}: "),
                _ => format!("cannot use the disk {path:?}: "),
            };
            let start = format!("error: cannot start the VM: {what}{expected}");
            assert!(errors.starts_with(&start), "{errors}");
            assert_eq!(fs::read(&log).unwrap(), image);
        }
    }
}

/// The path with the number of the process itself is not one of those that are known.
#[test]
fn a_descriptor_by_the_number_of_the_process_is_an_error() {
    let files = disk_directory();
    let image = bzimage(power_off());
    let kernel = files.file("kernel", &image);
    for option in ["--disk", "--kernel"] {
        let file = files.file("file", &image);
        // The process gets the number of the shell.
        let mut command = program("sh".as_ref(), &["-c"]);
        command.arg("exec \"$@\" /proc/$$/fd/3 3<>\"$0\"");
        command.arg(&file).arg(env!("CARGO_BIN_EXE_tivisor"));
        command.args(["run", "--memory-mib=64", "--cpus=1"]);
        if option != "--kernel" {
            command.arg("--kernel").arg(&kernel);
        }
        command.arg(option);
        let (code, _, errors) = Process::start(&mut command).finish();
        assert_eq!(code, Some(1), "{option}: {errors}");
        let hint = "The path of an inherited descriptor has to be exactly /dev/fd/N";
        assert!(errors.contains(hint), "{option}: {errors}");
        assert_eq!(fs::read(&file).unwrap(), image);
    }
}

/// The path has another file after TiVisor has looked for it, and before it opens it.
#[test]
fn a_disk_that_is_replaced_during_the_start_is_not_used() {
    let files = disk_directory();
    let pipe = files.0.join("pipe");
    let path = std::ffi::CString::new(pipe.to_str().unwrap()).unwrap();
    // SAFETY: the path is a valid string.
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    let disk = files.file("disk", &[0; 4096]);
    // It exists at the same time as the first one, so it has another inode.
    let other = files.file("other", &[1; 4096]);
    let mut process = Process::start(run(&pipe, 1).arg("--disk").arg(&disk));
    // This waits until TiVisor opens the kernel, which it does before it opens the disks.
    let writer = thread::spawn(move || File::options().write(true).open(pipe).unwrap());
    let mut writer = join(writer);
    fs::rename(&other, &disk).unwrap();
    writer.write_all(&bzimage(power_off())).unwrap();
    drop(writer);
    let status = process.wait();
    let (_, _, errors) = process.finish();
    assert_eq!(status.code(), Some(1), "{errors}");
    assert!(errors.contains("it became another file"), "{errors}");
    assert!(errors.contains("start the VM again"), "{errors}");
    assert_eq!(fs::read(&disk).unwrap(), [1; 4096]);
}

/// Nobody else can find them any more, but they are still usable.
#[test]
fn removed_files_can_be_used_with_their_descriptors() {
    let files = disk_directory();
    let image = files.file("kernel", &bzimage(power_off()));
    let disk = files.file("disk", &[0; 4096]);
    let mut command = run("/dev/fd/950".as_ref(), 1);
    command.args(["--read-only-disk", "/dev/fd/951"]);
    inherit(&mut command, File::open(&image).unwrap().into(), 950);
    inherit(&mut command, File::open(&disk).unwrap().into(), 951);
    fs::remove_file(image).unwrap();
    fs::remove_file(disk).unwrap();
    let (code, _, errors) = Process::start(&mut command).finish();
    assert_eq!((code, &*errors), (Some(0), ""));
}

/// The process has fewer addresses than the RAM needs, but enough for the rest. If it did not
/// check the memory, it could therefore not map the RAM, and would not use up the memory of the
/// host.
#[test]
fn more_prepared_ram_than_the_host_has_is_an_error() {
    const ADDRESSES: u64 = 1 << 30;
    let files = Directory::new();
    let kernel = files.file("kernel", &bzimage(wait()));
    let total = kib("/proc/meminfo", "MemTotal:").unwrap() >> 10;
    let too_much = |kernel: &Path, allocation| {
        let mut command = tivisor(&["run", "--cpus=1", "--memory-allocation", allocation]);
        command.arg(format!("--memory-mib={}", total + 1024));
        command.arg("--kernel").arg(kernel);
        limit(&mut command, libc::RLIMIT_AS, ADDRESSES);
        command
    };

    // First, the limit has to work. This does not allocate the RAM even without it.
    let (code, _, errors) = Process::start(&mut too_much(&kernel, "on-demand")).finish();
    assert_eq!(code, Some(1), "{errors}");
    assert!(errors.contains("Cannot allocate memory"), "{errors}");

    let (code, output, errors) = Process::start(&mut too_much(&kernel, "prepared")).finish();
    assert_eq!((code, &*output), (Some(1), ""), "{errors}");
    assert!(errors.contains("are needed at once"), "{errors}");
    assert!(errors.contains("hint: decrease --memory-mib"), "{errors}");
    assert!(errors.contains("--memory-allocation on-demand"), "{errors}");

    // The kernel is checked before the RAM.
    let text = files.file("text", &[b'x'; 5000]);
    let (code, _, errors) = Process::start(&mut too_much(&text, "prepared")).finish();
    assert_eq!(code, Some(1), "{errors}");
    assert!(errors.contains("not a valid bzImage"), "{errors}");
}

/// The process waits for a kernel that nobody writes.
#[test]
fn a_signal_ends_the_process_before_there_is_a_vm() {
    let files = Directory::new();
    for (signal, code, message) in SIGNALS {
        // Other tests start processes at the same time, and those inherit the descriptor for
        // writing for a moment. In a pipe that was used before, the process could therefore
        // find a writer that is about to disappear, and read an empty kernel.
        let kernel = files.0.join(message.split(' ').next().unwrap());
        let path = CString::new(kernel.as_os_str().as_bytes()).unwrap();
        // SAFETY: the path is a valid string.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        let mut process = Process::start(&mut run(&kernel, 1));
        let start = Instant::now();
        let mut options = File::options();
        options.write(true).custom_flags(libc::O_NONBLOCK);
        // This fails until the process opens the other end.
        let writer = loop {
            match options.open(&kernel) {
                Ok(writer) => break writer,
                Err(e) => assert_eq!(e.raw_os_error(), Some(libc::ENXIO), "{e}"),
            }
            if process.0.try_wait().unwrap().is_some() {
                panic!("the process has ended: {:?}", process.finish());
            }
            assert!(start.elapsed() < TIMEOUT, "the process opens no kernel");
            thread::sleep(Duration::from_millis(1));
        };
        process.signal(signal);
        assert_eq!(process.finish().0, Some(code));
        drop(writer);
    }
}

#[test]
fn a_signal_that_the_parent_ignores_does_not_end_the_vm() {
    let files = Directory::new();
    let kernel = files.file("kernel", &bzimage(wait()));
    let mut shell = Command::new("sh");
    shell.args(["-c", "trap '' INT; exec \"$0\" \"$@\""]);
    let command = run(&kernel, 1);
    shell.arg(command.get_program()).args(command.get_args());
    shell.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut process = Process::start(&mut shell);
    let _output = wait_until_ready(&mut process, 1);
    process.signal(libc::SIGINT);
    // The exit code tells which signal was accepted first.
    process.signal(libc::SIGTERM);
    assert_eq!(process.finish().0, Some(143));
}

#[test]
fn a_closed_output_does_not_end_the_vm() {
    let files = Directory::new();
    let kernel = files.file("kernel", &bzimage(print_and_power_off()));
    let mut process = Process::start(&mut run(&kernel, 1));
    let mut output = process.0.stdout.take().unwrap();
    // This also closes the output.
    join(thread::spawn(move || {
        output.read_exact(&mut [0; 100]).unwrap();
    }));
    let (code, _, errors) = process.finish();
    assert_eq!(code, Some(0), "{errors}");
    assert_eq!(errors.matches("Broken pipe").count(), 1, "{errors}");
    assert!(
        errors.contains("bytes of the output of the guest were lost"),
        "{errors}"
    );
}

#[test]
fn an_output_that_nobody_reads_does_not_stop_the_vm() {
    let files = Directory::new();
    let kernel = files.file("kernel", &bzimage(print_and_power_off()));
    let mut process = Process::start(&mut run(&kernel, 1));
    // The pipe stays open.
    let _output = process.0.stdout.take();
    let (code, _, errors) = process.finish();
    assert_eq!(code, Some(0), "{errors}");
    assert!(errors.contains("nobody reads the output"), "{errors}");
    assert!(
        errors.contains("bytes of the output of the guest were lost"),
        "{errors}"
    );
}

/// A pipe that has no room, and how many bytes are in it. Whoever writes to it has to wait.
fn full_pipe() -> (io::PipeReader, io::PipeWriter, usize) {
    let (reader, writer) = io::pipe().unwrap();
    let set_flags = |flags: libc::c_int| {
        // SAFETY: the call has no memory operand.
        let result = unsafe { libc::fcntl(writer.as_raw_fd(), libc::F_SETFL, flags) };
        assert_eq!(result, 0);
    };
    set_flags(libc::O_NONBLOCK);
    let filled = (0..).find(|_| (&writer).write(b"x").is_err()).unwrap();
    set_flags(0);
    (reader, writer, filled)
}

/// How many bytes a pipe holds now.
fn queued(pipe: &impl AsRawFd) -> usize {
    let mut count: libc::c_int = 0;
    // SAFETY: the request writes one integer to the pointer, which is valid.
    let result = unsafe { libc::ioctl(pipe.as_raw_fd(), libc::FIONREAD, &raw mut count) };
    assert_eq!(result, 0);
    count as usize
}

/// Looks until the condition is true.
#[track_caller]
fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
    let start = Instant::now();
    while !condition() {
        assert!(start.elapsed() < TIMEOUT, "{what}");
        thread::sleep(Duration::from_micros(100));
    }
}

/// The guest causes a warning, but does not wait for its receiver.
#[test]
fn messages_that_nobody_reads_do_not_stop_the_vm() {
    let files = Directory::new();
    let kernel = files.file("kernel", &bzimage(sleep_and_wait()));
    let (reader, writer, filled) = full_pipe();
    let mut process = Process::start(run(&kernel, 1).stderr(writer));
    let output = wait_until_ready(&mut process, 1);
    // Now somebody reads.
    let errors = read(reader);
    process.signal(libc::SIGTERM);
    assert_eq!(process.finish().0, Some(143));
    join(output);
    let errors = messages(&join(errors)[filled..]);
    assert_eq!(errors.matches("sleep type 1").count(), 1, "{errors}");
}

#[test]
fn a_signal_ends_a_vm_whose_output_nobody_reads() {
    let files = Directory::new();
    let kernel = files.file("kernel", &bzimage(print_forever()));
    // On a busy host, everything can take longer. Without a signal, this takes 10 seconds.
    let is_fast = (0..10).any(|_| {
        let (mut process, errors, _output) = start_unread(&kernel, 1);
        process.signal(libc::SIGTERM);
        wait_for_vcpus(&process, 0);
        let start = Instant::now();
        assert_eq!(process.wait().code(), Some(143));
        let took = start.elapsed();
        let errors = messages(&join(errors));
        // The process has waited for the output, but the reason did not have to.
        assert!(errors.starts_with("SIGTERM ended the VM\n"), "{errors}");
        assert!(errors.contains("were lost"), "{errors}");
        took < Duration::from_secs(8)
    });
    assert!(is_fast, "the process waits for the reader");
}

/// Starts a VM whose output nobody reads, and waits until the output is full.
fn start_unread(kernel: &Path, cpus: u32) -> (Process, JoinHandle<Vec<u8>>, impl Drop + use<>) {
    let mut process = Process::start(&mut run(kernel, cpus));
    let output = process.0.stdout.take().unwrap();
    let mut errors = BufReader::new(process.0.stderr.take().unwrap());
    let (line, errors) = join(thread::spawn(move || {
        let mut line = String::new();
        errors.read_line(&mut line).unwrap();
        for warning in [ROOT_WARNING, RAM_WARNING] {
            if line.contains(warning) {
                line.clear();
                errors.read_line(&mut line).unwrap();
            }
        }
        (line, errors)
    }));
    assert!(line.contains("nobody reads the output"), "{line}");
    (process, read(errors), OwnedFd::from(output))
}

/// Without the second signal, the process would wait for the output and then print more.
#[test]
fn a_second_signal_ends_the_process_at_once() {
    let files = Directory::new();
    let kernel = files.file("kernel", &bzimage(print_forever()));
    let (mut process, errors, _output) = start_unread(&kernel, 1);
    // If both wait, the process receives SIGINT first.
    process.signal(libc::SIGINT);
    process.signal(libc::SIGTERM);
    assert_eq!(process.wait().code(), Some(130));
    let errors = messages(&join(errors));
    assert!(
        ["", "SIGINT ended the VM\n"].contains(&&*errors),
        "{errors}"
    );
}

/// The directory in `/proc` of a thread.
struct Task(PathBuf);

impl Task {
    /// The state, and the time of the host's CPUs that the thread has used, in units of 10 ms.
    fn state_and_time(&self) -> (char, u64) {
        let text = fs::read_to_string(self.0.join("stat")).unwrap();
        // The name is before this.
        let fields: Vec<_> = text[text.rfind(')').unwrap() + 2..].split(' ').collect();
        let time = [11, 12].map(|i| fields[i].parse::<u64>().unwrap());
        (fields[0].parse().unwrap(), time.iter().sum())
    }
}

/// The threads with names that begin like this.
fn threads(process: &Process, name: &str) -> Vec<Task> {
    let tasks = fs::read_dir(format!("/proc/{}/task", process.0.id())).unwrap();
    let tasks = tasks.map(|task| Task(task.unwrap().path()));
    // A thread can end while this looks at it.
    tasks
        .filter(|task| fs::read_to_string(task.0.join("comm")).is_ok_and(|n| n.starts_with(name)))
        .collect()
}

/// Waits until only `count` threads of vCPUs or fewer are left.
fn wait_for_vcpus(process: &Process, count: usize) {
    let start = Instant::now();
    while threads(process, "vcpu").len() > count {
        assert!(start.elapsed() < TIMEOUT, "the VM does not end");
        thread::sleep(Duration::from_micros(100));
    }
}

/// The user presses Ctrl-C twice while the threads of a VM end that has failed.
#[test]
fn two_signals_after_a_failure_do_not_hide_the_reason() {
    const VCPUS: u32 = 64;
    let files = Directory::new();
    let kernel = files.file("kernel", &bzimage(print_and_fail()));
    for _ in 0..5 {
        let (mut process, errors, _output) = start_unread(&kernel, VCPUS);
        wait_for_vcpus(&process, VCPUS as usize - 1);
        process.signal(libc::SIGINT);
        process.signal(libc::SIGTERM);
        assert_eq!(process.wait().code(), Some(3));
        let errors = messages(&join(errors));
        let expected = "error: the VM cannot continue: vCPU 0";
        assert!(errors.starts_with(expected), "{errors}");
        assert_eq!(errors.matches(expected).count(), 1, "{errors}");
    }
}

/// Nobody reads the messages before the signals have arrived. The process then waits for a
/// second until the reason is written.
#[test]
fn a_signal_waits_until_the_reason_of_a_failure_is_written() {
    const SIGNAL_TIMEOUT: Duration = Duration::from_secs(1);
    let files = Directory::new();
    let kernel = files.file("kernel", &bzimage(print_and_fail()));
    for attempt in 1.. {
        assert!(attempt <= 20, "this test was always too slow");
        let (mut reader, writer, filled) = full_pipe();
        let mut process = Process::start(run(&kernel, 1).stderr(writer));
        let output = process.0.stdout.take().unwrap();
        // The thread of the vCPU exists then. The host can make pipes small, so this does not
        // look for a certain size.
        wait_until("the guest prints", || queued(&output) > 0);
        wait_for_vcpus(&process, 0);
        let sent = Instant::now();
        process.signal(libc::SIGINT);
        process.signal(libc::SIGTERM);
        // SIGINT comes first, and the process waits when it is no longer pending.
        let status = format!("/proc/{}/status", process.0.id());
        wait_until("the process takes the signal", || {
            let status = fs::read_to_string(&status).unwrap_or_default();
            let pending = status.lines().find_map(|l| l.strip_prefix("ShdPnd:"));
            // A process that has ended may have no such line.
            let pending = pending.map(|p| u64::from_str_radix(p.trim(), 16).unwrap());
            pending.is_none_or(|p| p & 1 << (libc::SIGINT - 1) == 0)
        });
        let mut first = [0];
        reader.read_exact(&mut first).unwrap();
        // If this began too late, the process may have ended before, and this shows nothing.
        let in_time = sent.elapsed() < SIGNAL_TIMEOUT / 4;
        let errors = read(reader);
        assert_eq!(process.wait().code(), Some(3));
        let errors = messages(&join(errors)[filled - first.len()..]);
        if in_time {
            let expected = "error: the VM cannot continue: vCPU 0";
            assert!(errors.contains(expected), "{errors}");
            break;
        }
    }
}

/// The reason is written only partly when the signal arrives.
#[test]
fn a_signal_does_not_hide_that_the_vm_could_not_start() {
    if is_root("the warning about root comes first") {
        return;
    }
    const PAGE: usize = 4096;
    let (mut reader, writer, filled) = full_pipe();
    // The first part of a long message fits then.
    reader.read_exact(&mut [0; PAGE]).unwrap();
    let kernel = "x".repeat(2 * PAGE);
    let mut process = Process::start(run(kernel.as_ref(), 1).stderr(writer));
    let part = filled - PAGE + 1;
    wait_until("a part of the message", || queued(&reader) >= part);
    process.signal(libc::SIGTERM);
    assert_eq!(process.wait().code(), Some(1));
    drop(reader);
}

/// The process has no thread that could react to signals.
#[test]
fn a_signal_ends_a_process_that_cannot_start_threads() {
    if is_root("root can always start threads") {
        return;
    }
    let files = Directory::new();
    let kernel = files.file("kernel", &bzimage(wait()));
    for (signal, ..) in SIGNALS {
        let (_reader, writer, _) = full_pipe();
        let mut command = run(&kernel, 1);
        limit(command.stderr(writer), libc::RLIMIT_NPROC, 0);
        let mut process = Process::start(&mut command);
        let status = format!("/proc/{}/status", process.0.id());
        // It waits for a reader of the message.
        wait_until("the process waits", || {
            fs::read_to_string(&status).unwrap().contains("State:\tS")
        });
        process.signal(signal);
        let start = Instant::now();
        let status = loop {
            if let Some(status) = process.0.try_wait().unwrap() {
                break status;
            }
            assert!(start.elapsed() < TIMEOUT / 10, "the process does not end");
            thread::sleep(Duration::from_millis(1));
        };
        assert_eq!(status.signal(), Some(signal), "{status}");
    }
}

/// As with `2>&1`. The guest has begun a line and does not end it.
#[test]
fn messages_begin_a_line_if_both_outputs_are_the_same() {
    let files = Directory::new();
    let kernel = files.file("kernel", &bzimage(fail_in_a_line()));
    let (reader, writer) = io::pipe().unwrap();
    let mut command = run(&kernel, 1);
    command.stdout(writer.try_clone().unwrap()).stderr(writer);
    let mut process = Process::start(&mut command);
    drop(command);
    let text = read(reader);
    assert_eq!(process.wait().code(), Some(3));
    let text = String::from_utf8(join(text)).unwrap();
    // A warning can appear at any time, also in the middle of the word.
    let of_guest = text.lines().filter(|l| !l.starts_with("tivisor: "));
    assert!(of_guest.collect::<String>().contains("ready"), "{text}");
    let messages = text.matches("tivisor: ").count();
    let lines = text.lines().filter(|l| l.starts_with("tivisor: "));
    assert!(messages > 0 && lines.count() == messages, "{text}");
}

/// The signal arrives while the threads of the VM end, or after that. In both cases, the user
/// does not want to wait for the output.
#[test]
fn a_signal_after_the_end_of_the_vm_keeps_the_exit_code() {
    const VCPUS: u32 = 16;
    let files = Directory::new();
    let kernel = files.file("kernel", &bzimage(print_a_little_and_power_off()));
    // The process waits this long for the output if there is no signal.
    const OUTPUT_TIMEOUT: Duration = Duration::from_secs(10);
    // Returns whether the process did not wait for the output. `None` if the signal was too late
    // to find out.
    let ends_at_once = |left, delay| {
        let (output, writer) = io::pipe().unwrap();
        // Room for one page, so not for everything. SAFETY: the call has no memory operand.
        let room = unsafe { libc::fcntl(output.as_raw_fd(), libc::F_SETPIPE_SZ, 4096) };
        assert_eq!(room, 4096);
        let mut process = Process::start(run(&kernel, VCPUS).stdout(writer));
        let errors = read(process.0.stderr.take().unwrap());
        // The VM ends after the last look at which the pipe was empty.
        let begin = Instant::now();
        let (mut start, mut next) = (begin, begin);
        while queued(&output) == 0 {
            assert!(begin.elapsed() < TIMEOUT, "the guest does not print");
            thread::sleep(Duration::from_micros(100));
            (start, next) = (next, Instant::now());
        }
        wait_for_vcpus(&process, left);
        thread::sleep(delay);
        process.signal(libc::SIGTERM);
        let in_time = start.elapsed() < OUTPUT_TIMEOUT / 2;
        assert_eq!(process.wait().code(), Some(0));
        let time = start.elapsed();
        let errors = messages(&join(errors));
        assert!(!errors.contains("SIGTERM"), "{errors}");
        // The process says this after it has waited.
        in_time.then_some(!errors.contains("were lost") || time < OUTPUT_TIMEOUT)
    };
    // With the delay, the process most likely waits for the output already.
    let (none, delay) = (Duration::ZERO, Duration::from_millis(300));
    for (left, delay) in [
        (VCPUS as usize - 1, none),
        (VCPUS as usize / 2, none),
        (0, none),
        (0, delay),
    ] {
        let results = (0..30).filter_map(|_| ends_at_once(left, delay)).take(5);
        let results: Vec<_> = results.collect();
        assert_eq!(results.len(), 5, "this test was too slow too often");
        // A slow host can also make the process slow.
        let count = results.iter().filter(|r| **r).count();
        assert!(
            count >= 3,
            "the process waits for the output, {left} {delay:?}: {results:?}"
        );
    }
}

#[test]
fn a_signal_after_a_failure_does_not_hide_the_reason() {
    let files = Directory::new();
    let kernel = files.file("kernel", &bzimage(print_and_fail()));
    for _ in 0..5 {
        let (mut process, errors, _output) = start_unread(&kernel, 1);
        wait_for_vcpus(&process, 0);
        process.signal(libc::SIGTERM);
        assert_eq!(process.wait().code(), Some(3));
        let errors = messages(&join(errors));
        let expected = "error: the VM cannot continue: vCPU 0";
        assert!(errors.starts_with(expected), "{errors}");
    }
}

#[test]
fn closed_streams_do_not_change_the_exit_code() {
    let closed = || {
        let (reader, writer) = io::pipe().unwrap();
        drop(reader);
        writer
    };
    let files = Directory::new();
    for (code, expected) in [(power_off(), 0), (fail(), 3)] {
        let kernel = files.file("kernel", &bzimage(code));
        let mut command = run(&kernel, 1);
        command.stdout(closed()).stderr(closed());
        assert_eq!(Process::start(&mut command).finish().0, Some(expected));
    }
    for (arguments, expected) in [(["help"], 0), (["check"], 0), (["run"], 2)] {
        let mut command = tivisor(&arguments);
        command.stdout(closed()).stderr(closed());
        assert_eq!(Process::start(&mut command).finish().0, Some(expected));
    }
}

// A program for Linux on the root disk. It prints what is in a file, adds a record to the file
// again and again, and prints each record after it is on the disk.
machine_code!(
    record_init,
    "mov eax, 2", // open
    "lea rdi, [rip + 11f]",
    "mov esi, 0x442", // O_RDWR | O_CREAT | O_APPEND
    "mov edx, 0x180",
    "call 4f",
    "mov ebx, eax",
    "lea rsi, [rip + 12f]",
    "mov edx, 6",
    "call 2f",
    "sub rsp, 4096",
    "mov r15, rsp",
    "5: xor eax, eax", // read
    "mov edi, ebx",
    "mov rsi, r15",
    "mov edx, 4096",
    "call 4f",
    "mov edx, eax",
    "mov rsi, r15",
    "test eax, eax",
    "jz 6f",
    "call 2f",
    "jmp 5b",
    "6: lea rsi, [rip + 13f]",
    "mov edx, 6",
    "call 2f",
    "mov rax, [rip + 14f]",
    "mov [r15], rax",
    "7: mov eax, 1", // write
    "mov edi, ebx",
    "mov rsi, r15",
    "mov edx, 8",
    "call 4f",
    "mov eax, 74", // fsync
    "mov edi, ebx",
    "call 4f",
    "mov rsi, r15",
    "mov edx, 8",
    "call 2f",
    // Count with decimal digits.
    "lea rdi, [r15 + 6]",
    "8: inc byte ptr [rdi]",
    "cmp byte ptr [rdi], 0x3a",
    "jne 7b",
    "mov byte ptr [rdi], 0x30",
    "dec rdi",
    "jmp 8b",
    // Writes `edx` bytes at `rsi` to the console.
    "2: mov eax, 1",
    "mov edi, 1",
    "jmp 4f",
    // Makes a system call and ends the program if it fails.
    "4: syscall",
    "test rax, rax",
    "js 9f",
    "ret",
    "9: neg eax",
    "mov edi, eax",
    "mov eax, 60", // exit
    "syscall",
    "11: .asciz \"/records\"",
    "12: .ascii \"found\\n\"",
    "13: .ascii \"begin\\n\"",
    "14: .ascii \"n=00000\\n\"",
);

// The start of a program. Another process, which needs no disk, prints a `~` all the time, and the first
// one goes on with the code after this.
machine_code!(
    tick,
    "mov eax, 57", // fork
    "syscall",
    "test eax, eax",
    "jnz 3f",
    "push 20000000", // 20 ms, after 0 seconds
    "push 0",
    "2: mov eax, 35", // nanosleep
    "mov rdi, rsp",
    "xor esi, esi",
    "syscall",
    "mov eax, 1", // write
    "mov edi, 1",
    "lea rsi, [rip + 4f]",
    "mov edx, 1",
    "syscall",
    "jmp 2b",
    "4: .ascii \"~\"",
    "3:",
);

/// Files in units of 512 bytes with direct I/O. The directory for temporary files can be on a
/// file system without that, so these are next to the results of the build.
fn disk_directory() -> Directory {
    Directory::new_in(Path::new(env!("CARGO_TARGET_TMPDIR")))
}

/// Creates a disk with a file system that contains only this program and `/dev`.
fn root_disk(files: &Directory, init: &[u8]) -> PathBuf {
    let disk = files.0.join("root");
    root_disk::create(files, init, &disk, &[], "32M");
    disk
}

fn boot_disk(files: &Directory, disk: &Path) -> Command {
    boot_disk_with("", files, disk)
}

/// The options of `--disk-with`, with a comma after each.
fn disk_with(options: &str, disk: &Path) -> OsString {
    let mut value = OsString::from(format!("--disk-with={options}file="));
    value.push(disk);
    value
}

fn boot_disk_with(options: &str, files: &Directory, disk: &Path) -> Command {
    let mut command = tivisor(&["run", "--cpus", "2", "--memory-mib", "256"]);
    command.args([
        "--cmdline",
        "console=ttyS0 panic=-1 root=/dev/vda rw init=/init",
    ]);
    let kernel = files.file("kernel", &kernel());
    command.arg("--kernel").arg(kernel);
    command.arg(disk_with(options, disk));
    command
}

/// Linux starts from a disk and turns the power off. The order of the disks is the one of the command
/// line, whichever arguments add them. The first one has the most threads.
#[test]
fn linux_boots_from_its_root_disk() {
    let files = disk_directory();
    let disk = root_disk(&files, linux_init());
    let other = files.file("other", &[b'x'; 5 * 512]);
    let third = files.file("third,discard = x", &[b'x'; 6 * 512]);
    let last = files.file("last", &[b'x'; 7 * 512]);
    let mut command = boot_disk_with("io-threads=64,", &files, &disk);
    command.arg("--read-only-disk").arg(&other);
    command.arg(disk_with("read-only,io-threads=9,", &third));
    command.arg("--disk").arg(&last);
    let (code, output, errors) = Process::start(&mut command).finish();
    assert_eq!((code, &*errors), (Some(0), ""), "{output}");
    assert!(program_output(&output).contains("init: hello."), "{output}");
    assert!(
        output.contains("[vda] 65536 512-byte logical blocks"),
        "{output}"
    );
    for line in ["[vdb] 5", "[vdc] 6", "[vdd] 7"] {
        let line = format!("{line} 512-byte logical blocks");
        assert!(output.contains(&line), "{line}: {output}");
    }
    assert_eq!(fs::read(&other).unwrap(), [b'x'; 5 * 512]);
}

/// The process is killed while Linux writes. Everything that Linux has flushed is there at the
/// next start. This says nothing about a power failure of the host.
#[test]
fn flushed_records_survive_the_end_of_the_process() {
    let files = disk_directory();
    let disk = root_disk(&files, record_init());
    let mut expected = 0;
    for turn in 0..3 {
        let mut process = Process::start(boot_disk(&files, &disk).stderr(Stdio::inherit()));
        let (sender, lines) = mpsc::channel();
        let output = process.0.stdout.take().unwrap();
        let reader = thread::spawn(move || {
            for line in BufReader::new(output).split(b'\n') {
                let line = String::from_utf8_lossy(&line.unwrap())
                    .trim_end()
                    .to_owned();
                let _ = sender.send(line);
            }
        });
        let next = || {
            let line = lines.recv_timeout(TIMEOUT).expect("the VM prints more");
            println!("{line}");
            line
        };
        while !next().ends_with("found") {}
        let mut found = 0;
        loop {
            let line = next();
            if line == "begin" {
                break;
            }
            // The kernel can print between the records.
            found += usize::from(line.starts_with("n="));
        }
        assert!(found >= expected, "{found} of {expected}");
        assert_eq!(found == 0, turn == 0);
        let mut new = 0;
        while new < 50 {
            new += usize::from(next().starts_with("n="));
        }
        process.0.kill().unwrap();
        process.wait();
        join(reader);
        // Everything that was printed until the end, and not only until the signal.
        new += lines
            .try_iter()
            .filter(|l| l.len() == 7 && l.starts_with("n="))
            .count();
        expected = found + new;
    }
}

// A program for Linux that gives back the free space of its file system, and tells whether that was
// possible.
machine_code!(
    trim_init,
    "mov eax, 2", // open
    "lea rdi, [rip + 11f]",
    "xor esi, esi",
    "syscall",
    "mov edi, eax",
    "push 0",  // the smallest extent
    "push -1", // the length
    "push 0",  // the start
    "mov rdx, rsp",
    "mov esi, 0xc0185879", // FITRIM
    "mov eax, 16",         // ioctl
    "syscall",
    "lea rsi, [rip + 12f]",
    "test rax, rax",
    "jz 2f",
    "lea rsi, [rip + 13f]",
    "cmp rax, -95", // EOPNOTSUPP
    "je 2f",
    "lea rsi, [rip + 14f]",
    "2: mov eax, 1", // write
    "mov edi, 1",
    "mov edx, 8",
    "syscall",
    "mov eax, 162", // sync
    "syscall",
    "mov eax, 169", // reboot
    "mov edi, 0xfee1dead",
    "mov esi, 672274793",
    "mov edx, 0x4321fedc", // off
    "syscall",
    "11: .asciz \"/\"",
    "12: .ascii \"trimmed\\n\"",
    "13: .ascii \"refused\\n\"",
    "14: .ascii \"failure\\n\"",
);

/// The host gets space back from Linux only if the user has asked for it.
#[test]
fn a_guest_gives_back_space_only_if_this_is_allowed() {
    let files = disk_directory();
    let disk = root_disk(&files, trim_init());
    let used = || fs::metadata(&disk).unwrap().blocks() * 512;
    // Also where the file has a hole.
    let content = fs::read(&disk).unwrap();
    fs::write(&disk, &content).unwrap();
    let full = used();
    assert!(full >= content.len() as u64, "{full}");
    for (options, expected) in [
        ("", "refused"),
        ("discard,", "trimmed"),
        // The file system is still good.
        ("", "refused"),
    ] {
        let before = used();
        let mut command = boot_disk_with(options, &files, &disk);
        let (code, output, errors) = Process::start(&mut command).finish();
        assert_eq!((code, &*errors), (Some(0), ""), "{output}");
        assert!(output.contains(expected), "{output}");
        println!("{options:?}: {before} bytes before, {} after", used());
        if expected == "trimmed" {
            let used = used();
            assert!(
                used < full / 2,
                "{used} of {full} bytes: does the file system support holes in files?"
            );
        } else {
            // The blocks in which the host stores the places of the content count too, and the host
            // can release one at any time. The guest would give back much more.
            assert!(used() + (64 << 10) >= before, "{} of {before}", used());
        }
    }
    assert_eq!(fs::metadata(&disk).unwrap().len(), content.len() as u64);
}

/// A directory on a file system that a test may fill. `scripts/test-on-kernel.sh` creates one for
/// this test only. Nobody else may use it, because all others get errors too.
const SMALL_DIRECTORY: &str = "TIVISOR_SMALL_DIRECTORY";
/// The largest file system that a test fills, in case of a mistake.
const SMALL: u64 = 64 << 20;

/// Takes the space that is left.
fn fill(path: &Path) {
    let mut file = fs::File::create(path).unwrap();
    let error = loop {
        if let Err(e) = file.write_all(&[1; 4096]) {
            break e;
        }
        assert!(file.metadata().unwrap().len() <= SMALL, "it is not small");
    };
    assert_eq!(error.raw_os_error(), Some(libc::ENOSPC));
}

#[test]
fn linux_does_not_notice_that_the_host_had_no_space() {
    let Some(small) = std::env::var_os(SMALL_DIRECTORY) else {
        println!("NOT TESTED, {SMALL_DIRECTORY} is not set, see scripts/test-on-kernel.sh");
        return;
    };
    let small = Directory::new_in(Path::new(&small));
    check_failing_disk(&small, true);
}

/// The same with errors that do not come from the host, which can also be others.
#[test]
fn linux_does_not_notice_that_the_host_could_not_write() {
    check_failing_disk(&disk_directory(), false);
}

/// Linux writes until the host cannot do that any more. It does not get an error, and nothing is
/// lost, whether the VM continues or ends. The disk is in the given directory, whose file system is
/// small if the test should fill it.
///
/// Another program of the guest prints all the time and uses no disk. So the guest is only silent while its
/// vCPUs stand, and not because it waits for the disk.
fn check_failing_disk(directory: &Directory, is_small: bool) {
    let ballast = directory.0.join("ballast");
    let files = &disk_directory();
    let disk = directory.0.join("root");
    // A small journal, so that the disk itself fits.
    root_disk::create(
        files,
        &[tick(), record_init()].concat(),
        &disk,
        &["-b", "1024", "-J", "size=1"],
        "16M",
    );
    let sockets = Directory::for_sockets();
    let socket = sockets.0.join("api");
    let client = |arguments: &[&str]| {
        let output = tivisor(arguments)
            .arg("--api")
            .arg(&socket)
            .output()
            .unwrap();
        let [text, errors] = [output.stdout, output.stderr].map(|t| String::from_utf8(t).unwrap());
        println!("{arguments:?}: {:?}\n{text}{errors}", output.status);
        (output.status.code(), text, errors)
    };
    let mut expected = 0;
    // The error of the writes, how the run ends, and with which exit code.
    for (error, end, code) in [
        (libc::ENOSPC, "terminate", 0),
        (libc::EDQUOT, "terminate", 5),
        (libc::EIO, "signal", 143),
        (libc::ENOSPC, "terminate", 0),
    ] {
        let mut command = boot_disk(files, &disk);
        command
            .args(["--write-errors", "pause", "--api"])
            .arg(&socket);
        let writes = (!is_small).then(|| Writes::of(&mut command));
        let mut process = Process::start(&mut command);
        if let Some(writes) = &writes {
            writes.watch();
        }
        let mut output = process.0.stdout.take().unwrap();
        let printed = Arc::new(Mutex::new(Vec::new()));
        let all = Arc::clone(&printed);
        let reader = thread::spawn(move || {
            let mut part = [0; 4096];
            loop {
                match output.read(&mut part).unwrap() {
                    0 => break,
                    count => all.lock().unwrap().extend_from_slice(&part[..count]),
                }
            }
        });
        let all_text = || String::from_utf8_lossy(&printed.lock().unwrap()).into_owned();
        let ticks = || all_text().matches('~').count();
        let text = || all_text().replace('~', "");
        // The kernel can print a message in the middle of a line of the program.
        let records = || {
            let output = program_output(&text());
            let (found, new) = output.split_once("begin\r\n")?;
            let count = |text: &str| {
                let is_record = |l: &&str| l.len() == 7 && l.starts_with("n=");
                text.lines().filter(is_record).count()
            };
            Some((count(found), count(new)))
        };
        let start = Instant::now();
        while records().is_none_or(|(_, new)| new < 20) {
            if reader.is_finished() {
                let errors = process.0.stderr.take().map(read).map(join).unwrap();
                panic!("the process has ended: {}", messages(&errors));
            }
            assert!(
                start.elapsed() < TIMEOUT,
                "the guest does not write: {}",
                text()
            );
            thread::sleep(Duration::from_millis(1));
        }
        // What the guest saw as written in the last run is there.
        let (found, _) = records().unwrap();
        assert!(found >= expected, "{found} of {expected}");
        wait_until("the other program prints", || ticks() > 0);

        match &writes {
            Some(writes) => writes.fail(error),
            None => fill(&ballast),
        }
        let is_paused = || {
            let (_, status, _) = client(&["status", "--json"]);
            status.contains(r#""state":"paused","pause_reasons":["disk_error"]"#)
        };
        wait_until("the disk pauses the VM", is_paused);
        // What it has printed before can still be on its way.
        let prints_nothing = (0..10).any(|_| {
            let before = all_text().len();
            thread::sleep(Duration::from_millis(500));
            all_text().len() == before
        });
        assert!(prints_nothing, "the guest runs");
        // On a busy host, a guest that runs can also be silent for a moment.
        let before = all_text().len();
        thread::sleep(Duration::from_secs(1));
        assert_eq!(all_text().len(), before, "the guest runs");
        let (retried, _, errors) = client(&["resume", "--retry-disks"]);
        assert_eq!(retried, Some(3), "{errors}");
        assert!(
            errors.contains("could again not write to a disk"),
            "{errors}"
        );
        assert!(is_paused());
        let (plain, _, errors) = client(&["resume"]);
        assert_eq!(plain, Some(1));
        assert!(errors.contains("tivisor resume --retry-disks"), "{errors}");

        match &writes {
            Some(writes) => writes.work(),
            None => fs::remove_file(&ballast).unwrap(),
        }
        // It does not continue by itself.
        assert!(is_paused());
        if code == 0 {
            let (_, new) = records().unwrap();
            let before = ticks();
            let resumed = client(&["resume", "--retry-disks"]);
            assert_eq!(resumed, (Some(0), String::new(), String::new()));
            wait_until("the guest writes again", || {
                records().unwrap().1 >= new + 50
            });
            wait_until("the other program prints again", || ticks() > before);
        }
        match end {
            "terminate" => assert_eq!(client(&["terminate"]).0, Some(0)),
            _ => process.signal(libc::SIGTERM),
        }
        let mut errors = String::new();
        let mut stderr = process.0.stderr.take().unwrap();
        stderr.read_to_string(&mut errors).unwrap();
        assert_eq!(process.wait().code(), Some(code), "{errors}");
        join(reader);
        let is_warned =
            errors.contains("data can be lost: the host could not write to the disk in PCI slot");
        assert_eq!(is_warned, code != 0, "{errors}");
        assert!(
            errors.contains("the VM is paused, and its guest notices nothing"),
            "{errors}"
        );
        let (found, new) = records().unwrap();
        expected = found + new;
        let output = text();
        for problem in ["I/O error", "EXT4-fs error", "Kernel panic"] {
            assert!(!output.contains(problem), "{output}");
        }
    }
}

#[test]
fn an_unusable_disk_is_explained() {
    let files = disk_directory();
    let kernel = files.file("kernel", &bzimage(wait()));
    let good = files.file("good", &[0; 4096]);
    let odd = files.file("odd", &[0; 513]);
    let empty = files.file("empty", b"");
    let missing = files.0.join("missing");
    let fails = |disks: &[(&str, &Path)], expected: &str| {
        let mut command = run(&kernel, 1);
        for (name, path) in disks {
            command.arg(name).arg(path);
        }
        let (code, _, errors) = Process::start(&mut command).finish();
        assert_eq!(code, Some(1), "{errors}");
        assert!(errors.starts_with("error: cannot start the VM: cannot use the disk"));
        assert!(errors.contains(expected), "{errors}");
    };
    fails(&[("--disk", &missing)], "No such file");
    fails(
        &[("--disk", &files.0)],
        "neither a regular file nor a block device",
    );
    fails(&[("--disk", &odd)], "513 bytes is not a multiple");
    fails(&[("--disk", &empty)], "it is empty");
    fails(
        &[("--disk", &good), ("--disk", &good)],
        "somebody else uses it",
    );
    fails(
        &[("--disk", &good), ("--read-only-disk", &good)],
        "somebody else can write",
    );

    // Another process has the disk until it ends. Several can read it.
    let start = |name: &str| {
        let mut process = Process::start(run(&kernel, 1).arg(name).arg(&good));
        let mut line = String::new();
        let mut output = BufReader::new(process.0.stdout.take().unwrap());
        output.read_line(&mut line).unwrap();
        assert_eq!(line, "ready\n");
        process
    };
    let mut writer = start("--disk");
    fails(&[("--read-only-disk", &good)], "somebody else can write");
    writer.0.kill().unwrap();
    writer.wait();
    let _readers = [start("--read-only-disk"), start("--read-only-disk")];
    fails(&[("--disk", &good)], "somebody else uses it");
}

#[test]
fn each_disk_has_the_threads_that_the_user_wants() {
    let files = disk_directory();
    let kernel = files.file("kernel", &bzimage(wait()));
    let disks: Vec<_> = (0..5)
        .map(|i| files.file(&format!("disk{i}"), &[0; 4096]))
        .collect();
    let mut command = run(&kernel, 1);
    command.arg("--disk").arg(&disks[0]);
    command.arg("--read-only-disk").arg(&disks[1]);
    let mut process = Process::start(&mut command);
    let output = wait_until_ready(&mut process, 1);
    assert_eq!(threads(&process, "disk").len(), 16);
    process.0.kill().unwrap();
    process.wait();
    join(output);

    // As many as a VM can have.
    let mut command = run(&kernel, 1);
    for (disk, options) in disks.iter().zip([
        "io-threads=64,",
        "read-only,io-threads=64,",
        "discard,io-threads=64,",
        "io-threads=56,",
        "",
    ]) {
        command.arg(disk_with(options, disk));
    }
    let mut process = Process::start(&mut command);
    let output = wait_until_ready(&mut process, 1);
    assert_eq!(threads(&process, "disk").len(), 256);
    // The guest cannot turn its power off, so this ends all of them after 30 seconds.
    process.signal(libc::SIGTERM);
    thread::sleep(Duration::from_millis(1500));
    process.signal(libc::SIGTERM);
    let (code, _, errors) = process.finish();
    assert_eq!(code, Some(143), "{errors}");
    join(output);

    // One more is a mistake in the arguments.
    let mut command = run(&kernel, 1);
    for disk in &disks[..4] {
        command.arg(disk_with("io-threads=64,", disk));
    }
    let (code, _, errors) = Process::start(command.arg("--disk").arg(&disks[4])).finish();
    assert_eq!(code, Some(2), "{errors}");
    assert!(errors.contains("have 264 threads for I/O"), "{errors}");
}

/// As with the threads of the vCPUs, there are not enough addresses for the stacks.
#[test]
fn a_disk_without_its_threads_is_an_ordinary_error() {
    let files = disk_directory();
    let kernel = files.file("kernel", &bzimage(wait()));
    let disk = files.file("disk", &[0; 4096]);
    let mut command = run(&kernel, 1);
    command.arg(disk_with("io-threads=64,", &disk));
    command.env("RUST_MIN_STACK", (1 << 30).to_string());
    command.env("MALLOC_ARENA_MAX", "1");
    limit(&mut command, libc::RLIMIT_AS, (32 << 30) + (512 << 20));
    let (code, output, errors) = Process::start(&mut command).finish();
    assert_eq!((code, &*output), (Some(1), ""), "{errors}");
    assert!(
        // Not the threads that come later, for which there are not enough addresses either.
        errors.starts_with(
            "error: cannot start the VM: cannot add a device: cannot create the thread `disk`: \
         Resource temporarily unavailable"
        ),
        "{errors}"
    );
    assert!(!errors.contains("panicked"), "{errors}");
}

/// The limit in `run.rs`.
const POWER_OFF_TIMEOUT: Duration = Duration::from_secs(30);

/// A VM with a disk that the guest can write to.
fn run_with_disk(files: &Directory, code: &[u8]) -> Process {
    run_kernel_with_disk(files, &bzimage(code))
}

fn run_kernel_with_disk(files: &Directory, kernel: &[u8]) -> Process {
    let kernel = files.file("kernel", kernel);
    let disk = files.file("disk", &[0; 4096]);
    Process::start(run(&kernel, 1).arg("--disk").arg(disk))
}

fn waits(signal: &str) -> String {
    format!(
        "{signal}: waiting up to 30 seconds for the guest to turn its power off; a second signal \
         ends the VM at once, but if it is the same one, only after 1 second\n"
    )
}

/// The guest decides when it ends, also if it can react only after the signal.
#[test]
fn a_guest_with_a_disk_can_turn_its_power_off_after_a_signal() {
    let files = disk_directory();
    for (signal, _, end) in SIGNALS {
        for code in [react(), react_late()] {
            let mut process = run_with_disk(&files, code);
            let output = wait_until_ready(&mut process, 1);
            process.signal(signal);
            let (code, _, errors) = process.finish();
            let name = end.split(' ').next().unwrap();
            assert_eq!((code, errors), (Some(0), waits(name)));
            assert_eq!(join(output), b"", "the button was pressed too early");
        }
    }
}

/// The button is pressed once, however long the guest takes.
#[test]
fn a_guest_that_does_not_react_to_a_signal_is_ended() {
    let files = disk_directory();
    let mut process = run_with_disk(&files, ignore());
    let output = wait_until_ready(&mut process, 1);
    let start = Instant::now();
    process.signal(libc::SIGTERM);
    let (code, _, errors) = process.finish();
    assert!(start.elapsed() >= POWER_OFF_TIMEOUT);
    let expected = waits("SIGTERM")
        + "warning: the guest did not turn its power off within 30 seconds\n\
           SIGTERM ended the VM\n";
    assert_eq!((code, errors), (Some(143), expected));
    assert_eq!(join(output), b"pressed\n");
}

/// A VM with a disk that the guest can write to, and with this time for the guest after a signal.
fn run_with_time(files: &Directory, kernel: &[u8], seconds: u32) -> Process {
    let kernel = files.file("kernel", kernel);
    let disk = files.file("disk", &[0; 4096]);
    let mut command = run(&kernel, 1);
    command.arg(format!("--shutdown-timeout={seconds}"));
    Process::start(command.arg("--disk").arg(disk))
}

fn waits_for_time(seconds: u32) -> String {
    waits("SIGTERM").replace(" 30 seconds", &format!(" {seconds} seconds"))
}

#[test]
fn a_guest_can_get_more_time_after_a_signal() {
    let files = disk_directory();
    let mut process = run_with_time(&files, &bzimage(react_after_36_seconds()), 3600);
    let output = wait_until_ready(&mut process, 1);
    let start = Instant::now();
    process.signal(libc::SIGTERM);
    let (code, _, errors) = process.finish();
    let took = start.elapsed();
    assert_eq!((code, errors), (Some(0), waits_for_time(3600)));
    assert!(took > POWER_OFF_TIMEOUT, "{took:?}");
    join(output);
}

/// Nor does a restart of the guest give it more.
#[test]
fn a_guest_can_get_less_time_after_a_signal() {
    let files = disk_directory();
    for kernel in [bzimage(ignore()), restart_on_button()] {
        let mut process = run_with_time(&files, &kernel, 3);
        let output = wait_until_ready(&mut process, 1);
        let start = Instant::now();
        process.signal(libc::SIGTERM);
        let (code, _, errors) = process.finish();
        let took = start.elapsed();
        assert_eq!(code, Some(143), "{errors}");
        assert!(errors.starts_with(&waits_for_time(3)), "{errors}");
        let warning = "warning: the guest did not turn its power off within 3 seconds\n";
        assert!(errors.contains(warning), "{errors}");
        assert!(took >= Duration::from_secs(3), "{took:?}");
        assert!(took < POWER_OFF_TIMEOUT, "{took:?}");
        join(output);
    }
}

#[test]
fn a_second_signal_does_not_wait_for_the_guest() {
    let files = disk_directory();
    let mut process = run_with_disk(&files, ignore());
    let mut output = BufReader::new(process.0.stdout.take().unwrap());
    let (sender, lines) = mpsc::channel();
    let reading = thread::spawn(move || {
        for _ in 0..2 {
            let mut line = String::new();
            output.read_line(&mut line).unwrap();
            let _ = sender.send(line);
        }
    });
    let next = || lines.recv_timeout(TIMEOUT).expect("the guest prints");
    assert_eq!(next(), "ready\n");
    process.signal(libc::SIGINT);
    // The first signal has had its effect.
    assert_eq!(next(), "pressed\n");
    process.signal(libc::SIGTERM);
    let (code, _, errors) = process.finish();
    join(reading);
    let expected = waits("SIGINT") + "SIGINT ended the VM, without waiting for the guest\n";
    assert_eq!((code, errors), (Some(130), expected));
}

/// `timeout`, for example, sends the same signal twice.
#[test]
fn a_repeated_signal_is_not_a_second_one() {
    let files = disk_directory();
    // The end after a second signal, or the power off of the guest.
    let end_after = |delay: Duration, other: bool| {
        let mut process = run_with_disk(&files, react_slowly());
        let mut output = BufReader::new(process.0.stdout.take().unwrap());
        let (sender, lines) = mpsc::channel();
        let reading = thread::spawn(move || {
            for line in output.by_ref().lines().map_while(Result::ok) {
                let _ = sender.send(line);
            }
        });
        let next = || lines.recv_timeout(TIMEOUT).expect("the guest prints");
        assert_eq!(next(), "ready");
        process.signal(libc::SIGTERM);
        // The first signal has had its effect.
        assert_eq!(next(), "pressed");
        thread::sleep(delay);
        process.signal(if other { libc::SIGINT } else { libc::SIGTERM });
        let (code, _, errors) = process.finish();
        join(reading);
        assert!(errors.starts_with(&waits("SIGTERM")), "{errors}");
        code
    };
    // On a busy host, the signal can come too late, or the guest can be faster than it.
    let one_of = |code, delay, other| (0..20).any(|_| end_after(delay, other) == Some(code));
    assert!(one_of(0, Duration::ZERO, false), "the guest had no time");
    assert!(one_of(143, Duration::ZERO, true));
    assert!(one_of(143, Duration::from_secs(1), false));
}

/// The length of the output of `react_and_print` after the first two lines.
const PRINTED: usize = 0x6000;

/// Sends a signal to a guest with a disk, which then prints and turns its power off, and waits
/// for that. On a busy host, the guest can need more time than it gets to print. Then another one
/// starts. But each has to see the button, for which it only needs to run for a moment.
fn power_off_after_printing(files: &Directory) -> (Process, ChildStdout) {
    for attempt in 1..=20 {
        let mut process = run_with_disk(files, react_and_print());
        let mut output = process.0.stdout.take().unwrap();
        // SAFETY: the call has no memory operand.
        let room = unsafe { libc::fcntl(output.as_raw_fd(), libc::F_SETPIPE_SZ, 4096) };
        assert_eq!(room, 4096);
        let mut ready = [0; 6];
        output.read_exact(&mut ready).unwrap();
        let start = Instant::now();
        process.signal(libc::SIGTERM);
        // If the button is not pressed, the process ends this after its timeout.
        let mut pressed = String::new();
        output
            .by_ref()
            .take(8)
            .read_to_string(&mut pressed)
            .unwrap();
        assert_eq!(
            pressed, "pressed\n",
            "attempt {attempt}: the guest saw no button"
        );
        wait_for_vcpus(&process, 0);
        let took = start.elapsed();
        if took < POWER_OFF_TIMEOUT {
            return (process, output);
        }
        stuck::print_always(&format!(
            "attempt {attempt}: the guest saw the button, but the VM ended only after {took:?}; \
             trying again"
        ));
    }
    panic!("the guest never turns its power off in time");
}

/// Without a signal, this takes 10 seconds.
#[test]
fn an_output_that_nobody_reads_does_not_delay_the_end_after_a_signal() {
    let files = disk_directory();
    // On a busy host, everything can take longer.
    let is_fast = (0..10).any(|_| {
        let (process, _output) = power_off_after_printing(&files);
        let start = Instant::now();
        let (code, _, errors) = process.finish();
        let took = start.elapsed();
        assert_eq!(code, Some(0), "{errors}");
        assert!(errors.contains("bytes of the output of the guest were lost"));
        took < Duration::from_secs(8)
    });
    assert!(is_fast, "the process waits for the reader");
}

#[test]
fn a_slow_reader_gets_the_output_after_a_signal() {
    let files = disk_directory();
    // On a busy host, the reader can seem to be stuck.
    let gets_all = (0..20).any(|_| {
        let (process, mut output) = power_off_after_printing(&files);
        let reader = thread::spawn(move || {
            let mut len = 0;
            let mut page = [0; 4096];
            loop {
                match output.read(&mut page).unwrap() {
                    0 => return len,
                    n => len += n,
                }
                // All of it takes longer than the process waits for a reader that is stuck.
                thread::sleep(Duration::from_millis(400));
            }
        });
        let (code, _, errors) = process.finish();
        assert_eq!(code, Some(0), "{errors}");
        let len = join(reader);
        assert_eq!(
            len < PRINTED,
            errors.contains("were lost"),
            "{len} {errors}"
        );
        len == PRINTED
    });
    assert!(gets_all, "the process does not wait for a slow reader");
}

// Then it prints and waits forever.
long_request!(
    read_much,
    "lea rsi, [rip + 5f]",
    "mov ecx, 6",
    "mov edx, 0x3f8",
    "rep outsb",
    "4: hlt",
    "jmp 4b",
    "5: .ascii \"ready\\n\"",
);

// Then it enables the power button, prints, and turns the power off when the button is pressed.
long_request!(
    read_much_and_react,
    "mov edx, 0x602",
    "mov eax, 0x100",
    "out dx, ax",
    "lea rsi, [rip + 5f]",
    "mov ecx, 6",
    "mov edx, 0x3f8",
    "rep outsb",
    "3: pause",
    "mov edx, 0x600",
    "in ax, dx",
    "test ax, 0x100",
    "jz 3b",
    "mov edx, 0x605",
    "mov al, 0x20",
    "out dx, al",
    "4: hlt",
    "jmp 4b",
    "5: .ascii \"ready\\n\"",
);

/// The guest cannot delay the end with a large request either. Nothing depends on what the
/// request does, so it only reads, and the disk needs no space on the host.
#[test]
fn a_large_request_does_not_delay_the_end() {
    // See docs/running.md. With a disk for writing, there is time for the guest too.
    let without_guest = Duration::from_secs(44);
    let with_guest = Duration::from_secs(74);
    let both = [libc::SIGINT, libc::SIGTERM];
    let at_once = "SIGINT ended the VM, without waiting for the guest\n";
    for (code, option, signals, limit, expected) in [
        (
            read_much(),
            "--read-only-disk",
            &both[1..],
            without_guest,
            (143, "SIGTERM ended the VM\n".into()),
        ),
        (
            read_much_and_react(),
            "--disk",
            &both[1..],
            with_guest,
            (0, waits("SIGTERM")),
        ),
        // The second signal comes before the guest has done anything.
        (
            read_much(),
            "--disk",
            &both[..],
            without_guest,
            (130, waits("SIGINT") + at_once),
        ),
    ] {
        println!("{option}, {signals:?}");
        let files = disk_directory();
        let kernel = files.file("kernel", &bzimage(code));
        let disk = files.file("disk", b"");
        let file = fs::OpenOptions::new().write(true).open(&disk).unwrap();
        // A hole, which the host reads as zeros.
        file.set_len(8 << 30).unwrap();
        // On a busy host, the request can be nearly complete before the signal.
        let was_in_progress = (0..20).any(|_| {
            let mut process = Process::start(run(&kernel, 1).arg(option).arg(&disk));
            let output = wait_until_ready(&mut process, 1);
            // Without the request, the threads do nothing. The whole one takes much longer.
            // Any of the threads can get it.
            let disk = threads(&process, "disk");
            let states = || disk.iter().map(Task::state_and_time);
            wait_until("the request", || states().map(|s| s.1).sum::<u64>() >= 2);
            let start = Instant::now();
            let was_in_progress = states().any(|(state, _)| state != 'S');
            signals.iter().for_each(|&signal| process.signal(signal));
            let (code, _, errors) = process.finish();
            let took = start.elapsed();
            assert_eq!((code.unwrap(), errors), expected);
            assert!(took < limit, "{took:?}");
            join(output);
            println!("ended after {took:?}, during the request: {was_in_progress}");
            was_in_progress
        });
        assert!(was_in_progress);
    }
}

/// The guest cannot delay the end with restarts. This takes 30 seconds.
#[test]
fn a_guest_that_always_restarts_after_a_signal_is_ended() {
    let files = disk_directory();
    let mut process = run_kernel_with_disk(&files, &restart_on_button());
    let output = wait_until_ready(&mut process, 1);
    process.signal(libc::SIGTERM);
    let (code, _, errors) = process.finish();
    assert_eq!(code, Some(143), "{errors}");
    let warning = "warning: the guest did not turn its power off within 30 seconds\n";
    assert!(errors.contains(warning), "{errors}");
    join(output);
}

/// A guest that cannot write to a disk has nothing to lose.
#[test]
fn a_guest_without_a_writable_disk_is_not_asked() {
    let files = disk_directory();
    let kernel = files.file("kernel", &bzimage(ignore()));
    let disk = files.file("disk", &[0; 4096]);
    for more in [&[][..], &["--shutdown-timeout=86400"]] {
        let mut command = run(&kernel, 1);
        command.arg("--read-only-disk").arg(&disk).args(more);
        let mut process = Process::start(&mut command);
        let output = wait_until_ready(&mut process, 1);
        process.signal(libc::SIGTERM);
        let (code, _, errors) = process.finish();
        assert_eq!((code, &*errors), (Some(143), "SIGTERM ended the VM\n"));
        assert_eq!(join(output), b"");
    }
}

/// Without Landlock, the list of system calls still protects the files. But it cannot tell which
/// file is removed.
#[test]
fn a_host_without_landlock_only_causes_a_warning() {
    let files = Directory::for_sockets();
    let kernel = files.file("kernel", &bzimage(power_off()));
    let socket = files.0.join("api");
    let call = libc::SYS_landlock_create_ruleset;
    for with_api in [false, true] {
        let mut command = run(&kernel, 1);
        if with_api {
            command.arg("--api").arg(&socket);
        }
        refuse(&mut command, call, None);
        let (code, _, errors) = Process::start(&mut command).finish();
        assert_eq!(code, Some(0), "{errors}");
        assert_eq!(errors.lines().count(), 1, "{errors}");
        let begin = "warning: this host does not support Landlock (Function not implemented";
        assert!(errors.starts_with(begin), "{errors}");
        assert_eq!(errors.contains("stays there"), with_api, "{errors}");
        assert_eq!(socket.exists(), with_api);
    }
    // The process still has all its possibilities if it fails before the VM exists.
    fs::remove_file(&socket).unwrap();
    let mut command = run(&files.0.join("absent"), 1);
    command.arg("--api").arg(&socket);
    refuse(&mut command, call, None);
    let (code, _, errors) = Process::start(&mut command).finish();
    assert_eq!(code, Some(1), "{errors}");
    assert!(errors.contains("absent"), "{errors}");
    assert!(!socket.exists());

    let mut command = tivisor(&["check"]);
    refuse(&mut command, call, None);
    let (code, output, errors) = Process::start(&mut command).finish();
    assert_eq!((code, &*errors), (Some(0), ""), "{output}");
    let line = output.lines().find(|line| line.contains("Landlock"));
    let line = line.unwrap();
    assert!(line.starts_with("absent "), "{line}");
    assert!(line.contains("Function not implemented"), "{line}");
}

/// Then nothing would limit which files the process opens and replaces while the guest runs.
#[test]
fn an_ownership_record_needs_landlock() {
    let files = Directory::for_sockets();
    let kernel = files.file("kernel", &bzimage(power_off()));
    let (socket, record) = (files.0.join("api"), files.0.join("record"));
    let output = tivisor(&["ownership", "create"])
        .arg(&record)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let before = fs::read(record.join("record")).unwrap();
    let start = |arguments: &[&str]| {
        let mut command = run(&kernel, 1);
        command.arg("--api").arg(&socket).args(arguments);
        command.arg("--ownership").arg(&record);
        command.arg("--ownership-claim=unknown");
        refuse(&mut command, libc::SYS_landlock_create_ruleset, None);
        Process::start(&mut command).finish()
    };
    let (code, output, errors) = start(&[]);
    assert_eq!((code, &*output), (Some(1), ""), "{errors}");
    assert!(errors.contains("needs Landlock"), "{errors}");
    assert!(errors.contains("Function not implemented"), "{errors}");
    let hint =
        "With --isolation off, the VM starts, but then nothing protects the files of the host";
    assert!(errors.contains(hint), "{errors}");
    assert!(!socket.exists());
    assert_eq!(fs::read(record.join("record")).unwrap(), before);

    let (code, _, errors) = start(&["--isolation=off"]);
    assert_eq!(code, Some(0), "{errors}");
    assert_ne!(fs::read(record.join("record")).unwrap(), before);
}

/// Only a host that does not support Landlock at all is a reason to go on without it.
#[test]
fn a_failure_of_landlock_is_an_error() {
    let files = Directory::for_sockets();
    let kernel = files.file("kernel", &bzimage(power_off()));
    let socket = files.0.join("api");
    for (call, message) in [
        (libc::SYS_landlock_create_ruleset, "prepare the restriction"),
        (libc::SYS_landlock_add_rule, "find the directory"),
        (libc::SYS_landlock_restrict_self, "restrict the files"),
    ] {
        let mut command = run(&kernel, 1);
        command.arg("--api").arg(&socket);
        // With another value, the first one asks for the version.
        let flags = (call == libc::SYS_landlock_create_ruleset).then_some(0);
        refuse(&mut command, call, flags);
        let (code, output, errors) = Process::start(&mut command).finish();
        assert_eq!((code, &*output), (Some(1), ""), "{errors}");
        assert!(errors.contains(message), "{errors}");
        assert!(!socket.exists());
    }
}

#[test]
fn a_host_without_seccomp_is_an_error() {
    let files = Directory::for_sockets();
    let kernel = files.file("kernel", &bzimage(power_off()));
    let socket = files.0.join("api");
    let call = libc::SYS_seccomp;
    let mut command = run(&kernel, 1);
    command.arg("--api").arg(&socket);
    refuse(&mut command, call, None);
    let (code, output, errors) = Process::start(&mut command).finish();
    assert_eq!((code, &*output), (Some(1), ""), "{errors}");
    assert!(errors.contains("(seccomp): Function not"), "{errors}");
    assert!(!socket.exists());

    let mut command = tivisor(&["check"]);
    refuse(&mut command, call, None);
    let (code, output, errors) = Process::start(&mut command).finish();
    assert_eq!(code, Some(1), "{output}");
    assert!(errors.starts_with("error: "), "{errors}");
    let line = output.lines().find(|line| line.contains("seccomp filters"));
    assert!(line.unwrap().starts_with("MISSING "), "{output}");
}

#[test]
fn the_user_is_warned_without_the_isolation() {
    let files = Directory::new();
    let kernel = files.file("kernel", &bzimage(power_off()));
    for (argument, is_warned) in [("--isolation=on", false), ("--isolation=off", true)] {
        let mut command = run(&kernel, 1);
        let (code, _, errors) = Process::start(command.arg(argument)).finish();
        assert_eq!(code, Some(0), "{errors}");
        let is_warning = errors.starts_with("warning: --isolation off: ");
        assert_eq!(is_warning, is_warned, "{errors}");
        assert_eq!(errors.lines().count(), is_warned.into(), "{errors}");
    }
}

const FIRMWARE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../.tmp/firmware/OVMF.fd");

fn run_firmware(image: impl AsRef<OsStr>) -> Command {
    let is_built = Path::new(FIRMWARE).exists();
    assert!(is_built, "Run scripts/build-firmware.sh first.");
    let mut command = tivisor(&["run", "--cpus=2", "--memory-mib=512"]);
    command.arg("--firmware").arg(image);
    command
}

/// What `scripts/build-firmware.sh` writes about this image.
fn firmware_info(kind: &str, image: &[u8]) -> String {
    let hash = tivisor_common::sha256::sha256(image);
    let hash: String = hash.iter().map(|b| format!("{b:02x}")).collect();
    let source = "0".repeat(40);
    format!("tivisor-firmware-info 1\nkind {kind}\nedk2 {source}\noptions -D A\nsha256 {hash}\n")
}

/// These images are too small, which is found later.
#[test]
fn the_kind_of_the_firmware_is_checked() {
    let files = disk_directory();
    let disk = files.file("disk", &[0; 4096]);
    let content = b"an image";
    let image = files.file("image", content);
    let wrong = firmware_info("variables", content);
    let other = firmware_info("plain", b"another image");
    let start = |change: &dyn Fn(&mut Command)| {
        let mut command = tivisor(&["run", "--cpus=1", "--memory-mib=256"]);
        command.arg("--disk").arg(&disk);
        change(&mut command);
        let (code, _, errors) = Process::start(&mut command).finish();
        assert_eq!(code, Some(1), "{errors}");
        errors
    };
    let with_path = |command: &mut Command| {
        command.arg("--firmware").arg(&image);
    };
    let is_too_small = |errors: &str| errors.contains("8 bytes");
    let is_refused = |errors: &str| {
        let refused = errors.starts_with("error: cannot start the VM: ")
            && errors.contains("needs a store for UEFI variables");
        refused && !is_too_small(errors)
    };

    let errors = start(&with_path);
    assert!(
        is_too_small(&errors) && !errors.contains("warning"),
        "{errors}"
    );
    let info = files.file("image.info", wrong.as_bytes());
    let errors = start(&with_path);
    assert!(is_refused(&errors), "{errors}");
    // Also if the record would refuse the start: the message is about what the user has to change first.
    let without_record = files.0.join("record");
    fs::create_dir(&without_record).unwrap();
    let with_ownership = |command: &mut Command| {
        with_path(command);
        command.arg("--ownership").arg(&without_record);
        command.arg("--ownership-claim=continues");
    };
    let errors = start(&with_ownership);
    assert!(is_refused(&errors), "{errors}");
    fs::write(&info, firmware_info("plain", content)).unwrap();
    let errors = start(&with_ownership);
    assert!(errors.contains("--ownership "), "{errors}");
    assert!(!is_too_small(&errors), "{errors}");
    fs::write(&info, &wrong).unwrap();
    // Nobody knows the name of a descriptor, so the kind has to be given.
    for is_given in [false, true] {
        let errors = start(&|command| {
            command.arg("--firmware=/dev/fd/950");
            inherit(command, File::open(&image).unwrap().into(), 950);
            if is_given {
                command.arg("--firmware-info=/dev/fd/951");
                inherit(command, File::open(&info).unwrap().into(), 951);
            }
        });
        assert_eq!(is_refused(&errors), is_given, "{errors}");
        assert_eq!(is_too_small(&errors), !is_given, "{errors}");
    }
    fs::write(&info, other).unwrap();
    let errors = start(&with_path);
    assert!(errors.starts_with("warning: "), "{errors}");
    assert!(errors.contains("about another image"), "{errors}");
    assert!(is_too_small(&errors), "{errors}");
}

/// Reads the output until it contains `text` so many times, and returns the rest at the end.
fn wait_for_text(process: &mut Process, text: &str, count: usize) -> JoinHandle<String> {
    let mut output = process.0.stdout.take().unwrap();
    let (sender, found) = mpsc::channel();
    let text = text.to_owned();
    let reading = thread::spawn(move || {
        let (mut all, mut piece) = (Vec::new(), [0; 4096]);
        let mut sender = Some(sender);
        loop {
            let len = output.read(&mut piece).unwrap();
            all.extend(&piece[..len]);
            let now = String::from_utf8_lossy(&all);
            if now.matches(&text).count() >= count
                && let Some(sender) = sender.take()
            {
                // The test can have failed already.
                let _ = sender.send(());
            }
            if len == 0 {
                return now.into_owned();
            }
        }
    });
    if found.recv_timeout(TIMEOUT).is_err() {
        let _ = process.0.kill();
        panic!("{}", join(reading));
    }
    reading
}

/// The first disk is empty, so the firmware continues with the second one. After a restart by the
/// guest, the same happens again.
#[test]
fn linux_boots_with_firmware_from_the_second_disk() {
    let files = disk_directory();
    let empty = files.file("empty", &[0; 1 << 20]);
    let linux = files.0.join("linux");
    let initramfs = boot::reboot_initramfs();
    efi::create_linux_disk(&linux, &kernel(), &initramfs, "console=ttyS0 panic=-1");
    // The image can also come from a descriptor.
    let mut command = run_firmware("/dev/fd/950");
    inherit(&mut command, File::open(FIRMWARE).unwrap().into(), 950);
    command.arg("--read-only-disk").arg(&empty);
    command.arg("--read-only-disk").arg(&linux);
    let mut process = Process::start(&mut command);
    let output = wait_for_text(&mut process, boot::READY, 2);
    process.signal(libc::SIGTERM);
    let (code, _, errors) = process.finish();
    let output = join(output);
    assert_eq!(code, Some(143), "{errors}");
    for part in [
        "PciRoot(0x0)/Pci(0x3,0x0)",
        "Brought up 1 node, 2 CPUs",
        "pci 0000:00:01.0: [1af4:1044]",
        // Linux gets the addresses that the firmware uses.
        "root bus resource [mem 0x80000000-0xdfffffff window]",
    ] {
        assert!(output.contains(part), "no {part:?} in {output}");
    }
}

/// The firmware tries all disks in the order of the command line. Without a list, it would do the
/// same, so this only shows that the list is not wrong.
#[test]
fn firmware_tries_all_disks_in_order() {
    let files = disk_directory();
    let mut command = run_firmware(FIRMWARE);
    for i in 0..10 {
        let disk = files.0.join(format!("disk-{i}"));
        let program = efi::boot_loader_that_fails(&format!("\ndisk {i}\n"));
        efi::create_disk(&disk, &program, &[]);
        command.arg("--read-only-disk").arg(disk);
    }
    let mut process = Process::start(&mut command);
    let output = wait_for_text(&mut process, "Press any key", 1);
    process.signal(libc::SIGTERM);
    assert_eq!(process.finish().0, Some(143));
    let output = join(output);
    let numbers: Vec<_> = output
        .lines()
        .filter_map(|line| line.strip_prefix("disk "))
        .take(10)
        .collect();
    let expected: Vec<_> = (0..10).map(|i| i.to_string()).collect();
    assert_eq!(numbers, expected, "{output}");
}

#[test]
fn firmware_that_cannot_start_is_explained() {
    let files = disk_directory();
    let disk = files.file("disk", &[0; 4096]);
    let small = files.file("small", &[0xf4; 5000]);
    let empty = files.file("empty", b"");
    let large = files.file("large", b"");
    let large_size = (4 << 20) + 1;
    fs::OpenOptions::new()
        .write(true)
        .open(&large)
        .unwrap()
        .set_len(large_size)
        .unwrap();
    let missing = files.0.join("missing");
    let hint = "scripts/build-firmware.sh";
    for (image, memory, parts) in [
        (&*missing, 256, &["--firmware", "No such file"][..]),
        (&files.0, 256, &["--firmware", "Is a directory"]),
        (&empty, 256, &["--firmware", "is empty"]),
        (&small, 256, &["5000 bytes", "hint: ", hint]),
        (&large, 256, &["--firmware", "larger than 4 MiB", hint]),
        (
            "/dev/zero".as_ref(),
            256,
            &["--firmware", "larger than 4 MiB"],
        ),
        (
            FIRMWARE.as_ref(),
            255,
            &["RAM size", "256 MiB", "hint: increase --memory-mib"],
        ),
    ] {
        let mut command = tivisor(&["run", "--cpus=1"]);
        command.arg(format!("--memory-mib={memory}"));
        command
            .arg("--firmware")
            .arg(image)
            .arg("--disk")
            .arg(&disk);
        let (code, output, errors) = Process::start(&mut command).finish();
        assert_eq!((code, &*output), (Some(1), ""), "{image:?}: {errors}");
        let start = "error: cannot start the VM: ";
        assert!(errors.starts_with(start), "{errors}");
        for part in parts {
            assert!(errors.contains(part), "{image:?}: {errors}");
        }
    }
}
