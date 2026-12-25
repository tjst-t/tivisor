//! The threads of `tivisor run` can only make the system calls in their lists (D-43).
//!
//! The process sends a signal to each of its threads, whose handler makes the call. So these are
//! the real threads, whatever they do at that moment.

use std::os::unix::process::ExitStatusExt;
use std::sync::atomic::AtomicI64;

use super::power_off::Files;
use super::*;

/// The test below that is the process.
const PROCESS: &str = "run::defects::lists::process_with_lists";
/// The files with the name of the thread and the call.
const THREAD: &str = "thread";
const CALL: &str = "call";

/// All threads besides the main one, which are there for the whole life of a VM without devices
/// that need more.
const NAMES: [&str; 8] = [
    "backtraces",
    "interrupt-timer",
    "output",
    "output",
    "signals",
    "vcpu-0",
    "vcpu-1",
    "virtio",
];

/// A task of KVM, which appears among the threads of a process with a VM. It runs no code of the
/// process. The kernel cuts its name.
const KVM_TASK: &str = "kvm-nx-lpage-re";

const OPEN: &str = "open";
/// Calls that none of the threads may make. The kernel would refuse all of them for another
/// reason too, but does not get that far.
///
/// Without a socket for the management API, no thread has to remove a file.
const FORBIDDEN: [&str; 6] = [
    "socket",
    "create a VM",
    "write to a file",
    "end a process",
    "look for a file",
    "remove a file",
];

/// The index in [`FORBIDDEN`], or -1 for [`OPEN`].
static WANTED: AtomicI64 = AtomicI64::new(0);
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
    let result = match WANTED.load(Ordering::SeqCst) {
        -1 => number(libc::SYS_openat, libc::AT_FDCWD.into(), text, 0),
        0 => number(libc::SYS_socket, -1, 0, 0),
        // KVM_CREATE_VM
        1 => number(libc::SYS_ioctl, -1, 0xae01, 0),
        2 => number(libc::SYS_write, 0, text, 9),
        3 => number(libc::SYS_tgkill, -1, -1, 0),
        // Without a path.
        4 => number(libc::SYS_lstat, 0, 0, 0),
        _ => number(libc::SYS_unlink, 0, 0, 0),
    };
    let result = if result < 0 { -i64::from(*errno) } else { 0 };
    *errno = before;
    RESULT.store(result, Ordering::SeqCst);
}

struct Task {
    id: libc::pid_t,
    name: String,
    /// `Seccomp` is 2.
    has_list: bool,
}

/// All threads of this process, in the order of their names.
fn tasks() -> Vec<Task> {
    let entries = fs::read_dir("/proc/self/task").unwrap().flatten();
    let mut tasks: Vec<_> = entries
        .filter_map(|entry| {
            // The thread can end in the meantime.
            let status = fs::read_to_string(entry.path().join("status")).ok()?;
            let value = |name| {
                let value = status.lines().find_map(|line| line.strip_prefix(name));
                Some(value?.trim().to_owned())
            };
            Some(Task {
                id: entry.file_name().to_str()?.parse().ok()?,
                name: value("Name:")?,
                has_list: value("Seccomp:")? == "2",
            })
        })
        .collect();
    tasks.sort_by(|a, b| a.name.cmp(&b.name));
    tasks
}

/// The threads of the product, once all of them exist and have their lists.
fn wait_for_threads(others: &[libc::pid_t]) -> Vec<Task> {
    let start = Instant::now();
    loop {
        let mut tasks = tasks();
        tasks.retain(|task| !others.contains(&task.id) && task.name != KVM_TASK);
        let names: Vec<_> = tasks.iter().map(|task| &*task.name).collect();
        if names == NAMES && tasks.iter().all(|task| task.has_list) {
            return tasks;
        }
        // The process has no other way to tell it, because this thread is not the test.
        if start.elapsed() > TIMEOUT / 2 {
            let lists: Vec<_> = tasks.iter().map(|t| (&t.name, t.has_list)).collect();
            eprintln!("wrong threads: {lists:?}");
            process::exit(1);
        }
        thread::sleep(Duration::from_millis(1));
    }
}

/// Lets the thread make the call and returns the result.
fn call_on(task: &Task) -> i64 {
    RESULT.store(NO_RESULT, Ordering::SeqCst);
    // SAFETY: the call has no memory operand.
    let sent = unsafe { libc::syscall(libc::SYS_tgkill, process::id(), task.id, libc::SIGUSR2) };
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
    let text = |name| fs::read_to_string(directory.join(name)).unwrap();
    let (name, call) = (text(THREAD), text(CALL));
    let wanted = FORBIDDEN.iter().position(|c| *c == call);
    WANTED.store(wanted.map_or(-1, |i| i as i64), Ordering::SeqCst);
    // SAFETY: an all-zero `sigaction` is valid. The handler only uses atomics and system calls.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = make_call as extern "C" fn(libc::c_int) as usize;
        action.sa_flags = libc::SA_RESTART;
        assert_eq!(
            libc::sigaction(libc::SIGUSR2, &action, std::ptr::null_mut()),
            0
        );
    }
    // Those of the test itself.
    let mut others: Vec<_> = tasks().iter().map(|task| task.id).collect();
    thread::spawn(move || {
        // SAFETY: the call has no preconditions.
        others.push(unsafe { libc::gettid() });
        for task in wait_for_threads(&others) {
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
    let arguments = Arguments {
        kernel: directory.join("kernel"),
        initramfs: None,
        command_line: OsString::new(),
        cpus: 2,
        memory: 64 << 20,
        allocation: RamAllocation::OnDemand,
        disks: Vec::new(),
        nics: Vec::new(),
        api: None,
    };
    process::exit(exit_code_of(arguments).into());
}

machine_code!(only_wait, "2: hlt", "jmp 2b");

/// Returns how the process has ended, and the messages.
fn run_process(name: &str, call: &str) -> (process::ExitStatus, String) {
    let files = Files::new(
        &format!("lists-{}", call.replace(' ', "-")),
        &boot::bzimage(only_wait()),
    );
    files.add(THREAD, name.as_bytes());
    files.add(CALL, call.as_bytes());
    let (mut process, _lines, errors) = files.start_test(PROCESS, false);
    (process.wait(), errors.join().unwrap())
}

/// An error, and not the end of the process, because libraries try to open files that they can do
/// without. This also shows that each thread has a list.
#[test]
fn no_thread_can_open_a_file() {
    let (status, errors) = run_process("", OPEN);
    assert_eq!(status.code(), Some(143), "{status}: {errors}");
    let results: Vec<_> = errors
        .lines()
        .filter(|l| !l.starts_with("tivisor: "))
        .collect();
    let expected = NAMES.map(|name| format!("{name}: {}", -libc::EACCES));
    assert_eq!(results, expected, "{errors}");
}

#[test]
fn a_forbidden_call_of_any_thread_ends_the_process() {
    let mut names = NAMES.to_vec();
    names.dedup();
    for name in names {
        for call in FORBIDDEN {
            let (status, errors) = run_process(name, call);
            assert_eq!(
                status.signal(),
                Some(libc::SIGSYS),
                "{name}, {call}: {status}: {errors}"
            );
        }
    }
}
