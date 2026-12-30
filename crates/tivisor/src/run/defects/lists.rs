//! The threads of `tivisor run` have all restrictions (D-41), and can only make the system calls in
//! their lists (D-43).
//!
//! The process sends a signal to each of its threads, whose handler makes the call. So these are
//! the real threads, whatever they do at that moment.

use std::ffi::CString;
use std::os::unix::process::ExitStatusExt;
use std::sync::OnceLock;
use std::sync::atomic::AtomicI64;

use super::directory::Directory;
use super::power_off::Files;
use super::*;

/// Lets a thread make the call. The product does not use it.
const SIGNAL: libc::c_int = libc::SIGHUP;

/// The test below that is the process.
const PROCESS: &str = "run::defects::lists::process_with_lists";
/// The files with the name of the thread and the call.
const THREAD: &str = "thread";
const CALL: &str = "call";
/// The file with a path for the call.
const PATH: &str = "path";
/// The file with the path of a socket for the management API, if there shall be one.
const API: &str = "api";
/// The file is there if the user wants no isolation.
const OFF: &str = "off";

/// The thread that `main` runs on, which has another name in a test.
const MAIN: &str = "main";
/// All threads which are there for the whole life of a VM without devices that need more.
const NAMES: [&str; 9] = [
    "backtraces",
    "interrupt-timer",
    MAIN,
    "output",
    "output",
    "signals",
    "vcpu-0",
    "vcpu-1",
    "virtio",
];
/// Those with a socket for the management API.
const API_NAMES: [&str; 5] = [
    "api",
    "api-close",
    "api-control",
    "api-operation",
    "console",
];

/// A task of KVM, which appears among the threads of a process with a VM. It runs no code of the
/// process. The kernel cuts its name.
const KVM_TASK: &str = "kvm-nx-lpage-re";

const OPEN: &str = "open";
const REMOVE: &str = "remove";
/// Calls that no thread may make. The kernel would refuse all of them for another reason too, but
/// does not get that far.
const FORBIDDEN: [&str; 5] = [
    "socket",
    "create a process",
    "execute a program",
    "create a file",
    "end a process",
];
/// Calls that only the main thread may make.
const ONLY_MAIN: [&str; 2] = ["create a VM", "write to a file"];
/// Calls that no thread may make without a socket for the management API.
const FOR_SOCKET: [&str; 2] = ["look for a file", "remove no file"];

/// The call and the path.
static WANTED: OnceLock<(String, CString)> = OnceLock::new();
/// What the call has returned: 0, or the negative error.
static RESULT: AtomicI64 = AtomicI64::new(NO_RESULT);
const NO_RESULT: i64 = i64::MAX;

extern "C" fn make_call(_: libc::c_int) {
    let number = |call: libc::c_long, a: i64, b: i64, c: i64| {
        // SAFETY: the calls either have no memory operand, or get a valid one.
        unsafe { libc::syscall(call, a, b, c) }
    };
    // SAFETY: the pointer is valid on each thread.
    let errno = unsafe { &mut *libc::__errno_location() };
    let before = *errno;
    let text = c"/dev/null".as_ptr() as i64;
    let Some((call, path)) = WANTED.get() else {
        return;
    };
    let result = match &**call {
        OPEN => number(libc::SYS_openat, libc::AT_FDCWD.into(), text, 0),
        REMOVE => number(libc::SYS_unlink, path.as_ptr() as i64, 0, 0),
        "socket" => number(libc::SYS_socket, -1, 0, 0),
        "create a process" => number(libc::SYS_clone, libc::CLONE_SIGHAND.into(), 0, 0),
        // The last three have no path.
        "execute a program" => number(libc::SYS_execve, 0, 0, 0),
        "create a file" => number(libc::SYS_creat, 0, 0, 0),
        "look for a file" => number(libc::SYS_lstat, 0, 0, 0),
        "remove no file" => number(libc::SYS_unlink, 0, 0, 0),
        "end a process" => number(libc::SYS_tgkill, -1, -1, 0),
        // KVM_CREATE_VM
        "create a VM" => number(libc::SYS_ioctl, -1, 0xae01, 0),
        "write to a file" => number(libc::SYS_write, 0, text, 9),
        // Nothing, which no test expects.
        _ => return,
    };
    let result = if result < 0 { -i64::from(*errno) } else { 0 };
    *errno = before;
    RESULT.store(result, Ordering::SeqCst);
}

struct Task {
    id: libc::pid_t,
    name: String,
    /// How many lists of system calls it has.
    lists: usize,
    /// Whether it has given up the capabilities, and the possibility of new ones.
    has_no_privileges: bool,
}

/// How many lists of system calls the thread has, or the main thread of the process. Other tests can
/// have threads with more lists in this process.
pub(super) fn number_of_lists(process: u32, name: Option<&str>) -> usize {
    let tasks = tasks_of(process);
    let task = tasks.iter().find(|task| match name {
        Some(name) => task.name == name,
        None => u32::try_from(task.id) == Ok(process),
    });
    task.unwrap().lists
}

/// All threads of this process, in the order of their names.
fn tasks() -> Vec<Task> {
    tasks_of(process::id())
}

fn tasks_of(process: u32) -> Vec<Task> {
    let entries = fs::read_dir(format!("/proc/{process}/task"));
    let entries = entries.unwrap().flatten();
    let mut tasks: Vec<_> = entries
        .filter_map(|entry| {
            // The thread can end in the meantime.
            let status = fs::read_to_string(entry.path().join("status")).ok()?;
            let value = |name| {
                let value = status.lines().find_map(|line| line.strip_prefix(name));
                Some(value?.trim().to_owned())
            };
            let has_none = |name| Some(value(name)?.bytes().all(|b| b == b'0'));
            Some(Task {
                id: entry.file_name().to_str()?.parse().ok()?,
                name: value("Name:")?,
                lists: value("Seccomp_filters:")?.parse().ok()?,
                has_no_privileges: value("NoNewPrivs:")? == "1"
                    && has_none("CapEff:")?
                    && has_none("CapPrm:")?
                    && has_none("CapInh:")?,
            })
        })
        .collect();
    tasks.sort_by(|a, b| a.name.cmp(&b.name));
    tasks
}

/// What the observer knows about the process before the VM.
struct Before {
    main: libc::pid_t,
    /// The other threads of the test.
    others: Vec<libc::pid_t>,
    /// How many lists the whole test has, because of who has started it.
    lists: usize,
    has_api: bool,
    is_isolated: bool,
}

impl Before {
    /// How many lists the thread should have.
    fn expected_lists(&self, name: &str) -> usize {
        let own = match name {
            MAIN => 0,
            // These have a list in any case.
            "virtio" | "api" | "api-close" => 1,
            _ => self.is_isolated.into(),
        };
        self.lists + own + usize::from(self.is_isolated)
    }

    /// The threads of the product, once all of them exist and are restricted.
    fn wait_for_threads(&self) -> Vec<Task> {
        let mut expected = NAMES.to_vec();
        if self.has_api {
            expected.extend(API_NAMES);
        }
        expected.sort();
        let start = Instant::now();
        loop {
            let mut tasks = tasks();
            tasks.retain(|task| !self.others.contains(&task.id));
            for task in &mut tasks {
                if task.id == self.main {
                    task.name = MAIN.into();
                }
            }
            tasks.sort_by(|a, b| a.name.cmp(&b.name));
            let mut has_all = tasks.iter().all(|task| {
                // The task of KVM is created by the first vCPU that runs, and has its restrictions.
                let name = if task.name == KVM_TASK {
                    "vcpu-0"
                } else {
                    &task.name
                };
                task.lists == self.expected_lists(name)
                    && (task.has_no_privileges || !self.is_isolated)
            });
            let names = tasks.iter().map(|task| &*task.name);
            has_all &= names.filter(|name| *name != KVM_TASK).eq(expected.clone());
            // SAFETY: the call has no memory operand.
            let is_readable = unsafe { libc::prctl(libc::PR_GET_DUMPABLE, 0, 0, 0, 0) } == 1;
            has_all &= is_readable != self.is_isolated;
            if has_all {
                tasks.retain(|task| task.name != KVM_TASK);
                return tasks;
            }
            // The process has no other way to tell it, because this thread is not the test.
            if start.elapsed() > TIMEOUT / 2 {
                let tasks = tasks
                    .iter()
                    .map(|t| (&t.name, t.lists, t.has_no_privileges));
                let tasks: Vec<_> = tasks.collect();
                eprintln!("wrong threads: {tasks:?}, {}, {is_readable}", self.lists);
                process::exit(1);
            }
            thread::sleep(Duration::from_millis(1));
        }
    }
}

/// Lets the thread make the call and returns the result.
fn call_on(task: &Task) -> i64 {
    RESULT.store(NO_RESULT, Ordering::SeqCst);
    // SAFETY: the call has no memory operand.
    let sent = unsafe { libc::syscall(libc::SYS_tgkill, process::id(), task.id, SIGNAL) };
    assert_eq!(sent, 0);
    let start = Instant::now();
    loop {
        match RESULT.load(Ordering::SeqCst) {
            NO_RESULT if start.elapsed() < TIMEOUT / 2 => thread::sleep(Duration::from_millis(1)),
            result => return result,
        }
    }
}

#[test]
#[ignore = "another test runs this"]
fn process_with_lists() {
    let Some(directory) = std::env::var_os(VARIABLE).map(PathBuf::from) else {
        return;
    };
    let text = |name| fs::read_to_string(directory.join(name)).ok();
    let name = text(THREAD).unwrap();
    let path = CString::new(text(PATH).unwrap()).unwrap();
    WANTED.set((text(CALL).unwrap(), path)).unwrap();
    // SAFETY: an all-zero `sigaction` is valid. The handler only reads, and uses atomics and system
    // calls.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = make_call as extern "C" fn(libc::c_int) as usize;
        action.sa_flags = libc::SA_RESTART;
        assert_eq!(libc::sigaction(SIGNAL, &action, std::ptr::null_mut()), 0);
    }
    // SAFETY: the call has no preconditions.
    let main = unsafe { libc::gettid() };
    let tasks = tasks();
    let own = tasks.iter().find(|task| task.id == main).unwrap();
    let mut before = Before {
        main,
        others: Vec::new(),
        lists: own.lists,
        has_api: text(API).is_some(),
        is_isolated: text(OFF).is_none(),
    };
    let others = tasks.iter().map(|task| task.id).filter(|id| *id != main);
    before.others.extend(others);
    let arguments = Arguments {
        boot: Boot::Kernel {
            kernel: directory.join("kernel"),
            initramfs: None,
            command_line: OsString::new(),
        },
        source: new_vm(2, 64 << 20),
        allocation: RamAllocation::OnDemand,
        isolation: before.is_isolated,
        ownership: None,
        variables: None,
        failure_timeout: Duration::ZERO,
        shutdown_timeout: SHUTDOWN_TIMEOUT,
        write_errors: WriteErrors::Report,
        paused: false,
        disks: Vec::new(),
        nics: Vec::new(),
        api: text(API).map(socket::Arguments::at),
    };
    thread::spawn(move || {
        // SAFETY: the call has no preconditions.
        before.others.push(unsafe { libc::gettid() });
        for task in before.wait_for_threads() {
            if name.is_empty() || task.name == name {
                // At once, so that no other message can be in the middle.
                let line = format!("{}: {}\n", task.name, call_on(&task));
                io::stderr().write_all(line.as_bytes()).unwrap();
            }
        }
        // They still work.
        // SAFETY: the call has no memory operand.
        unsafe { libc::kill(process::id() as i32, libc::SIGTERM) };
    });
    process::exit(exit_code_of(arguments).into());
}

/// What one process does.
#[derive(Debug, Default)]
struct Run<'a> {
    /// All of them if this is empty.
    thread: &'a str,
    call: &'a str,
    path: &'a str,
    socket: Option<&'a str>,
    is_off: bool,
}

impl Run<'_> {
    /// Returns how the process has ended, and the messages.
    fn run(&self) -> (process::ExitStatus, String) {
        static COUNT: AtomicI64 = AtomicI64::new(0);
        let count = COUNT.fetch_add(1, Ordering::Relaxed);
        let files = Files::new(&format!("lists-{count}"), &boot::bzimage(only_wait()));
        files.add(THREAD, self.thread.as_bytes());
        files.add(CALL, self.call.as_bytes());
        files.add(PATH, self.path.as_bytes());
        if let Some(socket) = self.socket {
            files.add(API, socket.as_bytes());
        }
        if self.is_off {
            files.add(OFF, b"");
        }
        let (mut process, _lines, errors) = files.start_test(PROCESS, false);
        (process.wait(), errors.join().unwrap())
    }

    /// The threads and what the call returned. The process has ended in the normal way.
    #[track_caller]
    fn results(&self) -> Vec<String> {
        let (status, errors) = self.run();
        assert_eq!(status.code(), Some(143), "{self:?}: {status}: {errors}");
        let lines = errors.lines().filter(|l| !l.starts_with("tivisor: "));
        lines.map(str::to_owned).collect()
    }

    #[track_caller]
    fn check_that_the_call_ends_the_process(&self) {
        let (status, errors) = self.run();
        let signal = status.signal();
        assert_eq!(signal, Some(libc::SIGSYS), "{self:?}: {status}: {errors}");
    }
}

/// The path of a file in the directory, as text for a [`Run`].
fn path(directory: &Directory, name: &str) -> String {
    directory.0.join(name).to_str().unwrap().into()
}

/// An error, and not the end of the process, because libraries try to open files that they can do
/// without. This also shows that each thread is restricted.
#[test]
fn no_thread_can_open_a_file() {
    let directory = Directory::for_sockets();
    let socket = path(&directory, "api");
    for socket in [None, Some(&*socket)] {
        let results = Run {
            call: OPEN,
            socket,
            ..Run::default()
        }
        .results();
        let mut names = NAMES.to_vec();
        if socket.is_some() {
            names.extend(API_NAMES);
        }
        names.sort();
        let expected: Vec<_> = names
            .iter()
            .map(|name| format!("{name}: {}", -libc::EACCES))
            .collect();
        assert_eq!(results, expected);
    }
}

#[test]
fn a_forbidden_call_of_any_thread_ends_the_process() {
    let directory = Directory::for_sockets();
    let socket = path(&directory, "api");
    let mut names = NAMES.to_vec();
    names.dedup();
    for thread in names {
        let others = ONLY_MAIN.into_iter().filter(|_| thread != MAIN);
        for call in FORBIDDEN.into_iter().chain(FOR_SOCKET).chain(others) {
            Run {
                thread,
                call,
                ..Run::default()
            }
            .check_that_the_call_ends_the_process();
        }
    }
    // These have more calls, and so has the process.
    for thread in iter::once(MAIN).chain(API_NAMES) {
        let others = ONLY_MAIN.into_iter().filter(|_| thread != MAIN);
        for call in FORBIDDEN.into_iter().chain(others) {
            Run {
                thread,
                call,
                socket: Some(&socket),
                ..Run::default()
            }
            .check_that_the_call_ends_the_process();
            // It was not removed at the end.
            fs::remove_file(&socket).unwrap();
        }
    }
}

/// The list of system calls cannot tell the paths apart, but Landlock can.
#[test]
fn only_files_next_to_the_socket_can_be_removed() {
    let directory = Directory::for_sockets();
    let other = Directory::for_sockets();
    let socket = path(&directory, "api");
    // The only threads that may remove a file.
    for (thread, path, expected) in [
        (MAIN, path(&directory, "file"), 0),
        (MAIN, path(&other, "file"), -libc::EACCES),
        ("signals", path(&directory, "file"), 0),
        ("signals", path(&other, "file"), -libc::EACCES),
    ] {
        fs::write(&path, "").unwrap();
        let run = Run {
            thread,
            call: REMOVE,
            path: &path,
            socket: Some(&socket),
            ..Run::default()
        };
        assert_eq!(run.results(), [format!("{thread}: {expected}")]);
        assert_eq!(fs::exists(&path).unwrap(), expected != 0);
        // The process has removed it.
        assert!(!fs::exists(&socket).unwrap());
    }
}

/// The threads that handle data of the guest or of a client keep their lists.
#[test]
fn without_the_isolation_only_some_threads_have_a_list() {
    let directory = Directory::for_sockets();
    let results = Run {
        call: OPEN,
        socket: Some(&path(&directory, "api")),
        is_off: true,
        ..Run::default()
    }
    .results();
    let mut names = [&NAMES[..], &API_NAMES].concat();
    names.sort();
    let expected: Vec<_> = names
        .iter()
        .map(|name| match *name {
            "virtio" | "api" | "api-close" => format!("{name}: {}", -libc::EACCES),
            _ => format!("{name}: 0"),
        })
        .collect();
    assert_eq!(results, expected);
}
