//! What `tivisor run` does before everything else, so that less is left to misuse if a guest
//! takes over the process later (D-41, D-42).

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

/// How many arenas the C library uses. More of them let threads allocate at the same time, but
/// that made no difference for a VM (3.4 in docs/spec/05-isolation/02-design.md). With more than
/// one, a thread that frees memory can also open `/proc/sys/vm/overcommit_memory`.
const ARENAS: libc::c_int = 1;

/// The descriptor that this path means, if it is one of this process. Shells give such paths for
/// `<(command)`.
fn descriptor_of(path: &Path) -> Option<RawFd> {
    let path = path.as_os_str().as_bytes();
    let directories: [&[u8]; 2] = [b"/dev/fd/", b"/proc/self/fd/"];
    let number = directories.iter().find_map(|d| path.strip_prefix(*d))?;
    str::from_utf8(number).ok()?.parse().ok()
}

/// Closes everything that whoever has started this process has left open, except for the standard
/// streams. This process does not need it, and it could be anything.
///
/// Returns the descriptors that `paths` mean. They have to stay open until the paths were opened.
///
/// This must be called before the process opens anything or starts a thread.
pub fn close_inherited<'a>(paths: impl Iterator<Item = &'a Path>) -> io::Result<Vec<OwnedFd>> {
    let mut needed: Vec<_> = paths
        .filter_map(descriptor_of)
        .filter(|&number| number > libc::STDERR_FILENO)
        // SAFETY: the call has no memory operand.
        .filter(|&number| unsafe { libc::fcntl(number, libc::F_GETFD) } >= 0)
        .collect();
    needed.sort_unstable();
    needed.dedup();
    // SAFETY: they are open, each number is here once, and nothing else in this process knows
    // them.
    let kept = needed.iter().map(|&n| unsafe { OwnedFd::from_raw_fd(n) });
    let kept: Vec<_> = kept.collect();
    let mut first = libc::STDERR_FILENO as u32 + 1;
    for number in &kept {
        let number = number.as_raw_fd() as u32;
        if first < number {
            close_range(first, number - 1)?;
        }
        first = number + 1;
    }
    close_range(first, u32::MAX)?;
    Ok(kept)
}

fn close_range(first: u32, last: u32) -> io::Result<()> {
    // SAFETY: the call has no memory operand. The caller has promised that nothing in this
    // process uses these descriptors.
    match unsafe { libc::syscall(libc::SYS_close_range, first, last, 0) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// Lets the C library use a fixed number of arenas. Otherwise it calculates one from the number of
/// CPUs, for which a thread opens a file while the VM runs.
///
/// If the user has chosen a number, that one is used.
pub fn limit_arenas() {
    let variable = |name| std::env::var(name).unwrap_or_default();
    if !has_arena_limit(&variable("MALLOC_ARENA_MAX"), &variable("GLIBC_TUNABLES")) {
        // It only fails if there is no such setting.
        // SAFETY: the function changes nothing but settings of the allocator, under its lock.
        unsafe { libc::mallopt(libc::M_ARENA_MAX, ARENAS) };
    }
}

/// Whether one of the variables of the C library sets the number of arenas. Zero stands for the
/// calculated one.
fn has_arena_limit(arena_max: &str, tunables: &str) -> bool {
    let is_limit = |value: &str| {
        let number = match value.strip_prefix("0x") {
            Some(digits) => u64::from_str_radix(digits, 16),
            None => value.parse(),
        };
        number.is_ok_and(|number| number > 0)
    };
    let mut tunables = tunables.split(':');
    is_limit(arena_max)
        || tunables.any(|t| {
            t.strip_prefix("glibc.malloc.arena_max=")
                .is_some_and(is_limit)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_paths_of_descriptors_mean_one() {
        for (path, expected) in [
            ("/dev/fd/63", Some(63)),
            ("/proc/self/fd/3", Some(3)),
            ("/dev/fd/", None),
            ("/dev/fd/3/file", None),
            ("/dev/fd/99999999999", None),
            ("dev/fd/3", None),
            ("/dev/sda3", None),
        ] {
            assert_eq!(descriptor_of(path.as_ref()), expected, "{path}");
        }
    }

    #[test]
    fn a_limit_of_the_user_is_kept() {
        for (arena_max, tunables, expected) in [
            ("", "", false),
            ("0", "", false),
            ("x", "", false),
            ("2", "", true),
            ("", "glibc.malloc.arena_max=1", true),
            ("", "glibc.malloc.check=1:glibc.malloc.arena_max=0x10", true),
            ("", "glibc.malloc.arena_max=0", false),
            ("", "glibc.malloc.arena_test=4", false),
        ] {
            let result = has_arena_limit(arena_max, tunables);
            assert_eq!(result, expected, "{arena_max:?} {tunables:?}");
        }
    }
}
