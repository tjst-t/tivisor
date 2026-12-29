//! The record in a file, for a VM that only ever runs on one host.

use std::ffi::CStr;
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::Path;
use std::time::{Duration, Instant};
use std::{process, thread};

use tivisor_common::open_file::{identity, status};

use super::record::MAX_LEN;
use super::{Record, RecordStore, ReplaceError, Revision, StoreError};
use crate::seccomp::{Allowed, Argument};

/// The record.
const RECORD: &CStr = c"record";
/// The next record, while it is written.
const NEW_RECORD: &CStr = c"record.new";
/// Locked while the record changes.
const LOCK: &CStr = c"lock";

/// How long a change waits for other changes. Each of them only takes as long as the disk needs.
const TIMEOUT: Duration = Duration::from_secs(10);
/// How often it looks whether they are done.
const INTERVAL: Duration = Duration::from_millis(1);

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

    /// Changes how long [`replace`](RecordStore::replace) waits while others change the record.
    /// After that time, which is 10 seconds by default, it fails without changing anything.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.directory.timeout = timeout;
        self
    }

    /// The same for all changes together, however often they are repeated.
    pub fn with_deadline(mut self, deadline: Instant) -> Self {
        self.directory.deadline = Some(deadline);
        self
    }

    /// The directory, for the restrictions of the process.
    pub(crate) fn directory(&self) -> &File {
        &self.directory.file
    }

    /// Also allows what reading and replacing the record needs, and giving the lock back. Everything
    /// is relative to the directory that is open. The kernel follows names with `..` too, so this is
    /// only for a process whose files are restricted in another way.
    pub(crate) fn add_calls(directory: RawFd, allowed: &mut Allowed) {
        let here = Argument::Is(0, directory as u32);
        allowed.add(libc::SYS_openat, [here]);
        allowed.add(
            libc::SYS_renameat,
            [here, Argument::Is(2, directory as u32)],
        );
        allowed.add(libc::SYS_unlinkat, [here, Argument::Is(2, 0)]);
        for call in [
            libc::SYS_fstat,
            libc::SYS_pread64,
            libc::SYS_flock,
            libc::SYS_fsync,
        ] {
            allowed.add(call, []);
        }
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

    fn accepts_lock(&self, lock: &RunLock) -> Result<bool, StoreError> {
        // Both are open, so nothing else can have the same number.
        let [ours, locked] = [&self.directory.file, &lock.0.file].map(status);
        Ok(identity(&ours?) == identity(&locked?))
    }
}

/// Shows that no other process of this host runs the VM. The kernel removes the lock when this
/// is dropped, and also when the process ends in any way.
///
/// It is not a replacement for the record (S-R3): it says nothing about other hosts. The record
/// alone cannot tell a VM that runs from one that ended without being stopped, and this can.
///
/// What is locked is the directory itself. If the path leads to another directory later, that one
/// has no record of this VM.
///
/// Take it in the process that runs the VM, after its last `fork`. A child has the same lock and
/// not one of its own, so if the VM ran in the child, the parent would free the lock by dropping
/// its copy.
#[derive(Debug)]
pub struct RunLock(pub(super) Lock);

impl RunLock {
    /// Takes the lock in the directory of a VM, for a record that is somewhere else.
    pub fn take(directory: &Path) -> Result<Self, LockError> {
        Self::take_in(&Directory::open(directory)?)
    }

    fn take_in(directory: &Directory) -> Result<Self, LockError> {
        // The lock belongs to what was opened, so each caller has to open the directory again.
        let file = directory.open_file(c".", libc::O_RDONLY | libc::O_DIRECTORY)?;
        Lock::take(file)?.map(Self).map_err(|_| LockError::Running)
    }
}

/// Why the lock could not be taken.
#[derive(Debug)]
pub enum LockError {
    /// Another process has it, so the VM is running, or somebody is starting it. That can take some
    /// time, and the other process can still find out that the VM may not start.
    Running,
    /// It cannot be known whether the VM is running.
    Io(io::Error),
}

impl fmt::Display for LockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Running => write!(f, "the VM is already running or starting on this host"),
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
pub(super) struct Directory {
    file: File,
    /// How long a change waits for others.
    pub(super) timeout: Duration,
    /// When no change waits any longer.
    deadline: Option<Instant>,
}

impl Directory {
    pub(super) fn open(path: &Path) -> io::Result<Self> {
        let mut options = OpenOptions::new();
        options.read(true).custom_flags(libc::O_DIRECTORY);
        let file = options.open(path)?;
        let timeout = TIMEOUT;
        Ok(Self {
            file,
            timeout,
            deadline: None,
        })
    }

    /// Opens a file for this process only. Symbolic links are refused, and opening never waits.
    fn open_file(&self, name: &CStr, flags: libc::c_int) -> io::Result<File> {
        let flags = flags | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK;
        let mode: libc::mode_t = 0o600;
        // SAFETY: the name ends with a zero.
        let fd = unsafe { libc::openat(self.file.as_raw_fd(), name.as_ptr(), flags, mode) };
        check(fd)?;
        // SAFETY: the descriptor is new, so nobody else owns it.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) }.into())
    }
}

impl Files for Directory {
    type File = File;
    type Exclusive = Lock;

    fn exclusive(&self) -> io::Result<Lock> {
        // Nobody ever removes this file. Two processes could then lock different files.
        let mut file = self.open_file(LOCK, libc::O_RDWR | libc::O_CREAT)?;
        check_is_file(&file)?;
        let start = Instant::now();
        loop {
            file = match Lock::take(file)? {
                Ok(lock) => return Ok(lock),
                Err(file) => file,
            };
            let now = Instant::now();
            let is_late = self.deadline.is_some_and(|deadline| now >= deadline);
            if is_late || now.duration_since(start) >= self.timeout {
                let text = "another change of the ownership record does not end";
                return Err(io::Error::new(io::ErrorKind::TimedOut, text));
            }
            thread::sleep(INTERVAL);
        }
    }

    fn load(&self) -> io::Result<Option<Vec<u8>>> {
        let file = match self.open_file(RECORD, libc::O_RDONLY) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            file => file?,
        };
        check_is_file(&file)?;
        // One more than a record can have.
        let mut data = [0; MAX_LEN + 1];
        let mut len = 0;
        while len < data.len() {
            // Not `read`, which a restricted process may only use for signals (D-41).
            match file.read_at(&mut data[len..], len as u64) {
                Ok(0) => break,
                Ok(read) => len += read,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(Some(data[..len].to_vec()))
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
        let directory = self.file.as_raw_fd();
        // SAFETY: both names end with a zero.
        check(unsafe { libc::renameat(directory, NEW_RECORD.as_ptr(), directory, RECORD.as_ptr()) })
    }

    fn sync_names(&self) -> io::Result<()> {
        self.file.sync_all()
    }

    fn remove(&self) -> io::Result<()> {
        // SAFETY: the name ends with a zero.
        check(unsafe { libc::unlinkat(self.file.as_raw_fd(), NEW_RECORD.as_ptr(), 0) })
    }
}

/// An open file or directory that only one holder can have locked, until this is dropped.
///
/// The lock belongs to what was opened, and not to the process, so closing another descriptor of
/// the same file does not remove it. Children do not keep it: the descriptor is closed when they
/// start their program.
#[derive(Debug)]
pub(super) struct Lock {
    pub(super) file: File,
    /// The process that has it.
    process: u32,
}

impl Lock {
    /// Does not wait. Gives the file back if somebody else has locked it.
    fn take(file: File) -> io::Result<Result<Self, File>> {
        // SAFETY: the call has no memory operand.
        let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        match check(result) {
            Ok(()) => Ok(Ok(Self {
                file,
                process: process::id(),
            })),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(Err(file)),
            Err(e) => Err(e),
        }
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        // A child that was forked has a copy of this value, but the lock is not its own.
        if self.process == process::id() {
            // Closing is not enough while a child has not started its program yet.
            // SAFETY: the call has no memory operand.
            unsafe { libc::flock(self.file.as_raw_fd(), libc::LOCK_UN) };
        }
    }
}

fn check(result: libc::c_int) -> io::Result<()> {
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn check_is_file(file: &File) -> io::Result<()> {
    if status(file)?.st_mode & libc::S_IFMT == libc::S_IFREG {
        return Ok(());
    }
    let text = "it is not a regular file";
    Err(io::Error::new(io::ErrorKind::InvalidInput, text))
}
