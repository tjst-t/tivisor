//! The RAM of a saved VM, in a file of its own (S-L1, S-L2).
//!
//! `docs/spec/01-vm-execution/04-saved-state.md` describes the format. The file has a header and
//! then each range of RAM, page by page at a place that follows from the address. Pages with only
//! zeros are holes.
//!
//! Nothing here accesses RAM through a reference, so changes at the same time do no harm. The
//! pages are then a mix of several moments, so all vCPUs and devices have to be stopped.

use std::fmt;
use std::fs::File;
use std::io;
use std::ops::Range;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;

use super::SavedId;
use super::format::crc32;
use crate::memory::GuestMemory;
use crate::range_map::AddressRange;

const MAGIC: [u8; 8] = *b"TVRAM\0\0\0";
/// Changes whenever anything in the file changes.
const VERSION: u32 = 1;
/// The header has a page for itself.
const HEADER_LEN: usize = PAGE;
const CHECKSUM_AT: usize = HEADER_LEN - 4;
/// More would not fit in the header. No VM has so many.
const MAX_RANGES: usize = 32;

const PAGE: usize = 4096;
/// Places in the file and guest addresses have the same position in a block of this size.
const BLOCK: u64 = 2 << 20;
/// How much is copied between two checks for a request to end.
const CHUNK: usize = 1 << 20;
/// How much is written before waiting for the disk. The kernel would otherwise collect a lot of
/// it, and nobody could end the wait for that.
const SYNC_AFTER: u64 = 64 << 20;

/// Why the RAM was not written or read.
#[derive(Debug)]
#[non_exhaustive]
pub enum RamFileError {
    /// The file could not be read or written.
    Io(io::Error),
    /// The operation was canceled.
    Canceled,
    /// The file is no file with RAM.
    NotRamFile,
    /// Writing the file has not been finished.
    Unfinished,
    /// The format has another version.
    Version {
        /// The version in the file.
        found: u32,
        /// The only version that can be read.
        supported: u32,
    },
    /// The header was damaged.
    Checksum,
    /// The file belongs to another saved state.
    OtherState {
        /// The ID in the file.
        found: SavedId,
        /// The ID in the state.
        expected: SavedId,
    },
    /// The RAM has other addresses than the VM.
    OtherRanges,
    /// The file has the wrong length.
    Length {
        /// Its length.
        found: u64,
        /// The length for the RAM of this VM.
        expected: u64,
    },
}

impl fmt::Display for RamFileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "cannot access the file with the RAM: {e}"),
            Self::Canceled => write!(f, "copying the RAM was canceled"),
            Self::NotRamFile => write!(f, "this is not a file with the RAM of a TiVisor VM"),
            Self::Unfinished => write!(f, "the file with the RAM was not written completely"),
            Self::Version { found, supported } => write!(
                f,
                "the file with the RAM has version {found} of the format, but only version \
                 {supported} is supported"
            ),
            Self::Checksum => write!(f, "the header of the file with the RAM is damaged"),
            Self::OtherState { found, expected } => write!(
                f,
                "the file with the RAM belongs to the saved state {found}, not to {expected}"
            ),
            Self::OtherRanges => write!(
                f,
                "the RAM in the file has other addresses than the RAM of this VM"
            ),
            Self::Length { found, expected } => write!(
                f,
                "the file with the RAM has {found} bytes instead of {expected}"
            ),
        }
    }
}

impl std::error::Error for RamFileError {}

impl From<io::Error> for RamFileError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

/// Where a range of RAM is in the saved file.
struct Part {
    guest: AddressRange,
    start: u64,
}

/// What the file of a VM must look like. Everything follows from the addresses of the RAM, so
/// nothing in a file has to be trusted.
struct Layout {
    parts: Vec<Part>,
    /// The length of the file.
    len: u64,
}

impl Layout {
    fn new(ranges: impl IntoIterator<Item = AddressRange>) -> Result<Self, RamFileError> {
        let mut parts = Vec::new();
        let mut len = HEADER_LEN as u64;
        for guest in ranges {
            let position = guest.start() % BLOCK;
            let hole = (position + BLOCK - len % BLOCK) % BLOCK;
            let start = len + hole;
            // Offsets of files are signed.
            let end = start.checked_add(guest.len());
            len = end
                .filter(|&end| i64::try_from(end).is_ok())
                .ok_or_else(|| io::Error::from(io::ErrorKind::FileTooLarge))?;
            parts.push(Part { guest, start });
        }
        if parts.len() > MAX_RANGES {
            return Err(RamFileError::OtherRanges);
        }
        Ok(Self { parts, len })
    }

    fn header(&self, id: SavedId) -> [u8; HEADER_LEN] {
        let mut content = MAGIC.to_vec();
        content.extend(VERSION.to_le_bytes());
        content.extend((self.parts.len() as u32).to_le_bytes());
        content.extend(id.0);
        content.extend(self.len.to_le_bytes());
        for Part { guest, start } in &self.parts {
            for value in [guest.start(), guest.len(), *start] {
                content.extend(value.to_le_bytes());
            }
        }
        let mut header = [0; HEADER_LEN];
        header[..content.len()].copy_from_slice(&content);
        let checksum = crc32(&header[..CHECKSUM_AT]);
        header[CHECKSUM_AT..].copy_from_slice(&checksum.to_le_bytes());
        header
    }

    /// Checks that a file has exactly this layout, and the ID.
    fn check(&self, id: SavedId, file: &File) -> Result<(), RamFileError> {
        let expected = self.len;
        let found = file.metadata()?.len();
        if found < HEADER_LEN as u64 {
            return Err(RamFileError::Length { found, expected });
        }
        let mut header = [0; HEADER_LEN];
        file.read_exact_at(&mut header, 0)?;
        let number = |at: usize| {
            let bytes = header[at..at + 4].try_into().expect("there are 4 bytes");
            u32::from_le_bytes(bytes)
        };
        if header[..8] != MAGIC {
            return Err(if header == [0; HEADER_LEN] {
                RamFileError::Unfinished
            } else {
                RamFileError::NotRamFile
            });
        }
        if number(8) != VERSION {
            return Err(RamFileError::Version {
                found: number(8),
                supported: VERSION,
            });
        }
        if number(CHECKSUM_AT) != crc32(&header[..CHECKSUM_AT]) {
            return Err(RamFileError::Checksum);
        }
        let expected_id = id;
        let found_id = SavedId(header[16..32].try_into().expect("there are 16 bytes"));
        if found_id != expected_id {
            return Err(RamFileError::OtherState {
                found: found_id,
                expected: expected_id,
            });
        }
        if header != self.header(id) {
            return Err(RamFileError::OtherRanges);
        }
        if found != expected {
            return Err(RamFileError::Length { found, expected });
        }
        Ok(())
    }
}

/// Where RAM is written to. Tests let it fail.
trait Target {
    fn len(&self) -> io::Result<u64>;
    fn set_len(&self, len: u64) -> io::Result<()>;
    fn store(&self, data: &[u8], offset: u64) -> io::Result<()>;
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

/// Replaces the content of `file` by the RAM, and returns when it is on the disk.
///
/// All vCPUs and devices must be stopped, and the states of the devices must have been taken. It
/// ends early if `canceled` returns true. After a failure, the caller has to delete the content:
/// [`read_ram`] refuses it, except when only the last wait for the disk has failed.
///
/// Memory that the guest has never used is not allocated by this.
#[cfg_attr(not(test), expect(dead_code, reason = "used when VMs can be saved"))]
pub(crate) fn write_ram(
    ram: &GuestMemory,
    id: SavedId,
    file: &File,
    canceled: &dyn Fn() -> bool,
) -> Result<(), RamFileError> {
    write_to(ram, id, file, canceled)
}

fn write_to(
    ram: &GuestMemory,
    id: SavedId,
    target: &impl Target,
    canceled: &dyn Fn() -> bool,
) -> Result<(), RamFileError> {
    let (memory, ranges) = ram.file();
    let layout = Layout::new(ranges.iter().map(|&(guest, _)| guest))?;
    // The rest relies on holes, so nothing may be left of an old file.
    target.set_len(0)?;
    target.set_len(layout.len)?;

    let mut buffer = vec![0; CHUNK];
    let mut waiting = 0;
    for (part, &(guest, offset)) in layout.parts.iter().zip(&ranges) {
        copy_chunks(memory, offset..offset + guest.len(), canceled, |chunk| {
            // Not through the mapping, because that would allocate each unused page that is read.
            // There should be none here, but the kernel may report holes as data.
            let data = &mut buffer[..(chunk.end - chunk.start) as usize];
            memory.read_exact_at(data, chunk.start)?;
            let to = part.start + (chunk.start - offset);
            for run in used_pages(data) {
                target.store(&data[run.clone()], to + run.start as u64)?;
                waiting += run.len() as u64;
            }
            if waiting >= SYNC_AFTER {
                target.sync()?;
                waiting = 0;
            }
            Ok(())
        })?;
    }
    if canceled() {
        return Err(RamFileError::Canceled);
    }
    // A file that was opened for appending has everything at the wrong place.
    let (found, expected) = (target.len()?, layout.len);
    if found != expected {
        return Err(RamFileError::Length { found, expected });
    }
    // The header comes last, so that a file without all of the RAM has none.
    target.sync()?;
    target.store(&layout.header(id), 0)?;
    target.sync()?;
    Ok(())
}

/// Copies the RAM of a saved VM from `file` to `ram`, which must still have only zeros.
///
/// `id` is that of the saved state. After a failure, the RAM may have a part of the content, and
/// the VM must not be used.
#[cfg_attr(not(test), expect(dead_code, reason = "used when VMs can be saved"))]
pub(crate) fn read_ram(
    ram: &GuestMemory,
    id: SavedId,
    file: &File,
    canceled: &dyn Fn() -> bool,
) -> Result<(), RamFileError> {
    let (_, ranges) = ram.file();
    let layout = Layout::new(ranges.iter().map(|&(guest, _)| guest))?;
    layout.check(id, file)?;
    for part in &layout.parts {
        let segments = ram.segments(part.guest.start(), part.guest.len());
        let segments = segments.expect("the range is one of this RAM");
        let places = part.start..part.start + part.guest.len();
        // Holes are left out, so they need no memory.
        copy_chunks(file, places, canceled, |chunk| {
            let mut next = chunk.start;
            while next < chunk.end {
                let offset = next - part.start;
                let targets = ram.host_ranges(&segments, offset, chunk.end - next, 1);
                let (targets, _) = targets.expect("the chunk is inside of the range");
                let count = read_to(file, next, &targets)?;
                if count == 0 {
                    return Err(RamFileError::Length {
                        found: file.metadata()?.len(),
                        expected: layout.len,
                    });
                }
                ram.record_kernel_write(&segments, offset, count);
                next += count;
            }
            Ok(())
        })?;
    }
    // Data that were cut off since the first check look like a hole.
    let (found, expected) = (file.metadata()?.len(), layout.len);
    if found != expected {
        return Err(RamFileError::Length { found, expected });
    }
    Ok(())
}

/// Lets the kernel copy directly to the RAM. It then allocates pages as for an access of the
/// guest, so they can be 2 MiB pages (D-11). Writing to the file of the RAM probably ignores that.
fn read_to(file: &File, offset: u64, targets: &[libc::iovec]) -> io::Result<u64> {
    loop {
        // SAFETY: `targets` are parts of the mapping of the RAM, whose owner the caller has
        // borrowed. They are only used as atomics, so the kernel may write to them.
        let count = unsafe {
            libc::preadv(
                file.as_raw_fd(),
                targets.as_ptr(),
                targets.len() as libc::c_int,
                offset as libc::off_t,
            )
        };
        if let Ok(count) = u64::try_from(count) {
            return Ok(count);
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EINTR) => {}
            // An access of the guest would have caused SIGBUS.
            Some(libc::EFAULT) => {
                return Err(io::Error::new(
                    io::ErrorKind::OutOfMemory,
                    "the host does not allow more shared memory",
                ));
            }
            _ => return Err(error),
        }
    }
}

/// Calls `copy` for everything in a range of `file` that is not a hole, in parts of whole pages.
/// The range must begin at a page.
fn copy_chunks(
    file: &File,
    range: Range<u64>,
    canceled: &dyn Fn() -> bool,
    mut copy: impl FnMut(Range<u64>) -> Result<(), RamFileError>,
) -> Result<(), RamFileError> {
    let page = PAGE as u64;
    let mut next = range.start;
    while next < range.end {
        if canceled() {
            return Err(RamFileError::Canceled);
        }
        let Some(data) = seek(file, next, libc::SEEK_DATA)? else {
            break;
        };
        // Some file systems have holes that are smaller than a page.
        let start = data - data % page;
        if start >= range.end {
            break;
        }
        let hole = seek(file, data, libc::SEEK_HOLE)?.unwrap_or(range.end);
        // If somebody makes a hole there right now, this still goes on.
        let end = hole.max(data + 1).next_multiple_of(page).min(range.end);
        next = start;
        while next < end {
            if canceled() {
                return Err(RamFileError::Canceled);
            }
            let chunk = next..end.min(next + CHUNK as u64);
            next = chunk.end;
            copy(chunk)?;
        }
    }
    Ok(())
}

/// Finds the next data or the next hole. `None` if there is none until the end of the file.
///
/// This changes the position of the descriptor, which nothing here uses.
fn seek(file: &File, from: u64, what: libc::c_int) -> io::Result<Option<u64>> {
    // SAFETY: the call has no memory operand.
    let found = unsafe { libc::lseek(file.as_raw_fd(), from as libc::off_t, what) };
    if let Ok(found) = u64::try_from(found) {
        // A smaller result would be a mistake of the file system, and this would never end.
        return Ok(Some(found.max(from)));
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::ENXIO) => Ok(None),
        _ => Err(error),
    }
}

/// The longest runs of pages in which something is not zero.
fn used_pages(data: &[u8]) -> Vec<Range<usize>> {
    let mut runs: Vec<Range<usize>> = Vec::new();
    for (index, page) in data.chunks(PAGE).enumerate() {
        if page == &[0; PAGE][..page.len()] {
            continue;
        }
        let start = index * PAGE;
        let end = start + page.len();
        match runs.last_mut() {
            Some(last) if last.end == start => last.end = end,
            _ => runs.push(start..end),
        }
    }
    runs
}

#[cfg(test)]
mod tests;
