//! The socket of `tivisor run --api`, with the real program. What does not need a VM is tested
//! in `src/api/tests.rs`.

use std::ffi::CString;
use std::fs::{self, File};
use std::io::{self, BufRead, ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

#[macro_use]
mod common;
#[path = "common/boot.rs"]
mod boot;
#[path = "common/descriptors.rs"]
mod descriptors;
#[path = "common/directory.rs"]
mod directory;
#[path = "api/hidden.rs"]
mod hidden;
#[path = "common/pass.rs"]
mod pass;
#[path = "api/save.rs"]
mod save;
#[path = "api/start.rs"]
mod start;
use boot::bzimage;
use descriptors::send_descriptors;
use directory::Directory;

/// Only for something that has gone wrong, also on a busy host.
const TIMEOUT: Duration = Duration::from_secs(600);

const SERVICE: &str = "org.varlink.service";
const VM: &str = "io.github.tjst-t.tivisor.vm0";
/// The threads for the socket.
const THREADS: [&str; 5] = [
    "api",
    "api-close",
    "api-control",
    "api-operation",
    "console",
];
const DEFINITION: &str =
    include_str!("../../../docs/spec/02-management-api/io.github.tjst-t.tivisor.vm0.varlink");

// Prints a character again and again, with pauses.
machine_code!(
    tick,
    "mov edx, 0x3f8",
    "mov al, 0x2e",
    "2: out dx, al",
    "mov ecx, 100000",
    "3: dec ecx",
    "jnz 3b",
    "jmp 2b",
);

// Prints a character and resets the VM.
machine_code!(
    reset,
    "mov edx, 0x3f8",
    "mov al, 0x2e",
    "out dx, al",
    "mov edx, 0xcf9",
    "mov al, 0x06",
    "out dx, al",
    "2: hlt",
    "jmp 2b",
);

// Turns the power off.
machine_code!(
    power_off,
    "mov edx, 0x605",
    "mov al, 0x20",
    "out dx, al",
    "2: hlt",
    "jmp 2b",
);

// Prints a character, and turns the power off when the button is pressed.
machine_code!(
    power_off_on_button,
    "mov edx, 0x602",
    "mov eax, 0x100",
    "out dx, ax",
    "mov edx, 0x3f8",
    "mov al, 0x2e",
    "out dx, al",
    "mov edx, 0x600",
    "1: pause",
    "in ax, dx",
    "test ax, 0x100",
    "jz 1b",
    "mov edx, 0x605",
    "mov al, 0x20",
    "out dx, al",
    "2: hlt",
    "jmp 2b",
);

impl Directory {
    fn socket(&self) -> PathBuf {
        self.0.join("api")
    }

    fn kernel(&self, code: &[u8]) -> PathBuf {
        let path = self.0.join("kernel");
        fs::write(&path, bzimage(code)).unwrap();
        path
    }

    /// A kernel that `tivisor` waits for until the test writes it.
    fn kernel_pipe(&self) -> PathBuf {
        let path = self.0.join("kernel");
        let name = CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: the name is a valid string.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        path
    }
}

/// `tivisor run` with a socket. It is killed if the test fails.
struct Vmm {
    process: Child,
    socket: PathBuf,
    /// How much the guest has printed.
    printed: Arc<AtomicU64>,
}

impl Vmm {
    fn start(socket: &Path, kernel: &Path) -> Self {
        Self::start_with(&["--api".as_ref(), socket], socket, kernel)
    }

    fn start_with(arguments: &[&Path], socket: &Path, kernel: &Path) -> Self {
        Self::start_command(Self::command(arguments, kernel), socket)
    }

    fn command(arguments: &[&Path], kernel: &Path) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_tivisor"));
        command
            .args(["run", "--cpus=1", "--memory-mib=64", "--kernel"])
            .arg(kernel)
            .args(arguments);
        command
    }

    fn start_command(mut command: Command, socket: &Path) -> Self {
        let mut process = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut output = process.stdout.take().unwrap();
        let printed = Arc::<AtomicU64>::default();
        let counter = Arc::clone(&printed);
        thread::spawn(move || {
            let mut buffer = [0; 4096];
            while let Ok(length @ 1..) = output.read(&mut buffer) {
                counter.fetch_add(length as u64, Ordering::Relaxed);
            }
        });
        Self {
            process,
            socket: socket.into(),
            printed,
        }
    }

    /// Waits until the condition is true. The process must not end before that.
    #[track_caller]
    fn wait_until(&mut self, what: &str, mut condition: impl FnMut(&Self) -> bool) {
        let start = Instant::now();
        while !condition(self) {
            if let Some(status) = self.process.try_wait().unwrap() {
                panic!("{what}: {status}, {}", self.errors());
            }
            assert!(start.elapsed() < TIMEOUT, "{what}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// Connects as soon as the socket is there.
    #[track_caller]
    fn first_connection(&mut self) -> UnixStream {
        self.wait_until("the socket", |vmm| UnixStream::connect(&vmm.socket).is_ok());
        connect(&self.socket).unwrap()
    }

    /// Waits until the guest does something.
    #[track_caller]
    fn wait_for_guest(&mut self) {
        let before = self.printed.load(Ordering::Relaxed);
        self.wait_until("the guest continues", |vmm| {
            vmm.printed.load(Ordering::Relaxed) > before
        });
    }

    /// Writes the kernel to [`Directory::kernel_pipe`].
    #[track_caller]
    fn send_kernel(&mut self, pipe: &Path, code: &[u8]) {
        let mut writer = None;
        self.wait_until("the kernel is read", |_| {
            // Fails while nobody reads, instead of waiting for that.
            let mut options = File::options();
            options.write(true).custom_flags(libc::O_NONBLOCK);
            writer = options.open(pipe).ok();
            writer.is_some()
        });
        fs::write(pipe, bzimage(code)).unwrap();
        drop(writer);
    }

    /// The output of `tivisor status`.
    #[track_caller]
    fn status(&self, arguments: &[&str]) -> String {
        let start = Instant::now();
        loop {
            let (code, output, errors) = tivisor_status(&self.socket, arguments);
            // A busy host can need longer than the command waits.
            if !errors.ends_with("timed out\n") || start.elapsed() > TIMEOUT {
                assert_eq!((code, &*errors), (Some(0), ""));
                return output;
            }
        }
    }

    fn signal(&self, signal: libc::c_int) {
        // SAFETY: the process was not waited for yet, so the ID is still its own.
        assert_eq!(unsafe { libc::kill(self.process.id() as i32, signal) }, 0);
    }

    fn wait(&mut self) -> ExitStatus {
        let start = Instant::now();
        loop {
            if let Some(status) = self.process.try_wait().unwrap() {
                return status;
            }
            assert!(start.elapsed() < TIMEOUT, "the process does not end");
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// The messages, after the process has ended.
    fn errors(&mut self) -> String {
        let mut text = Vec::new();
        let errors = self.process.stderr.as_mut().unwrap();
        errors.read_to_end(&mut text).unwrap();
        String::from_utf8(text).unwrap()
    }

    fn proc(&self, name: &str) -> PathBuf {
        format!("/proc/{}/{name}", self.process.id()).into()
    }

    /// The number of open descriptors. What they are of is not visible to other processes, because
    /// the process protects its memory.
    fn descriptors(&self) -> u64 {
        fs::metadata(self.proc("fd")).unwrap().len()
    }

    /// The sockets of the process: the one that listens, and one for each connection.
    fn sockets(&self) -> usize {
        let sockets = fs::read_to_string(self.proc("net/unix")).unwrap();
        let path = self.socket.to_str().unwrap();
        sockets.lines().filter(|line| line.ends_with(path)).count()
    }

    /// The number of open descriptors when the VM runs and there is no connection.
    #[track_caller]
    fn descriptors_without_clients(&mut self) -> u64 {
        self.wait_for_guest();
        self.wait_until("the connections are closed", |vmm| vmm.sockets() == 1);
        self.descriptors()
    }

    /// The directories in `/proc` of the threads with this name.
    fn threads(&self, name: &str) -> Vec<PathBuf> {
        let entries = fs::read_dir(self.proc("task")).unwrap();
        let paths = entries.map(|e| e.unwrap().path());
        paths
            .filter(|path| {
                let comm = fs::read_to_string(path.join("comm"));
                comm.is_ok_and(|comm| comm.trim_end() == name)
            })
            .collect()
    }
}

impl Drop for Vmm {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

fn connect(path: &Path) -> io::Result<UnixStream> {
    let client = UnixStream::connect(path)?;
    client.set_read_timeout(Some(TIMEOUT))?;
    client.set_write_timeout(Some(TIMEOUT))?;
    Ok(client)
}

/// Runs `tivisor status`. Returns the exit code and the outputs.
fn tivisor_status(socket: &Path, arguments: &[&str]) -> (Option<i32>, String, String) {
    client("status", socket, arguments)
}

/// Runs a command that sends one request.
fn client(command: &str, socket: &Path, arguments: &[&str]) -> (Option<i32>, String, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_tivisor"))
        .args([command, "--api"])
        .arg(socket)
        .args(arguments)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let text = |bytes| String::from_utf8(bytes).unwrap();
    (
        output.status.code(),
        text(output.stdout),
        text(output.stderr),
    )
}

fn request(method: &str) -> Vec<u8> {
    format!("{{\"method\":\"{method}\"}}\0").into()
}

/// Receives one reply. An error means that the connection was closed.
fn receive(client: &mut UnixStream) -> io::Result<String> {
    let mut reply = Vec::new();
    let mut byte = [0];
    loop {
        client.read_exact(&mut byte)?;
        if byte == [0] {
            return Ok(String::from_utf8(reply).unwrap());
        }
        reply.push(byte[0]);
    }
}

fn call(client: &mut UnixStream, request: &[u8]) -> io::Result<String> {
    client.write_all(request)?;
    receive(client)
}

#[track_caller]
fn check_info(client: &mut UnixStream) {
    let info = call(client, &request("org.varlink.service.GetInfo")).unwrap();
    assert!(
        info.starts_with(r#"{"parameters":{"vendor":"TiVisor","#),
        "{info}"
    );
}

/// Whether a new connection gets a reply.
fn works(socket: &Path) -> bool {
    let info = request("org.varlink.service.GetInfo");
    connect(socket)
        .and_then(|mut c| call(&mut c, &info))
        .is_ok()
}

#[test]
fn the_api_works_before_the_vm_exists_and_until_the_power_is_off() {
    let files = Directory::for_sockets();
    let (socket, kernel) = (files.socket(), files.kernel_pipe());
    let mut vmm = Vmm::start(&socket, &kernel);
    let mut client = vmm.first_connection();
    check_info(&mut client);
    let metadata = fs::metadata(&socket).unwrap();
    assert!(metadata.file_type().is_socket());
    assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
    // Only now, the VM can start.
    vmm.send_kernel(&kernel, power_off());
    let status = vmm.wait();
    assert_eq!(status.code(), Some(0), "{}", vmm.errors());
    assert!(!socket.exists());
    assert!(receive(&mut client).is_err());
}

/// The number of the first member with this name.
#[track_caller]
fn number(reply: &str, name: &str) -> u64 {
    let (_, rest) = reply.split_once(&format!("\"{name}\":")).unwrap();
    let end = rest.find(|c: char| !c.is_ascii_digit()).unwrap();
    rest[..end].parse().unwrap()
}

#[track_caller]
fn assert_contains(text: &str, parts: &[&str]) {
    for part in parts {
        assert!(text.contains(part), "{part} is not in {text}");
    }
}

#[test]
fn the_status_follows_the_vm() {
    let files = Directory::for_sockets();
    // Not every file system for temporary files has direct I/O.
    let disks = Directory::new_in(Path::new(env!("CARGO_TARGET_TMPDIR")));
    let disk = disks.0.join("disk");
    fs::write(&disk, [0; 4096]).unwrap();
    let (socket, kernel) = (files.socket(), files.kernel_pipe());
    let arguments = ["--api".as_ref(), &*socket, "--disk".as_ref(), &disk];
    let mut vmm = Vmm::start_with(&arguments, &socket, &kernel);
    vmm.first_connection();
    let creating = vmm.status(&["--json"]);
    let expected = [
        r#""summary":{"state":"creating","pause_reasons":[],"boot":0,"sequence":0}"#,
        r#""vcpus":[],"ram_bytes":67108864,"devices":[],"resets":{"count":0}"#,
        r#""isolation":{"enabled":true,"seccomp":"pending","landlock":""#,
    ];
    assert_contains(&creating, &expected);
    vmm.send_kernel(&kernel, tick());
    vmm.wait_for_guest();

    let running = vmm.status(&["--json"]);
    let expected = [
        r#""summary":{"state":"running","pause_reasons":[],"boot":0,"#,
        concat!(
            r#""devices":[{"id":"rng/rng0","slot":1,"state":"active"},"#,
            r#"{"id":"disks/disk0","slot":2,"state":"active"}]"#
        ),
        r#""blockers":[],"isolation":{"enabled":true,"seccomp":"all","landlock":""#,
    ];
    assert_contains(&running, &expected);
    assert!(number(&running, "sequence") >= 1, "{running}");
    let thread = number(&running, "thread");
    let name = fs::read_to_string(vmm.proc(&format!("task/{thread}/comm"))).unwrap();
    assert_eq!(name, "vcpu-0\n");
    let is_supported = !running.contains("unsupported");
    let landlock = match is_supported {
        true => ["\"pending\"", "\"active\""],
        false => ["\"unsupported\",\"error\""; 2],
    };
    for (status, landlock) in [creating, running].iter().zip(landlock) {
        assert_contains(status, &[&format!("\"landlock\":{landlock}")]);
    }
    let text = vmm.status(&[]);
    let expected = [
        "State:          running\n",
        "vCPUs:          1\n",
        "Device:         disks/disk0 (slot 2): active\n",
    ];
    assert_contains(&text, &expected);
}

/// The guest resets itself again and again.
#[test]
fn the_status_counts_the_resets() {
    let files = Directory::for_sockets();
    let mut vmm = Vmm::start(&files.socket(), &files.kernel(reset()));
    let mut client = vmm.first_connection();
    let get_status = request(&format!("{VM}.GetStatus"));
    let mut status = move || call(&mut client, &get_status).unwrap();
    let (mut boot, mut sequence) = (0, 0);
    vmm.wait_until("resets", |_| {
        let status = status();
        let new = number(&status, "sequence");
        // Each VM until the last one had an event for its start and one for its end. Only the last
        // of them may have been missing.
        assert!(new >= sequence && new + 1 >= 2 * boot, "{boot} {status}");
        assert!(number(&status, "boot") >= boot, "{boot} {status}");
        assert!(!status.contains("\"error\""), "{status}");
        (boot, sequence) = (number(&status, "boot"), new);
        assert_eq!(number(&status, "count"), boot, "{status}");
        let has_reason = status.contains(r#""last_reason":"guest""#);
        assert_eq!(has_reason, boot > 0, "{status}");
        boot >= 20
    });
}

#[test]
fn the_status_tells_that_the_isolation_is_off() {
    let files = Directory::for_sockets();
    let (socket, kernel) = (files.socket(), files.kernel(tick()));
    let arguments = ["--api".as_ref(), &*socket, "--isolation=off".as_ref()];
    let mut vmm = Vmm::start_with(&arguments, &socket, &kernel);
    vmm.first_connection();
    for _ in 0..2 {
        let expected = r#""isolation":{"enabled":false,"seccomp":"some","landlock":"off"}"#;
        assert_contains(&vmm.status(&["--json"]), &[expected]);
        vmm.wait_for_guest();
    }
}

#[test]
fn the_exit_code_tells_whether_the_request_was_sent() {
    let files = Directory::for_sockets();
    let socket = files.socket();
    let code = |arguments: &[&str]| tivisor_status(&socket, arguments).0;
    let (missing, output, errors) = tivisor_status(&socket, &[]);
    assert_eq!((missing, &*output), (Some(1), ""));
    assert_contains(&errors, &["tivisor: error: ", "cannot send the request"]);
    assert_eq!(code(&["--jso"]), Some(2));
    let listener = UnixListener::bind(&socket).unwrap();
    let server = thread::spawn(move || {
        let (mut client, _) = listener.accept().unwrap();
        receive(&mut client).unwrap()
    });
    // It takes the request and ends the connection.
    assert_eq!(code(&[]), Some(4));
    assert_contains(&server.join().unwrap(), &["GetStatus"]);
}

#[test]
fn a_reset_does_not_end_a_connection() {
    let files = Directory::for_sockets();
    let mut vmm = Vmm::start(&files.socket(), &files.kernel(reset()));
    let mut client = vmm.first_connection();
    for _ in 0..3 {
        vmm.wait_for_guest();
        check_info(&mut client);
    }
}

#[test]
fn a_signal_removes_the_socket() {
    for has_vm in [false, true] {
        let files = Directory::for_sockets();
        let socket = files.socket();
        let kernel = if has_vm {
            files.kernel(tick())
        } else {
            files.kernel_pipe()
        };
        let mut vmm = Vmm::start(&socket, &kernel);
        let mut client = vmm.first_connection();
        if has_vm {
            vmm.wait_for_guest();
        } else {
            check_info(&mut client);
        }
        // It was only changed for the socket.
        let status = fs::read_to_string(vmm.proc("status")).unwrap();
        let own = fs::read_to_string("/proc/self/status").unwrap();
        let umask = |status: &str| {
            let line = status.lines().find(|line| line.starts_with("Umask:"));
            line.unwrap().to_owned()
        };
        assert_eq!(umask(&status), umask(&own));
        vmm.signal(libc::SIGTERM);
        assert_eq!(vmm.wait().code(), Some(143), "{}", vmm.errors());
        assert!(!socket.exists());
    }
}

#[test]
fn a_vm_that_cannot_start_leaves_no_socket() {
    let files = Directory::for_sockets();
    let socket = files.socket();
    // This can be found, so the socket is created, but not read.
    let mut vmm = Vmm::start(&socket, &files.0);
    assert_eq!(vmm.wait().code(), Some(1));
    assert!(vmm.errors().contains("cannot read --kernel"));
    assert!(!socket.exists());
}

/// The process can have one more descriptor each time, so it fails at one place after another.
#[test]
fn a_start_without_enough_descriptors_leaves_no_socket() {
    let files = Directory::for_sockets();
    let (socket, kernel) = (files.socket(), files.kernel(power_off()));
    let mut messages = Vec::new();
    // The loader of the program needs the first one.
    for limit in 4..200 {
        let mut command = Vmm::command(&["--api".as_ref(), &socket], &kernel);
        let limit = libc::rlimit {
            rlim_cur: limit,
            rlim_max: limit,
        };
        let prepare = move || {
            // Whoever has started this test can have left more descriptors open. They are not
            // closed yet, because the standard library still uses one to report a failed `exec`.
            let flag = libc::CLOSE_RANGE_CLOEXEC;
            // SAFETY: the calls have no memory operand but the limit, which is valid.
            let failed = unsafe {
                libc::syscall(libc::SYS_close_range, 3, u32::MAX, flag) != 0
                    || libc::setrlimit(libc::RLIMIT_NOFILE, &limit) != 0
            };
            match failed {
                true => Err(io::Error::last_os_error()),
                false => Ok(()),
            }
        };
        // SAFETY: the closure only makes system calls, which are allowed between `fork` and `exec`.
        unsafe { command.pre_exec(prepare) };
        let mut vmm = Vmm::start_command(command, &socket);
        let code = vmm.wait().code();
        let errors = vmm.errors();
        assert!(!socket.exists(), "{}: {errors}", limit.rlim_cur);
        if code == Some(0) {
            // Before and after there was a file.
            for message in ["cannot create the socket", "cannot start the VM: Too many"] {
                assert!(
                    messages.iter().any(|m: &String| m.contains(message)),
                    "{messages:?}"
                );
            }
            return;
        }
        assert_eq!(code, Some(1), "{}: {errors}", limit.rlim_cur);
        messages.push(errors);
    }
    panic!("{messages:?}");
}

/// The thread sleeps while requests are delayed, even if more of them have already arrived.
#[test]
fn a_delay_needs_no_cpu_time() {
    let files = Directory::for_sockets();
    let mut vmm = Vmm::start(&files.socket(), &files.kernel(tick()));
    let mut client = vmm.first_connection();
    let info = request("org.varlink.service.GetInfo");
    // 50 at once, and then 50 in each second.
    client.write_all(&info.repeat(200)).unwrap();
    receive(&mut client).unwrap();
    // This one stays in the socket until the others are done.
    client.write_all(&info).unwrap();
    for _ in 0..200 {
        receive(&mut client).unwrap();
    }
    let threads = vmm.threads("api");
    let stat = fs::read_to_string(threads[0].join("stat")).unwrap();
    // The fields after the name, which can have spaces. The times are in 1/100 s.
    let (_, fields) = stat.rsplit_once(") ").unwrap();
    let fields: Vec<_> = fields.split(' ').collect();
    let used: u64 = fields[11..13]
        .iter()
        .map(|f| f.parse::<u64>().unwrap())
        .sum();
    // Of 3 seconds.
    assert!(used < 50, "{used}");
}

/// It can belong to another VM.
#[test]
fn what_is_already_at_the_path_is_not_changed() {
    let files = Directory::for_sockets();
    let (socket, kernel) = (files.socket(), files.kernel(tick()));
    let run = |expected: &str| {
        let mut vmm = Vmm::start(&socket, &kernel);
        assert_eq!(vmm.wait().code(), Some(1));
        let errors = vmm.errors();
        assert!(errors.contains("cannot create the socket"), "{errors}");
        assert!(errors.contains(expected), "{errors}");
    };
    let listener = UnixListener::bind(&socket).unwrap();
    run("hint: something is already there");
    drop(UnixStream::connect(&socket).unwrap());
    drop(listener);
    // Also if nobody listens any more.
    run("hint: something is already there");
    fs::remove_file(&socket).unwrap();
    fs::write(&socket, "data").unwrap();
    run("hint: something is already there");
    assert_eq!(fs::read(&socket).unwrap(), b"data");
    fs::remove_file(&socket).unwrap();
    // Not even what a symbolic link names is created.
    std::os::unix::fs::symlink(files.0.join("other"), &socket).unwrap();
    run("hint: something is already there");
    assert!(!files.0.join("other").exists());
    fs::remove_file(&socket).unwrap();

    let missing = files.0.join("missing/api");
    let mut vmm = Vmm::start(&missing, &kernel);
    assert_eq!(vmm.wait().code(), Some(1));
    let errors = vmm.errors();
    assert!(errors.contains("No such file or directory"), "{errors}");
}

#[test]
fn a_new_file_at_the_path_is_kept() {
    let files = Directory::for_sockets();
    let socket = files.socket();
    let mut vmm = Vmm::start(&socket, &files.kernel(tick()));
    vmm.first_connection();
    // Created while the socket exists, so the inode is another one.
    let new = files.0.join("new");
    fs::write(&new, "data").unwrap();
    fs::rename(&new, &socket).unwrap();
    vmm.signal(libc::SIGTERM);
    assert_eq!(vmm.wait().code(), Some(143), "{}", vmm.errors());
    assert_eq!(fs::read(&socket).unwrap(), b"data");
}

/// The process ends in the same way if it cannot look at the socket or cannot remove it.
#[test]
fn a_socket_that_cannot_be_removed_does_not_change_the_end() {
    // Without a permission to search the directory, to change it, and without the directory.
    for mode in [Some(0o600), Some(0o500), None] {
        let files = Directory::for_sockets();
        let directory = files.0.join("private");
        fs::create_dir(&directory).unwrap();
        let socket = directory.join("api");
        let mut vmm = Vmm::start(&socket, &files.kernel(tick()));
        vmm.first_connection();
        vmm.wait_for_guest();
        match mode {
            Some(mode) => fs::set_permissions(&directory, PermissionsExt::from_mode(mode)).unwrap(),
            None => fs::rename(&directory, files.0.join("moved")).unwrap(),
        }
        vmm.signal(libc::SIGTERM);
        let code = vmm.wait().code();
        if mode.is_some() {
            fs::set_permissions(&directory, PermissionsExt::from_mode(0o700)).unwrap();
            // The permissions do not stop root.
            // SAFETY: the call has no preconditions.
            if unsafe { libc::geteuid() } != 0 {
                assert!(socket.exists(), "{mode:?}");
            } else {
                println!("NOT TESTED, because root can delete everywhere");
            }
        }
        assert_eq!(code, Some(143), "{mode:?}: {}", vmm.errors());
    }
}

#[test]
fn without_the_argument_there_is_no_api() {
    let files = Directory::for_sockets();
    let mut vmm = Vmm::start_with(&[], &files.socket(), &files.kernel(tick()));
    vmm.wait_for_guest();
    for name in THREADS {
        assert_eq!(vmm.threads(name).len(), 0, "{name}");
    }
    assert_eq!(vmm.sockets(), 0);
    let descriptors = vmm.descriptors();
    let mut other = Vmm::start(&files.socket(), &files.kernel(tick()));
    other.wait_for_guest();
    assert!(other.descriptors() > descriptors);
    // Nobody waits for this signal, so it does what it does to other programs.
    vmm.signal(libc::SIGUSR2);
    assert_eq!(vmm.wait().signal(), Some(libc::SIGUSR2));
}

/// The inode of a file that was removed can be used again. The one of the socket is not, also after
/// somebody has removed the file.
#[test]
fn a_new_socket_after_a_removed_one_is_kept() {
    let files = Directory::for_sockets();
    let socket = files.socket();
    // Without the isolation, the test can see the descriptors.
    let arguments = ["--isolation=off".as_ref(), "--api".as_ref(), &*socket];
    let mut vmm = Vmm::start_with(&arguments, &socket, &files.kernel(tick()));
    vmm.first_connection();
    // The VMM has the file open. Its other descriptors do not name the path.
    let entries = fs::read_dir(vmm.proc("fd")).unwrap();
    let is_open = entries
        .filter_map(|entry| fs::read_link(entry.unwrap().path()).ok())
        .any(|file| file == socket);
    assert!(is_open);
    fs::remove_file(&socket).unwrap();
    let _new = UnixListener::bind(&socket).unwrap();
    vmm.signal(libc::SIGTERM);
    assert_eq!(vmm.wait().code(), Some(143), "{}", vmm.errors());
    assert!(socket.exists());
}

/// Sends every kind of request, with and without descriptors. A system call that the thread may
/// not make would end the process.
fn send_every_request(vmm: &mut Vmm, directory: &Directory) {
    let socket = vmm.socket.clone();
    let connect = || connect(&socket).unwrap();
    let path = directory.0.join("file");
    let file = File::create(&path).unwrap();
    let files = [file.as_raw_fd(); 5];
    let info = request("org.varlink.service.GetInfo");

    let mut client = connect();
    check_info(&mut client);
    let connected = vmm.descriptors();
    for interface in [SERVICE, VM] {
        let request = format!(
            "{{\"method\":\"{SERVICE}.GetInterfaceDescription\",\
             \"parameters\":{{\"interface\":\"{interface}\"}}}}\0"
        );
        let reply = call(&mut client, request.as_bytes()).unwrap();
        assert!(
            reply.contains(&format!("\\ninterface {interface}\\n")),
            "{reply}"
        );
    }

    // One reply each, and the connection continues.
    let mut replies: Vec<(_, String, String)> = Vec::new();
    let methods = DEFINITION.lines().filter_map(|l| l.strip_prefix("method "));
    for method in methods {
        let (name, _) = method.split_once('(').unwrap();
        let request = request(&format!("{VM}.{name}"));
        let error = |name| format!(r#"{{"error":"{name}""#);
        let (without, with) = match name {
            "GetCapabilities" => (r#"{"parameters":{"version":"#.into(), true),
            "GetStatus" => (r#"{"parameters":{"status":"#.into(), true),
            // They would do what they say. With descriptors, they do not.
            "Terminate" | "Pause" | "PressPowerButton" | "Reset" => (String::new(), true),
            "Resume" => (error(format!("{VM}.NotAllowed")), false),
            // A connection with this has no other replies, so it needs one of its own.
            "Subscribe" => (error(format!("{SERVICE}.ExpectedMore")), false),
            "OpenConsole" => (error(format!("{SERVICE}.ExpectedUpgrade")), false),
            "ListJobs" => (r#"{"parameters":{"jobs":[]}"#.into(), true),
            // Not without their parameters.
            "Save" | "GetJob" | "CancelJob" => {
                (error(format!("{SERVICE}.InvalidParameter")), false)
            }
            name => panic!("{name} is new"),
        };
        let with = match with {
            true => error(format!("{VM}.DescriptorRejected")),
            false => without.clone(),
        };
        replies.push((request, without, with));
    }
    assert!(replies.len() > 10);
    for (request, error) in [
        (request(&format!("{VM}.No")), "MethodNotFound"),
        (request("org.example.No"), "InterfaceNotFound"),
        (b"{}\0".into(), "InvalidParameter"),
    ] {
        let error = format!(r#"{{"error":"{SERVICE}.{error}""#);
        replies.push((request, error.clone(), error));
    }
    for (request, without, with) in &replies {
        for count in [0, 1, 4] {
            if count == 0 && without.is_empty() {
                continue;
            }
            let sent = send_descriptors(&client, request, &files[..count]).unwrap();
            assert_eq!(sent, request.len());
            let reply = receive(&mut client).unwrap();
            let expected = if count == 0 { without } else { with };
            assert!(reply.starts_with(expected), "{reply}");
            // On a busy host, too many could wait for that, and the next ones are refused.
            vmm.wait_until("the descriptors are closed", |vmm| {
                vmm.descriptors() == connected
            });
        }
    }
    client
        .write_all(b"{\"method\":\"a.B\",\"oneway\":true}\0")
        .unwrap();
    check_info(&mut client);

    // The console. A descriptor with its request is an error, and one with its input ends it.
    let open = format!("{{\"method\":\"{VM}.OpenConsole\",\"upgrade\":true}}\0");
    let mut console = connect();
    send_descriptors(&console, open.as_bytes(), &files[..1]).unwrap();
    let reply = receive(&mut console).unwrap();
    assert!(reply.contains("DescriptorRejected"), "{reply}");
    let reply = call(&mut console, open.as_bytes()).unwrap();
    assert!(reply.starts_with(r#"{"parameters":{"#), "{reply}");
    // The guest writes all the time.
    console.read_exact(&mut [0; 100]).unwrap();
    console.write_all(b"input").unwrap();
    send_descriptors(&console, b"more", &files[..1]).unwrap();
    while let Ok(1..) = console.read(&mut [0; 4096]) {}
    vmm.wait_until("the descriptors are closed", |vmm| {
        vmm.descriptors() == connected
    });

    // No reply, and the connection ends. If the server closes it with data that it has not
    // read, that is an error for the client.
    let save = request(&format!("{VM}.Save"));
    let status = request(&format!("{VM}.GetStatus"));
    let two = [&save[..], &save].concat();
    let long = vec![b' '; 70_000];
    let cases: [(&[u8], &[RawFd]); 6] = [
        (&info, &files[..1]),
        (&save, &files),
        (&two, &files[..2]),
        (b"{\"a\":1,\"a\":1}\0", &files[..2]),
        (b"no\0", &[]),
        (&long, &[]),
    ];
    for (request, files) in cases {
        let mut client = connect();
        let _ = send_descriptors(&client, request, files);
        let error = receive(&mut client).unwrap_err().kind();
        let is_end = matches!(
            error,
            ErrorKind::UnexpectedEof | ErrorKind::ConnectionReset | ErrorKind::BrokenPipe
        );
        assert!(is_end, "{error}");
    }

    // The client ends in a request, before it was read, and before it takes the reply.
    send_descriptors(&connect(), b"{", &files[..4]).unwrap();
    send_descriptors(&connect(), &save, &files[..4]).unwrap();
    send_descriptors(&connect(), &status, &files[..4]).unwrap();
    send_descriptors(&connect(), &status, &[]).unwrap();
    drop(connect());
    check_info(&mut connect());
}

/// Waits until only so many descriptors are open. The others are closed on another thread.
#[track_caller]
fn wait_for_descriptors(vmm: &mut Vmm, expected: u64) {
    vmm.wait_until("all descriptors are closed", |vmm| {
        vmm.descriptors() == expected
    });
}

#[test]
fn no_request_leaves_a_descriptor_or_ends_the_process() {
    let files = Directory::for_sockets();
    let mut vmm = Vmm::start(&files.socket(), &files.kernel(tick()));
    vmm.first_connection();
    let before = vmm.descriptors_without_clients();
    for name in THREADS {
        let threads = vmm.threads(name);
        assert_eq!(threads.len(), 1, "{name}");
        // The system calls are filtered.
        let status = fs::read_to_string(threads[0].join("status")).unwrap();
        assert!(status.contains("Seccomp:\t2\n"), "{name}: {status}");
    }
    for _ in 0..3 {
        send_every_request(&mut vmm, &files);
        wait_for_descriptors(&mut vmm, before);
    }
    vmm.wait_for_guest();
}

/// Connections as many as possible that all do something wrong. Another one works in time, and
/// the guest does not wait.
fn disturb(vmm: &mut Vmm, seconds: u64) {
    let before = vmm.descriptors_without_clients();
    let socket = vmm.socket.clone();
    let describe = format!(
        "{{\"method\":\"{SERVICE}.GetInterfaceDescription\",\
         \"parameters\":{{\"interface\":\"{VM}\"}}}}\0"
    );
    // None takes its replies, or none completes its request.
    for data in [describe.repeat(45).as_bytes(), b"{"] {
        let start = Instant::now();
        let clients: Vec<_> = (0..16)
            .map(|_| {
                let mut client = connect(&socket).unwrap();
                client.write_all(data).unwrap();
                client
            })
            .collect();
        vmm.wait_for_guest();
        vmm.wait_until("a new connection works", |_| works(&socket));
        // There was room for all of them, so this could not work before. The replies that nobody
        // takes also have to be more than the buffer of a socket, by default 208 KiB.
        assert!(start.elapsed() >= Duration::from_secs(10));
        drop(clients);
        wait_for_descriptors(vmm, before);
    }

    // Requests without a pause, and connections that end at once.
    let is_over = AtomicBool::new(false);
    thread::scope(|scope| {
        let guard = SetAtEnd(&is_over);
        for i in 0..10 {
            let (socket, is_over) = (&socket, &is_over);
            scope.spawn(move || {
                let requests = request(&format!("{SERVICE}.GetInfo")).repeat(100);
                while !is_over.load(Ordering::Relaxed) {
                    let Ok(mut client) = connect(socket) else {
                        continue;
                    };
                    let mut taken = [0; 4096];
                    while i < 5
                        && !is_over.load(Ordering::Relaxed)
                        && client.write_all(&requests).is_ok()
                    {
                        // About as much as the replies have.
                        for _ in 0..5 {
                            let _ = client.read(&mut taken);
                        }
                    }
                }
            });
        }
        let start = Instant::now();
        loop {
            vmm.wait_for_guest();
            vmm.wait_until("a new connection works", |_| works(&socket));
            if start.elapsed() > Duration::from_secs(seconds) {
                break;
            }
        }
        drop(guard);
    });
}

/// Also ends the other threads if the test fails.
struct SetAtEnd<'a>(&'a AtomicBool);

impl Drop for SetAtEnd<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

#[test]
fn bad_clients_do_not_stop_the_guest_or_the_api() {
    let files = Directory::for_sockets();
    let mut vmm = Vmm::start(&files.socket(), &files.kernel(tick()));
    vmm.first_connection();
    disturb(&mut vmm, 1);
}

#[test]
#[ignore = "only for the long tests"]
fn bad_clients_for_a_long_time() {
    let files = Directory::for_sockets();
    let mut vmm = Vmm::start(&files.socket(), &files.kernel(tick()));
    vmm.first_connection();
    let before = vmm.descriptors_without_clients();
    for _ in 0..3 {
        disturb(&mut vmm, 60);
        send_every_request(&mut vmm, &files);
        wait_for_descriptors(&mut vmm, before);
    }
}

/// The process has as many descriptors as it may have. The API waits, but does not use the CPU
/// for that, and works later.
#[test]
fn a_connection_waits_while_there_is_no_descriptor() {
    let files = Directory::for_sockets();
    let mut vmm = Vmm::start(&files.socket(), &files.kernel(tick()));
    vmm.first_connection();
    vmm.wait_for_guest();
    // The next descriptor would get the lowest free number.
    let set_limit = |vmm: &Vmm, limit: libc::rlim_t| {
        let limit = libc::rlimit {
            rlim_cur: limit,
            rlim_max: 1000,
        };
        let id = vmm.process.id() as libc::pid_t;
        // SAFETY: the pointer is valid, and the old limit is not wanted.
        let result =
            unsafe { libc::prlimit(id, libc::RLIMIT_NOFILE, &limit, std::ptr::null_mut()) };
        assert_eq!(result, 0, "{}", io::Error::last_os_error());
    };
    // Whatever numbers are free, none of them is below this.
    set_limit(&vmm, 0);
    let mut client = connect(&vmm.socket).unwrap();
    client
        .write_all(&request("org.varlink.service.GetInfo"))
        .unwrap();
    let thread = vmm.threads("api").remove(0);
    let cpu_time = || -> u64 {
        let text = fs::read_to_string(thread.join("schedstat")).unwrap();
        text.split(' ').next().unwrap().parse().unwrap()
    };
    let before = cpu_time();
    thread::sleep(Duration::from_secs(2));
    let used = Duration::from_nanos(cpu_time() - before);
    assert!(used < Duration::from_millis(200), "{used:?}");
    client.set_nonblocking(true).unwrap();
    let error = client.read(&mut [0]).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::WouldBlock);
    client.set_nonblocking(false).unwrap();
    set_limit(&vmm, 1000);
    assert!(receive(&mut client).unwrap().contains("TiVisor"));
}

/// Runs `varlinkctl`. Returns whether it has succeeded, and the outputs.
fn varlinkctl(arguments: &[&str]) -> (bool, String, String) {
    let output = Command::new("varlinkctl")
        .args(arguments)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let text = |bytes| String::from_utf8(bytes).unwrap();
    (
        output.status.success(),
        text(output.stdout),
        text(output.stderr),
    )
}

/// `scripts/varlink-tests.sh` runs this.
#[test]
#[ignore = "needs varlinkctl"]
fn varlinkctl_can_use_the_api() {
    let files = Directory::for_sockets();
    let socket = files.socket();
    let mut vmm = Vmm::start(&socket, &files.kernel(tick()));
    vmm.first_connection();
    vmm.wait_for_guest();
    let path = socket.to_str().unwrap();
    let (succeeded, output, errors) = varlinkctl(&["info", path]);
    assert!(succeeded, "{errors}");
    for text in ["TiVisor", env!("CARGO_PKG_VERSION"), SERVICE, VM] {
        assert!(output.contains(text), "{output}");
    }
    for interface in [SERVICE, VM] {
        let (succeeded, output, errors) = varlinkctl(&["introspect", path, interface]);
        assert!(succeeded, "{errors}");
        assert!(
            output.contains(&format!("interface {interface}")),
            "{output}"
        );
        let parameters = format!(r#"{{"interface":"{interface}"}}"#);
        let method = format!("{SERVICE}.GetInterfaceDescription");
        let (succeeded, output, errors) =
            varlinkctl(&["call", "--json=short", path, &method, &parameters]);
        assert!(succeeded, "{errors}");
        assert!(
            output.contains(&format!("\\ninterface {interface}\\n")),
            "{output}"
        );
    }
    let info = format!("{SERVICE}.GetInfo");
    for more in [&[][..], &["--more"]] {
        let (succeeded, output, errors) =
            varlinkctl(&[&["call"], more, &[path, &info, "{}"]].concat());
        assert!(succeeded, "{errors}");
        assert!(output.contains("TiVisor"), "{output}");
    }
    for (method, expected) in [
        (
            "GetCapabilities",
            concat!(
                r#""features":["GetCapabilities","GetStatus","Subscribe","Pause","Resume","#,
                r#""PressPowerButton","Reset","Terminate","OpenConsole","Save","GetJob","ListJobs","CancelJob","Resume.disk_error","Terminate.unchanged_since","Job.vm_unchanged","Job.saved_id","Job.disks_partly_recorded","Status.uefi_variables"]"#
            ),
        ),
        (
            "GetStatus",
            r#""devices":[{"id":"rng/rng0","slot":1,"state":"active"}]"#,
        ),
    ] {
        let method = format!("{VM}.{method}");
        let (succeeded, output, errors) =
            varlinkctl(&["call", "--json=short", path, &method, "{}"]);
        assert!(succeeded, "{errors}");
        assert_contains(&output, &[expected]);
    }
    until_the_end_comes(events_for_varlinkctl);
    let source = Path::new(env!("CARGO_MANIFEST_DIR"));
    for file in [
        "src/api/org.varlink.service.varlink",
        "../../docs/spec/02-management-api/io.github.tjst-t.tivisor.vm0.varlink",
    ] {
        let file = source.join(file);
        let (succeeded, _, errors) = varlinkctl(&["validate-idl", file.to_str().unwrap()]);
        assert!(succeeded, "{errors}");
    }
}

/// From the first event on, until the last one. See [`until_the_end_comes`].
fn events_for_varlinkctl() -> Result<(), Duration> {
    let files = Directory::for_sockets();
    let socket = files.socket();
    let mut vmm = Vmm::start(&socket, &files.kernel(tick()));
    vmm.descriptors_without_clients();
    let path = socket.to_str().unwrap();
    let subscribe = format!("{VM}.Subscribe");
    let (mut vmm, has_ended, output, start) = thread::scope(|scope| {
        // If a check fails, this ends the process and with it the subscription.
        let mut vmm = vmm;
        let arguments = [
            "call",
            "--more",
            "--json=short",
            path,
            &subscribe,
            r#"{"after":0}"#,
        ];
        let events = scope.spawn(move || varlinkctl(&arguments));
        vmm.wait_until("the subscription", |vmm| {
            events.is_finished() || vmm.sockets() == 2
        });
        let (succeeded, _, errors) = varlinkctl(&["call", path, &format!("{VM}.Save"), "{}"]);
        assert!(!succeeded);
        assert!(errors.contains("InvalidParameter"), "{errors}");
        let list = varlinkctl(&[
            "call",
            "--json=short",
            path,
            &format!("{VM}.ListJobs"),
            "{}",
        ]);
        assert!(list.0 && list.1.contains(r#""jobs":[]"#), "{list:?}");
        let start = Instant::now();
        let (is_answered, _, errors) =
            varlinkctl(&["call", path, &format!("{VM}.Terminate"), "{}"]);
        // The reply has the same time as the last event, so it can be missing too.
        let is_refused = [VM, "org.varlink"].iter().any(|name| errors.contains(name));
        assert!(is_answered || !is_refused, "{errors}");
        let (succeeded, output, errors) = events.join().unwrap();
        let has_ended = output.contains(r#""kind":"ended""#);
        assert!(succeeded || !has_ended, "{errors}");
        (vmm, has_ended, output, start)
    });
    vmm.wait();
    if !has_ended {
        return Err(start.elapsed());
    }
    let expected = [
        r#""kind":"started""#,
        r#""kind":"ended","code":"terminated""#,
    ];
    assert_contains(&output, &expected);
    Ok(())
}

/// Runs `tivisor terminate`, which has to succeed. It can be repeated.
#[track_caller]
fn terminate(socket: &Path, arguments: &[&str]) {
    let start = Instant::now();
    let mut may_have_worked = false;
    loop {
        let (code, output, errors) = client("terminate", socket, arguments);
        // A busy host can need longer than the command waits, or than the process waits for its
        // reply at the end. The request can have an effect then, and the callers check how the
        // process ends.
        may_have_worked |= code == Some(4);
        let is_gone = !socket.exists() || code == Some(1) && !errors.contains("timed out");
        if may_have_worked && is_gone {
            return;
        }
        let is_late = code == Some(4) || errors.contains("timed out");
        if is_late && start.elapsed() < TIMEOUT {
            continue;
        }
        assert_eq!((code, &*output, &*errors), (Some(0), "", ""));
        return;
    }
}

/// Runs a command that changes the VM, which has to succeed. As a user would, this repeats it with
/// the same arguments if nobody knows whether it had an effect.
#[track_caller]
fn operate(command: &str, socket: &Path, request_id: &str, instance: &str) -> String {
    let arguments = ["--request-id", request_id, "--instance", instance];
    let (code, output, errors) = in_time(command, socket, &arguments);
    assert_eq!((code, &*errors), (Some(0), ""), "{command}");
    output
}

/// The value in `tivisor status` with this name.
#[track_caller]
fn value<'a>(status: &'a str, name: &str) -> &'a str {
    let value = status.lines().find_map(|line| line.strip_prefix(name));
    value
        .unwrap_or_else(|| panic!("{name} is not in {status}"))
        .trim()
}

/// Whether the VM runs. While it is reset, it has the number of the next one already, and another
/// reset would be the same one.
fn has_started(status: &str) -> bool {
    value(status, "State:") == "running" && !status.contains("Activity:")
}

/// Runs a command again if the host was too busy for it. Whether it had an effect must not matter.
fn in_time(command: &str, socket: &Path, arguments: &[&str]) -> (Option<i32>, String, String) {
    let start = Instant::now();
    loop {
        let result = client(command, socket, arguments);
        let is_late = result.0 == Some(4) || result.2.contains("timed out");
        if !is_late || start.elapsed() > TIMEOUT {
            return result;
        }
    }
}

/// Everything that the threads of the API need is still possible with the restrictions.
#[test]
fn the_commands_change_the_vm() {
    for isolation in ["on", "off"] {
        until_the_end_comes(|| {
            let files = Directory::for_sockets();
            let (socket, kernel) = (files.socket(), files.kernel_pipe());
            let option = PathBuf::from(format!("--isolation={isolation}"));
            let arguments = ["--api".as_ref(), &*socket, &option];
            let mut vmm = Vmm::start_with(&arguments, &socket, &kernel);
            vmm.first_connection();
            let status = vmm.status(&[]);
            let instance = value(&status, "Instance:");
            // There is nothing to pause yet.
            let (code, output, errors) = in_time("pause", &socket, &["--request-id=early"]);
            assert_eq!((code, &*output), (Some(1), ""), "{errors}");
            let identity = format!(" (--request-id early --instance {instance})");
            assert_contains(&errors, &["the VM refuses the request: ", &identity]);

            let mut events = subscribe(&socket);
            let events = thread::spawn(move || all_events(&mut events));
            vmm.send_kernel(&kernel, tick());
            vmm.wait_for_guest();
            assert_eq!(operate("pause", &socket, "p-1", instance), "");
            assert_eq!(value(&vmm.status(&[]), "State:"), "paused");
            let (mut last, mut unchanged) = (0, 0);
            vmm.wait_until("the guest stops", |vmm| {
                let now = vmm.printed.load(Ordering::Relaxed);
                unchanged = if now == last { unchanged + 1 } else { 0 };
                last = now;
                unchanged == 20
            });
            // Another one is refused, because the VM is paused already. This one was successful.
            let (code, _, errors) = in_time("pause", &socket, &[]);
            assert_eq!(code, Some(1), "{errors}");
            assert_contains(&errors, &["NotAllowed"]);
            assert_eq!(operate("pause", &socket, "p-1", instance), "");
            assert_eq!(operate("resume", &socket, "r-1", instance), "");
            vmm.wait_for_guest();
            // This was done before, so the VM is not paused again.
            assert_eq!(operate("pause", &socket, "p-1", instance), "");
            assert_eq!(value(&vmm.status(&[]), "State:"), "running");

            for (boot, id) in [(1, "x-1"), (1, "x-1"), (2, "x-2"), (2, "x-2"), (1, "x-1")] {
                let output = operate("reset", &socket, id, instance);
                assert_eq!(output, format!("Boot:           {boot}\n"));
                vmm.wait_until("the next VM", |vmm| {
                    let status = vmm.status(&[]);
                    value(&status, "Boot:").parse::<u32>().unwrap() >= boot && has_started(&status)
                });
                vmm.wait_for_guest();
            }
            let status = vmm.status(&[]);
            assert_eq!(value(&status, "Resets:"), "2, the last one: operator");
            assert_eq!(value(&status, "Instance:"), instance);
            let start = Instant::now();
            vmm.signal(libc::SIGTERM);
            assert_eq!(vmm.wait().code(), Some(143), "{}", vmm.errors());
            let took = start.elapsed();
            let mut events = events.join().unwrap().ok_or(took)?;
            events.retain(|(_, event)| !event.starts_with(r#""warning""#));
            let expected = [
                (0, r#""started","pause_reasons":[]"#),
                (0, r#""paused","pause_reasons":["operator"]"#),
                (0, r#""resumed","pause_reasons":[]"#),
                (1, r#""reset","code":"operator""#),
                (1, r#""started","pause_reasons":[]"#),
                (2, r#""reset","code":"operator""#),
                (2, r#""started","pause_reasons":[]"#),
                (
                    2,
                    r#""ended","code":"signal","message":"SIGTERM ended the VM""#,
                ),
            ];
            assert_eq!(events, expected.map(|(boot, event)| (boot, event.into())));
            Ok(())
        });
    }
}

/// The guest restarts when it sees the button.
#[test]
fn the_command_presses_the_power_button() {
    let files = Directory::for_sockets();
    let kernel = files.0.join("kernel");
    fs::write(&kernel, boot::restart_on_button()).unwrap();
    let mut vmm = Vmm::start(&files.socket(), &kernel);
    vmm.first_connection();
    vmm.wait_until("the guest is ready", |vmm| {
        vmm.printed.load(Ordering::Relaxed) >= 6
    });
    let status = vmm.status(&[]);
    assert_eq!(value(&status, "Boot:"), "0");
    let instance = value(&status, "Instance:");
    for _ in 0..2 {
        assert_eq!(operate("power-button", &vmm.socket, "b", instance), "");
    }
    vmm.wait_until("the next VM", |vmm| {
        vmm.printed.load(Ordering::Relaxed) >= 12
    });
    // A paused VM sees it when it continues.
    assert_eq!(operate("pause", &vmm.socket, "p", instance), "");
    assert_eq!(operate("power-button", &vmm.socket, "c", instance), "");
    let status = vmm.status(&[]);
    assert_eq!(value(&status, "Boot:"), "1");
    assert_eq!(value(&status, "Resets:"), "1, the last one: guest");
    assert_eq!(operate("resume", &vmm.socket, "r", instance), "");
    vmm.wait_until("the last VM", |vmm| {
        vmm.printed.load(Ordering::Relaxed) >= 18
    });
}

/// The reset happens once, whenever the connection ends and however often the request is repeated.
#[test]
fn a_client_that_leaves_does_not_change_how_often_the_vm_is_reset() {
    let files = Directory::for_sockets();
    let mut vmm = Vmm::start(&files.socket(), &files.kernel(tick()));
    vmm.first_connection();
    vmm.wait_for_guest();
    for i in 1..=30 {
        let request =
            format!("{{\"method\":\"{VM}.Reset\",\"parameters\":{{\"request_id\":\"{i}\"}}}}\0");
        // The first ones leave at once, or while the process works.
        for wait in [0, i * 20] {
            let mut client = connect(&vmm.socket).unwrap();
            client.write_all(request.as_bytes()).unwrap();
            thread::sleep(Duration::from_micros(wait));
        }
        let mut client = connect(&vmm.socket).unwrap();
        let reply = call(&mut client, request.as_bytes()).unwrap();
        assert_contains(&reply, &["{\"parameters\":", &format!("\"boot\":{i}}}}}")]);
        vmm.wait_until("the next VM", |vmm| {
            let status = vmm.status(&[]);
            value(&status, "Boot:") == i.to_string() && has_started(&status)
        });
        vmm.wait_for_guest();
    }
    let status = vmm.status(&[]);
    assert_eq!(value(&status, "Resets:"), "30, the last one: operator");

    // Nobody can read the number, but must know that there was a reset.
    let output = Command::new(env!("CARGO_BIN_EXE_tivisor"))
        .args(["reset", "--request-id=30", "--api"])
        .arg(&vmm.socket)
        .stdout(File::options().write(true).open("/dev/full").unwrap())
        .output()
        .unwrap();
    let errors = String::from_utf8(output.stderr).unwrap();
    // A busy host can need longer than the command waits.
    if !errors.contains("timed out") {
        assert_eq!(output.status.code(), Some(1), "{errors}");
        assert_contains(
            &errors,
            &["the next one has the number 30, but cannot write"],
        );
    }
}

const BY_API: &str = "tivisor: the VM was ended through the API\n";

#[test]
fn a_vm_can_be_ended_before_it_exists_while_it_runs_and_during_resets() {
    for guest in [None, Some(tick()), Some(reset())] {
        for isolation in ["on", "off"] {
            let files = Directory::for_sockets();
            let socket = files.socket();
            let kernel = match guest {
                Some(code) => files.kernel(code),
                None => files.kernel_pipe(),
            };
            let isolation = PathBuf::from(format!("--isolation={isolation}"));
            let arguments = ["--api".as_ref(), &*socket, &isolation];
            let mut vmm = Vmm::start_with(&arguments, &socket, &kernel);
            vmm.first_connection();
            if guest.is_some() {
                vmm.wait_for_guest();
            }
            terminate(&socket, &[]);
            let code = vmm.wait().code();
            let errors = vmm.errors();
            assert_eq!(code, Some(0), "{errors}");
            assert_eq!(errors.matches(BY_API).count(), 1, "{errors}");
            assert!(!socket.exists());
            // There is nobody any more.
            let (code, _, errors) = client("terminate", &socket, &[]);
            assert_eq!(code, Some(1), "{errors}");
            assert!(!errors.contains("hint"), "{errors}");
        }
    }
}

#[test]
fn only_the_process_with_this_instance_is_ended() {
    let files = Directory::for_sockets();
    let socket = files.socket();
    let mut vmm = Vmm::start(&socket, &files.kernel(tick()));
    vmm.first_connection();
    let status = vmm.status(&[]);
    let mut lines = status.lines();
    let instance = lines
        .find_map(|line| line.strip_prefix("Instance:"))
        .unwrap();
    let instance = instance.trim();
    let other: String = instance.chars().rev().collect();
    assert_ne!(other, instance);
    let start = Instant::now();
    let (code, output, errors) = loop {
        let result = client("terminate", &socket, &["--instance", &other]);
        // As in `terminate`.
        if !result.2.contains("timed out") || start.elapsed() > TIMEOUT {
            break result;
        }
    };
    assert_eq!((code, &*output), (Some(1), ""), "{errors}");
    assert_contains(&errors, &["the VM refuses the request: ", "OtherInstance"]);
    vmm.wait_for_guest();
    terminate(&socket, &["--instance", instance]);
    assert_eq!(vmm.wait().code(), Some(0), "{}", vmm.errors());
}

/// The request had no effect, or nobody knows.
#[test]
fn the_exit_code_tells_whether_the_vm_could_have_been_ended() {
    let files = Directory::for_sockets();
    let socket = files.socket();
    let code = |arguments: &[&str]| client("terminate", &socket, arguments).0;
    assert_eq!(code(&["--json"]), Some(2));
    let listener = UnixListener::bind(&socket).unwrap();
    let server = thread::spawn(move || {
        [None, Some("0f"), None].map(|instance| {
            let (mut client, _) = listener.accept().unwrap();
            let request = receive(&mut client).unwrap();
            if let Some(instance) = instance {
                let reply = format!(r#"{{"parameters":{{"instance":"{instance}"}}}}"#) + "\0";
                client.write_all(reply.as_bytes()).unwrap();
            }
            request
        })
    });
    // Nobody was asked to end the VM yet.
    let (code, _, errors) = client("terminate", &socket, &[]);
    assert_eq!(code, Some(1), "{errors}");
    assert_contains(&errors, &["the name of the process is unknown: "]);
    let (code, _, errors) = client("terminate", &socket, &[]);
    assert_eq!(code, Some(4));
    assert_contains(
        &errors,
        &[
            "the request was sent, but ",
            " (--instance 0f)\ntivisor: hint: ",
        ],
    );
    let [first, second, third] = server.join().unwrap();
    assert_contains(&first, &["GetCapabilities"]);
    assert_contains(&second, &["GetCapabilities"]);
    assert_contains(&third, &["Terminate", r#""instance":"0f""#]);
}

/// Somebody has copied the disks of a saved VM. If nobody can tell whether the VM has run since the
/// save, the copies may not be used.
#[test]
fn copies_of_the_disks_are_doubtful_if_the_process_of_the_vm_does_not_answer() {
    const WARNING: &str = "nobody can tell whether the VM has run after the save. Do not use its \
                           disks, or copies of them from after the save";
    let condition = ["--instance", "0f", "--unchanged-since", "job-1"];
    let files = Directory::for_sockets();
    let check = |socket: &Path, code: i32, text: &str, is_doubtful: bool| {
        for (arguments, is_told) in [(&condition[..], is_doubtful), (&condition[..2], false)] {
            let (actual, _, errors) = client("terminate", socket, arguments);
            assert_eq!(actual, Some(code), "{errors}");
            assert!(errors.contains(text) || arguments.len() == 2, "{errors}");
            // The process can still be there, for example if the path is wrong. If not, the user has to
            // know how to go on.
            for part in [
                WARNING,
                "unless this command succeeds when it is repeated, or has succeeded before and nothing has \
                 used the disks since then. If the path for --api was wrong",
                "if the VM has ended, and this command has never succeeded, start it from its original \
                 disks with tivisor run",
            ] {
                assert_eq!(errors.contains(part), is_told, "{part}: {errors}");
            }
            // Only if another process has answered.
            let same_disks = "the VM that has the socket now can use the same disks";
            let is_other = is_told && text == "OtherInstance";
            assert_eq!(errors.contains(same_disks), is_other, "{errors}");
        }
    };
    let answers: [(Option<&str>, i32, &str, bool); 5] = [
        (Some("OtherInstance"), 1, "OtherInstance", true),
        (None, 4, "there is no reply", true),
        (Some("Internal"), 4, "Internal", true),
        // The VM can be asked again, or has told it.
        (Some("Busy"), 1, "Busy", false),
        (
            Some("ChangedSinceSave"),
            1,
            "Do not use copies of the disks from after the save either",
            false,
        ),
    ];
    for (i, (name, code, text, is_doubtful)) in answers.into_iter().enumerate() {
        let socket = files.0.join(format!("answer-{i}"));
        let listener = UnixListener::bind(&socket).unwrap();
        let server = thread::spawn(move || {
            for _ in 0..2 {
                let (mut client, _) = listener.accept().unwrap();
                receive(&mut client).unwrap();
                if let Some(name) = name {
                    let summary = r#""summary":{"state":"paused","activity":null,"pause_reasons":["operator"],"boot":3,"sequence":9}"#;
                    let error = format!(
                        r#"{{"error":"io.github.tjst-t.tivisor.vm0.{name}","parameters":{{{summary},"retry":"never","message":"text"}}}}"#
                    );
                    client.write_all(format!("{error}\0").as_bytes()).unwrap();
                }
            }
        });
        check(&socket, code, text, is_doubtful);
        server.join().unwrap();
        // The listener is closed, but its name is still there. Another test can start a process now,
        // and this one has a copy of the listener for a moment.
        let start = Instant::now();
        while UnixStream::connect(&socket).is_ok() {
            assert!(start.elapsed() < TIMEOUT, "somebody still listens");
            thread::sleep(Duration::from_millis(1));
        }
        check(&socket, 1, "refused", true);
        fs::remove_file(&socket).unwrap();
        check(&socket, 1, "No such file", true);
    }
}

/// Every process of the user can send the signal with which the API asks another thread.
#[test]
fn the_signal_of_the_api_alone_does_nothing() {
    for has_vm in [false, true] {
        let files = Directory::for_sockets();
        let socket = files.socket();
        let kernel = match has_vm {
            true => files.kernel(tick()),
            false => files.kernel_pipe(),
        };
        let mut vmm = Vmm::start(&socket, &kernel);
        let mut client = vmm.first_connection();
        for _ in 0..3 {
            vmm.signal(libc::SIGUSR2);
            // Until a thread has taken it.
            vmm.wait_until("the signal is received", |vmm| {
                let status = fs::read_to_string(vmm.proc("status")).unwrap();
                let pending = status.lines().find_map(|line| line.strip_prefix("ShdPnd:"));
                pending.unwrap().trim().bytes().all(|b| b == b'0')
            });
            check_info(&mut client);
            if has_vm {
                vmm.wait_for_guest();
            }
        }
        vmm.signal(libc::SIGTERM);
        assert_eq!(vmm.wait().code(), Some(143), "{}", vmm.errors());
        assert!(!socket.exists());
    }
}

/// With this limit, the host refuses to send real-time signals.
#[test]
fn a_process_can_be_ended_although_no_signal_may_be_pending() {
    for has_vm in [false, true] {
        let files = Directory::for_sockets();
        let socket = files.socket();
        let kernel = match has_vm {
            true => files.kernel(tick()),
            false => files.kernel_pipe(),
        };
        let mut command = Vmm::command(&["--api".as_ref(), &socket], &kernel);
        let limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        let prepare = move || {
            // SAFETY: the limit is valid.
            match unsafe { libc::setrlimit(libc::RLIMIT_SIGPENDING, &limit) } {
                0 => Ok(()),
                _ => Err(io::Error::last_os_error()),
            }
        };
        // SAFETY: the closure only makes a system call, which is allowed between `fork` and `exec`.
        unsafe { command.pre_exec(prepare) };
        let mut vmm = Vmm::start_command(command, &socket);
        vmm.first_connection();
        if has_vm {
            vmm.wait_for_guest();
        }
        terminate(&socket, &[]);
        assert_eq!(vmm.wait().code(), Some(0), "{}", vmm.errors());
    }
}

/// How many bytes wait in the socket.
fn received(client: &UnixStream) -> usize {
    let mut size: libc::c_int = 0;
    // SAFETY: the call writes one integer.
    let result = unsafe { libc::ioctl(client.as_raw_fd(), libc::FIONREAD, &mut size) };
    assert_eq!(result, 0);
    size as usize
}

/// The process does not wait for long for a client that does not read its replies.
#[test]
fn a_client_that_reads_nothing_does_not_delay_the_end() {
    // On a busy host, everything can take longer.
    let is_fast = (0..10).any(|_| {
        let files = Directory::for_sockets();
        let socket = files.socket();
        let mut vmm = Vmm::start(&socket, &files.kernel_pipe());
        let mut stuck = vmm.first_connection();
        let describe = format!(
            "{{\"method\":\"{SERVICE}.GetInterfaceDescription\",\
             \"parameters\":{{\"interface\":\"{VM}\"}}}}\0"
        );
        // More than the socket can hold, but not more than is possible without a delay.
        stuck.write_all(describe.repeat(45).as_bytes()).unwrap();
        // Each reply comes after the API has looked at both connections. If the first one has not
        // got more for some of these, its socket is full.
        let mut other = vmm.first_connection();
        let (mut last, mut unchanged) = (0, 0);
        while unchanged < 5 {
            check_info(&mut other);
            let now = received(&stuck);
            unchanged = if now == last { unchanged + 1 } else { 0 };
            last = now;
        }
        assert!(last > 10_000, "{last}");
        let start = Instant::now();
        terminate(&socket, &[]);
        assert_eq!(vmm.wait().code(), Some(0), "{}", vmm.errors());
        assert!(!socket.exists());
        let took = start.elapsed();
        println!("{took:?}");
        // The limit is 1 second. Without that wait, the API has already given up the client, which
        // it does after 10 seconds.
        (Duration::from_secs(1)..Duration::from_secs(5)).contains(&took)
    });
    assert!(is_fast, "the process waits for the client");
}

/// After the guest has turned its power off, this takes 10 seconds.
#[test]
fn an_output_that_nobody_reads_does_not_delay_the_end_through_the_api() {
    // On a busy host, everything can take longer.
    let is_fast = (0..10).any(|_| {
        let files = Directory::for_sockets();
        let socket = files.socket();
        let (_output, mut stdout) = io::pipe().unwrap();
        // SAFETY: this only changes the size of the pipe, to one page.
        let size = unsafe { libc::fcntl(stdout.as_raw_fd(), libc::F_SETPIPE_SZ, 4096) };
        assert!(size > 0);
        stdout.write_all(&vec![0; size as usize]).unwrap();
        let process = Vmm::command(&["--api".as_ref(), &socket], &files.kernel(tick()))
            .stdin(Stdio::null())
            .stdout(stdout)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut vmm = Vmm {
            process,
            socket: socket.clone(),
            printed: Arc::default(),
        };
        vmm.first_connection();
        while !vmm.status(&[]).contains("running") {
            thread::sleep(Duration::from_millis(5));
        }
        // The guest prints something.
        thread::sleep(Duration::from_millis(200));
        let start = Instant::now();
        terminate(&socket, &[]);
        assert_eq!(vmm.wait().code(), Some(0), "{}", vmm.errors());
        let took = start.elapsed();
        let errors = vmm.errors();
        println!("{took:?}: {errors}");
        errors.contains("bytes of the output of the guest were lost")
            && took < Duration::from_secs(8)
    });
    assert!(is_fast, "the process waits for the reader");
}

/// Signals and requests come at the same time, before and after the VM starts.
#[test]
fn everything_together_ends_the_process_once() {
    let mut codes = [0; 3];
    let has_both = |codes: [i32; 3]| codes[0] > 0 && codes[1] + codes[2] > 0;
    // Who is first depends on the host.
    for i in 0..1000 {
        if i >= 60 && has_both(codes) {
            break;
        }
        let files = Directory::for_sockets();
        let socket = files.socket();
        let mut vmm = Vmm::start(&socket, &files.kernel(reset()));
        let mut clients = [0; 2].map(|_| vmm.first_connection());
        // Between the first milliseconds, in which the VM is created, and many resets.
        thread::sleep(Duration::from_micros(i % 60 * 500));
        let process = vmm.process.id() as i32;
        thread::scope(|scope| {
            for client in &mut clients {
                scope.spawn(|| {
                    let request = request(&format!("{VM}.Terminate"));
                    // The process can have ended before this.
                    if let Ok(reply) = call(client, &request) {
                        assert_contains(&reply, &["{\"parameters\":{\"summary\":"]);
                    }
                });
            }
            for signal in [libc::SIGTERM, libc::SIGINT] {
                // SAFETY: nobody waits for the process before the end of this scope, so the ID is
                // still its own.
                scope.spawn(move || assert_eq!(unsafe { libc::kill(process, signal) }, 0));
            }
        });
        let code = vmm.wait().code();
        let errors = vmm.errors();
        let place = [0, 130, 143].iter().position(|&c| Some(c) == code);
        codes[place.unwrap_or_else(|| panic!("{code:?}: {errors}"))] += 1;
        let by_api = errors.matches(BY_API).count();
        assert_eq!(by_api, usize::from(code == Some(0)), "{errors}");
        assert!(!socket.exists(), "{errors}");
    }
    println!("{codes:?}");
    assert!(has_both(codes), "{codes:?}");
}

/// Repeats a test in which a client has to get the last event. At its end, the process waits only 1
/// second for the client, and a busy host can need longer. If the event has not come, `attempt`
/// returns the time from the request for the end until the process has ended. Nothing else may count,
/// or the check of that time would succeed because of a slow start.
/// Everything else that is wrong has to fail the test at once.
#[track_caller]
fn until_the_end_comes(mut attempt: impl FnMut() -> Result<(), Duration>) {
    for _ in 0..10 {
        let Err(took) = attempt() else {
            return;
        };
        println!("no last event after {took:?}");
        assert!(took >= Duration::from_secs(1), "the process does not wait");
    }
    panic!("the last event never comes");
}

/// Follows the events. The first reply, which has none, is taken.
#[track_caller]
fn subscribe(socket: &Path) -> UnixStream {
    let mut client = connect(socket).unwrap();
    let request = format!("{{\"method\":\"{VM}.Subscribe\",\"more\":true}}\0");
    let reply = call(&mut client, request.as_bytes()).unwrap();
    let expected = [
        r#"{"parameters":{"events":[],"missed":false,"next":"#,
        CONTINUES,
    ];
    assert_contains(&reply, &expected);
    client
}

const CONTINUES: &str = r#","continues":true"#;

/// All events until the last one, each as text from its kind on, with the number of the VM. `None` if
/// the connection was closed before that.
fn all_events(client: &mut UnixStream) -> Option<Vec<(u64, String)>> {
    let mut all = Vec::new();
    loop {
        let reply = match receive(client) {
            Ok(reply) => reply,
            Err(e) if e.kind() == ErrorKind::WouldBlock => panic!("the connection stays open"),
            Err(_) => return None,
        };
        assert_contains(&reply, &[r#""missed":false"#]);
        for event in reply.split(r#"{"sequence":"#).skip(1) {
            let boot = number(event, "boot");
            let (_, rest) = event.split_once(r#""kind":"#).unwrap();
            all.push((boot, rest.split('}').next().unwrap().into()));
        }
        if !reply.contains(CONTINUES) {
            return Some(all);
        }
    }
}

#[test]
fn the_events_tell_how_the_vm_goes_on() {
    until_the_end_comes(events_until_the_power_is_off);
    until_the_end_comes(events_of_resets);
}

fn events_until_the_power_is_off() -> Result<(), Duration> {
    let files = Directory::for_sockets();
    let (socket, kernel) = (files.socket(), files.kernel_pipe());
    let mut vmm = Vmm::start(&socket, &kernel);
    let mut control = vmm.first_connection();
    let mut client = subscribe(&socket);
    let reader = thread::spawn(move || {
        let events = all_events(&mut client);
        (events, client)
    });
    vmm.send_kernel(&kernel, power_off_on_button());
    // The start can take any time, so it does not count.
    vmm.wait_until("the guest is ready", |vmm| {
        vmm.printed.load(Ordering::Relaxed) > 0
    });
    let start = Instant::now();
    // The reply has the same time as the last event, so it can be missing too.
    let _ = call(&mut control, &request(&format!("{VM}.PressPowerButton")));
    assert_eq!(vmm.wait().code(), Some(0), "{}", vmm.errors());
    let took = start.elapsed();
    let (events, mut client) = reader.join().unwrap();
    let mut events = events.ok_or(took)?;
    // Warnings depend on the host.
    events.retain(|(_, event)| !event.starts_with(r#""warning""#));
    let expected = [
        (0, r#""started","pause_reasons":[]"#.into()),
        (0, r#""ended","code":"powered_off""#.into()),
    ];
    assert_eq!(events, expected);
    assert!(receive(&mut client).is_err());
    Ok(())
}

/// Each reset has the number of the next VM already.
fn events_of_resets() -> Result<(), Duration> {
    let files = Directory::for_sockets();
    let (socket, kernel) = (files.socket(), files.kernel_pipe());
    let mut vmm = Vmm::start(&socket, &kernel);
    let mut control = vmm.first_connection();
    let mut client = subscribe(&socket);
    let reader = thread::spawn(move || all_events(&mut client));
    vmm.send_kernel(&kernel, reset());
    let get_status = request(&format!("{VM}.GetStatus"));
    vmm.wait_until("resets", |_| {
        number(&call(&mut control, &get_status).unwrap(), "boot") >= 3
    });
    let start = Instant::now();
    vmm.signal(libc::SIGTERM);
    let events = reader.join().unwrap();
    assert_eq!(vmm.wait().code(), Some(143), "{}", vmm.errors());
    let mut events = events.ok_or(start.elapsed())?;
    events.retain(|(_, event)| !event.starts_with(r#""warning""#));
    let (_, end) = events.pop().unwrap();
    assert_eq!(
        end,
        r#""ended","code":"signal","message":"SIGTERM ended the VM""#
    );
    assert!(events.len() >= 6, "{events:?}");
    for (i, (boot, event)) in events.iter().enumerate() {
        let expected = [
            r#""started","pause_reasons":[]"#,
            r#""reset","code":"guest""#,
        ];
        assert_eq!((*boot, &**event), (i.div_ceil(2) as u64, expected[i % 2]));
    }
    Ok(())
}

/// `tivisor events`, and the lines that it prints.
fn show_events(socket: &Path) -> (Child, io::Lines<io::BufReader<std::process::ChildStdout>>) {
    let mut process = Command::new(env!("CARGO_BIN_EXE_tivisor"))
        .args(["events", "--api"])
        .arg(socket)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let output = io::BufReader::new(process.stdout.take().unwrap());
    (process, output.lines())
}

#[test]
fn the_command_shows_the_events_until_the_vm_ends() {
    let files = Directory::for_sockets();
    let socket = files.socket();
    let (code, output, errors) = client("events", &socket, &[]);
    assert_eq!((code, &*output), (Some(1), ""));
    assert_contains(&errors, &["cannot send the request"]);
    assert_eq!(client("events", &socket, &["--json"]).0, Some(2));

    until_the_end_comes(|| show_events_until_the_end(false));
    show_events_until_the_end(true).unwrap();
}

/// The guest resets itself again and again, so there is always another event. See
/// [`until_the_end_comes`] for the result.
fn show_events_until_the_end(is_killed: bool) -> Result<(), Duration> {
    let files = Directory::for_sockets();
    let socket = files.socket();
    let mut vmm = Vmm::start(&socket, &files.kernel(reset()));
    vmm.first_connection();
    let (mut enough, mut lines) = show_events(&socket);
    assert!(lines.next().unwrap().unwrap().contains(" boot "));
    // Nobody reads the rest, which is no failure.
    drop(lines);
    assert_eq!(enough.wait().unwrap().code(), Some(0));

    let (process, mut lines) = show_events(&socket);
    let mut shown: Vec<_> = lines.by_ref().take(5).map(Result::unwrap).collect();
    let start = Instant::now();
    match is_killed {
        true => vmm.process.kill().unwrap(),
        false => terminate(&socket, &[]),
    }
    shown.extend(lines.map(Result::unwrap));
    let output = process.wait_with_output().unwrap();
    let errors = String::from_utf8(output.stderr).unwrap();
    vmm.wait();
    let took = start.elapsed();
    let ends = |line: &String| line.contains(": ended");
    if !is_killed && output.status.code() == Some(4) {
        assert!(!shown.iter().any(ends), "{shown:?}");
        return Err(took);
    }
    if is_killed {
        assert_eq!(output.status.code(), Some(4), "{errors}");
        assert_contains(&errors, &["nobody knows how the VM continues or has ended"]);
        assert!(!shown.iter().any(ends));
    } else {
        assert_eq!((output.status.code(), &*errors), (Some(0), ""));
        assert!(shown.last().unwrap().ends_with(": ended (terminated)"));
        assert_eq!(shown.iter().filter(|line| ends(line)).count(), 1);
    }
    let (_, first) = shown[0].split_once(" #").unwrap();
    let first: u64 = first.split(' ').next().unwrap().parse().unwrap();
    for (line, sequence) in shown.iter().zip(first..) {
        assert!(line.contains(&format!("Z #{sequence} boot ")), "{shown:?}");
    }
    Ok(())
}

// Moves BAR 0 of the disk, which is in PCI slot 2, to where the RAM is, and enables it.
machine_code!(
    hide_bar,
    "mov esp, 0x2000000",
    "mov ecx, 0x80001010",
    "xor ebx, ebx",
    "call 2f",
    "mov ecx, 0x80001014",
    "call 2f",
    "mov ecx, 0x80001004",
    "mov ebx, 2",
    "call 2f",
    "3: hlt",
    "jmp 3b",
    // Writes `ebx` to the register in `ecx`.
    "2: mov edx, 0xcf8",
    "mov eax, ecx",
    "out dx, eax",
    "mov edx, 0xcfc",
    "mov eax, ebx",
    "out dx, eax",
    "ret",
);

/// The VM only knows the slot of a device.
#[test]
fn an_event_has_the_name_of_its_device() {
    let files = Directory::for_sockets();
    // Not every file system for temporary files has direct I/O.
    let disks = Directory::new_in(Path::new(env!("CARGO_TARGET_TMPDIR")));
    let disk = disks.0.join("disk");
    fs::write(&disk, [0; 4096]).unwrap();
    let (socket, kernel) = (files.socket(), files.kernel_pipe());
    let arguments = ["--api".as_ref(), &*socket, "--disk".as_ref(), &disk];
    let mut vmm = Vmm::start_with(&arguments, &socket, &kernel);
    vmm.first_connection();
    let mut client = subscribe(&socket);
    vmm.send_kernel(&kernel, hide_bar());
    let mut reply = String::new();
    while !reply.contains("bar_hidden") {
        reply = receive(&mut client).unwrap();
    }
    let expected = concat!(
        r#""kind":"warning","code":"bar_hidden","device":"disks/disk0","#,
        r#""message":"BAR 0 of PCI slot 2 does not respond"#
    );
    assert_contains(&reply, &[expected]);
}

/// Some connections are left for short requests.
#[test]
fn many_subscribers_do_not_prevent_the_other_commands() {
    let files = Directory::for_sockets();
    let socket = files.socket();
    let mut vmm = Vmm::start(&socket, &files.kernel(tick()));
    vmm.descriptors_without_clients();
    let mut subscribers = [0; 12].map(|_| subscribe(&socket));
    let request = format!("{{\"method\":\"{VM}.Subscribe\",\"more\":true}}\0");
    let refused = call(&mut connect(&socket).unwrap(), request.as_bytes()).unwrap();
    assert_contains(&refused, &[&format!("{VM}.TooManyConnections")]);
    let (code, output, errors) = in_time("events", &socket, &[]);
    assert_eq!((code, &*output), (Some(1), ""), "{errors}");
    assert_contains(&errors, &["TooManyConnections: 12 other connections "]);
    let status = vmm.status(&[]);
    let instance = value(&status, "Instance:");
    operate("pause", &socket, "p", instance);
    assert_eq!(value(&vmm.status(&[]), "State:"), "paused");
    operate("resume", &socket, "r", instance);
    operate("reset", &socket, "x", instance);
    let (code, _, errors) = in_time("power-button", &socket, &[]);
    assert_eq!(code, Some(1), "{errors}");
    assert_contains(&errors, &["GuestNotReady"]);
    // They are all still there.
    for client in &mut subscribers {
        while !receive(client).unwrap().contains(r#""kind":"reset""#) {}
    }
    terminate(&socket, &[]);
    assert_eq!(vmm.wait().code(), Some(0), "{}", vmm.errors());
}

/// Otherwise forgotten commands could use all connections of a VM without events.
#[test]
fn the_command_ends_when_nobody_reads_its_output() {
    let files = Directory::for_sockets();
    let socket = files.socket();
    let mut vmm = Vmm::start(&socket, &files.kernel(tick()));
    vmm.descriptors_without_clients();
    let (mut process, lines) = show_events(&socket);
    vmm.wait_until("the subscription", |vmm| vmm.sockets() == 2);
    drop(lines);
    vmm.wait_until("the end of the command", |_| {
        process.try_wait().unwrap().is_some()
    });
    assert_eq!(process.wait().unwrap().code(), Some(0));
    vmm.wait_until("the end of the connection", |vmm| vmm.sockets() == 1);
}

/// The state is changed before the event, so nobody waits for something that is over.
#[test]
fn the_status_includes_every_event_that_a_client_has() {
    let files = Directory::for_sockets();
    let (socket, kernel) = (files.socket(), files.kernel_pipe());
    let mut vmm = Vmm::start(&socket, &kernel);
    let mut control = vmm.first_connection();
    let mut client = subscribe(&socket);
    vmm.send_kernel(&kernel, reset());
    let get_status = request(&format!("{VM}.GetStatus"));
    let mut boot = 0;
    let mut has_started = false;
    while boot < 5 {
        let reply = receive(&mut client).unwrap();
        let status = call(&mut control, &get_status).unwrap();
        for event in reply.split(r#"{"sequence":"#).skip(1) {
            boot = number(event, "boot");
        }
        assert!(
            number(&status, "sequence") >= number(&reply, "next"),
            "{reply} {status}"
        );
        assert!(number(&status, "boot") >= boot, "{reply} {status}");
        // Warnings can come before that.
        has_started |= reply.contains(r#""kind":"started""#);
        assert!(
            !has_started || !status.contains(r#""state":"creating""#),
            "{reply} {status}"
        );
    }
    // The same events again, as somebody who continues after a pause.
    let status = call(&mut control, &get_status).unwrap();
    let instance = status.split(r#""instance":""#).nth(1).unwrap();
    let instance = &instance[..32];
    let again = format!(
        "{{\"method\":\"{VM}.Subscribe\",\"more\":true,\
         \"parameters\":{{\"after\":0,\"instance\":\"{instance}\"}}}}\0"
    );
    let reply = call(&mut control, again.as_bytes()).unwrap();
    assert_contains(
        &reply,
        &[r#""events":[{"sequence":1,"#, r#""missed":false"#],
    );
    assert!(
        number(&reply, "next") >= number(&status, "sequence"),
        "{reply}"
    );
}
