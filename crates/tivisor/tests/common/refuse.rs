//! A host that does not know a system call.

use std::io;
use std::os::unix::process::CommandExt;
use std::process::Command;

/// Lets this system call fail, as if the kernel did not know it. If `flags` are given, only with
/// this third argument. This needs no privilege.
pub fn refuse(command: &mut Command, call: libc::c_long, flags: Option<u32>) {
    refuse_with(command, call, flags, libc::ENOSYS);
}

/// The same with another error.
pub fn refuse_with(
    command: &mut Command,
    call: libc::c_long,
    flags: Option<u32>,
    error: libc::c_int,
) {
    let instruction = |code: u32, jf, k| libc::sock_filter {
        code: code as u16,
        jt: 0,
        jf,
        k,
    };
    let load = libc::BPF_LD | libc::BPF_W | libc::BPF_ABS;
    let equal = libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K;
    let ret = libc::BPF_RET | libc::BPF_K;
    // The number of the call is at the start of `seccomp_data`, and the arguments are after 16
    // bytes.
    let mut program = vec![
        instruction(load, 0, 0),
        instruction(equal, if flags.is_some() { 3 } else { 1 }, call as u32),
    ];
    if let Some(flags) = flags {
        program.push(instruction(load, 0, 16 + 2 * 8));
        program.push(instruction(equal, 1, flags));
    }
    let error = libc::SECCOMP_RET_ERRNO | error as u32;
    program.push(instruction(ret, 0, error));
    program.push(instruction(ret, 0, libc::SECCOMP_RET_ALLOW));
    let prctl = |option, value: libc::c_ulong, pointer: *const libc::sock_fprog| {
        // SAFETY: the pointer is null or valid, and the kernel only reads.
        match unsafe { libc::prctl(option, value, pointer, 0_u64, 0_u64) } {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    };
    // SAFETY: the function only makes two system calls, which are allowed after a fork.
    unsafe {
        command.pre_exec(move || {
            let program = libc::sock_fprog {
                len: program.len() as u16,
                filter: program.as_ptr().cast_mut(),
            };
            prctl(libc::PR_SET_NO_NEW_PRIVS, 1, std::ptr::null())?;
            let filter = libc::SECCOMP_MODE_FILTER.into();
            prctl(libc::PR_SET_SECCOMP, filter, &program)
        })
    };
}
