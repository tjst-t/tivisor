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
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use super::{GuestMemory, HugePageError, HugePageSize, Mapping};
use crate::host_files::HostFiles;
use crate::range_map::AddressRange;
use crate::seccomp::{self, Allowed};
use crate::vm::VmError;

/// Size of the pages.
pub(super) const HUGE_PAGE: usize = 2 << 20;

/// Size of a small page.
const PAGE: usize = 0x1000;

/// How many bytes a thread prepares between two checks for a request to end. This takes less than
/// 0.1 seconds of CPU time. Other sizes were not faster.
const PART: usize = 64 << 20;

/// How many threads prepare the RAM at most, and how much RAM there has to be for each. More
/// threads were hardly faster or even slower, because the kernel lets them wait for each other,
/// and they would take the CPUs from other VMs.
const MAX_THREADS: usize = 8;
const RAM_PER_THREAD: u64 = 256 << 20;

/// After so many failures in a row, the rest of a part keeps its small pages. The host then
/// has no free 2 MiB pages at the moment, and each attempt can take long, because the kernel
/// tries to make one. The next part is tried again. Up to 8 failures gave no more pages, but
/// some starts took much longer.
const MAX_FAILURES: u32 = 2;

/// How often a block is tried if the kernel uses its pages at that moment, for example to move
/// them, and how long to wait before the next attempt.
const ATTEMPTS: u32 = 10;
const RETRY: Duration = Duration::from_millis(1);

/// How long the kernel may return no memory of the previous VM before that counts as the end, how much
/// time it has for each GiB of RAM, and how often to look. In a VM for tests with Linux 6.12, it needed
/// up to 9 seconds for each GiB, with pauses of up to 2.6 seconds.
const LONGEST_PAUSE: Duration = Duration::from_secs(30);
const RETURN_PER_GIB: Duration = Duration::from_secs(30);
const LOOK_INTERVAL: Duration = Duration::from_millis(50);
/// More memory only counts as returned if it is at least this much. Other programs change the amount
/// all the time, too, and the wait would go on because of that.
const LEAST_RETURN: u64 = 16 << 20;
/// After this time, the user learns why nothing happens.
const QUIET_WAIT: Duration = Duration::from_secs(1);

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
    /// All pages are allocated before the VM starts, and combined to 2 MiB pages. This
    /// works with the usual settings of the host, but every start and every reset takes
    /// longer, and the VM uses all of its RAM from the beginning. Up to 8 threads do it at the
    /// same time, but not more than this process had CPUs when it began, and only with at least
    /// 256 MiB of RAM for each. The exceptions from the usual settings are `deny`
    /// in `shmem_enabled` and, for some versions of Linux, `never` in
    /// `hugepages-2048kB/shmem_enabled` or `force` in `shmem_enabled` without `inherit` in
    /// the other one.
    ///
    /// This fails if the host has less memory available, or if that is unknown, because the
    /// RAM could then use up the memory of the host. It is only an estimate: if a
    /// cgroup has a lower limit, or other processes use the memory at the same time, the
    /// kernel can end this process instead.
    Prepared,
    /// All pages are allocated before the VM starts, from those of this size that the
    /// administrator of the host has reserved (hugetlb). Nobody else can use the reserved pages, and
    /// the fragmentation of the memory does not matter.
    ///
    /// The RAM has to be a multiple of the size. If the host does not have or give enough pages,
    /// this fails, and no other pages are used instead. A reset returns the pages before it takes new
    /// ones, so it fails too if somebody else was faster. If the kernel may add pages, it can return
    /// their memory slowly, and a reset waits as long as that goes on. A request to end waits until each
    /// thread has its current page, which can take some seconds for 1 GiB.
    ///
    /// [`Host::open_huge_page_counters`](crate::host::Host::open_huge_page_counters) lets the error
    /// tell how many pages the host has.
    Reserved(HugePageSize),
}

impl RamAllocation {
    /// The size of the pages that the host has to reserve.
    pub fn reserved_page(self) -> Option<HugePageSize> {
        match self {
            Self::OnDemand | Self::Prepared => None,
            Self::Reserved(page) => Some(page),
        }
    }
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
    /// small for such a page. With [`RamAllocation::Reserved`], it is all of the RAM.
    pub checked: u64,
    /// How many of the checked bytes were in 2 MiB pages, or in the reserved ones.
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
            // Reserved pages are never missing.
            RamAllocation::Prepared | RamAllocation::Reserved(_) => write!(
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
    /// How long this has waited for the memory of the last VM.
    waited: Duration,
    files: &'a HostFiles,
}

impl<'a> CheckedAllocation<'a> {
    /// Checks whether the host has enough memory for RAM in `ranges`, if all of it is
    /// allocated at once.
    ///
    /// This allocates nothing. It belongs before the new RAM is mapped, so that a limit for the
    /// addresses of the process comes second.
    pub(crate) fn new(
        files: &'a HostFiles,
        allocation: RamAllocation,
        ranges: &[AddressRange],
    ) -> Result<Self, VmError> {
        Self::check(files, allocation, ranges, None, &|| false)
    }

    /// The same after the RAM of the previous VM is gone. The host may need some time until others
    /// can have its pages, and this waits for them. If that takes long, it calls `tell` once. It gives
    /// up with [`VmError::Canceled`] soon after `canceled` returns true.
    pub(crate) fn after_vm(
        files: &'a HostFiles,
        allocation: RamAllocation,
        ranges: &[AddressRange],
        tell: &mut dyn FnMut(),
        canceled: &dyn Fn() -> bool,
    ) -> Result<Self, VmError> {
        Self::check(files, allocation, ranges, Some(tell), canceled)
    }

    fn check(
        files: &'a HostFiles,
        allocation: RamAllocation,
        ranges: &[AddressRange],
        after_vm: Option<&mut dyn FnMut()>,
        canceled: &dyn Fn() -> bool,
    ) -> Result<Self, VmError> {
        let mut waited = Duration::ZERO;
        let len = ranges.iter().map(|r| r.len()).sum();
        if allocation == RamAllocation::Prepared {
            let available = available_memory(files).map_err(VmError::AvailableMemoryUnknown)?;
            check_available(len, available).map_err(VmError::AllocateRam)?;
        }
        if let Some(page) = allocation.reserved_page() {
            if !len.is_multiple_of(page.bytes()) {
                return Err(VmError::HugePages(HugePageError::Size { ram: len, page }));
            }
            let start = Instant::now();
            let clock = Clock {
                now: &|| start.elapsed(),
                sleep: &thread::sleep,
            };
            let mut look = || look_for_pages(files, len / page.bytes(), page);
            waited = check_pages(len, after_vm, &mut look, canceled, &clock)?;
        }
        Ok(Self {
            allocation,
            len,
            waited,
            files,
        })
    }

    /// Creates the RAM in the right kind of pages. They still have to be prepared.
    pub(crate) fn create(&self, ranges: &[AddressRange]) -> Result<GuestMemory, VmError> {
        match self.allocation.reserved_page() {
            None => GuestMemory::new(ranges).map_err(VmError::AllocateRam),
            Some(page) => {
                GuestMemory::in_reserved_pages(ranges, page, &|| self.files.huge_page_pool(page))
                    .map_err(|e| after_wait(e, self.waited))
            }
        }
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
    /// If `allocation` was checked for less RAM, or the RAM has pages for another one.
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
        assert_eq!(
            self.mapping.reserved,
            allocation.allocation.reserved_page(),
            "the RAM has other pages than what was checked"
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
            threads(len, allocation.files.cpus),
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

/// How many threads prepare RAM of this size, with the calling one.
fn threads(len: u64, cpus: usize) -> usize {
    let useful = usize::try_from(len / RAM_PER_THREAD).unwrap_or(MAX_THREADS);
    useful.min(cpus).clamp(1, MAX_THREADS)
}

/// `threads` is only for [`RamAllocation::Prepared`]. `pagemap` tells the state of the pages. A
/// process may not be allowed to read it.
fn prepare(
    mapping: &Mapping,
    ranges: &[Range<usize>],
    allocation: RamAllocation,
    threads: usize,
    pagemap: io::Result<&File>,
    canceled: &dyn Fn() -> bool,
) -> Result<RamStatus, VmError> {
    let mut error = None;
    let advise = |range, advice| mapping.advise(range, advice);
    if let Some(page) = mapping.reserved {
        allocate_all(&advise, ranges, threads, Some(page), canceled)?;
        // The file has no other pages.
        let len = ranges.iter().map(|r| r.len() as u64).sum();
        return Ok(RamStatus {
            allocation,
            checked: len,
            checked_huge: len,
            ..RamStatus::default()
        });
    }
    // This fails only if the kernel has no support for such pages.
    if let Err(e) = advise(0..mapping.len, libc::MADV_HUGEPAGE) {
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
                populate(&advise, sample.start..sample.start + PAGE)
                    .map_err(VmError::AllocateRam)?;
            }
            sample.into_iter().collect()
        }
        RamAllocation::Reserved(_) => unreachable!("the mapping has other pages"),
        RamAllocation::Prepared => {
            let combining = allocate_all(&advise, ranges, threads, None, canceled)?;
            error = error.or(combining);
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

/// Gives the kernel an advice for a part of the RAM ([`Mapping::advise`]).
type Advise<'a> = dyn Fn(Range<usize>, libc::c_int) -> io::Result<()> + Sync + 'a;

/// The system calls of the threads `ram`.
fn allowed() -> Allowed {
    Allowed::common()
}

/// Allocates all pages of `ranges` and combines them. Returns the error if some could not be
/// combined. Pages that the host has `reserved` need not be combined.
///
/// Up to `threads` threads do it, and fewer if the process may not create so many. Only this one
/// asks `canceled`, and all others have ended when this returns.
///
/// # Panics
///
/// If one of the threads panics.
fn allocate_all(
    advise: &Advise<'_>,
    ranges: &[Range<usize>],
    threads: usize,
    reserved: Option<HugePageSize>,
    canceled: &dyn Fn() -> bool,
) -> Result<Option<io::Error>, VmError> {
    let work = Work::new(advise, ranges, reserved);
    // The others would find nothing to do.
    let threads = threads.min(work.parts.len()).max(1);
    let (own, others) = seccomp::with_helpers(
        "ram",
        &allowed(),
        threads - 1,
        || work.run(&|| false),
        || work.run(canceled),
    );
    let mut allocated = 0;
    let (mut combining, mut end) = (None, Ok(()));
    for done in [own].into_iter().chain(others) {
        allocated += done.allocated;
        combining = combining.or(done.combining);
        // The others were only canceled because of the first one.
        if matches!(end, Ok(()) | Err(VmError::Canceled)) && done.end.is_err() {
            end = done.end;
        }
    }
    end?;
    // Forgotten RAM would not be noticed, because the guest gets it when it uses it.
    let len: usize = ranges.iter().map(|r| r.len()).sum();
    assert_eq!(allocated, len, "a part of the RAM was not prepared");
    Ok(combining)
}

/// RAM that several threads prepare. Each of them takes the next part when it has done one.
struct Work<'a> {
    advise: &'a Advise<'a>,
    /// The size of the pages, if the host has reserved them.
    reserved: Option<HugePageSize>,
    parts: Vec<Range<usize>>,
    /// Index of the next part.
    next: AtomicUsize,
    /// The result cannot be used any more, so nobody has to go on.
    stop: AtomicBool,
}

/// What one thread has done.
struct Done {
    /// Bytes.
    allocated: usize,
    /// The first error of combining the pages. The RAM is still usable.
    combining: Option<io::Error>,
    end: Result<(), VmError>,
}

impl<'a> Work<'a> {
    fn new(
        advise: &'a Advise<'a>,
        ranges: &[Range<usize>],
        reserved: Option<HugePageSize>,
    ) -> Self {
        // Two threads must not wait for the same page.
        let size = reserved.map_or(PART, |page| PART.max(page.bytes() as usize));
        let mut parts = Vec::new();
        for range in ranges {
            let mut start = range.start;
            while start < range.end {
                let end = range.end.min((start + 1).next_multiple_of(size));
                parts.push(start..end);
                start = end;
            }
        }
        Self {
            advise,
            reserved,
            parts,
            next: AtomicUsize::new(0),
            stop: AtomicBool::new(false),
        }
    }

    /// Prepares parts until there are no more, or until one of the threads has to give up.
    fn run(&self, canceled: &dyn Fn() -> bool) -> Done {
        /// If this thread panics, the others would otherwise prepare the rest for nothing.
        struct StopOnPanic<'a>(&'a AtomicBool);
        impl Drop for StopOnPanic<'_> {
            fn drop(&mut self) {
                if thread::panicking() {
                    self.0.store(true, Ordering::Relaxed);
                }
            }
        }
        let _stop = StopOnPanic(&self.stop);

        let canceled = || self.stop.load(Ordering::Relaxed) || canceled();
        let mut done = Done {
            allocated: 0,
            combining: None,
            end: Ok(()),
        };
        while let Some(part) = self.parts.get(self.next.fetch_add(1, Ordering::Relaxed)) {
            let result = self.allocate(part, &canceled, &mut done.combining);
            if result.is_err() {
                self.stop.store(true, Ordering::Relaxed);
                done.end = result;
                break;
            }
            done.allocated += part.len();
        }
        done
    }

    /// Allocates one part, in 2 MiB pages if that is possible.
    ///
    /// The kernel can combine a block as soon as one of its small pages exists. It then takes a
    /// page of 2 MiB and clears what is missing. If all small pages existed before, it would clear
    /// everything twice. If the host allows 2 MiB pages in shared memory, the first access
    /// already creates one, and there is nothing to combine.
    fn allocate(
        &self,
        part: &Range<usize>,
        canceled: &dyn Fn() -> bool,
        error: &mut Option<io::Error>,
    ) -> Result<(), VmError> {
        if canceled() {
            return Err(VmError::Canceled);
        }
        if let Some(page) = self.reserved {
            return populate_with(self.advise, part.clone())
                .map_err(|error| not_allocated(page, error));
        }
        let blocks = whole_blocks(part);
        for block in blocks.clone().step_by(HUGE_PAGE) {
            populate(self.advise, block..block + PAGE).map_err(VmError::AllocateRam)?;
        }
        let combine = |blocks| (self.advise)(blocks, libc::MADV_COLLAPSE);
        combine_blocks(blocks, combine, canceled, error)?;
        // The ends that are not a whole block, and the blocks that keep small pages.
        populate(self.advise, part.clone()).map_err(VmError::AllocateRam)
    }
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
fn populate(advise: &Advise<'_>, range: Range<usize>) -> io::Result<()> {
    populate_with(advise, range).map_err(|e| match e.raw_os_error() {
        // An access would have caused SIGBUS.
        Some(libc::EFAULT) => io::Error::new(
            io::ErrorKind::OutOfMemory,
            "the host does not allow more shared memory",
        ),
        _ => e,
    })
}

/// The same with the error of the kernel.
fn populate_with(advise: &Advise<'_>, range: Range<usize>) -> io::Result<()> {
    loop {
        match advise(range.clone(), libc::MADV_POPULATE_WRITE) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            result => return result,
        }
    }
}

/// Why pages that the host has reserved are missing.
fn not_allocated(page: HugePageSize, error: io::Error) -> VmError {
    match error.raw_os_error() {
        // The first one is for a place where an access would have caused SIGBUS.
        Some(libc::EFAULT | libc::ENOMEM) => {
            VmError::HugePages(HugePageError::NotAllocated { page, error })
        }
        _ => VmError::AllocateRam(error),
    }
}

/// What the host has for RAM in reserved pages at a moment.
pub(super) struct Look {
    /// Bytes.
    available: u64,
    /// Whether the kernel may add pages, or has added some that it can take away.
    pub(super) adds: bool,
    /// Why the RAM is refused. `None` if there seems to be enough.
    refusal: Option<HugePageError>,
}

/// Finds out whether the host has `needed` pages, or enough memory to add those that are missing.
///
/// The kernel would end processes to find the memory, and not even react to signals meanwhile. If
/// it may not add enough pages, it would use up the memory for those that it may add before it fails.
///
/// Like [`check_available`], this is only an estimate. If the numbers of the pages are unknown, there is
/// no check and this returns `None`, because the pages can be there.
pub(super) fn look_for_pages(
    files: &HostFiles,
    needed: u64,
    page: HugePageSize,
) -> Result<Option<Look>, VmError> {
    let Ok(pool) = files.huge_page_pool(page) else {
        return Ok(None);
    };
    let missing = pool.missing(needed);
    let memory = match missing > 0 && pool.can_add > 0 {
        true => available_memory(files).map_err(VmError::AvailableMemoryUnknown)?,
        false => 0,
    };
    let available = pool.available_with(page, || Ok(memory));
    // Without any that can be added, the kernel finds out at once that there are too few.
    let refusal = if missing == 0 || pool.can_add == 0 {
        None
    } else if missing > pool.can_add {
        Some(HugePageError::TooFewPages {
            page,
            needed,
            pool,
            waited: Duration::ZERO,
        })
    } else if missing.saturating_mul(page.bytes()) > memory {
        Some(HugePageError::TooLittleMemory {
            page,
            needed,
            pool,
            available: memory,
            waited: Duration::ZERO,
        })
    } else {
        None
    };
    Ok(Some(Look {
        available: available.map_err(VmError::AvailableMemoryUnknown)?,
        adds: pool.can_add > 0 || pool.added > 0,
        refusal,
    }))
}

/// How to measure time and to wait. Tests replace it.
struct Clock<'a> {
    /// The time since any moment that does not change.
    now: &'a dyn Fn() -> Duration,
    sleep: &'a dyn Fn(Duration),
}

/// Refuses RAM in reserved pages if [`look_for_pages`] says so.
///
/// After another VM (with `after_vm`), its pages may not have returned yet. With
/// `vm.hugetlb_optimize_vmemmap`, the kernel gives the memory of those that it had added back later and
/// slowly. So this waits as long as that goes on, and refuses the RAM when less than [`LEAST_RETURN`]
/// has returned for [`LONGEST_PAUSE`] or after [`return_limit`]. After [`QUIET_WAIT`], it calls
/// `after_vm` once. It gives up with [`VmError::Canceled`] soon after `canceled` returns true.
///
/// Returns how long it has waited.
fn check_pages(
    ram: u64,
    mut after_vm: Option<&mut dyn FnMut()>,
    look: &mut dyn FnMut() -> Result<Option<Look>, VmError>,
    canceled: &dyn Fn() -> bool,
    clock: &Clock<'_>,
) -> Result<Duration, VmError> {
    let is_after_vm = after_vm.is_some();
    let start = (clock.now)();
    let (mut most, mut last_return) = (0_u64, start);
    loop {
        let found = look()?;
        let now = (clock.now)();
        let waited = now.saturating_sub(start);
        let Some(found) = found.filter(|found| found.available < ram) else {
            return Ok(waited);
        };
        if found.available >= most.saturating_add(LEAST_RETURN) {
            most = found.available;
            last_return = now;
        }
        let waits = is_after_vm
            && found.adds
            && now.saturating_sub(last_return) < LONGEST_PAUSE
            && waited < return_limit(ram);
        if !waits {
            // Otherwise the kernel tells that there are too few.
            return match found.refusal {
                None => Ok(waited),
                Some(e) => Err(after_wait(VmError::HugePages(e), waited)),
            };
        }
        if waited >= QUIET_WAIT
            && let Some(tell) = after_vm.take()
        {
            tell();
        }
        if canceled() {
            return Err(VmError::Canceled);
        }
        (clock.sleep)(LOOK_INTERVAL);
    }
}

/// The same error with the time for which this has waited for the memory of the last VM.
fn after_wait(mut error: VmError, time: Duration) -> VmError {
    if let VmError::HugePages(
        HugePageError::TooFewPages { waited, .. }
        | HugePageError::TooLittleMemory { waited, .. }
        | HugePageError::NotReserved { waited, .. },
    ) = &mut error
    {
        *waited = time;
    }
    error
}

/// How long to wait at most for the pages of a VM with this much RAM.
fn return_limit(ram: u64) -> Duration {
    let gib = u32::try_from(ram.div_ceil(1 << 30)).unwrap_or(u32::MAX);
    LONGEST_PAUSE.saturating_add(RETURN_PER_GIB.saturating_mul(gib))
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
