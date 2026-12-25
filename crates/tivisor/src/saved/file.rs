//! What saving and restoring do with files. Tests replace them to let operations fail.

use std::fs::File;
use std::io;
#[cfg(not(miri))]
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;

/// A file that is written.
pub(super) trait Target {
    fn len(&self) -> io::Result<u64>;
    fn set_len(&self, len: u64) -> io::Result<()>;
    fn store(&self, data: &[u8], offset: u64) -> io::Result<()>;
    /// Returns when everything is on the disk.
    fn sync(&self) -> io::Result<()>;
}

impl Target for File {
    fn len(&self) -> io::Result<u64> {
        Ok(self.metadata()?.len())
    }

    fn set_len(&self, len: u64) -> io::Result<()> {
        File::set_len(self, len)
    }

    fn store(&self, data: &[u8], offset: u64) -> io::Result<()> {
        FileExt::write_all_at(self, data, offset)
    }

    fn sync(&self) -> io::Result<()> {
        self.sync_all()
    }
}

/// What to look for in a file with holes.
#[cfg(not(miri))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Content {
    Data,
    Hole,
}

/// A file that is read, and that can have holes.
#[cfg(not(miri))]
pub(super) trait Source {
    fn len(&self) -> io::Result<u64>;

    /// Fills `data`.
    fn load(&self, data: &mut [u8], offset: u64) -> io::Result<()>;

    /// Finds the next data or the next hole. `None` if there is none until the end of the file.
    ///
    /// This changes the position of the descriptor, which nothing here uses.
    fn seek(&self, from: u64, content: Content) -> io::Result<Option<u64>>;

    /// One system call that reads to several places. It can read less than they have room for.
    ///
    /// # Safety
    ///
    /// The kernel must be allowed to write to `targets`.
    unsafe fn load_to(&self, targets: &[libc::iovec], offset: u64) -> io::Result<u64>;
}

#[cfg(not(miri))]
impl Source for File {
    fn len(&self) -> io::Result<u64> {
        Ok(self.metadata()?.len())
    }

    fn load(&self, data: &mut [u8], offset: u64) -> io::Result<()> {
        self.read_exact_at(data, offset)
    }

    fn seek(&self, from: u64, content: Content) -> io::Result<Option<u64>> {
        let what = match content {
            Content::Data => libc::SEEK_DATA,
            Content::Hole => libc::SEEK_HOLE,
        };
        // SAFETY: the call has no memory operand.
        let found = unsafe { libc::lseek(self.as_raw_fd(), from as libc::off_t, what) };
        if let Ok(found) = u64::try_from(found) {
            // A smaller result would be a mistake of the file system, and the copy would never
            // end.
            return Ok(Some(found.max(from)));
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::ENXIO) => Ok(None),
            _ => Err(error),
        }
    }

    unsafe fn load_to(&self, targets: &[libc::iovec], offset: u64) -> io::Result<u64> {
        // SAFETY: the caller guarantees that the kernel may write to `targets`.
        let count = unsafe {
            libc::preadv(
                self.as_raw_fd(),
                targets.as_ptr(),
                targets.len() as libc::c_int,
                offset as libc::off_t,
            )
        };
        u64::try_from(count).map_err(|_| io::Error::last_os_error())
    }
}
