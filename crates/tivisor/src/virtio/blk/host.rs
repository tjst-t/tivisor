//! Files and block devices of the host as disks (S-J1, S-J3, S-J4).

use std::ffi::CStr;
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd};

use tivisor_common::open_file;

use super::pool::{Buffer, Storage};
use super::{DiskError, DiskOptions};
use crate::received;
use crate::seccomp::{Allowed, Argument};

fn check(result: libc::c_int) -> io::Result<()> {
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Repeats a call that a signal has interrupted.
fn repeat<T>(mut call: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    loop {
        match call() {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            result => return result,
        }
    }
}

/// A position or length. All of them were compared with the size of the disk, which the host
/// has as the same type.
fn offset(value: u64) -> io::Result<libc::off_t> {
    value
        .try_into()
        .map_err(|_| io::ErrorKind::InvalidInput.into())
}

/// `_IO(0x12, 119)` in `linux/fs.h`.
const BLKDISCARD: libc::Ioctl = 0x1277;

/// The system calls for the operations below, only on this file.
pub(super) fn allowed(file: BorrowedFd<'_>) -> Allowed {
    let file = file.as_raw_fd();
    let mut allowed = Allowed::common().always();
    for call in [
        libc::SYS_preadv2,
        libc::SYS_pwritev2,
        libc::SYS_fdatasync,
        libc::SYS_fallocate,
    ] {
        allowed.add_for_file(call, file);
    }
    let conditions = [
        Argument::Is(0, file as u32),
        Argument::Is(1, BLKDISCARD as u32),
    ];
    allowed.add(libc::SYS_ioctl, conditions);
    allowed
}

/// The real operations, on a descriptor with `O_DIRECT`.
#[derive(Debug)]
pub(super) struct HostFile {
    pub(super) is_block_device: bool,
}

impl HostFile {
    /// Returns false if the host does not support this mode.
    fn allocate(
        file: BorrowedFd<'_>,
        mode: libc::c_int,
        position: u64,
        len: u64,
    ) -> io::Result<bool> {
        let (position, len) = (offset(position)?, offset(len)?);
        let mode = mode | libc::FALLOC_FL_KEEP_SIZE;
        // SAFETY: the call has no memory operand.
        let result =
            repeat(|| check(unsafe { libc::fallocate(file.as_raw_fd(), mode, position, len) }));
        supported(result)
    }
}

fn supported(result: io::Result<()>) -> io::Result<bool> {
    match result {
        Ok(()) => Ok(true),
        Err(e) if e.raw_os_error() == Some(libc::EOPNOTSUPP) => Ok(false),
        Err(e) => Err(e),
    }
}

impl Storage for HostFile {
    unsafe fn read(
        &self,
        file: BorrowedFd<'_>,
        ranges: &[libc::iovec],
        position: u64,
    ) -> io::Result<usize> {
        let position = offset(position)?;
        repeat(|| {
            // SAFETY: the caller guarantees that the ranges are valid for writes.
            let count = unsafe {
                libc::preadv2(
                    file.as_raw_fd(),
                    ranges.as_ptr(),
                    ranges.len() as libc::c_int,
                    position,
                    0,
                )
            };
            usize::try_from(count).map_err(|_| io::Error::last_os_error())
        })
    }

    unsafe fn write(
        &self,
        file: BorrowedFd<'_>,
        ranges: &[libc::iovec],
        position: u64,
    ) -> io::Result<usize> {
        let position = offset(position)?;
        repeat(|| {
            // SAFETY: the caller guarantees that the ranges are valid for reads.
            let count = unsafe {
                libc::pwritev2(
                    file.as_raw_fd(),
                    ranges.as_ptr(),
                    ranges.len() as libc::c_int,
                    position,
                    0,
                )
            };
            usize::try_from(count).map_err(|_| io::Error::last_os_error())
        })
    }

    fn flush(&self, file: BorrowedFd<'_>) -> io::Result<()> {
        // Not repeated after any error: the host reports a lost write only once, so a second
        // call could succeed although the data is gone (S-J3).
        // SAFETY: the call has no memory operand.
        check(unsafe { libc::fdatasync(file.as_raw_fd()) })
    }

    fn zero(&self, file: BorrowedFd<'_>, position: u64, len: u64, unmap: bool) -> io::Result<bool> {
        // Both modes guarantee zeros, for files and for block devices.
        Ok(
            unmap && Self::allocate(file, libc::FALLOC_FL_PUNCH_HOLE, position, len)?
                || Self::allocate(file, libc::FALLOC_FL_ZERO_RANGE, position, len)?,
        )
    }

    fn loses_discarded(&self) -> bool {
        // A hole in a file reads as zeros.
        self.is_block_device
    }

    fn discard(&self, file: BorrowedFd<'_>, position: u64, len: u64) -> io::Result<bool> {
        if !self.is_block_device {
            return Self::allocate(file, libc::FALLOC_FL_PUNCH_HOLE, position, len);
        }
        let range = [position, len];
        // SAFETY: the kernel only reads the two numbers.
        let result =
            repeat(|| check(unsafe { libc::ioctl(file.as_raw_fd(), BLKDISCARD, range.as_ptr()) }));
        supported(result)
    }
}

/// What direct I/O on a file needs (S-J4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Alignment {
    /// Of the addresses in memory.
    pub(crate) memory: u32,
    /// Of the position in the file, and of the length of each buffer.
    pub(crate) offset: u32,
}

/// What was found out about a file.
pub(super) struct Checked {
    pub(super) storage: HostFile,
    /// Bytes.
    pub(super) size: u64,
    pub(super) alignment: Alignment,
}

/// Checks whether a file can be a disk with these options.
pub(super) fn examine(file: BorrowedFd<'_>, options: &DiskOptions) -> Result<Checked, DiskError> {
    let flags = received::flags(file)?;
    if flags & libc::O_DIRECT == 0 {
        return Err(DiskError::NotDirect);
    }
    check_flags(flags, options.read_only)?;
    let is_block_device = is_block_device(file)?;
    let size = size(file)?;
    // A size of 0 would make the tests below meaningless.
    super::sectors(size, options.logical_block)?;
    let storage = HostFile { is_block_device };
    let alignment = match known_alignment(file)? {
        Some(alignment) => alignment,
        None => find_alignment(&storage, file, size)?,
    };
    check_alignment(alignment, options.logical_block)?;
    Ok(Checked {
        storage,
        size,
        alignment,
    })
}

fn check_flags(flags: libc::c_int, read_only: bool) -> Result<(), DiskError> {
    // The host would ignore the positions of all writes.
    if flags & libc::O_APPEND != 0 {
        return Err(DiskError::Appends);
    }
    let access = if read_only {
        libc::O_RDONLY
    } else {
        libc::O_RDWR
    };
    // This also refuses descriptors that only name a file (`O_PATH`).
    if flags & (libc::O_ACCMODE | libc::O_PATH) != access {
        return Err(DiskError::Access { read_only });
    }
    Ok(())
}

fn is_block_device(file: BorrowedFd<'_>) -> Result<bool, DiskError> {
    has_block_device(&open_file::status(&file)?)
}

/// Whether this is a block device, and not a regular file. Nothing else can be a disk.
fn has_block_device(status: &libc::stat) -> Result<bool, DiskError> {
    match status.st_mode & libc::S_IFMT {
        libc::S_IFREG => Ok(false),
        libc::S_IFBLK => Ok(true),
        _ => Err(DiskError::NotADisk),
    }
}

/// Does for a file that somebody else has opened what [`examine`] and all other VMs depend on:
/// `O_DIRECT` and the lock.
///
/// `before_change` is called right before each of them, and its error ends this. Nothing that can take
/// long is between the two. So this uses the flags from [`check_received`] and does not read them again.
pub(super) fn prepare<E: From<DiskError>>(
    file: BorrowedFd<'_>,
    flags: libc::c_int,
    read_only: bool,
    mut before_change: impl FnMut() -> Result<(), E>,
) -> Result<(), E> {
    before_change()?;
    received::add_flag(file, flags, libc::O_DIRECT).map_err(|e| match e.raw_os_error() {
        Some(libc::EINVAL) => DiskError::NoDirectIo,
        _ => DiskError::Host(e),
    })?;
    before_change()?;
    Ok(lock(file, read_only)?)
}

/// A file that somebody else has opened, and that can be a disk.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ReceivedFile {
    pub(crate) flags: libc::c_int,
    pub(crate) identity: FileIdentity,
}

/// Checks the kind of a file that somebody else has opened, and how. This changes nothing.
pub(super) fn check_received(
    file: BorrowedFd<'_>,
    read_only: bool,
) -> Result<ReceivedFile, DiskError> {
    let flags = received::flags(file)?;
    if flags & libc::O_PATH != 0 {
        return Err(DiskError::OnlyAName);
    }
    let status = open_file::status(&file)?;
    has_block_device(&status)?;
    check_flags(flags, read_only)?;
    Ok(ReceivedFile {
        flags,
        identity: identity_of(&status),
    })
}

/// Locks the file for as long as it is open, also by I/O that is still in flight. Only
/// programs that ask for such a lock too notice it (S-J6). If the same open file has such a lock
/// already, it gets this one instead.
pub(super) fn lock(file: BorrowedFd<'_>, read_only: bool) -> Result<(), DiskError> {
    // SAFETY: all bytes of this structure can be zero. It then covers the whole file.
    let mut lock: libc::flock = unsafe { std::mem::zeroed() };
    lock.l_type = if read_only {
        libc::F_RDLCK
    } else {
        libc::F_WRLCK
    } as libc::c_short;
    // SAFETY: the kernel only reads the structure.
    let result = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_OFD_SETLK, &lock) };
    check(result).map_err(|e| match e.raw_os_error() {
        Some(libc::EAGAIN | libc::EACCES) => DiskError::InUse { read_only },
        _ => DiskError::Lock(e),
    })
}

/// What two descriptors of the same file or block device have in common, however it was opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileIdentity {
    is_block_device: bool,
    /// The device itself, or the one with the file.
    device: u64,
    /// 0 for a block device.
    inode: u64,
}

pub(super) fn identity(file: BorrowedFd<'_>) -> io::Result<FileIdentity> {
    open_file::status(&file).map(|status| identity_of(&status))
}

fn identity_of(status: &libc::stat) -> FileIdentity {
    let (is_block_device, device, inode) = match status.st_mode & libc::S_IFMT {
        // One device can have more than one name.
        libc::S_IFBLK => (true, status.st_rdev, 0),
        _ => {
            let (device, inode) = open_file::identity(status);
            (false, device, inode)
        }
    };
    FileIdentity {
        is_block_device,
        device,
        inode,
    }
}

pub(super) fn check_alignment(alignment: Alignment, logical_block: u32) -> Result<(), DiskError> {
    let Alignment { memory, offset } = alignment;
    if memory == 0 || offset == 0 {
        return Err(DiskError::NoDirectIo);
    }
    if offset > logical_block || memory > Buffer::ALIGNMENT {
        return Err(DiskError::Alignment {
            memory,
            offset,
            logical_block,
        });
    }
    Ok(())
}

/// What the host says about direct I/O with this file. `None` if it says nothing.
fn known_alignment(file: BorrowedFd<'_>) -> io::Result<Option<Alignment>> {
    known_alignment_with(|path| {
        let path = path.map_or(std::ptr::null(), CStr::as_ptr);
        // SAFETY: all bytes of this structure can be zero.
        let mut status: libc::statx = unsafe { std::mem::zeroed() };
        // SAFETY: the path is missing or an empty string, and the kernel writes only the structure.
        let result = unsafe {
            libc::statx(
                file.as_raw_fd(),
                path,
                libc::AT_EMPTY_PATH,
                libc::STATX_DIOALIGN,
                &mut status,
            )
        };
        check(result).map(|()| status)
    })
}

/// `ask` is `statx` for the file, with or without a path.
pub(super) fn known_alignment_with(
    mut ask: impl FnMut(Option<&CStr>) -> io::Result<libc::statx>,
) -> io::Result<Option<Alignment>> {
    // A path could name any file. So the thread `hotplug-check` may only call this without one. That is
    // enough on a supported host: otherwise the checks in a restricted process would fail.
    let status = match ask(None) {
        Err(e) if e.raw_os_error() == Some(libc::EFAULT) => ask(Some(c"")),
        result => result,
    }?;
    let is_known = status.stx_mask & libc::STATX_DIOALIGN != 0;
    Ok(is_known.then_some(Alignment {
        memory: status.stx_dio_mem_align,
        offset: status.stx_dio_offset_align,
    }))
}

/// Bytes of a file or block device.
pub(super) fn size(file: BorrowedFd<'_>) -> io::Result<u64> {
    // The position of the descriptor is not used for anything.
    // SAFETY: the call has no memory operand.
    let size = unsafe { libc::lseek(file.as_raw_fd(), 0, libc::SEEK_END) };
    size.try_into().map_err(|_| io::Error::last_os_error())
}

/// Finds the alignment with reads, for file systems that do not tell it.
pub(super) fn find_alignment(
    storage: &dyn Storage,
    file: BorrowedFd<'_>,
    size: u64,
) -> Result<Alignment, DiskError> {
    let mut buffer = Buffer::new();
    let buffer = buffer.get()?;
    let mut refused = None;
    for len in [512, 1024, 2048, Buffer::ALIGNMENT] {
        // As many bytes after the beginning as possible without a larger alignment. A smaller
        // one in memory may be possible, but nobody can be sure of it.
        let bytes = &mut buffer[len as usize..][..len as usize];
        let range = libc::iovec {
            iov_base: bytes.as_mut_ptr().cast(),
            iov_len: bytes.len(),
        };
        let position = if size >= u64::from(len) * 2 {
            u64::from(len)
        } else {
            0
        };
        // SAFETY: the range belongs to `buffer`.
        match unsafe { storage.read(file, &[range], position) } {
            Ok(_) => {
                return Ok(Alignment {
                    memory: len,
                    offset: len,
                });
            }
            Err(e) if e.raw_os_error() == Some(libc::EINVAL) => refused = Some(e),
            Err(e) => return Err(e.into()),
        }
    }
    Err(refused.map_or(DiskError::NoDirectIo, DiskError::AlignmentUnknown))
}
