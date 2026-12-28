//! What a process gives up for good, besides system calls and files.

use std::io;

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
