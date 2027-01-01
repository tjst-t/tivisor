//! Stops `tivisor-launch` at each of its system calls, and changes what happens there.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};
use std::{mem, ptr, thread};

use super::{Ended, State, check};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Change {
    /// The process ends before the call.
    Kill,
    /// The kernel does nothing and returns this error.
    Error(i32),
    /// The kernel does nothing, but says that it did.
    Pretend,
    /// `fstat` looks at another file.
    OtherFile,
    /// `execve` begins only when `tivisor-launch` has closed all connections. The number does not count.
    Late,
}

/// What a run without a change does, and those with one must not do more than.
struct Call {
    number: i64,
    second: u64,
    third: u64,
    /// While it reads which processes exist.
    is_in_list: bool,
}

/// These cannot fail, so nobody looks for an error.
const NEVER_FAIL: [i64; 7] = [
    libc::SYS_umask,
    libc::SYS_getpid,
    libc::SYS_getuid,
    libc::SYS_geteuid,
    libc::SYS_getgid,
    libc::SYS_getegid,
    libc::SYS_exit_group,
];

/// The process reads again whether these had an effect.
const VERIFIED: [i64; 6] = [
    libc::SYS_keyctl,
    libc::SYS_setgroups,
    libc::SYS_setresgid,
    libc::SYS_setresuid,
    libc::SYS_capset,
    libc::SYS_prctl,
];

/// A failure of one of these is an error, also when the effective user or group is changed back.
const NECESSARY: [i64; 5] = [
    libc::SYS_lgetxattr,
    libc::SYS_setgroups,
    libc::SYS_setresgid,
    libc::SYS_setresuid,
    libc::SYS_capset,
];

/// Whether the last call sets another effective user or group than the process has, which begins as root,
/// or other groups. For those, every call is a change, because the process begins with one of its own.
fn changes_effective(calls: &[Call]) -> bool {
    let Some((last, before)) = calls.split_last() else {
        return false;
    };
    if last.number == libc::SYS_setgroups {
        return true;
    }
    let mut before = before.iter().rev();
    let old = before.find(|call| call.number == last.number);
    [libc::SYS_setresuid, libc::SYS_setresgid].contains(&last.number)
        && old.map_or(0, |call| call.second) != last.second
}

/// Directories are opened with only one of these flags.
fn opens_saved(call: &Call) -> bool {
    let flags = (libc::O_NONBLOCK | libc::O_NOFOLLOW) as u64;
    call.number == libc::SYS_openat && call.third & flags == flags
}

/// What the message for this is, if the last call looks at a file of the saved VM that the one before has
/// opened, or at a block device.
fn looks_at_file(calls: &[Call]) -> Option<&'static str> {
    let is_saved = matches!(calls, [.., open, look]
        if opens_saved(open) && look.number == libc::SYS_fstat);
    match is_saved {
        true => Some("is not a regular file"),
        false => looks_at_disk(calls).then_some("another file was opened than"),
    }
}

/// Whether the last one of these looks at the block device that the one before has opened.
fn looks_at_disk(calls: &[Call]) -> bool {
    matches!(calls, [.., open, look]
        if open.number == libc::SYS_openat
            && open.third & libc::O_EXCL as u64 != 0
            && look.number == libc::SYS_fstat)
}

/// Which process is changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target {
    Launch,
    /// The child that becomes `tivisor-variables`, from its first call.
    Service,
}

struct Run {
    /// Of `tivisor-launch`.
    status: ExitStatus,
    ended: Ended,
    calls: Vec<Call>,
    /// Whether the child that was changed has ended without becoming the program, because of a signal.
    was_child_killed: bool,
    /// Whether another process existed at the end of `tivisor-launch`. Without root, nobody knows.
    is_left: bool,
}

/// Runs the command, which becomes another program at the end, and changes the call with this number.
/// Those of `tivisor-launch` are counted from the first one with an effect, which closes files, and some
/// are left out.
fn run(mut command: Command, target: Target, change: Option<(usize, Change)>) -> Run {
    command.stdin(Stdio::null());
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let none = ptr::null_mut::<libc::c_void>();
    let trace_me = move || {
        // SAFETY: the call uses no memory.
        check(unsafe { libc::ptrace(libc::PTRACE_TRACEME, 0, 0, 0) } as i32);
        Ok(())
    };
    // SAFETY: the closure only makes a system call.
    unsafe { command.pre_exec(trace_me) };
    #[expect(clippy::zombie_processes, reason = "this waits for it with `waitpid`")]
    let mut launch = command.spawn().unwrap();
    let launch_id = launch.id() as libc::pid_t;
    let mut id = launch_id;
    let wait = |id| {
        let mut status = 0;
        // SAFETY: the kernel only writes to the status.
        check(unsafe { libc::waitpid(id, &raw mut status, libc::__WALL) });
        status
    };
    let go = |id: libc::pid_t, request: libc::c_uint, signal: libc::c_int| {
        // SAFETY: the call uses no memory.
        check(unsafe { libc::ptrace(request, id, none, signal as libc::c_long) } as i32)
    };
    assert!(libc::WIFSTOPPED(wait(id)));
    let options = libc::PTRACE_O_TRACESYSGOOD | libc::PTRACE_O_TRACEEXEC | libc::PTRACE_O_EXITKILL;
    let set_options = |options: libc::c_int| {
        // SAFETY: as above.
        check(unsafe { libc::ptrace(libc::PTRACE_SETOPTIONS, launch_id, none, options) } as i32);
    };
    set_options(options);

    let mut calls: Vec<Call> = Vec::new();
    let mut lists = 0;
    let mut in_list = 0;
    let mut result = None;
    let mut signal = 0;
    let mut is_target = target == Target::Launch;
    let status = loop {
        go(id, libc::PTRACE_SYSCALL, signal);
        signal = 0;
        let status = wait(id);
        if !libc::WIFSTOPPED(status) {
            break Some(status);
        }
        let event = |event| status >> 8 == libc::SIGTRAP | (event << 8);
        if event(libc::PTRACE_EVENT_EXEC) {
            // The other program runs normally. It can only end when somebody reads what it writes.
            go(id, libc::PTRACE_DETACH, 0);
            break None;
        }
        if event(libc::PTRACE_EVENT_FORK) {
            let mut child: libc::c_ulong = 0;
            // SAFETY: the kernel writes one number.
            check(
                unsafe { libc::ptrace(libc::PTRACE_GETEVENTMSG, id, none, &raw mut child) } as i32,
            );
            // From now on, only this child. It has the same options.
            go(id, libc::PTRACE_DETACH, 0);
            id = child as libc::pid_t;
            assert!(libc::WIFSTOPPED(wait(id)));
            is_target = true;
            continue;
        }
        if libc::WSTOPSIG(status) != libc::SIGTRAP | 0x80 {
            // A signal, which it gets.
            signal = libc::WSTOPSIG(status);
            continue;
        }
        // SAFETY: the kernel fills the structures, and all their bytes can be zero.
        let (mut registers, mut info): (libc::user_regs_struct, libc::ptrace_syscall_info) =
            unsafe { mem::zeroed() };
        let size = ptr::without_provenance_mut::<libc::c_void>(size_of_val(&info));
        // SAFETY: as above, and the kernel writes at most the size.
        unsafe {
            check(libc::ptrace(libc::PTRACE_GETREGS, id, none, &raw mut registers) as i32);
            check(libc::ptrace(libc::PTRACE_GET_SYSCALL_INFO, id, size, &raw mut info) as i32);
        }
        if info.op != libc::PTRACE_SYSCALL_INFO_ENTRY {
            if let Some(result) = result.take() {
                registers.rax = result;
                // SAFETY: the kernel only reads the structure.
                check(
                    unsafe { libc::ptrace(libc::PTRACE_SETREGS, id, none, &raw const registers) }
                        as i32,
                );
            }
            continue;
        }
        let number = registers.orig_rax as i64;
        if !is_target {
            // The child is the only one that starts after this.
            if number == libc::SYS_pipe2 {
                set_options(options | libc::PTRACE_O_TRACEFORK);
            }
            continue;
        }
        if target == Target::Launch && calls.is_empty() && number != libc::SYS_close_range {
            continue;
        }
        // The list of all processes needs the same calls for each of them, and their number changes. So
        // only those for the first ones count. There is one list for each user, and the second call of
        // each one finds its end.
        if number == libc::SYS_getdents64 {
            lists += 1;
            in_list = 0;
        }
        let is_in_list = lists % 2 == 1;
        if is_in_list {
            in_list += 1;
            if in_list > 20 {
                continue;
            }
        }
        calls.push(Call {
            number,
            second: registers.rsi,
            third: registers.rdx,
            is_in_list: is_in_list && number != libc::SYS_getdents64,
        });
        if let Some((_, Change::Late)) = change {
            if number == libc::SYS_execve {
                super::wait_until("no connection", || sockets(launch_id) == 0);
                go(id, libc::PTRACE_DETACH, 0);
                break None;
            }
            continue;
        }
        let Some((_, change)) = change.filter(|(at, _)| *at + 1 == calls.len()) else {
            continue;
        };
        // The numbers of the calls can differ a bit between two runs, with the places of the memory.
        let is_possible = match change {
            Change::Kill => true,
            Change::Error(_) => !NEVER_FAIL.contains(&number),
            Change::Pretend => VERIFIED.contains(&number),
            Change::OtherFile => looks_at_file(&calls).is_some(),
            Change::Late => unreachable!(),
        };
        if !is_possible {
            continue;
        }
        match change {
            // /dev/null
            Change::OtherFile => registers.rdi = 0,
            _ => registers.orig_rax = u64::MAX,
        }
        // SAFETY: the kernel only reads the structure.
        check(unsafe { libc::ptrace(libc::PTRACE_SETREGS, id, none, &raw const registers) } as i32);
        result = match change {
            Change::Kill => {
                // SAFETY: the call has no memory operand. The process still waits for this one.
                check(unsafe { libc::kill(id, libc::SIGKILL) });
                break Some(wait(id));
            }
            Change::Error(error) => Some(-i64::from(error) as u64),
            Change::Pretend => Some(0),
            Change::OtherFile | Change::Late => None,
        };
    };
    let was_child_killed = id != launch_id && status.is_some_and(|s| libc::WIFSIGNALED(s));
    let has_ended = status.filter(|_| id == launch_id);
    // Both can have more to write than the pipes can hold.
    let read = |mut pipe: Box<dyn Read + Send>| {
        thread::spawn(move || {
            let mut text = String::new();
            pipe.read_to_string(&mut text).unwrap();
            text
        })
    };
    let output = read(Box::new(launch.stdout.take().unwrap()));
    let errors = read(Box::new(launch.stderr.take().unwrap()));
    let status = ExitStatus::from_raw(has_ended.unwrap_or_else(|| wait(launch_id)));
    let is_left = super::is_root()
        && [super::root::VMM, super::root::VARIABLES]
            .into_iter()
            .any(super::root::is_left);
    // Children that are left would keep these open.
    let [output, errors] = [output, errors].map(|text| text.join().unwrap());
    Run {
        status,
        ended: Ended {
            code: status.code(),
            output,
            errors,
        },
        calls,
        was_child_killed,
        is_left,
    }
}

/// How many this process has open.
fn sockets(process: libc::pid_t) -> usize {
    let files = fs::read_dir(format!("/proc/{process}/fd")).unwrap();
    let is_socket = |link: &PathBuf| link.to_str().unwrap().starts_with("socket:");
    files
        // Others can be closed meanwhile.
        .filter_map(|file| fs::read_link(file.unwrap().path()).ok())
        .filter(is_socket)
        .count()
}

/// Runs the command, but the child becomes `tivisor-variables` only after `tivisor-launch` has given up.
pub fn with_late_program(command: Command) -> Ended {
    run(command, Target::Service, Some((0, Change::Late))).ended
}

/// Whatever happens at any system call of `tivisor-launch` or of the child that becomes
/// `tivisor-variables`, the two other programs run with exactly the same state as without a change, or the
/// VMM does not run at all. A socket is left only if somebody is told, or after a kill. `service` is the
/// file with the state of the second program.
pub fn every_failure(api: &Path, service: &Path, command: &dyn Fn() -> Command) {
    let is_left = || fs::symlink_metadata(api).is_ok();
    // It exists before, because the program cannot create it.
    let forget = || fs::write(service, "").unwrap();
    let state_of_service = || {
        let output = fs::read_to_string(service).unwrap();
        (!output.is_empty()).then(|| State::of_output(&output))
    };
    let run = |target, change| {
        // After a kill, what is left ends by itself, but may need a moment.
        if super::is_root() {
            super::root::wait_for_the_end();
        }
        forget();
        run(command(), target, change)
    };
    let Run { ended, calls, .. } = run(Target::Launch, None);
    let expected = State::of(&ended).in_order_of_arguments();
    let expected_service = state_of_service();
    assert!(expected_service.is_some());
    fs::remove_file(api).unwrap();

    // Every child starts before a device is opened. Then the order is that of 3.1.
    let first = |number| calls.iter().position(|call| call.number == number);
    let last = |number| calls.iter().rposition(|call| call.number == number);
    const FORKS: [i64; 3] = [libc::SYS_clone, libc::SYS_clone3, libc::SYS_fork];
    let tap = calls
        .iter()
        .position(|call| call.number == libc::SYS_ioctl && call.second == libc::TUNSETIFF);
    let saved = calls.iter().position(opens_saved);
    let steps = [
        Some(first(libc::SYS_close_range)),
        Some(first(libc::SYS_prlimit64)),
        Some(FORKS.into_iter().filter_map(first).min()),
        Some(first(libc::SYS_bind)),
        Some(first(libc::SYS_socketpair)),
        Some(FORKS.into_iter().filter_map(last).max()),
        super::is_root().then_some(saved),
        super::is_root().then_some(tap),
        super::is_root().then_some(first(libc::SYS_unshare)),
        // The earlier ones are for a moment.
        super::is_root().then_some(last(libc::SYS_setgroups)),
        Some(first(libc::SYS_execve)),
    ];
    let steps: Vec<_> = steps.into_iter().flatten().collect();
    assert!(
        steps.iter().all(Option::is_some) && steps.is_sorted(),
        "{steps:?}"
    );

    let mut other_files = 0;
    let mut in_list = 0;
    let child_calls = run(Target::Service, None).calls;
    fs::remove_file(api).unwrap();
    let mut all_results = BTreeMap::new();
    for (target, calls) in [(Target::Launch, &calls), (Target::Service, &child_calls)] {
        let user = match target {
            Target::Launch => "the user of the VMM",
            Target::Service => "the user of tivisor-variables",
        };
        let mut results = BTreeMap::<_, usize>::new();
        for (at, call) in calls.iter().enumerate() {
            let mut changes = vec![Change::Kill];
            if !NEVER_FAIL.contains(&call.number) {
                changes.extend([Change::Error(libc::EPERM), Change::Error(libc::ENOMEM)]);
            }
            if VERIFIED.contains(&call.number) {
                changes.push(Change::Pretend);
            }
            if looks_at_file(&calls[..=at]).is_some() {
                changes.push(Change::OtherFile);
                other_files += 1;
            }
            for change in changes {
                let what = format!("{target:?}, call {at} (number {}), {change:?}", call.number);
                let changed = run(target, Some((at, change)));
                let (status, ended, before) = (changed.status, &changed.ended, &changed.calls);
                let cannot_become = format!("cannot become {user}: ");
                // The number of this run counts, because the calls can differ a bit.
                let message = before.get(at).and_then(|call| match (change, call.number) {
                    (Change::Kill, _) => None,
                    (Change::OtherFile, _) => looks_at_file(&before[..=at]),
                    // Elsewhere, a filter of a container may forbid it anyway.
                    (_, libc::SYS_keyctl) if !super::is_root() => None,
                    (_, libc::SYS_keyctl) => Some(&*cannot_become),
                    // Otherwise it would open or keep something as the wrong user.
                    (Change::Pretend, _) if changes_effective(&before[..=at]) => Some(""),
                    (Change::Pretend, _) => None,
                    (_, libc::SYS_openat | libc::SYS_read) if call.is_in_list => {
                        in_list += 1;
                        Some("it is not known whether a process of the user of ")
                    }
                    (_, libc::SYS_lgetxattr) => Some("cannot look for an access control list: "),
                    (_, libc::SYS_chdir) => Some("cannot change the directory: "),
                    (_, number) if NECESSARY.contains(&number) => Some(""),
                    _ => None,
                });
                let errors = &ended.errors;
                if let Some(message) = message {
                    let is_told = match message {
                        "" => {
                            errors.contains(&cannot_become)
                                || errors.contains("cannot use another user for a moment ")
                                || errors.contains(" of this process did not change as expected")
                        }
                        message => errors.contains(message),
                    };
                    assert!(status.code() == Some(1) && is_told, "{what}: {errors}");
                }
                let mut before = before.iter().rev().skip(1);
                let is_bound = before.any(|call| call.number == libc::SYS_bind);
                let result = match (status.code(), status.signal()) {
                    // The VMM finds nobody at the connection.
                    (Some(0), _) if changed.was_child_killed => {
                        let state = State::of(ended).in_order_of_arguments();
                        assert_eq!(state, expected, "{what}: {errors}");
                        assert_eq!(state_of_service(), None, "{what}");
                        "runs without the other program"
                    }
                    (Some(0), _) => {
                        let state = State::of(ended).in_order_of_arguments();
                        assert_eq!(state, expected, "{what}: {errors}");
                        assert_eq!(state_of_service(), expected_service, "{what}: {errors}");
                        assert!(is_left());
                        "runs"
                    }
                    (Some(1), _) => {
                        assert_eq!(ended.output, "", "{what}");
                        assert!(errors.contains("tivisor-launch: error: "), "{what}");
                        // Nothing has changed, and nobody can change something later.
                        assert!(!changed.is_left, "{what}: {errors}");
                        let is_told = errors.contains("is still there (");
                        assert_eq!(is_left(), is_told, "{what}: {errors}");
                        if is_told {
                            "leaves the socket"
                        } else {
                            "is refused"
                        }
                    }
                    // The standard library does not expect that a directory cannot be closed.
                    (Some(3), _) if errors.contains("unexpected error during closedir") => {
                        assert_eq!(ended.output, "", "{what}");
                        assert!(!is_left(), "{what}");
                        let advice = "\"If the exit code is 3\" in docs/launcher.md";
                        assert!(errors.contains(advice), "{what}: {errors}");
                        "panics"
                    }
                    // Rust ends the process if there is no memory.
                    (None, Some(libc::SIGKILL | libc::SIGABRT)) => {
                        assert_eq!(ended.output, "", "{what}");
                        assert!(is_bound || !is_left(), "{what}");
                        "is killed"
                    }
                    _ => panic!("{what}: {status}: {errors}"),
                };
                *results.entry(result).or_default() += 1;
                if is_left() {
                    fs::remove_file(api).unwrap();
                }
            }
        }
        println!("{target:?}: {} system calls: {results:?}", calls.len());
        all_results.insert(user, results);
    }
    // One kill for each call of the child.
    let child_results = &all_results["the user of tivisor-variables"];
    assert!(child_results["runs without the other program"] >= child_calls.len());
    assert!(child_results["is refused"] > 10);
    // Most of those of root come after the socket exists, and some after it cannot be removed any more.
    if super::is_root() {
        assert!(all_results["the user of the VMM"]["leaves the socket"] > 50);
        // Both disks, both files of the saved VM, and at least one process.
        assert_eq!(other_files, 4);
        assert!(in_list >= 4, "{in_list}");
    }
    // The last state shows that all devices are free again.
    let last = run(Target::Launch, None);
    assert_eq!(State::of(&last.ended).in_order_of_arguments(), expected);
    assert_eq!(state_of_service(), expected_service);
}

/// Runs the command, but stops its first child for good, after that has changed its user. Returns whether
/// the child was killed.
pub fn with_stopped_child(mut command: Command) -> (ExitStatus, String, bool) {
    command.stdin(Stdio::null());
    command.stdout(Stdio::null()).stderr(Stdio::piped());
    let none = ptr::null_mut::<libc::c_void>();
    let trace_me = move || {
        // SAFETY: the call uses no memory.
        check(unsafe { libc::ptrace(libc::PTRACE_TRACEME, 0, 0, 0) } as i32);
        Ok(())
    };
    // SAFETY: the closure only makes a system call.
    unsafe { command.pre_exec(trace_me) };
    #[expect(clippy::zombie_processes, reason = "this waits for it with `waitpid`")]
    let mut launch = command.spawn().unwrap();
    let id = launch.id() as libc::pid_t;
    let wait = |id| {
        let mut status = 0;
        // SAFETY: the kernel only writes to the status.
        check(unsafe { libc::waitpid(id, &raw mut status, libc::__WALL) });
        status
    };
    assert!(libc::WIFSTOPPED(wait(id)));
    let options = libc::PTRACE_O_TRACEFORK | libc::PTRACE_O_EXITKILL;
    // SAFETY: the calls use no memory of this process.
    check(unsafe { libc::ptrace(libc::PTRACE_SETOPTIONS, id, none, options) } as i32);
    let go = |signal: libc::c_int| {
        // SAFETY: as above.
        check(unsafe { libc::ptrace(libc::PTRACE_CONT, id, none, signal as libc::c_long) } as i32)
    };
    let mut was_killed = false;
    go(0);
    let status = loop {
        let status = wait(id);
        if !libc::WIFSTOPPED(status) {
            break status;
        }
        if status >> 8 != libc::SIGTRAP | (libc::PTRACE_EVENT_FORK << 8) {
            go(libc::WSTOPSIG(status));
            continue;
        }
        let mut child: libc::c_ulong = 0;
        // SAFETY: the kernel writes one number.
        check(unsafe { libc::ptrace(libc::PTRACE_GETEVENTMSG, id, none, &raw mut child) } as i32);
        let child = child as libc::pid_t;
        assert!(libc::WIFSTOPPED(wait(child)));
        // SAFETY: the kernel fills the structure, and all its bytes can be zero.
        let mut registers: libc::user_regs_struct = unsafe { mem::zeroed() };
        // This is the first call after the change.
        while registers.orig_rax != libc::SYS_prlimit64 as u64 {
            // SAFETY: the calls only write to the structure.
            unsafe {
                check(libc::ptrace(libc::PTRACE_SYSCALL, child, none, none) as i32);
                assert!(libc::WIFSTOPPED(wait(child)));
                check(libc::ptrace(libc::PTRACE_GETREGS, child, none, &raw mut registers) as i32);
            }
        }
        go(0);
        let begin = Instant::now();
        let mut end = 0;
        let flags = libc::__WALL | libc::WNOHANG;
        // SAFETY: the kernel only writes to the status.
        while check(unsafe { libc::waitpid(child, &raw mut end, flags) }) == 0 {
            assert!(begin.elapsed() < Duration::from_secs(60), "nobody kills it");
            thread::sleep(Duration::from_millis(10));
        }
        was_killed = libc::WIFSIGNALED(end) && libc::WTERMSIG(end) == libc::SIGKILL;
    };
    let mut errors = String::new();
    let mut pipe = launch.stderr.take().unwrap();
    pipe.read_to_string(&mut errors).unwrap();
    (ExitStatus::from_raw(status), errors, was_killed)
}
