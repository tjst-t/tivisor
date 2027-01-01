//! The real program as a process of its own, with all of its restrictions.

use std::fs::{self, File};
use std::io::{self, PipeReader, PipeWriter, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use tivisor_common::generation::{Generation, Reason};
use tivisor_common::variables::{
    Client, Fault, GuestRequest, Hello, Image, Opened, Outcome, Phase, Recorded, Reply, Request,
    Saved, Timeouts,
};

#[path = "common/children.rs"]
mod children;
#[path = "process/keep.rs"]
mod keep;
#[path = "common/requests.rs"]
#[allow(dead_code, reason = "the tests in src/ use the rest")]
mod requests;
#[path = "../../tivisor-common/tests/common/variable_peer.rs"]
#[allow(dead_code, reason = "other crates use the rest")]
mod variable_peer;
use requests::{Random, VARIABLES, error, get, long, random_request, set};
use variable_peer::{Raw, pair};

/// No test waits longer for something that should happen at once.
const LIMIT: Duration = Duration::from_secs(60);

fn wait_until(what: &str, mut is_done: impl FnMut() -> bool) {
    let deadline = Instant::now() + LIMIT;
    while !is_done() {
        assert!(Instant::now() < deadline, "{what} has not happened");
        thread::sleep(Duration::from_millis(5));
    }
}

/// A directory that is removed at the end, with an empty one for a store in it.
struct Place(PathBuf);

impl Place {
    fn new() -> Self {
        let name = format!("tivisor-process-{:016x}", unique());
        let path = std::env::temp_dir().join(name);
        fs::create_dir(&path).unwrap();
        let place = Self(path);
        place.private("store");
        place
    }

    fn private(&self, name: &str) -> PathBuf {
        let path = self.0.join(name);
        fs::create_dir(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        path
    }

    fn store(&self) -> PathBuf {
        self.0.join("store")
    }

    /// One with a store, and what the record would name.
    fn with_store() -> (Self, Generation) {
        let place = Self::new();
        let output = create(&place.store());
        assert!(output.status.success(), "{output:?}");
        assert!(output.stderr.is_empty(), "{output:?}");
        let text = String::from_utf8(output.stdout).unwrap();
        let generation = text.strip_suffix('\n').unwrap().parse().unwrap();
        (place, generation)
    }

    fn names(&self) -> Vec<String> {
        let entries = fs::read_dir(self.store()).unwrap();
        let name = |entry: fs::DirEntry| entry.file_name().into_string().unwrap();
        let mut names: Vec<_> = entries.map(|entry| name(entry.unwrap())).collect();
        names.sort();
        names
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn unique() -> u64 {
    let mut bytes = [0; 8];
    File::open("/dev/urandom")
        .unwrap()
        .read_exact(&mut bytes)
        .unwrap();
    u64::from_le_bytes(bytes)
}

fn program() -> Command {
    Command::new(env!("CARGO_BIN_EXE_tivisor-variables"))
}

fn create(store: &Path) -> std::process::Output {
    program()
        .arg("create")
        .arg(store)
        .args(["--template", "none"])
        .output()
        .unwrap()
}

fn user() -> u32 {
    // SAFETY: the call has no operands.
    unsafe { libc::geteuid() }
}

/// Gives a descriptor to a process, also one that closes with `exec`.
fn give(command: &mut Command, file: &OwnedFd) {
    let number = file.as_raw_fd();
    // SAFETY: the closure only makes one system call.
    unsafe {
        command.pre_exec(move || match libc::fcntl(number, libc::F_SETFD, 0) {
            -1 => Err(io::Error::last_os_error()),
            _ => Ok(()),
        })
    };
}

fn status_of(process: &str, name: &str) -> String {
    let text = fs::read_to_string(format!("/proc/{process}/status")).unwrap();
    let line = text
        .lines()
        .find_map(|line| line.strip_prefix(name)?.strip_prefix(':'));
    line.unwrap().trim().into()
}

/// The first message for a connection that this user has made.
const OWN_CONNECTION: &str = "tivisor-variables: the connection was made by the user of this process. \
    If the VMM has this user too, whoever takes it over can change the UEFI variables\n";

/// A running `serve`.
struct Process(Child);

impl Process {
    fn start(command: &mut Command) -> Self {
        Self(
            command
                .stdin(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        )
    }

    /// `serve` with a socket that is connected already.
    fn connected(store: &Path, arguments: &[&str]) -> (Self, OwnedFd) {
        let (own, other) = pair();
        let mut command = serve(store);
        command
            .arg("--fd")
            .arg(other.as_raw_fd().to_string())
            .args(arguments);
        give(&mut command, &other);
        (Self::start(&mut command), own)
    }

    /// `serve` with a socket of its own.
    fn listening(store: &Path, socket: &Path, user: u32, arguments: &[&str]) -> Self {
        let mut command = serve(store);
        command.arg("--socket").arg(socket);
        command
            .args(["--peer-user", &user.to_string()])
            .args(arguments);
        let mut process = Self::start(&mut command);
        wait_until("listening", || {
            // It exists before it can be used.
            assert!(
                process.0.try_wait().unwrap().is_none(),
                "{}",
                process.messages()
            );
            fs::symlink_metadata(socket).is_ok()
        });
        process
    }

    fn signal(&self, signal: libc::c_int) {
        // SAFETY: the process is a child that was not waited for.
        unsafe { libc::kill(self.0.id() as libc::pid_t, signal) };
    }

    fn status(&self, name: &str) -> String {
        status_of(&self.0.id().to_string(), name)
    }

    fn messages(&mut self) -> String {
        let mut text = String::new();
        if let Some(mut stderr) = self.0.stderr.take() {
            stderr.read_to_string(&mut text).unwrap();
        }
        text
    }

    /// As [`Self::end`], for a connection that the test has made. Returns only the other messages.
    fn end_connected(self) -> (i32, String) {
        let (code, text) = self.end();
        let rest = text.strip_prefix(OWN_CONNECTION);
        (code, rest.unwrap_or_else(|| panic!("{text}")).into())
    }

    /// Waits for the end. Returns the exit code and the messages.
    fn end(mut self) -> (i32, String) {
        let text = self.messages();
        let status = self.0.wait().unwrap();
        (
            status.code().unwrap_or_else(|| panic!("{status}: {text}")),
            text,
        )
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn serve(store: &Path) -> Command {
    let mut command = program();
    command.arg("serve").arg(store);
    command
}

fn connect(path: &Path) -> io::Result<OwnedFd> {
    use std::os::unix::ffi::OsStrExt;
    // SAFETY: all fields can be zero.
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (to, from) in address.sun_path.iter_mut().zip(path.as_os_str().as_bytes()) {
        *to = *from as libc::c_char;
    }
    let kind = libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC;
    // SAFETY: the call has no memory operand.
    let socket = unsafe { libc::socket(libc::AF_UNIX, kind, 0) };
    assert_ne!(socket, -1);
    // SAFETY: it is new and has no other owner.
    let socket = unsafe { OwnedFd::from_raw_fd(socket) };
    let len = size_of_val(&address) as libc::socklen_t;
    // SAFETY: the address is valid and has this length.
    match unsafe { libc::connect(socket.as_raw_fd(), (&raw const address).cast(), len) } {
        0 => Ok(socket),
        _ => Err(io::Error::last_os_error()),
    }
}

fn wait_for_connection(path: &Path) -> OwnedFd {
    let mut found = None;
    wait_until("a connection", || {
        found = connect(path).ok();
        found.is_some()
    });
    found.unwrap()
}

/// The side of the VMM.
struct Vmm(Client);

impl Vmm {
    fn new(socket: OwnedFd) -> Self {
        Self(Client::new(socket, Timeouts::USUAL).unwrap())
    }

    fn ask(&mut self, request: Request) -> Reply {
        self.0.call(request, None).unwrap()
    }

    fn try_open(&mut self, owner: u64, generation: Option<&Generation>) -> Reply {
        self.ask(Request::Hello(Hello::new(Image::Variables)));
        self.ask(Request::Open(Recorded {
            owner,
            generation: generation.cloned(),
        }))
    }

    fn open(&mut self, generation: &Generation) -> Opened {
        match self.try_open(1, Some(generation)) {
            Reply::Opened(opened) => *opened,
            other => panic!("{other:?}"),
        }
    }

    fn activate(&mut self, creates: bool) -> Generation {
        let Reply::Prepared { generation, .. } = self.ask(Request::Prepare { creates }) else {
            panic!("nothing was prepared");
        };
        let reply = self.ask(Request::Activate(generation.clone()));
        assert!(matches!(reply, Reply::Activated { .. }), "{reply:?}");
        generation
    }

    fn guest(&mut self, request: Vec<u8>) -> Vec<u8> {
        match self.ask(Request::Guest(GuestRequest::new(request).unwrap())) {
            Reply::Guest(answer) => answer,
            other => panic!("{other:?}"),
        }
    }

    fn result(&mut self, request: Vec<u8>) -> u64 {
        long(&self.guest(request), 32)
    }

    fn save(&mut self) -> Saved {
        match self.ask(Request::Save) {
            Reply::Saved(saved) => saved,
            other => panic!("{other:?}"),
        }
    }

    fn finish(mut self) -> Generation {
        match self.ask(Request::Finish) {
            Reply::Finished(last) => last.unwrap(),
            other => panic!("{other:?}"),
        }
    }
}

/// `create`, a VM, its next start, a snapshot, and a restore of it.
#[test]
fn a_vm_keeps_its_variables_over_its_whole_life() {
    let (place, first) = Place::with_store();
    assert_eq!(
        place.names(),
        ["0000000000000001-0000000000000001.prepared"]
    );

    let (process, socket) = Process::connected(&place.store(), &[]);
    let mut vmm = Vmm::new(socket);
    let opened = vmm.open(&first);
    let candidate = opened.candidate.unwrap();
    assert_eq!(candidate.generation, first);
    assert_eq!(
        (candidate.reason, candidate.is_prepared),
        (Reason::Created, true)
    );
    assert_eq!(vmm.activate(false), first);
    assert_eq!(vmm.result(set("kept", 7, b"one")), 0);
    assert_eq!(vmm.result(set("volatile", 6, b"two")), 0);
    let longest = 65_460 - 2 * 5;
    assert_eq!(vmm.result(set("long", 7, &vec![7; longest])), 0);
    vmm.ask(Request::Phase(Phase::Runtime));
    let saved = vmm.save();
    assert_eq!(vmm.result(set("kept", 7, b"later")), 0);
    let last = vmm.finish();
    assert_eq!(process.end_connected(), (0, String::new()));

    // The next start.
    let (process, socket) = Process::connected(&place.store(), &[]);
    let mut vmm = Vmm::new(socket);
    vmm.open(&last);
    let second = vmm.activate(true);
    assert!(vmm.guest(get("kept", 5)).ends_with(b"later"));
    assert_eq!(vmm.result(get("volatile", 3)), error(14));
    assert!(vmm.guest(get("long", longest)).ends_with(&vec![7; longest]));
    // A usual start has no way to replace the variables.
    let last = vmm.finish();
    assert_eq!(last, second);
    assert_eq!(process.end_connected(), (0, String::new()));

    // The snapshot, first in the same store, then in a new one.
    let new = place.private("new");
    for (store, arguments) in [
        (place.store(), &["--for-restore"][..]),
        (new, &["--for-restore", "--new-store"]),
    ] {
        let (process, socket) = Process::connected(&store, arguments);
        let mut vmm = Vmm::new(socket);
        vmm.open(&last);
        let loaded = vmm.ask(Request::Load(saved.clone()));
        assert_eq!(
            loaded,
            Reply::Loaded {
                is_candidate: false
            }
        );
        vmm.activate(true);
        assert!(vmm.guest(get("kept", 3)).ends_with(b"one"));
        assert!(vmm.guest(get("volatile", 3)).ends_with(b"two"));
        assert_eq!(vmm.save().phase, Phase::Runtime);
        vmm.finish();
        assert_eq!(process.end_connected(), (0, String::new()));
    }
}

/// All ways to connect lead to the same.
#[test]
fn a_vmm_connects_in_three_ways() {
    let (place, first) = Place::with_store();
    let use_it = |socket| {
        let mut vmm = Vmm::new(socket);
        vmm.open(&first);
        vmm.activate(false);
        assert_eq!(vmm.finish(), first);
    };
    let is_same_user = "the VMM has the same user as this process";

    let path = place.0.join("socket");
    let process = Process::listening(&place.store(), &path, user(), &[]);
    let status = fs::symlink_metadata(&path).unwrap();
    assert_eq!(status.mode() & 0o777, 0o666);
    let socket = wait_for_connection(&path);
    // Nobody else can connect after that.
    wait_until("the name is gone", || fs::symlink_metadata(&path).is_err());
    use_it(socket);
    let (code, text) = process.end();
    assert!(code == 0 && text.contains(is_same_user), "{code}: {text}");

    // As systemd does it: the socket stays with whoever has made it.
    let listener = listener(&path);
    for _ in 0..2 {
        let socket = connect(&path).unwrap();
        let mut command = serve(&place.store());
        command
            .arg("--listen-fd")
            .arg(listener.as_raw_fd().to_string());
        command.args(["--peer-user", &user().to_string()]);
        give(&mut command, &listener);
        let process = Process::start(&mut command);
        use_it(socket);
        assert_eq!(process.end().0, 0);
        assert!(fs::symlink_metadata(&path).is_ok());
    }
}

fn listener(path: &Path) -> OwnedFd {
    use std::os::unix::ffi::OsStrExt;
    // SAFETY: all fields can be zero.
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (to, from) in address.sun_path.iter_mut().zip(path.as_os_str().as_bytes()) {
        *to = *from as libc::c_char;
    }
    // SAFETY: the calls get a valid address with this length.
    unsafe {
        let kind = libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC;
        let socket = OwnedFd::from_raw_fd(libc::socket(libc::AF_UNIX, kind, 0));
        let len = size_of_val(&address) as libc::socklen_t;
        let fd = socket.as_raw_fd();
        assert_eq!(libc::bind(fd, (&raw const address).cast(), len), 0);
        assert_eq!(libc::listen(fd, 8), 0);
        socket
    }
}

/// The filter for system calls, and what the process has given up for ever.
#[track_caller]
fn check_restrictions(process: &Process) {
    assert_eq!(process.status("Seccomp"), "2");
    // The tests themselves can already run with a filter, for example in a container.
    let own = status_of("self", "Seccomp_filters");
    let filters: u32 = process.status("Seccomp_filters").parse().unwrap();
    assert_eq!(filters, own.parse::<u32>().unwrap() + 1);
    assert_eq!(process.status("NoNewPrivs"), "1");
    assert_eq!(process.status("Threads"), "1");
    for name in ["CapInh", "CapPrm", "CapEff", "CapAmb"] {
        assert_eq!(process.status(name), "0000000000000000");
    }
    if user() != 0 {
        let files = format!("/proc/{}/fd", process.0.id());
        let result = fs::read_dir(files);
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    }
}

/// What the process has given up before it reads anything.
#[test]
fn the_process_has_restrictions() {
    // `create` waits for the lock after it has restricted itself.
    let place = Place::new();
    let directory = File::open(place.store()).unwrap();
    directory.lock().unwrap();
    let mut command = program();
    command.arg("create").arg(place.store());
    command.args(["--template", "none"]).stdout(Stdio::piped());
    let process = Process::start(&mut command);
    wait_until("the filter for system calls", || {
        process.status("Seccomp_filters") != status_of("self", "Seccomp_filters")
    });
    check_restrictions(&process);
    directory.unlock().unwrap();
    assert_eq!(process.end(), (0, String::new()));

    let (place, first) = Place::with_store();
    // Something that whoever starts it has left open.
    let (reader, writer): (PipeReader, PipeWriter) = io::pipe().unwrap();
    let writer = OwnedFd::from(writer);
    let (own, other) = pair();
    let mut command = serve(&place.store());
    command.arg("--fd").arg(other.as_raw_fd().to_string());
    give(&mut command, &other);
    give(&mut command, &writer);
    let process = Process::start(&mut command);
    drop((other, writer));
    // The end of the file arrives because nobody has the other side any more.
    wait_until("the end of a foreign file", || {
        let mut entry = libc::pollfd {
            fd: reader.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: there is one entry, which is valid for the call.
        assert_ne!(unsafe { libc::poll(&raw mut entry, 1, 0) }, -1);
        entry.revents & libc::POLLHUP != 0
    });

    let mut vmm = Vmm::new(own);
    vmm.ask(Request::Hello(Hello::new(Image::Variables)));
    check_restrictions(&process);
    let reply = vmm.ask(Request::Open(Recorded {
        owner: 1,
        generation: Some(first),
    }));
    assert!(matches!(reply, Reply::Opened(_)));
    vmm.finish();
    assert_eq!(process.end_connected(), (0, String::new()));
}

/// The end of the VMM is the end of this process, and the exit code tells whether the VM can have run.
#[test]
fn the_process_ends_with_its_vmm() {
    let (place, first) = Place::with_store();
    let before = place.names();
    for steps in 0..5 {
        let (process, socket) = Process::connected(&place.store(), &[]);
        let mut vmm = Vmm::new(socket);
        if steps == 1 {
            vmm.ask(Request::Hello(Hello::new(Image::Variables)));
        }
        if steps >= 2 {
            vmm.open(&first);
        }
        match steps {
            3 => drop(vmm.ask(Request::Prepare { creates: false })),
            4 => drop(vmm.activate(false)),
            _ => {}
        }
        if steps < 4 {
            assert_eq!(place.names(), before);
        }
        drop(vmm);
        let (code, text) = process.end_connected();
        assert_eq!(code, if steps < 4 { 1 } else { 3 }, "{steps}: {text}");
        assert!(
            text.contains("the connection to the VMM has ended"),
            "{text}"
        );
        assert_eq!(text.lines().count(), 1);
    }
}

/// systemd stops both services at the same time, but the guest may still need its variables.
#[test]
fn signals_count_only_before_the_vmm_has_connected() {
    let (place, first) = Place::with_store();
    let path = place.0.join("socket");
    let signals = [libc::SIGTERM, libc::SIGINT, libc::SIGHUP];
    for signal in signals {
        let process = Process::listening(&place.store(), &path, user(), &[]);
        process.signal(signal);
        let (code, text) = process.end();
        assert!(code == 1 && text.contains("a signal"), "{code}: {text}");
        // The name can be used again at once.
        assert!(fs::symlink_metadata(&path).is_err());
    }
    let process = Process::listening(&place.store(), &path, user(), &[]);
    let mut vmm = Vmm::new(wait_for_connection(&path));
    vmm.open(&first);
    vmm.activate(false);
    for signal in signals {
        process.signal(signal);
    }
    for i in 0..5 {
        assert_eq!(vmm.result(set("a", 7, &[i])), 0);
    }
    vmm.finish();
    assert_eq!(process.end().0, 0);
}

/// A name that exists belongs to somebody else, or was left by a crash. Nobody can know that here.
#[test]
fn sockets_of_others_are_never_removed() {
    let (place, _) = Place::with_store();
    let path = place.0.join("socket");
    let try_it = || {
        let mut command = serve(&place.store());
        command.arg("--socket").arg(&path);
        command.args(["--peer-user", &user().to_string()]);
        let (code, text) = Process::start(&mut command).end();
        assert_eq!(code, 1);
        assert!(text.contains("the name exists already"), "{text}");
    };
    fs::write(&path, "important").unwrap();
    try_it();
    assert_eq!(fs::read(&path).unwrap(), b"important");
    fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink("somewhere", &path).unwrap();
    try_it();
    fs::remove_file(&path).unwrap();
    let old = listener(&path);
    try_it();
    drop(old);
    try_it();
    fs::remove_file(&path).unwrap();

    // Somebody has put something else there since then.
    let process = Process::listening(&place.store(), &path, user(), &[]);
    fs::remove_file(&path).unwrap();
    fs::write(&path, "other").unwrap();
    process.signal(libc::SIGTERM);
    assert_eq!(process.end().0, 1);
    assert_eq!(fs::read(&path).unwrap(), b"other");
}

/// Somebody else who can reach the socket gets nothing, and cannot keep the process busy.
#[test]
fn connections_of_other_users_change_nothing() {
    let (place, _) = Place::with_store();
    let path = place.0.join("socket");
    // This test is that somebody.
    let process = Process::listening(&place.store(), &path, 1, &[]);
    let start = Instant::now();
    let mut count = 0_u32;
    while start.elapsed() < Duration::from_secs(2) {
        let raw = Raw::new(wait_for_connection(&path));
        let _ = raw.send(&[0; 100]);
        assert_eq!(raw.receive(), None);
        count += 1;
    }
    // The clock ticks of the process, in its own code and in the kernel.
    let text = fs::read_to_string(format!("/proc/{}/stat", process.0.id())).unwrap();
    let fields: Vec<_> = text
        .rsplit(')')
        .next()
        .unwrap()
        .split_whitespace()
        .collect();
    let ticks: u32 = fields[11].parse::<u32>().unwrap() + fields[12].parse::<u32>().unwrap();
    println!("{count} connections, {ticks} ticks");
    assert!((10..=250).contains(&count) && ticks < 50, "{count} {ticks}");
    process.signal(libc::SIGTERM);
    let (code, text) = process.end();
    assert_eq!(code, 1);
    // Not a line for each of them.
    assert!(
        text.lines().count() <= 3 && text.contains("other users"),
        "{text}"
    );
}

/// While a restore waits for its VMM, nobody else uses the store. It does not wait forever, whatever
/// others do.
#[test]
fn a_restore_locks_the_store_and_has_a_deadline() {
    let (place, first) = Place::with_store();
    let path = place.0.join("socket");
    let start = Instant::now();
    let waiting = Process::listening(&place.store(), &path, 1, &["--for-restore"]);

    let (process, socket) = Process::connected(&place.store(), &[]);
    let reply = Vmm::new(socket).try_open(1, Some(&first));
    let Reply::Refused(refusal) = reply else {
        panic!("{reply:?}");
    };
    assert_eq!(refusal.outcome, Outcome::Unchanged);
    assert!(refusal.note.text().contains("another process uses"));
    assert_eq!(process.end().0, 1);
    assert!(start.elapsed() >= Duration::from_secs(5));
    // A second one does not even create its socket.
    let other = place.0.join("other");
    let mut command = serve(&place.store());
    command
        .arg("--socket")
        .arg(&other)
        .args(["--peer-user", "1", "--for-restore"]);
    let (code, text) = Process::start(&mut command).end();
    assert!(code == 1 && text.contains("another process uses"), "{text}");
    assert!(fs::symlink_metadata(&other).is_err());

    // Connections of others do not give it more time.
    let mut process = waiting;
    while process.0.try_wait().unwrap().is_none() {
        let _ = connect(&path);
        thread::sleep(Duration::from_millis(100));
        assert!(
            start.elapsed() < Duration::from_secs(40),
            "there is no deadline"
        );
    }
    assert!(start.elapsed() >= Duration::from_secs(29));
    let (code, text) = process.end();
    assert!(
        code == 1 && text.contains("not connected in time"),
        "{text}"
    );
    assert!(fs::symlink_metadata(&path).is_err());
    let (process, socket) = Process::connected(&place.store(), &[]);
    let mut vmm = Vmm::new(socket);
    vmm.open(&first);
    vmm.finish();
    assert_eq!(process.end().0, 0);
}

/// Whoever reads the messages may have stopped, for example a full disk behind a log.
#[test]
fn messages_that_nobody_reads_do_not_stop_the_guest() {
    let (place, first) = Place::with_store();
    // Each of them is a message, after the one about the connection.
    for i in 0..200 {
        fs::write(place.store().join(format!("unknown {i}")), "").unwrap();
    }
    let (reader, writer) = io::pipe().unwrap();
    let writer = OwnedFd::from(writer);
    // Fill it. The flag is for all who use the pipe, so it is removed again.
    // SAFETY: the calls have no memory operands.
    unsafe {
        let flags = libc::fcntl(writer.as_raw_fd(), libc::F_GETFL);
        libc::fcntl(writer.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK);
        let mut file = File::from(writer.try_clone().unwrap());
        while file.write(&[b'x'; 4096]).is_ok() {}
        libc::fcntl(writer.as_raw_fd(), libc::F_SETFL, flags);
    }
    let (own, other) = pair();
    let mut command = serve(&place.store());
    command.arg("--fd").arg(other.as_raw_fd().to_string());
    give(&mut command, &other);
    command
        .stdin(Stdio::null())
        .stderr(writer.try_clone().unwrap());
    let mut child = command.spawn().unwrap();
    drop(command);

    let mut vmm = Vmm::new(own);
    let opened = vmm.open(&first);
    assert!(opened.note.text().contains("200 files with unknown names"));
    vmm.activate(false);
    assert_eq!(vmm.result(set("a", 7, b"1")), 0);
    // The flags of a file that others use too are not changed.
    // SAFETY: the call has no memory operand.
    let flags = unsafe { libc::fcntl(writer.as_raw_fd(), libc::F_GETFL) };
    assert_eq!(flags & libc::O_NONBLOCK, 0);
    drop(writer);

    // Then somebody reads again, and learns how many are missing with the next message.
    let mut text = Vec::new();
    let mut reader = File::from(OwnedFd::from(reader));
    let mut buffer = [0; 65536];
    let len = reader.read(&mut buffer).unwrap();
    text.extend(&buffer[..len]);
    fs::create_dir(place.store().join("writing")).unwrap();
    assert_eq!(vmm.result(set("a", 7, b"2")), error(7));
    assert!(vmm.guest(get("a", 1)).ends_with(b"1"));
    fs::remove_dir(place.store().join("writing")).unwrap();
    assert_eq!(vmm.result(set("a", 7, b"2")), 0);
    vmm.finish();
    assert_eq!(child.wait().unwrap().code(), Some(0));
    reader.read_to_end(&mut text).unwrap();
    let text = String::from_utf8(text).unwrap();
    assert!(
        text.contains("201 messages were dropped"),
        "{}",
        text.trim_matches('x')
    );
    assert!(text.contains("a change of the UEFI variables was not stored"));
}

/// Hostile requests of a guest, through the socket and under the restrictions.
#[test]
fn a_hostile_guest_does_not_end_the_process() {
    let (place, first) = Place::with_store();
    let (process, socket) = Process::connected(&place.store(), &[]);
    let mut vmm = Vmm::new(socket);
    vmm.open(&first);
    vmm.activate(false);
    let mut random = Random(361);
    let mut results = [0; 2];
    for i in 0..30_000 {
        if i % 500 == 0 {
            vmm.ask(Request::Reset);
            let phase = random.one(&Phase::ALL);
            if phase != Phase::Start {
                vmm.ask(Request::Phase(phase));
            }
        }
        let mut request = random_request(&mut random);
        // Those that are stored have to wait, so only a few of them.
        let is_change = request[..16] == VARIABLES && request[24] == 3 && request.len() > 72;
        if is_change && i % 1000 != 0 {
            request[72] &= !1;
        }
        let answer = vmm.guest(request.clone());
        assert_eq!(answer.len(), request.len());
        let at = if request[..16] == VARIABLES { 32 } else { 36 };
        results[usize::from(long(&answer, at) == 0)] += 1;
    }
    println!("{results:?}");
    assert!(results.iter().all(|count| *count > 3_000));
    let saved = vmm.save();
    assert_eq!(saved.generation, vmm.finish());
    let (code, text) = process.end_connected();
    assert_eq!((code, text.as_str()), (0, ""));
}

/// `RLIMIT_AS` that `tivisor-launch` sets (05-isolation/03-launcher.md, 5).
const ADDRESS_SPACE: libc::rlim_t = 64 << 20;

/// The memory for each request is limited, whatever the VMM sends. So the process also works with the limit
/// of `tivisor-launch`, which would end it in the middle of a run, and with it the VM.
#[test]
fn the_most_that_a_guest_can_store_needs_little_memory() {
    let (place, first) = Place::with_store();
    let connected = |arguments: &[&str]| {
        let (own, other) = pair();
        let mut command = serve(&place.store());
        command
            .arg("--fd")
            .arg(other.as_raw_fd().to_string())
            .args(arguments);
        give(&mut command, &other);
        let limit = libc::rlimit {
            rlim_cur: ADDRESS_SPACE,
            rlim_max: ADDRESS_SPACE,
        };
        // SAFETY: the closure only makes a system call, and the kernel only reads the structure.
        unsafe {
            command.pre_exec(
                move || match libc::setrlimit(libc::RLIMIT_AS, &raw const limit) {
                    0 => Ok(()),
                    _ => Err(io::Error::last_os_error()),
                },
            )
        };
        (Process::start(&mut command), Vmm::new(own))
    };
    let check = |process: &Process, step: &str| {
        let size = |name| -> u64 {
            let size = process.status(name);
            size.strip_suffix(" kB").unwrap().parse().unwrap()
        };
        let (space, memory) = (size("VmPeak"), size("VmHWM"));
        println!("{step}: {space} KiB of address space, {memory} KiB of memory");
        // The program itself needs a part of that. Another libc could need more.
        assert!(space < 32 << 10 && memory < 16 << 10);
    };
    let change = |vmm: &mut Vmm| {
        for i in 0..10 {
            assert_eq!(vmm.result(set("last", 7, &vec![i; 30_000])), 0);
        }
    };

    let (process, mut vmm) = connected(&[]);
    vmm.open(&first);
    vmm.activate(false);
    check(&process, "started");
    change(&mut vmm);
    // 384 KiB and 256 KiB, in long and in short ones. Then the one of `change` is the last long one.
    for (attributes, count) in [(7, 5), (6, 3)] {
        for i in 0..count {
            let request = set(&format!("{attributes}{i}"), attributes, &vec![i; 65_000]);
            assert_eq!(vmm.result(request), 0);
        }
        // Those that stay are written to the disk, and only some of them in each second.
        let value = vec![1; if attributes == 7 { 500 } else { 1 }];
        let mut shorts = (0..2_000).map(|i| set(&format!("{attributes} {i}"), attributes, &value));
        let stored = shorts.position(|request| vmm.result(request) == error(9));
        println!("{stored:?} short ones");
        assert!(stored.unwrap() > 50);
    }
    check(&process, "full");
    change(&mut vmm);
    let saved = vmm.save();
    check(&process, "saved");
    let last = vmm.finish();
    assert_eq!(process.end().0, 0);

    let (process, mut vmm) = connected(&["--for-restore"]);
    vmm.open(&last);
    vmm.ask(Request::Load(saved.clone()));
    vmm.activate(true);
    change(&mut vmm);
    assert_eq!(vmm.save().state.len(), saved.state.len());
    check(&process, "restored");
    vmm.finish();
    assert_eq!(process.end().0, 0);
}

#[test]
fn only_new_and_private_directories_get_a_store() {
    let (place, _) = Place::with_store();
    let refuse = |store: &Path, expected: &str| {
        let output = create(store);
        let text = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(1), "{text}");
        assert!(output.stdout.is_empty());
        assert!(text.contains(expected), "{text}");
        assert!(text.contains(&format!("the store {store:?}: ")), "{text}");
    };
    let before = place.names();
    refuse(&place.store(), "needs an empty directory");
    assert_eq!(place.names(), before);
    refuse(&place.0.join("missing"), "No such file");
    // The message shows this as text, so the user recognizes the path, and the terminal does nothing.
    refuse(&place.0.join("a\u{1b}[2Jb"), "No such file");
    let open = place.private("open");
    fs::set_permissions(&open, fs::Permissions::from_mode(0o755)).unwrap();
    refuse(&open, "docs/uefi-variables.md has the steps");
    // Without the name, nobody can use it.
    let output = program()
        .arg("create")
        .arg(place.private("unknown"))
        .args(["--template", "none"])
        .stdout(File::create("/dev/full").unwrap())
        .output()
        .unwrap();
    let text = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.code() == Some(1) && text.contains("another empty directory"));
    // Each one gets an identity of its own.
    let (_other, one) = Place::with_store();
    let (_third, two) = Place::with_store();
    assert_ne!(one.store, two.store);
}

/// Nobody can use a store without the name of its generation, so there is none if it cannot be shown.
#[test]
fn nothing_is_created_if_nobody_can_get_its_name() {
    let place = Place::new();
    let command = || {
        let mut command = program();
        command.arg("create").arg(place.store());
        command.args(["--template", "none"]);
        command
    };
    fs::write(place.0.join("file"), "").unwrap();
    let mut closed = command();
    // SAFETY: the closure only makes one system call.
    unsafe {
        closed.pre_exec(|| {
            libc::close(libc::STDOUT_FILENO);
            Ok(())
        })
    };
    let mut only_read = command();
    only_read.stdout(File::open(place.0.join("file")).unwrap());
    let mut null = command();
    null.stdout(Stdio::null());
    for (mut command, expected) in [
        (closed, "it is closed, or is /dev/null"),
        (only_read, "cannot be written"),
        (null, "it is closed, or is /dev/null"),
    ] {
        let child = command.stderr(Stdio::piped()).spawn().unwrap();
        let output = child.wait_with_output().unwrap();
        let text = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(1), "{text}");
        assert!(text.contains(expected), "{text}");
        assert!(text.contains("Nothing was created"), "{text}");
        assert!(place.names().is_empty());
    }
    // The same directory works afterwards, also with a file.
    let output = place.0.join("file");
    let file = File::options().write(true).open(&output).unwrap();
    assert!(command().stdout(file).status().unwrap().success());
    let text = fs::read_to_string(output).unwrap();
    text.trim_end().parse::<Generation>().unwrap();
}

/// The log is the only place that keeps this if nobody looks at what the VMM has shown.
#[test]
fn the_log_says_what_happened_to_other_files() {
    let (place, first) = Place::with_store();
    let (process, socket) = Process::connected(&place.store(), &[]);
    let mut vmm = Vmm::new(socket);
    vmm.open(&first);
    vmm.activate(true);
    let last = vmm.finish();
    assert_eq!(process.end_connected(), (0, String::new()));

    let name = |sequence, end| format!("0000000000000001-{sequence:016x}.{end}");
    assert_eq!(place.names(), [name(2, "valid")]);
    // The older one cannot be renamed, because the new name exists.
    for name in [name(1, "valid"), name(1, "broken"), name(3, "prepared")] {
        let path = place.store().join(name);
        fs::write(&path, "bad").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    }
    let (process, socket) = Process::connected(&place.store(), &[]);
    let mut vmm = Vmm::new(socket);
    vmm.open(&last);
    vmm.activate(false);
    vmm.finish();
    let (code, text) = process.end_connected();
    assert_eq!(code, 0, "{text}");
    for expected in [
        name(3, "prepared") + " was removed. It was never used, and damaged",
        name(1, "valid") + " is damaged, and cannot be renamed",
    ] {
        assert_eq!(text.matches(&expected).count(), 1, "{expected}: {text}");
    }
}

/// Reasons that an administrator has to understand arrive in the VMM and in the log.
#[test]
fn stores_that_cannot_be_used_are_refused() {
    let refused = |store: &Path, arguments: &[&str], owner, generation: Option<&Generation>| {
        let (process, socket) = Process::connected(store, arguments);
        let mut vmm = Vmm::new(socket);
        let reply = vmm.try_open(owner, generation);
        let Reply::Refused(refusal) = reply else {
            panic!("{reply:?}");
        };
        assert_eq!(refusal.outcome, Outcome::Unchanged);
        let (code, text) = process.end();
        assert_eq!(code, 1);
        // The reason is often a wrong path. The VMM does not learn the right one.
        assert!(text.contains(&format!("the store {store:?}: ")), "{text}");
        let note = refusal.note.text().to_string();
        assert!(!note.contains(store.to_str().unwrap()), "{note}");
        (note, text)
    };
    let (place, first) = Place::with_store();
    // Empty, although the record knows variables. The name is shown as in the test before.
    let empty = place.private("empty\u{1b}[2J");
    let (note, _) = refused(&empty, &[], 1, Some(&first));
    assert!(note.contains("file system is mounted"), "{note}");
    // Not empty, although it should be new.
    let new = ["--for-restore", "--new-store"];
    let (note, text) = refused(&place.store(), &new, 1, Some(&first));
    assert!(note.contains("Use another directory"), "{note}");
    // Only the log has the name.
    assert!(
        !note.contains(".prepared") && text.contains(".prepared"),
        "{text}"
    );

    // A name that looks like variables, and that anybody could have chosen.
    let strange = "\u{1b}[31m evil.valid";
    fs::write(place.store().join(strange), "").unwrap();
    let (note, text) = refused(&place.store(), &[], 1, Some(&first));
    assert!(
        !note.contains("evil") && text.contains("evil"),
        "{note}, {text}"
    );
    assert!(
        text.lines()
            .flat_map(str::bytes)
            .all(|b| (0x20..0x7f).contains(&b)),
        "{text}"
    );
    fs::remove_file(place.store().join(strange)).unwrap();

    // A usual start has no way in for saved variables.
    let (process, socket) = Process::connected(&place.store(), &[]);
    let mut vmm = Vmm::new(socket);
    vmm.open(&first);
    let saved = Saved {
        generation: first.clone(),
        phase: Phase::Start,
        state: vec![1],
    };
    let result = vmm.0.call(Request::Load(saved), None);
    assert_eq!(result, Err(Fault::Closed));
    assert_eq!(process.end().0, 1);
}

#[test]
fn wrong_arguments_have_an_exit_code_of_their_own() {
    let (place, _) = Place::with_store();
    let store = place.store();
    let run = |arguments: &[&str]| {
        let output = program()
            .args(arguments)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        (output.status.code().unwrap(), output)
    };
    let store = store.to_str().unwrap();
    for arguments in [
        &[][..],
        &["other"],
        &["serve"],
        &["serve", store],
        &["serve", store, "--fd"],
        &["create", store],
    ] {
        let (code, output) = run(arguments);
        assert_eq!(code, 2, "{arguments:?}");
        assert!(output.stdout.is_empty() && output.stderr.ends_with(b"--help\n"));
    }
    // A name can neither change the terminal nor look like another message.
    let (code, output) = run(&["other\u{1b}[2J\nsecond \u{e9}"]);
    let text = String::from_utf8(output.stderr).unwrap();
    assert_eq!(code, 2);
    let (line, rest) = text.split_once('\n').unwrap();
    assert!(
        rest.is_empty() && line.chars().all(|c| (' '..='~').contains(&c)),
        "{text:?}"
    );
    for arguments in [["--help"], ["--version"]] {
        let (code, output) = run(&arguments);
        assert!(code == 0 && output.stderr.is_empty() && !output.stdout.is_empty());
    }
    // Descriptors that are not open, or not what they should be.
    for arguments in [
        &["serve", store, "--fd", "77"][..],
        &["serve", store, "--listen-fd", "77", "--peer-user", "1000"],
    ] {
        assert_eq!(run(arguments).0, 1, "{arguments:?}");
    }
    let (_own, other) = pair();
    let mut command = serve(Path::new(store));
    command
        .arg("--listen-fd")
        .arg(other.as_raw_fd().to_string());
    command.args(["--peer-user", "1000"]);
    give(&mut command, &other);
    let (code, text) = Process::start(&mut command).end();
    assert!(
        code == 1 && text.contains("waits for connections"),
        "{text}"
    );
    // A number that can be anybody.
    let path = place.0.join("socket");
    let path = path.to_str().unwrap();
    // A restore would not wait for ever if it accepted the number.
    let mut arguments = vec!["serve", store, "--socket", path, "--peer-user", "65534"];
    arguments.push("--for-restore");
    let (code, output) = run(&arguments);
    assert_eq!(code, 1);
    let text = String::from_utf8(output.stderr).unwrap();
    assert!(text.contains("can be anybody"), "{text}");
}
