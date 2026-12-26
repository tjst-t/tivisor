//! Looks at a file that is open.

use std::io;
use std::mem::MaybeUninit;
use std::os::fd::AsRawFd;

/// What the host knows about an open file. `File::metadata` would use a system call that can also
/// look at files that are not open, which a restricted process must not do (D-41). So can the one of
/// the C library.
pub(crate) fn status(file: &impl AsRawFd) -> io::Result<libc::stat> {
    let mut status = MaybeUninit::<libc::stat>::uninit();
    // SAFETY: the kernel only writes to `status`, which has the right size.
    if unsafe { libc::syscall(libc::SYS_fstat, file.as_raw_fd(), status.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the kernel has filled it.
    Ok(unsafe { status.assume_init() })
}

/// The numbers of the device and the inode, which are the same for every descriptor of a file. Files
/// on two devices can have one inode number.
pub(crate) fn identity(status: &libc::stat) -> (u64, u64) {
    (status.st_dev, status.st_ino)
}
