//! Guest RAM in sealed shared memory (S-M3, D-11).

use std::ffi::CStr;
use std::fs::File;
use std::io;
use std::ops::Range;
#[cfg(miri)]
use std::os::fd::AsFd;
use std::os::fd::{AsRawFd, FromRawFd};
use std::ptr::{self, NonNull};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU16, Ordering};

#[cfg(not(miri))]
use tivisor_common::open_file;

use crate::dirty::{ChangedPages, WriteRecord};
use crate::range_map::AddressRange;
use crate::vm::VmError;

mod huge_pages;
mod hugetlb;

use huge_pages::HUGE_PAGE;
#[cfg(test)]
pub(crate) use huge_pages::tests::{MEMINFO, create_huge, shmem_thp_is_allowed};
pub(crate) use huge_pages::{CheckedAllocation, available_memory};
pub use huge_pages::{RamAllocation, RamStatus};
pub(crate) use hugetlb::PoolFiles;
#[cfg(test)]
pub(crate) use hugetlb::tests::pages_for_tests;
pub use hugetlb::{HugePageError, HugePagePool, HugePageSize, multiples_around};

const NAME: &CStr = c"tivisor-ram";

/// Creates zeroed shared memory whose size can never change.
///
/// Without the seals, a process that shares the file could shrink it, and the next
/// access of the VMM would end in SIGBUS (S-M3).
pub(crate) fn sealed_memfd(len: u64) -> io::Result<File> {
    let file = memfd(0)?;
    seal(&file, len)?;
    Ok(file)
}

fn memfd(flags: libc::c_uint) -> io::Result<File> {
    let flags = flags | libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING | libc::MFD_NOEXEC_SEAL;
    // SAFETY: `NAME` is a valid C string and the call has no other memory operand.
    let fd = unsafe { libc::memfd_create(NAME.as_ptr(), flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` was just created and has no other owner.
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// Sets the final size of shared memory.
fn seal(file: &File, len: u64) -> io::Result<()> {
    file.set_len(len)?;
    let seals = libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL;
    // SAFETY: the call has no memory operand.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_ADD_SEALS, seals) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Tells when something is gone.
///
/// The count of an `Arc` is 0 before its content is dropped, so it would tell too early.
/// Fields drop in their order, after `Drop::drop` of the value that contains them.
#[derive(Debug, Default)]
pub(crate) struct Presence(Arc<AtomicBool>);

impl Presence {
    pub(crate) fn watch(&self) -> Watch {
        Watch(Arc::clone(&self.0))
    }
}

impl Drop for Presence {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// Calls a function of a test when this is dropped. As a field, it shows what is known
/// between the drops of two other fields.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct DropHook(std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>);

#[cfg(test)]
impl DropHook {
    pub(crate) fn set(&self, call: impl FnOnce() + Send + 'static) {
        *self.0.lock().unwrap() = Some(Box::new(call));
    }
}

#[cfg(test)]
impl std::fmt::Debug for DropHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DropHook")
    }
}

#[cfg(test)]
impl Drop for DropHook {
    fn drop(&mut self) {
        if let Some(call) = self.0.get_mut().unwrap().take() {
            call();
        }
    }
}

/// The other side of [`Presence`].
#[derive(Debug)]
pub(crate) struct Watch(Arc<AtomicBool>);

impl Watch {
    pub(crate) fn is_gone(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

/// Maps `len` bytes of `file`, shared and writable, at a multiple of 2 MiB.
///
/// If this fails, it can leave a range of `len` addresses that nothing can use, without memory. With
/// `tivisor run` and `tivisor restore`, the process ends then, because it has no RAM for the VM, so
/// these ranges do not add up. A program that uses this crate and tries again can lose one each time.
///
/// Only tests need `failed`. It is called directly after a failure with the start of the
/// reservation and the address for the file.
fn map_aligned(
    file: &File,
    len: usize,
    failed: impl FnOnce(*mut libc::c_void, *mut libc::c_void),
) -> io::Result<*mut libc::c_void> {
    // The kernel would choose any address, so reserve enough to find an aligned one.
    let reserved = len
        .checked_add(HUGE_PAGE)
        .ok_or(io::ErrorKind::OutOfMemory)?;
    let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE;
    // SAFETY: a new mapping at an address chosen by the kernel does not affect
    // existing memory. The result is checked below.
    let start = unsafe { libc::mmap(ptr::null_mut(), reserved, libc::PROT_NONE, flags, -1, 0) };
    if start == libc::MAP_FAILED {
        return Err(io::Error::last_os_error());
    }
    let before = start.addr().next_multiple_of(HUGE_PAGE) - start.addr();
    let wanted = start.wrapping_byte_add(before);
    let access = libc::PROT_READ | libc::PROT_WRITE;
    let flags = libc::MAP_SHARED | libc::MAP_FIXED;
    // SAFETY: `before` is less than `HUGE_PAGE`, so all of this is inside the
    // reservation, which nothing else uses.
    let host = unsafe { libc::mmap(wanted, len, access, flags, file.as_raw_fd(), 0) };
    let result = if host == libc::MAP_FAILED {
        let error = io::Error::last_os_error();
        failed(start, wanted);
        // The kernel can have removed this part of the reservation before it failed, and another
        // thread can use the addresses since then, for example for its stack. Nobody can tell, so
        // this part must stay as it is (#405).
        //
        // `MAP_FIXED_NOREPLACE` after removing the reservation would leave nothing. But then
        // others can take the addresses first. In tests with many threads that map memory, this
        // failed 16 times in a row.
        Err(error)
    } else {
        Ok(host)
    };
    // SAFETY: the parts around the range for the file still belong to the reservation, because the
    // call above does not change them, and nothing uses them.
    unsafe {
        if before > 0 {
            libc::munmap(start, before);
        }
        libc::munmap(wanted.byte_add(len), HUGE_PAGE - before);
    }
    result
}

/// A shared, writable mapping of a whole file. It begins at a multiple of 2 MiB.
#[derive(Debug)]
struct Mapping {
    host: NonNull<AtomicU8>,
    len: usize,
    /// It also keeps the memory, so it is closed before `presence` tells that the memory is gone.
    file: File,
    /// The size of the pages, if the host has reserved them for the file.
    reserved: Option<HugePageSize>,
    #[cfg(test)]
    after_unmap: DropHook,
    /// Drops after the memory is unmapped and the file is closed.
    presence: Presence,
}

// SAFETY: `host` points to a mapping owned by this value and not tied to a thread.
unsafe impl Send for Mapping {}
// SAFETY: shared access goes only through `AtomicU8`.
unsafe impl Sync for Mapping {}

impl Mapping {
    /// Maps `len` bytes of `file`, which must be the size of the file.
    fn new(file: File, len: usize) -> io::Result<Self> {
        if !len.is_multiple_of(0x1000) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let host = map_aligned(&file, len, |_, _| {})?;
        Self::finish(host, file, len, None)
    }

    /// As [`Self::new`], for a file in pages that the host has reserved. This reserves them, so it
    /// fails if the host does not have enough.
    #[cfg(not(miri))]
    fn reserving(file: File, len: usize, page: HugePageSize) -> io::Result<Self> {
        // The kernel chooses an address that fits to such pages. Nothing has to be replaced, so
        // nothing else can be lost if this fails, which it often does.
        // SAFETY: a new mapping at an address chosen by the kernel does not affect existing memory.
        // The result is checked below.
        let host = unsafe {
            let access = libc::PROT_READ | libc::PROT_WRITE;
            let file = file.as_raw_fd();
            libc::mmap(ptr::null_mut(), len, access, libc::MAP_SHARED, file, 0)
        };
        if host == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        assert!(
            (host.addr() as u64).is_multiple_of(page.bytes()),
            "the kernel maps such pages only at their multiples"
        );
        Self::finish(host, file, len, Some(page))
    }

    /// Takes a mapping of the whole file that was just created.
    fn finish(
        host: *mut libc::c_void,
        file: File,
        len: usize,
        reserved: Option<HugePageSize>,
    ) -> io::Result<Self> {
        let host = NonNull::new(host.cast())
            .ok_or_else(|| io::Error::other("mmap returned a null address"))?;
        let mapping = Self {
            host,
            len,
            file,
            reserved,
            #[cfg(test)]
            after_unmap: DropHook::default(),
            presence: Presence::default(),
        };
        // Core dumps must not contain data of the guest (D-9).
        mapping.advise(0..len, libc::MADV_DONTDUMP)?;
        Ok(mapping)
    }

    /// Gives the kernel an advice for the pages at these offsets. It must be one that does
    /// not change the content.
    fn advise(&self, offsets: Range<usize>, advice: libc::c_int) -> io::Result<()> {
        let part = self.bytes(offsets.start, offsets.len());
        let part = part.ok_or(io::ErrorKind::InvalidInput)?;
        debug_assert!(matches!(
            advice,
            libc::MADV_DONTDUMP
                | libc::MADV_HUGEPAGE
                | libc::MADV_POPULATE_WRITE
                | libc::MADV_COLLAPSE
        ));
        let start = part.as_ptr().cast_mut().cast();
        // SAFETY: the range is inside the mapping, and the advice does not change the
        // content.
        if unsafe { libc::madvise(start, part.len(), advice) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// The `len` bytes at `offset`, if they are inside.
    ///
    /// The guest may change the bytes at any time, hence atomics instead of `&[u8]`.
    fn bytes(&self, offset: usize, len: usize) -> Option<&[AtomicU8]> {
        offset.checked_add(len).filter(|&end| end <= self.len)?;
        // SAFETY: the range was just checked to be inside the `self.len` bytes at
        // `host`. They are valid until `self` is dropped, because the seals keep the
        // file at its size. Any byte is a valid `AtomicU8`, and this process accesses
        // them only as atomics.
        Some(unsafe { std::slice::from_raw_parts(self.host.as_ptr().add(offset), len) })
    }

    /// The two bytes at `offset`, if they are inside and aligned.
    fn u16(&self, offset: usize) -> Option<&AtomicU16> {
        let bytes = self.bytes(offset, 2)?;
        let host = bytes.as_ptr().cast::<AtomicU16>();
        // SAFETY: `bytes` covers two bytes that stay valid while `self` is borrowed,
        // the alignment is checked first, and any value is a valid `AtomicU16`.
        //
        // One thing is outside of what the language guarantees. If the guest puts a
        // buffer over its own ring, threads access the same bytes as `AtomicU8` and as
        // `AtomicU16` at the same time, and Rust does not define atomic accesses of
        // different sizes that race. This relies on x86, where each access is one
        // instruction that is atomic, and on the compiler, which translates each one
        // on its own and assumes nothing about the other. The accesses of the guest
        // itself need the same. Every value read is handled as untrusted.
        host.is_aligned().then(|| unsafe { &*host })
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: this is exactly the mapping created in `new`. The VM keeps it until
        // its file descriptors are closed, so no guest can use it.
        unsafe { libc::munmap(self.host.as_ptr().cast(), self.len) };
    }
}

/// Allocates zeroed memory for the RAM of a VM.
#[cfg(not(miri))]
fn allocate(len: usize) -> io::Result<Mapping> {
    Mapping::new(sealed_memfd(len as u64)?, len)
}

/// Miri has no shared memory files, so it checks the rest with private memory.
#[cfg(miri)]
fn allocate(len: usize) -> io::Result<Mapping> {
    let protection = libc::PROT_READ | libc::PROT_WRITE;
    let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS;
    // SAFETY: a new mapping at an address chosen by the kernel does not affect
    // existing memory. The result is checked below.
    let host = unsafe { libc::mmap(ptr::null_mut(), len, protection, flags, -1, 0) };
    if host == libc::MAP_FAILED {
        return Err(io::Error::last_os_error());
    }
    let host = NonNull::new(host.cast()).ok_or(io::ErrorKind::OutOfMemory)?;
    Ok(Mapping {
        host,
        len,
        // Any file, because nothing uses it.
        file: io::stderr().as_fd().try_clone_to_owned()?.into(),
        reserved: None,
        #[cfg(test)]
        after_unmap: DropHook::default(),
        presence: Presence::default(),
    })
}

/// The same in pages that the host has reserved. `pool` tells how many it has, for the error.
#[cfg(not(miri))]
fn allocate_reserved(
    len: usize,
    page: HugePageSize,
    pool: &dyn Fn() -> io::Result<HugePagePool>,
) -> Result<Mapping, VmError> {
    let file = memfd(page.memfd_flags()).map_err(|error| match error.raw_os_error() {
        // No pages of this size, or no such pages at all.
        Some(libc::ENODEV | libc::EINVAL | libc::ENOSYS) => {
            VmError::HugePages(HugePageError::Unsupported { page, error })
        }
        _ => VmError::AllocateRam(error),
    })?;
    seal(&file, len as u64).map_err(VmError::AllocateRam)?;
    Mapping::reserving(file, len, page).map_err(|error| match error.raw_os_error() {
        Some(libc::ENOMEM) => VmError::HugePages(HugePageError::NotReserved {
            page,
            needed: (len as u64).div_ceil(page.bytes()),
            pool: pool().ok(),
            waited: std::time::Duration::ZERO,
            error,
        }),
        _ => VmError::AllocateRam(error),
    })
}

#[cfg(miri)]
fn allocate_reserved(
    len: usize,
    page: HugePageSize,
    pool: &dyn Fn() -> io::Result<HugePagePool>,
) -> Result<Mapping, VmError> {
    unreachable!("Miri has no such pages: {len:#x} {page} {:?}", pool())
}

/// The image of the firmware, for a memslot that the guest cannot write to (S-F1).
///
/// It is not a part of [`GuestMemory`], because devices can write to all of that for the guest.
#[derive(Debug)]
pub(crate) struct FirmwareMemory(Mapping);

impl FirmwareMemory {
    /// Copies the image, whose size must be a multiple of the page size.
    pub(crate) fn new(image: &[u8]) -> io::Result<Self> {
        let mapping = allocate(image.len())?;
        let bytes = mapping.bytes(0, image.len()).unwrap_or_default();
        for (to, from) in bytes.iter().zip(image) {
            to.store(*from, Ordering::Relaxed);
        }
        Ok(Self(mapping))
    }

    /// The host address of the first byte, and the number of bytes.
    pub(crate) fn host_range(&self) -> (u64, u64) {
        (self.0.host.as_ptr() as u64, self.0.len as u64)
    }
}

/// A range of guest RAM and where it is in the mapping.
#[derive(Debug, Clone, Copy)]
struct Placement {
    guest: AddressRange,
    offset: usize,
}

/// A part of the mapping that is inside one [`Placement`].
#[derive(Debug, Clone, Copy)]
struct Segment {
    placement: usize,
    offset: usize,
    len: usize,
}

/// Ranges of guest addresses that were checked to be RAM, joined to one sequence of
/// bytes.
///
/// Only [`GuestMemory::append`] adds to it. It must be used with the memory that
/// created it.
#[derive(Debug, Default)]
pub(crate) struct Segments {
    list: Vec<Segment>,
    len: u64,
}

impl Segments {
    /// Number of bytes.
    pub(crate) fn len(&self) -> u64 {
        self.len
    }

    /// Bytes of the VMM that this list needs, with the host ranges of one system call
    /// for all of it.
    pub(crate) fn management_size(&self) -> u64 {
        let list = self.list.capacity() * size_of::<Segment>();
        let ranges = self.list.len() * size_of::<libc::iovec>();
        (list + ranges) as u64
    }

    #[cfg(test)]
    pub(crate) fn allocated_for_test(&self) -> u64 {
        (self.list.capacity() * size_of::<Segment>()) as u64
    }

    /// The segments that make up `len` bytes from `offset`, if all of them exist.
    fn part(&self, offset: u64, len: u64) -> Option<impl Iterator<Item = Segment>> {
        let end = offset.checked_add(len).filter(|&end| end <= self.len)?;
        let mut next = 0;
        let overlaps = self.list.iter().map_while(move |segment| {
            let start = next;
            next += segment.len as u64;
            (start < end).then(|| {
                let skipped = offset.saturating_sub(start).min(segment.len as u64);
                let last = segment.len as u64 - next.saturating_sub(end);
                Segment {
                    offset: segment.offset + skipped as usize,
                    len: last.saturating_sub(skipped) as usize,
                    ..*segment
                }
            })
        });
        Some(overlaps.filter(|segment| segment.len != 0))
    }
}

/// All RAM of a VM, in one file.
///
/// It is shared through an `Arc`. Whoever can still access RAM, or has given an
/// address inside it to the kernel, holds one, so the mapping outlives every user.
/// The VM holds one until its file descriptors are closed.
///
/// Every write of the VMM ends in [`GuestMemory::record_write`], so that none can miss
/// the record of changed pages (S-M6). The kernel can also write on behalf of the VMM.
/// Then the holder of the [`Segments`] calls [`GuestMemory::record_kernel_write`].
#[derive(Debug)]
pub(crate) struct GuestMemory {
    mapping: Mapping,
    placements: Vec<Placement>,
    changed: WriteRecord,
}

/// Chooses the place of each range in the file, and the length up to the last one. Addresses and
/// places have the same position in a block of the size `block`.
fn place(ranges: &[AddressRange], block: usize) -> io::Result<(Vec<Placement>, usize)> {
    let mut placements = Vec::new();
    let mut len = 0usize;
    for &guest in ranges {
        let position = guest.start() as usize % block;
        let hole = (position + block - len % block) % block;
        let offset = len.checked_add(hole);
        let end = offset.and_then(|o| o.checked_add(usize::try_from(guest.len()).ok()?));
        let (Some(offset), Some(end)) = (offset, end) else {
            return Err(io::ErrorKind::FileTooLarge.into());
        };
        placements.push(Placement { guest, offset });
        len = end;
    }
    Ok((placements, len))
}

impl GuestMemory {
    /// Allocates zeroed RAM for ranges that do not overlap.
    ///
    /// Guest addresses, host addresses and offsets in the file have the same position in a
    /// block of 2 MiB (D-11). The file can therefore have holes, which never use memory
    /// unless a 2 MiB page covers them, and which no guest can access.
    pub(crate) fn new(ranges: &[AddressRange]) -> io::Result<Self> {
        let (placements, len) = place(ranges, HUGE_PAGE)?;
        Ok(Self {
            mapping: allocate(len)?,
            placements,
            changed: WriteRecord::new(ranges.to_vec()),
        })
    }

    /// The same in pages that the host has reserved (hugetlb), and with the same position in a
    /// block of that size. `pool` tells how many of them the host has.
    ///
    /// If a range does not begin or end at such a block, the guest can only use smaller pages
    /// there. No layout of this crate is like that if the size of the RAM is a multiple.
    fn in_reserved_pages(
        ranges: &[AddressRange],
        page: HugePageSize,
        pool: &dyn Fn() -> io::Result<HugePagePool>,
    ) -> Result<Self, VmError> {
        let block = page.bytes() as usize;
        let (placements, len) = place(ranges, block).map_err(VmError::AllocateRam)?;
        let len = len.checked_next_multiple_of(block);
        let len = len.ok_or_else(|| VmError::AllocateRam(io::ErrorKind::FileTooLarge.into()))?;
        Ok(Self {
            mapping: allocate_reserved(len, page, pool)?,
            placements,
            changed: WriteRecord::new(ranges.to_vec()),
        })
    }

    /// Whether nobody has used any of the RAM, so that all of it is still zero.
    ///
    /// Each page that somebody has used belongs to the file, even if it was only read. Looking for
    /// data in the file would find the same, but not for pages that the host has reserved: the
    /// kernel says that the whole file is data.
    #[cfg(not(miri))]
    pub(crate) fn is_new(&self) -> io::Result<bool> {
        Ok(open_file::status(&self.mapping.file)?.st_blocks == 0)
    }

    /// For checking later that the memory is unmapped.
    pub(crate) fn watch(&self) -> Watch {
        self.mapping.presence.watch()
    }

    /// The file with the RAM, and each range with its offset there.
    ///
    /// Reading the file allocates nothing, but reading the mapping allocates every page that
    /// has not been used. Whoever writes to the file must record the changed pages.
    #[cfg(not(miri))]
    pub(crate) fn file(&self) -> (&File, Vec<(AddressRange, u64)>) {
        let placements = self.placements.iter();
        let ranges = placements.map(|p| (p.guest, p.offset as u64)).collect();
        (&self.mapping.file, ranges)
    }

    /// Each range with the host address of its first byte.
    pub(crate) fn host_addresses(&self) -> impl Iterator<Item = (AddressRange, u64)> {
        let base = self.mapping.host.as_ptr() as u64;
        let placements = self.placements.iter();
        placements.map(move |p| (p.guest, base + p.offset as u64))
    }

    /// Adds the `len` bytes at `address` to `segments`. They can be in several ranges
    /// of RAM that follow each other. Returns `None`, without a change, if any byte is
    /// not RAM.
    #[must_use]
    pub(crate) fn append(&self, segments: &mut Segments, address: u64, len: u64) -> Option<()> {
        let end = address.checked_add(len)?;
        let total = segments.len.checked_add(len)?;
        let before = segments.list.len();
        let mut next = address;
        while next < end {
            let mut placements = self.placements.iter().enumerate();
            let found = placements.find(|(_, p)| p.guest.contains(next, 1));
            let Some((placement, p)) = found else {
                segments.list.truncate(before);
                return None;
            };
            let part_end = end.min(p.guest.end());
            // Both fit, because the range is a part of the mapping.
            segments.list.push(Segment {
                placement,
                offset: p.offset + (next - p.guest.start()) as usize,
                len: (part_end - next) as usize,
            });
            next = part_end;
        }
        segments.len = total;
        Some(())
    }

    /// Checks that the `len` bytes at `address` are RAM.
    pub(crate) fn segments(&self, address: u64, len: u64) -> Option<Segments> {
        let mut segments = Segments::default();
        self.append(&mut segments, address, len)?;
        Some(segments)
    }

    /// The bytes of a segment.
    fn bytes(&self, segment: Segment) -> &[AtomicU8] {
        let bytes = self.mapping.bytes(segment.offset, segment.len);
        debug_assert!(bytes.is_some(), "segment of another memory");
        bytes.unwrap_or_default()
    }

    /// Copies `data` to `offset` of `segments`. Returns `None`, without writing, if it
    /// does not fit.
    #[must_use]
    pub(crate) fn write_at(&self, segments: &Segments, offset: u64, data: &[u8]) -> Option<()> {
        let mut rest = data.iter();
        for segment in segments.part(offset, data.len() as u64)? {
            for (to, from) in self.bytes(segment).iter().zip(&mut rest) {
                to.store(*from, Ordering::Relaxed);
            }
            self.record_write(segment);
        }
        Some(())
    }

    /// Fills `data` from `offset` of `segments`. Returns `None` if they are too short.
    #[must_use]
    pub(crate) fn read_at(&self, segments: &Segments, offset: u64, data: &mut [u8]) -> Option<()> {
        let mut rest = data;
        for segment in segments.part(offset, rest.len() as u64)? {
            let (part, after) = rest.split_at_mut_checked(segment.len)?;
            for (from, to) in self.bytes(segment).iter().zip(part) {
                *to = from.load(Ordering::Relaxed);
            }
            rest = after;
        }
        Some(())
    }

    /// The number at `offset` of `segments`, if it is inside and aligned.
    fn u16(&self, segments: &Segments, offset: u64) -> Option<(Segment, &AtomicU16)> {
        // Ranges of RAM consist of pages, so an aligned number is in one segment.
        let segment = segments.part(offset, 2)?.next().filter(|s| s.len == 2)?;
        Some((segment, self.mapping.u16(segment.offset)?))
    }

    /// Reads a number in one access. Later reads of this thread stay after it
    /// (`Acquire`).
    #[must_use]
    pub(crate) fn load_u16(&self, segments: &Segments, offset: u64) -> Option<u16> {
        let (_, number) = self.u16(segments, offset)?;
        Some(u16::from_le(number.load(Ordering::Acquire)))
    }

    /// Writes a number in one access. Earlier accesses of this thread stay before it
    /// (`Release`).
    #[must_use]
    pub(crate) fn store_u16(&self, segments: &Segments, offset: u64, value: u16) -> Option<()> {
        let (segment, number) = self.u16(segments, offset)?;
        number.store(value.to_le(), Ordering::Release);
        self.record_write(segment);
        Some(())
    }

    /// Adds up to `max` host ranges for `len` bytes from `offset` of `segments`, for
    /// use by the kernel. Returns how many bytes they cover.
    ///
    /// Whoever passes them to the kernel must keep this memory until the kernel is
    /// done, and must record what the kernel wrote.
    #[must_use]
    pub(crate) fn host_ranges(
        &self,
        segments: &Segments,
        offset: u64,
        len: u64,
        max: usize,
    ) -> Option<(Vec<libc::iovec>, u64)> {
        let mut covered = 0;
        // Allocated exactly, because `Segments::management_size` counts on it.
        let count = segments.part(offset, len)?.take(max).count();
        let mut ranges = Vec::with_capacity(count);
        for segment in segments.part(offset, len)?.take(count) {
            let bytes = self.bytes(segment);
            covered += bytes.len() as u64;
            ranges.push(libc::iovec {
                // The bytes are atomics, so writing through this pointer is allowed.
                iov_base: bytes.as_ptr().cast_mut().cast(),
                iov_len: bytes.len(),
            });
        }
        Some((ranges, covered))
    }

    /// Records that the kernel may have written `len` bytes from `offset` of
    /// `segments`. Called after the kernel is done. A part outside is ignored.
    pub(crate) fn record_kernel_write(&self, segments: &Segments, offset: u64, len: u64) {
        let len = len.min(segments.len.saturating_sub(offset));
        for segment in segments.part(offset, len).into_iter().flatten() {
            self.record_write(segment);
        }
    }

    /// Records changed pages. Called after the bytes are written, with the length
    /// that was written (S-M6).
    fn record_write(&self, segment: Segment) {
        let start = self.placements.get(segment.placement).map(|p| p.offset);
        let offset = segment.offset - start.unwrap_or_default();
        self.changed
            .record(segment.placement, offset as u64, segment.len as u64);
    }

    /// Starts to record the pages that the VMM changes. After this returns, copying
    /// pages can start (S-Q8). There is one record, so only one operation, such as a
    /// migration, can use it at a time.
    #[cfg_attr(not(test), expect(dead_code, reason = "used when VMs can be saved"))]
    pub(crate) fn start_recording(&self) {
        self.changed.enable();
    }

    /// Stops to record changed pages.
    #[cfg_attr(not(test), expect(dead_code, reason = "used when VMs can be saved"))]
    pub(crate) fn stop_recording(&self) {
        self.changed.disable();
    }

    /// Returns the pages changed since the last call. The caller must read the pages
    /// after this, not before.
    ///
    /// Writes of the kernel are recorded when their request is finished. The last
    /// call must therefore come after the devices have stopped (S-Q8).
    #[cfg_attr(not(test), expect(dead_code, reason = "used when VMs can be saved"))]
    pub(crate) fn take_changed_pages(&self) -> Vec<ChangedPages> {
        self.changed.take()
    }

    /// Copies `data` to RAM. Returns `None`, without writing, if it does not fit.
    #[must_use]
    pub(crate) fn write(&self, address: u64, data: &[u8]) -> Option<()> {
        self.write_at(&self.segments(address, data.len() as u64)?, 0, data)
    }

    /// Fills `data` from RAM. Returns `None` if the range is not inside it.
    #[must_use]
    pub(crate) fn read(&self, address: u64, data: &mut [u8]) -> Option<()> {
        self.read_at(&self.segments(address, data.len() as u64)?, 0, data)
    }
}

/// Accesses of a guest, which the VMM does not see and therefore does not record.
#[cfg(test)]
impl GuestMemory {
    pub(crate) fn guest_write(&self, address: u64, data: &[u8]) {
        let segments = self.segments(address, data.len() as u64).unwrap();
        let bytes = segments.list.iter().flat_map(|&s| self.bytes(s));
        for (to, from) in bytes.zip(data) {
            to.store(*from, Ordering::Relaxed);
        }
    }

    pub(crate) fn guest_store_u16(&self, address: u64, value: u16) {
        let segments = self.segments(address, 2).unwrap();
        let (_, number) = self.u16(&segments, 0).unwrap();
        number.store(value.to_le(), Ordering::Release);
    }

    pub(crate) fn guest_load_u16(&self, address: u64) -> u16 {
        self.load_u16(&self.segments(address, 2).unwrap(), 0)
            .unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn memory(ranges: &[(u64, u64)]) -> GuestMemory {
        let ranges: Vec<_> = ranges
            .iter()
            .map(|&(start, len)| AddressRange::new(start, len).unwrap())
            .collect();
        GuestMemory::new(&ranges).unwrap()
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri has no memfd")]
    fn size_of_the_file_is_sealed() {
        let file = sealed_memfd(0x2000).unwrap();
        // SAFETY: the call has no memory operand.
        let seals = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GET_SEALS) };
        let expected = libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL;
        assert_eq!(seals & expected, expected);

        for len in [0, 0x1000, 0x3000] {
            let error = file.set_len(len).unwrap_err();
            assert_eq!(error.raw_os_error(), Some(libc::EPERM), "{len:#x}");
        }
        assert_eq!(file.metadata().unwrap().len(), 0x2000);
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri has no memfd")]
    fn mapping_shares_the_file() {
        use std::os::unix::fs::FileExt;
        let file = sealed_memfd(0x1000).unwrap();
        let mapping = Mapping::new(file, 0x1000).unwrap();
        mapping.file.write_all_at(&[7], 5).unwrap();
        assert_eq!(mapping.bytes(5, 1).unwrap()[0].load(Ordering::Relaxed), 7);
        assert!(mapping.bytes(0x1000, 0).is_some());
        assert!(mapping.bytes(0xfff, 2).is_none());
        assert!(mapping.bytes(usize::MAX, 2).is_none());
    }

    #[test]
    fn access_does_not_cross_a_gap() {
        let ram = memory(&[(0x1000, 0x1000), (0x8000, 0x1000)]);
        let mut two = [0xff; 2];

        ram.read(0x1000, &mut two).unwrap();
        assert_eq!(two, [0, 0]);
        ram.write(0x1ffe, &[1, 2]).unwrap();
        ram.write(0x8000, &[3, 4]).unwrap();
        ram.read(0x1ffe, &mut two).unwrap();
        assert_eq!(two, [1, 2]);
        ram.read(0x8000, &mut two).unwrap();
        assert_eq!(two, [3, 4]);

        for address in [0, 0xfff, 0x1fff, 0x2000, 0x7fff, 0x8fff, u64::MAX] {
            assert!(ram.write(address, &[9, 9]).is_none(), "{address:#x}");
            assert!(ram.read(address, &mut two).is_none(), "{address:#x}");
        }
        // A rejected write changes nothing, not even the part that would fit.
        ram.read(0x1ffe, &mut two).unwrap();
        assert_eq!(two, [1, 2]);
        ram.read(0x8000, &mut two).unwrap();
        assert_eq!(two, [3, 4]);
    }

    #[test]
    fn access_crosses_adjacent_ranges() {
        // In guest order, the middle range is last in the file.
        let ram = memory(&[(0x1000, 0x1000), (0x3000, 0x1000), (0x2000, 0x1000)]);
        ram.start_recording();
        let data: Vec<u8> = (0..0x1004u32).map(|i| (i % 251) as u8 + 1).collect();
        ram.write(0x1ffe, &data).unwrap();
        let mut copy = vec![0; data.len()];
        ram.read(0x1ffe, &mut copy).unwrap();
        assert_eq!(copy, data);
        for (address, index) in [(0x1fff, 1), (0x2000, 2), (0x2fff, 0x1001), (0x3001, 0x1003)] {
            let mut byte = [0];
            ram.read(address, &mut byte).unwrap();
            assert_eq!(byte, [data[index]], "{address:#x}");
        }
        let changed = ram.take_changed_pages();
        let mut pages: Vec<_> = changed.iter().flat_map(ChangedPages::addresses).collect();
        pages.sort_unstable();
        assert_eq!(pages, [0x1000, 0x2000, 0x3000]);

        assert!(ram.write(0x3fff, &[1, 1]).is_none());
        assert!(ram.write(0xfff, &[1; 0x3001]).is_none());
        assert_eq!(
            ram.take_changed_pages()
                .iter()
                .map(|c| c.addresses().count())
                .sum::<usize>(),
            0
        );
    }

    #[test]
    fn parts_of_segments() {
        let ram = memory(&[(0x1000, 0x1000), (0x2000, 0x1000)]);
        let mut segments = ram.segments(0x1ffc, 8).unwrap();
        ram.append(&mut segments, 0x1000, 0).unwrap();
        ram.append(&mut segments, 0x1000, 3).unwrap();
        assert!(ram.append(&mut segments, 0x2ffc, 5).is_none());
        assert_eq!(segments.len(), 11);

        ram.write_at(&segments, 0, &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11])
            .unwrap();
        for offset in 0..=11u8 {
            for len in 0..=11 - offset {
                let mut data = vec![0; len.into()];
                ram.read_at(&segments, offset.into(), &mut data).unwrap();
                let expected: Vec<u8> = (offset + 1..=offset + len).collect();
                assert_eq!(data, expected);
                let (ranges, covered) = ram
                    .host_ranges(&segments, offset.into(), len.into(), 9)
                    .unwrap();
                assert_eq!(covered, u64::from(len));
                assert!(ranges.iter().all(|range| range.iov_len != 0));
            }
        }
        let (ranges, covered) = ram.host_ranges(&segments, 2, 9, 2).unwrap();
        assert_eq!((ranges.len(), covered), (2, 6));
        assert!(ram.host_ranges(&segments, 2, 10, 2).is_none());
        assert!(ram.write_at(&segments, 11, &[1]).is_none());
        assert!(ram.write_at(&segments, u64::MAX, &[1]).is_none());
        assert!(ram.read_at(&segments, 10, &mut [0, 0]).is_none());
    }

    #[test]
    fn numbers_are_aligned_and_little_endian() {
        let ram = memory(&[(0x1000, 0x1000)]);
        let segments = ram.segments(0x1ff0, 0x10).unwrap();
        ram.store_u16(&segments, 14, 0x1234).unwrap();
        let mut bytes = [0; 2];
        ram.read(0x1ffe, &mut bytes).unwrap();
        assert_eq!(bytes, [0x34, 0x12]);
        assert_eq!(ram.load_u16(&segments, 14), Some(0x1234));
        assert_eq!(ram.load_u16(&segments, 13), None);
        assert_eq!(ram.load_u16(&segments, 15), None);
        assert_eq!(ram.load_u16(&segments, 16), None);
        assert!(ram.store_u16(&segments, 1, 1).is_none());
    }

    #[test]
    fn ranges_do_not_share_memory() {
        let starts = [0x1000, 0x8000, 0x2_0000];
        let ram = memory(&starts.map(|start| (start, 0x1000)));
        for (value, start) in (1..).zip(starts) {
            ram.write(start, &[value; 0x1000]).unwrap();
        }
        for (value, start) in (1..).zip(starts) {
            let mut page = [0; 0x1000];
            ram.read(start, &mut page).unwrap();
            assert_eq!(page, [value; 0x1000], "{start:#x}");
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri has no memfd")]
    fn memory_is_gone_only_after_it_is_unmapped() {
        use std::os::unix::fs::MetadataExt;
        let ram = Arc::new(memory(&[(0, 0x1000)]));
        // Another mapping could get the same address later, but not the same file.
        let start = format!("{:x}-", ram.mapping.host.as_ptr().addr());
        let maps = || std::fs::read_to_string("/proc/self/maps").unwrap();
        let line = maps()
            .lines()
            .find(|l| l.starts_with(&start))
            .unwrap()
            .to_owned();
        // The descriptor would keep the memory, too.
        let link = format!("/proc/self/fd/{}", ram.mapping.file.as_raw_fd());
        let inode = |path: &str| std::fs::metadata(path).ok().map(|m| (m.dev(), m.ino()));
        let file = inode(&link).unwrap();
        let watch = Arc::new(ram.watch());
        let (sender, unmapped) = std::sync::mpsc::channel();
        let seen = Arc::clone(&watch);
        ram.mapping.after_unmap.set(move || {
            sender
                .send((
                    maps().contains(&line),
                    inode(&link) == Some(file),
                    seen.is_gone(),
                ))
                .unwrap();
        });
        let other = Arc::clone(&ram);
        drop(ram);
        assert!(!watch.is_gone());
        assert!(unmapped.try_recv().is_err());
        drop(other);
        assert_eq!(unmapped.try_recv(), Ok((false, false, false)));
        assert!(watch.is_gone());
    }

    /// A page of another thread, which a failure to map the RAM must not touch.
    struct OtherPage(*mut u8);

    impl OtherPage {
        const CONTENT: [u8; 0x1000] = [0xa5; 0x1000];

        /// `None` if somebody uses the address.
        fn at(address: *mut libc::c_void) -> Option<Self> {
            let access = libc::PROT_READ | libc::PROT_WRITE;
            let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_FIXED_NOREPLACE;
            // SAFETY: with this flag, the kernel does not replace existing memory.
            let page = unsafe { libc::mmap(address, 0x1000, access, flags, -1, 0) };
            if page != address {
                assert_eq!(page, libc::MAP_FAILED);
                return None;
            }
            // SAFETY: the page is new, writable and only used here.
            unsafe { ptr::copy_nonoverlapping(Self::CONTENT.as_ptr(), page.cast(), 0x1000) };
            Some(Self(page.cast()))
        }

        /// The kernel copies the content, so a page that is gone is an error and no crash.
        fn is_kept(&self) -> bool {
            let mut content = [0; 0x1000];
            let to = libc::iovec {
                iov_base: content.as_mut_ptr().cast(),
                iov_len: 0x1000,
            };
            let from = libc::iovec {
                iov_base: self.0.cast(),
                iov_len: 0x1000,
            };
            // SAFETY: `content` is writable, and the kernel checks the other address.
            let read = unsafe {
                libc::process_vm_readv(libc::getpid(), &raw const to, 1, &raw const from, 1, 0)
            };
            read == 0x1000 && content == Self::CONTENT
        }
    }

    impl Drop for OtherPage {
        fn drop(&mut self) {
            // After a failure of the test, the address can belong to somebody else.
            if self.is_kept() {
                // SAFETY: this is the page from `at`, and nothing else uses it.
                unsafe { libc::munmap(self.0.cast(), 0x1000) };
            }
        }
    }

    const RAM_LEN: usize = HUGE_PAGE + 0x3000;

    /// Other tests map memory at the same time, so a page can be in use by chance.
    fn at_some_time<T>(mut f: impl FnMut() -> Option<T>) -> T {
        (0..100).find_map(|_| f()).unwrap()
    }

    /// Fails to map the RAM, and returns what `failed` found directly after that.
    fn fail_to_map<T>(failed: impl FnOnce(*mut libc::c_void, *mut libc::c_void) -> T) -> T {
        let file = sealed_memfd(RAM_LEN as u64).unwrap();
        // It cannot be mapped for writing.
        let read_only = File::open(format!("/proc/self/fd/{}", file.as_raw_fd())).unwrap();
        let mut found = None;
        let result = map_aligned(&read_only, RAM_LEN, |start, wanted| {
            found = Some(failed(start, wanted));
        });
        assert_eq!(result.unwrap_err().raw_os_error(), Some(libc::EACCES));
        found.unwrap()
    }

    /// The kernel can remove the reservation although it fails. Then another thread gets the
    /// addresses.
    #[test]
    #[cfg_attr(miri, ignore = "Miri has no memfd")]
    fn a_failure_removes_nothing_of_other_threads() {
        for offset in [0, HUGE_PAGE, RAM_LEN - 0x1000] {
            let other = at_some_time(|| {
                fail_to_map(|_, wanted| {
                    let address = wanted.wrapping_byte_add(offset);
                    // SAFETY: a part of the reservation, which nothing uses.
                    assert_eq!(unsafe { libc::munmap(address, 0x1000) }, 0);
                    OtherPage::at(address)
                })
            });
            assert!(other.is_kept(), "{offset:#x}");
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri has no memfd")]
    fn the_page_behind_the_reservation_is_kept() {
        at_some_time(|| {
            // The kernel usually puts the next reservation directly below this one.
            let (next, address) = fail_to_map(|_, wanted| {
                // SAFETY: a part of the reservation, which nothing uses.
                assert_eq!(unsafe { libc::munmap(wanted, 0x1000) }, 0);
                (OtherPage::at(wanted), wanted)
            });
            let next = next?;
            let (start, wanted) = fail_to_map(|start, wanted| (start, wanted));
            assert!(next.is_kept());
            let end = start.wrapping_byte_add(RAM_LEN + HUGE_PAGE);
            (end == address && start != wanted).then_some(())
        });
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri has no memfd")]
    fn nothing_stays_around_the_ram() {
        at_some_time(|| {
            let (start, wanted) = fail_to_map(|start, wanted| (start, wanted));
            if start != wanted {
                OtherPage::at(start)?;
                OtherPage::at(wanted.wrapping_byte_sub(0x1000))?;
            }
            OtherPage::at(wanted.wrapping_byte_add(RAM_LEN))?;
            OtherPage::at(start.wrapping_byte_add(RAM_LEN + HUGE_PAGE - 0x1000))
        });
        at_some_time(|| {
            let file = sealed_memfd(RAM_LEN as u64).unwrap();
            let mapping = Mapping::new(file, RAM_LEN).unwrap();
            let start = mapping.host.as_ptr();
            assert!(start.addr().is_multiple_of(HUGE_PAGE), "{start:?}");
            OtherPage::at(start.wrapping_byte_add(RAM_LEN).cast())
        });
    }

    /// Another program that this process starts must not get the RAM.
    #[test]
    #[cfg_attr(miri, ignore = "Miri has no memfd")]
    fn the_descriptor_is_closed_for_other_programs() {
        let file = sealed_memfd(0x1000).unwrap();
        // SAFETY: the call has no memory operand.
        let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFD) };
        assert_eq!(flags, libc::FD_CLOEXEC);
    }

    #[test]
    fn a_vm_without_ram_is_rejected() {
        assert!(GuestMemory::new(&[]).is_err());
    }
}
