//! What the VMM has after `execve` (3.3).
//!
//! Every privilege is read again after it was given up. If one is wrong, the VMM does not start.

use std::ffi::{CString, OsStr};
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;

use tivisor_common::process::{close_other_descriptors, drop_capabilities};
use tivisor_common::seccomp::no_new_privileges;

use crate::users::Vmm;
use crate::{check, tell, warn};

/// New files are only for their owner.
pub(crate) const UMASK: libc::mode_t = 0o077;

/// The first step. Every child gets these too.
pub(crate) fn prepare_process() -> Result<(), String> {
    close_other_descriptors(&[]).map_err(|e| format!("cannot close other files: {e}"))?;
    // With some of them, the privileges of root stay after a change of the user.
    // SAFETY: the call has no memory operand.
    let bits = check(unsafe { libc::prctl(libc::PR_GET_SECUREBITS, 0, 0, 0, 0) });
    if bits.map_err(|e| format!("cannot read the securebits: {e}"))? != 0 {
        return Err(
            "the securebits of this process must not be set. For systemd, that is \
                    SecureBits="
                .into(),
        );
    }
    // SAFETY: the call has no memory operand, and always succeeds.
    unsafe { libc::umask(UMASK) };
    let none = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: the kernel only reads the structure.
    check(unsafe { libc::setrlimit(libc::RLIMIT_CORE, &raw const none) })
        .map(|_| ())
        .map_err(|e| format!("cannot forbid files with the memory of the VMM: {e}"))?;
    let path = "/proc/self/oom_score_adj";
    let score = std::fs::read_to_string(path).map_err(|e| format!("cannot read {path}: {e}"))?;
    if score.starts_with('-') {
        warn(format_args!(
            "{path} is {}, also for the VMM. If the host has no memory left, the kernel ends other \
             programs first",
            score.trim_end()
        ));
    }
    Ok(())
}

/// Moves this process into a network namespace without interfaces.
pub(crate) fn leave_network() -> Result<(), String> {
    // SAFETY: the call has no memory operand.
    check(unsafe { libc::unshare(libc::CLONE_NEWNET) })
        .map(|_| ())
        .map_err(|e| {
            format!(
                "cannot create a network namespace: {e}. It needs CAP_SYS_ADMIN. With \
                 --share-network, the VMM stays in that of the host"
            )
        })
}

/// Lets a file stay open after `execve`.
pub(crate) fn keep_open(file: &OwnedFd) -> Result<(), String> {
    // SAFETY: the call has no memory operand.
    check(unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFD, 0) })
        .map(|_| ())
        .map_err(|e| format!("cannot pass a descriptor to the VMM: {e}"))
}

/// Gives up everything that the VMM does not need, for good. The error is a message for the user, and
/// this process must not start the VMM then.
pub(crate) fn become_vmm(vmm: &Vmm) -> Result<(), String> {
    change(vmm).map_err(|e| format!("cannot become the user of the VMM: {e}"))?;
    verify(vmm)
}

fn change(vmm: &Vmm) -> io::Result<()> {
    if let Vmm::Separate { user, groups } = vmm {
        // The user is the last one, because the others need the privileges of root.
        // SAFETY: the list is valid for the call and has this length.
        check(unsafe { libc::setgroups(groups.len(), groups.as_ptr()) })?;
        // SAFETY: the call has no memory operand.
        check(unsafe { libc::setresgid(user.gid, user.gid, user.gid) })?;
        // SAFETY: as above.
        check(unsafe { libc::setresuid(user.uid, user.uid, user.uid) })?;
    }
    // The kernel has already done most of this, but not for the inheritable ones, nor without a change
    // of the user.
    drop_capabilities()?;
    no_new_privileges()?;
    leave_keyring()
}

/// Whoever has a session keyring can read the keys in it, whatever the user is, and it stays after
/// `execve`. So this process gets a new one, which is empty.
fn leave_keyring() -> io::Result<()> {
    let session = libc::KEY_SPEC_SESSION_KEYRING;
    // SAFETY: a null pointer means a keyring without a name.
    let new =
        check(unsafe { libc::syscall(libc::SYS_keyctl, libc::KEYCTL_JOIN_SESSION_KEYRING, 0) });
    let new = match new {
        Ok(new) => new,
        Err(e) => {
            // The kernel has no keys, or a filter of the container forbids this. Then it also has to
            // forbid to read them, and the VMM keeps the filter.
            // SAFETY: the kernel writes nothing without a buffer.
            let read =
                check(unsafe { libc::syscall(libc::SYS_keyctl, libc::KEYCTL_READ, session, 0, 0) });
            let is_impossible =
                |e: &io::Error| matches!(e.raw_os_error(), Some(libc::ENOSYS | libc::EPERM));
            return match read {
                Err(read) if is_impossible(&e) && is_impossible(&read) => Ok(()),
                _ => Err(keyring(e)),
            };
        }
    };
    // SAFETY: the call has no memory operand.
    let own =
        check(unsafe { libc::syscall(libc::SYS_keyctl, libc::KEYCTL_GET_KEYRING_ID, session, 0) });
    match own.map_err(keyring)? == new && new > 0 {
        true => Ok(()),
        false => Err(io::Error::other("the session keyring did not change")),
    }
}

fn keyring(e: io::Error) -> io::Error {
    io::Error::new(e.kind(), format!("cannot use a new session keyring: {e}"))
}

fn verify(vmm: &Vmm) -> Result<(), String> {
    let failed = |e: io::Error| format!("cannot read the own privileges: {e}");
    let wrong = |what: &str| Err(format!("{what} of this process did not change as expected"));
    if let Vmm::Separate { user, groups } = vmm {
        let mut ids = [u32::MAX; 3];
        let [real, effective, saved] = &mut ids;
        // SAFETY: the kernel writes one number to each of them.
        check(unsafe { libc::getresuid(real, effective, saved) }).map_err(failed)?;
        if ids != [user.uid; 3] {
            return wrong("the user");
        }
        let [real, effective, saved] = &mut ids;
        // SAFETY: as above.
        check(unsafe { libc::getresgid(real, effective, saved) }).map_err(failed)?;
        if ids != [user.gid; 3] {
            return wrong("the group");
        }
        // One more than expected. A longer list is an error.
        let mut found = vec![u32::MAX; groups.len() + 1];
        // SAFETY: the kernel writes at most this many numbers.
        let count =
            check(unsafe { libc::getgroups(found.len() as libc::c_int, found.as_mut_ptr()) })
                .map_err(failed)?;
        if found[..count as usize] != groups[..] {
            return wrong("the list of other groups");
        }
    }
    if !has_no_capabilities().map_err(failed)? {
        return wrong("the capabilities");
    }
    // SAFETY: the call has no memory operand.
    let is_set = check(unsafe { libc::prctl(libc::PR_GET_NO_NEW_PRIVS, 0, 0, 0, 0) });
    match is_set.map_err(failed)? {
        1 => Ok(()),
        _ => wrong("the ban of new privileges"),
    }
}

/// Looks at the effective, permitted, inheritable and ambient ones.
fn has_no_capabilities() -> io::Result<bool> {
    /// `_LINUX_CAPABILITY_VERSION_3` in `linux/capability.h`, and the calling thread.
    const HEADER: [u32; 2] = [0x2008_0522, 0];
    let mut sets = [u32::MAX; 6];
    // SAFETY: both structures have these sizes, and the kernel only writes to the second one.
    check(unsafe { libc::syscall(libc::SYS_capget, &HEADER, &mut sets) })?;
    let is_set = libc::PR_CAP_AMBIENT_IS_SET;
    let mut number: libc::c_ulong = 0;
    loop {
        // SAFETY: the call has no memory operand.
        let result = check(unsafe { libc::prctl(libc::PR_CAP_AMBIENT, is_set, number, 0, 0) });
        match result {
            Ok(0) => number += 1,
            Ok(_) => return Ok(false),
            // The one after the last capability of this kernel.
            Err(e) if e.raw_os_error() == Some(libc::EINVAL) && number > 0 => break,
            Err(e) => return Err(e),
        }
    }
    Ok(sets == [0; 6])
}

/// Lets a child become the VMM as far as possible, and look for the program. Whatever fails there would
/// also fail later, when this process cannot remove the socket any more.
///
/// This only makes messages come earlier. Everything can still fail later, and nothing depends on it.
/// The child changes its privileges for good and then ends, so this process never has a mixture.
pub(crate) fn try_in_child(vmm: &Vmm, program: &OsStr) -> Result<(), String> {
    // If whoever has started this process ignores this signal, nobody could wait for a child.
    let old = handle_ends(libc::SIG_DFL)?;
    let result = run_child(vmm, program);
    handle_ends(old)?;
    result
}

/// Sets what SIGCHLD does, and returns what it did.
fn handle_ends(handler: libc::sighandler_t) -> Result<libc::sighandler_t, String> {
    // SAFETY: all bytes of this structure can be zero. After `execve`, only the default and "ignore" are
    // possible, and this program has no other handler.
    let (mut new, mut old): (libc::sigaction, libc::sigaction) = unsafe { std::mem::zeroed() };
    new.sa_sigaction = handler;
    // SAFETY: both structures are valid for the call.
    check(unsafe { libc::sigaction(libc::SIGCHLD, &raw const new, &raw mut old) })
        .map_err(|e| format!("cannot change what SIGCHLD does: {e}"))?;
    Ok(old.sa_sigaction)
}

fn run_child(vmm: &Vmm, program: &OsStr) -> Result<(), String> {
    #[expect(clippy::disallowed_methods, reason = "it ends before the VMM starts")]
    // SAFETY: this process has one thread, so the child can do everything.
    let child = check(unsafe { libc::fork() }).map_err(|e| format!("cannot start a child: {e}"))?;
    if child == 0 {
        let result = catch_unwind(AssertUnwindSafe(|| try_program(vmm, program)));
        let code = match result {
            Ok(Ok(())) => 0,
            Ok(Err(e)) => {
                tell("error: ", e);
                1
            }
            Err(_) => 3,
        };
        // SAFETY: the call has no memory operand. Nothing of the parent is dropped here.
        unsafe { libc::_exit(code) };
    }
    let mut status = 0;
    loop {
        // SAFETY: the kernel only writes to the status.
        match check(unsafe { libc::waitpid(child as libc::pid_t, &raw mut status, 0) }) {
            Ok(_) => break,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => {
                warn(format_args!("the process {child} may still exist"));
                return Err(format!("cannot wait for a child: {e}"));
            }
        }
    }
    match libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0 {
        true => Ok(()),
        false => Err("a test as the user of the VMM has failed, so the VMM was not started".into()),
    }
}

fn try_program(vmm: &Vmm, program: &OsStr) -> Result<(), String> {
    become_vmm(vmm)?;
    let path = CString::new(program.as_bytes()).map_err(|e| e.to_string())?;
    // All user IDs are the same now, so this is what `execve` asks for.
    // SAFETY: the path ends with a zero.
    check(unsafe { libc::access(path.as_ptr(), libc::X_OK) })
        .map(|_| ())
        .map_err(|e| format!("the user of the VMM cannot run {program:?}: {e}"))
}
