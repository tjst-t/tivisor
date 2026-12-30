//! A child that becomes the VMM, or `tivisor-variables`, as far as possible, looks around, and ends (3.1).
//!
//! Whatever fails there would also fail later, when this process cannot remove the socket any more. The
//! child changes its privileges for good, so this process never has a mixture.

use std::ffi::{CString, OsStr};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::{Duration, Instant};

use crate::privileges::give_up;
use crate::users::{Identity, Program, with_effective};
use crate::{Failure, check, tell};

/// The file system of the program can be slow. The child can also be stopped: processes of its user can
/// send signals to it.
const LIMIT: Duration = Duration::from_secs(10);
/// After SIGKILL.
const KILL_LIMIT: Duration = Duration::from_secs(1);

/// The exit code of a child that has found another process of its user.
const NOT_ALONE: i32 = 4;

/// Sets what SIGCHLD does, and returns what it did. If whoever has started this process ignores this signal,
/// nobody can wait for a child, so it needs the default as long as there can be one.
pub(crate) fn handle_ends(handler: libc::sighandler_t) -> Result<libc::sighandler_t, String> {
    // SAFETY: all bytes of this structure can be zero. After `execve`, only the default and "ignore" are
    // possible, and this program has no other handler.
    let (mut new, mut old): (libc::sigaction, libc::sigaction) = unsafe { std::mem::zeroed() };
    new.sa_sigaction = handler;
    // SAFETY: both structures are valid for the call.
    check(unsafe { libc::sigaction(libc::SIGCHLD, &raw const new, &raw mut old) })
        .map_err(|e| format!("cannot change what SIGCHLD does: {e}"))?;
    Ok(old.sa_sigaction)
}

/// Returns whether the program would be the only process of its user. The error is a message for the user.
pub(crate) fn try_start(
    program: Program,
    identity: &Identity,
    file: &OsStr,
) -> Result<bool, Failure> {
    #[expect(clippy::disallowed_methods, reason = "it ends before the VMM starts")]
    // SAFETY: this process has one thread, so the child can do everything.
    let child = check(unsafe { libc::fork() }).map_err(|e| format!("cannot start a child: {e}"))?;
    if child == 0 {
        let code = match catch_unwind(AssertUnwindSafe(|| look_around(program, identity, file))) {
            Ok(Ok(true)) => 0,
            Ok(Ok(false)) => NOT_ALONE,
            Ok(Err(e)) => {
                tell("error: ", e);
                1
            }
            Err(_) => 3,
        };
        // SAFETY: the call has no memory operand. Nothing of the parent is dropped here.
        unsafe { libc::_exit(code) };
    }
    let child = child as libc::pid_t;
    let problem = match wait(child, LIMIT) {
        Ok(Some(status)) => {
            if libc::WIFSIGNALED(status) {
                return Err(Failure::Other(format!(
                    "a test as the user of {program} was ended by the signal {}. A process of the same \
                     user may be left, and may have sent it",
                    libc::WTERMSIG(status)
                )));
            }
            return match libc::WEXITSTATUS(status) {
                0 => Ok(true),
                NOT_ALONE => Ok(false),
                _ => Err(Failure::Other(format!(
                    "a test as the user of {program} has failed, so the VMM was not started"
                ))),
            };
        }
        Ok(None) => format!("it did not end within {} seconds", LIMIT.as_secs()),
        Err(e) => format!("cannot wait for it: {e}"),
    };
    let problem = format!("a test as the user of {program} has failed: {problem}");
    match kill(identity, child).is_ok() && matches!(wait(child, KILL_LIMIT), Ok(Some(_))) {
        true => Err(Failure::Other(problem)),
        false => Err(Failure::Left(format!(
            "{problem}. {}",
            is_left(child, "it could not be ended")
        ))),
    }
}

/// What to say about a child that may still exist. It must not sound as if the VM could simply be started
/// again.
pub(crate) fn is_left(child: libc::pid_t, why: &str) -> String {
    format!("The process {child} may still exist: {why}")
}

/// Waits for the end of the child, and returns its status, or nothing if it needs more time.
pub(crate) fn wait(child: libc::pid_t, limit: Duration) -> io::Result<Option<libc::c_int>> {
    let end = Instant::now() + limit;
    // SAFETY: the call has no memory operand.
    let file = check(unsafe { libc::syscall(libc::SYS_pidfd_open, child, 0) })?;
    // SAFETY: it was just created and has no other owner.
    let file = unsafe { OwnedFd::from_raw_fd(file as libc::c_int) };
    let mut event = libc::pollfd {
        fd: file.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        // One more, so that this never waits for less than the limit.
        let left = end.saturating_duration_since(Instant::now()).as_millis() + 1;
        // SAFETY: the structure is valid for the call.
        match check(unsafe { libc::poll(&raw mut event, 1, left as libc::c_int) }) {
            Ok(0) => return Ok(None),
            Ok(_) => break,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    reap(child).map(Some)
}

/// Waits without a limit.
fn reap(child: libc::pid_t) -> io::Result<libc::c_int> {
    let mut status = 0;
    loop {
        // SAFETY: the kernel only writes to the status.
        match check(unsafe { libc::waitpid(child, &raw mut status, 0) }) {
            Ok(_) => return Ok(status),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

/// Without CAP_KILL, root can only do this as the user of the child.
fn kill(identity: &Identity, child: libc::pid_t) -> Result<(), String> {
    let kill = || {
        // SAFETY: the call has no memory operand.
        let result = check(unsafe { libc::kill(child, libc::SIGKILL) });
        result.map(|_| ()).map_err(|e| e.to_string())
    };
    match identity {
        Identity::Same => kill(),
        Identity::Separate { user, .. } => with_effective(*user, kill),
    }
}

/// What the child does. Returns whether it is the only process of its user.
fn look_around(program: Program, identity: &Identity, file: &OsStr) -> Result<bool, String> {
    give_up(program, identity)?;
    if matches!(identity, Identity::Separate { .. }) {
        // SAFETY: the call has no memory operand.
        let value = check(unsafe { libc::prctl(libc::PR_GET_DUMPABLE, 0, 0, 0, 0) });
        if !matches!(value, Ok(0 | 2)) {
            return Err(format!(
                "other processes of the user of {program} could trace this one"
            ));
        }
        let failed = |e| format!("cannot count the processes of the user of {program}: {e}");
        // Nothing would be found if the limit had no effect.
        if starts_another(1).map_err(failed)? {
            return Err(format!(
                "the kernel does not limit the processes of the user of {program}"
            ));
        }
        if !starts_another(2).map_err(failed)? {
            return Ok(false);
        }
    }
    let path = CString::new(file.as_bytes()).map_err(|e| e.to_string())?;
    // All user IDs are the same now, so this is what `execve` asks for.
    // SAFETY: the path ends with a zero.
    check(unsafe { libc::access(path.as_ptr(), libc::X_OK) })
        .map(|_| true)
        .map_err(|e| format!("the user of {program} cannot run {file:?}: {e}"))
}

/// Whether another process can start if the user may have this many. With two, there is only this one.
///
/// So the kernel counts, which does not miss a process that starts another one and ends, nor a thread
/// with a user of its own. It counts by the real user, and also those that have ended while nobody has
/// waited for them.
fn starts_another(limit: libc::rlim_t) -> io::Result<bool> {
    let limit = libc::rlimit {
        rlim_cur: limit,
        rlim_max: 2,
    };
    // SAFETY: the kernel only reads the structure.
    check(unsafe { libc::setrlimit(libc::RLIMIT_NPROC, &raw const limit) })?;
    #[expect(clippy::disallowed_methods, reason = "it ends before the VMM starts")]
    // SAFETY: the new process only ends.
    let other = match check(unsafe { libc::fork() }) {
        // SAFETY: the call has no memory operand.
        Ok(0) => unsafe { libc::_exit(0) },
        Ok(other) => other as libc::pid_t,
        Err(e) if e.raw_os_error() == Some(libc::EAGAIN) => return Ok(false),
        Err(e) => return Err(e),
    };
    reap(other)?;
    Ok(true)
}
