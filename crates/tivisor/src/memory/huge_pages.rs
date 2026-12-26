//! 2 MiB pages of the host for guest RAM (S-M3, D-11).
//!
//! The kernel can map a 2 MiB page only if the guest address, the host address and the
//! offset in the file have the same position in a block of 2 MiB. [`GuestMemory::new`]
//! arranges that. This file asks for the pages and finds out whether they are there.

use std::fmt;
use std::fs::File;
use std::io;
use std::ops::Range;
use std::os::fd::AsRawFd;
use std::thread;
use std::time::Duration;

use super::{GuestMemory, Mapping};
use crate::host_files::HostFiles;
use crate::range_map::AddressRange;
use crate::vm::VmError;

/// Size of the pages.
pub(super) const HUGE_PAGE: usize = 2 << 20;

/// How many bytes are prepared between two checks for a request to end. This takes less than
/// 0.1 seconds of CPU time. Other sizes were not faster.
const PART: usize = 64 << 20;

/// After so many failures in a row, the rest of a part keeps its small pages. The host then
/// has no free 2 MiB pages at the moment, and each attempt can take long, because the kernel
/// tries to make one. The next part is tried again. Up to 8 failures gave no more pages, but
/// some starts took much longer.
const MAX_FAILURES: u32 = 2;

/// How often a block is tried if the kernel uses its pages at that moment, for example to move
/// them, and how long to wait before the next attempt.
const ATTEMPTS: u32 = 10;
const RETRY: Duration = Duration::from_millis(1);

/// How the RAM of a VM is allocated (D-11).
///
/// The host never decides this, because it changes how long the start takes and how much
/// memory is in use.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RamAllocation {
    /// Pages are allocated when they are first used. They are 2 MiB pages if the settings
    /// `shmem_enabled` and `hugepages-2048kB/shmem_enabled` of the host allow it.
    #[default]
    OnDemand,
    /// All pages are allocated before the VM starts, and then combined to 2 MiB pages. This
    /// works with the usual settings of the host, but every start and every reset takes
    /// longer, and the VM uses all of its RAM from the beginning. The exceptions are `deny`
    /// in `shmem_enabled` and, for some versions of Linux, `never` in
    /// `hugepages-2048kB/shmem_enabled` or `force` in `shmem_enabled` without `inherit` in
    /// the other one.
    ///
    /// This fails if the host has less memory available, or if that is unknown, because the
    /// RAM could then use up the memory of the host. It is only an estimate: if a
    /// cgroup has a lower limit, or other processes use the memory at the same time, the
    /// kernel can end this process instead.
    Prepared,
}

/// Which 2 MiB pages a VM had when its RAM was allocated.
///
/// This is the state at that moment. It does not change while the VM runs, although the
/// kernel can split pages later, or have none for memory that the guest uses later.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RamStatus {
    /// How the RAM was allocated.
    pub allocation: RamAllocation,
    /// Bytes of RAM whose state is known. With [`RamAllocation::Prepared`], everything that
    /// can be in 2 MiB pages is checked. With [`RamAllocation::OnDemand`], it is only the
    /// first block of 2 MiB, as a sample, and nothing is known about the rest. What the
    /// kernel did not tell is not here but in [`Self::unknown`]. Both are 0 if the RAM is too
    /// small for such a page.
    pub checked: u64,
    /// How many of the checked bytes were in 2 MiB pages.
    pub checked_huge: u64,
    /// Bytes that should have been checked too, but the kernel did not tell their state.
    pub unknown: u64,
    /// The first error of requesting or combining the pages. It is only here if some pages
    /// are missing or unknown.
    pub error: Option<String>,
    /// Why the state of some bytes is unknown.
    pub check_error: Option<String>,
}

impl RamStatus {
    /// Whether everything that should be checked was in 2 MiB pages. See [`Self::checked`]
    /// for how little that can be.
    pub fn check_passed(&self) -> bool {
        !self.pages_missing() && self.unknown == 0
    }

    /// Whether some of the checked bytes were not in 2 MiB pages.
    pub fn pages_missing(&self) -> bool {
        self.checked_huge < self.checked
    }
}

/// For the warning if [`RamStatus::check_passed`] is false.
impl fmt::Display for RamStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.allocation {
            _ if !self.pages_missing() => write!(
                f,
                "cannot check whether the host gave 2 MiB pages for the guest RAM; without them, \
                 the VM is slower"
            )?,
            RamAllocation::OnDemand => write!(
                f,
                "the host gave no 2 MiB page for the first guest RAM, so the VM is probably \
                 slower; this needs free pages, and in /sys/kernel/mm/transparent_hugepage \
                 \"advise\" in shmem_enabled and \"inherit\" in hugepages-2048kB/shmem_enabled, \
                 or other settings that allow it"
            )?,
            RamAllocation::Prepared => write!(
                f,
                "the host gave 2 MiB pages for only {} of {} MiB of guest RAM, which makes the VM \
                 slower",
                self.checked_huge >> 20,
                self.checked >> 20
            )?,
        }
        if let Some(error) = &self.error {
            write!(f, " ({error})")?;
        }
        if let Some(error) = &self.check_error {
            write!(
                f,
                " (the state of {} MiB is unknown: {error})",
                self.unknown >> 20
            )?;
        }
        Ok(())
    }
}

/// A way to allocate RAM that was checked for its size.
///
/// Without the check, [`RamAllocation::Prepared`] could use up the memory of the host. The RAM
/// is therefore only prepared with this value.
#[derive(Debug)]
pub(crate) struct CheckedAllocation<'a> {
    allocation: RamAllocation,
    /// The size of the RAM.
    len: u64,
    files: &'a HostFiles,
}

impl<'a> CheckedAllocation<'a> {
    /// Checks whether the host has enough memory for RAM in `ranges`, if all of it is
    /// allocated at once.
    ///
    /// This allocates nothing. It belongs after the RAM of the previous VM is gone, and before
    /// the new RAM is mapped, so that a limit for the addresses of the process comes second.
    pub(crate) fn new(
        files: &'a HostFiles,
        allocation: RamAllocation,
        ranges: &[AddressRange],
    ) -> Result<Self, VmError> {
        let len = ranges.iter().map(|r| r.len()).sum();
        if allocation == RamAllocation::Prepared {
            let available = available_memory(files).map_err(VmError::AvailableMemoryUnknown)?;
            check_available(len, available).map_err(VmError::AllocateRam)?;
        }
        Ok(Self {
            allocation,
            len,
            files,
        })
    }
}

impl GuestMemory {
    /// Requests 2 MiB pages, allocates what `allocation` says, and finds out which pages
    /// the host gave. Without 2 MiB pages, the RAM is still usable.
    ///
    /// This must be called before anything uses the RAM: the request has no effect on pages
    /// that exist. The RAM stays zero. It ends early with [`VmError::Canceled`] if `canceled`
    /// returns true.
    ///
    /// # Panics
    ///
    /// If `allocation` was checked for less RAM.
    pub(crate) fn prepare(
        &self,
        allocation: &CheckedAllocation<'_>,
        canceled: &dyn Fn() -> bool,
    ) -> Result<RamStatus, VmError> {
        let len: u64 = self.placements.iter().map(|p| p.guest.len()).sum();
        assert!(
            len <= allocation.len,
            "the RAM is larger than what was checked"
        );
        // Miri knows neither the advice nor the pages of the host.
        if cfg!(miri) {
            return Ok(RamStatus::default());
        }
        let parts: Vec<_> = self
            .placements
            .iter()
            .map(|p| p.offset..p.offset + p.guest.len() as usize)
            .collect();
        prepare(
            &self.mapping,
            &parts,
            allocation.allocation,
            allocation.files.pagemap.file(),
            canceled,
        )
    }
}

/// The part of `range` that consists of whole blocks of 2 MiB. It can be empty.
fn whole_blocks(range: &Range<usize>) -> Range<usize> {
    let end = range.end - range.end % HUGE_PAGE;
    range.start.next_multiple_of(HUGE_PAGE).min(end)..end
}

/// Bytes that the kernel can give to processes now, as it estimates.
pub(crate) fn available_memory(files: &HostFiles) -> io::Result<u64> {
    available(&read_meminfo(files)?)
}

fn read_meminfo(files: &HostFiles) -> io::Result<String> {
    #[cfg(test)]
    if let Some(read) = tests::MEMINFO.get() {
        return read();
    }
    files.meminfo.read()
}

/// `pagemap` tells the state of the pages. A process may not be allowed to read it.
fn prepare(
    mapping: &Mapping,
    ranges: &[Range<usize>],
    allocation: RamAllocation,
    pagemap: io::Result<&File>,
    canceled: &dyn Fn() -> bool,
) -> Result<RamStatus, VmError> {
    let mut error = None;
    // This fails only if the kernel has no support for such pages.
    if let Err(e) = mapping.advise(0..mapping.len, libc::MADV_HUGEPAGE) {
        error = Some(e);
    }
    let checked: Vec<_> = match allocation {
        RamAllocation::OnDemand => {
            let mut blocks = ranges.iter().map(whole_blocks);
            let sample = blocks.find(|b| !b.is_empty());
            let sample = sample.map(|b| b.start..b.start + HUGE_PAGE);
            if let Some(sample) = &sample {
                // One access is enough for the kernel to choose the size of the page. It does
                // not change the content.
                populate(mapping, sample.start..sample.start + 0x1000)
                    .map_err(VmError::AllocateRam)?;
            }
            sample.into_iter().collect()
        }
        RamAllocation::Prepared => {
            allocate_all(mapping, ranges, canceled, &mut error)?;
            ranges.iter().map(whole_blocks).collect()
        }
    };
    let mut status = RamStatus {
        allocation,
        ..RamStatus::default()
    };
    for blocks in checked.into_iter().filter(|b| !b.is_empty()) {
        let mut left = blocks.clone();
        let result = match &pagemap {
            Ok(file) => huge_bytes(mapping, &mut left, file, &mut status.checked_huge),
            Err(e) => Err(e.to_string()),
        };
        // The part before an error is known.
        status.checked += (blocks.len() - left.len()) as u64;
        status.unknown += left.len() as u64;
        if let Err(e) = result {
            status.check_error.get_or_insert(e);
        }
    }
    if !status.check_passed() {
        status.error = error.map(|e| describe(&e, allocation));
    }
    Ok(status)
}

/// Describes an error of requesting or combining the pages.
fn describe(error: &io::Error, allocation: RamAllocation) -> String {
    match error.raw_os_error() {
        Some(libc::EINVAL) if allocation == RamAllocation::Prepared => format!(
            "{error}; the host forbids them, for example with \"deny\" in \
             /sys/kernel/mm/transparent_hugepage/shmem_enabled, with \"never\" in \
             hugepages-2048kB/shmem_enabled there, or with \"force\" in the first one unless \
             the second one is \"inherit\""
        ),
        _ => error.to_string(),
    }
}

/// Allocates all pages of `ranges` and combines them. `error` receives the first error of
/// combining them.
fn allocate_all(
    mapping: &Mapping,
    ranges: &[Range<usize>],
    canceled: &dyn Fn() -> bool,
    error: &mut Option<io::Error>,
) -> Result<(), VmError> {
    for range in ranges {
        let mut start = range.start;
        while start < range.end {
            if canceled() {
                return Err(VmError::Canceled);
            }
            let part = start..range.end.min((start + 1).next_multiple_of(PART));
            start = part.end;
            populate(mapping, part.clone()).map_err(VmError::AllocateRam)?;
            let combine = |blocks| mapping.advise(blocks, libc::MADV_COLLAPSE);
            combine_blocks(whole_blocks(&part), combine, canceled, error)?;
        }
    }
    Ok(())
}

/// Combines the pages of whole blocks with `combine`, as far as that is possible.
fn combine_blocks(
    blocks: Range<usize>,
    mut combine: impl FnMut(Range<usize>) -> io::Result<()>,
    canceled: &dyn Fn() -> bool,
    error: &mut Option<io::Error>,
) -> Result<(), VmError> {
    if blocks.is_empty() || combine(blocks.clone()).is_ok() {
        return Ok(());
    }
    // Something failed. Find out where, and save the rest.
    let mut failures = 0;
    for block in blocks.step_by(HUGE_PAGE) {
        if canceled() {
            return Err(VmError::Canceled);
        }
        match combine_block(block..block + HUGE_PAGE, &mut combine) {
            Ok(()) => failures = 0,
            Err(e) => {
                error.get_or_insert(e);
                failures += 1;
            }
        }
        if failures >= MAX_FAILURES {
            break;
        }
    }
    Ok(())
}

/// Combines the pages of one block.
fn combine_block(
    block: Range<usize>,
    combine: &mut impl FnMut(Range<usize>) -> io::Result<()>,
) -> io::Result<()> {
    let mut attempts = 1;
    loop {
        match combine(block.clone()) {
            Err(e) if e.raw_os_error() == Some(libc::EAGAIN) && attempts < ATTEMPTS => {
                attempts += 1;
                thread::sleep(RETRY);
            }
            result => return result,
        }
    }
}

/// Allocates all pages of a range. Without this, a lack of memory would end the process at
/// the first access.
fn populate(mapping: &Mapping, range: Range<usize>) -> io::Result<()> {
    loop {
        match mapping.advise(range.clone(), libc::MADV_POPULATE_WRITE) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            // An access would have caused SIGBUS.
            Err(e) if e.raw_os_error() == Some(libc::EFAULT) => {
                return Err(io::Error::new(
                    io::ErrorKind::OutOfMemory,
                    "the host does not allow more shared memory",
                ));
            }
            result => return result,
        }
    }
}

/// Refuses RAM that the host cannot have. The kernel would not refuse it, but end processes
/// until there is enough memory, and these can be other VMs.
///
/// This is only an estimate. It does not see the limit of a cgroup, or what other processes
/// allocate later. The kernel can then still end this process.
fn check_available(needed: u64, available: u64) -> io::Result<()> {
    if needed <= available {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::OutOfMemory,
        format!(
            "{} MiB are needed at once, but only {} MiB are available",
            needed >> 20,
            available >> 20
        ),
    ))
}

/// Bytes that the kernel can give to processes, according to `/proc/meminfo`.
fn available(meminfo: &str) -> io::Result<u64> {
    let mut lines = meminfo.lines();
    let value = lines.find_map(|l| l.strip_prefix("MemAvailable:"));
    let kib = value.and_then(|v| v.trim().strip_suffix("kB")?.trim().parse::<u64>().ok());
    let bytes = kib.and_then(|kib| kib.checked_mul(1024));
    bytes.ok_or_else(|| io::Error::other("it has no valid MemAvailable"))
}

/// The argument of `PAGEMAP_SCAN`, `struct pm_scan_arg`.
#[repr(C)]
#[derive(Default)]
struct ScanArgument {
    size: u64,
    flags: u64,
    start: u64,
    end: u64,
    walk_end: u64,
    vec: u64,
    vec_len: u64,
    max_pages: u64,
    category_inverted: u64,
    category_mask: u64,
    category_anyof_mask: u64,
    return_mask: u64,
}

/// `struct page_region`
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct PageRegion {
    start: u64,
    end: u64,
    categories: u64,
}

/// Asks the kernel how many bytes of a range are mapped with 2 MiB pages, and adds them to
/// `huge`. Whatever the result is, `range` becomes the part that is still unknown.
fn huge_bytes(
    mapping: &Mapping,
    range: &mut Range<usize>,
    pagemap: &File,
    huge: &mut u64,
) -> Result<(), String> {
    // `_IOWR('f', 16, struct pm_scan_arg)`
    const PAGEMAP_SCAN: libc::Ioctl = 0xc060_6610_u32 as libc::Ioctl;
    const PAGE_IS_HUGE: u64 = 1 << 6;
    const { assert!(size_of::<ScanArgument>() == 0x60) };

    let base = mapping.host.as_ptr() as u64;
    let end = base + range.end as u64;
    let mut regions = [PageRegion::default(); 64];
    while range.start < range.end {
        let start = base + range.start as u64;
        let mut argument = ScanArgument {
            size: size_of::<ScanArgument>() as u64,
            start,
            end,
            vec: regions.as_mut_ptr() as u64,
            vec_len: regions.len() as u64,
            category_mask: PAGE_IS_HUGE,
            return_mask: PAGE_IS_HUGE,
            ..ScanArgument::default()
        };
        // SAFETY: the kernel writes only to `argument`, which has the size that the number
        // of the operation says, and to `regions`, whose length is given. Without flags, it
        // only reads the page tables of the range.
        let count = unsafe { libc::ioctl(pagemap.as_raw_fd(), PAGEMAP_SCAN, &mut argument) };
        if count < 0 {
            return Err(io::Error::last_os_error().to_string());
        }
        if argument.walk_end <= start {
            return Err("the kernel does not tell the size of pages".into());
        }
        let found = regions.iter().take(count as usize);
        *huge += found.map(|r| r.end - r.start).sum::<u64>();
        range.start = (argument.walk_end.min(end) - base) as usize;
    }
    Ok(())
}

#[cfg(test)]
pub(super) mod tests;
