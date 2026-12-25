//! The record in a file, for a VM that only ever runs on one host.

use std::ffi::CStr;
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use super::record::MAX_LEN;
use super::{Record, RecordStore, ReplaceError, Revision, StoreError};

/// The record.
const RECORD: &CStr = c"record";
/// The next record, while it is written.
const NEW_RECORD: &CStr = c"record.new";
/// Locked while the VM runs.
const LOCK: &CStr = c"lock";

/// The record of one VM in a directory of its own, on a local file system.
///
/// It prevents that a VM runs twice on this host. It knows nothing about other hosts, and nothing
/// can notice if the whole host was set back to an earlier state (D-20).
#[derive(Debug)]
pub struct FileStore {
    directory: Directory,
}

impl FileStore {
    /// Uses a directory that exists.
    ///
    /// Only the owner should have access to it. After creating it, the caller also has to wait
    /// until its name is on the disk.
    pub fn open(directory: &Path) -> io::Result<Self> {
        let directory = Directory::open(directory)?;
        Ok(Self { directory })
    }

    /// Fails if a process of this host runs the VM.
    pub fn lock(&self) -> Result<RunLock, LockError> {
        RunLock::take_in(&self.directory)
    }
}

impl RecordStore for FileStore {
    fn read(&self) -> Result<Option<Record>, StoreError> {
        read(&self.directory)
    }

    fn replace(&self, expected: Option<Revision>, record: &Record) -> Result<(), ReplaceError> {
        replace(&self.directory, expected, record)
    }
}

/// Shows that no other process of this host runs the VM. The kernel removes the lock when this
/// is dropped, and also when the process ends in any way.
///
/// It is not a replacement for the record (S-R3): it says nothing about other hosts. The record
/// alone cannot tell a VM that runs from one that ended without being stopped, and this can.
#[derive(Debug)]
pub struct RunLock {
    pub(super) file: File,
}

impl RunLock {
    /// Takes the lock in the directory of a VM, for a record that is somewhere else.
    pub fn take(directory: &Path) -> Result<Self, LockError> {
        Self::take_in(&Directory::open(directory)?)
    }

    fn take_in(directory: &Directory) -> Result<Self, LockError> {
        // Nobody ever removes this file. Two processes could then lock different files.
        let file = directory.open_file(LOCK, libc::O_RDWR | libc::O_CREAT)?;
        if !file.metadata()?.is_file() {
            return Err(not_a_file().into());
        }
        // Children do not keep it: the descriptor is closed when they start their program.
        set_lock(&file, libc::F_WRLCK).map_err(|e| match e.raw_os_error() {
            Some(libc::EAGAIN | libc::EACCES) => LockError::Running,
            _ => LockError::Io(e),
        })?;
        Ok(Self { file })
    }
}

impl Drop for RunLock {
    fn drop(&mut self) {
        // Closing is not enough while a child has not started its program yet.
        let _ = set_lock(&self.file, libc::F_UNLCK);
    }
}

/// Why the lock could not be taken.
#[derive(Debug)]
pub enum LockError {
    /// Another process has it, so the VM is running.
    Running,
    /// It cannot be known whether the VM is running.
    Io(io::Error),
}

impl fmt::Display for LockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Running => write!(f, "the VM is already running on this host"),
            Self::Io(e) => write!(f, "cannot lock the VM: {e}"),
        }
    }
}

impl std::error::Error for LockError {}

impl From<io::Error> for LockError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

/// What reading and replacing do with files. Tests replace them to let operations fail.
pub(super) trait Files {
    type File;
    /// Nobody else replaces the record until this is dropped.
    type Exclusive;

    fn exclusive(&self) -> io::Result<Self::Exclusive>;
    /// Reads the record, but not much more than a record can have.
    fn load(&self) -> io::Result<Option<Vec<u8>>>;
    /// Creates an empty file for the next record. An earlier one is removed.
    fn create(&self) -> io::Result<Self::File>;
    fn write(&self, file: &Self::File, data: &[u8]) -> io::Result<()>;
    /// Returns when the content of the file is on the disk.
    fn sync(&self, file: &Self::File) -> io::Result<()>;
    /// Makes the next record the current one, in one step.
    fn rename(&self) -> io::Result<()>;
    /// Returns when the names in the directory are on the disk.
    fn sync_names(&self) -> io::Result<()>;
    fn remove(&self) -> io::Result<()>;
}

pub(super) fn read(files: &impl Files) -> Result<Option<Record>, StoreError> {
    let data = files.load()?;
    Ok(data.map(|data| Record::from_bytes(&data)).transpose()?)
}

pub(super) fn replace(
    files: &impl Files,
    expected: Option<Revision>,
    record: &Record,
) -> Result<(), ReplaceError> {
    let data = record.to_bytes()?;
    let _exclusive = files.exclusive()?;
    let stored = read(files)?;
    // An earlier attempt can have failed after the new name was visible. Only writing everything
    // again makes sure that it stays.
    if stored.as_ref() != Some(record) {
        let found = stored.map(|stored| stored.revision());
        if found != expected || found == Some(record.revision()) {
            return Err(ReplaceError::Conflict);
        }
    }
    let written = files.create().and_then(|file| {
        files.write(&file, &data)?;
        files.sync(&file)
    });
    if let Err(e) = written {
        // The next attempt removes it otherwise.
        let _ = files.remove();
        return Err(e.into());
    }
    files.rename().map_err(ReplaceError::Unknown)?;
    files.sync_names().map_err(ReplaceError::Unknown)
}

/// An open directory. All names are relative to it, so that everything stays together if the path
/// means something else later.
#[derive(Debug)]
pub(super) struct Directory(File);

impl Directory {
    pub(super) fn open(path: &Path) -> io::Result<Self> {
        let mut options = OpenOptions::new();
        options.read(true).custom_flags(libc::O_DIRECTORY);
        options.open(path).map(Self)
    }

    /// Opens a file for this process only. Symbolic links are refused, and opening never waits.
    fn open_file(&self, name: &CStr, flags: libc::c_int) -> io::Result<File> {
        let flags = flags | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK;
        let mode: libc::mode_t = 0o600;
        // SAFETY: the name ends with a zero.
        let fd = unsafe { libc::openat(self.0.as_raw_fd(), name.as_ptr(), flags, mode) };
        check(fd)?;
        // SAFETY: the descriptor is new, so nobody else owns it.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) }.into())
    }
}

impl Files for Directory {
    type File = File;
    type Exclusive = DirectoryLock;

    fn exclusive(&self) -> io::Result<DirectoryLock> {
        // The lock belongs to what was opened, so each caller has to open the directory again.
        let directory = self.open_file(c".", libc::O_RDONLY | libc::O_DIRECTORY)?;
        loop {
            // SAFETY: the call has no memory operand.
            let result = unsafe { libc::flock(directory.as_raw_fd(), libc::LOCK_EX) };
            match check(result) {
                Ok(()) => return Ok(DirectoryLock(directory)),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    }

    fn load(&self) -> io::Result<Option<Vec<u8>>> {
        let file = match self.open_file(RECORD, libc::O_RDONLY) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            file => file?,
        };
        if !file.metadata()?.is_file() {
            return Err(not_a_file());
        }
        let mut data = Vec::new();
        file.take(MAX_LEN as u64 + 1).read_to_end(&mut data)?;
        Ok(Some(data))
    }

    fn create(&self) -> io::Result<File> {
        match self.remove() {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        self.open_file(NEW_RECORD, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL)
    }

    fn write(&self, mut file: &File, data: &[u8]) -> io::Result<()> {
        file.write_all(data)
    }

    fn sync(&self, file: &File) -> io::Result<()> {
        file.sync_all()
    }

    fn rename(&self) -> io::Result<()> {
        let directory = self.0.as_raw_fd();
        // SAFETY: both names end with a zero.
        check(unsafe { libc::renameat(directory, NEW_RECORD.as_ptr(), directory, RECORD.as_ptr()) })
    }

    fn sync_names(&self) -> io::Result<()> {
        self.0.sync_all()
    }

    fn remove(&self) -> io::Result<()> {
        // SAFETY: the name ends with a zero.
        check(unsafe { libc::unlinkat(self.0.as_raw_fd(), NEW_RECORD.as_ptr(), 0) })
    }
}

/// Only for the time of one change. The lock of the VM is another one, because the record can
/// also change while the VM runs.
pub(super) struct DirectoryLock(pub(super) File);

impl Drop for DirectoryLock {
    fn drop(&mut self) {
        // As for `RunLock`.
        // SAFETY: the call has no memory operand.
        unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

/// Changes the lock on the whole file without waiting. It belongs to the open file, and not to
/// the process, so closing another descriptor of the same file does not remove it.
fn set_lock(file: &File, kind: libc::c_int) -> io::Result<()> {
    // SAFETY: all bytes of this structure can be zero. It then covers the whole file.
    let mut lock: libc::flock = unsafe { std::mem::zeroed() };
    lock.l_type = kind as libc::c_short;
    // SAFETY: the kernel only reads the structure.
    check(unsafe { libc::fcntl(file.as_raw_fd(), libc::F_OFD_SETLK, &lock) })
}

fn check(result: libc::c_int) -> io::Result<()> {
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn not_a_file() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "it is not a regular file")
}
