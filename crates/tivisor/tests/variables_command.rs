//! `tivisor run` with `--variables-with`, as a process: how it starts and ends, and what the ownership
//! record says then (7.2 in `docs/spec/03-firmware-boot/06-variable-service.md`, and 10.1 in
//! `docs/spec/02-management-api/02-vmm-socket.md`).
//!
//! `variable_peer.rs` plays the process with the UEFI variables, so that it can refuse, say nothing or
//! go away at every moment. The tests of `tivisor-variables` use the real one.
//!
//! [`restore`] is the same for `tivisor restore` (7.3), and [`renewal`] for a reset after a failure.
//!
//! Whether a guest has run is never concluded from the exit code. The guest writes a letter to its serial
//! port as soon as it runs.

use std::ffi::OsStr;
use std::fs;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use tivisor::api::client;
use tivisor::ownership::{Contents, FileStore, Generation, Record, RecordStore, Revision, Usage};
use tivisor_common::sha256::sha256;
use tivisor_common::variables::{Note, Opened, Outcome, Refusal, Reply, Request};

#[macro_use]
mod common;
#[path = "common/directory.rs"]
mod directory;
#[path = "common/pass.rs"]
mod pass;
#[path = "variables_command/renewal.rs"]
mod renewal;
#[path = "variables_command/restore.rs"]
mod restore;
#[path = "common/subscribe.rs"]
mod subscribe;
#[path = "../../tivisor-common/tests/common/variable_peer.rs"]
#[allow(dead_code, reason = "other tests need the rest")]
mod variable_peer;
use directory::Directory;
use pass::pass;
use subscribe::subscribe;
use variable_peer::{Service, Step, Usual, generation, pair};

/// Only for something that has gone wrong, also on a busy host.
const TIMEOUT: Duration = Duration::from_secs(300);
/// The number of the connection in the new process.
const CONNECTION: i32 = 950;

// It starts in real mode. It prints "+" at its start. Ctrl+D turns the power off, and "r" resets the VM.
// After "p", it prints dots all the time, so that the output tells whether it runs after a restore.
machine_code!(
    firmware,
    ".code16",
    "cli",
    "xor bx, bx",
    "mov dx, 0x3f8",
    "mov al, 0x2b",
    "out dx, al",
    "1: test bl, bl",
    "jz 5f",
    "dec cx",
    "jnz 5f",
    "mov cx, 0x1000",
    "mov dx, 0x3f8",
    "mov al, 0x2e",
    "out dx, al",
    "5: mov dx, 0x3fd",
    "in al, dx",
    "test al, 1",
    "jnz 2f",
    "pause",
    "jmp 1b",
    "2: mov dx, 0x3f8",
    "in al, dx",
    "cmp al, 4",
    "je 3f",
    "cmp al, 0x70",
    "jne 6f",
    "mov bl, 1",
    "mov cx, 1",
    "jmp 1b",
    "6: cmp al, 0x72",
    "jne 1b",
    "mov al, 0xfe",
    "out 0x64, al",
    "jmp 4f",
    "3: mov dx, 0x605",
    "mov al, 0x20",
    "out dx, al",
    "4: hlt",
    "jmp 4b",
);

/// An image of 4 MiB with this code at its reset vector.
fn image() -> Vec<u8> {
    const LAST_64_KIB: usize = 0x3f_0000;
    let mut image = vec![0xf4; 0x40_0000];
    let code = firmware();
    image[LAST_64_KIB + 0xf000..][..code.len()].copy_from_slice(code);
    // A jump to 0xf000.
    image[LAST_64_KIB + 0xfff0..][..3].copy_from_slice(&[0xe9, 0x0d, 0xf0]);
    image
}

/// What `scripts/build-firmware.sh` writes about an image, with the version that TiVisor knows.
fn information(kind: &str, image: &[u8]) -> String {
    let script = include_str!("../../../scripts/build-firmware.sh");
    let source = script.lines().find_map(|line| line.strip_prefix("commit="));
    let source = source
        .expect("the script has the commit of EDK II")
        .trim_matches('"');
    let options = "-D SECURE_BOOT_ENABLE=TRUE -D NETWORK_ISCSI_ENABLE=FALSE \
                   --pcd gEfiMdeModulePkgTokenSpaceGuid.PcdConOutColumn=80 \
                   --pcd gEfiMdeModulePkgTokenSpaceGuid.PcdConOutRow=25 \
                   -D QEMU_PV_VARS=TRUE -D TPM2_ENABLE=TRUE -D TPM1_ENABLE=FALSE \
                   -D SMM_REQUIRE=FALSE -D STANDALONE_MM_ENABLE=FALSE";
    let hash: String = sha256(image).iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "tivisor-firmware-info 1\nkind {kind}\nedk2 {source}\noptions {options}\nsha256 {hash}\n"
    )
}

#[track_caller]
fn wait_until(what: &str, mut is_true: impl FnMut() -> bool) {
    let start = Instant::now();
    while !is_true() {
        assert!(start.elapsed() < TIMEOUT, "not true in time: {what}");
        thread::sleep(Duration::from_millis(1));
    }
}

fn tivisor(arguments: &[&dyn AsRef<OsStr>]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_tivisor"));
    command.args(arguments);
    command.stdin(Stdio::null());
    command
}

/// The exit code, the output and the messages.
#[track_caller]
fn run_to_end(command: &mut Command) -> (i32, String, String) {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let child = command.spawn().unwrap();
    let id = child.id() as libc::pid_t;
    let (sender, result) = channel();
    thread::spawn(move || sender.send(child.wait_with_output()));
    let output = result.recv_timeout(TIMEOUT).unwrap_or_else(|_| {
        // SAFETY: the call has no memory operand. Nobody has waited for the process yet.
        unsafe { libc::kill(id, libc::SIGKILL) };
        panic!("it does not end");
    });
    let output = output.unwrap();
    let text = |bytes| String::from_utf8(bytes).unwrap();
    let code = output.status.code().expect("it was not killed");
    (code, text(output.stdout), text(output.stderr))
}

#[derive(Clone, Default)]
struct Bytes(Arc<Mutex<Vec<u8>>>);

impl Bytes {
    fn collect(&self, mut from: impl Read + Send + 'static) -> thread::JoinHandle<()> {
        let bytes = self.clone();
        thread::spawn(move || {
            let mut data = [0; 4096];
            while let Ok(len @ 1..) = from.read(&mut data) {
                bytes.0.lock().unwrap().extend(&data[..len]);
            }
        })
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

/// The files of one VM. Its record has the generation 1 of [`variable_peer`].
struct Vm(Directory);

impl Vm {
    fn new() -> Self {
        let vm = Self(Directory::for_sockets());
        let image = image();
        fs::write(vm.path("image"), &image).unwrap();
        fs::write(vm.path("image.info"), information("variables", &image)).unwrap();
        fs::write(vm.path("disk"), [0; 4096]).unwrap();
        let generation = generation(1).to_string();
        let mut create = tivisor(&[&"ownership", &"create", &vm.path("record")]);
        create.arg("--variables").arg(generation);
        assert_eq!(run_to_end(&mut create), (0, String::new(), String::new()));
        vm
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.0.join(name)
    }

    fn record(&self) -> Record {
        let store = FileStore::open(&self.path("record")).unwrap();
        store.read().unwrap().expect("the record stays there")
    }

    fn change_record(&self, change: impl FnOnce(&mut Contents)) -> Revision {
        let old = self.record();
        let mut contents = old.contents().clone();
        change(&mut contents);
        let new = Record::new(contents).unwrap();
        let store = FileStore::open(&self.path("record")).unwrap();
        store.replace(Some(old.revision()), &new).unwrap();
        new.revision()
    }

    /// Without the connection.
    fn command(&self, claim: &str) -> Command {
        let mut command = tivisor(&[&"run", &"--cpus=1", &"--memory-mib=256"]);
        command.arg("--firmware").arg(self.path("image"));
        command.arg("--disk").arg(self.path("disk"));
        command.arg("--ownership").arg(self.path("record"));
        command.args(["--ownership-claim", claim]);
        command.arg("--api").arg(self.path("api"));
        command
    }

    fn start(&self, mut command: Command, script: Script) -> Process {
        let (own, other) = pair();
        command.arg(format!("--variables-with=fd={CONNECTION}"));
        pass(&mut command, &other, CONNECTION);
        let service = Service::start(own, false, script);
        let mut process = Process::start(&mut command, self.path("api"));
        process.service = Some(service);
        process
    }
}

/// A process with a VM, which is killed at the end of the test.
struct Process {
    child: Child,
    output: Bytes,
    errors: Bytes,
    readers: Vec<thread::JoinHandle<()>>,
    socket: PathBuf,
    service: Option<Service>,
    consoles: Vec<UnixStream>,
}

impl Process {
    fn start(command: &mut Command, socket: PathBuf) -> Self {
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = command.spawn().unwrap();
        let (output, errors) = (Bytes::default(), Bytes::default());
        let readers = vec![
            output.collect(child.stdout.take().unwrap()),
            errors.collect(child.stderr.take().unwrap()),
        ];
        Self {
            child,
            output,
            errors,
            readers,
            socket,
            service: None,
            consoles: Vec::new(),
        }
    }

    #[track_caller]
    fn wait_for_output(&mut self, text: &str) {
        wait_until(text, || {
            if self.output.text() == text {
                return true;
            }
            let ended = self.child.try_wait().unwrap();
            assert!(ended.is_none(), "{ended:?}: {}", self.errors.text());
            false
        });
    }

    #[track_caller]
    fn wait_for_message(&self, text: &str) {
        wait_until(text, || self.errors.text().contains(text));
    }

    /// From this message on, the VM can be saved and resumed.
    #[track_caller]
    fn wait_until_paused(&self) {
        self.wait_for_message("the VM waits for tivisor resume");
    }

    #[track_caller]
    fn send(&mut self, bytes: &[u8]) {
        let connection = loop {
            match client::open_console(&self.socket, None, 0, true) {
                Ok(connection) => break connection,
                Err(e) => assert!(self.child.try_wait().unwrap().is_none(), "{e:?}"),
            }
            thread::sleep(Duration::from_millis(1));
        };
        let mut stream = connection.stream;
        stream.set_nonblocking(false).unwrap();
        stream.set_write_timeout(None).unwrap();
        stream.write_all(bytes).unwrap();
        self.consoles.push(stream);
    }

    fn signal(&self, signal: libc::c_int) {
        let pid = self.child.id() as libc::pid_t;
        // SAFETY: the call has no memory operand, and the child was not waited for.
        assert_eq!(unsafe { libc::kill(pid, signal) }, 0);
    }

    /// The exit code of a command for this VM, and its messages.
    fn ask(&self, command: &str) -> (i32, String) {
        let mut command = tivisor(&[&command, &"--api", &self.socket]);
        let (code, _, errors) = run_to_end(&mut command);
        (code, errors)
    }

    #[track_caller]
    fn wait_for_api(&self) {
        wait_until("the API", || self.ask("status").0 == 0);
    }

    /// Waits until the VMM has decided that the VM ends, or has ended.
    #[track_caller]
    fn wait_until_it_ends_soon(&mut self) {
        wait_until("the decision to end", || {
            if self.child.try_wait().unwrap().is_some() {
                return true;
            }
            let mut command = tivisor(&[&"status", &"--api", &self.socket]);
            let (_, status, _) = run_to_end(&mut command);
            let mut values = status.lines().filter_map(|line| line.split_once(':'));
            // Between the two, the VM can be gone at any time.
            values.any(|(name, value)| {
                [("Activity", "ending"), ("State", "ended")].contains(&(name, value.trim()))
            })
        });
    }

    #[track_caller]
    fn wait_for_end(&mut self) {
        wait_until("the end", || self.child.try_wait().unwrap().is_some());
        // The last messages can still be in the pipe.
        for reader in self.readers.drain(..) {
            reader.join().unwrap();
        }
    }

    /// The exit code, the output of the guest, the messages, and the requests to the other process.
    #[track_caller]
    fn wait(mut self) -> (i32, String, String, Vec<Request>) {
        self.wait_for_end();
        let errors = self.errors.text();
        let code = self.child.wait().unwrap().code();
        let code = code.unwrap_or_else(|| panic!("it was killed: {errors}"));
        let requests = self.service.take().map(|service| service.end().1);
        (
            code,
            self.output.text(),
            errors,
            requests.unwrap_or_default(),
        )
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

type Script = Box<dyn FnMut(&Request, u64) -> Vec<Step> + Send>;

/// What the other process does instead of the usual answer to one kind of request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fault {
    None,
    /// It says that nothing has changed.
    Refuses,
    Ends,
    /// It answers when the test says so, or when the process has ended.
    Waits,
    /// It ends when the test says so, without an answer.
    EndsLater,
    /// Only for the last request.
    Tells(Told),
}
use Fault::{Ends, EndsLater, Refuses, Waits};

/// Which generation the last answer has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Told {
    Later,
    Earlier,
    OtherStore,
    OtherHash,
    Nothing,
}

/// Before the generation of the start.
fn earlier() -> Generation {
    let mut earlier = generation(1);
    earlier.number.sequence = 0;
    earlier
}

/// What the other process says to the user with these answers.
const PREPARED: &str = "a note about the preparation";
const ACTIVATED: &str = "a note about the activation";
const REASON: &str = "the reason of the test";

/// The script, what it waits for, and the names of the requests when they come.
fn script(at: &'static str, fault: Fault) -> (Script, Sender<()>, Receiver<&'static str>) {
    script_with(generation(1), at, fault)
}

/// The same for a store whose newest variables are these.
fn script_with(
    newest: Generation,
    at: &'static str,
    fault: Fault,
) -> (Script, Sender<()>, Receiver<&'static str>) {
    let (go_on, waits) = channel();
    let mut waits = Some(waits);
    let (reached, moments) = channel();
    let mut usual = Usual {
        generation: newest,
        ..Usual::default()
    };
    let script = move |request: &Request, _: u64| {
        let name = name(request);
        let _ = reached.send(name);
        let mut answer = usual.answer(request);
        match &mut answer {
            Reply::Prepared { note, .. } => *note = Note::new(PREPARED),
            Reply::Activated { note } => *note = Note::new(ACTIVATED),
            _ => {}
        }
        if name != at {
            return vec![Step::Reply(answer)];
        }
        let finished = |generation| vec![Step::Reply(Reply::Finished(generation))];
        match fault {
            Fault::None => vec![Step::Reply(answer)],
            Refuses => vec![Step::Reply(Reply::Refused(Refusal {
                outcome: Outcome::Unchanged,
                note: Note::new(REASON),
            }))],
            Ends => vec![Step::End],
            Waits => {
                let waits = waits.take().expect("this comes once");
                vec![Step::WaitFor(waits), Step::Reply(answer)]
            }
            EndsLater => {
                let waits = waits.take().expect("this comes once");
                vec![Step::WaitFor(waits), Step::End]
            }
            Fault::Tells(told) => finished(match told {
                Told::Later => Some(generation(7)),
                Told::Earlier => Some(earlier()),
                Told::OtherStore => {
                    let mut other = generation(7);
                    other.store = tivisor::ownership::StoreId::from_bytes([1; 16]);
                    Some(other)
                }
                Told::OtherHash => {
                    let mut other = generation(1);
                    other.hash = generation(2).hash;
                    Some(other)
                }
                Told::Nothing => None,
            }),
        }
    };
    (Box::new(script), go_on, moments)
}

fn name(request: &Request) -> &'static str {
    match request {
        Request::Hello(_) => "Hello",
        Request::Open(_) => "Open",
        Request::Load(_) => "Load",
        Request::Prepare { .. } => "Prepare",
        Request::Activate(_) => "Activate",
        Request::Guest(_) => "Guest",
        Request::Phase(_) => "Phase",
        Request::Reset => "Reset",
        Request::Save => "Save",
        Request::Finish => "Finish",
    }
}

/// Who ends the VM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
    /// Nobody: it fails.
    Nobody,
    Signal(libc::c_int),
    Terminate,
    PowerOff,
}
use End::{Nobody, PowerOff, Terminate};
const INT: End = End::Signal(libc::SIGINT);
const TERM: End = End::Signal(libc::SIGTERM);

/// When that is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum When {
    /// The other process has the request at which it does not do what is usual.
    AtRequest,
    /// The VM waits because of `--paused`.
    Paused,
    /// The same, and somebody has asked for the resume. The other process has got `Activate`.
    Resumed,
    /// The guest runs.
    Runs,
}
use When::{AtRequest, Paused, Resumed, Runs};

/// What the record says after the end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum After {
    /// The same as before.
    Same,
    InUse,
    /// The VM was stopped, with this generation.
    Stopped(u64),
}
use After::{InUse, Same, Stopped};

struct Case {
    /// The request at which the other process does something else.
    at: &'static str,
    fault: Fault,
    when: When,
    end: End,
    code: i32,
    after: After,
}

const fn case(
    (at, fault): (&'static str, Fault),
    (when, end): (When, End),
    code: i32,
    after: After,
) -> Case {
    Case {
        at,
        fault,
        when,
        end,
        code,
        after,
    }
}

const USUAL: (&str, Fault) = ("", Fault::None);

const fn last(told: Told) -> (&'static str, Fault) {
    ("Finish", Fault::Tells(told))
}

/// The tables in 7.2 of the design, and the lines about UEFI variables in 10.1.
const CASES: &[Case] = &[
    // Nothing of the VM is there.
    case(("Open", Refuses), (AtRequest, Nobody), 1, Same),
    case(("Open", Ends), (AtRequest, Nobody), 1, Same),
    case(("Open", Waits), (AtRequest, TERM), 143, Same),
    case(("Open", Waits), (AtRequest, INT), 130, Same),
    case(("Open", Waits), (AtRequest, Terminate), 0, Same),
    // The VM is there, but the record does not tell it.
    case(("Prepare", Refuses), (AtRequest, Nobody), 1, Same),
    case(("Prepare", Ends), (AtRequest, Nobody), 1, Same),
    case(("Prepare", Waits), (AtRequest, TERM), 143, Same),
    case(("Prepare", Waits), (AtRequest, INT), 130, Same),
    case(("Prepare", Waits), (AtRequest, Terminate), 0, Same),
    // It ends after somebody has asked for the end, but before the VM could begin. The first one counts.
    // Nothing here controls when the VMM notices it, so these only show the usual exit codes. The unit
    // tests in `machine/tests/variables/activation.rs` have both orders, and find a wrong one.
    case(("Prepare", EndsLater), (AtRequest, TERM), 143, Same),
    case(("Prepare", EndsLater), (AtRequest, INT), 130, Same),
    case(("Prepare", EndsLater), (AtRequest, Terminate), 0, Same),
    // The record tells it, but the other process was not asked to begin.
    case(USUAL, (Paused, TERM), 143, Same),
    case(USUAL, (Paused, INT), 130, Same),
    case(USUAL, (Paused, Terminate), 0, Same),
    case(("Finish", Refuses), (Paused, TERM), 143, Same),
    case(("Finish", Ends), (Paused, TERM), 143, Same),
    case(("Finish", Waits), (Paused, TERM), 143, Same),
    case(("Finish", Waits), (Paused, Terminate), 0, Same),
    // It ends while the VM waits. `Prepare` was answered.
    case(("Prepare", Fault::None), (Paused, Nobody), 1, Same),
    // From here on, it can have changed something.
    case(("Activate", Refuses), (AtRequest, Nobody), 3, InUse),
    case(("Activate", Ends), (AtRequest, Nobody), 3, InUse),
    // Nobody waits for it for ever.
    case(("Activate", Waits), (AtRequest, Nobody), 3, InUse),
    case(("Activate", Refuses), (Resumed, Nobody), 3, InUse),
    case(("Activate", Ends), (Resumed, Nobody), 3, InUse),
    case(("Activate", Waits), (AtRequest, TERM), 143, Stopped(1)),
    case(("Activate", Waits), (AtRequest, INT), 130, Stopped(1)),
    case(("Activate", Waits), (AtRequest, Terminate), 0, Stopped(1)),
    case(("Activate", Waits), (Resumed, TERM), 143, Stopped(1)),
    case(("Activate", Waits), (Resumed, Terminate), 0, Stopped(1)),
    // The guest runs.
    case(USUAL, (Runs, PowerOff), 0, Stopped(1)),
    case(USUAL, (Runs, Terminate), 0, Stopped(1)),
    case(("Reset", Refuses), (Runs, Nobody), 3, InUse),
    case(("Reset", Ends), (Runs, Nobody), 3, InUse),
    // The last answer.
    case(last(Told::Later), (Runs, PowerOff), 0, Stopped(7)),
    case(last(Told::Later), (Runs, Terminate), 0, Stopped(7)),
    case(last(Told::Earlier), (Runs, PowerOff), 0, InUse),
    case(last(Told::OtherStore), (Runs, PowerOff), 0, InUse),
    case(last(Told::OtherHash), (Runs, PowerOff), 0, InUse),
    case(last(Told::Nothing), (Runs, PowerOff), 0, InUse),
    case(("Finish", Refuses), (Runs, PowerOff), 0, InUse),
    case(("Finish", Ends), (Runs, PowerOff), 0, InUse),
    case(("Finish", Waits), (Runs, PowerOff), 0, InUse),
    case(("Finish", Waits), (Runs, Terminate), 0, InUse),
];

#[test]
fn every_end_with_variables_is_as_in_the_table() {
    in_parallel(CASES.iter(), check);
}

/// Checks all cases, a few at the same time, and reports all that fail.
fn in_parallel<T: std::fmt::Debug + Send>(
    cases: impl Iterator<Item = T> + Send,
    check: impl Fn(T) + Sync,
) {
    let next = Mutex::new(cases.enumerate());
    let failed = Mutex::new(Vec::new());
    thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                loop {
                    let case = next.lock().unwrap().next();
                    let Some((i, case)) = case else {
                        return;
                    };
                    let text = format!("{i}: {case:?}");
                    let check = std::panic::AssertUnwindSafe(|| check(case));
                    if std::panic::catch_unwind(check).is_err() {
                        failed.lock().unwrap().push(text);
                    }
                }
            });
        }
    });
    let failed = failed.into_inner().unwrap();
    assert!(failed.is_empty(), "{failed:#?}");
}

impl std::fmt::Debug for Case {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            at,
            fault,
            when,
            end,
            ..
        } = self;
        write!(f, "{at} {fault:?}, {when:?} {end:?}")
    }
}

/// Lets the other process go away, whatever it waits for.
struct Leaves(Arc<Mutex<Option<OwnedFd>>>);

impl Leaves {
    fn now(&self) {
        let socket = self.0.lock().unwrap().take().expect("this comes once");
        // SAFETY: the call has no memory operand.
        let result = unsafe { libc::shutdown(socket.as_raw_fd(), libc::SHUT_RDWR) };
        assert_eq!(result, 0);
    }
}

/// Waits until the VM is where the case wants it. `runs` waits for the guest. If somebody resumes the VM,
/// the thread has the exit code of that.
fn reach(
    case: &Case,
    process: &mut Process,
    moments: &Receiver<&'static str>,
    runs: impl FnOnce(&mut Process),
) -> Option<thread::JoinHandle<Option<i32>>> {
    let wait_for = |wanted| {
        while moments.recv_timeout(TIMEOUT).expect("the request comes") != wanted {}
    };
    let mut resumed = None;
    match case.when {
        AtRequest => wait_for(case.at),
        Paused | Resumed => {
            process.wait_until_paused();
            if case.when == Resumed {
                let mut resume = tivisor(&[&"resume", &"--api", &process.socket]);
                resume.stdout(Stdio::null()).stderr(Stdio::null());
                // It waits for the VM.
                let mut resume = resume.spawn().unwrap();
                resumed = Some(thread::spawn(move || resume.wait().unwrap().code()));
                wait_for("Activate");
            }
        }
        Runs => runs(process),
    }
    resumed
}

/// Ends the VM.
fn end(case: &Case, process: &mut Process, go_on: &Sender<()>) {
    match (case.end, case.at) {
        (Nobody, "Reset") => process.send(b"r"),
        (Nobody, _) => {}
        (End::Signal(signal), _) => process.signal(signal),
        (Terminate, _) => {
            process.wait_for_api();
            assert_eq!(process.ask("terminate"), (0, String::new()));
        }
        (PowerOff, _) => process.send(b"\x04"),
    }
    if case.fault == EndsLater {
        // The end was asked for. For a signal, the message says so. Other messages are about the VM too.
        if let End::Signal(signal) = case.end {
            process.wait_for_message(if signal == libc::SIGINT {
                "tivisor: SIGINT"
            } else {
                "tivisor: SIGTERM"
            });
        }
        go_on.send(()).unwrap();
    }
    if case.fault == Waits && case.at == "Activate" && case.end != Nobody {
        // It is the first answer that comes after the end was asked for, which does not wait for it.
        // No message tells that a signal has arrived: the one about it comes after the answer.
        process.wait_until_it_ends_soon();
        go_on.send(()).unwrap();
    }
}

fn check(case: &Case) {
    let vm = Vm::new();
    let before = vm.record();
    let (script, go_on, moments) = script(case.at, case.fault);
    let mut command = vm.command("continues");
    if matches!(case.when, Paused | Resumed) {
        command.arg("--paused");
    }
    let (own, other) = pair();
    let leaves = Leaves(Arc::new(Mutex::new(Some(own.try_clone().unwrap()))));
    command.arg(format!("--variables-with=fd={CONNECTION}"));
    pass(&mut command, &other, CONNECTION);
    let service = Service::start(own, false, script);
    let mut process = Process::start(&mut command, vm.path("api"));
    drop(other);
    process.service = Some(service);

    let resumed = reach(case, &mut process, &moments, |process| {
        process.wait_for_output("+");
    });
    if case.end == Nobody && case.when == Paused {
        leaves.now();
    } else {
        end(case, &mut process, &go_on);
    }
    process.wait_for_end();
    // The other process also ends if it has never answered.
    drop(go_on);
    let (code, output, errors, requests) = process.wait();
    if let Some(resumed) = resumed {
        // The guest has not run, and it is not known what the other process did.
        assert_eq!(resumed.join().unwrap(), Some(1), "{errors}");
    }
    let requests: Vec<_> = requests.iter().map(name).collect();
    let all = format!("{case:?}: {code}, {output:?}, {requests:?}\n{errors}");
    println!("{all}");
    assert_eq!(code, case.code, "{all}");
    // Why it did not start. Later, the end of the VM does not depend on what it says.
    if case.fault == Refuses && matches!(case.at, "Open" | "Prepare") {
        assert_eq!(errors.matches(REASON).count(), 1, "{all}");
    }
    // Not only what the other process says.
    let is_about_the_store = case.at == "Open" && case.end == Nobody;
    assert_eq!(
        errors.contains("docs/uefi-variables.md has the steps"),
        is_about_the_store,
        "{all}"
    );

    let has_run = case.when == Runs;
    if case.at != "Prepare" && case.at != "Open" {
        assert_eq!(errors.matches(PREPARED).count(), 1, "{all}");
    }
    assert_eq!(output, if has_run { "+" } else { "" }, "{all}");
    let asked = requests.iter().filter(|name| **name == "Activate").count();
    assert_eq!(asked > 0, has_run || case.at == "Activate", "{all}");
    assert!(asked <= 1, "{all}");
    // The user learns this once, also if the answer comes after the end of the VM.
    let is_answered = match case.at {
        "Activate" => case.fault == Waits && case.end != Nobody,
        _ => has_run,
    };
    let count = errors.matches(ACTIVATED).count();
    assert_eq!(count, usize::from(is_answered), "{all}");
    let record = vm.record();
    let contents = record.contents();
    let is_removed = |text: &str| !errors.contains(text);
    match case.after {
        Same => {
            assert_eq!(contents, before.contents(), "{all}");
            assert!(is_removed("the record can now say"), "{all}");
        }
        InUse => {
            assert_eq!(contents.usage, Usage::InUse, "{all}");
            assert_eq!(contents.generations.variables, Some(generation(1)), "{all}");
            assert!(errors.contains("the record can now say"), "{all}");
        }
        Stopped(sequence) => {
            assert_eq!(contents.usage, Usage::Stopped, "{all}");
            assert_eq!(contents.generations.variables, Some(generation(sequence)));
            assert!(is_removed("the record can now say"), "{all}");
        }
    }
    // The lock and the socket are free again.
    let store = FileStore::open(&vm.path("record")).unwrap();
    drop(store.lock().unwrap());
    assert!(errors.contains("--variables-with is experimental"), "{all}");
}

/// The next start of a VM whose variables somebody has chosen uses new ones, and the record has them before
/// the guest runs.
#[test]
fn the_record_has_the_new_generation_before_the_guest_runs() {
    let vm = Vm::new();
    vm.change_record(|contents| contents.variables_chosen = true);
    let (script, go_on, moments) = script("Activate", Waits);
    let mut process = vm.start(vm.command("continues"), script);
    while moments.recv_timeout(TIMEOUT).unwrap() != "Activate" {}
    let record = vm.record();
    assert_eq!(record.contents().usage, Usage::InUse);
    assert_eq!(record.contents().generations.variables, Some(generation(2)));
    assert!(!record.contents().variables_chosen);
    assert_eq!(process.output.text(), "");
    go_on.send(()).unwrap();
    process.wait_for_output("+");

    // The connection and the generation stay after a reset.
    process.send(b"r");
    process.wait_for_output("++");
    process.send(b"\x04");
    let (code, _, errors, requests) = process.wait();
    assert_eq!(code, 0, "{errors}");
    let requests: Vec<_> = requests.iter().map(name).collect();
    assert_eq!(requests, ["Open", "Prepare", "Activate", "Reset", "Finish"]);
    let contents = vm.record().contents().clone();
    assert_eq!(contents.usage, Usage::Stopped);
    assert_eq!(contents.generations.variables, Some(generation(2)));
}

/// The rules themselves have their own tests. This is about the exit code, and that nothing changes.
#[test]
fn a_start_that_the_record_refuses_changes_nothing() {
    let refused = |change: &dyn Fn(&mut Contents), claim| {
        let vm = Vm::new();
        vm.change_record(change);
        let before = vm.record();
        let (script, _go_on, _moments) = script("", Fault::None);
        let (code, output, errors, requests) = vm.start(vm.command(claim), script).wait();
        assert_eq!((code, &*output), (1, ""), "{errors}");
        assert_eq!(vm.record(), before);
        let requests: Vec<_> = requests.iter().map(name).collect();
        assert_eq!(requests, ["Open"], "{errors}");
    };
    let is_newer = |contents: &mut Contents| contents.generations.variables = Some(generation(2));
    refused(&is_newer, "continues");
    refused(&is_newer, "unknown");
    refused(&is_newer, "discards-saved");
    refused(
        &|contents| contents.generations.variables = None,
        "rolled-back",
    );

    let saved = |contents: &mut Contents| {
        contents.saved_state = Some(tivisor::saved::SavedId::random().unwrap());
    };
    refused(&saved, "continues");
    // This claim is for it.
    let vm = Vm::new();
    vm.change_record(saved);
    let (script, _go_on, _moments) = script("", Fault::None);
    let mut process = vm.start(vm.command("discards-saved"), script);
    process.wait_for_output("+");
    assert_eq!(vm.record().contents().saved_state, None);
    process.send(b"\x04");
    let (code, _, errors, _) = process.wait();
    assert_eq!(code, 0, "{errors}");
    // The disks can be older ones, and TiVisor cannot see that.
    assert!(
        errors.contains("the VM gets a new VM Generation ID"),
        "{errors}"
    );
}

/// The usual answers, but another one to `Open`. A new generation comes after all others.
fn opens(change: impl Fn(&mut Opened) + Send + 'static) -> Script {
    let mut usual = Usual::default();
    Box::new(move |request: &Request, _: u64| {
        if let Request::Prepare { creates: true } = request {
            usual.generation = generation(8);
        }
        let mut answer = usual.answer(request);
        if let Reply::Opened(opened) = &mut answer {
            change(opened);
        }
        vec![Step::Reply(answer)]
    })
}

/// If nobody tells the user that the record can be an older copy, they may use saved data that destroy
/// the disks. The texts have their own tests. This is about what comes from the record and the store.
#[test]
fn a_refusal_has_the_warnings_and_the_facts() {
    let refused = |change: &dyn Fn(&mut Contents), script, expected: &[&str]| {
        let vm = Vm::new();
        vm.change_record(change);
        let (code, _, errors, _) = vm.start(vm.command("continues"), script).wait();
        assert_eq!(code, 1, "{errors}");
        for part in expected {
            assert!(errors.contains(part), "{part:?}: {errors}");
        }
        assert!(
            errors.contains("connection: --variables-with fd="),
            "{errors}"
        );
        assert!(errors.contains("docs/uefi-variables.md has the steps"));
    };
    let all: Vec<_> = (0..3)
        .map(|n| format!("variables {}", generation(n)))
        .collect();
    let saved = tivisor::saved::SavedId::random().unwrap();
    // The VM has run after this record was written.
    refused(
        &|contents| {
            contents.generations.variables = Some(earlier());
            contents.saved_state = Some(saved);
        },
        opens(|_| {}),
        &[
            "warning: there are newer UEFI variables than those of the ownership record",
            "the saved data that it names must not be used",
            &format!(
                "ownership record: variables {}; the VM was stopped",
                earlier()
            ),
            &format!("; its last state is in the saved data {saved}"),
            &format!("store: {}", all[1]),
        ],
    );
    let other = || {
        let mut other = generation(1);
        other.store = tivisor::ownership::StoreId::from_bytes([1; 16]);
        other
    };
    refused(
        &|_| {},
        opens(move |opened| {
            opened.store = Some(other().store);
            opened.candidate.as_mut().unwrap().generation = other();
        }),
        &[
            "warning: this can be the store of another VM",
            &format!("ownership record: {}; the VM was stopped", all[1]),
            &format!("store: variables {}", other()),
        ],
    );
    refused(
        &|contents| contents.usage = Usage::InUse,
        opens(|opened| {
            opened.candidate = None;
            opened.newest = Some(generation(2));
            opened.unused = vec![generation(2)];
        }),
        &[
            "the VM was not stopped properly after its last start",
            &format!(
                "store: no variables that fit; the newest are {}",
                generation(2)
            ),
            &format!("; not used yet: {}", generation(2)),
        ],
    );
}

/// Its file system is not mounted, for example. Nobody has looked at the store then, so nobody may say that
/// it has no variables.
#[test]
fn without_a_record_the_message_does_not_say_that_the_store_is_empty() {
    let vm = Vm::new();
    let refused = |expected: &[&str]| {
        let process = vm.start(vm.command("continues"), opens(|_| {}));
        let (code, output, errors, requests) = process.wait();
        assert_eq!((code, &*output), (1, ""), "{errors}");
        let always = [
            "hint: first check the path, and whether its file system is mounted",
            "do not create another one: look for its record",
            "docs/uefi-variables.md has the steps",
        ];
        for part in always.iter().chain(expected) {
            assert!(errors.contains(part), "{part:?}: {errors}");
        }
        assert!(!errors.contains("no variables"), "{errors}");
        let has_opened = |request: &Request| matches!(request, Request::Open { .. });
        assert!(!requests.iter().any(has_opened), "{requests:?}");
    };
    fs::remove_file(vm.path("record").join("record")).unwrap();
    refused(&[
        "store: not examined, because there is no ownership record",
        "connection: --variables-with fd=",
    ]);
    fs::remove_dir_all(vm.path("record")).unwrap();
    refused(&[]);
}

/// What the user has to know if the VM starts all the same.
#[test]
fn a_start_with_other_variables_has_warnings() {
    let starts = |recorded: u64, claim, script: Script, expected: &[&str]| {
        let vm = Vm::new();
        vm.change_record(|contents| contents.generations.variables = Some(generation(recorded)));
        let mut process = vm.start(vm.command(claim), script);
        process.wait_for_output("+");
        process.send(b"\x04");
        let (code, _, errors, _) = process.wait();
        assert_eq!(code, 0, "{errors}");
        for part in expected {
            assert_eq!(errors.matches(part).count(), 1, "{part:?}: {errors}");
        }
    };
    // Somebody has prepared other ones, but has not chosen them.
    starts(
        1,
        "continues",
        opens(|opened| {
            opened.note = Note::new("a file is damaged");
            opened.unused = vec![generation(2)];
        }),
        &[
            "\"a file is damaged\"",
            &format!("and this start gives them up: {}.", generation(2)),
        ],
    );
    // The store was set back.
    starts(
        3,
        "rolled-back",
        opens(|_| {}),
        &["warning: the UEFI variables are not the last ones that the ownership record knows"],
    );
}

/// The disks were set back, but the record still knows saved data from after that.
#[test]
fn a_rollback_that_fails_before_the_vm_runs_warns_about_other_saved_data() {
    let vm = Vm::new();
    let saved = tivisor::saved::SavedId::random().unwrap();
    vm.change_record(|contents| contents.saved_state = Some(saved));
    let before = vm.record();
    let (script, _go_on, _moments) = script("Prepare", Refuses);
    let (code, _, errors, _) = vm.start(vm.command("rolled-back"), script).wait();
    assert_eq!(code, 1, "{errors}");
    assert_eq!(vm.record(), before);
    let warning = format!("do not use the saved data with the ID {saved} with these disks");
    assert!(errors.contains(&warning), "{errors}");
}

#[test]
fn the_image_and_the_arguments_have_to_fit() {
    let vm = Vm::new();
    let before = vm.record();
    let fails = |expected: i32, change: &dyn Fn(&mut Command)| {
        let mut command = vm.command("continues");
        change(&mut command);
        let (own, other) = pair();
        pass(&mut command, &other, CONNECTION);
        let service = Service::usual(own, false);
        let (code, output, errors) = run_to_end(&mut command);
        drop(other);
        assert_eq!((code, &*output), (expected, ""), "{errors}");
        assert_eq!(vm.record(), before);
        // The other process learns that nobody needs it.
        assert_eq!(service.end().1, [], "{errors}");
        errors
    };
    let connection = format!("--variables-with=fd={CONNECTION}");
    let connect = |command: &mut Command| {
        command.arg(&connection);
    };
    let image = image();
    let info = vm.path("image.info");
    let right = information("variables", &image);
    for wrong in [
        information("plain", &image),
        information("variables", b"another image"),
        information("variables", &image).replace("TPM1_ENABLE=FALSE", "TPM1_ENABLE=TRUE"),
        "damaged".into(),
    ] {
        fs::write(&info, wrong).unwrap();
        fails(1, &connect);
    }
    fs::remove_file(&info).unwrap();
    fails(1, &connect);
    fs::write(&info, right).unwrap();

    // The image needs the connection.
    let errors = fails(1, &|_| {});
    assert!(errors.contains("--variables-with"), "{errors}");
    // With an image for other VMs, only the record shows that the argument is missing.
    fs::write(&info, information("plain", &image)).unwrap();
    let errors = fails(1, &|_| {});
    let hint = "the command has no --variables-with";
    assert_eq!(errors.matches(hint).count(), 1, "{errors}");
    fs::write(&info, information("variables", &image)).unwrap();
    // Nobody accepts a connection there.
    fails(1, &|command| {
        command.env("TIVISOR_TEST", "");
        command.arg("--variables-with=fd=951");
    });
    fails(1, &|command| {
        connect(command);
        command.args(["--isolation", "off"]);
    });
    fails(2, &|command| {
        connect(command);
        connect(command);
    });
    fails(2, &|command| {
        command.arg("--variables-with=951");
    });

    let is_wrong = |arguments: &[&str]| {
        let mut command = tivisor(&[&"run", &"--cpus=1", &"--memory-mib=256"]);
        let (code, _, errors) = run_to_end(command.args(arguments).arg("--variables-with=fd=9"));
        assert_eq!(code, 2, "{errors}");
        errors
    };
    let record = ["--ownership=r", "--ownership-claim=continues"];
    is_wrong(&["--firmware=i", "--disk=d"]);
    is_wrong(&["--kernel=k", record[0], record[1]]);
    let errors = is_wrong(&["--firmware=/dev/fd/8", "--disk=d", record[0], record[1]]);
    assert!(errors.contains("--firmware-info"), "{errors}");
    let mut restore = tivisor(&[&"restore", &"d", &"--variables-with=fd=9"]);
    assert_eq!(run_to_end(&mut restore).0, 2);
}

/// The other process can be started at the same time, and creates its socket a moment later.
#[test]
fn a_socket_with_a_name_can_come_later() {
    let vm = Vm::new();
    let path = vm.path("variables,1");
    let connect = |command: &mut Command| {
        let mut argument = std::ffi::OsString::from("socket=");
        argument.push(&path);
        command.arg("--variables-with").arg(argument);
    };
    let mut command = vm.command("continues");
    connect(&mut command);
    let start = Instant::now();
    let (code, _, errors) = run_to_end(&mut command);
    assert_eq!(code, 1, "{errors}");
    assert!(start.elapsed() > Duration::from_secs(1));

    let mut command = vm.command("continues");
    connect(&mut command);
    let mut process = Process::start(&mut command, vm.path("api"));
    thread::sleep(Duration::from_millis(200));
    let listener = listen(&path);
    // SAFETY: the call has no memory operand. The result is new.
    let accepted = unsafe {
        let socket = libc::accept4(
            listener.as_raw_fd(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            libc::SOCK_CLOEXEC,
        );
        assert!(socket >= 0, "{}", std::io::Error::last_os_error());
        OwnedFd::from_raw_fd(socket)
    };
    process.service = Some(Service::usual(accepted, false));
    process.wait_for_output("+");
    process.send(b"\x04");
    let (code, _, errors, _) = process.wait();
    assert_eq!(code, 0, "{errors}");
    // This test and the VMM have the same user.
    assert!(errors.contains("has the same user as TiVisor"), "{errors}");
}

fn listen(path: &std::path::Path) -> OwnedFd {
    use std::os::unix::ffi::OsStrExt;
    // SAFETY: the calls get valid pointers and lengths, and the first result is new.
    unsafe {
        let kind = libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC;
        let socket = OwnedFd::from_raw_fd(libc::socket(libc::AF_UNIX, kind, 0));
        let mut address: libc::sockaddr_un = std::mem::zeroed();
        address.sun_family = libc::AF_UNIX as libc::sa_family_t;
        for (to, from) in address.sun_path.iter_mut().zip(path.as_os_str().as_bytes()) {
            *to = *from as libc::c_char;
        }
        let len = size_of_val(&address) as libc::socklen_t;
        let failed = libc::bind(socket.as_raw_fd(), (&raw const address).cast(), len) != 0
            || libc::listen(socket.as_raw_fd(), 1) != 0;
        assert!(!failed, "{}", std::io::Error::last_os_error());
        socket
    }
}
