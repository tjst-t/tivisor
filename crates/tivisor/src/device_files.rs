//! The open files of the devices, and which ones the process has (3.1 in `07-hotplug.md`).
//!
//! A lock of the host does not keep two devices of the same process from using one open file: it
//! belongs to the open file, so a duplicate of the descriptor has it too. [`DeviceFiles`] finds that.

#[cfg(test)]
mod tests;

use std::error::Error;
use std::fmt;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};

use crate::received;
use crate::virtio::{FileIdentity, MOST_IO_THREADS};

/// The open file of a device.
///
/// If it is registered, the registration ends when the file is closed, whoever has the last reference:
/// a thread that hangs in the kernel, one that panics, or the last work for a removed device. So nobody
/// can forget that, and nobody can do it too early.
#[derive(Debug)]
pub(crate) struct DeviceFile {
    /// **Before the registration**, because fields are dropped in this order, and a close can take
    /// forever. A test watches this.
    file: OwnedFd,
    registration: OnceLock<Registration>,
    /// The last field, so that whoever watches it learns that everything above is done.
    is_open: Arc<()>,
}

/// Tells when a file is closed, without a reference to it.
///
/// That nobody has a [`DeviceFile`] any more does not tell that: whoever had the last reference can still be
/// in the `close`, which can take forever.
#[derive(Debug)]
pub(crate) struct WatchedFile(Weak<()>);

impl WatchedFile {
    /// If this returns false, the file is closed, and its registration has ended.
    pub(crate) fn is_open(&self) -> bool {
        self.0.strong_count() != 0
    }
}

impl DeviceFile {
    pub(crate) fn watch(&self) -> WatchedFile {
        WatchedFile(Arc::downgrade(&self.is_open))
    }
}

impl From<OwnedFd> for DeviceFile {
    /// A file that no [`DeviceFiles`] knows.
    fn from(file: OwnedFd) -> Self {
        Self {
            file,
            registration: OnceLock::new(),
            is_open: Arc::new(()),
        }
    }
}

#[cfg(test)]
impl DeviceFile {
    /// Another descriptor of the same open file, which is not registered.
    pub(crate) fn try_clone(&self) -> io::Result<OwnedFd> {
        self.file.try_clone()
    }
}

#[cfg(test)]
impl From<std::fs::File> for DeviceFile {
    fn from(file: std::fs::File) -> Self {
        OwnedFd::from(file).into()
    }
}

impl Drop for DeviceFile {
    fn drop(&mut self) {
        if let Some(registration) = self.registration.get() {
            registration.begin_close();
        }
    }
}

impl AsFd for DeviceFile {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.file.as_fd()
    }
}

impl AsRawFd for DeviceFile {
    fn as_raw_fd(&self) -> RawFd {
        self.file.as_raw_fd()
    }
}

/// The open files of all devices that the process has, or that it checks or cleans up. All copies are
/// the same list.
///
/// Its lock is held for a moment only, without a call that can wait for a storage. No other lock is
/// taken while somebody has it.
#[derive(Debug, Clone, Default)]
pub(crate) struct DeviceFiles(
    Arc<Mutex<List>>,
    /// How many disks have come to [`Self::add_disk`], also those that wait for the lock.
    #[cfg(test)]
    Arc<std::sync::atomic::AtomicUsize>,
);

#[derive(Debug, Default)]
struct List {
    known: Vec<(u64, Known)>,
    /// How many there were.
    count: u64,
}

#[derive(Debug)]
enum Known {
    Disk {
        identity: FileIdentity,
        read_only: bool,
        io_threads: usize,
    },
    /// A tap that somebody else has opened. The number is valid as long as it is here. `None` while
    /// the file is being closed.
    Tap(Option<RawFd>),
}

/// Why a file cannot be used by another device.
#[derive(Debug)]
pub(crate) enum NotRegistered {
    /// Another device uses the same disk, and the guest can write to one of them.
    SameDisk,
    /// Another device uses the same tap.
    SameTap,
    /// The host does not tell whether another device uses the same tap.
    Unknown(io::Error),
    /// All disks together would have more than [`MOST_IO_THREADS`].
    TooManyThreads,
}

impl fmt::Display for NotRegistered {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SameDisk => write!(
                f,
                "another device of this VM uses the same disk or still closes it, and the guest can \
                 write to it"
            ),
            Self::SameTap => write!(f, "another device of this VM uses the same tap"),
            Self::Unknown(e) => write!(
                f,
                "cannot find out whether another device of this VM uses the same tap: {e}"
            ),
            Self::TooManyThreads => write!(
                f,
                "the disks of this VM would have more than {MOST_IO_THREADS} threads for I/O together"
            ),
        }
    }
}

impl Error for NotRegistered {}

impl DeviceFiles {
    fn lock(&self) -> MutexGuard<'_, List> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Registers the file of a disk until it is closed, unless another device uses the same disk. Call this
    /// before anything changes the file or locks it, because the other device can have the same open file.
    pub(crate) fn add_disk(
        &self,
        file: &DeviceFile,
        identity: FileIdentity,
        read_only: bool,
        io_threads: usize,
    ) -> Result<(), NotRegistered> {
        #[cfg(test)]
        self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let list = self.lock();
        let mut threads = io_threads;
        for (_, known) in &list.known {
            let Known::Disk {
                identity: other,
                read_only: is_only_read,
                io_threads,
            } = known
            else {
                continue;
            };
            if *other == identity && !(read_only && *is_only_read) {
                return Err(NotRegistered::SameDisk);
            }
            threads += io_threads;
        }
        if threads > MOST_IO_THREADS {
            return Err(NotRegistered::TooManyThreads);
        }
        let known = Known::Disk {
            identity,
            read_only,
            io_threads,
        };
        self.add(list, file, known)
            .map_err(|IsRegistered| NotRegistered::SameDisk)
    }

    /// Registers a tap that somebody else has opened until it is closed, unless another device has the same
    /// one. Without another one, the host is not asked, because it can refuse to tell this.
    ///
    /// A tap that this process has opened itself does not need it: nobody else can have a duplicate.
    pub(crate) fn add_tap(&self, tap: &DeviceFile) -> Result<(), NotRegistered> {
        let list = self.lock();
        for (_, known) in &list.known {
            // Nobody reads one that is being closed any more, so no frame gets lost there.
            let Known::Tap(Some(other)) = known else {
                continue;
            };
            // SAFETY: `begin_close` removes the number before the file is closed, and it waits for the
            // lock of this list.
            let other = unsafe { BorrowedFd::borrow_raw(*other) };
            match received::are_same_open_file(tap, other) {
                Ok(false) => {}
                Ok(true) => return Err(NotRegistered::SameTap),
                Err(e) => return Err(NotRegistered::Unknown(e)),
            }
        }
        self.add(list, tap, Known::Tap(Some(tap.as_raw_fd())))
            .map_err(|IsRegistered| NotRegistered::SameTap)
    }

    /// From now on, the registration ends with this file.
    fn add(
        &self,
        mut list: MutexGuard<'_, List>,
        file: &DeviceFile,
        known: Known,
    ) -> Result<(), IsRegistered> {
        list.count += 1;
        let id = list.count;
        list.known.push((id, known));
        // The drop of a registration needs the lock.
        drop(list);
        let files = self.clone();
        let registration = Registration { files, id };
        file.registration
            .set(registration)
            .map_err(|_| IsRegistered)
    }

    /// Nobody can register a file until the result is dropped.
    #[cfg(test)]
    pub(crate) fn hold_for_test(&self) -> impl Drop + '_ {
        self.lock()
    }

    /// How many disks have reached the lock until now.
    #[cfg(test)]
    pub(crate) fn disks_for_test(&self) -> usize {
        self.1.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Whether a device has this disk, or still closes it.
    #[cfg(test)]
    pub(crate) fn has_disk_for_test(&self, disk: FileIdentity) -> bool {
        let list = self.lock();
        let mut known = list.known.iter();
        known.any(|(_, known)| matches!(known, Known::Disk { identity, .. } if *identity == disk))
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.lock().known.len()
    }
}

/// The file is in a list already, so a device uses it.
struct IsRegistered;

/// Keeps a file in the list.
#[derive(Debug)]
struct Registration {
    files: DeviceFiles,
    id: u64,
}

impl Registration {
    /// The descriptor of a tap becomes invalid now.
    fn begin_close(&self) {
        let mut list = self.files.lock();
        let own = list.known.iter_mut().find(|(id, _)| *id == self.id);
        if let Some((_, Known::Tap(file))) = own {
            *file = None;
        }
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.files.lock().known.retain(|(id, _)| *id != self.id);
    }
}
