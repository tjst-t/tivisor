//! Opens and locks the files of disks for `tivisor run`.
//!
//! That this process opens them itself is only for the time until there is a management API.
//! The VMM will then receive open descriptors, with the lock on them.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
use std::path::PathBuf;

use tivisor::virtio::{Disk, DiskError, DiskOptions, WriteErrors};

use crate::preparation::{ArgumentFile, FoundFile};

/// A disk on the command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskArgument {
    pub path: PathBuf,
    pub kind: DiskKind,
}

/// What the guest can do with a disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiskKind {
    /// The space that the file uses never shrinks.
    Writable,
    /// The guest can also give back space.
    WithDiscard,
    ReadOnly,
}

impl DiskKind {
    /// The argument that chooses it.
    pub const fn argument(self) -> &'static str {
        match self {
            Self::Writable => "--disk",
            Self::WithDiscard => "--disk-with-discard",
            Self::ReadOnly => "--read-only-disk",
        }
    }
}

impl DiskArgument {
    pub fn is_read_only(&self) -> bool {
        self.kind == DiskKind::ReadOnly
    }

    /// Finds the file for [`Self::open`]. The error is a message for the user.
    pub fn find(&self) -> Result<ArgumentFile, String> {
        ArgumentFile::find(&self.path).map_err(|e| self.failed(&e))
    }

    fn failed(&self, error: &dyn std::fmt::Display) -> String {
        // The name can contain anything, so it is printed with quotes and without control
        // characters.
        format!("cannot use the disk {:?}: {error}", self.path)
    }

    /// Opens the disk. The error is a message for the user.
    pub fn open(&self, file: &ArgumentFile, write_errors: WriteErrors) -> Result<Disk, String> {
        let failed = |e: &dyn std::fmt::Display| self.failed(e);
        let file = open(file, self.is_read_only()).map_err(|e| match e.raw_os_error() {
            Some(libc::EINVAL) => failed(&format!(
                "{e}\nhint: the file system must support direct I/O (O_DIRECT)"
            )),
            Some(libc::EBUSY) => failed(&format!(
                "{e}\nhint: the host uses this block device, or another VM, or it is given twice"
            )),
            _ => failed(&e),
        })?;
        lock(&file, self.is_read_only()).map_err(|e| match e.raw_os_error() {
            Some(libc::EAGAIN | libc::EACCES) => failed(&if self.is_read_only() {
                "somebody else can write to it, probably another VM, or it is given twice"
            } else {
                "somebody else uses it, probably another VM, or it is given twice"
            }),
            _ => failed(&format!("cannot lock it: {e}")),
        })?;
        let options = DiskOptions {
            read_only: self.is_read_only(),
            discard: self.kind == DiskKind::WithDiscard,
            write_errors,
            ..DiskOptions::default()
        };
        Disk::new(file.into(), options).map_err(|e| match e {
            DiskError::Alignment { .. } => failed(&format!(
                "{e}\nhint: this command always uses blocks of 512 bytes, so the file has to be \
                 on a file system or device that allows them"
            )),
            _ => failed(&e),
        })
    }
}

fn open(file: &ArgumentFile, read_only: bool) -> io::Result<File> {
    open_found(&file.find_again()?, read_only)
}

fn open_found(file: &FoundFile, read_only: bool) -> io::Result<File> {
    let kind = file.metadata().file_type();
    let mut flags = libc::O_DIRECT;
    if kind.is_block_device() {
        // The lock below is not known to file systems that are mounted. This is.
        flags |= libc::O_EXCL;
    } else if !kind.is_file() {
        // Opening some others has an effect, or waits.
        return Err(io::Error::other(DiskError::NotADisk));
    }
    let mut options = OpenOptions::new();
    options.read(true).write(!read_only).custom_flags(flags);
    file.open(&options)
}

/// Locks the file for as long as it is open, also by I/O that is still in flight. Only
/// programs that ask for such a lock too notice it (S-J6).
fn lock(file: &File, read_only: bool) -> io::Result<()> {
    // SAFETY: all bytes of this structure can be zero. It then covers the whole file.
    let mut lock: libc::flock = unsafe { std::mem::zeroed() };
    lock.l_type = if read_only {
        libc::F_RDLCK
    } else {
        libc::F_WRLCK
    } as libc::c_short;
    // SAFETY: the kernel only reads the structure.
    let result = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_OFD_SETLK, &lock) };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::ffi::CString;
    use std::fs;
    use std::os::unix::ffi::OsStrExt;

    use super::*;

    /// A new file can have the number of a removed one. So a pipe can be in the place of the file
    /// that the path meant at the start. Opening it can wait forever.
    #[test]
    fn a_pipe_that_is_found_again_is_not_opened() {
        let name = format!("tivisor-replaced-{}", std::process::id());
        let path = std::env::current_exe().unwrap().with_file_name(name);
        let name = CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: the name is a valid string.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let found = ArgumentFile::find(&path).and_then(|file| file.find_again());
        fs::remove_file(&path).unwrap();
        // For writing too, so that a wrong attempt would succeed and not wait.
        let error = open_found(&found.unwrap(), false).unwrap_err();
        assert_eq!(error.to_string(), DiskError::NotADisk.to_string());
    }
}
