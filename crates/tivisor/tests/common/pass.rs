//! Passes an open file to a new process.

use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::Command;

/// Lets the command inherit the descriptor with this number. It must stay open until the command has
/// started. The number should be one that this process does not use.
pub fn pass(command: &mut Command, descriptor: &impl AsRawFd, number: RawFd) {
    let descriptor = descriptor.as_raw_fd();
    let duplicate = move || {
        // SAFETY: the calls have no memory operand, and are allowed after a fork.
        let result = unsafe {
            match descriptor == number {
                // `dup2` would not change the flags.
                true => libc::fcntl(descriptor, libc::F_SETFD, 0),
                false => libc::dup2(descriptor, number),
            }
        };
        match result {
            0.. => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    };
    // SAFETY: the closure only makes a system call.
    unsafe { command.pre_exec(duplicate) };
}
