//! `tivisor console` in a terminal (docs/spec/04-devices/05-serial-console.md): with a VM, and with a
//! server that behaves in a way that a VMM only does if something is wrong.

use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use std::{ptr, thread};

#[macro_use]
mod common;
#[path = "common/boot.rs"]
mod boot;
#[path = "common/directory.rs"]
mod directory;
use directory::Directory;

/// Only for something that has gone wrong, also on a busy host.
const TIMEOUT: Duration = Duration::from_secs(600);

const WELCOME: &str = "tivisor: connected to the serial port.";
const LEFT: &str = "tivisor: left the console. The VM continues, and a login on it stays open.\n";
const ENDED: &str = "tivisor: the VM has ended\n";
const TAKEN: &str = "tivisor: error: the connection was closed, but the VM still exists.";
const TOO_MUCH: &str = "warning: the guest does not read its input.";
/// Leaves the console.
const LEAVE: &[u8] = b"\x1dq";

// Prints "ready." and sends back every byte. Ctrl+D prints "bye." and turns the power off.
machine_code!(
    echo,
    "mov esp, 0x1fff000",
    "mov edx, 0x3fa",
    "mov al, 1",
    "out dx, al",
    "lea rsi, [rip + 6f]",
    "call 5f",
    "1: mov edx, 0x3fd",
    "in al, dx",
    "test al, 1",
    "jnz 2f",
    "pause",
    "jmp 1b",
    "2: mov edx, 0x3f8",
    "in al, dx",
    "cmp al, 4",
    "je 3f",
    "out dx, al",
    "jmp 1b",
    "3: lea rsi, [rip + 7f]",
    "call 5f",
    "mov edx, 0x605",
    "mov al, 0x20",
    "out dx, al",
    "4: hlt",
    "jmp 4b",
    // Prints the text at RSI.
    "5: mov edx, 0x3f8",
    "8: lodsb",
    "test al, al",
    "jz 9f",
    "out dx, al",
    "jmp 8b",
    "9: ret",
    "6: .asciz \"ready.\\r\\n\"",
    "7: .asciz \"bye.\\r\\n\"",
);

// Prints lines as fast as it can, and reads nothing.
machine_code!(
    flood,
    "mov edx, 0x3f8",
    "1: mov ecx, 78",
    "mov al, 0x2e",
    "2: out dx, al",
    "dec ecx",
    "jnz 2b",
    "mov al, 13",
    "out dx, al",
    "mov al, 10",
    "out dx, al",
    "jmp 1b",
);

// Prints that it is ready, and waits for ever. Linux itself sends back what the user types.
machine_code!(
    wait_init,
    "mov eax, 1", // write
    "mov edi, 1",
    "lea rsi, [rip + 7f]",
    "mov edx, 16",
    "syscall",
    "1: mov eax, 34", // pause
    "syscall",
    "jmp 1b",
    "7: .ascii \"TiVisor: ready.\\n\"",
);

fn wait_until(what: &str, mut is_true: impl FnMut() -> bool) {
    let start = Instant::now();
    while !is_true() {
        assert!(start.elapsed() < TIMEOUT, "not true in time: {what}");
        thread::sleep(Duration::from_millis(1));
    }
}

/// Collects everything that comes.
#[derive(Clone, Default)]
struct Bytes(Arc<Mutex<Vec<u8>>>);

impl Bytes {
    fn collect(&self, mut input: impl Read + Send + 'static) {
        let bytes = self.0.clone();
        thread::spawn(move || {
            let mut buffer = [0; 4096];
            while let Ok(length @ 1..) = input.read(&mut buffer) {
                bytes.lock().unwrap().extend(&buffer[..length]);
            }
        });
    }

    fn len(&self) -> usize {
        self.0.lock().unwrap().len()
    }

    fn count(&self, text: impl AsRef<[u8]>) -> usize {
        let (text, bytes) = (text.as_ref(), self.0.lock().unwrap());
        bytes.windows(text.len()).filter(|w| *w == text).count()
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

/// `tivisor run` with a socket.
struct Vmm {
    process: Child,
    socket: PathBuf,
    output: Bytes,
    _directory: Directory,
}

impl Vmm {
    fn start(code: &[u8]) -> Self {
        Self::start_kernel(&boot::bzimage(code), |_| Self::small())
    }

    fn small() -> Vec<OsString> {
        vec!["--cpus=1".into(), "--memory-mib=64".into()]
    }

    /// Starts the kernel with these arguments, which can name files in the directory.
    fn start_kernel(kernel: &[u8], arguments: impl FnOnce(&Path) -> Vec<OsString>) -> Self {
        let mut vmm = Self::start_with(kernel, arguments, Stdio::piped());
        vmm.output.collect(vmm.process.stdout.take().unwrap());
        wait_until("the guest runs", || vmm.output.len() > 0);
        vmm
    }

    /// The output of the process goes there.
    fn start_with(
        kernel: &[u8],
        arguments: impl FnOnce(&Path) -> Vec<OsString>,
        output: Stdio,
    ) -> Self {
        let directory = Directory::for_sockets();
        let (path, socket) = (directory.0.join("kernel"), directory.0.join("api"));
        fs::write(&path, kernel).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_tivisor"));
        command.arg("run").args(arguments(&directory.0));
        command.arg("--kernel").arg(path).arg("--api").arg(&socket);
        command.stdin(Stdio::null()).stdout(output);
        Self {
            process: command.stderr(Stdio::null()).spawn().unwrap(),
            socket,
            output: Bytes::default(),
            _directory: directory,
        }
    }

    /// Runs another command for the VM. A busy host can need longer than the command waits. Then it
    /// runs again, and can find that the first one had an effect.
    fn command(&self, name: &str) {
        let start = Instant::now();
        let mut was_late = false;
        loop {
            let output = Command::new(env!("CARGO_BIN_EXE_tivisor"))
                .args([name, "--api"])
                .arg(&self.socket)
                .output()
                .unwrap();
            let is_late = is_late(
                output.status.code(),
                &String::from_utf8_lossy(&output.stderr),
            );
            if !is_late || start.elapsed() > TIMEOUT {
                assert!(output.status.success() || was_late, "{name}: {output:?}");
                return;
            }
            was_late = true;
        }
    }

    /// Waits until the VMM has answered.
    fn console(&self, arguments: &[&str]) -> Window {
        let start = Instant::now();
        loop {
            let mut window = Window::open(&self.socket, arguments);
            wait_until("the VMM answers", || {
                window.shown.count(WELCOME) > 0 || window.process.try_wait().unwrap().is_some()
            });
            let is_open = window.shown.count(WELCOME) > 0;
            if is_open || start.elapsed() > TIMEOUT || {
                let (code, text) = window.end_of_process();
                !is_late(Some(code), &text)
            } {
                return window;
            }
        }
    }
}

impl Drop for Vmm {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

fn settings(tty: &File) -> libc::termios {
    // SAFETY: the pointer is valid, and all-zero settings too.
    unsafe {
        let mut settings = std::mem::zeroed();
        assert_eq!(libc::tcgetattr(tty.as_raw_fd(), &mut settings), 0);
        settings
    }
}

/// Whether a command has waited too long for the VMM.
fn is_late(code: Option<i32>, errors: &str) -> bool {
    code == Some(4) || errors.contains("timed out")
}

/// A new terminal with `tivisor console`, which nobody controls but the test.
struct Window {
    window: Option<File>,
    tty: File,
    before: libc::termios,
    shown: Bytes,
    errors: Bytes,
    process: Child,
}

impl Window {
    /// Shows everything.
    fn open(socket: &Path, arguments: &[&str]) -> Self {
        let window = Self::open_hidden(socket, arguments);
        window.show();
        window
    }

    /// Reads nothing of what it should show.
    fn open_hidden(socket: &Path, arguments: &[&str]) -> Self {
        let command = Command::new(env!("CARGO_BIN_EXE_tivisor"));
        Self::open_command(command, socket, arguments)
    }

    /// `command` gets the arguments of `tivisor`.
    fn open_command(mut command: Command, socket: &Path, arguments: &[&str]) -> Self {
        let (mut window, mut tty) = (0, 0);
        let size = libc::winsize {
            ws_row: 50,
            ws_col: 200,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: the pointers are valid or may be null. Both descriptors are new and have no other
        // owner.
        let (window, tty) = unsafe {
            let null = ptr::null_mut();
            let result = libc::openpty(&mut window, &mut tty, null, ptr::null(), &size);
            assert_eq!(result, 0);
            for fd in [window, tty] {
                libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            }
            (File::from_raw_fd(window), File::from_raw_fd(tty))
        };
        let before = settings(&tty);
        command.args(["console", "--api"]).arg(socket);
        command.args(arguments).env("LC_ALL", "C.UTF-8");
        command.stdin(tty.try_clone().unwrap());
        command.stdout(tty.try_clone().unwrap());
        command.stderr(Stdio::piped());
        let prepare = || {
            // SAFETY: the calls have no memory operand.
            match unsafe { libc::setsid() != -1 && libc::ioctl(0, libc::TIOCSCTTY, 0) == 0 } {
                true => Ok(()),
                false => Err(io::Error::last_os_error()),
            }
        };
        // SAFETY: the calls are allowed between `fork` and `exec`.
        unsafe { command.pre_exec(prepare) };
        let mut process = command.spawn().unwrap();
        let errors = Bytes::default();
        errors.collect(process.stderr.take().unwrap());
        Self {
            window: Some(window),
            tty,
            before,
            shown: Bytes::default(),
            errors,
            process,
        }
    }

    fn show(&self) {
        let window = self.window.as_ref().unwrap();
        self.shown.collect(window.try_clone().unwrap());
    }

    /// Reads what a hidden one should show, until it has the console. Returns `false` if it ends
    /// before that.
    fn is_welcome(&mut self) -> bool {
        let mut window = self.window.as_ref().unwrap();
        let (start, mut shown) = (Instant::now(), Vec::<u8>::new());
        while !shown
            .windows(WELCOME.len())
            .any(|w| w == WELCOME.as_bytes())
        {
            assert!(start.elapsed() < TIMEOUT);
            let mut file = libc::pollfd {
                fd: window.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: the pointer is valid for one entry.
            if unsafe { libc::poll(&mut file, 1, 10) } == 1 {
                let mut buffer = [0; 256];
                let length = window.read(&mut buffer).unwrap();
                shown.extend(&buffer[..length]);
            } else if self.process.try_wait().unwrap().is_some() {
                return false;
            }
        }
        true
    }

    /// Also waits until the terminal has taken it.
    fn type_keys(&self, keys: impl AsRef<[u8]>) {
        let mut window = self.window.as_ref().unwrap();
        window.write_all(keys.as_ref()).unwrap();
    }

    #[track_caller]
    fn wait_for(&mut self, text: &str) {
        self.wait_for_count(text, 1);
    }

    #[track_caller]
    fn wait_for_count(&mut self, text: &str, count: usize) {
        let start = Instant::now();
        while self.shown.count(text) < count {
            let state = self.process.try_wait().unwrap();
            let is_late = start.elapsed() > TIMEOUT;
            assert!(
                state.is_none() && !is_late,
                "{text:?}: {state:?}, {}\n{}",
                self.errors.text(),
                self.shown.text()
            );
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn signal(&self, signal: libc::c_int) {
        // SAFETY: nobody has waited for the process, so the ID is still its own.
        assert_eq!(unsafe { libc::kill(self.process.id() as i32, signal) }, 0);
    }

    /// Waits for the end. Returns the exit code and the messages. The terminal is as before.
    #[track_caller]
    fn end(&mut self) -> (i32, String) {
        let end = self.end_of_process();
        let after = settings(&self.tty);
        let flags = |s: &libc::termios| (s.c_iflag, s.c_oflag, s.c_cflag, s.c_lflag, s.c_cc);
        assert_eq!(flags(&after), flags(&self.before));
        end
    }

    #[track_caller]
    fn end_of_process(&mut self) -> (i32, String) {
        let mut status = None;
        wait_until("the command ends", || {
            status = self.process.try_wait().unwrap();
            status.is_some()
        });
        // Until the thread that collects them has all.
        wait_until("the messages", || Arc::strong_count(&self.errors.0) == 1);
        // As a shell shows it. A second signal comes after the command has restored the terminal.
        let status = status.unwrap();
        let code = status.code().or_else(|| Some(128 + status.signal()?));
        (code.unwrap(), self.errors.text())
    }

    /// How much input the next program would get.
    fn unread(&self) -> libc::c_int {
        let mut length = -1;
        // SAFETY: the pointer is valid.
        let result = unsafe { libc::ioctl(self.tty.as_raw_fd(), libc::FIONREAD, &mut length) };
        assert_eq!(result, 0);
        length
    }

    /// How much CPU time the command uses during `time`.
    fn cpu_time(&self, time: Duration) -> Duration {
        let used = || cpu_time(&format!("/proc/{}/stat", self.process.id()));
        let before = used();
        thread::sleep(time);
        used() - before
    }
}

/// The time in the file `stat` of a process or of a thread.
fn cpu_time(path: &str) -> Duration {
    let stat = fs::read_to_string(path).unwrap();
    // After the name, which can contain anything.
    let (_, stat) = stat.rsplit_once(')').unwrap();
    let ticks: Vec<u64> = stat
        .split_whitespace()
        .skip(11)
        .take(2)
        .map(|v| v.parse().unwrap())
        .collect();
    // SAFETY: the call has no preconditions.
    let per_second = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as u64;
    Duration::from_millis((ticks[0] + ticks[1]) * 1000 / per_second)
}

impl Drop for Window {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

#[test]
fn a_user_works_in_the_guest_and_leaves_it() {
    let vmm = Vmm::start(echo());
    let mut console = vmm.console(&[]);
    console.wait_for(WELCOME);
    // This was printed before.
    console.wait_for("ready.\r\n");
    assert_eq!(console.shown.count("the VM is"), 0);
    console.type_keys("abc");
    console.wait_for("abc");
    // They would end or stop a program that has not changed the terminal, or hold its output.
    console.type_keys(b"\x03\x1a\x1c\x13\x11<\r");
    wait_until("the guest has all keys", || {
        vmm.output.count(b"\x03\x1a\x1c\x13\x11<\r") == 1
    });
    console.type_keys(b"\x1d?");
    console.wait_for("stty rows 50 cols 200\r\n");
    console.type_keys(b"\x1d\x1d|");
    wait_until("the guest has the key", || vmm.output.count(b"\x1d|") == 1);
    // Without another key, the help comes too.
    console.type_keys(b"\x1d");
    console.wait_for_count("stty rows", 2);
    console.type_keys("q");
    assert_eq!(console.end(), (0, LEFT.into()));
    assert_eq!(vmm.output.count("q"), 0);

    // The next user goes on.
    let mut console = vmm.console(&[]);
    console.wait_for("abc");
    console.type_keys("def");
    console.wait_for("def");
    console.type_keys(LEAVE);
    assert_eq!(console.end().0, 0);
}

#[test]
fn linux_gets_the_keys_also_after_a_reset() {
    let init = boot::cpio("init", &boot::elf(wait_init()));
    let vmm = Vmm::start_kernel(&boot::kernel(), |directory| {
        let initramfs = directory.join("initramfs");
        fs::write(&initramfs, init).unwrap();
        let mut arguments: Vec<OsString> = vec!["--cpus=2".into(), "--memory-mib=256".into()];
        arguments.extend(["--initramfs".into(), initramfs.into()]);
        arguments.push("--cmdline=console=ttyS0 panic=-1 quiet loglevel=1".into());
        arguments
    });
    let mut console = vmm.console(&[]);
    for round in 1..=2 {
        console.wait_for_count("TiVisor: ready.\r\n", round);
        console.type_keys("uname\x7f\x7f");
        console.wait_for_count("uname\x08 \x08\x08 \x08", round);
        console.type_keys("\x03");
        console.wait_for_count("^C", round);
        if round == 1 {
            vmm.command("reset");
        }
    }
    console.type_keys(LEAVE);
    assert_eq!(console.end().0, 0);
}

#[test]
fn the_console_stays_while_the_vm_is_paused_and_after_a_reset() {
    let vmm = Vmm::start(echo());
    let mut console = vmm.console(&[]);
    console.wait_for("ready.");
    vmm.command("pause");
    console.type_keys("one");
    vmm.command("reset");
    // The next VM is paused too.
    thread::sleep(Duration::from_millis(100));
    assert_eq!(console.shown.count("ready."), 1);
    vmm.command("resume");
    console.wait_for_count("ready.", 2);
    console.type_keys("two");
    console.wait_for("two");

    vmm.command("pause");
    console.type_keys("<three>");
    thread::sleep(Duration::from_millis(100));
    assert_eq!(console.shown.count("three"), 0);
    vmm.command("resume");
    console.wait_for("<three>");

    vmm.command("pause");
    console.type_keys(LEAVE);
    assert_eq!(console.end().0, 0);
    let mut console = vmm.console(&[]);
    console.wait_for("tivisor: the VM is paused\r\n");
    let mut other = vmm.console(&["--take-over"]);
    assert_eq!(console.end().0, 1);
    other.type_keys("<four>");
    vmm.command("resume");
    other.wait_for("<four>");
    other.type_keys(LEAVE);
    assert_eq!(other.end().0, 0);
}

#[test]
fn only_one_user_has_the_console_until_another_takes_it_over() {
    let vmm = Vmm::start(echo());
    let mut first = vmm.console(&[]);
    first.wait_for(WELCOME);
    let (code, text) = vmm.console(&[]).end();
    assert_eq!(code, 1);
    assert!(text.contains("another client uses the console"), "{text}");
    assert!(text.contains("--take-over"), "{text}");
    let (code, text) = vmm.console(&["--take-over", "--instance=0"]).end();
    assert_eq!(code, 1, "another process: {text}");
    first.type_keys("1");
    first.wait_for("1");

    let mut second = vmm.console(&["--take-over"]);
    second.wait_for(WELCOME);
    let (code, text) = first.end();
    assert_eq!(code, 1);
    assert!(text.starts_with(TAKEN), "{text}");
    first.wait_for_ended_text("[tivisor: another client has taken over the console]");
    second.type_keys("two");
    second.wait_for("two");
    // Also if the user has not left it.
    second.signal(libc::SIGKILL);
    second.process.wait().unwrap();
    // The VMM may not know it yet.
    let start = Instant::now();
    let mut third = loop {
        let mut third = Window::open_hidden(&vmm.socket, &[]);
        if third.is_welcome() {
            break third;
        }
        assert!(start.elapsed() < TIMEOUT, "{:?}", third.end());
    };
    drop(third.window.take());
    // Even if the end of the terminal is noticed before SIGHUP.
    let (code, text) = third.end_of_process();
    assert_eq!(code, 128 + libc::SIGHUP, "{text}");
    vmm.console(&["--take-over"]).wait_for("two");
}

impl Window {
    /// What was shown before the end.
    #[track_caller]
    fn wait_for_ended_text(&self, text: &str) {
        wait_until(text, || self.shown.count(text) > 0);
    }
}

#[test]
fn the_exit_code_tells_that_the_vm_has_ended() {
    // The last output only comes if the host is not too busy for the time limits of the VMM.
    let has_last_output = (0..10).any(|_| {
        let mut vmm = Vmm::start(echo());
        let mut console = vmm.console(&[]);
        console.wait_for("ready.");
        console.type_keys("\x04");
        assert_eq!(console.end(), (0, ENDED.into()));
        assert_eq!(vmm.process.wait().unwrap().code(), Some(0));
        // Everything was written to the terminal before the end, but the window can be behind.
        thread::sleep(Duration::from_millis(100));
        console.shown.count("bye.") > 0
    });
    assert!(has_last_output);

    let vmm = Vmm::start(flood());
    let mut console = vmm.console(&[]);
    console.wait_for("...");
    vmm.command("terminate");
    assert_eq!(console.end(), (0, ENDED.into()));

    // Nobody can tell anything then.
    let mut vmm = Vmm::start(flood());
    let mut console = vmm.console(&[]);
    console.wait_for("...");
    vmm.process.kill().unwrap();
    let (code, text) = console.end();
    assert_eq!(code, 4, "{text}");
    assert!(text.contains("nobody knows"), "{text}");
}

/// The process waits up to 10 s for the reader of its own output. The user of the console need not.
#[test]
fn the_console_ends_before_a_process_whose_output_nobody_reads() {
    let ends_first = || {
        let (output, writer) = io::pipe().unwrap();
        // Room for one page. SAFETY: the call has no memory operand.
        let room = unsafe { libc::fcntl(output.as_raw_fd(), libc::F_SETPIPE_SZ, 4096) };
        assert_eq!(room, 4096);
        let mut vmm = Vmm::start_with(&boot::bzimage(echo()), |_| Vmm::small(), writer.into());
        wait_until("the socket", || UnixStream::connect(&vmm.socket).is_ok());
        let mut console = vmm.console(&[]);
        console.wait_for("ready.");
        for count in 1..=6 {
            console.type_keys([b'a'; 1024]);
            console.wait_for_count("a", count * 1024);
        }
        console.type_keys("\x04");
        assert_eq!(console.end(), (0, ENDED.into()));
        let is_first = vmm.process.try_wait().unwrap().is_none();
        drop(output);
        is_first
    };
    // A busy host can need longer than the process waits.
    assert!((0..10).any(|_| ends_first()));
}

#[test]
fn a_window_that_shows_nothing_stops_neither_the_guest_nor_its_user() {
    let vmm = Vmm::start(flood());
    for (size, end) in [
        (1 << 20, None),
        (200 << 10, Some(libc::SIGTERM)),
        (200 << 10, Some(libc::SIGHUP)),
        (200 << 10, Some(libc::SIGINT)),
    ] {
        let mut console = Window::open_hidden(&vmm.socket, &[]);
        assert!(console.is_welcome(), "{:?}", console.end());
        // The first time, this is more than all buffers. Then, it is more than the terminal takes.
        let start = vmm.output.len();
        wait_until("the guest continues", || vmm.output.len() > start + size);
        vmm.command("status");
        // Neither the command nor the VMM tries again and again.
        let thread = fs::read_dir(format!("/proc/{}/task", vmm.process.id()))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| fs::read_to_string(path.join("comm")).unwrap() == "api\n")
            .unwrap();
        let api = format!("{}/stat", thread.display());
        let before = cpu_time(&api);
        assert!(console.cpu_time(Duration::from_secs(1)) < Duration::from_millis(200));
        assert!(cpu_time(&api) - before < Duration::from_millis(300));
        let expected = match end {
            None => {
                console.type_keys(LEAVE);
                (0, LEFT.into())
            }
            Some(signal) => {
                console.signal(signal);
                (128 + signal, String::new())
            }
        };
        assert_eq!(console.end(), expected);
    }
}

#[test]
fn a_guest_that_reads_nothing_does_not_keep_its_user() {
    let vmm = Vmm::start(flood());
    let mut console = vmm.console(&[]);
    console.wait_for(WELCOME);
    let line = [b'a'; 1024];
    for _ in 0..2048 {
        console.type_keys(line);
    }
    console.wait_for(TOO_MUCH);
    vmm.command("status");
    console.type_keys(LEAVE);
    assert_eq!(console.end(), (0, LEFT.into()));
    // The next one has the console at once.
    let mut console = vmm.console(&[]);
    console.wait_for(WELCOME);
    assert_eq!(console.shown.count(TOO_MUCH), 0);
}

/// A measurement for the documents. A release build and an idle host are necessary:
///
/// ```text
/// cargo test --release --test console -- --ignored --nocapture
/// ```
#[test]
#[ignore = "only a measurement"]
fn speed_of_the_output() {
    let vmm = Vmm::start(flood());
    for _ in 0..3 {
        for name in [
            "no console",
            "a console that shows all",
            "one that shows nothing",
        ] {
            let _console = match name {
                "no console" => None,
                "a console that shows all" => Some(vmm.console(&["--take-over"])),
                _ => Some(Window::open_hidden(&vmm.socket, &["--take-over"])),
            };
            thread::sleep(Duration::from_secs(1));
            let (start, before) = (Instant::now(), vmm.output.len());
            thread::sleep(Duration::from_secs(4));
            let length = (vmm.output.len() - before) as f64;
            let speed = length / start.elapsed().as_secs_f64() / 1000.0;
            println!("{name}: {speed:.0} KB/s");
        }
    }
}

/// A server that does what the test wants.
struct Server {
    listener: UnixListener,
    socket: PathBuf,
    _directory: Directory,
}

const OPENED: &str = r#"{"parameters":{"summary":{"state":"running"},"instance":"0f"}}"#;

impl Server {
    fn new() -> Self {
        let directory = Directory::for_sockets();
        let socket = directory.0.join("api");
        Self {
            listener: UnixListener::bind(&socket).unwrap(),
            socket,
            _directory: directory,
        }
    }

    /// Takes a request for this method. The command can first ask for the name of the process.
    #[track_caller]
    fn accept(&self, method: &str) -> UnixStream {
        let (mut client, request) = self.receive();
        if !request.contains(".GetCapabilities\"") {
            assert!(request.contains(method), "{request}");
            return client;
        }
        let reply = "{\"parameters\":{\"instance\":\"0f\"}}\0";
        client.write_all(reply.as_bytes()).unwrap();
        let (client, request) = self.receive();
        assert!(request.contains(method), "{request}");
        assert!(request.contains(r#""instance":"0f""#), "{request}");
        client
    }

    fn receive(&self) -> (UnixStream, String) {
        let (mut client, _) = self.listener.accept().unwrap();
        client.set_read_timeout(Some(TIMEOUT)).unwrap();
        let mut request = Vec::new();
        while request.last() != Some(&0) {
            let mut byte = [0];
            client.read_exact(&mut byte).unwrap();
            request.push(byte[0]);
        }
        (client, String::from_utf8(request).unwrap())
    }

    /// The console of a window, after this start of the output.
    #[track_caller]
    fn open(&self, output: &[u8]) -> UnixStream {
        let mut client = self.accept(".OpenConsole\"");
        // Together, so that the command gets both with one read.
        let reply = [OPENED.as_bytes(), b"\0", output].concat();
        client.write_all(&reply).unwrap();
        client
    }
}

#[test]
fn too_much_input_is_cut_and_continues_only_after_a_gap() {
    let server = Server::new();
    let mut console = Window::open(&server.socket, &[]);
    let mut client = server.open(b"");
    console.wait_for(WELCOME);
    for _ in 0..2048 {
        console.type_keys([b'a'; 1024]);
    }
    console.type_keys("rm important\r");
    console.wait_for(TOO_MUCH);
    // The guest reads again. The gap can only come after that.
    let mut received = Vec::new();
    client.set_nonblocking(true).unwrap();
    let mut read = |received: &mut Vec<u8>| {
        let mut buffer = [0; 64 << 10];
        match client.read(&mut buffer) {
            Ok(length) => received.extend(&buffer[..length]),
            Err(e) => assert_eq!(e.kind(), ErrorKind::WouldBlock),
        }
    };
    let start = Instant::now();
    while console.shown.count("the guest gets what you type again") == 0 {
        read(&mut received);
        assert!(start.elapsed() < TIMEOUT);
    }
    // The buffers of the socket come in addition to the limit.
    assert!(
        received.len() >= 1 << 20 && received.len() < 1700 << 10,
        "{}",
        received.len()
    );
    assert!(received.iter().all(|b| *b == b'a'));
    let length = received.len();
    console.type_keys("ls\r");
    while received.len() < length + 3 {
        read(&mut received);
        assert!(start.elapsed() < TIMEOUT);
    }
    assert_eq!(received[length..], *b"ls\r");
    assert_eq!(console.shown.count(TOO_MUCH), 1);
    console.type_keys(LEAVE);
    assert_eq!(console.end().0, 0);
}

#[test]
fn the_output_waits_in_the_connection_if_the_terminal_is_slow() {
    // After the end, the terminal only has a second for the last part. A busy host can be slower.
    assert!((0..10).any(|_| shows_all_after_the_end()));
}

/// Returns whether nothing was lost.
fn shows_all_after_the_end() -> bool {
    let server = Server::new();
    let mut console = Window::open_hidden(&server.socket, &[]);
    let mut client = server.open(b"");
    client.set_nonblocking(true).unwrap();
    let line = [&[b'.'; 98][..], b"\r\n"].concat();
    let (mut sent, mut last) = (0, Instant::now());
    while last.elapsed() < Duration::from_secs(1) {
        match client.write(&line[sent % 100..]) {
            Ok(length) => (sent, last) = (sent + length, Instant::now()),
            Err(e) => {
                assert_eq!(e.kind(), ErrorKind::WouldBlock);
                thread::sleep(Duration::from_millis(1));
            }
        }
        assert!(sent < 2 << 20, "the command has no limit");
    }
    // The command does not wait for something that it does not read.
    drop(client);
    assert!(console.cpu_time(Duration::from_secs(1)) < Duration::from_millis(200));
    // Now it reads the rest, and sees the end.
    let status = thread::spawn(move || {
        drop(server.accept(".GetStatus\""));
        fs::remove_file(&server.socket).unwrap();
    });
    console.show();
    assert_eq!(console.end(), (0, ENDED.into()));
    status.join().unwrap();
    // Everything is in the terminal, but the thread that collects it can be behind.
    let is_all = || console.shown.count(".") >= sent / 100 * 98;
    (0..1000).any(|_| {
        thread::sleep(Duration::from_millis(1));
        is_all()
    })
}

/// Another client can take over the console at any time, also while the guest shuts down.
#[test]
fn the_status_tells_whether_the_vm_has_ended() {
    for (instance, summary, code) in [
        ("0f", r#""state":"running""#, 1),
        ("0f", r#""state":"paused""#, 1),
        ("0f", r#""state":"running","activity":"resetting""#, 1),
        ("0f", r#""state":"running","activity":"shutting_down""#, 1),
        ("0f", r#""state":"running","activity":"ending""#, 0),
        ("0f", r#""state":"ended""#, 0),
        ("another", r#""state":"running""#, 0),
    ] {
        let server = Server::new();
        let mut console = Window::open(&server.socket, &[]);
        drop(server.open(b""));
        let status = format!(r#"{{"instance":"{instance}","summary":{{"boot":0,{summary}}}}}"#);
        let reply = format!("{{\"parameters\":{{\"status\":{status}}}}}\0");
        let mut client = server.accept(".GetStatus\"");
        client.write_all(reply.as_bytes()).unwrap();
        let (result, text) = console.end();
        assert_eq!(result, code, "{status}: {text}");
        assert!(
            text.starts_with(if code == 0 { ENDED } else { TAKEN }),
            "{text}"
        );
    }
}

/// Shortly before the command stops to wait for the reply, sends one byte after the other, until the
/// command closes the connection. Returns how many it has sent.
fn send_slowly(mut client: UnixStream) -> usize {
    client.write_all(b"{\"a\":\"").unwrap();
    thread::sleep(Duration::from_millis(9_500));
    let send = || {
        let mut sent = 0;
        while (&client).write_all(b"x").is_ok() {
            sent += 1;
            thread::sleep(Duration::from_micros(200));
        }
        sent
    };
    // If there was only one, a pause by the scheduler would be long enough for a command that waits
    // for each byte to give up.
    thread::scope(|scope| {
        let threads = [(); 4].map(|()| scope.spawn(send));
        threads.map(|thread| thread.join().unwrap()).iter().sum()
    })
}

/// Otherwise a VMM could keep a script waiting for much longer, until the reply is too large.
#[test]
fn a_reply_that_comes_slowly_does_not_extend_the_time_for_it() {
    // Less than a reply can have. All of it takes about 4 seconds.
    const TOO_LATE: usize = 60_000;
    let ask = |command| {
        let server = Server::new();
        let process = Command::new(env!("CARGO_BIN_EXE_tivisor"))
            .args([command, "--api"])
            .arg(&server.socket)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // The one that ends the VM comes second.
        let method = [".GetStatus\"", ".Terminate\""][usize::from(command == "terminate")];
        let sent = send_slowly(server.accept(method));
        let output = process.wait_with_output().unwrap();
        let errors = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(4), "{errors}");
        assert!(errors.contains("there is no reply: timed out"), "{errors}");
        sent
    };
    // After the connection for the console was closed.
    let end_console = || {
        let server = Server::new();
        let mut console = Window::open(&server.socket, &[]);
        drop(server.open(b""));
        let sent = send_slowly(server.accept(".GetStatus\""));
        let (code, text) = console.end();
        assert_eq!(code, 4, "{text}");
        assert!(text.contains("nobody knows whether the VM still runs"));
        // It does not ask again.
        server.listener.set_nonblocking(true).unwrap();
        let error = server.listener.accept().unwrap_err();
        assert_eq!(error.kind(), ErrorKind::WouldBlock);
        sent
    };
    let check = |run: &dyn Fn() -> usize| {
        // On a busy host, the command can end before the server begins with this. That shows nothing.
        let sent = (0..5).map(|_| run()).find(|&sent| sent > 0);
        let sent = sent.expect("the server is always too late");
        assert!(sent < TOO_LATE, "{sent}");
    };
    thread::scope(|scope| {
        scope.spawn(|| check(&|| ask("status")));
        scope.spawn(|| check(&|| ask("terminate")));
        scope.spawn(|| check(&end_console));
    });
}

/// The rest of a pasted text would be commands for the shell on the host.
#[test]
fn a_connection_that_ends_while_the_user_pastes_leaves_nothing_for_the_shell() {
    // On a busy host, the text can have a gap that ends the wait too early.
    let is_empty = |is_refused: bool| {
        let server = Server::new();
        let mut console = Window::open(&server.socket, &[]);
        let mut client = server.accept(".OpenConsole\"");
        if !is_refused {
            client.write_all(OPENED.as_bytes()).unwrap();
            client.write_all(b"\0").unwrap();
            console.wait_for(WELCOME);
        }
        let mut window = console.window.as_ref().unwrap().try_clone().unwrap();
        // Over a slow network. Returns the longest gap.
        let paste = thread::spawn(move || {
            let (start, mut last) = (Instant::now(), Instant::now());
            let mut longest = Duration::ZERO;
            while start.elapsed() < Duration::from_millis(700) {
                window.write_all(b"rm important\r").unwrap();
                longest = longest.max(last.elapsed());
                last = Instant::now();
                thread::sleep(Duration::from_millis(90));
            }
            longest
        });
        if is_refused {
            thread::sleep(Duration::from_millis(200));
            let reply = "{\"error\":\"io.github.tjst-t.tivisor.vm0.ConsoleInUse\"}\0";
            client.write_all(reply.as_bytes()).unwrap();
            assert_eq!(console.end().0, 1);
        } else {
            client.read_exact(&mut [0; 5]).unwrap();
            fs::remove_file(&server.socket).unwrap();
            // It has not read everything, so the command gets an error instead of the end.
            drop(client);
            assert_eq!(console.end(), (0, ENDED.into()));
        }
        paste.join().unwrap() < Duration::from_millis(150) && console.unread() == 0
    };
    for is_refused in [false, true] {
        assert!((0..20).any(|_| is_empty(is_refused)), "{is_refused}");
    }
}

#[test]
fn the_output_that_comes_with_the_reply_is_filtered_like_the_rest() {
    let server = Server::new();
    let mut console = Window::open(&server.socket, &[]);
    // A question to the terminal, whose answer would be input.
    let mut client = server.open(b"one\x1b[6");
    client
        .write_all(b"n\x1b]0;title\x07two\x1b[c\x1b[1mthree")
        .unwrap();
    console.wait_for("onetwo\x1b[1mthree");
    console.type_keys(LEAVE);
    assert_eq!(console.end().0, 0);
}

#[test]
fn a_signal_or_an_idle_connection_changes_nothing_for_the_terminal() {
    for signal in [libc::SIGHUP, libc::SIGINT, libc::SIGQUIT, libc::SIGTERM] {
        let server = Server::new();
        let mut console = Window::open(&server.socket, &[]);
        let _client = server.open(b"");
        console.wait_for(WELCOME);
        assert!(console.cpu_time(Duration::from_millis(500)) < Duration::from_millis(100));
        console.signal(signal);
        assert_eq!(console.end(), (128 + signal, String::new()));
    }
}

const LEFT_EARLY: &str =
    "tivisor: left the console without waiting for the VM. This does not end the VM\n";

impl Window {
    /// Waits for the help. Returns `false` if the command has stopped waiting for the VMM before
    /// that, as it can on a busy host.
    fn shows_help(&mut self) -> bool {
        wait_until("the help", || {
            self.shown.count("stty rows 50 cols 200\r\n") > 0
                || self.process.try_wait().unwrap().is_some()
        });
        self.process.try_wait().unwrap().is_none()
    }
}

/// The command waits up to 10 s for the reply.
#[test]
fn the_user_need_not_wait_for_the_reply() {
    // On a busy host, those 10 s can be over before the test does something.
    let ends = |end: Option<libc::c_int>| {
        let server = Server::new();
        let start = Instant::now();
        let mut console = Window::open(&server.socket, &[]);
        let _client = server.accept(".OpenConsole\"");
        assert!(console.cpu_time(Duration::from_millis(300)) < Duration::from_millis(100));
        console.type_keys("lost\x1d?");
        if !console.shows_help() {
            return false;
        }
        let expected = match end {
            None => {
                console.type_keys(LEAVE);
                (0, LEFT_EARLY.into())
            }
            Some(signal) => {
                console.signal(signal);
                (128 + signal, String::new())
            }
        };
        let end = console.end();
        let is_early = start.elapsed() < Duration::from_secs(8);
        assert!(end == expected || !is_early, "{end:?}");
        is_early
    };
    for end in [None, Some(libc::SIGTERM), Some(libc::SIGHUP)] {
        assert!((0..10).any(|_| ends(end)), "{end:?}");
    }
}

/// Nobody takes the connection, so not even the request can be sent.
#[test]
fn the_user_need_not_wait_for_the_connection() {
    let is_early = || {
        let server = Server::new();
        // SAFETY: the call has no memory operand.
        assert_eq!(unsafe { libc::listen(server.listener.as_raw_fd(), 0) }, 0);
        let _first = UnixStream::connect(&server.socket).unwrap();
        let start = Instant::now();
        let mut console = Window::open(&server.socket, &[]);
        let is_changed = || settings(&console.tty).c_lflag & libc::ICANON == 0;
        wait_until("the command has the terminal", is_changed);
        console.type_keys(b"\x1d?");
        if !console.shows_help() {
            return false;
        }
        console.type_keys(LEAVE);
        let end = console.end();
        let is_early = start.elapsed() < Duration::from_secs(8);
        assert!(end == (0, LEFT_EARLY.into()) || !is_early, "{end:?}");
        is_early
    };
    assert!((0..10).any(|_| is_early()));
}

#[test]
fn the_guest_gets_what_was_typed_before_the_reply() {
    let server = Server::new();
    let mut console = Window::open(&server.socket, &[]);
    let mut client = server.accept(".OpenConsole\"");
    console.type_keys("ls\r\x1d");
    // It is shown when the command has read all of that.
    console.wait_for("stty rows");
    client.write_all(OPENED.as_bytes()).unwrap();
    client.write_all(b"\0").unwrap();
    // The first key was before the reply.
    console.wait_for(WELCOME);
    console.type_keys("\x1dx");
    let mut received = [0; 5];
    client.read_exact(&mut received).unwrap();
    assert_eq!(received, *b"ls\r\x1dx");
    console.type_keys(LEAVE);
    assert_eq!(console.end(), (0, LEFT.into()));
}

#[test]
fn a_reply_counts_although_the_command_was_stopped_for_a_long_time() {
    let server = Server::new();
    let mut console = Window::open(&server.socket, &[]);
    let mut client = server.accept(".OpenConsole\"");
    console.signal(libc::SIGSTOP);
    // The reply must not come before the command has really stopped.
    thread::sleep(Duration::from_millis(200));
    client.write_all(OPENED.as_bytes()).unwrap();
    client.write_all(b"\0").unwrap();
    // Longer than the command waits, and than it reads after that. That time only begins when the
    // command runs again.
    thread::sleep(Duration::from_millis(12_500));
    console.signal(libc::SIGCONT);
    console.wait_for(WELCOME);
    console.type_keys(LEAVE);
    assert_eq!(console.end().0, 0);
}

/// Whether the process waits and has seen all signals, or has ended.
fn is_idle(process: libc::pid_t) -> bool {
    let status = fs::read_to_string(format!("/proc/{process}/status")).unwrap_or_default();
    let field = |name| {
        let mut lines = status.lines();
        lines.find_map(|line| Some(line.strip_prefix(name)?.trim()))
    };
    match field("State:") {
        Some(state) if !state.starts_with('Z') => {
            state.starts_with('S') && field("ShdPnd:") == Some("0000000000000000")
        }
        _ => true,
    }
}

/// The shell of the window gets SIGHUP and passes it on, which can be later than the end of the
/// terminal.
#[test]
fn a_window_that_is_closed_ends_the_command_by_the_signal() {
    let code_after = |has_signal: bool| {
        let server = Server::new();
        let mut shell = Command::new("sh");
        // The command is in the group of the shell, so that nobody else sends it the signal.
        shell.args(["-c", r#"trap : HUP; "$0" "$@"; exit $?"#]);
        shell.arg(env!("CARGO_BIN_EXE_tivisor"));
        let mut console = Window::open_command(shell, &server.socket, &[]);
        let _client = server.open(b"");
        assert!(console.is_welcome());
        let shell = console.process.id();
        let children = fs::read_to_string(format!("/proc/{shell}/task/{shell}/children")).unwrap();
        let command: libc::pid_t = children.trim().parse().unwrap();
        drop(console.window.take());
        if has_signal {
            thread::sleep(Duration::from_millis(200));
            // The command waits for a signal that ends it, so these do not.
            for signal in [libc::SIGTSTP, libc::SIGCONT, libc::SIGHUP] {
                // SAFETY: the call has no memory operand. The command can only have ended just now.
                unsafe { libc::kill(command, signal) };
                // Before its end, the next one would have its usual effect.
                wait_until("the command waits again, or has ended", || is_idle(command));
            }
        }
        console.end_of_process().0
    };
    // A busy host can be later than the command waits.
    let is_ended_by_signal = |code| {
        assert!([1, 128 + libc::SIGHUP].contains(&code), "{code}");
        code != 1
    };
    assert!((0..10).any(|_| is_ended_by_signal(code_after(true))));
    assert_eq!(code_after(false), 1);
}

#[test]
fn a_reply_that_is_wrong_is_an_error() {
    let another = OPENED.replace("running", "\\u001b[31mred\\nline");
    let long = OPENED.replace("running", &"x".repeat(5000));
    for (reply, is_open) in [
        (&another[..], true),
        (&long, true),
        ("{}", false),
        (r#"{"parameters":{"instance":"0f"}}"#, false),
        (r#"{"error":"org.varlink.service.MethodNotFound"}"#, false),
    ] {
        let server = Server::new();
        let mut console = Window::open(&server.socket, &[]);
        let mut client = server.accept(".OpenConsole\"");
        client.write_all(reply.as_bytes()).unwrap();
        client.write_all(b"\0").unwrap();
        if is_open {
            console.wait_for("tivisor: the VM is ");
            assert_eq!(console.shown.count("\x1b[31m"), 0);
            assert_eq!(console.shown.count("x".repeat(41)), 0);
            console.type_keys(LEAVE);
            assert_eq!(console.end().0, 0);
        } else {
            let (code, text) = console.end();
            assert_eq!(code, 1, "{text}");
            assert!(text.starts_with("tivisor: error: "), "{text}");
        }
    }
}

#[test]
fn without_a_terminal_nobody_loses_the_console() {
    let server = Server::new();
    let output = Command::new(env!("CARGO_BIN_EXE_tivisor"))
        .args(["console", "--take-over", "--api"])
        .arg(&server.socket)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let text = String::from_utf8(output.stderr).unwrap();
    assert!(text.contains("must be a terminal"), "{text}");
    server.listener.set_nonblocking(true).unwrap();
    let error = server.listener.accept().unwrap_err();
    assert_eq!(error.kind(), ErrorKind::WouldBlock);
}

#[test]
fn a_socket_that_cannot_be_used_is_an_error() {
    let directory = Directory::for_sockets();
    let (code, text) = Window::open(&directory.0.join("api"), &[]).end();
    assert_eq!(code, 1);
    assert!(text.contains("No such file or directory"), "{text}");
    let file = directory.0.join("file");
    fs::write(&file, "").unwrap();
    fs::set_permissions(&file, PermissionsExt::from_mode(0o600)).unwrap();
    assert_eq!(Window::open(&file, &[]).end().0, 1);
}
