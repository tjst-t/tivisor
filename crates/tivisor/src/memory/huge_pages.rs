//! 2 MiB pages of the host for guest RAM (S-M3, D-11).
//!
//! The kernel can map a 2 MiB page only if the guest address, the host address and the
//! offset in the file have the same position in a block of 2 MiB. [`GuestMemory::new`]
//! arranges that. This file asks for the pages and finds out whether they are there.

use std::fmt;
use std::fs::{self, File};
use std::io;
use std::ops::Range;
use std::os::fd::AsRawFd;
use std::thread;
use std::time::Duration;

use super::{GuestMemory, Mapping};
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
    /// Pages are allocated when they are first used. They are 2 MiB pages if the setting
    /// `shmem_enabled` of the host allows it.
    #[default]
    OnDemand,
    /// All pages are allocated before the VM starts, and then combined to 2 MiB pages. This
    /// does not need a setting of the host, but every start and every reset takes longer,
    /// and the VM uses all of its RAM from the beginning.
    ///
    /// This fails if the host has less memory available. That is only an estimate: if a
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
    /// Bytes of RAM that were checked. With [`RamAllocation::Prepared`], this is everything
    /// that can be in 2 MiB pages. With [`RamAllocation::OnDemand`], it is only the first
    /// 2 MiB, as a sample, and nothing is known about the rest. It is 0 if the RAM is too
    /// small for such a page.
    pub checked: u64,
    /// How many of the checked bytes were in 2 MiB pages.
    pub checked_huge: u64,
    /// The first error of the kernel, if there was one.
    pub error: Option<String>,
}

impl RamStatus {
    /// Whether everything that was checked was in 2 MiB pages. See [`Self::checked`] for how
    /// little that can be.
    pub fn check_passed(&self) -> bool {
        self.checked_huge == self.checked
    }
}

/// For the warning if [`RamStatus::check_passed`] is false.
impl fmt::Display for RamStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.allocation {
            RamAllocation::OnDemand => write!(
                f,
                "the host gave no 2 MiB page for the first guest RAM, so the VM is probably \
                 slower; this needs free pages, and \"advise\" or more in \
                 /sys/kernel/mm/transparent_hugepage/shmem_enabled"
            )?,
            RamAllocation::Prepared => write!(
                f,
                "the host gave 2 MiB pages for only {} of {} MiB of guest RAM, which makes the VM \
                 slower",
                self.checked_huge >> 20,
                self.checked >> 20
            )?,
        }
        match &self.error {
            Some(error) => write!(f, " ({error})"),
            None => Ok(()),
        }
    }
}

impl GuestMemory {
    /// Requests 2 MiB pages, allocates what `allocation` says, and finds out which pages
    /// the host gave. Without 2 MiB pages, the RAM is still usable.
    ///
    /// This must be called before anything uses the RAM: the request has no effect on pages
    /// that exist. The RAM stays zero. It ends early with [`VmError::Canceled`] if `canceled` returns true.
    pub(crate) fn prepare(
        &self,
        allocation: RamAllocation,
        canceled: &dyn Fn() -> bool,
    ) -> Result<RamStatus, VmError> {
        // Miri knows neither the advice nor the pages of the host.
        if cfg!(miri) {
            return Ok(RamStatus::default());
        }
        let parts: Vec<_> = self
            .placements
            .iter()
            .map(|p| p.offset..p.offset + p.guest.len() as usize)
            .collect();
        prepare(&self.mapping, &parts, allocation, canceled)
    }
}

/// The part of `range` that consists of whole blocks of 2 MiB. It can be empty.
fn whole_blocks(range: &Range<usize>) -> Range<usize> {
    let end = range.end - range.end % HUGE_PAGE;
    range.start.next_multiple_of(HUGE_PAGE).min(end)..end
}

fn prepare(
    mapping: &Mapping,
    ranges: &[Range<usize>],
    allocation: RamAllocation,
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
            let total = ranges.iter().map(|r| r.len() as u64).sum();
            check_available(total).map_err(VmError::AllocateRam)?;
            allocate_all(mapping, ranges, canceled, &mut error)?;
            ranges.iter().map(whole_blocks).collect()
        }
    };
    let mut status = RamStatus {
        allocation,
        ..RamStatus::default()
    };
    for blocks in checked.into_iter().filter(|b| !b.is_empty()) {
        status.checked += blocks.len() as u64;
        match huge_bytes(mapping, blocks) {
            Ok(huge) => status.checked_huge += huge,
            Err(e) => {
                error.get_or_insert(e);
            }
        }
    }
    if !status.check_passed() {
        status.error = error.map(|e| e.to_string());
    }
    Ok(status)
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
            let blocks = whole_blocks(&part);
            if blocks.is_empty() || mapping.advise(blocks.clone(), libc::MADV_COLLAPSE).is_ok() {
                continue;
            }
            // Something failed. Find out where, and save the rest.
            let mut failures = 0;
            for block in blocks.step_by(HUGE_PAGE) {
                if canceled() {
                    return Err(VmError::Canceled);
                }
                match collapse(mapping, block..block + HUGE_PAGE) {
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
        }
    }
    Ok(())
}

/// Combines the pages of one block.
fn collapse(mapping: &Mapping, block: Range<usize>) -> io::Result<()> {
    let mut attempts = 1;
    loop {
        match mapping.advise(block.clone(), libc::MADV_COLLAPSE) {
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
fn check_available(needed: u64) -> io::Result<()> {
    let Ok(text) = fs::read_to_string("/proc/meminfo") else {
        return Ok(());
    };
    match available(&text) {
        Some(available) if needed > available => Err(io::Error::new(
            io::ErrorKind::OutOfMemory,
            format!(
                "{} MiB are needed at once, but only {} MiB are available",
                needed >> 20,
                available >> 20
            ),
        )),
        _ => Ok(()),
    }
}

/// Bytes that the kernel can give to processes, according to `/proc/meminfo`.
fn available(meminfo: &str) -> Option<u64> {
    let line = meminfo
        .lines()
        .find_map(|l| l.strip_prefix("MemAvailable:"))?;
    let kib: u64 = line.trim().strip_suffix("kB")?.trim().parse().ok()?;
    kib.checked_mul(1024)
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

/// Asks the kernel how many bytes of a range are mapped with 2 MiB pages.
fn huge_bytes(mapping: &Mapping, range: Range<usize>) -> io::Result<u64> {
    // `_IOWR('f', 16, struct pm_scan_arg)`
    const PAGEMAP_SCAN: libc::Ioctl = 0xc060_6610_u32 as libc::Ioctl;
    const PAGE_IS_HUGE: u64 = 1 << 6;
    const { assert!(size_of::<ScanArgument>() == 0x60) };

    let pagemap = File::open("/proc/self/pagemap")?;
    let base = mapping.host.as_ptr() as u64;
    let end = base + range.end as u64;
    let mut start = base + range.start as u64;
    let mut regions = [PageRegion::default(); 64];
    let mut huge = 0;
    while start < end {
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
            return Err(io::Error::last_os_error());
        }
        let found = regions.iter().take(count as usize);
        huge += found.map(|r| r.end - r.start).sum::<u64>();
        if argument.walk_end <= start {
            return Err(io::Error::other(
                "the kernel does not tell the size of pages",
            ));
        }
        start = argument.walk_end;
    }
    Ok(huge)
}

#[cfg(test)]
pub(super) mod tests;
