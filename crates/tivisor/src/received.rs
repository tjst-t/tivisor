//! Descriptors that somebody else has opened, for the devices of a VM (5.3 in
//! `docs/spec/05-isolation/02-design.md`).
//!
//! Nothing here opens a path. The checks find mistakes of whoever has opened the files. They are no
//! protection from somebody who wants to do harm: the same person starts the VM.

use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};

/// Compares two open files, in `linux/kcmp.h`.
pub(crate) const KCMP_FILE: libc::c_int = 0;

/// Why a descriptor with `O_PATH` cannot be used.
pub const ONLY_A_NAME: &str =
    "this descriptor only names a file (O_PATH), and gives no access to it";

/// Reads the number of a descriptor that is not a standard stream.
pub fn parse_number(text: &[u8]) -> Option<RawFd> {
    // `parse` alone would accept a plus sign.
    let digits = str::from_utf8(text).ok()?;
    let digits = Some(digits).filter(|text| text.bytes().all(|b| b.is_ascii_digit()))?;
    let number = digits.parse().ok()?;
    (number > libc::STDERR_FILENO).then_some(number)
}

/// Another descriptor for the same open file as the one with this number, which must be among the
/// `inherited` ones.
pub fn duplicate(inherited: &[OwnedFd], number: RawFd) -> io::Result<OwnedFd> {
    let mut inherited = inherited.iter();
    match inherited.find(|descriptor| descriptor.as_raw_fd() == number) {
        Some(descriptor) => descriptor.try_clone(),
        None => Err(io::Error::other("this descriptor is not open")),
    }
}

/// The flags of the open file (`F_GETFL`).
pub fn flags(file: BorrowedFd<'_>) -> io::Result<libc::c_int> {
    // SAFETY: the call has no memory operand.
    let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(flags)
}

/// Sets this flag of the open file, if it is not among its `flags`. Every other descriptor of the
/// same open file has it then too, also those of other processes.
pub(crate) fn add_flag(
    file: BorrowedFd<'_>,
    flags: libc::c_int,
    flag: libc::c_int,
) -> io::Result<()> {
    if flags & flag == flag {
        return Ok(());
    }
    // SAFETY: the call has no memory operand.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFL, flags | flag) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// A signal for each change of the file. A thread with a list of system calls can only change the flags
/// of a file without this one.
pub(crate) const SIGNALS: libc::c_int = libc::O_ASYNC;

/// Whether both are the same open file: one is a duplicate of the other. The host can refuse to tell
/// that, for example in a container.
pub(crate) fn are_same_open_file(one: impl AsFd, other: impl AsFd) -> io::Result<bool> {
    let process = std::process::id();
    let (one, other) = (one.as_fd().as_raw_fd(), other.as_fd().as_raw_fd());
    // SAFETY: the call has no memory operand.
    match unsafe { libc::syscall(libc::SYS_kcmp, process, process, KCMP_FILE, one, other) } {
        0 => Ok(true),
        1.. => Ok(false),
        _ => Err(io::Error::last_os_error()),
    }
}

#[cfg(test)]
mod tests {
    use std::fs::File;

    use super::*;

    #[test]
    fn only_numbers_after_the_standard_streams_are_accepted() {
        for (text, expected) in [
            ("3", Some(3)),
            ("007", Some(7)),
            ("2147483647", Some(i32::MAX)),
            ("2147483648", None),
            ("0", None),
            ("2", None),
            ("+3", None),
            ("-3", None),
            (" 3", None),
            ("3,", None),
            ("", None),
        ] {
            assert_eq!(parse_number(text.as_bytes()), expected, "{text:?}");
        }
        assert_eq!(parse_number(b"\xff"), None);
    }

    #[test]
    fn only_duplicates_are_the_same_open_file() {
        let open = || File::open("/dev/null").unwrap();
        let (one, other) = (open(), open());
        let duplicate = one.try_clone().unwrap();
        assert!(are_same_open_file(&one, &duplicate).unwrap());
        assert!(are_same_open_file(&one, &one).unwrap());
        assert!(!are_same_open_file(&one, &other).unwrap());
    }

    #[test]
    fn a_flag_is_added_to_the_open_file_and_the_others_stay() {
        let file = File::options().append(true).open("/dev/null").unwrap();
        let duplicate = file.try_clone().unwrap();
        let old = flags(file.as_fd()).unwrap();
        assert_eq!(old & libc::O_NONBLOCK, 0);
        for flags_before in [old, old | libc::O_NONBLOCK] {
            add_flag(file.as_fd(), flags_before, libc::O_NONBLOCK).unwrap();
            assert_eq!(flags(duplicate.as_fd()).unwrap(), old | libc::O_NONBLOCK);
        }
    }

    #[test]
    fn only_inherited_descriptors_are_duplicated() {
        let inherited: OwnedFd = File::open("/dev/null").unwrap().into();
        let number = inherited.as_raw_fd();
        let inherited = [inherited];
        let copy = duplicate(&inherited, number).unwrap();
        assert!(are_same_open_file(&copy, &inherited[0]).unwrap());
        // It is open, but this process has not inherited it.
        let error = duplicate(&inherited, copy.as_raw_fd()).unwrap_err();
        assert_eq!(error.to_string(), "this descriptor is not open");
    }
}
