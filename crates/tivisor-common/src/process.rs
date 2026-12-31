//! What a process gives up for good, besides system calls and files.

use std::io;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};

use crate::check;

fn failed(what: &'static str) -> impl FnOnce(io::Error) -> io::Error {
    move |e| io::Error::new(e.kind(), format!("cannot {what}: {e}"))
}

/// Gives up the privileges of root, for this thread and those that it creates. What root owns
/// stays accessible.
pub fn drop_capabilities() -> io::Result<()> {
    /// `_LINUX_CAPABILITY_VERSION_3` in `linux/capability.h`, and the calling thread.
    const HEADER: [u32; 2] = [0x2008_0522, 0];
    /// Two times the effective, the permitted and the inheritable ones.
    const NONE: [u32; 6] = [0; 6];
    // SAFETY: the kernel only reads the two structures, which have these sizes.
    check(unsafe { libc::syscall(libc::SYS_capset, &HEADER, &NONE) })
        .map_err(failed("give up the capabilities"))
}

/// Keeps other processes of the same user from reading the memory of this one, and from using its files
/// through `/proc`. The kernel does not write the memory to a file either.
///
/// Only root, or a process with `CAP_SYS_PTRACE`, can still do that. It counts from this call until the
/// next `exec`. What another process has opened before stays open.
pub fn protect_memory() -> io::Result<()> {
    let [off, unused]: [libc::c_ulong; 2] = [0; 2];
    // SAFETY: the call has no memory operand.
    let result = unsafe { libc::prctl(libc::PR_SET_DUMPABLE, off, unused, unused, unused) };
    check(result.into()).map_err(failed("protect the memory of the process"))
}

/// Closes everything except for the standard streams and `kept`. The process does not need what
/// whoever has started it has left open, and that could be anything.
///
/// This must be called before the process opens anything else or starts a thread.
pub fn close_other_descriptors(kept: &[OwnedFd]) -> io::Result<()> {
    let kept: Vec<_> = kept.iter().map(AsRawFd::as_raw_fd).collect();
    close_descriptors_except(&kept)
}

/// As [`close_other_descriptors`], for a child that was created without `exec`. It has copies of all
/// descriptors of its parent, and of the values that own them. So it must never drop one of those, and
/// ends with `_exit`.
pub fn close_descriptors_except(kept: &[RawFd]) -> io::Result<()> {
    let mut kept: Vec<_> = kept.iter().map(|file| *file as u32).collect();
    kept.sort_unstable();
    let mut first = libc::STDERR_FILENO as u32 + 1;
    for number in kept {
        if first < number {
            close_range(first, number - 1)?;
        }
        first = first.max(number + 1);
    }
    close_range(first, u32::MAX)
}

fn close_range(first: u32, last: u32) -> io::Result<()> {
    // SAFETY: the call has no memory operand. The caller has promised that nothing in this
    // process uses these descriptors.
    check(unsafe { libc::syscall(libc::SYS_close_range, first, last, 0) })
}
