//! The RAM of a saved VM, in a file of its own (S-L1, S-L2).
//!
//! `docs/spec/01-vm-execution/04-saved-state.md` describes the format. The file has a header and
//! then each range of RAM, page by page at a place that follows from the address. Pages with only
//! zeros can be holes. Here, more than 32 KiB of them always become a hole. Fewer are written as
//! zeros, except where one step of copying ends and the next one begins.
//!
//! Nothing here accesses RAM through a reference, so changes at the same time do no harm. The
//! pages are then a mix of several moments, so all vCPUs and devices have to be stopped.

use std::fmt;
use std::fs::File;
use std::io;
use std::ops::Range;

use super::SavedId;
use super::file::{Content, Source, Target};
use super::format::crc32;
use crate::address_map::AddressMap;
use crate::memory::{CheckedAllocation, GuestMemory, RamStatus};
use crate::range_map::AddressRange;
use crate::vm::VmError;

const MAGIC: [u8; 8] = *b"TVRAM\0\0\0";
/// Changes whenever anything in the file changes.
pub(super) const VERSION: u32 = 1;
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
/// Zeros between used pages are written up to this length. A guest that uses every other page
/// would otherwise cause so many small writes that saving takes several times as long.
///
/// The document has the measurements for this and the next two values.
const MAX_GAP: usize = 32 << 10;
/// How much is written before waiting for the disk. The kernel would otherwise collect a lot of
/// it, and nobody could end the wait for that.
const SYNC_AFTER_BYTES: usize = 64 << 20;
/// The same for the number of writes. The disk needs long for many small ones.
const SYNC_AFTER_WRITES: usize = 1024;

/// Why the RAM was not written or read.
#[derive(Debug)]
#[non_exhaustive]
pub enum RamFileError {
    /// The file could not be read or written.
    Io(io::Error),
    /// The operation was canceled.
    Canceled,
    /// The RAM for the saved content is not new.
    UsedRam,
    /// The RAM for the saved content could not be prepared.
    Prepare(VmError),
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
            Self::UsedRam => write!(f, "the RAM for the saved content was used before"),
            Self::Prepare(e) => e.fmt(f),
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
    fn check(&self, id: SavedId, file: &impl Source) -> Result<(), RamFileError> {
        let expected = self.len;
        let found = file.len()?;
        if found < HEADER_LEN as u64 {
            return Err(RamFileError::Length { found, expected });
        }
        let mut header = [0; HEADER_LEN];
        file.load(&mut header, 0)?;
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
        self.check_len(found)
    }

    fn check_len(&self, found: u64) -> Result<(), RamFileError> {
        let expected = self.len;
        if found != expected {
            return Err(RamFileError::Length { found, expected });
        }
        Ok(())
    }
}

/// The start of the file for RAM with these addresses, and the length of the file.
#[cfg(test)]
pub(super) fn start_of_file(map: &AddressMap, id: SavedId) -> ([u8; HEADER_LEN], u64) {
    let layout = Layout::new(map.ram_ranges()).unwrap();
    (layout.header(id), layout.len)
}

/// Replaces the content of `file` by the RAM, and returns when it is on the disk.
///
/// All vCPUs and devices must be stopped, and the states of the devices must have been taken. It
/// ends early if `canceled` returns true. `done` is told how many bytes of the RAM are copied, or
/// need no copy.
///
/// After a failure, the caller has to delete the content, because it contains secrets of the
/// guest. [`read_ram`] refuses it, except when only the last wait for the disk has failed.
///
/// Memory that the guest has never used is not allocated by this.
pub(crate) fn write_ram(
    ram: &GuestMemory,
    id: SavedId,
    file: &File,
    canceled: &dyn Fn() -> bool,
    done: &dyn Fn(u64),
) -> Result<(), RamFileError> {
    write_to(ram, id, file, canceled, done)
}

fn write_to(
    ram: &GuestMemory,
    id: SavedId,
    target: &impl Target,
    canceled: &dyn Fn() -> bool,
    done: &dyn Fn(u64),
) -> Result<(), RamFileError> {
    let (memory, ranges) = ram.file();
    let layout = Layout::new(ranges.iter().map(|&(guest, _)| guest))?;
    // The rest relies on holes, so nothing may be left of an old file.
    target.set_len(0)?;
    target.set_len(layout.len)?;

    let mut buffer = vec![0; CHUNK];
    let mut waiting = Waiting::default();
    let mut before = 0;
    for (part, &(guest, offset)) in layout.parts.iter().zip(&ranges) {
        let end = offset + guest.len();
        let mut next = offset;
        while next < end {
            if canceled() {
                return Err(RamFileError::Canceled);
            }
            // Not through the mapping, because that would allocate each unused page that is read.
            let data = memory.seek(next, Content::Data)?;
            let Some(start) = data.map(page_of).filter(|&start| start < end) else {
                break;
            };
            // Holes in this part are read as zeros. If the guest has used every other page,
            // looking for each of them would take longer.
            next = end.min(start + CHUNK as u64);
            let data = &mut buffer[..(next - start) as usize];
            memory.load(data, start)?;
            for run in used_pages(data) {
                let place = part.start + (start - offset) + run.start as u64;
                target.store(&data[run.clone()], place)?;
                waiting.add(run.len());
            }
            done(before + (next - offset));
            if waiting.is_enough() {
                target.sync()?;
                waiting = Waiting::default();
            }
        }
        before += guest.len();
        done(before);
    }
    if canceled() {
        return Err(RamFileError::Canceled);
    }
    // The header comes last, so that a file without all of the RAM has none.
    target.sync()?;
    target.store(&layout.header(id), 0)?;
    // A file that was opened for appending has everything at the wrong place. If the RAM has only
    // zeros, that is just the header.
    layout.check_len(target.len()?)?;
    target.sync()?;
    Ok(())
}

/// What was written since the last time that everything was on the disk.
#[derive(Default)]
struct Waiting {
    bytes: usize,
    writes: usize,
}

impl Waiting {
    fn add(&mut self, bytes: usize) {
        self.bytes += bytes;
        self.writes += 1;
    }

    fn is_enough(&self) -> bool {
        self.bytes >= SYNC_AFTER_BYTES || self.writes >= SYNC_AFTER_WRITES
    }
}

/// Checks that `file` has the RAM of the state with this ID and these addresses. The RAM itself is not
/// read, and nobody could notice if it was changed.
pub(super) fn check_ram(
    addresses: &AddressMap,
    id: SavedId,
    file: &File,
) -> Result<(), RamFileError> {
    Layout::new(addresses.ram_ranges())?.check(id, file)
}

/// Prepares `ram` and copies the RAM of a saved VM from `file` to it. `ram` must be new.
///
/// `id` is that of the saved state. The RAM is only returned after everything was copied, so no
/// VM can run with a part of it. Nobody may change the file until then.
///
/// `canceled` is as for [`GuestMemory::prepare`]. That is done here because it already uses
/// pages, and then nobody could tell whether the RAM is new.
///
/// # Panics
///
/// If `allocation` was checked for less RAM.
pub(crate) fn read_ram(
    ram: GuestMemory,
    allocation: &CheckedAllocation<'_>,
    id: SavedId,
    file: &File,
    canceled: &dyn Fn() -> bool,
) -> Result<(GuestMemory, RamStatus), RamFileError> {
    read_from(ram, allocation, id, file, canceled)
}

fn read_from(
    ram: GuestMemory,
    allocation: &CheckedAllocation<'_>,
    id: SavedId,
    source: &impl Source,
    canceled: &dyn Fn() -> bool,
) -> Result<(GuestMemory, RamStatus), RamFileError> {
    let (memory, ranges) = ram.file();
    if memory.seek(0, Content::Data)?.is_some() {
        return Err(RamFileError::UsedRam);
    }
    let layout = Layout::new(ranges.iter().map(|&(guest, _)| guest))?;
    layout.check(id, source)?;
    let status = ram.prepare(allocation, canceled).map_err(|e| match e {
        VmError::Canceled => RamFileError::Canceled,
        e => RamFileError::Prepare(e),
    })?;
    for part in &layout.parts {
        copy_part(&ram, part, &layout, source, canceled)?;
    }
    // Data that were cut off since the first check look like a hole.
    layout.check_len(source.len()?)?;
    Ok((ram, status))
}

/// Copies everything in a part that is not a hole. Holes are left out, so they need no memory.
fn copy_part(
    ram: &GuestMemory,
    part: &Part,
    layout: &Layout,
    source: &impl Source,
    canceled: &dyn Fn() -> bool,
) -> Result<(), RamFileError> {
    let segments = ram.segments(part.guest.start(), part.guest.len());
    let segments = segments.expect("the range is one of this RAM");
    let part_end = part.start + part.guest.len();
    let mut next = part.start;
    while next < part_end {
        if canceled() {
            return Err(RamFileError::Canceled);
        }
        let Some(data) = source.seek(next, Content::Data)? else {
            break;
        };
        let start = page_of(data);
        if start >= part_end {
            break;
        }
        let hole = source.seek(data, Content::Hole)?.unwrap_or(part_end);
        // If somebody makes a hole there right now, this still goes on.
        let end = hole.max(data + 1).next_multiple_of(PAGE as u64);
        let end = end.min(part_end);
        next = start;
        while next < end {
            if canceled() {
                return Err(RamFileError::Canceled);
            }
            let chunk_end = end.min(next + CHUNK as u64);
            while next < chunk_end {
                let offset = next - part.start;
                let targets = ram.host_ranges(&segments, offset, chunk_end - next, 1);
                let (targets, _) = targets.expect("the chunk is inside of the range");
                let count = read_to(source, next, &targets)?;
                if count == 0 {
                    return Err(RamFileError::Length {
                        found: source.len()?,
                        expected: layout.len,
                    });
                }
                ram.record_kernel_write(&segments, offset, count);
                next += count;
            }
        }
    }
    Ok(())
}

/// Lets the kernel copy directly to the RAM. It then allocates pages as for an access of the
/// guest, so they can be 2 MiB pages (D-11). Writing to the file of the RAM probably ignores that.
fn read_to(source: &impl Source, offset: u64, targets: &[libc::iovec]) -> io::Result<u64> {
    loop {
        // SAFETY: `targets` are parts of the mapping of the RAM, whose owner the caller has
        // borrowed. They are only used as atomics, so the kernel may write to them.
        let error = match unsafe { source.load_to(targets, offset) } {
            Ok(count) => return Ok(count),
            Err(e) => e,
        };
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

/// The start of the page. Some file systems have holes that are smaller than a page.
fn page_of(offset: u64) -> u64 {
    offset - offset % PAGE as u64
}

/// The runs of pages to write. Between two of them are more than [`MAX_GAP`] bytes of zeros.
/// Zeros at the start and at the end of `data` are left out, however few they are.
fn used_pages(data: &[u8]) -> Vec<Range<usize>> {
    let mut runs: Vec<Range<usize>> = Vec::new();
    for (index, page) in data.chunks(PAGE).enumerate() {
        if page == &[0; PAGE][..page.len()] {
            continue;
        }
        let start = index * PAGE;
        let end = start + page.len();
        match runs.last_mut() {
            Some(last) if start - last.end <= MAX_GAP => last.end = end,
            _ => runs.push(start..end),
        }
    }
    runs
}

#[cfg(test)]
mod tests;
