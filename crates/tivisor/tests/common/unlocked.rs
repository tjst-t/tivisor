//! The locks of disks (`F_OFD_SETLK`).

use std::fs::File;
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};
use std::{io, mem, thread};

/// Whether this open file can have the lock now. If so, it has it afterwards.
pub fn can_lock(file: &File, kind: i32) -> bool {
    // SAFETY: all bytes of this structure can be zero. It then covers the whole file.
    let mut lock: libc::flock = unsafe { mem::zeroed() };
    lock.l_type = kind as libc::c_short;
    // SAFETY: the kernel only reads the structure.
    let result = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_OFD_SETLK, &raw const lock) };
    let error = io::Error::last_os_error();
    assert!(
        result == 0 || error.raw_os_error() == Some(libc::EAGAIN),
        "{error}"
    );
    result == 0
}

/// Waits until nobody has the lock. Another test that starts a program at the same moment has copies of
/// all descriptors for a short time, so a lock can stay a bit longer than its owner.
#[track_caller]
pub fn wait_until_unlocked(file: &File) {
    let start = Instant::now();
    while !can_lock(file, libc::F_WRLCK) {
        assert!(start.elapsed() < Duration::from_secs(20), "it stays locked");
        thread::sleep(Duration::from_millis(5));
    }
    assert!(can_lock(file, libc::F_UNLCK));
}
