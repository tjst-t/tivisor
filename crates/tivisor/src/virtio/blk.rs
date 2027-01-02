//! Disks (virtio-blk, S-J1 to S-J6, D-36).
//!
//! The device thread only passes the requests to the threads of the disk ([`pool`]). There a
//! request is checked and executed from its beginning to its end. A request stays in the queue
//! until a thread is free, so the device thread never keeps one that has not begun.

mod content;
mod host;
mod pool;
mod state;
#[cfg(test)]
mod tests;

use std::error::Error;
use std::fmt;
use std::io;
use std::ops::RangeInclusive;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::time::{Duration, Instant};

use super::in_flight::{FailedIo, IoInFlight, Steps};
use super::pci::Source;
use super::{
    Backend, BackendState, Description, Fault, IoTracker, QueueLimits, Queues, RegistersState,
    Signal, Turn, VirtioPci,
};
use crate::device_files::{DeviceFile, WatchedFile};
use crate::host_work::WaitCause;
use crate::hotplug::{FlushFailure, IsShared, LeftOpen, LostWrites, OpenFile, Reference};
use crate::pci::{
    DeviceNotRestored, FailureReporter, FlushCompletion, RecordedContent, SlowOperations,
};
use crate::received;
use crate::virtqueue::{Batch, Completion, DataBudget, Request, RequestId, Taken, Written};
use content::Writes;
pub use content::{DiskContent, RecordedBlock, WrittenBlocks};
pub(super) use host::Alignment;
pub(crate) use host::FileIdentity;
use host::ReceivedFile;
pub(super) use pool::Storage;
use pool::{Buffer, End, Flush, Job, Pool, Work};
pub use state::DiskState;
use state::FlushError;

/// Unit of all positions and lengths in requests and in the configuration.
const SECTOR: u64 = 512;

const QUEUE_SIZE: u16 = 256;
/// The header and the status need a descriptor each.
const MAX_SEGMENTS: u32 = QUEUE_SIZE as u32 - 2;

/// Most sectors in one range of DISCARD or WRITE_ZEROES: 64 MiB. A larger range could keep a
/// host busy for so long that the device does not stop in time.
const MAX_RANGE_SECTORS: u32 = 64 << 11;
/// Most ranges in one of these requests.
const MAX_DISCARD_RANGES: u32 = 16;
const MAX_ZERO_RANGES: u32 = 1;

/// Most bytes for one system call that reads or writes. The parts of a request can be the same
/// RAM, so even with little RAM a request can have almost 4 GiB. A stop and a reset must not
/// wait for all of it.
const MAX_STEP: u64 = 4 << 20;

/// Most threads for the I/O of all disks of a VM together. 30 disks with the default need 240, so
/// this refuses no VM that does not change [`DiskOptions::io_threads`]. What a stop has to wait for, the
/// memory, and the number of threads then stay about what they can be without it (D-36).
pub const MOST_IO_THREADS: usize = 256;

/// How long a save waits for the content that recognizes a disk (S-J9). The guest is stopped then.
/// A read that has begun can take longer.
const MAX_RECORDING: Duration = Duration::from_secs(1);

mod feature {
    pub(super) const SEGMENTS: u64 = 1 << 2;
    pub(super) const READ_ONLY: u64 = 1 << 5;
    pub(super) const BLOCK_SIZE: u64 = 1 << 6;
    pub(super) const FLUSH: u64 = 1 << 9;
    pub(super) const TOPOLOGY: u64 = 1 << 10;
    pub(super) const DISCARD: u64 = 1 << 13;
    pub(super) const WRITE_ZEROES: u64 = 1 << 14;
}

/// The types of requests.
mod kind {
    pub(super) const READ: u32 = 0;
    pub(super) const WRITE: u32 = 1;
    pub(super) const FLUSH: u32 = 4;
    pub(super) const GET_ID: u32 = 8;
    pub(super) const DISCARD: u32 = 11;
    pub(super) const WRITE_ZEROES: u32 = 13;
}

const HEADER_LEN: u64 = 16;
/// Length of a range of DISCARD or WRITE_ZEROES.
const RANGE_LEN: usize = 16;
/// Flag of such a range: the space may be freed.
const UNMAP: u32 = 1;
const ID_LEN: usize = 20;

/// What happens if the host has no space for a write, not even within a limit for the user, or
/// cannot write (S-J5). All other errors
/// always go to the guest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WriteErrors {
    /// The disk takes no more requests, keeps the failed ones, and sends
    /// [`Event::DiskWaits`](crate::control::Event::DiskWaits). [`Disk::retry`] tries them
    /// again. The guest only sees that the disk is slow, and its own limit for the time can end.
    #[default]
    Wait,
    /// As [`Self::Wait`], and a [`Machine`](crate::machine::Machine) also pauses the VM
    /// ([`PauseReasons::disk_error`](crate::machine::PauseReasons::disk_error)), so that the guest
    /// does not notice anything. Requests of the disk that were in flight already can still end.
    Pause,
    /// The guest gets the error. Most file systems then become read-only.
    Report,
}

/// The properties of a disk. The guest sees the sizes, so they have to stay the same for an
/// existing disk, whatever the host is (S-J1).
#[derive(Debug, Clone)]
pub struct DiskOptions {
    /// The guest cannot write.
    pub read_only: bool,
    /// Smallest unit of I/O in bytes: 512 or 4096. A disk that was partitioned with one of them
    /// cannot be used with the other.
    pub logical_block: u32,
    /// The unit that is fast, as advice for the guest: a power of 2 from the logical block to
    /// 64 KiB.
    pub physical_block: u32,
    /// The best length for large I/O as advice for the guest, as a multiple of the physical
    /// block, or 0.
    pub optimal_io: u32,
    /// The guest can give back space that it does not need. Otherwise the space stays
    /// allocated, also for zeros.
    pub discard: bool,
    /// Identifies the disk for the guest. At most 20 bytes without a zero.
    pub id: String,
    /// What happens if a write fails.
    pub write_errors: WriteErrors,
    /// How many threads do the I/O, and so how many requests the host works on at the same time:
    /// one of [`Self::IO_THREADS`]. The guest does not see this, so it can be different after a
    /// restore.
    ///
    /// More threads help if the storage works on many requests at once. Each can also need 1 MiB
    /// of memory, and a stop waits for one request of each of them (D-36).
    pub io_threads: usize,
}

impl DiskOptions {
    /// The numbers that are possible for [`Self::io_threads`]. The smallest is the default.
    /// Fewer would save nothing that can be measured, because threads without work sleep.
    pub const IO_THREADS: RangeInclusive<usize> = 8..=64;
}

impl Default for DiskOptions {
    /// A disk for writing, with blocks of 512 bytes on a medium with 4096.
    fn default() -> Self {
        Self {
            read_only: false,
            logical_block: 512,
            physical_block: 4096,
            optimal_io: 0,
            discard: false,
            id: String::new(),
            write_errors: WriteErrors::default(),
            io_threads: *Self::IO_THREADS.start(),
        }
    }
}

/// Why a file cannot be a disk.
#[derive(Debug)]
#[non_exhaustive]
pub enum DiskError {
    /// The descriptor was opened without `O_DIRECT`.
    NotDirect,
    /// The descriptor was opened with `O_APPEND`.
    Appends,
    /// The descriptor was opened with `O_PATH`.
    OnlyAName,
    /// The descriptor allows less or more access than the disk needs.
    Access {
        /// What the options say.
        read_only: bool,
    },
    /// It is neither a regular file nor a block device.
    NotADisk,
    /// Somebody else has a lock that does not allow this one.
    InUse {
        /// Whether the disk is only read. Others can do the same then.
        read_only: bool,
    },
    /// The host refused the lock for another reason.
    Lock(io::Error),
    /// The option is not possible.
    Option(&'static str),
    /// The size is 0 or not a multiple of the logical block.
    Size {
        /// Bytes.
        size: u64,
        /// The logical block.
        logical_block: u32,
    },
    /// The size is smaller than before.
    Shrunk {
        /// Bytes that the guest was told.
        old: u64,
        /// Bytes that are left.
        new: u64,
    },
    /// The host cannot read and write the file without its cache.
    NoDirectIo,
    /// The host needs larger units than the guest uses.
    Alignment {
        /// What the addresses in memory have to be a multiple of.
        memory: u32,
        /// What the positions and lengths have to be a multiple of.
        offset: u32,
        /// The logical block.
        logical_block: u32,
    },
    /// The host does not tell its units, and refused reads with all usual ones.
    AlignmentUnknown(io::Error),
    /// The host refused to examine the file.
    Host(io::Error),
}

impl fmt::Display for DiskError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotDirect => write!(f, "the file is not open for direct I/O (O_DIRECT)"),
            Self::Appends => write!(f, "the file is open for appending (O_APPEND)"),
            Self::OnlyAName => received::ONLY_A_NAME.fmt(f),
            Self::InUse { read_only: true } => write!(
                f,
                "somebody else can write to it, probably another VM, or it is given twice"
            ),
            Self::InUse { read_only: false } => write!(
                f,
                "somebody else uses it, probably another VM, or it is given twice"
            ),
            Self::Lock(e) => write!(f, "cannot lock it: {e}"),
            Self::Access { read_only: true } => {
                write!(
                    f,
                    "the file of a read-only disk must be open only for reading"
                )
            }
            Self::Access { read_only: false } => {
                write!(f, "the file must be open for reading and writing")
            }
            Self::NotADisk => write!(f, "it is neither a regular file nor a block device"),
            Self::Option(problem) => problem.fmt(f),
            Self::Size { size: 0, .. } => write!(f, "it is empty"),
            Self::Size {
                size,
                logical_block,
            } => write!(
                f,
                "its size of {size} bytes is not a multiple of the logical block of \
                 {logical_block} bytes"
            ),
            Self::Shrunk { old, new } => {
                write!(
                    f,
                    "it has shrunk from {old} to {new} bytes, which is not possible"
                )
            }
            Self::NoDirectIo => write!(f, "the host does not support direct I/O for it"),
            Self::Alignment {
                memory,
                offset,
                logical_block,
            } => write!(
                f,
                "the host needs positions and lengths in multiples of {offset} bytes and memory \
                 at multiples of {memory} bytes for direct I/O, but the logical block of the disk \
                 is {logical_block} bytes, and at most {} are possible for the memory",
                Buffer::ALIGNMENT
            ),
            Self::AlignmentUnknown(e) => write!(
                f,
                "the host does not tell which units it needs for direct I/O, and refused reads \
                 with up to {} bytes: {e}",
                Buffer::ALIGNMENT
            ),
            Self::Host(e) => write!(f, "the host cannot examine it: {e}"),
        }
    }
}

impl Error for DiskError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::AlignmentUnknown(e) | Self::Host(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for DiskError {
    fn from(error: io::Error) -> Self {
        Self::Host(error)
    }
}

/// The capacity for a size in bytes, if that is possible.
fn sectors(size: u64, logical_block: u32) -> Result<u64, DiskError> {
    if size == 0 || !size.is_multiple_of(logical_block.into()) {
        return Err(DiskError::Size {
            size,
            logical_block,
        });
    }
    Ok(size / SECTOR)
}

/// A raw disk: an open file or block device of the host.
///
/// It exists longer than the VM. Each new VM gets a device for it with [`VirtioPci::disk`],
/// and at most one VM may use it at a time. The clones are the same disk.
///
/// The content is never interpreted (D-35). Everything goes past the cache of the host, but a
/// write can still be in the cache of the storage. It survives a power failure of the host only
/// after a flush, or if the guest does not know flushes.
///
/// After a failed flush the guest gets an error, and what it wrote before can be lost. From then
/// on, every flush fails, also after a reset of the VM, and so does every write of a guest that
/// does not know flushes (S-J3). Only a new value for the file ends that, unless it is for a VM
/// that is restored: the saved state has the failure too.
#[derive(Clone)]
pub struct Disk(Arc<Inner>);

struct Inner {
    /// I/O that is in flight keeps it longer. A lock on the file therefore ends only after the
    /// last I/O.
    file: Arc<DeviceFile>,
    storage: Arc<dyn Storage>,
    options: DiskOptions,
    alignment: Alignment,
    /// Sectors.
    capacity: AtomicU64,
    /// The error of the first flush that failed. The host reports it only once, so a later
    /// flush could succeed although data is lost.
    flush_error: OnceLock<FlushError>,
    /// For the next save.
    writes: Mutex<Writes>,
    /// What the devices of all VMs until now have lost.
    lost: Mutex<LostWrites>,
    /// The device of the newest VM.
    device: Mutex<Device>,
}

impl Inner {
    fn writes(&self) -> MutexGuard<'_, Writes> {
        self.writes.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn lost(&self) -> MutexGuard<'_, LostWrites> {
        self.lost.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Remembers a write, which `write` does.
    fn change(
        &self,
        extent: Extent,
        write: impl FnOnce() -> Result<(), Problem>,
    ) -> Result<(), Problem> {
        let Extent { position, len } = extent;
        let loses_discarded = self.loses_discarded();
        self.writes().add(position, len, loses_discarded);
        let result = write();
        if loses_discarded && result.is_err() {
            // Nobody knows which part the host has written. The rest can still be discarded.
            self.writes().discarded(position, len);
        }
        result
    }

    /// Whether there can be blocks that read as anything because the guest has discarded them.
    fn loses_discarded(&self) -> bool {
        // The guest does not get DISCARD for a disk that it cannot write.
        self.options.discard && !self.options.read_only && self.storage.loses_discarded()
    }

    fn read_content(&self, position: u64, buffer: &mut [u8]) -> io::Result<()> {
        self.storage
            .read_content(self.file.as_fd(), buffer, position)
    }
}

/// The disks that have a device in one VM.
#[derive(Default)]
pub(crate) struct Disks(Mutex<Vec<Weak<Inner>>>);

impl fmt::Debug for Disks {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Disks").finish_non_exhaustive()
    }
}

impl Disks {
    fn lock(&self) -> MutexGuard<'_, Vec<Weak<Inner>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Fails if the disk is there already: the guest would believe that it has two, and after a removal
    /// of one, its file would never be closed.
    pub(super) fn add(&self, disk: &Disk) -> io::Result<()> {
        let mut disks = self.lock();
        // Those that were removed and are closed. Such a weak reference would keep a little memory.
        disks.retain(|known| known.strong_count() > 0);
        let disk = Arc::downgrade(&disk.0);
        if disks.iter().any(|known| known.ptr_eq(&disk)) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "the VM already has a device for this disk",
            ));
        }
        disks.push(disk);
        Ok(())
    }

    /// Forgets a disk that [`Self::add`] has added, because it has no device.
    pub(super) fn remove(&self, disk: &Disk) {
        let disk = Arc::downgrade(&disk.0);
        self.lock().retain(|known| !known.ptr_eq(&disk));
    }
}

/// A disk whose device was removed. When nobody else has it any more, only the file is left.
struct OpenDisk {
    disk: Reference<Inner>,
    file: Option<Arc<DeviceFile>>,
    /// After [`OpenFile::leave_to_others`]. Who has the file then is not known here.
    watched: Option<WatchedFile>,
    lost: LostWrites,
}

impl OpenFile for OpenDisk {
    fn to_flush(&self) -> Option<BorrowedFd<'_>> {
        let Reference::Own(disk) = &self.disk else {
            return None;
        };
        (!disk.options.read_only).then(|| disk.file.as_fd())
    }

    fn flush(&mut self) -> Result<(), FlushFailure> {
        match &self.disk {
            Reference::Own(disk) => Disk(Arc::clone(disk)).flush(),
            _ => Ok(()),
        }
    }

    fn close(&mut self) -> bool {
        match self.disk.take() {
            Ok(None) => {}
            Ok(Some(inner)) => {
                // Whoever could change that is gone.
                self.lost = *inner.lost();
                self.file = Some(inner.file);
            }
            Err(IsShared) => return false,
        }
        close(&mut self.file, self.watched.as_ref())
    }

    fn leave_to_others(&mut self) {
        if let Reference::Own(disk) = &self.disk {
            self.watched = Some(disk.file.watch());
        }
        self.disk.leave_to_others();
    }

    fn lost(&self) -> LostWrites {
        self.lost
    }
}

/// Closes the file if this is the last reference to it, and returns whether it is closed. `watched` is the
/// same file if somebody else could have been the last.
pub(super) fn close(file: &mut Option<Arc<DeviceFile>>, watched: Option<&WatchedFile>) -> bool {
    match file.take().map(Arc::try_unwrap) {
        None => !watched.is_some_and(WatchedFile::is_open),
        Some(Ok(last)) => {
            drop(last);
            true
        }
        Some(Err(shared)) => {
            *file = Some(shared);
            false
        }
    }
}

/// References that do not keep the VM.
#[derive(Default)]
struct Device {
    function: Weak<VirtioPci>,
    io: Weak<DiskIo>,
}

impl fmt::Debug for Disk {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Disk")
            .field("options", &self.0.options)
            .field("alignment", &self.0.alignment)
            .field("capacity", &self.0.capacity)
            .finish_non_exhaustive()
    }
}

impl Disk {
    pub(super) const DEVICE_TYPE: u16 = 2;

    /// Checks a file. It must be open with `O_DIRECT`, only for reading if the disk is
    /// read-only, and otherwise for reading and writing.
    ///
    /// Whoever opened it has to do the following. [`Self::receive`] does the first one itself.
    ///
    /// - [Lock](Self::lock) it, so that no other VM writes to it (S-J6). The lock has to belong to the open
    ///   file (`F_OFD_SETLK`), because I/O can last longer than the VM and this value.
    /// - Leave the flags of the descriptor as they are. They are only checked here.
    pub fn new(file: OwnedFd, options: DiskOptions) -> Result<Self, DiskError> {
        Self::from_file(file.into(), options)
    }

    fn from_file(file: DeviceFile, options: DiskOptions) -> Result<Self, DiskError> {
        if !matches!(options.logical_block, 512 | 4096) {
            return Err(DiskError::Option("the logical block must be 512 or 4096"));
        }
        let physical = options.physical_block;
        if !physical.is_power_of_two() || !(options.logical_block..=1 << 16).contains(&physical) {
            return Err(DiskError::Option(
                "the physical block must be a power of 2 from the logical block to 65536",
            ));
        }
        if !options.optimal_io.is_multiple_of(physical) {
            return Err(DiskError::Option(
                "the optimal length of I/O must be a multiple of the physical block",
            ));
        }
        if options.id.len() > ID_LEN || options.id.contains('\0') {
            return Err(DiskError::Option(
                "the identifier can have up to 20 bytes and no zero",
            ));
        }
        if !DiskOptions::IO_THREADS.contains(&options.io_threads) {
            return Err(DiskError::Option(
                "the number of threads for I/O must be from 8 to 64",
            ));
        }
        let checked = host::examine(file.as_fd(), &options)?;
        Self::with_storage(
            file,
            Arc::new(checked.storage),
            checked.size,
            checked.alignment,
            options,
        )
    }

    /// As [`Self::new`], for a file that somebody else has opened. This adds `O_DIRECT` and the lock,
    /// before it reads anything. Both belong to the open file, so they stay as long as anybody has a
    /// descriptor of it, also after an error. It is not possible to find out whether a block device
    /// was opened with `O_EXCL`.
    pub fn receive(file: OwnedFd, options: DiskOptions) -> Result<Self, DiskError> {
        let received = host::check_received(file.as_fd(), options.read_only)?;
        Self::receive_file(file.into(), &received, options, || Ok(()))
    }

    /// As [`Self::receive`], after [`Self::check_received`]. The file can be registered already.
    /// `before_change` is called right before the file gets `O_DIRECT` and right before the lock. Its
    /// error ends this.
    pub(crate) fn receive_file<E: From<DiskError>>(
        file: DeviceFile,
        received: &ReceivedFile,
        options: DiskOptions,
        before_change: impl FnMut() -> Result<(), E>,
    ) -> Result<Self, E> {
        let flags = received.flags;
        host::prepare(file.as_fd(), flags, options.read_only, before_change)?;
        Ok(Self::from_file(file, options)?)
    }

    /// Checks whether a file that somebody else has opened can be a disk. This changes nothing.
    pub(crate) fn check_received(
        file: BorrowedFd<'_>,
        read_only: bool,
    ) -> Result<ReceivedFile, DiskError> {
        host::check_received(file, read_only)
    }

    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "nobody can ask for a new device yet")
    )]
    pub(crate) fn file(&self) -> &DeviceFile {
        &self.0.file
    }

    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "nobody can ask for a new device yet")
    )]
    pub(crate) fn options(&self) -> &DiskOptions {
        &self.0.options
    }

    /// Locks an open file so that no other VM uses it in a way that does not fit to this one.
    pub fn lock(file: BorrowedFd<'_>, read_only: bool) -> Result<(), DiskError> {
        host::lock(file, read_only)
    }

    /// Whether both are the same file or block device, however they were opened.
    pub fn is_same_file(&self, other: &Self) -> io::Result<bool> {
        let [one, other] = [self, other].map(|disk| host::identity(disk.0.file.as_fd()));
        Ok(one? == other?)
    }

    pub(super) fn with_storage(
        file: DeviceFile,
        storage: Arc<dyn Storage>,
        size: u64,
        alignment: Alignment,
        options: DiskOptions,
    ) -> Result<Self, DiskError> {
        let capacity = sectors(size, options.logical_block)?;
        Ok(Self(Arc::new(Inner {
            file: Arc::new(file),
            storage,
            options,
            alignment,
            capacity: AtomicU64::new(capacity),
            flush_error: OnceLock::new(),
            writes: Mutex::default(),
            lost: Mutex::default(),
            device: Mutex::default(),
        })))
    }

    /// Makes everything durable that was written before. After a failure, this does nothing any more. It
    /// must never run twice at the same time.
    fn flush(&self) -> Result<(), FlushFailure> {
        let disk = &*self.0;
        if let Some(error) = self.flush_error() {
            let (error, is_new) = (error.to_owned(), false);
            return Err(FlushFailure { error, is_new });
        }
        disk.writes().flushes();
        // The caller keeps the file.
        disk.storage.flush(disk.file.as_fd()).map_err(|error| {
            // Nobody else can have set it, because the flushes come one after another.
            let _ = disk.flush_error.set(FlushError::new(&error));
            let (error, is_new) = (error.to_string(), true);
            FlushFailure { error, is_new }
        })
    }

    /// Whether anybody has the disk.
    #[cfg(test)]
    pub(crate) fn watch_for_test(&self) -> Weak<dyn std::any::Any + Send + Sync> {
        Arc::downgrade(&self.0) as _
    }

    /// What is left of the disk after its removal from a VM.
    pub(crate) fn left_open(&self) -> LeftOpen {
        LeftOpen::new(OpenDisk {
            disk: Reference::Own(Arc::clone(&self.0)),
            file: None,
            watched: None,
            lost: LostWrites::default(),
        })
    }

    /// Calls `leave`, and if that returns something, the device in the VM does not use the disk any more,
    /// although the guest still sees it. No later change of the size reaches it.
    pub(super) fn leave_device<T>(&self, leave: impl FnOnce() -> Option<T>) -> Option<T> {
        // Until the end, so that no change comes between.
        let mut device = self.device();
        let left = leave()?;
        *device = Device::default();
        Some(left)
    }

    fn device(&self) -> MutexGuard<'_, Device> {
        self.0.device.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Bytes that the guest can use.
    pub fn size(&self) -> u64 {
        self.0.capacity.load(Ordering::Acquire) * SECTOR
    }

    /// Whether requests have failed and wait for [`Self::retry`].
    ///
    /// The guest can end this too, by a reset of the device or of the VM. The requests are gone
    /// then.
    pub fn is_waiting(&self) -> bool {
        self.device().io.upgrade().is_some_and(|io| io.waits())
    }

    /// Tries the failed requests again, after the operator has removed the reason. If one of
    /// them fails again, the disk waits again. Returns false if none was waiting.
    pub fn retry(&self) -> bool {
        self.device().io.upgrade().is_some_and(|io| io.retry())
    }

    /// Tells whether anybody still has the file.
    #[cfg(test)]
    pub(crate) fn file_for_test(&self) -> Weak<DeviceFile> {
        Arc::downgrade(&self.0.file)
    }

    /// Why a flush has failed. From then on, the disk does not promise the guest any more that
    /// something is durable. `None` if all flushes were successful.
    pub fn flush_error(&self) -> Option<&str> {
        self.0.flush_error.get().map(FlushError::text)
    }

    /// Tells the guest the new size of the file, after the operator has enlarged it. Returns the
    /// size. If the VM is stopped, the guest learns it when it continues.
    ///
    /// After an error, the guest keeps the old size.
    pub fn update_size(&self) -> Result<u64, DiskError> {
        self.set_size(host::size(self.0.file.as_fd())?)
    }

    #[cfg(test)]
    pub(crate) fn set_size_for_test(&self, size: u64) {
        self.set_size(size).unwrap();
    }

    pub(super) fn set_size(&self, size: u64) -> Result<u64, DiskError> {
        let new = sectors(size, self.0.options.logical_block)?;
        // Until the end, so that calls and new devices come one after another.
        let device = self.device();
        let old = self.size();
        if size < old {
            return Err(DiskError::Shrunk { old, new: size });
        }
        if size > old {
            // First, because the guest uses the new sectors as soon as it knows them.
            self.0.capacity.store(new, Ordering::Release);
            if let Some(function) = device.function.upgrade() {
                function.change_config(|config| config[..8].copy_from_slice(&new.to_le_bytes()));
            }
        }
        Ok(size)
    }

    /// Adds the device to a VM. `build` creates it.
    pub(super) fn connect(
        &self,
        build: impl FnOnce(&Description, Create) -> io::Result<Arc<VirtioPci>>,
    ) -> io::Result<Arc<VirtioPci>> {
        // Until the end, so that no new size is missing in the device.
        let mut device = self.device();
        let mut io = Weak::new();
        let disk = self.clone();
        let created = &mut io;
        let function = build(
            &self.description(),
            Box::new(move |signal, tracker| {
                let threads = disk.0.options.io_threads;
                let backend = Blk::new(disk, signal, tracker, threads)?;
                *created = Arc::downgrade(&backend.io);
                Ok(Box::new(backend))
            }),
        )?;
        function.set_source(Source::Disk(self.clone()));
        *device = Device {
            function: Arc::downgrade(&function),
            io,
        };
        Ok(function)
    }

    fn description(&self) -> Description {
        let options = &self.0.options;
        let mut features = feature::SEGMENTS
            | feature::BLOCK_SIZE
            | feature::FLUSH
            | feature::TOPOLOGY
            | feature::WRITE_ZEROES;
        if options.discard {
            features |= feature::DISCARD;
        }
        if options.read_only {
            features &= !(feature::DISCARD | feature::WRITE_ZEROES);
            features |= feature::READ_ONLY;
        }
        Description {
            device_type: Self::DEVICE_TYPE,
            // A controller for mass storage, for SCSI. There is no code for virtio.
            class: [1, 0, 0],
            features,
            accepts_features: |_| true,
            queue_sizes: vec![QUEUE_SIZE],
            config: self.config(features),
        }
    }

    /// The device configuration. Fields without their feature are 0.
    fn config(&self, features: u64) -> Vec<u8> {
        let options = &self.0.options;
        let blocks = |bytes| bytes / options.logical_block;
        let mut config = vec![0; 60];
        let mut set = |offset: usize, value: &[u8]| {
            config[offset..offset + value.len()].copy_from_slice(value);
        };
        set(0, &self.0.capacity.load(Ordering::Acquire).to_le_bytes());
        set(12, &MAX_SEGMENTS.to_le_bytes());
        set(20, &options.logical_block.to_le_bytes());
        let physical = blocks(options.physical_block);
        set(24, &[physical.trailing_zeros() as u8]);
        // At most 65536 / 512.
        set(26, &(physical as u16).to_le_bytes());
        set(28, &blocks(options.optimal_io).to_le_bytes());
        // The number of queues, which is valid only with a feature for several of them.
        set(34, &1u16.to_le_bytes());
        if features & feature::DISCARD != 0 {
            set(36, &MAX_RANGE_SECTORS.to_le_bytes());
            set(40, &MAX_DISCARD_RANGES.to_le_bytes());
            let alignment = u64::from(options.physical_block) / SECTOR;
            set(44, &(alignment as u32).to_le_bytes());
        }
        if features & feature::WRITE_ZEROES != 0 {
            set(48, &MAX_RANGE_SECTORS.to_le_bytes());
            set(52, &MAX_ZERO_RANGES.to_le_bytes());
            // Whether the space can be freed.
            set(56, &[options.discard.into()]);
        }
        config
    }
}

/// Builds the backend of a device.
pub(super) type Create<'a> =
    Box<dyn FnOnce(Signal, IoTracker) -> io::Result<Box<dyn Backend>> + 'a>;

/// What the threads of a disk and its device share. There is one for each VM.
struct DiskIo {
    disk: Disk,
    signal: Signal,
    /// Knows whether a write has failed and the operator has to act ([`IoTracker::failed_io`]).
    /// Requests are not taken then.
    tracker: IoTracker,
    failures: OnceLock<FailureReporter>,
    /// The writes that have failed and have no result yet, also if they are being tried again. A
    /// reset loses them. There is at most one for each thread, because nothing else begins after a
    /// failure.
    failed_writes: Mutex<Vec<FailedWrite>>,
}

/// A write that has failed and has no result yet.
#[derive(Debug, Clone, Copy)]
struct FailedWrite {
    id: RequestId,
    /// It has begun again since the last failure, so nobody knows what the host has written.
    is_tried: bool,
}

impl Drop for DiskIo {
    /// The device is gone, and with it the requests.
    fn drop(&mut self) {
        self.count_lost();
    }
}

/// The status at the end of a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    Ok = 0,
    IoError = 1,
    Unsupported = 2,
}

/// Why a request was not successful.
#[derive(Debug)]
enum Problem {
    /// The guest made a mistake.
    Refused(Status),
    /// The host failed.
    Host {
        operation: Operation,
        error: io::Error,
        /// The first bytes that the guest gets nevertheless.
        done: u64,
    },
    /// An earlier flush has failed, so nothing is durable any more.
    NotDurable,
    /// Somebody waits for the device, so the rest has to come later.
    Interrupted,
}

/// How a request was successful.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Success {
    /// The guest gets so many bytes before the status.
    Done(u64),
    /// Only after a flush.
    NeedsFlush,
}

impl Success {
    /// With `durable`, the guest will never ask for a flush, so the change needs one at once.
    /// All changes share the flushes. The host reports a lost write only once, so if it made
    /// each write durable alone, one write could get the error of another one (S-J3).
    fn of_change(durable: bool) -> Self {
        if durable {
            Self::NeedsFlush
        } else {
            Self::Done(0)
        }
    }
}

const INVALID: Problem = Problem::Refused(Status::IoError);
const UNSUPPORTED: Problem = Problem::Refused(Status::Unsupported);

/// What the host could not do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Operation {
    Read,
    Write,
    Flush,
    Discard,
}

impl Operation {
    fn failed(self, error: io::Error) -> Problem {
        Problem::Host {
            operation: self,
            error,
            done: 0,
        }
    }
}

impl fmt::Display for Operation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Read => "read from",
            Self::Write => "write to",
            Self::Flush => "flush",
            Self::Discard => "discard a part of",
        })
    }
}

/// What the steps of a request need.
struct Task<'a> {
    file: BorrowedFd<'a>,
    /// The guest does not know flushes.
    durable: bool,
    steps: &'a Steps,
    buffer: &'a mut Buffer,
}

/// A part of the disk, in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Extent {
    position: u64,
    len: u64,
}

impl DiskIo {
    fn waits(&self) -> bool {
        self.tracker.failed_io().is_some()
    }

    fn retry(&self) -> bool {
        let waited = self.continues();
        self.signal.send();
        waited
    }

    /// Requests can be taken again.
    fn continues(&self) -> bool {
        let mut failed = self.tracker.failed_io();
        if failed.is_some()
            && let Some(failures) = self.failures.get()
        {
            failures.disk_tries_again();
        }
        failed.take().is_some()
    }

    fn failed_writes(&self) -> MutexGuard<'_, Vec<FailedWrite>> {
        let failed = self.failed_writes.lock();
        failed.unwrap_or_else(PoisonError::into_inner)
    }

    /// Nobody can try the failed writes again. Returns whether there were some.
    fn count_lost(&self) -> bool {
        let failed = std::mem::take(&mut *self.failed_writes());
        let unknown = failed.iter().filter(|write| write.is_tried).count();
        let mut lost = self.disk.0.lost();
        lost.failed += (failed.len() - unknown) as u64;
        lost.unknown += unknown as u64;
        !failed.is_empty()
    }

    /// The guest has reset the disk, and nothing is in flight.
    fn forget_requests(&self) {
        // Until the end, or the operator could begin another attempt that never has a result.
        let mut waits = self.tracker.failed_io();
        let has_lost = self.count_lost();
        if let Some(failures) = self.failures.get() {
            if has_lost && self.disk.0.options.write_errors == WriteErrors::Pause {
                // Before the VM can continue: whoever ends it then has to find this.
                failures.disk_lost_requests();
            }
            if waits.is_some() {
                failures.disk_continues();
            }
        }
        *waits = None;
    }

    fn report(&self, text: String) {
        if let Some(failures) = self.failures.get() {
            failures.report_disk_error(text);
        }
    }

    /// Tells the operator again that the disk needs attention.
    fn report_lost_data(&self) {
        if let Some(error) = self.disk.flush_error() {
            self.report(format!("an earlier flush of the disk has failed: {error}"));
        }
    }

    /// Does everything for a request, except that the guest does not see it yet.
    fn execute(&self, io: &mut IoInFlight, durable: bool, buffer: &mut Buffer) -> End {
        let steps = io.steps();
        let (request, file) = io.parts();
        let id = request.id();
        let mut failed = self.failed_writes();
        if let Some(write) = failed.iter_mut().find(|write| write.id == id) {
            write.is_tried = true;
        }
        drop(failed);
        let task = Task {
            file: file.as_fd(),
            durable,
            steps: &steps,
            buffer,
        };
        let result = self.process(request, task);
        let (status, done) = match result {
            Ok(Success::Done(done)) => (Status::Ok, done),
            Ok(Success::NeedsFlush) => {
                self.has_result(id);
                return End::NeedsFlush;
            }
            Err(Problem::Interrupted) => return End::PutBack,
            Err(Problem::Refused(status)) => (status, 0),
            Err(Problem::NotDurable) => {
                self.report_lost_data();
                (Status::IoError, 0)
            }
            Err(Problem::Host {
                operation,
                error,
                done,
            }) => {
                let text = format!("cannot {operation} the disk: {error}");
                if operation == Operation::Write
                    && let Some(cause) = WaitCause::of(&error)
                    && self.disk.0.options.write_errors != WriteErrors::Report
                {
                    // Before the request goes back, or it would be taken again at once.
                    let mut failed = self.tracker.failed_io();
                    let since = failed.as_ref().map_or_else(Instant::now, |f| f.since);
                    let error = text.clone();
                    *failed = Some(FailedIo { since, error });
                    // It can have failed before. It stays in the list meanwhile, or another request
                    // could find that nothing has failed.
                    let mut failed = self.failed_writes();
                    failed.retain(|write| write.id != id);
                    let is_tried = false;
                    failed.push(FailedWrite { id, is_tried });
                    drop(failed);
                    if let Some(failures) = self.failures.get() {
                        failures.report_waiting_disk(text, cause);
                        if self.disk.0.options.write_errors == WriteErrors::Pause {
                            failures.pause_for_disk();
                        }
                    }
                    return End::PutBack;
                }
                self.report(text);
                (Status::IoError, done)
            }
        };
        self.has_result(id);
        End::Finished(reply(request, status, done))
    }

    /// The request does not have to be written any more. If all that had failed have a result now, the
    /// disk works. Another request, for example to read, says nothing about them.
    fn has_result(&self, id: RequestId) {
        let mut failed = self.failed_writes();
        failed.retain(|write| write.id != id);
        if failed.is_empty()
            && self.disk.0.options.write_errors == WriteErrors::Pause
            && let Some(failures) = self.failures.get()
        {
            failures.disk_works();
        }
    }

    /// Executes a request.
    fn process(&self, request: &mut Request, mut task: Task<'_>) -> Result<Success, Problem> {
        let mut header = [0; HEADER_LEN as usize];
        request.read(0, &mut header).ok_or(INVALID)?;
        let header = u128::from_le_bytes(header);
        let (kind, sector) = (header as u32, (header >> 64) as u64);
        let out_len = request.readable_len() - HEADER_LEN;
        // The device thread has checked that there is a place for the status.
        let in_len = request.writable_len() - 1;
        let options = &self.disk.0.options;
        match kind {
            kind::READ => {
                let extent = self.extent(sector, in_len)?;
                self.read(request, extent, task)?;
                Ok(Success::Done(extent.len))
            }
            kind::WRITE => {
                self.check_writable()?;
                let extent = self.extent(sector, out_len)?;
                self.check_durable(task.durable)?;
                let durable = task.durable;
                self.write(request, extent, task)?;
                Ok(Success::of_change(durable))
            }
            // Nothing was written, and an error could only be about somebody else.
            kind::FLUSH if options.read_only => Ok(Success::Done(0)),
            kind::FLUSH => Ok(Success::NeedsFlush),
            kind::GET_ID => {
                let mut id = [0; ID_LEN];
                id[..options.id.len()].copy_from_slice(options.id.as_bytes());
                let len = in_len.min(ID_LEN as u64);
                request.write(0, &id[..len as usize]).ok_or(INVALID)?;
                Ok(Success::Done(len))
            }
            kind::DISCARD if options.discard || options.read_only => {
                self.check_writable()?;
                let mut done = 0;
                for (extent, _) in self.ranges(request, MAX_DISCARD_RANGES, 0)? {
                    // As in `transfer`.
                    if done >= MAX_STEP && !task.steps.continues() {
                        return Err(Problem::Interrupted);
                    }
                    done += extent.len;
                    let storage = &*self.disk.0.storage;
                    let result = storage.discard(task.file, extent.position, extent.len);
                    // Also after an error, which does not tell what the host has done.
                    self.disk.0.writes().discarded(extent.position, extent.len);
                    if !result.map_err(|e| Operation::Discard.failed(e))? {
                        return Err(UNSUPPORTED);
                    }
                }
                Ok(Success::Done(0))
            }
            kind::WRITE_ZEROES => {
                self.check_writable()?;
                let ranges = self.ranges(request, MAX_ZERO_RANGES, UNMAP)?;
                self.check_durable(task.durable)?;
                for (extent, unmap) in ranges {
                    self.zero(extent, unmap && options.discard, &mut task)?;
                }
                Ok(Success::of_change(task.durable))
            }
            _ => Err(UNSUPPORTED),
        }
    }

    /// Whether a flush has failed.
    fn has_lost_data(&self) -> bool {
        self.disk.flush_error().is_some()
    }

    /// Nothing that has to be durable at once begins after a failed flush.
    fn check_durable(&self, durable: bool) -> Result<(), Problem> {
        if durable && self.has_lost_data() {
            return Err(Problem::NotDurable);
        }
        Ok(())
    }

    fn check_writable(&self) -> Result<(), Problem> {
        if self.disk.0.options.read_only {
            return Err(INVALID);
        }
        Ok(())
    }

    /// Checks what a request wants to access (S-J2).
    fn extent(&self, sector: u64, len: u64) -> Result<Extent, Problem> {
        let block = u64::from(self.disk.0.options.logical_block);
        let position = sector.checked_mul(SECTOR).ok_or(INVALID)?;
        let left = self.disk.size().checked_sub(position).ok_or(INVALID)?;
        if len > left || !position.is_multiple_of(block) || !len.is_multiple_of(block) {
            return Err(INVALID);
        }
        Ok(Extent { position, len })
    }

    /// Reads the ranges of DISCARD or WRITE_ZEROES, and whether each may be unmapped. All of
    /// them are checked before the first one is used.
    fn ranges(
        &self,
        request: &Request,
        max: u32,
        flags: u32,
    ) -> Result<impl Iterator<Item = (Extent, bool)> + use<>, Problem> {
        let mut bytes = [0; RANGE_LEN * MAX_DISCARD_RANGES as usize];
        let len = request.readable_len() - HEADER_LEN;
        if !len.is_multiple_of(RANGE_LEN as u64) || len > u64::from(max) * RANGE_LEN as u64 {
            return Err(INVALID);
        }
        // Copied once, because the guest can change them.
        let bytes = &mut bytes[..len as usize];
        request.read(HEADER_LEN, bytes).ok_or(INVALID)?;
        let ranges = bytes.as_chunks::<RANGE_LEN>().0.iter().map(|range| {
            let range = u128::from_le_bytes(*range);
            // The first sector, the number of sectors, and the flags.
            (range as u64, (range >> 64) as u32, (range >> 96) as u32)
        });
        if ranges.clone().any(|(_, _, f)| f & !flags != 0) {
            return Err(UNSUPPORTED);
        }
        let ranges: Result<Vec<_>, _> = ranges
            .map(|(sector, count, flags)| {
                if count > MAX_RANGE_SECTORS {
                    return Err(INVALID);
                }
                let extent = self.extent(sector, u64::from(count) * SECTOR)?;
                Ok((extent, flags & UNMAP != 0))
            })
            .collect();
        // The host refuses a length of 0.
        Ok(ranges?.into_iter().filter(|(extent, _)| extent.len != 0))
    }

    fn read(&self, request: &mut Request, extent: Extent, task: Task<'_>) -> Result<(), Problem> {
        let storage = &*self.disk.0.storage;
        let Task { file, buffer, .. } = task;
        self.transfer(Operation::Read, extent, task.steps, |at, position, left| {
            let ranges = request.kernel_writes(at, left, MAX_KERNEL_RANGES);
            let ranges = ranges.expect("the length was checked");
            if self.is_aligned(ranges.ranges()) {
                // SAFETY: the ranges are RAM of the request, which exists until this returns.
                return unsafe { storage.read(file, ranges.ranges(), position) };
            }
            let buffer = buffer.get()?;
            let len = left.min(Buffer::LEN as u64) as usize;
            let range = range(&mut buffer[..len]);
            // SAFETY: the range belongs to `buffer`.
            let count = unsafe { storage.read(file, &[range], position) }?;
            // Only what was read now. The rest can be from another request.
            let written = request.write(at, &buffer[..count.min(len)]);
            written.expect("the length was checked");
            Ok(count)
        })
    }

    fn write(&self, request: &Request, extent: Extent, task: Task<'_>) -> Result<(), Problem> {
        let storage = &*self.disk.0.storage;
        let Task { file, buffer, .. } = task;
        let step = |at, position, left: u64| {
            let at = HEADER_LEN + at;
            let ranges = request.kernel_reads(at, left, MAX_KERNEL_RANGES);
            let ranges = ranges.expect("the length was checked");
            if self.is_aligned(ranges.ranges()) {
                // SAFETY: the ranges are RAM of the request, which exists until this returns.
                return unsafe { storage.write(file, ranges.ranges(), position) };
            }
            let buffer = buffer.get()?;
            let data = &mut buffer[..left.min(Buffer::LEN as u64) as usize];
            request.read(at, data).expect("the length was checked");
            // SAFETY: the range belongs to `buffer`.
            unsafe { storage.write(file, &[range(data)], position) }
        };
        self.disk.0.change(extent, || {
            self.transfer(Operation::Write, extent, task.steps, step)
        })
    }

    /// Makes a range zero, whatever the host supports.
    fn zero(&self, extent: Extent, unmap: bool, task: &mut Task<'_>) -> Result<(), Problem> {
        // The result is always zeros, so this is a write.
        self.disk
            .0
            .change(extent, || self.write_zeros(extent, unmap, task))
    }

    fn write_zeros(&self, extent: Extent, unmap: bool, task: &mut Task<'_>) -> Result<(), Problem> {
        let storage = &*self.disk.0.storage;
        let file = task.file;
        let failed = |e| Operation::Write.failed(e);
        let is_zero = storage.zero(file, extent.position, extent.len, unmap);
        if is_zero.map_err(failed)? {
            return Ok(());
        }
        let buffer = task.buffer.get().map_err(failed)?;
        buffer.fill(0);
        self.transfer(Operation::Write, extent, task.steps, |_, position, left| {
            let zeros = &mut buffer[..left.min(Buffer::LEN as u64) as usize];
            // SAFETY: the range belongs to `buffer`.
            unsafe { storage.write(file, &[range(zeros)], position) }
        })
    }

    /// Calls `step` until everything is done. It gets the number of bytes that are done, the
    /// position on the disk and how much to do at most, and returns how much it did.
    ///
    /// The first [`MAX_STEP`] bytes never wait, so that requests up to this length end however
    /// often the device stops, except that one that needs a flush can go back before the flush.
    fn transfer(
        &self,
        operation: Operation,
        extent: Extent,
        steps: &Steps,
        mut step: impl FnMut(u64, u64, u64) -> io::Result<usize>,
    ) -> Result<(), Problem> {
        let unit = u64::from(self.disk.0.alignment.offset);
        let mut done = 0;
        while done < extent.len {
            if done >= MAX_STEP && !steps.continues() {
                return Err(Problem::Interrupted);
            }
            let failed = |error| Problem::Host {
                operation,
                error,
                // The guest gets nothing from a write.
                done: if operation == Operation::Read {
                    done
                } else {
                    0
                },
            };
            let len = (extent.len - done).min(MAX_STEP);
            let count = step(done, extent.position + done, len).map_err(failed)?;
            let count = (count as u64).min(len);
            // The next step must be aligned too, so it repeats a part of a block.
            let whole = count - count % unit;
            if whole == 0 {
                // No progress, and no reason.
                let kind = match operation {
                    Operation::Read => io::ErrorKind::UnexpectedEof,
                    _ => io::ErrorKind::WriteZero,
                };
                return Err(failed(kind.into()));
            }
            done += whole;
        }
        Ok(())
    }

    /// Whether the host can use this memory directly.
    fn is_aligned(&self, ranges: &[libc::iovec]) -> bool {
        let Alignment { memory, offset } = self.disk.0.alignment;
        ranges.iter().all(|range| {
            (range.iov_base as usize).is_multiple_of(memory as usize)
                && range.iov_len.is_multiple_of(offset as usize)
        })
    }
}

impl Work for DiskIo {
    fn execute(&self, io: &mut IoInFlight, durable: bool, buffer: &mut Buffer) -> End {
        self.execute(io, durable, buffer)
    }

    fn flush(&self) -> Result<(), String> {
        self.disk.flush().map_err(|FlushFailure { error, is_new }| {
            match is_new {
                true => self.report(format!("cannot {} the disk: {error}", Operation::Flush)),
                false => self.report_lost_data(),
            }
            error
        })
    }

    fn record_content(&self, buffer: &mut Buffer, most: Duration, is_canceled: &dyn Fn() -> bool) {
        let end = Instant::now() + MAX_RECORDING.min(most);
        let disk = &*self.disk.0;
        if disk.loses_discarded() && self.disk.flush_error().is_some() {
            // The host can have lost every write, also a later one. Then the place is discarded
            // again.
            disk.writes().discarded(0, u64::MAX);
        }
        let reading = disk
            .writes()
            .choose(self.disk.size(), disk.loses_discarded());
        let blocks = reading.record(buffer, end, is_canceled, &mut |position, buffer| {
            disk.read_content(position, buffer)
        });
        disk.writes().set_recorded(&reading, blocks);
    }

    fn reply(&self, io: &IoInFlight, is_durable: bool) -> u32 {
        let status = if is_durable {
            Status::Ok
        } else {
            Status::IoError
        };
        reply(io.request(), status, 0)
    }

    fn thread_is_free(&self) {
        self.signal.send();
    }
}

/// Most ranges for one system call (`IOV_MAX`).
const MAX_KERNEL_RANGES: usize = 1024;

/// Memory of the VMM for a system call.
fn range(bytes: &mut [u8]) -> libc::iovec {
    libc::iovec {
        iov_base: bytes.as_mut_ptr().cast(),
        iov_len: bytes.len(),
    }
}

/// Tells the guest that the host could not execute a request, which has a place for that. Returns the
/// length for the guest.
pub(super) fn reply_error(request: &Request) -> u32 {
    reply(request, Status::IoError, 0)
}

/// Writes the status, which is the last byte. Returns the length for the guest: only what was
/// written without a gap.
fn reply(request: &Request, status: Status, done: u64) -> u32 {
    let last = request.writable_len() - 1;
    let written = request.write(last, &[status as u8]);
    written.expect("the last byte exists");
    let len = if done == last { done + 1 } else { done };
    // The queue returns no longer requests to the device.
    u32::try_from(len).unwrap_or(u32::MAX)
}

/// The device of a disk in one VM.
struct Blk {
    io: Arc<DiskIo>,
    pool: Pool,
    tracker: IoTracker,
    budget: Arc<DataBudget>,
    /// The guest does not know flushes.
    durable: bool,
    /// What the disk remembers from before the VM was restored. It gets it only when the state of
    /// all devices was good, so that wrong data leave nothing behind.
    restored: Option<DiskState>,
}

impl Blk {
    fn new(disk: Disk, signal: Signal, tracker: IoTracker, threads: usize) -> io::Result<Self> {
        let io = Arc::new(DiskIo {
            disk,
            signal: signal.clone(),
            tracker: tracker.clone(),
            failures: OnceLock::new(),
            failed_writes: Mutex::default(),
        });
        let file = io.disk.0.file.as_fd();
        let pool = Pool::new(threads, file, Arc::clone(&io) as _, tracker.keep_vm())?;
        Ok(Self {
            io,
            pool,
            tracker,
            // The number of threads limits the requests, and their data stays in the RAM of the
            // guest. So nothing ever waits.
            budget: DataBudget::new(u64::MAX, move || signal.send()),
            durable: true,
            restored: None,
        })
    }

    /// Begins a request, or returns its end if there is nothing to do.
    fn begin(&self, request: Request, is_too_long: bool) -> Result<Option<Completion>, Fault> {
        if request.writable_len() == 0 {
            return Err(Fault::Driver("a disk request has no place for the status"));
        }
        if is_too_long {
            // It can have failed before: the guest can change a request that waits.
            self.io.has_result(request.id());
            let len = reply(&request, Status::IoError, 0);
            return Ok(Some(request.finish(Written::Ranges(&[]), len)));
        }
        let io = self.tracker.begin(request, &self.io.disk.0.file);
        self.pool.start(Job::Request {
            io,
            durable: self.durable,
        });
        #[cfg(test)]
        self.io.disk.0.storage.request_begun();
        Ok(None)
    }
}

impl Backend for Blk {
    fn queue_limits(&self, _: usize) -> QueueLimits {
        QueueLimits {
            // The length for the guest has 32 bits. Firmware sends requests of 1 GiB (S-W4).
            max_request: u32::MAX.into(),
            budget: Arc::clone(&self.budget),
        }
    }

    fn connect(&mut self, failures: &FailureReporter) {
        let _ = self.io.failures.set(failures.clone());
        if let Some(state) = self.restored.take() {
            let DiskState {
                id: _,
                flush_error,
                content,
            } = state;
            let disk = &self.io.disk;
            disk.0.writes().restore(*content, disk.size());
            if let Some(error) = flush_error {
                disk.set_flush_error(error);
                self.io.report_lost_data();
            }
        }
    }

    fn start(&mut self, features: u64, _: &mut SlowOperations) -> io::Result<()> {
        self.durable = features & feature::FLUSH == 0;
        Ok(())
    }

    fn process(&mut self, queues: &mut Queues, batch: &mut Batch) -> Result<Turn, Fault> {
        let Some(queue) = queues.get(0) else {
            return Ok(Turn::Finished);
        };
        loop {
            queue.pause_notifications();
            loop {
                // The end of a request sends a signal, and so does `Disk::retry`. Until then
                // notifications are not needed.
                if self.io.waits() || !self.pool.has_free_thread() {
                    return Ok(Turn::Finished);
                }
                let (request, is_too_long) = match queue.take(batch)? {
                    Taken::Request(request) => (request, false),
                    Taken::TooLong(request) => (request, true),
                    Taken::Empty => break,
                    Taken::BatchLimit => return Ok(Turn::Again),
                    Taken::DataLimit | Taken::Stopped => return Ok(Turn::Finished),
                };
                if let Some(end) = self.begin(request, is_too_long)? {
                    queue.complete([end])?;
                }
            }
            if !queue.resume_notifications()? {
                return Ok(Turn::Finished);
            }
        }
    }

    fn stop(&mut self, _: &mut Queues, _: bool) -> Result<(), Fault> {
        // Each request that was taken is I/O already.
        Ok(())
    }

    /// Whether the guest knows flushes does not matter. The driver before a reset can have been
    /// another one.
    fn flush(&mut self, done: FlushCompletion) {
        // After a failure, the host cannot say any more what is durable. The saved state tells
        // that, and the new VM continues with it (S-J3).
        let has_nothing = self.io.disk.0.options.read_only || self.io.has_lost_data();
        let work = self.tracker.begin_host_work();
        let flush = Flush { work, done };
        self.pool.start(match has_nothing {
            true => Job::Record(flush),
            false => Job::Flush(flush),
        });
    }

    fn give_up_waiting(&mut self) {
        self.pool.put_back_waiting();
    }

    #[cfg(test)]
    fn waiting_for_flush(&self) -> usize {
        self.pool.waiting_for_flush()
    }

    fn check_content(&self) -> Result<Option<RecordedContent>, DeviceNotRestored> {
        let state = self.restored.as_ref();
        state
            .map(|state| self.io.disk.check_content(state))
            .transpose()
    }

    fn reset(&mut self) {
        self.durable = true;
        self.io.forget_requests();
    }

    fn state(&self) -> Option<BackendState> {
        Some(BackendState::Disk(self.io.disk.state()))
    }

    fn check_state(
        &self,
        registers: &RegistersState,
        state: &BackendState,
    ) -> Result<(), DeviceNotRestored> {
        match state {
            BackendState::Disk(state) => self.io.disk.check_state(registers, state),
            _ => Err(DeviceNotRestored::OtherKind),
        }
    }

    fn set_state(
        &mut self,
        _: &RegistersState,
        state: &BackendState,
    ) -> Result<(), DeviceNotRestored> {
        if let BackendState::Disk(state) = state {
            self.restored = Some(state.clone());
        }
        Ok(())
    }
}
