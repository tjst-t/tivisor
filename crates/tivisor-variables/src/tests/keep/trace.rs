//! Stops `keep` or one of its children at each system call, and changes what happens there. So the order
//! is the same each time.

use std::os::unix::process::ExitStatusExt;
use std::process::ExitStatus;
use std::{mem, ptr};

use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Change {
    /// The process ends before the call.
    Kill,
    /// The kernel does nothing and returns this error.
    Error(i32),
    /// The kernel does nothing, but returns 0.
    Pretend,
}

impl Change {
    /// Whether this can happen to the call.
    pub(super) fn is_possible(self, number: i64) -> bool {
        match self {
            Self::Kill => true,
            Self::Error(_) => !NEVER_FAIL.contains(&number),
            Self::Pretend => CAN_LIE.contains(&number),
        }
    }
}

/// Whose system calls are changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Target {
    Keep,
    /// This child, from 1.
    Child(usize),
}

/// Nobody looks for an error of these: the C library needs some of them to work at all.
const NEVER_FAIL: [i64; 6] = [
    libc::SYS_munmap,
    libc::SYS_exit_group,
    libc::SYS_exit,
    libc::SYS_getpid,
    libc::SYS_gettid,
    libc::SYS_rt_sigreturn,
];

/// Calls that return 0 after a success, where that is no answer to a question about files. The kernel does
/// not lie, but a filter of a container could.
const CAN_LIE: [i64; 6] = [
    libc::SYS_kill,
    libc::SYS_waitid,
    libc::SYS_poll,
    libc::SYS_setsockopt,
    libc::SYS_capset,
    libc::SYS_close_range,
];

pub(super) struct Traced {
    /// The exit code of `keep`. `None` after a signal.
    pub(super) code: Option<i32>,
    errors: thread::JoinHandle<String>,
    /// The numbers of the system calls of the target.
    pub(super) calls: Vec<i64>,
    /// The call that was changed.
    pub(super) changed: Option<i64>,
    pub(super) forks: usize,
    /// Whether a child was created while another one was there.
    pub(super) were_two: bool,
    /// Whether a child was there after the end of `keep`.
    pub(super) is_left: bool,
}

impl Traced {
    /// The messages. This waits until all children have ended too.
    pub(super) fn errors(self) -> String {
        self.errors.join().unwrap()
    }
}

fn check(result: i64) -> i64 {
    assert_ne!(result, -1, "{}", io::Error::last_os_error());
    result
}

fn wait(id: libc::pid_t) -> libc::c_int {
    let mut status = 0;
    // SAFETY: the kernel only writes to the status.
    check(unsafe { libc::waitpid(id, &raw mut status, libc::__WALL) }.into());
    status
}

fn go(id: libc::pid_t, request: libc::c_uint, signal: libc::c_int) {
    let none = ptr::null_mut::<libc::c_void>();
    // SAFETY: the call uses no memory.
    check_alive(unsafe { libc::ptrace(request, id, none, signal as libc::c_long) });
}

/// Returns false if the process was killed meanwhile, for example by `keep`. The next `wait` finds that.
fn check_alive(result: i64) -> bool {
    let is_gone = io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
    if result == -1 && is_gone {
        return false;
    }
    check(result);
    true
}

/// Whether it can still do something.
fn is_running(id: libc::pid_t) -> bool {
    match fs::read_to_string(format!("/proc/{id}/stat")) {
        Ok(stat) => {
            let state = stat.rsplit(')').next().unwrap().trim_start();
            !state.starts_with(['Z', 'X'])
        }
        Err(_) => false,
    }
}

/// Changes one call: how many with the same number were before it, since the first one of `keep` that
/// closes files, or since the start of the child. A process can wait one time more or less than in the
/// last run, and so the other calls still are the same ones.
pub(super) fn run(
    command: Command,
    given: [OwnedFd; 2],
    target: Target,
    change: Option<((i64, usize), Change)>,
) -> Traced {
    run_with(command, given, target, |at, number| {
        change
            .filter(|(call, _)| *call == (number, at))
            .map(|(_, change)| change)
    })
}

/// Changes all calls of `keep` with this number.
pub(super) fn run_all(
    command: Command,
    given: [OwnedFd; 2],
    number: i64,
    change: Change,
) -> Traced {
    run_with(command, given, Target::Keep, |_, found| {
        (found == number).then_some(change)
    })
}

/// `choose` sees each call of the first child before it happens. It can wait, or change the call.
pub(super) fn run_slowly(
    command: Command,
    given: [OwnedFd; 2],
    choose: impl Fn(i64) -> Option<Change>,
) -> Traced {
    run_with(command, given, Target::Child(1), |_, number| choose(number))
}

/// Lets `keep` make its first `kill` only when `may_go` says so.
pub(super) fn run_until_kill(
    command: Command,
    given: [OwnedFd; 2],
    may_go: mpsc::Receiver<()>,
) -> Traced {
    run_with(command, given, Target::Keep, |at, number| {
        if (number, at) == (libc::SYS_kill, 0) {
            may_go.recv().unwrap();
        }
        None
    })
}

/// `given` are the ends for `keep`. The VMM would not notice its end if they stayed open here.
fn run_with(
    mut command: Command,
    given: [OwnedFd; 2],
    target: Target,
    choose: impl Fn(usize, i64) -> Option<Change>,
) -> Traced {
    let none = ptr::null_mut::<libc::c_void>();
    let trace_me = move || {
        // SAFETY: the call uses no memory.
        match unsafe { libc::ptrace(libc::PTRACE_TRACEME, 0, 0, 0) } {
            -1 => Err(io::Error::last_os_error()),
            _ => Ok(()),
        }
    };
    // SAFETY: the closure only makes a system call.
    unsafe { command.pre_exec(trace_me) };
    #[expect(clippy::zombie_processes, reason = "this waits for it with `waitpid`")]
    let mut keep = command.spawn().unwrap();
    drop(given);
    // It can write more than a pipe can hold.
    let mut errors = keep.stderr.take().unwrap();
    let errors = thread::spawn(move || {
        let mut text = String::new();
        errors.read_to_string(&mut text).unwrap();
        text
    });
    let keep = keep.id() as libc::pid_t;
    assert!(libc::WIFSTOPPED(wait(keep)));
    let options = libc::PTRACE_O_TRACESYSGOOD | libc::PTRACE_O_TRACEFORK | libc::PTRACE_O_EXITKILL;
    // SAFETY: the call uses no memory.
    check(unsafe { libc::ptrace(libc::PTRACE_SETOPTIONS, keep, none, options) });

    let mut id = keep;
    let mut children: Vec<libc::pid_t> = Vec::new();
    let mut calls = Vec::new();
    let (mut changed, mut were_two) = (None, false);
    let mut has_begun = false;
    let mut result = None;
    let mut signal = 0;
    let status = loop {
        go(id, libc::PTRACE_SYSCALL, signal);
        signal = 0;
        let status = wait(id);
        if !libc::WIFSTOPPED(status) {
            break status;
        }
        if status >> 8 == libc::SIGTRAP | (libc::PTRACE_EVENT_FORK << 8) {
            let mut child: libc::c_ulong = 0;
            // SAFETY: the kernel writes one number.
            check(unsafe { libc::ptrace(libc::PTRACE_GETEVENTMSG, id, none, &raw mut child) });
            let child = child as libc::pid_t;
            were_two |= children.iter().any(|child| is_running(*child));
            children.push(child);
            assert!(libc::WIFSTOPPED(wait(child)));
            if target != Target::Child(children.len()) {
                go(child, libc::PTRACE_DETACH, 0);
                continue;
            }
            // From now on, only this one. The others are not looked at any more.
            go(keep, libc::PTRACE_DETACH, 0);
            id = child;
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
        let is_there = unsafe {
            check_alive(libc::ptrace(
                libc::PTRACE_GETREGS,
                id,
                none,
                &raw mut registers,
            )) && check_alive(libc::ptrace(
                libc::PTRACE_GET_SYSCALL_INFO,
                id,
                size,
                &raw mut info,
            ))
        };
        if !is_there {
            continue;
        }
        let set = |registers: &libc::user_regs_struct| {
            // SAFETY: the kernel only reads the structure.
            check_alive(unsafe {
                libc::ptrace(libc::PTRACE_SETREGS, id, none, ptr::from_ref(registers))
            });
        };
        if info.op != libc::PTRACE_SYSCALL_INFO_ENTRY {
            if let Some(result) = result.take() {
                registers.rax = result;
                set(&registers);
            }
            continue;
        }
        let number = registers.orig_rax as i64;
        has_begun |= number == libc::SYS_close_range;
        let is_target = match target {
            Target::Keep => has_begun,
            Target::Child(_) => id != keep,
        };
        if !is_target {
            continue;
        }
        let at = calls.iter().filter(|other| **other == number).count();
        calls.push(number);
        let Some(change) = choose(at, number) else {
            continue;
        };
        changed = Some(number);
        if change == Change::Kill {
            // SAFETY: the call has no memory operand. The process waits for this one.
            check(unsafe { libc::kill(id, libc::SIGKILL) }.into());
            break wait(id);
        }
        // Both filters allow this one, and it does nothing. Without a number, they would end the process.
        registers.orig_rax = libc::SYS_getpid as u64;
        set(&registers);
        result = Some(match change {
            Change::Error(error) => -i64::from(error) as u64,
            _ => 0,
        });
    };
    let status = match id == keep {
        true => status,
        false => wait(keep),
    };
    let is_left = children.iter().any(|child| is_running(*child));
    Traced {
        code: ExitStatus::from_raw(status).code(),
        errors,
        calls,
        changed,
        forks: children.len(),
        were_two,
        is_left,
    }
}
