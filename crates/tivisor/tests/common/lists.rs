//! Compares the system calls that a thread may make with `lists.txt`.
//!
//! The crate `tivisor-common` has a part of every list, and other programs use it too. So a change
//! for one of them could give the VMM a call that it does not need. These tests then fail.

use tivisor::seccomp::{Allowed, Argument};

/// The section `common` is in all others too, which do not repeat it.
const KNOWN: &str = include_str!("lists.txt");

macro_rules! names {
    ($($name:ident)+) => { [$((libc::$name, stringify!($name))),+] };
}

fn name(call: libc::c_long) -> String {
    let names = names!(
        SYS_accept4 SYS_brk SYS_clock_gettime SYS_clock_nanosleep SYS_clone SYS_clone3 SYS_close
        SYS_epoll_create1 SYS_epoll_ctl SYS_epoll_wait SYS_eventfd2 SYS_exit SYS_exit_group
        SYS_fallocate SYS_fcntl SYS_fdatasync SYS_flock SYS_fstat SYS_fsync SYS_ftruncate SYS_futex
        SYS_getcwd SYS_getpid SYS_getrandom SYS_getsockopt SYS_gettid SYS_ioctl SYS_kcmp SYS_lseek SYS_lstat
        SYS_madvise SYS_memfd_create SYS_mmap SYS_mprotect SYS_mremap SYS_munmap SYS_openat
        SYS_pause SYS_poll SYS_prctl SYS_pread64 SYS_preadv SYS_preadv2 SYS_pwrite64 SYS_pwritev2
        SYS_read SYS_readlink SYS_readv SYS_recvmsg SYS_renameat SYS_restart_syscall SYS_rseq
        SYS_rt_sigaction SYS_rt_sigprocmask SYS_rt_sigreturn SYS_rt_sigtimedwait
        SYS_sched_getaffinity SYS_sched_yield SYS_seccomp SYS_sendto SYS_set_robust_list
        SYS_setsockopt SYS_shutdown SYS_sigaltstack SYS_statx SYS_tgkill SYS_unlink SYS_unlinkat SYS_write SYS_writev
    );
    let known = names.iter().find(|(number, _)| *number == call);
    known.map_or_else(|| call.to_string(), |(_, name)| name[4..].into())
}

/// One line for each rule. `files` has names for descriptors, whose numbers are not always the same.
fn describe(list: &Allowed, files: &[(i32, &str)]) -> Vec<String> {
    let describe = |(call, conditions, action): (_, &[Argument], _)| {
        let condition = |condition: &Argument| match *condition {
            Argument::Is(0, value) if call == libc::SYS_tgkill && value == std::process::id() => {
                "Is(0, THIS PROCESS)".into()
            }
            Argument::Is(index @ (0 | 1), value)
                if call == libc::SYS_kcmp && value == std::process::id() =>
            {
                format!("Is({index}, THIS PROCESS)")
            }
            Argument::Is(index, value) => {
                let named = files.iter().find(|(file, _)| *file as u32 == value);
                // Other numbers can have the same value. Descriptors come first, except for the
                // new directory of `renameat`.
                match named.filter(|_| index == 0 || call == libc::SYS_renameat) {
                    Some((_, name)) => format!("Is({index}, {name})"),
                    None => format!("Is({index}, {value:#x})"),
                }
            }
            Argument::LongIs(index, value) => format!("LongIs({index}, {value:#x})"),
            Argument::LongWithout(index, bits) => format!("LongWithout({index}, {bits:#x})"),
            Argument::HasOneOf(index, bits) => format!("HasOneOf({index}, {bits:#x})"),
        };
        let conditions: Vec<String> = conditions.iter().map(condition).collect();
        let action = match action {
            libc::SECCOMP_RET_ALLOW => String::new(),
            action => format!(" -> {action:#x}"),
        };
        format!("{}({}){action}", name(call), conditions.join(", "))
    };
    list.rules().map(describe).collect()
}

/// Whether `lists.txt` has a list with this name.
#[allow(dead_code, reason = "only the library uses it")]
pub fn has(title: &str) -> bool {
    KNOWN.lines().any(|line| line == format!("[{title}]"))
}

/// Fails if this is not the list with this name in `lists.txt`.
///
/// Whoever changes a list has to change the file. Its difference then shows what the thread can do
/// in addition.
pub fn check(title: &str, list: &Allowed, files: &[(i32, &str)]) {
    let mut found = describe(list, files);
    if title != "common" {
        for rule in describe(&Allowed::common(), &[]) {
            let position = found.iter().position(|other| *other == rule);
            found.remove(position.expect("every list has the common calls"));
        }
        // Then this one is not complete either.
        check("common", &Allowed::common(), &[]);
    }
    let header = format!("[{title}]");
    let mut lines = KNOWN.lines().skip_while(|line| *line != header);
    let known = lines.next().is_some();
    let expected: Vec<_> = lines.take_while(|line| !line.is_empty()).collect();
    assert!(
        known && found == expected,
        "tests/common/lists.txt has another list for this. It would be:\n{header}\n{}\n",
        found.join("\n")
    );
}
