//! `tivisor run` and `tivisor restore` with `--ownership`, as processes.
//!
//! Whether a guest has run is never concluded from the exit code. Each guest writes a letter to its
//! serial port as soon as it runs, and one for each byte that it gets.
//!
//! The races are repeated a few times. The long versions are ignored, and these variables choose how
//! often they repeat them, and with which delays:
//!
//! ```text
//! TIVISOR_RACES=10000 TIVISOR_RACES_SEED=1 \\
//!     cargo test --release --test ownership_command -- --ignored --nocapture
//! ```

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use tivisor::api::client;
use tivisor::ownership::{Contents, FileStore, HostId, Record, RecordStore, Usage};
use tivisor::saved::SavedState;

#[macro_use]
mod common;
#[path = "common/boot.rs"]
mod boot;
#[path = "common/directory.rs"]
mod directory;
#[path = "common/pass.rs"]
mod pass;
#[path = "common/subscribe.rs"]
mod subscribe;
#[path = "common/unlocked.rs"]
mod unlocked;
use directory::Directory;
use subscribe::{is_listening, subscribe};

/// Only for something that has gone wrong, also on a busy host.
const TIMEOUT: Duration = Duration::from_secs(600);

// Prints "+" at its start, and a letter that counts them for each byte: "A" after the first one. So
// the output tells whether the guest begins or continues. Ctrl+D turns the power off, and Ctrl+X ends
// the guest with an error.
machine_code!(
    counting,
    "mov esp, 0x1fff000",
    "mov ebx, 0x41",
    "mov edx, 0x3f8",
    "mov al, 0x2b",
    "out dx, al",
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
    "cmp al, 24",
    "je 5f",
    "cmp al, 18",
    "je 6f",
    "mov al, bl",
    "out dx, al",
    "inc ebx",
    "jmp 1b",
    "3: mov edx, 0x605",
    "mov al, 0x20",
    "out dx, al",
    "4: hlt",
    "jmp 4b",
    "5: mov eax, 0xd0000000", // there is no RAM
    "jmp rax",
    "6: mov edx, 0xcf9",
    "mov al, 6",
    "out dx, al",
    "jmp 4b",
);
const RESET: &[u8] = b"\x12";
const POWER_OFF: &[u8] = b"\x04";
const FAIL: &[u8] = b"\x18";

#[track_caller]
fn wait_until(what: &str, mut is_true: impl FnMut() -> bool) {
    let start = Instant::now();
    while !is_true() {
        assert!(start.elapsed() < TIMEOUT, "not true in time: {what}");
        thread::sleep(Duration::from_millis(1));
    }
}

#[derive(Clone, Default)]
struct Bytes(Arc<Mutex<Vec<u8>>>);

impl Bytes {
    fn collect(&self, mut from: impl Read + Send + 'static) -> thread::JoinHandle<()> {
        let bytes = Arc::clone(&self.0);
        thread::spawn(move || {
            let mut data = [0; 4096];
            while let Ok(len @ 1..) = from.read(&mut data) {
                bytes.lock().unwrap().extend(&data[..len]);
            }
        })
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

/// The files of one VM.
struct Vm {
    directory: Directory,
}

impl Vm {
    fn new() -> Self {
        let directory = Directory::for_sockets();
        fs::write(directory.0.join("kernel"), boot::bzimage(counting())).unwrap();
        let vm = Self { directory };
        let (code, errors) = vm.create_record();
        assert_eq!((code, &*errors), (Some(0), ""));
        vm
    }

    fn create_record(&self) -> (Option<i32>, String) {
        run_to_end(tivisor("ownership").arg("create").arg(self.record_path()))
    }

    fn path(&self, name: &str) -> PathBuf {
        self.directory.0.join(name)
    }

    fn record_path(&self) -> PathBuf {
        self.path("record of the VM")
    }

    /// An empty one.
    fn disk(&self) -> PathBuf {
        let path = self.path("disk");
        if !path.exists() {
            fs::write(&path, vec![0; 1 << 20]).unwrap();
        }
        path
    }

    fn store(&self) -> FileStore {
        FileStore::open(&self.record_path()).unwrap()
    }

    fn record(&self) -> Contents {
        let record = self.store().read().unwrap();
        record.expect("the record stays there").contents().clone()
    }

    fn change_record(&self, change: impl FnOnce(&mut Contents)) {
        let old = self.store().read().unwrap().unwrap();
        let mut contents = old.contents().clone();
        change(&mut contents);
        let new = Record::new(contents).unwrap();
        self.store().replace(Some(old.revision()), &new).unwrap();
    }

    fn run(&self, claim: &str) -> Command {
        self.run_with(claim, 1, 64)
    }

    fn run_with(&self, claim: &str, cpus: u32, memory_mib: u32) -> Command {
        let mut command = tivisor("run");
        command.arg(format!("--cpus={cpus}"));
        command.arg(format!("--memory-mib={memory_mib}"));
        command.arg("--kernel").arg(self.path("kernel"));
        self.with_record(command, claim)
    }

    fn restore(&self, saved: &str, claim: &str) -> Command {
        let mut command = tivisor("restore");
        command.arg(self.path(saved));
        command.arg("--kernel").arg(self.path("kernel"));
        self.with_record(command, claim)
    }

    fn with_record(&self, mut command: Command, claim: &str) -> Command {
        command.arg("--ownership").arg(self.record_path());
        command.args(["--ownership-claim", claim]);
        command
    }

    /// The VM stays paused, or ends.
    #[track_caller]
    /// Returns the messages.
    fn save(&self, process: &Process, name: &str, ends: bool) -> String {
        let mut command = tivisor("save");
        command.arg(self.path(name)).arg("--api");
        command.arg(process.socket());
        if ends {
            command.arg("--terminate");
        }
        let (code, errors) = run_to_end(&mut command);
        assert_eq!(code, Some(0), "{errors}");
        errors
    }

    /// Fails if this runs a guest, or changes the record. Returns the messages.
    #[track_caller]
    fn is_refused(&self, command: Command, expected: &[&str]) -> String {
        let before = self.store().read().unwrap();
        let process = Process::start(command);
        let (code, output, errors) = process.wait();
        assert_eq!(code, Some(1), "{errors}");
        assert_eq!(output, "", "{errors}");
        for text in expected {
            assert!(errors.contains(text), "{text}: {errors}");
        }
        assert_eq!(self.store().read().unwrap(), before);
        errors
    }
}

fn tivisor(command: &str) -> Command {
    let mut tivisor = Command::new(env!("CARGO_BIN_EXE_tivisor"));
    tivisor.arg(command);
    tivisor
}

/// The exit code and the messages.
fn run_to_end(command: &mut Command) -> (Option<i32>, String) {
    let output = command.stdin(Stdio::null()).output().unwrap();
    let errors = String::from_utf8(output.stderr).unwrap();
    (output.status.code(), errors)
}

/// A process with a VM, which is killed at the end of the test.
struct Process {
    child: Child,
    output: Bytes,
    errors: Bytes,
    readers: Vec<thread::JoinHandle<()>>,
    directory: Directory,
    consoles: Mutex<Vec<UnixStream>>,
}

impl Process {
    fn start(command: Command) -> Self {
        Self::start_with_output(command, Bytes::default())
    }

    /// The output goes behind what is there already.
    fn start_with_output(mut command: Command, output: Bytes) -> Self {
        let directory = Directory::for_sockets();
        command.arg("--api").arg(directory.0.join("api"));
        command.stdin(Stdio::null());
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = command.spawn().unwrap();
        let errors = Bytes::default();
        let readers = vec![
            output.collect(child.stdout.take().unwrap()),
            errors.collect(child.stderr.take().unwrap()),
        ];
        Self {
            child,
            output,
            errors,
            readers,
            directory,
            consoles: Mutex::default(),
        }
    }

    fn socket(&self) -> PathBuf {
        self.directory.0.join("api")
    }

    /// Waits until the guest has sent this.
    #[track_caller]
    fn wait_for(&mut self, output: &str) {
        wait_until(output, || {
            if self.output.text() == output {
                return true;
            }
            let ended = self.child.try_wait().unwrap();
            assert!(ended.is_none(), "{ended:?}: {}", self.errors.text());
            false
        });
    }

    fn send(&self, bytes: &[u8]) {
        let start = Instant::now();
        let connection = loop {
            match client::open_console(&self.socket(), None, 0, true) {
                Ok(connection) => break connection,
                Err(e) => assert!(start.elapsed() < TIMEOUT, "{e:?}"),
            }
            thread::sleep(Duration::from_millis(1));
        };
        let mut stream = connection.stream;
        stream.set_nonblocking(false).unwrap();
        stream.set_write_timeout(None).unwrap();
        stream.write_all(bytes).unwrap();
        // The guest does not get what is still on its way when the connection ends.
        self.consoles.lock().unwrap().push(stream);
    }

    fn signal(&self, signal: libc::c_int) {
        let pid = self.child.id() as libc::pid_t;
        // SAFETY: the call has no memory operand, and the child was not waited for.
        assert_eq!(unsafe { libc::kill(pid, signal) }, 0);
    }

    /// Returns the exit code, the output of the guest, and the messages.
    #[track_caller]
    fn wait(mut self) -> (Option<i32>, String, String) {
        wait_until("the end", || self.child.try_wait().unwrap().is_some());
        for reader in self.readers.drain(..) {
            reader.join().unwrap();
        }
        let code = self.child.wait().unwrap().code();
        (code, self.output.text(), self.errors.text())
    }

    #[track_caller]
    fn turn_off(self) -> String {
        self.send(POWER_OFF);
        let (code, _, errors) = self.wait();
        assert_eq!(code, Some(0), "{errors}");
        errors
    }

    fn kill(mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

const NOT_VERIFIED: &str =
    "warning: the ownership record says that the VM was not stopped properly after its last start";
/// The rest is in the tests of the texts.
const NOT_FOUND: &str = "\ntivisor: hint: first check the path, and whether its file system is mounted. If this VM \
                         has run with an ownership record before, do not create another one";
const SAVED_LATER: &str =
    "warning: as soon as the guest runs, saved data of the VM from after its last";
const STILL_USABLE: &str = "it has not made saved data of the VM unusable";
const SET_BACK: &str = "First set the disks back to the moment of the save";

#[test]
fn a_record_is_only_created_once() {
    let vm = Vm::new();
    let path = vm.record_path();
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o700
    );
    let before = vm.record();
    assert_eq!(before.usage, Usage::Stopped);
    assert_eq!(before.owner.number, 1);
    assert_eq!(before.owner.host, HostId::of_this_host().unwrap());
    let other = Vm::new().record();
    assert_ne!(other.generation_id, before.generation_id);

    let (code, errors) = vm.create_record();
    assert_eq!(code, Some(1), "{errors}");
    assert!(errors.contains("each VM has one record"), "{errors}");
    assert_eq!(vm.record(), before);

    // Nor in a directory that somebody else has created.
    let empty = vm.path("empty");
    fs::create_dir(&empty).unwrap();
    let (code, _) = run_to_end(tivisor("ownership").arg("create").arg(&empty));
    assert_eq!(code, Some(1));
    assert_eq!(fs::read_dir(&empty).unwrap().count(), 0);
}

/// The output of `tivisor ownership show`, and its messages. It ends at once in any case.
fn show(directory: &Path) -> (Option<i32>, String, String) {
    let mut command = tivisor("ownership");
    command.arg("show").arg(directory);
    let mut process = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut code = None;
    wait_until("the command ends", || {
        code = process.try_wait().unwrap();
        code.is_some()
    });
    let output = process.wait_with_output().unwrap();
    let [text, errors] =
        [output.stdout, output.stderr].map(|bytes| String::from_utf8(bytes).unwrap());
    (code.unwrap().code(), text, errors)
}

#[test]
fn a_record_can_be_shown_at_any_time() {
    let vm = Vm::new();
    let path = vm.record_path();
    let line = |name: &str| {
        let before = vm.store().read().unwrap();
        let (code, text, errors) = show(&path);
        assert_eq!((code, &*errors), (Some(0), ""), "{text}");
        assert_eq!(vm.store().read().unwrap(), before);
        let line = text.lines().find_map(|line| line.strip_prefix(name));
        line.expect("the line exists").trim().to_owned()
    };
    let revision = vm.store().read().unwrap().unwrap().revision();
    assert_eq!(line("Revision:"), revision.to_string());
    assert_eq!(line("Usage:"), "stopped");
    assert_eq!(line("Host:"), "this");
    assert_eq!(line("Last saved VM:"), "none");

    let mut process = Process::start(vm.run("continues"));
    process.wait_for("+");
    assert_eq!(
        line("Usage:"),
        "in_use (the VM runs, or it was not stopped properly)"
    );
    let messages = vm.save(&process, "saved", true);
    let (code, _, errors) = process.wait();
    assert_eq!(code, Some(0), "{errors}");
    assert_eq!(line("Usage:"), "stopped");
    let id = vm.record().saved_state.unwrap();
    assert_eq!(line("Last saved VM:"), id.to_string());
    let shown = format!("The ID of the saved data is {id}. ");
    assert!(messages.contains(&shown), "{messages}");
}

/// Runs the example of the documentation as it is there. A VM that was not stopped properly, or about which
/// nothing is known, must not start by itself.
#[test]
fn the_check_before_an_automatic_start_only_accepts_a_stopped_vm() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/save-restore.md");
    let text = fs::read_to_string(path).unwrap();
    let blocks = text.split("```sh\n").skip(1);
    let blocks = blocks.filter_map(|rest| rest.split("```").next());
    let scripts: Vec<_> = blocks.filter(|block| block.contains("usage=")).collect();
    let [script] = scripts[..] else {
        panic!("{scripts:?}");
    };
    let vm = Vm::new();
    let directory = vm.path("check");
    fs::create_dir(&directory).unwrap();
    std::os::unix::fs::symlink(vm.record_path(), directory.join("vm1.ownership")).unwrap();
    let programs = vm.path("programs");
    fs::create_dir(&programs).unwrap();
    let program = programs.join("tivisor");
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_tivisor"), &program).unwrap();
    let path = format!("{}:/usr/bin:/bin", programs.display());
    let check = |expected: Option<&str>| {
        let mut shell = Command::new("/bin/sh");
        let command = format!("{script}\necho start");
        let output = shell
            .args(["-c", &command])
            .current_dir(&directory)
            .env("PATH", &path)
            .output()
            .unwrap();
        let errors = String::from_utf8(output.stderr).unwrap();
        let (code, text): (_, &[u8]) = match expected {
            None => (0, b"start\n"),
            Some(_) => (1, b""),
        };
        assert_eq!(output.status.code(), Some(code), "{errors}");
        assert_eq!(output.stdout, text, "{errors}");
        assert!(errors.contains(expected.unwrap_or_default()), "{errors}");
    };
    check(None);

    // Also if they are not complete.
    for name in ["state", "ram.partial"] {
        fs::create_dir(directory.join("vm1.saved")).unwrap();
        fs::write(directory.join("vm1.saved").join(name), "").unwrap();
        check(Some("look at vm1.saved first"));
        fs::remove_dir_all(directory.join("vm1.saved")).unwrap();
    }

    let mut process = Process::start(vm.run("continues"));
    process.wait_for("+");
    check(Some("look at the VM first"));
    process.kill();
    check(Some("look at the VM first"));
    // A start that has a user who knows more, and a proper end.
    let mut process = Process::start(vm.run("continues"));
    process.wait_for("+");
    process.turn_off();
    check(None);

    fs::remove_file(directory.join("vm1.ownership")).unwrap();
    check(Some("look at the VM first"));

    // A later version can have other words, and the command can fail after it has printed something.
    fs::remove_file(&program).unwrap();
    for (text, code) in [
        ("Usage:          stopping", 0),
        ("Usage:          (stopped)", 0),
        ("Stopped: stopped", 0),
        ("", 0),
        ("Usage:          stopped", 1),
    ] {
        let text = format!("#!/bin/sh\necho '{text}'\nexit {code}\n");
        fs::write(&program, text).unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        check(Some("look at the VM first"));
    }
    fs::write(&program, "#!/bin/sh\necho 'Usage:  stopped (by a user)'\n").unwrap();
    check(None);
}

/// The user of the VM can put anything there, and root can look at it.
#[test]
fn what_is_no_record_is_not_shown() {
    let vm = Vm::new();
    let path = vm.record_path();
    let record = path.join("record");
    let good = fs::read(&record).unwrap();
    let text = "\u{1b}[2JUsage: stopped";
    let fails = |path: &Path, expected: &str| {
        let (code, output, errors) = show(path);
        assert_eq!((code, &*output), (Some(1), ""), "{expected}: {errors}");
        assert!(errors.contains(expected), "{expected}: {errors}");
        assert!(!errors.contains('\u{1b}'), "{errors:?}");
        assert!(!errors.contains("Usage: stopped"), "{errors}");
    };
    fs::write(&record, text).unwrap();
    fails(&path, "not an ownership record");
    let mut damaged = good.clone();
    damaged[40] ^= 1;
    fs::write(&record, damaged).unwrap();
    fails(&path, "checksum");
    // Larger than the memory, and without its content on the disk.
    let huge = File::create(&record).unwrap();
    (&huge).write_all(&good).unwrap();
    huge.set_len(1 << 42).unwrap();
    fails(&path, "longer than");
    fs::remove_file(&record).unwrap();
    fails(&path, "no file record");
    fails(&path, NOT_FOUND);
    fails(&vm.path("missing"), NOT_FOUND);

    let other = vm.path("other");
    fs::write(&other, &good).unwrap();
    std::os::unix::fs::symlink(&other, &record).unwrap();
    fails(&path, "cannot read the ownership record");
    fs::remove_file(&record).unwrap();
    // Nobody ever writes to it.
    let fifo = |path: &Path| {
        let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: the name ends with a zero.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    };
    fifo(&record);
    fails(&path, "not a regular file");
    fs::remove_file(&record).unwrap();
    fs::create_dir(&record).unwrap();
    fails(&path, "not a regular file");
    let other = vm.path("fifo");
    fifo(&other);
    fails(&other, "Not a directory");
    fails(&vm.path("missing"), "No such file");
}

/// The machine ID must not leave the host, and neither its record nor its messages have it.
#[test]
fn nothing_shows_the_machine_id() {
    let vm = Vm::new();
    let id = fs::read_to_string("/etc/machine-id").unwrap();
    let id = id.trim_end();
    let bytes: Vec<u8> = (0..id.len() / 2)
        .map(|i| u8::from_str_radix(&id[2 * i..2 * i + 2], 16).unwrap())
        .collect();
    vm.change_record(|record| record.owner.host = HostId::new(b"elsewhere").unwrap());
    let errors = vm.is_refused(
        vm.run("continues"),
        &["the ownership record says that the VM belongs to another host"],
    );
    let record = fs::read(Vm::new().record_path().join("record"));
    let (_, output, _) = show(&vm.record_path());
    assert!(output.contains("Host:           other\n"), "{output}");
    let shown = [errors.into_bytes(), record.unwrap(), output.into_bytes()].concat();
    for form in [id.as_bytes(), &bytes] {
        assert!(!shown.windows(form.len()).any(|part| part == form));
    }
}

#[test]
fn a_vm_runs_only_once_at_a_time() {
    let vm = Vm::new();
    let id = vm.record().generation_id;
    let mut first = Process::start(vm.run("continues"));
    first.wait_for("+");
    let running = vm.record();
    assert_eq!(running.usage, Usage::InUse);
    assert_eq!(running.generation_id, id);
    for claim in ["continues", "rolled-back", "unknown"] {
        vm.is_refused(
            vm.run(claim),
            &["the VM is already running or starting on this host"],
        );
    }
    first.send(b"x");
    first.wait_for("+A");
    let errors = first.turn_off();
    assert!(!errors.contains("--ownership"), "{errors}");
    let stopped = vm.record();
    assert_eq!(stopped.usage, Usage::Stopped);
    assert_eq!(stopped.saved_state, None);

    // The same VM continues, and has the same VM Generation ID. That is not the case after a rollback.
    let mut next = Process::start(vm.run("continues"));
    next.wait_for("+");
    let errors = next.turn_off();
    assert!(!errors.contains(NOT_VERIFIED), "{errors}");
    assert_eq!(vm.record().generation_id, id);
    for claim in ["rolled-back", "unknown"] {
        let before = vm.record().generation_id;
        let mut next = Process::start(vm.run(claim));
        next.wait_for("+");
        let errors = next.turn_off();
        assert!(errors.contains("a new VM Generation ID"), "{errors}");
        assert_ne!(vm.record().generation_id, before);
    }
}

#[test]
fn a_killed_vm_starts_again_with_a_warning() {
    let vm = Vm::new();
    let id = vm.record().generation_id;
    let mut first = Process::start(vm.run("continues"));
    first.wait_for("+");
    first.kill();
    assert_eq!(vm.record().usage, Usage::InUse);
    let mut second = Process::start(vm.run("continues"));
    second.wait_for("+");
    let errors = second.turn_off();
    assert!(errors.contains(NOT_VERIFIED), "{errors}");
    // Nobody has recorded whether it was saved in between.
    assert!(errors.contains(SAVED_LATER), "{errors}");
    assert!(!errors.contains(STILL_USABLE), "{errors}");
    assert_eq!(vm.record().usage, Usage::Stopped);
    assert_eq!(vm.record().generation_id, id);
}

/// Each way in which somebody can end a VM.
#[test]
fn every_end_that_somebody_wants_is_a_stop() {
    let vm = Vm::new();
    for (code, end) in [
        (
            143,
            &(|p: &Process| p.signal(libc::SIGTERM)) as &dyn Fn(&Process),
        ),
        (130, &|p| p.signal(libc::SIGINT)),
        (0, &|p| client::terminate(&p.socket(), None, None).unwrap()),
        (0, &|p| p.send(POWER_OFF)),
    ] {
        let mut process = Process::start(vm.run("continues"));
        process.wait_for("+");
        end(&process);
        let (found, _, errors) = process.wait();
        assert_eq!(found, Some(code), "{errors}");
        assert!(!errors.contains(NOT_VERIFIED), "{errors}");
        assert_eq!(vm.record().usage, Usage::Stopped, "{errors}");
    }
}

#[test]
fn a_vm_that_fails_is_not_recorded_as_stopped() {
    let vm = Vm::new();
    let mut process = Process::start(vm.run("continues"));
    process.wait_for("+");
    process.send(FAIL);
    let (code, _, errors) = process.wait();
    assert_eq!(code, Some(3), "{errors}");
    assert!(errors.contains("was not stopped properly"), "{errors}");
    assert_eq!(vm.record().usage, Usage::InUse);
}

/// The guest has run, so this is a failure. But nothing uses the disk any more.
#[test]
fn a_reset_without_enough_threads_is_a_failure() {
    let vm = Vm::new();
    let run = || {
        let mut command = vm.run("continues");
        command.arg("--disk").arg(vm.disk());
        command
    };
    let mut process = Process::start(run());
    process.wait_for("+");
    let none = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    let id = process.child.id() as libc::pid_t;
    // SAFETY: the pointer is valid, and the old limit is not wanted.
    let result = unsafe { libc::prlimit(id, libc::RLIMIT_NPROC, &none, std::ptr::null_mut()) };
    assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
    process.send(RESET);
    let (code, _, errors) = process.wait();
    assert_eq!(code, Some(3), "{errors}");
    assert!(errors.contains("cannot create the thread `"), "{errors}");
    assert!(errors.contains("(`RLIMIT_NPROC`)"), "{errors}");
    assert_eq!(vm.record().usage, Usage::InUse);
    // The disk is not locked.
    let mut next = Process::start(run());
    next.wait_for("+");
    next.turn_off();
}

/// Nothing has run, so the user can correct the mistake and use the same command again.
#[test]
fn a_vm_that_cannot_start_leaves_the_record_as_it_was() {
    let vm = Vm::new();
    let kernel = fs::read(vm.path("kernel")).unwrap();
    fs::write(vm.path("kernel"), b"this is no kernel").unwrap();
    vm.is_refused(vm.run("continues"), &["cannot start the VM"]);
    fs::write(vm.path("kernel"), kernel).unwrap();
    Process::start(vm.run("continues")).turn_off();
}

/// The user must not delete saved data only because of an attempt that has not run the guest.
#[test]
fn a_vm_that_cannot_start_does_not_make_its_saved_data_useless() {
    const GIB: u64 = 1 << 30;
    let vm = Vm::new();
    let mut first = Process::start(vm.run("continues"));
    first.wait_for("+");
    first.send(b"x");
    first.wait_for("+A");
    vm.save(&first, "saved", false);
    first.kill();
    assert_eq!(vm.record().usage, Usage::InUse);

    // Before the record has changed: there are not enough addresses for the RAM.
    let mut command = vm.run_with("continues", 1, 8192);
    limit_addresses(&mut command, 4 * GIB);
    let expected = ["Cannot allocate memory", SAVED_LATER, STILL_USABLE];
    vm.is_refused(command, &expected);
    // After that: not all vCPUs get their threads. The arguments are as in `tests/run.rs`.
    let mut command = vm.run_with("continues", 255, 64);
    command.env("RUST_MIN_STACK", GIB.to_string());
    command.env("MALLOC_ARENA_MAX", "1");
    limit_addresses(&mut command, 20 * GIB + GIB / 2);
    let before = vm.record();
    let (code, output, errors) = Process::start(command).wait();
    assert_eq!((code, &*output), (Some(1), ""), "{errors}");
    for text in ["cannot start a thread", SAVED_LATER, STILL_USABLE] {
        assert!(errors.contains(text), "{text}: {errors}");
    }
    assert_eq!(vm.record(), before);

    let mut restored = Process::start(vm.restore("saved", "rolled-back"));
    restored.send(b"x");
    restored.wait_for("B");
    restored.turn_off();
}

/// The same if somebody ends it early, also when there is no VM yet: the warning about the saved data
/// comes long before the guest could run.
#[test]
fn a_vm_that_is_ended_early_does_not_make_its_saved_data_useless() {
    let vm = Vm::new();
    let mut first = Process::start(vm.run("continues"));
    first.wait_for("+");
    first.kill();
    let before = vm.record();
    assert_eq!(before.usage, Usage::InUse);
    for by_signal in [true, false] {
        for delay in [0, 0, 0, 5, 50, 300] {
            let mut command = vm.run_with("continues", 64, 64);
            command.arg("--paused");
            let process = Process::start(command);
            wait_until("the warning", || {
                process.errors.text().contains(SAVED_LATER)
            });
            thread::sleep(Duration::from_millis(delay));
            let code = if by_signal {
                process.signal(libc::SIGTERM);
                143
            } else {
                let mut terminate = tivisor("terminate");
                let (code, errors) = run_to_end(terminate.arg("--api").arg(process.socket()));
                assert_eq!(code, Some(0), "{errors}");
                0
            };
            let (result, output, errors) = process.wait();
            assert_eq!((result, &*output), (Some(code), ""), "{delay} {errors}");
            assert_eq!(errors.matches(STILL_USABLE).count(), 1, "{delay} {errors}");
            assert_eq!(vm.record(), before);
        }
    }
}

fn limit_addresses(command: &mut Command, bytes: u64) {
    let limit = libc::rlimit {
        rlim_cur: bytes,
        rlim_max: bytes,
    };
    // SAFETY: the function only makes one system call, which is allowed after a fork, and the
    // pointer is valid.
    unsafe {
        command.pre_exec(move || match libc::setrlimit(libc::RLIMIT_AS, &limit) {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        })
    };
}

/// The main purpose: the memory of a guest continues once, also if the first one has ended long ago.
#[test]
fn saved_data_continue_only_once() {
    let vm = Vm::new();
    let mut first = Process::start(vm.run("continues"));
    first.wait_for("+");
    first.send(b"x");
    first.wait_for("+A");
    let id = vm.record().generation_id;
    vm.save(&first, "saved", true);
    let (code, _, errors) = first.wait();
    assert_eq!(code, Some(0), "{errors}");
    let stopped = vm.record();
    assert_eq!(stopped.usage, Usage::Stopped);
    let saved = stopped.saved_state.expect("nothing has run since the save");

    // A start without the memory would lose it.
    for claim in ["continues", "unknown"] {
        let errors = vm.is_refused(vm.run(claim), &[&saved.to_string()]);
        let continues = errors.find("tivisor restore").unwrap();
        let gives_up = errors.find("--ownership-claim rolled-back").unwrap();
        assert!(continues < gives_up, "{errors}");
        let loss = &errors[gives_up..];
        assert!(
            loss.contains("the memory of the guest is then lost"),
            "{errors}"
        );
        assert!(
            loss.contains("cannot be used with these disks any more"),
            "{errors}"
        );
    }

    let mut second = Process::start(vm.restore("saved", "continues"));
    second.send(b"x");
    second.wait_for("B");
    let running = vm.record();
    assert_eq!((running.usage, running.saved_state), (Usage::InUse, None));
    assert_ne!(running.generation_id, id);
    for claim in ["continues", "rolled-back"] {
        let expected = ["the VM is already running or starting on this host"];
        vm.is_refused(vm.restore("saved", claim), &expected);
    }
    let errors = second.turn_off();
    let shown: String = running
        .generation_id
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert!(
        errors.contains(&format!("VM Generation ID is {shown}")),
        "{errors}"
    );

    // It has ended properly, but the memory does not fit to its disks any more.
    let errors = vm.is_refused(
        vm.restore("saved", "continues"),
        &["it has run after they were saved", SET_BACK],
    );
    assert!(
        errors.find(SET_BACK) < errors.find("rolled-back"),
        "{errors}"
    );

    // Somebody says that the disks are from the save.
    let mut third = Process::start(vm.restore("saved", "rolled-back"));
    third.send(b"x");
    third.wait_for("B");
    third.kill();
    // Nobody knows whether it ran after a save.
    let expected = [
        "was not stopped properly",
        "it can have run after",
        SET_BACK,
    ];
    vm.is_refused(vm.restore("saved", "continues"), &expected);
    let mut fourth = Process::start(vm.restore("saved", "rolled-back"));
    fourth.send(b"x");
    fourth.wait_for("B");
    let errors = fourth.turn_off();
    assert!(errors.contains(NOT_VERIFIED), "{errors}");
    // Its saved data are the ones that it uses.
    assert!(!errors.contains(SAVED_LATER), "{errors}");
}

/// Waits until `status` contains this.
#[track_caller]
fn wait_for_status(process: &Process, expected: &str) {
    wait_until(expected, || {
        let mut command = tivisor("status");
        command.arg("--api").arg(process.socket()).arg("--json");
        let output = command.stdin(Stdio::null()).output().unwrap();
        String::from_utf8_lossy(&output.stdout).contains(expected)
    });
}

/// Nothing has used the saved data then, so the record still allows the next restore.
#[test]
fn a_restored_vm_that_waits_can_be_restored_again() {
    const PREPARED: &str = r#""state":"prepared""#;
    // For the start of the process.
    const LIMIT: Duration = Duration::from_secs(5);
    let vm = Vm::new();
    let mut first = Process::start(vm.run("continues"));
    first.wait_for("+");
    first.send(b"x");
    first.wait_for("+A");
    vm.save(&first, "saved", true);
    let saved_at = Instant::now();
    assert_eq!(first.wait().0, Some(0));
    let before = vm.store().read().unwrap();
    let restore = |more: &[&str]| {
        let before = vm.store().read().unwrap();
        let mut command = vm.restore("saved", "continues");
        command.arg("--paused").args(more);
        let process = Process::start(command);
        wait_for_status(&process, PREPARED);
        assert_eq!(vm.store().read().unwrap(), before);
        process
    };

    // The guest cannot be asked, and has nothing to write.
    let waiting = restore(&[]);
    // The lock is there although the record does not show the VM.
    vm.is_refused(
        vm.restore("saved", "continues"),
        &["the VM is already running or starting on this host"],
    );
    waiting.signal(libc::SIGTERM);
    let (code, output, errors) = waiting.wait();
    assert_eq!((code, &*output), (Some(143), ""), "{errors}");
    assert_eq!(vm.store().read().unwrap(), before);

    // The time until somebody resumes it counts too.
    let limit = (saved_at.elapsed() + LIMIT).as_secs();
    let max = limit.to_string();
    let too_late = restore(&["--time=real", "--max-stopped-seconds", &max]);
    thread::sleep(Duration::from_secs(limit + 1).saturating_sub(saved_at.elapsed()));
    let (code, errors) = run_to_end(tivisor("resume").arg("--api").arg(too_late.socket()));
    assert_eq!(code, Some(1), "{errors}");
    assert!(errors.contains("StartFailed"), "{errors}");
    let (code, output, errors) = too_late.wait();
    assert_eq!((code, &*output), (Some(1), ""), "{errors}");
    // It was written before the time was known, and then taken back.
    let taken_back = vm.store().read().unwrap().unwrap();
    let before = before.unwrap();
    assert_eq!(taken_back.contents(), before.contents());
    assert_ne!(taken_back.revision(), before.revision());

    let mut last = restore(&[]);
    let (code, errors) = run_to_end(tivisor("resume").arg("--api").arg(last.socket()));
    assert_eq!(code, Some(0), "{errors}");
    let running = vm.record();
    assert_eq!((running.usage, running.saved_state), (Usage::InUse, None));
    last.send(b"x");
    last.wait_for("B");

    // If the user has set the disks back for the older data, and these do not continue, the record still
    // accepts the newer ones, which do not fit. If the user has forgotten that, only the newer ones do.
    vm.save(&last, "newer", true);
    let errors = last.wait().2;
    let ids = ["saved", "newer"].map(|name| {
        let state = File::open(vm.path(name).join("state")).unwrap();
        SavedState::read_from_file(&state).unwrap().id
    });
    assert_eq!(vm.record().saved_state, Some(ids[1]), "{errors}");
    let warning = |moment| {
        let last = ids[1];
        format!(
            "had the saved data with the ID {last} as the last ones. If the disks are from {moment}"
        )
    };
    let other = warning("the moment of the saved data that this tivisor restore was given");
    let kernel = fs::read(vm.path("kernel")).unwrap();
    for name in ["saved", "newer"] {
        let mut command = vm.restore(name, "rolled-back");
        command.arg("--paused");
        let process = Process::start(command);
        wait_for_status(&process, PREPARED);
        process.signal(libc::SIGTERM);
        let (code, _, errors) = process.wait();
        assert_eq!(code, Some(143), "{errors}");
        assert_eq!(errors.contains(&other), name == "saved", "{errors}");
        // The kernel is only looked at after the record.
        fs::write(vm.path("kernel"), b"").unwrap();
        let errors = vm.is_refused(vm.restore(name, "rolled-back"), &["is empty"]);
        assert_eq!(errors.contains(&other), name == "saved", "{errors}");
        fs::write(vm.path("kernel"), &kernel).unwrap();
        assert_eq!(vm.record().saved_state, Some(ids[1]));
    }
    // Also if the saved data were given up.
    let mut command = vm.run("rolled-back");
    command.arg("--paused");
    let process = Process::start(command);
    wait_for_status(&process, r#""state":"paused""#);
    process.signal(libc::SIGTERM);
    let (code, _, errors) = process.wait();
    assert_eq!(code, Some(143), "{errors}");
    assert!(errors.contains(&warning("an earlier moment")), "{errors}");
    assert_eq!(vm.record().saved_state, Some(ids[1]));
}

/// It has run nothing, but its saved data are the only ones with its state. If the record did not have
/// them, it would refuse them.
#[test]
fn a_vm_that_was_saved_before_it_ran_continues_from_that() {
    let vm = Vm::new();
    let mut command = vm.run("continues");
    command.arg("--paused").arg("--disk").arg(vm.disk());
    let waiting = Process::start(command);
    wait_for_status(&waiting, r#""state":"paused""#);
    vm.save(&waiting, "saved", true);
    let (code, output, errors) = waiting.wait();
    assert_eq!((code, &*output), (Some(0), ""), "{errors}");
    let state = File::open(vm.path("saved").join("state")).unwrap();
    let id = SavedState::read_from_file(&state).unwrap().id;
    let record = vm.record();
    let expected = (Usage::Stopped, Some(id));
    assert_eq!((record.usage, record.saved_state), expected, "{errors}");

    let mut command = vm.restore("saved", "continues");
    command.arg("--disk").arg(vm.disk());
    let mut restored = Process::start(command);
    // The guest begins only now.
    restored.wait_for("+");
    restored.send(b"x");
    restored.wait_for("+A");
    restored.turn_off();
    let record = vm.record();
    let expected = (Usage::Stopped, None);
    assert_eq!((record.usage, record.saved_state), expected);
}

/// With `--failure-timeout`, the operator decides what happens after a failure.
#[test]
fn a_vm_that_has_failed_waits_for_the_operator() {
    let vm = Vm::new();
    let disk = vm.disk();
    let run = |mut command: Command| {
        command.arg("--disk").arg(&disk);
        command
    };
    let mut command = run(vm.run("continues"));
    command.arg("--failure-timeout=3600");
    let mut process = Process::start(command);
    process.wait_for("+");
    process.send(FAIL);
    wait_for_status(&process, r#""state":"failed""#);
    // The operator can still reset the VM, so nobody else may use what belongs to it.
    vm.is_refused(
        run(vm.run("continues")),
        &["the VM is already running or starting on this host"],
    );
    let mut without_record = tivisor("run");
    without_record.args(["--cpus", "1", "--memory-mib", "64", "--kernel"]);
    without_record.arg(vm.path("kernel"));
    let errors = vm.is_refused(run(without_record), &["cannot"]);
    assert!(errors.contains(disk.to_str().unwrap()), "{errors}");
    // Only the RAM of a VM that works can continue.
    let mut save = tivisor("save");
    save.arg(vm.path("saved"))
        .arg("--api")
        .arg(process.socket());
    let (code, errors) = run_to_end(&mut save);
    assert_eq!(code, Some(1), "{errors}");
    assert!(!vm.path("saved").join("state").exists());
    let (code, errors) = run_to_end(tivisor("reset").arg("--api").arg(process.socket()));
    assert_eq!(code, Some(0), "{errors}");
    process.wait_for("++");
    process.send(FAIL);
    wait_for_status(&process, r#""state":"failed""#);
    let (code, errors) = run_to_end(tivisor("terminate").arg("--api").arg(process.socket()));
    assert_eq!(code, Some(0), "{errors}");
    // The end is wanted, but the reason for it is still the failure.
    let (code, _, errors) = process.wait();
    assert_eq!(code, Some(3), "{errors}");
    let message = "the VM has failed, and waits up to 3600 seconds";
    assert_eq!(errors.matches(message).count(), 2, "{errors}");
    assert_eq!(vm.record().usage, Usage::InUse);

    // A service manager sends this, and kills the process if it takes much longer than usual.
    let mut command = run(vm.run("continues"));
    command.arg("--failure-timeout=604800");
    let mut process = Process::start(command);
    process.wait_for("+");
    process.send(FAIL);
    wait_for_status(&process, r#""state":"failed""#);
    let start = Instant::now();
    process.signal(libc::SIGTERM);
    let (code, _, errors) = process.wait();
    assert_eq!(code, Some(3), "{errors}");
    assert!(start.elapsed() < Duration::from_secs(60), "{errors}");
}

/// Who gives the memory up, does that for ever.
#[test]
fn saved_data_that_were_given_up_do_not_continue() {
    let vm = Vm::new();
    let mut first = Process::start(vm.run("continues"));
    first.wait_for("+");
    vm.save(&first, "saved", true);
    first.wait();
    let mut second = Process::start(vm.run("rolled-back"));
    second.wait_for("+");
    second.turn_off();
    vm.is_refused(vm.restore("saved", "continues"), &[SET_BACK]);
}

/// Only a save with which the VM has ended has its last state.
#[test]
fn a_vm_that_continues_after_a_save_makes_it_useless() {
    let vm = Vm::new();
    let mut process = Process::start(vm.run("continues"));
    process.wait_for("+");
    vm.save(&process, "old", false);
    let (code, errors) = run_to_end(tivisor("resume").arg("--api").arg(process.socket()));
    assert_eq!(code, Some(0), "{errors}");
    process.send(b"x");
    process.wait_for("+A");
    process.turn_off();
    assert_eq!(vm.record().saved_state, None);
    vm.is_refused(
        vm.restore("old", "continues"),
        &["it has run after they were saved", SET_BACK],
    );

    // Of several saves, only the last one counts.
    let mut process = Process::start(vm.run("continues"));
    process.wait_for("+");
    vm.save(&process, "older", false);
    let (code, errors) = run_to_end(tivisor("resume").arg("--api").arg(process.socket()));
    assert_eq!(code, Some(0), "{errors}");
    process.send(b"x");
    process.wait_for("+A");
    vm.save(&process, "newer", false);
    // It is paused, so the guest is not asked.
    process.signal(libc::SIGTERM);
    let (code, _, errors) = process.wait();
    assert_eq!(code, Some(143), "{errors}");
    vm.is_refused(
        vm.restore("older", "continues"),
        &["use tivisor restore with the directory of those saved data"],
    );
    let mut restored = Process::start(vm.restore("newer", "continues"));
    restored.send(b"x");
    restored.wait_for("B");
}

/// `keep` is for a VM that moves, so the value in the record and the one in the memory are the same.
#[test]
fn the_vm_generation_id_can_stay_the_same() {
    let vm = Vm::new();
    let mut first = Process::start(vm.run("continues"));
    first.wait_for("+");
    vm.save(&first, "saved", true);
    first.wait();
    let id = vm.record().generation_id;
    let mut command = vm.restore("saved", "continues");
    command.args(["--generation-id", "keep"]);
    let mut second = Process::start(command);
    second.send(b"x");
    second.wait_for("A");
    let shown: String = id.iter().map(|b| format!("{b:02x}")).collect();
    let errors = second.turn_off();
    assert!(
        errors.contains(&format!("VM Generation ID is {shown}")),
        "{errors}"
    );
    assert_eq!(vm.record().generation_id, id);
}

/// The state of a running VM is in the process, and not in the record.
#[test]
fn a_vm_does_not_need_its_record_while_it_runs() {
    let vm = Vm::new();
    let mut process = Process::start(vm.run("continues"));
    process.wait_for("+");
    let path = vm.record_path().join("record");
    fs::remove_file(&path).unwrap();
    process.send(b"x");
    process.wait_for("+A");
    // The directory still has the lock.
    let (code, output, errors) = Process::start(vm.run("continues")).wait();
    assert_eq!((code, &*output), (Some(1), ""), "{errors}");
    assert!(
        errors.contains("the VM is already running or starting on this host"),
        "{errors}"
    );
    let errors = process.turn_off();
    assert!(errors.contains("warning: --ownership"), "{errors}");
    assert!(!path.exists());
}

/// The record of a VM that somebody else keeps for a moment, but not for longer than the process waits
/// for it.
struct Held {
    lock: File,
    since: Instant,
}

impl Held {
    fn new(vm: &Vm) -> Self {
        let lock = File::open(vm.record_path().join("lock")).unwrap();
        lock.try_lock().unwrap();
        Self {
            lock,
            since: Instant::now(),
        }
    }

    /// Whether the process must still wait after another second. Otherwise, the computer was too busy to
    /// tell anything.
    fn is_early_after_a_second(&self, events: &Bytes) -> bool {
        thread::sleep(Duration::from_secs(1));
        let text = events.text();
        // After the look, or it can have ended between the two.
        let is_early = self.since.elapsed() < Duration::from_secs(5);
        assert!(!is_early || !text.contains(ENDED), "{text}");
        is_early
    }

    /// The same when the process can have it.
    fn end(self) -> bool {
        self.lock.unlock().unwrap();
        self.since.elapsed() < Duration::from_secs(5)
    }
}

/// Somebody else who changes the record does not end. The process waits for a time, and then ends as
/// it would have ended without a record.
#[test]
fn the_end_does_not_wait_forever_for_the_record() {
    let vm = Vm::new();
    let mut process = Process::start(vm.run("continues"));
    process.wait_for("+");
    let other = File::open(vm.record_path().join("lock")).unwrap();
    other.try_lock().unwrap();
    let start = Instant::now();
    let errors = process.turn_off();
    assert!(start.elapsed() >= Duration::from_secs(5), "{errors}");
    assert!(errors.contains("does not end"), "{errors}");
    assert_eq!(vm.record().usage, Usage::InUse);
    other.unlock().unwrap();

    // A signal does not make this shorter, or the record would say something else than what a client
    // has been told. It counts as the end by the guest, which was first.
    let waits = || {
        let mut process = Process::start(vm.run("continues"));
        process.wait_for("+");
        let events = events_of(&process.socket());
        let held = Held::new(&vm);
        process.send(POWER_OFF);
        wait_for_status(&process, r#""activity":"ending""#);
        process.signal(libc::SIGTERM);
        if !held.is_early_after_a_second(&events) || !held.end() {
            process.kill();
            return false;
        }
        let (code, _, errors) = process.wait();
        assert_eq!(code, Some(0), "{errors}");
        assert_eq!(vm.record().usage, Usage::Stopped);
        wait_until("the last event", || events.text().contains(ENDED));
        true
    };
    assert!((0..10).any(|_| waits()), "the computer is too busy");
}

/// The same if a further signal ends the VM, and not the main thread.
#[test]
fn the_last_event_waits_for_the_record_after_a_second_signal() {
    let vm = Vm::new();
    let disk = vm.disk();
    let waits = || {
        // The guest does not react to the power button, and gets time because of the disk.
        let mut command = vm.run("continues");
        command.arg("--disk").arg(&disk);
        let mut process = Process::start(command);
        process.wait_for("+");
        let events = events_of(&process.socket());
        process.signal(libc::SIGTERM);
        wait_until("the request", || events.text().contains("shutting_down"));
        let held = Held::new(&vm);
        process.signal(libc::SIGINT);
        if !held.is_early_after_a_second(&events) || !held.end() {
            process.kill();
            return false;
        }
        wait_until("the last event", || events.text().contains(ENDED));
        assert_eq!(vm.record().usage, Usage::Stopped);
        let (code, _, errors) = process.wait();
        assert_eq!(code, Some(143), "{errors}");
        assert_eq!(events.text().matches("SIGTERM ended the VM").count(), 1);
        true
    };
    assert!((0..10).any(|_| waits()), "the computer is too busy");
}

// Sends more than the process keeps, and turns the power off.
machine_code!(
    talkative,
    "mov edx, 0x3f8",
    "mov ecx, 1000000",
    "mov al, 0x61",
    "1: out dx, al",
    "dec ecx",
    "jnz 1b",
    "mov edx, 0x605",
    "mov al, 0x20",
    "out dx, al",
    "2: hlt",
    "jmp 2b",
);

/// The first process still waits for somebody who reads the output of its guest.
#[test]
fn after_the_last_event_the_vm_can_start_again() {
    let vm = Vm::new();
    let run = || {
        let mut command = vm.run("continues");
        command.arg("--disk").arg(vm.disk());
        command
    };
    let second = run();
    fs::write(vm.path("talkative"), boot::bzimage(talkative())).unwrap();
    let mut first = tivisor("run");
    first.args(["--cpus", "1", "--memory-mib", "64", "--kernel"]);
    first.arg(vm.path("talkative")).arg("--disk").arg(vm.disk());
    first.arg("--api").arg(vm.path("api"));
    let mut first = vm.with_record(first, "continues");
    first.stdin(Stdio::null()).stderr(Stdio::null());
    let mut first = first.stdout(Stdio::piped()).spawn().unwrap();
    wait_until("the API", || is_listening(&vm.path("api")));
    let events = events_of(&vm.path("api"));
    wait_until("the last event", || events.text().contains(ENDED));
    let mut second = Process::start(second);
    second.wait_for("+");
    // Otherwise, this has tested nothing.
    assert!(first.try_wait().unwrap().is_none());
    first.kill().unwrap();
    first.wait().unwrap();
}

/// Whoever has started the VM can keep the disk open. Then the disk stays locked after the last event, and
/// only the same open file can be used again. The record is not wrong because of that.
#[test]
fn the_next_vm_can_use_the_same_open_disk() {
    let vm = Vm::new();
    let disk = File::options()
        .read(true)
        .write(true)
        .open(vm.disk())
        .unwrap();
    let with_disk = |mut command: Command| {
        command.args(["--disk-with", "fd=970"]);
        pass::pass(&mut command, &disk, 970);
        command
    };
    let mut first = Process::start(with_disk(vm.run("continues")));
    first.wait_for("+");
    let events = events_of(&first.socket());
    first.send(b"a");
    first.wait_for("+A");
    vm.save(&first, "saved", true);
    wait_until("the last event", || events.text().contains(ENDED));
    let (code, _, errors) = first.wait();
    assert_eq!(code, Some(0), "{errors}");
    assert!(!errors.contains("warning: --ownership"), "{errors}");

    let mut by_path = vm.restore("saved", "continues");
    by_path.arg("--disk").arg(vm.disk());
    vm.is_refused(by_path, &["somebody else uses it"]);
    let mut second = Process::start(with_disk(vm.restore("saved", "continues")));
    wait_for_status(&second, "running");
    second.send(b"a");
    second.wait_for("B");
    second.turn_off();
    // The saved data were used, and nobody has the disk open now.
    let mut third = with_disk(vm.restore("saved", "continues"));
    third.stdin(Stdio::null());
    vm.is_refused(third, &["--ownership"]);
    drop(disk);
    unlocked::wait_until_unlocked(&File::options().write(true).open(vm.disk()).unwrap());
    let mut last = vm.run("continues");
    last.arg("--disk").arg(vm.disk());
    let mut last = Process::start(last);
    last.wait_for("+");
    last.turn_off();
}

const ENDED: &str = r#""kind":"ended""#;

/// What happens from now on.
fn events_of(socket: &Path) -> Bytes {
    let events = Bytes::default();
    events.collect(subscribe(socket));
    events
}

#[test]
fn wrong_arguments_are_mistakes_of_the_user() {
    let vm = Vm::new();
    let with = |mut command: Command, arguments: &[&str]| {
        command.args(arguments);
        command
    };
    let without_claim = {
        let mut command = tivisor("run");
        command.args(["--cpus", "1", "--memory-mib", "64", "--kernel", "k"]);
        command
    };
    for (mut command, expected) in [
        (vm.run("yes"), "is continues, rolled-back or unknown"),
        // Only for a VM that keeps its UEFI variables.
        (vm.run("discards-saved"), "only for tivisor run with"),
        (
            vm.restore("saved", "discards-saved"),
            "only for tivisor run with",
        ),
        (
            vm.restore("saved", "unknown"),
            "no --ownership-claim unknown",
        ),
        (
            with(without_claim, &["--ownership", "d"]),
            "needs --ownership-claim",
        ),
        (
            with(
                vm.restore("saved", "rolled-back"),
                &["--generation-id", "keep"],
            ),
            "only possible with --ownership-claim continues",
        ),
    ] {
        let (code, errors) = run_to_end(&mut command);
        assert_eq!(code, Some(2), "{errors}");
        assert!(errors.contains(expected), "{expected}: {errors}");
    }
    let mut command = tivisor("run");
    command.args(["--cpus", "1", "--memory-mib", "64", "--kernel", "k"]);
    command.args(["--ownership-claim", "continues"]);
    let (code, errors) = run_to_end(&mut command);
    assert_eq!(code, Some(2));
    assert!(
        errors.contains("--ownership-claim needs --ownership"),
        "{errors}"
    );

    // There is no record, which is never taken for a new VM.
    fs::remove_file(vm.record_path().join("record")).unwrap();
    let (code, output, errors) = Process::start(vm.run("continues")).wait();
    assert_eq!((code, &*output), (Some(1), ""), "{errors}");
    assert!(errors.contains(NOT_FOUND), "{errors}");
    fs::remove_dir_all(vm.record_path()).unwrap();
    let (code, _, errors) = Process::start(vm.run("continues")).wait();
    assert_eq!(code, Some(1));
    assert!(errors.contains(NOT_FOUND), "{errors}");
}

/// Whoever runs the command can have got the path from somebody else.
#[test]
fn no_message_has_the_control_characters_of_a_path() {
    let vm = Vm::new();
    let mut process = Process::start(vm.run("continues"));
    process.wait_for("+");
    vm.save(&process, "saved", true);
    drop(process);
    let path = vm.path("a\u{1b}[2Jb");
    let ownership = |arguments: &[&str]| {
        let mut command = tivisor("ownership");
        command.arg(arguments[0]).arg(&path);
        command.args(&arguments[1..]);
        command
    };
    let with_path = |mut command: Command| {
        command.arg("--ownership").arg(&path);
        command.args(["--ownership-claim", "continues"]);
        command
    };
    let (revision, generation) = (
        "0".repeat(32),
        format!("{0}:{1}-{1}:01{0}{0}", "1".repeat(32), "0".repeat(15) + "1"),
    );
    let mut restore = tivisor("restore");
    restore.arg(vm.path("saved"));
    restore.arg("--kernel").arg(vm.path("kernel"));
    let mut run = tivisor("run");
    run.args(["--cpus=1", "--memory-mib=64"]);
    run.arg("--kernel").arg(vm.path("kernel"));
    let set = [
        "set-variables",
        "--revision",
        &revision,
        "--to",
        &generation,
    ];
    for mut command in [
        with_path(run),
        with_path(restore),
        ownership(&["show"]),
        ownership(&set),
    ] {
        let (code, errors) = run_to_end(&mut command);
        assert_eq!(code, Some(1), "{errors:?}");
        assert!(errors.contains(NOT_FOUND), "{errors:?}");
        assert!(errors.contains(r"a\u{1b}[2Jb"), "{errors:?}");
        assert!(!errors.contains('\u{1b}'), "{errors:?}");
    }
    // It is there already, without a record.
    fs::create_dir(&path).unwrap();
    let (code, errors) = run_to_end(&mut ownership(&["create"]));
    assert_eq!(code, Some(1), "{errors:?}");
    assert!(!errors.contains('\u{1b}'), "{errors:?}");
    let advice = "If there is no file record in it, perhaps its file system is not mounted. Only if you are \
                  certain that the VM never had a record, create it in another directory. \
                  If its record is lost, first read \"If the record is not found\" in \
                  docs/save-restore.md\n";
    assert!(errors.ends_with(advice), "{errors:?}");
}

#[test]
fn the_help_does_not_tell_to_replace_a_missing_record() {
    let help = |command: &str, name: &[&str]| {
        let output = tivisor(command).args(name).arg("--help").output().unwrap();
        let text = String::from_utf8(output.stdout).unwrap();
        let words: Vec<_> = text.split_whitespace().collect();
        words.join(" ")
    };
    let text = help("run", &[]);
    let expected = "ownership create creates it, once for each VM, while it is stopped and not saved. Never create it \
                    again only because it is not found: it may be on a file system that is not mounted, or \
                    on another host.";
    assert!(text.contains(expected), "{text}");
    // Both places say the same.
    let text = help("ownership", &["create"]);
    let expected = "Create the ownership record of a VM, for the argument --ownership of run and restore: \
                    once for each VM, while it is stopped, not saved, and cannot run on another host.";
    assert!(text.contains(expected), "{text}");
}

// Prints the same letter for ever, also when it continues after a save.
macro_rules! repeating {
    ($name:ident, $first:literal) => {
        machine_code!(
            $name,
            $first,
            "mov edx, 0x3f8",
            "out dx, al",
            "mov ecx, 20000",
            "2: pause",
            "dec ecx",
            "jnz 2b",
            "jmp 1b",
        );
    };
}
repeating!(only_a, "1: mov al, 0x61");
repeating!(only_b, "1: mov al, 0x62");

/// A number from the environment.
fn setting(name: &str, default: u64) -> u64 {
    std::env::var(name).map_or(default, |value| {
        value.parse().unwrap_or_else(|e| panic!("{name}: {e}"))
    })
}

/// The delays of a test, which are other ones each time unless somebody has chosen them.
struct Delays(u64);

impl Delays {
    fn new() -> Self {
        let time = std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos() as u64;
        let seed = setting("TIVISOR_RACES_SEED", time % 1_000_000_007);
        println!("TIVISOR_RACES_SEED={seed}");
        Self(seed)
    }

    fn below(&mut self, end: u64) -> u64 {
        // SplitMix64.
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut x = self.0;
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        (x ^ (x >> 31)) % end
    }

    fn wait(&mut self, longest: Duration) {
        thread::sleep(Duration::from_micros(
            self.below(longest.as_micros() as u64),
        ));
    }
}

/// Starts the commands almost at the same time, and waits until all of them have run a guest or have
/// ended. Nobody ends one that runs. Returns those that run, and checks the others.
fn start_together(commands: Vec<Command>, delays: &mut Delays) -> Vec<Process> {
    let mut processes = Vec::new();
    for command in commands {
        processes.push(Process::start(command));
        // Up to the time that such a process needs for its start.
        if delays.below(2) == 0 {
            delays.wait(Duration::from_millis(30));
        }
    }
    let mut running = Vec::new();
    for mut process in processes {
        wait_until("a guest runs or the process has ended", || {
            !process.output.text().is_empty() || process.child.try_wait().unwrap().is_some()
        });
        if process.child.try_wait().unwrap().is_none() {
            running.push(process);
            continue;
        }
        let (code, output, errors) = process.wait();
        assert_eq!((code, &*output), (Some(1), ""), "{errors}");
        assert!(
            errors.contains("the VM is already running or starting on this host"),
            "{errors}"
        );
    }
    running
}

fn race_runs(count: u64) {
    let vm = Vm::new();
    fs::write(vm.path("kernel"), boot::bzimage(only_a())).unwrap();
    let mut delays = Delays::new();
    let mut last = vm.record();
    for i in 0..count {
        let commands = (0..2).map(|_| vm.run("continues")).collect();
        let mut running = start_together(commands, &mut delays);
        assert_eq!(running.len(), 1, "round {i}");
        assert_eq!(vm.record().usage, Usage::InUse);
        let winner = running.pop().unwrap();
        match delays.below(2) {
            0 => winner.kill(),
            _ => {
                winner.signal(libc::SIGTERM);
                assert_eq!(winner.wait().0, Some(143));
                assert_eq!(vm.record().usage, Usage::Stopped);
            }
        }
        last.usage = vm.record().usage;
        assert_eq!(vm.record(), last);
    }
}

/// Of two commands, one runs the VM, and the other one never runs a guest.
#[test]
fn of_two_runs_only_one_has_a_guest() {
    race_runs(20);
}

#[test]
#[ignore = "takes minutes"]
fn of_two_runs_only_one_has_a_guest_in_many_races() {
    race_runs(setting("TIVISOR_RACES", 1000));
}

/// Saves a VM with this guest. Returns what the record says then.
fn save_and_end(vm: &Vm, code: &[u8]) -> Contents {
    fs::write(vm.path("kernel"), boot::bzimage(code)).unwrap();
    let process = Process::start(vm.run("continues"));
    wait_until("the guest runs", || !process.output.text().is_empty());
    vm.save(&process, "saved", true);
    let (code, _, errors) = process.wait();
    assert_eq!(code, Some(0), "{errors}");
    let record = vm.record();
    assert!(record.saved_state.is_some());
    record
}

fn race_restores(count: u64) {
    let vm = Vm::new();
    let saved = save_and_end(&vm, only_a());
    let mut delays = Delays::new();
    for i in 0..count {
        let commands = (0..2).map(|_| vm.restore("saved", "continues")).collect();
        let running = start_together(commands, &mut delays);
        assert_eq!(running.len(), 1, "round {i}");
        running.into_iter().for_each(Process::kill);
        // Also later, the data are not used again.
        if i < 3 {
            vm.is_refused(vm.restore("saved", "continues"), &[SET_BACK]);
        }
        vm.change_record(|record| record.clone_from(&saved));
    }
}

#[test]
fn of_two_restores_only_one_has_a_guest() {
    race_restores(20);
}

#[test]
#[ignore = "takes minutes"]
fn of_two_restores_only_one_has_a_guest_in_many_races() {
    race_restores(setting("TIVISOR_RACES", 1000));
}

/// Until the record says that the VM is in use, a restore can be ended and repeated. From then on,
/// the saved data count as used.
#[test]
fn a_restore_that_is_ended_early_can_be_repeated() {
    let vm = Vm::new();
    let saved = save_and_end(&vm, only_a());
    let mut delays = Delays::new();
    let (mut before, mut after) = (0, 0);
    let start = Instant::now();
    while before < 10 || after < 10 {
        assert!(start.elapsed() < TIMEOUT, "{before} {after}");
        let process = Process::start(vm.restore("saved", "continues"));
        // The process accepts connections before it reads the saved data.
        wait_until("the API", || is_listening(&process.socket()));
        delays.wait(Duration::from_millis([1, 200][usize::from(before >= 10)]));
        process.signal(libc::SIGTERM);
        let (code, output, errors) = process.wait();
        assert!([None, Some(143)].contains(&code), "{code:?} {errors}");
        let record = vm.record();
        if record == saved {
            assert_eq!(output, "", "{errors}");
            before += 1;
            continue;
        }
        assert_eq!((record.usage, record.saved_state), (Usage::Stopped, None));
        after += 1;
        if after == 1 {
            vm.is_refused(vm.restore("saved", "continues"), &[SET_BACK]);
        }
        vm.change_record(|record| record.clone_from(&saved));
    }
    let restored = Process::start(vm.restore("saved", "continues"));
    wait_until("the guest runs", || !restored.output.text().is_empty());
}

/// How a race with an end went.
#[derive(Debug, Default)]
struct Ways {
    both_ran: u64,
    only_first: u64,
    only_second: u64,
    none: u64,
}

/// The first process ends at any moment, also while it starts or ends, and the second one starts at
/// any moment. `with_saved` is for two restores of the same data, of which only one may run.
fn race_ends(count: u64, with_saved: bool) {
    let vm = Vm::new();
    let saved = with_saved.then(|| save_and_end(&vm, only_a()));
    fs::write(vm.path("kernel"), boot::bzimage(only_a())).unwrap();
    fs::write(vm.path("second"), boot::bzimage(only_b())).unwrap();
    let mut delays = Delays::new();
    let mut ways = Ways::default();
    for i in 0..count {
        if let Some(saved) = &saved {
            vm.change_record(|record| record.clone_from(saved));
        }
        let command = || match with_saved {
            true => vm.restore("saved", "continues"),
            false => vm.run("continues"),
        };
        let mut other = tivisor("run");
        other.args(["--cpus", "1", "--memory-mib", "64", "--kernel"]);
        other.arg(vm.path("second"));
        let other = match with_saved {
            true => command(),
            false => vm.with_record(other, "continues"),
        };
        let is_killed = delays.below(2) == 0;
        let all = Bytes::default();
        let first = Process::start_with_output(command(), all.clone());
        // The delays are from the start, and the process needs less time for that.
        let (end, start) = (delays.below(120), delays.below(160));
        let sleep = |ms: u64| thread::sleep(Duration::from_millis(ms));
        let end_first = || {
            // In the same order as the output, so a guest that is not in it yet had not run.
            all.0.lock().unwrap().push(b'E');
            first.signal(if is_killed {
                libc::SIGKILL
            } else {
                libc::SIGTERM
            });
        };
        let start_second = |other| match with_saved {
            true => Process::start(other),
            false => Process::start_with_output(other, all.clone()),
        };
        let mut second;
        if end < start {
            sleep(end);
            end_first();
            sleep(start - end);
            second = start_second(other);
        } else {
            sleep(start);
            second = start_second(other);
            sleep(end - start);
            end_first();
        }
        let (code, first_output, first_errors) = first.wait();
        wait_until("the second one runs or has ended", || {
            let runs = match with_saved {
                true => !second.output.text().is_empty(),
                false => second.output.text().contains('b'),
            };
            runs || second.child.try_wait().unwrap().is_some()
        });
        second.child.kill().unwrap();
        let (_, second_output, second_errors) = second.wait();
        let text = format!("round {i}: {first_output}\n{first_errors}{second_errors}");
        assert!(
            [None, Some(143), Some(1)].contains(&code),
            "{code:?} {text}"
        );
        let (first_ran, second_ran) = match with_saved {
            true => (first_output.contains('a'), !second_output.is_empty()),
            false => (first_output.contains('a'), second_output.contains('b')),
        };
        if with_saved {
            assert!(!(first_ran && second_ran), "{text}");
        } else if first_ran && second_ran {
            let shared = all.text();
            let begin = shared.find('b').unwrap();
            assert!(shared.find('E').unwrap() < begin, "{text}{shared}");
            // Who ends without a signal can still have output on its way.
            let last = shared.rfind('a').unwrap();
            assert!(!is_killed || last < begin, "{text}{shared}");
        }
        match (first_ran, second_ran) {
            (true, true) => ways.both_ran += 1,
            (true, false) => ways.only_first += 1,
            (false, true) => ways.only_second += 1,
            (false, false) => ways.none += 1,
        }
        // Whatever has happened, the record can be read.
        assert_eq!(vm.record().owner.number, 1);
    }
    println!("{ways:?}");
    if count >= 100 {
        // Otherwise the delays do not fit to this host, and the test tells nothing.
        assert!(ways.only_first > 0 && ways.only_second > 0, "{ways:?}");
        assert_eq!(ways.both_ran > 0, !with_saved, "{ways:?}");
    }
}

#[test]
fn a_vm_that_ends_and_one_that_starts_never_run_together() {
    race_ends(20, false);
}

#[test]
#[ignore = "takes minutes"]
fn a_vm_that_ends_and_one_that_starts_never_run_together_in_many_races() {
    race_ends(setting("TIVISOR_RACES", 1000), false);
}

#[test]
fn saved_data_do_not_continue_twice_if_the_first_one_ends() {
    race_ends(20, true);
}

#[test]
#[ignore = "takes minutes"]
fn saved_data_do_not_continue_twice_if_the_first_one_ends_in_many_races() {
    race_ends(setting("TIVISOR_RACES", 1000), true);
}

/// The save has succeeded, but the record does not say so, for example because the VMM was killed
/// before it could write that. Then nobody knows whether the VM has run after the save.
#[test]
fn a_save_that_the_record_does_not_have_needs_the_disks_of_the_save() {
    let vm = Vm::new();
    let mut process = Process::start(vm.run("continues"));
    process.wait_for("+");
    let other = File::open(vm.record_path().join("lock")).unwrap();
    other.try_lock().unwrap();
    // The process ends later, but the command does not wait for that, and still knows the result.
    let start = Instant::now();
    vm.save(&process, "saved", true);
    let (code, _, errors) = process.wait();
    assert!(start.elapsed() >= Duration::from_secs(5), "{errors}");
    assert_eq!(code, Some(0), "{errors}");
    other.unlock().unwrap();
    let record = vm.record();
    assert_eq!((record.usage, record.saved_state), (Usage::InUse, None));
    // The user can find out which data are meant, also if there are others.
    let state = File::open(vm.path("saved").join("state")).unwrap();
    let id = SavedState::read_from_file(&state).unwrap().id;
    let advice =
        format!("The disks still fit to the saved data with the ID {id}, and not to those");
    assert!(errors.contains(&advice), "{errors}");
    let path = vm.path("saved");
    let shown = format!("the saved VM in {path:?} has the ID {id}");
    let expected = [
        &*shown,
        "was not stopped properly",
        "it can have run after",
        SET_BACK,
        "A copy from later does not fit if the VM has run in between",
    ];
    vm.is_refused(vm.restore("saved", "continues"), &expected);
    let mut restored = Process::start(vm.restore("saved", "rolled-back"));
    restored.send(b"x");
    restored.wait_for("A");
}

/// Lets the host refuse the signal that stops a vCPU, as the settings of a container can.
fn without_signals(mut command: Command) -> Command {
    let instruction = |code: u32, jf, k| libc::sock_filter {
        code: code as u16,
        jt: 0,
        jf,
        k,
    };
    // The number of the call is at the start of `seccomp_data`, and the lower half of the third
    // argument at 32.
    let load = libc::BPF_LD | libc::BPF_W | libc::BPF_ABS;
    let equal = libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K;
    let ret = libc::BPF_RET | libc::BPF_K;
    let program = [
        instruction(load, 0, 0),
        instruction(equal, 3, libc::SYS_tgkill as u32),
        instruction(load, 0, 32),
        instruction(equal, 1, libc::SIGUSR1 as u32),
        instruction(ret, 0, libc::SECCOMP_RET_ERRNO | libc::EPERM as u32),
        instruction(ret, 0, libc::SECCOMP_RET_ALLOW),
    ];
    // SAFETY: the function only makes system calls, which are allowed after a fork.
    unsafe {
        command.pre_exec(move || {
            let program = libc::sock_fprog {
                len: program.len() as u16,
                filter: program.as_ptr().cast_mut(),
            };
            let (mode, address) = (libc::SECCOMP_MODE_FILTER, &raw const program);
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0_u64, 0_u64, 0_u64) != 0
                || libc::prctl(libc::PR_SET_SECCOMP, mode, address) != 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        })
    };
    command
}

/// Such a VM could not be paused, and would not end in time.
#[test]
fn without_signals_to_the_vcpus_nothing_starts_or_changes() {
    let vm = Vm::new();
    let disk = vm.disk();
    let with_disk = |mut command: Command| {
        command.arg("--disk").arg(&disk);
        command
    };
    let refused = |mut command: Command| {
        let expected = [
            "cannot send signals to the vCPUs",
            "Operation not permitted",
            "check its security settings",
        ];
        let before = fs::read(&disk).unwrap();
        for isolation in ["on", "off"] {
            // This option cannot be there twice.
            let mut again = Command::new(command.get_program());
            again.args(command.get_args());
            again.args(["--isolation", isolation]);
            vm.is_refused(without_signals(again), &expected);
        }
        assert!(fs::read(&disk).unwrap() == before);
        command.stdin(Stdio::null());
        command
    };

    let mut process = Process::start(refused(with_disk(vm.run("continues"))));
    process.wait_for("+");
    process.send(b"x");
    process.wait_for("+A");
    vm.save(&process, "saved", true);
    assert_eq!(process.wait().0, Some(0));

    // The record would refuse the saved VM if the attempts had used it.
    let mut process = Process::start(refused(with_disk(vm.restore("saved", "continues"))));
    process.send(b"x");
    process.wait_for("B");
    process.turn_off();
}
