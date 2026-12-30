//! Stops `tivisor-launch` at each of its system calls, and changes what happens there.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::{mem, ptr};

use super::{Ended, State, check};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Change {
    /// The process ends before the call.
    Kill,
    /// The kernel does nothing and returns this error.
    Error(i32),
    /// The kernel does nothing, but says that it did.
    Pretend,
}

/// What a run without a change does, and those with one must not do more than.
struct Call {
    number: i64,
    second: u64,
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
const NECESSARY: [i64; 4] = [
    libc::SYS_setgroups,
    libc::SYS_setresgid,
    libc::SYS_setresuid,
    libc::SYS_capset,
];

/// Runs the command, which becomes another program at the end, and changes the call with this number.
/// They are counted from the first one with an effect, which closes files, and some are left out.
fn run(mut command: Command, change: Option<(usize, Change)>) -> (ExitStatus, Ended, Vec<Call>) {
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
    let mut child = command.spawn().unwrap();
    let id = child.id() as libc::pid_t;
    let wait = || {
        let mut status = 0;
        // SAFETY: the kernel only writes to the status.
        check(unsafe { libc::waitpid(id, &raw mut status, 0) });
        status
    };
    let go = |request| {
        // SAFETY: the call uses no memory.
        check(unsafe { libc::ptrace(request, id, none, none) } as i32)
    };
    assert!(libc::WIFSTOPPED(wait()));
    let options = libc::PTRACE_O_TRACESYSGOOD | libc::PTRACE_O_TRACEEXEC | libc::PTRACE_O_EXITKILL;
    // SAFETY: as above.
    check(unsafe { libc::ptrace(libc::PTRACE_SETOPTIONS, id, none, options) } as i32);

    let mut calls: Vec<Call> = Vec::new();
    let (mut lists, mut in_list) = (0, 0);
    let mut is_inside = false;
    let mut result = None;
    let status = loop {
        go(libc::PTRACE_SYSCALL);
        let status = wait();
        if !libc::WIFSTOPPED(status) {
            break status;
        }
        if status >> 8 == libc::SIGTRAP | (libc::PTRACE_EVENT_EXEC << 8) {
            // The other program runs normally.
            go(libc::PTRACE_DETACH);
            break wait();
        }
        if libc::WSTOPSIG(status) != libc::SIGTRAP | 0x80 {
            // A signal, which it gets.
            let signal = libc::WSTOPSIG(status) as libc::c_long;
            // SAFETY: the call uses no memory.
            check(unsafe { libc::ptrace(libc::PTRACE_SYSCALL, id, none, signal) } as i32);
            let status = wait();
            if !libc::WIFSTOPPED(status) {
                break status;
            }
            is_inside = !is_inside;
            continue;
        }
        is_inside = !is_inside;
        // SAFETY: the kernel fills the structure, and all its bytes can be zero.
        let mut registers: libc::user_regs_struct = unsafe { mem::zeroed() };
        // SAFETY: as above.
        check(unsafe { libc::ptrace(libc::PTRACE_GETREGS, id, none, &raw mut registers) } as i32);
        if !is_inside {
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
        if calls.is_empty() && number != libc::SYS_close_range {
            continue;
        }
        // The list of all processes needs the same calls for each of them, and their number changes. So
        // only those for the first ones count.
        lists += usize::from(number == libc::SYS_getdents64);
        if lists == 1 {
            in_list += 1;
            if in_list > 20 {
                continue;
            }
        }
        calls.push(Call {
            number,
            second: registers.rsi,
        });
        let Some((_, change)) = change.filter(|(at, _)| *at + 1 == calls.len()) else {
            continue;
        };
        // The numbers of the calls can differ a bit between two runs, with the places of the memory.
        let is_possible = match change {
            Change::Kill => true,
            Change::Error(_) => !NEVER_FAIL.contains(&number),
            Change::Pretend => VERIFIED.contains(&number),
        };
        if !is_possible {
            continue;
        }
        registers.orig_rax = u64::MAX;
        // SAFETY: the kernel only reads the structure.
        check(unsafe { libc::ptrace(libc::PTRACE_SETREGS, id, none, &raw const registers) } as i32);
        result = match change {
            Change::Kill => {
                child.kill().unwrap();
                break wait();
            }
            Change::Error(error) => Some(-i64::from(error) as u64),
            Change::Pretend => Some(0),
        };
    };
    let status = ExitStatus::from_raw(status);
    let mut text = [String::new(), String::new()];
    // Children that are left would keep these open.
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut text[0])
        .unwrap();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut text[1])
        .unwrap();
    let [output, errors] = text;
    let ended = Ended {
        code: status.code(),
        output,
        errors,
    };
    (status, ended, calls)
}

/// Whatever happens at any system call, the other program runs with exactly the same state as without a
/// change, or it does not run at all. A socket is left only if somebody is told, or after a kill.
pub fn every_failure(api: &Path, command: &dyn Fn() -> Command) {
    let is_left = || fs::symlink_metadata(api).is_ok();
    let (_, ended, calls) = run(command(), None);
    let expected = State::of(&ended);
    fs::remove_file(api).unwrap();

    // Every child starts before a device is opened. Then the order is that of 3.1.
    let first = |number| calls.iter().position(|call| call.number == number);
    let fork = first(libc::SYS_clone)
        .or(first(libc::SYS_clone3))
        .or(first(libc::SYS_fork));
    let tap = calls
        .iter()
        .position(|call| call.number == libc::SYS_ioctl && call.second == libc::TUNSETIFF);
    let steps = [
        Some(first(libc::SYS_close_range)),
        Some(first(libc::SYS_prlimit64)),
        Some(fork),
        Some(first(libc::SYS_bind)),
        super::is_root().then_some(tap),
        super::is_root().then_some(first(libc::SYS_unshare)),
        super::is_root().then_some(first(libc::SYS_setgroups)),
        Some(first(libc::SYS_execve)),
    ];
    let steps: Vec<_> = steps.into_iter().flatten().collect();
    assert!(
        steps.iter().all(Option::is_some) && steps.is_sorted(),
        "{steps:?}"
    );

    let mut results = BTreeMap::<_, usize>::new();
    for (at, call) in calls.iter().enumerate() {
        let mut changes = vec![Change::Kill];
        if !NEVER_FAIL.contains(&call.number) {
            changes.extend([Change::Error(libc::EPERM), Change::Error(libc::ENOMEM)]);
        }
        if VERIFIED.contains(&call.number) {
            changes.push(Change::Pretend);
        }
        for change in changes {
            let what = format!("call {at} (number {}), {change:?}", call.number);
            // A child of the last run may need a moment to end after its output has.
            if super::is_root() {
                super::root::wait_for_the_end_of_the_vmm();
            }
            let (status, ended, before) = run(command(), Some((at, change)));
            // The number of this run counts, because the calls can differ a bit.
            if let Some(call) = before.get(at)
                && match call.number {
                    // Elsewhere, a filter of a container may forbid it anyway.
                    libc::SYS_keyctl => super::is_root() && change != Change::Kill,
                    number => NECESSARY.contains(&number) && matches!(change, Change::Error(_)),
                }
            {
                let errors = &ended.errors;
                let is_told = errors.contains("cannot become the user of the VMM: ")
                    || errors.contains("cannot use another user for a moment ");
                assert!(status.code() == Some(1) && is_told, "{what}: {errors}");
            }
            let mut before = before.iter().rev().skip(1);
            let is_bound = before.any(|call| call.number == libc::SYS_bind);
            let errors = &ended.errors;
            let result = match (status.code(), status.signal()) {
                (Some(0), _) => {
                    assert_eq!(State::of(&ended), expected, "{what}: {errors}");
                    assert!(is_left());
                    "runs"
                }
                (Some(1), _) => {
                    assert_eq!(ended.output, "", "{what}");
                    assert!(errors.contains("tivisor-launch: error: "), "{what}");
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
    println!("{} system calls: {results:?}", calls.len());
    // Most of those of root come after the socket exists, and some after it cannot be removed any more.
    if super::is_root() {
        assert!(results["leaves the socket"] > 50);
    }
    // The last state shows that all devices are free again.
    let (_, ended, _) = run(command(), None);
    assert_eq!(State::of(&ended), expected);
}
