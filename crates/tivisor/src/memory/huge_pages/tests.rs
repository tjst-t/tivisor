use std::cell::Cell;
use std::collections::HashSet;
use std::fs;
use std::os::fd::FromRawFd;
use std::panic::{self, AssertUnwindSafe};
use std::sync::{Condvar, Mutex};
use std::time::Instant;

use super::*;
use crate::address_map::AddressMap;
use crate::host_files::HostFile;
use crate::memory::{HugePagePool, sealed_memfd};
use crate::range_map::AddressRange;
use crate::seccomp::tests::{HELPERS, MOST_HELPERS};

const MIB: usize = 1 << 20;

type ReadMeminfo = fn() -> io::Result<String>;

thread_local! {
    /// Replaces `/proc/meminfo` for this thread.
    pub(crate) static MEMINFO: Cell<Option<ReadMeminfo>> = const { Cell::new(None) };
}

#[test]
fn the_list_is_known() {
    crate::lists::check("ram", &allowed(), &[]);
}

/// Whether the settings of the host allow 2 MiB pages in shared memory with
/// `MADV_HUGEPAGE`.
pub(crate) fn shmem_thp_is_allowed() -> bool {
    // A kernel without support does not have the files.
    let setting = |name: &str| {
        let path = format!("/sys/kernel/mm/transparent_hugepage/{name}");
        fs::read_to_string(path).unwrap_or_default()
    };
    let status = fs::read_to_string("/proc/self/status").unwrap();
    // The parent process can forbid them too.
    status.contains("THP_enabled:\t1")
        && settings_allow(
            &setting("shmem_enabled"),
            &setting("hugepages-2048kB/shmem_enabled"),
        )
}

/// `all` is the setting for all sizes, and `own` the one for 2 MiB pages, which Linux 6.8
/// does not have.
fn settings_allow(all: &str, own: &str) -> bool {
    let chosen = |setting: &str, values: &[&str]| {
        let mut values = values.iter();
        values.any(|v| setting.contains(&format!("[{v}]")))
    };
    let allowed = ["always", "within_size", "advise"];
    if chosen(all, &["deny"]) {
        false
    } else if own.is_empty() || chosen(own, &["inherit"]) {
        chosen(all, &allowed) || chosen(all, &["force"])
    } else {
        // Although `force` allows more than `always` elsewhere, it has no effect here.
        !chosen(all, &["force"]) && chosen(own, &allowed)
    }
}

/// The results of Linux 6.17 and 7.0, and without the second setting, of Linux 6.8.
#[test]
fn both_settings_of_the_host_matter() {
    let write = |values: &str, chosen: &str| values.replace(chosen, &format!("[{chosen}]"));
    let all = |chosen| write("always within_size advise never deny force", chosen);
    let own = |chosen| write("always inherit within_size advise never", chosen);
    for (setting, inherited) in [
        ("never", false),
        ("advise", true),
        ("within_size", true),
        ("always", true),
        ("force", true),
        ("deny", false),
    ] {
        assert_eq!(settings_allow(&all(setting), ""), inherited);
        assert_eq!(settings_allow(&all(setting), &own("inherit")), inherited);
        assert!(!settings_allow(&all(setting), &own("never")));
        for own_setting in ["advise", "within_size", "always"] {
            let allowed = settings_allow(&all(setting), &own(own_setting));
            let expected = !["deny", "force"].contains(&setting);
            assert_eq!(allowed, expected, "{setting} {own_setting}");
        }
    }
    assert!(!settings_allow("", ""));
}

/// Asks the kernel for so many 2 MiB pages of a shared memory at the same time, in the same way as the
/// product would, but without its code. Returns whether it gave all of them.
///
/// `/proc/buddyinfo` does not answer this: the kernel takes the pages from one NUMA node, and it can also
/// make some when it is asked.
fn host_has_huge_pages(allocation: RamAllocation, blocks: usize) -> bool {
    let error = io::Error::last_os_error;
    // SAFETY: the name is a valid string.
    let fd = unsafe { libc::memfd_create(c"probe".as_ptr(), libc::MFD_CLOEXEC) };
    assert!(fd >= 0, "{}", error());
    // SAFETY: it is new and has no other owner.
    let file = unsafe { File::from_raw_fd(fd) };
    let len = blocks * HUGE_PAGE;
    file.set_len(len as u64).unwrap();
    let map = |address: *mut libc::c_void, len, protection, flags, fd| {
        // SAFETY: the address is free to choose, or inside of a range that nobody else uses.
        let address = unsafe { libc::mmap(address, len, protection, flags, fd, 0) };
        assert_ne!(address, libc::MAP_FAILED, "{}", error());
        address
    };
    // The place of the file is aligned in a range with one block more.
    let reserved = len + HUGE_PAGE;
    let free = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE;
    let range = map(std::ptr::null_mut(), reserved, libc::PROT_NONE, free, -1);
    let start = range.map_addr(|address| address.next_multiple_of(HUGE_PAGE));
    let access = libc::PROT_READ | libc::PROT_WRITE;
    map(start, len, access, libc::MAP_SHARED | libc::MAP_FIXED, fd);
    let advise = |advice| {
        // SAFETY: the range was just mapped.
        unsafe { libc::madvise(start, len, advice) == 0 }
    };
    // Without support for it, the host has none.
    let mut has_all = advise(libc::MADV_HUGEPAGE);
    for page in (0..len).step_by(PAGE) {
        // SAFETY: it is inside of the range.
        unsafe { start.cast::<u8>().add(page).write_volatile(1) };
    }
    if allocation == RamAllocation::Prepared {
        has_all &= advise(libc::MADV_COLLAPSE);
    }
    has_all &= smaps_of(start.addr(), len).1 == len;
    // SAFETY: nothing uses the range any more.
    assert_eq!(unsafe { libc::munmap(range, reserved) }, 0, "{}", error());
    has_all
}

/// If the host gave its pages so often and the product never got them, it is the fault of the product. Less
/// often can be chance.
const OFTEN: u32 = 10;

/// Creates RAM until everything that is checked is in 2 MiB pages.
///
/// The host can run out of free ones, also for a long time. That is no fault of this program, so it is
/// tried again, and at the end there is no result: the caller then returns. To know the difference, this
/// asks the host for as many pages after each attempt. If it has them, the test fails.
#[track_caller]
pub(crate) fn create_huge<T>(create: impl FnMut() -> (T, RamStatus)) -> Option<(T, RamStatus)> {
    let result = create_huge_if(create, host_has_huge_pages, Duration::from_secs(300));
    let show = |why| println!("NOT TESTED, the host has no free 2 MiB pages: {why}");
    result.map_err(show).ok()
}

#[track_caller]
fn create_huge_if<T>(
    mut create: impl FnMut() -> (T, RamStatus),
    mut host_has: impl FnMut(RamAllocation, usize) -> bool,
    limit: Duration,
) -> Result<(T, RamStatus), String> {
    let start = Instant::now();
    let [mut attempts, mut given] = [0; 2];
    loop {
        attempts += 1;
        let (ram, status) = create();
        if status.check_passed() {
            println!("the RAM is in 2 MiB pages after {attempts} attempts");
            return Ok((ram, status));
        }
        drop(ram);
        assert_eq!(status.unknown, 0, "wrong: {status:?}");
        // EAGAIN is a page in use, ENOMEM a lack of free pages, and EBUSY the limit of a
        // cgroup. There is no error for an access on demand, or if the kernel has moved a page
        // after it was combined.
        let errors = ["error 11)", "error 12)", "error 16)"];
        let shortage = |error: &String| errors.iter().any(|e| error.ends_with(e));
        let shortage = status.error.as_ref().is_none_or(shortage);
        assert!(shortage, "wrong: {status:?}");
        let blocks = (status.checked as usize).div_ceil(HUGE_PAGE);
        given += u32::from(host_has(status.allocation, blocks));
        if start.elapsed() > limit && attempts >= 2 * OFTEN {
            let counts = format!("{given} of {attempts} times, the host had {blocks} free ones");
            assert!(given < OFTEN, "wrong, no 2 MiB pages: {counts}: {status:?}");
            return Err(format!("{counts}: {status:?}"));
        }
        thread::sleep(Duration::from_millis(100));
    }
}

/// What the tests above do if they get no 2 MiB pages, which hardly any host shows.
#[test]
fn only_a_host_without_huge_pages_is_an_excuse() {
    let status = |checked_huge, error: Option<&str>| RamStatus {
        checked: 3 * HUGE_PAGE as u64,
        checked_huge,
        error: error.map(Into::into),
        ..RamStatus::default()
    };
    let no_memory = Some("Cannot allocate memory (os error 12)");
    // Whether it fails.
    let run = |statuses: [RamStatus; 2], has_pages: bool| {
        let mut statuses = statuses.into_iter().cycle();
        let create = || ((), statuses.next().unwrap());
        let host_has = |_, blocks| {
            assert_eq!(blocks, 3);
            has_pages
        };
        let result = panic::catch_unwind(AssertUnwindSafe(|| {
            create_huge_if(create, host_has, Duration::ZERO).is_ok()
        }));
        result.map_err(drop)
    };
    let failed = || status(0, no_memory);
    assert_eq!(run([failed(), failed()], false), Ok(false));
    assert_eq!(run([failed(), status(0, None)], true), Err(()));
    let good = status(3 * HUGE_PAGE as u64, None);
    assert_eq!(run([failed(), good], true), Ok(true));
    let other = status(0, Some("Invalid argument (os error 22)"));
    assert_eq!(run([failed(), other], false), Err(()));
}

fn pagemap() -> io::Result<File> {
    File::open("/proc/self/pagemap")
}

/// Checks and prepares the RAM.
pub(crate) fn prepare_ram(
    ram: &GuestMemory,
    allocation: RamAllocation,
    canceled: &dyn Fn() -> bool,
) -> Result<RamStatus, VmError> {
    let ranges: Vec<_> = ram.placements.iter().map(|p| p.guest).collect();
    ram.prepare(
        &CheckedAllocation::new(&HostFiles::open(), allocation, &ranges)?,
        canceled,
    )
}

/// Bytes of a range that are in 2 MiB pages.
fn count_huge(mapping: &Mapping, mut range: Range<usize>) -> usize {
    let mut huge = 0;
    huge_bytes(mapping, &mut range, &pagemap().unwrap(), &mut huge).unwrap();
    assert_eq!(range.len(), 0);
    huge as usize
}

fn memory(ranges: &[(usize, usize)]) -> GuestMemory {
    let range = |&(start, len)| AddressRange::new(start as u64, len as u64).unwrap();
    GuestMemory::new(&ranges.iter().map(range).collect::<Vec<_>>()).unwrap()
}

/// Bytes of a mapping that are allocated, and those in 2 MiB pages, as `smaps` shows them.
fn smaps(mapping: &Mapping) -> (usize, usize) {
    smaps_of(mapping.host.as_ptr().addr(), mapping.len)
}

fn smaps_of(start: usize, len: usize) -> (usize, usize) {
    let text = fs::read_to_string("/proc/self/smaps").unwrap();
    let (mut inside, mut allocated, mut huge) = (false, 0, 0);
    for line in text.lines() {
        let (name, value) = line.split_once(' ').unwrap_or((line, ""));
        let kib = || {
            value
                .trim()
                .trim_end_matches(" kB")
                .parse::<usize>()
                .unwrap()
                << 10
        };
        match name {
            "Rss:" if inside => allocated += kib(),
            "ShmemPmdMapped:" if inside => huge += kib(),
            _ => {
                let Some((from, _)) = name.split_once('-') else {
                    continue;
                };
                if let Ok(from) = usize::from_str_radix(from, 16) {
                    inside = (start..start + len).contains(&from);
                }
            }
        }
    }
    (allocated, huge)
}

#[test]
#[cfg_attr(miri, ignore = "Miri does not align the memory")]
fn all_addresses_have_the_same_position_in_a_block() {
    let mut layouts = vec![
        vec![(0x1000, 0x1000), (0x8000, 0x1000)],
        vec![(MIB, MIB), (4 * MIB, 0x3000), (7 * MIB, 5 * MIB)],
        vec![(4 * MIB - 0x1000, 0x1000), (0, 2 * MIB), (2 * MIB, 0x1000)],
    ];
    // Without RAM above 4 GiB, with it, and with RAM above 1 TiB.
    for size in [64 << 20, (3 << 30) + 0x1000, (5 << 30) - 0x1000, 2 << 40] {
        let map = AddressMap::direct_boot(size, 46).unwrap();
        let ranges = map.ram_ranges();
        assert_eq!(ranges.iter().map(|r| r.len()).sum::<u64>(), size);
        let ranges = ranges
            .iter()
            .map(|r| (r.start() as usize, r.len() as usize));
        layouts.push(ranges.collect());
    }
    for layout in layouts {
        let ram = memory(&layout);
        let mut offsets = Vec::new();
        for ((guest, host), p) in ram.host_addresses().zip(&ram.placements) {
            let position = guest.start() as usize % HUGE_PAGE;
            assert_eq!(host as usize % HUGE_PAGE, position, "{layout:x?}");
            assert_eq!(p.offset % HUGE_PAGE, position, "{layout:x?}");
            offsets.push(p.offset..p.offset + guest.len() as usize);
        }
        assert_eq!(offsets.len(), layout.len());
        offsets.sort_by_key(|o| o.start);
        assert!(offsets.windows(2).all(|o| o[0].end <= o[1].start));
        assert!(offsets.last().unwrap().end <= ram.mapping.len);
    }
}

#[test]
fn whole_blocks_are_inside() {
    for (range, blocks) in [
        (0..HUGE_PAGE, 0..HUGE_PAGE),
        (1..3 * HUGE_PAGE - 1, HUGE_PAGE..2 * HUGE_PAGE),
        (0..HUGE_PAGE - 1, 0..0),
    ] {
        assert_eq!(whole_blocks(&range), blocks);
    }
    assert!(whole_blocks(&(1..HUGE_PAGE + 1)).is_empty());
    assert!(whole_blocks(&(HUGE_PAGE + 1..HUGE_PAGE + 2)).is_empty());
}

#[test]
#[cfg_attr(miri, ignore = "Miri has no memfd")]
fn prepared_ram_is_in_huge_pages() {
    // 3 whole blocks, and parts at both ends.
    let layout = [(MIB, 5 * MIB + 0x1000), (17 * MIB, 3 * MIB)];
    let Some((ram, status)) = create_huge(|| {
        let ram = memory(&layout);
        let status = prepare_ram(&ram, RamAllocation::Prepared, &|| false).unwrap();
        (ram, status)
    }) else {
        return;
    };
    assert_eq!(status.checked, 3 * HUGE_PAGE as u64);
    assert_eq!(status.error, None);
    let (allocated, huge) = smaps(&ram.mapping);
    // On hosts that allow it, the parts at the ends can be in huge pages too.
    assert!(huge >= 3 * HUGE_PAGE, "{huge:#x}");
    assert!(allocated >= 8 * MIB + 0x1000, "{allocated:#x}");
    assert_eq!(count_huge(&ram.mapping, 0..0), 0);

    // The memory is still zero and separate.
    ram.write(17 * MIB as u64, &[7]).unwrap();
    for (address, len) in layout {
        let mut content = vec![9; len];
        ram.read(address as u64, &mut content).unwrap();
        if address == 17 * MIB {
            assert_eq!(std::mem::take(&mut content[0]), 7);
        }
        assert!(content.iter().all(|&byte| byte == 0), "{address:#x}");
    }
}

#[test]
#[cfg_attr(miri, ignore = "Miri has no memfd")]
fn ram_on_demand_depends_on_the_host() {
    let create = || {
        let ram = memory(&[(0x1000, 0x1000), (2 * MIB, 16 * MIB)]);
        let status = prepare_ram(&ram, RamAllocation::OnDemand, &|| true).unwrap();
        (ram, status)
    };
    let allowed = shmem_thp_is_allowed();
    let created = if allowed {
        create_huge(create)
    } else {
        Some(create())
    };
    let Some((ram, status)) = created else {
        return;
    };
    assert_eq!(status.allocation, RamAllocation::OnDemand);
    assert_eq!(status.checked, HUGE_PAGE as u64);
    let (allocated, huge) = smaps(&ram.mapping);
    if allowed {
        assert_eq!((allocated, huge), (HUGE_PAGE, HUGE_PAGE));
    } else {
        assert!(!status.check_passed());
        assert_eq!((status.checked_huge, huge), (0, 0));
        assert!(allocated < HUGE_PAGE, "{allocated:#x}");
        let text = status.to_string();
        for setting in [" shmem_enabled", "hugepages-2048kB/shmem_enabled"] {
            assert!(text.contains(setting), "{text}");
        }
    }
    let mut first = [9; 0x1000];
    ram.read(2 * MIB as u64, &mut first).unwrap();
    assert_eq!(first, [0; 0x1000]);
}

#[test]
#[cfg_attr(miri, ignore = "Miri has no memfd")]
fn ram_without_a_whole_block_needs_no_huge_page() {
    for allocation in [RamAllocation::OnDemand, RamAllocation::Prepared] {
        let ram = memory(&[(MIB, 2 * MIB)]);
        let status = prepare_ram(&ram, allocation, &|| false).unwrap();
        assert_eq!((status.checked, status.checked_huge), (0, 0));
        assert!(status.check_passed());
    }
}

/// Counting must not depend on how many separate parts there are.
#[test]
#[cfg_attr(miri, ignore = "Miri has no memfd")]
fn huge_pages_are_counted_one_by_one() {
    const BLOCKS: usize = 7;
    let Some((ram, _)) = create_huge(|| {
        let ram = memory(&[(0, BLOCKS * HUGE_PAGE)]);
        let mut status = RamStatus {
            allocation: RamAllocation::Prepared,
            ..RamStatus::default()
        };
        for block in (0..BLOCKS).step_by(3) {
            let range = block * HUGE_PAGE..(block + 1) * HUGE_PAGE;
            let advise = |range, advice| ram.mapping.advise(range, advice);
            populate(&advise, range.clone()).unwrap();
            let mut combine = |block| advise(block, libc::MADV_COLLAPSE);
            if let Err(e) = combine_block(range, &mut combine) {
                status.checked = 3 * HUGE_PAGE as u64;
                status.error = Some(e.to_string());
            }
        }
        (ram, status)
    }) else {
        return;
    };
    let mapping = &ram.mapping;
    let count = |range| count_huge(mapping, range) / HUGE_PAGE;
    assert_eq!(count(0..mapping.len), 3);
    assert_eq!(count(HUGE_PAGE..mapping.len), 2);
    assert_eq!(count(HUGE_PAGE..3 * HUGE_PAGE), 0);
}

#[test]
#[cfg_attr(miri, ignore = "Miri has no memfd")]
fn preparing_ends_when_it_is_canceled() {
    let ram = memory(&[(0, 3 * PART)]);
    let calls = Cell::new(0);
    let canceled = || {
        calls.set(calls.get() + 1);
        calls.get() == 2
    };
    let result = prepare_ram(&ram, RamAllocation::Prepared, &canceled);
    assert!(matches!(result, Err(VmError::Canceled)), "{result:?}");
    assert_eq!(calls.get(), 2);
    assert!(smaps(&ram.mapping).0 <= PART);
}

#[test]
fn threads_depend_on_the_ram_and_the_cpus() {
    const GIB: u64 = 1 << 30;
    for (len, cpus, expected) in [
        (0, 64, 1),
        (GIB / 4, 64, 1),
        (GIB / 2 - 1, 64, 1),
        (GIB / 2, 64, 2),
        (GIB / 2, 1, 1),
        (GIB, 64, 4),
        (2 * GIB, 64, 8),
        (u64::MAX, 64, 8),
        (u64::MAX, 3, 3),
        (u64::MAX, 0, 1),
    ] {
        assert_eq!(threads(len, cpus), expected, "{len:#x} {cpus}");
    }
}

/// Lets the calling thread use only the first `count` of its CPUs. Returns whether it has so many.
fn use_cpus(count: usize) -> bool {
    // SAFETY: all bytes of this structure can be zero, and the kernel only writes there.
    let all = unsafe {
        let mut all: libc::cpu_set_t = std::mem::zeroed();
        let size = size_of_val(&all);
        assert_eq!(libc::sched_getaffinity(0, size, &raw mut all), 0);
        all
    };
    // SAFETY: as above.
    let mut chosen: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    let cpus = 0..libc::CPU_SETSIZE as usize;
    // SAFETY: the numbers are inside of the structures.
    let cpus = cpus.filter(|&cpu| unsafe { libc::CPU_ISSET(cpu, &all) });
    let mut found = 0;
    for cpu in cpus.take(count) {
        // SAFETY: as above.
        unsafe { libc::CPU_SET(cpu, &mut chosen) };
        found += 1;
    }
    let size = size_of_val(&chosen);
    // SAFETY: the kernel only reads the structure.
    let result = unsafe { libc::sched_setaffinity(0, size, &raw const chosen) };
    assert_eq!(result, 0, "{}", io::Error::last_os_error());
    found == count
}

/// The number of CPUs gets from the host to the threads. More of them would only take the time of
/// each other.
#[test]
#[cfg_attr(miri, ignore = "Miri has no CPUs to choose")]
fn a_process_with_one_cpu_prepares_its_ram_with_one_thread() {
    for cpus in [2, 1] {
        // The limit stays with the thread, and the next one gets it from this one.
        let prepare = move || {
            let has_all = use_cpus(cpus);
            let ram = memory(&[(0, 2 * RAM_PER_THREAD as usize)]);
            prepare_ram(&ram, RamAllocation::Prepared, &|| false).unwrap();
            // A cgroup can have a lower limit.
            let expected = thread::available_parallelism().unwrap().get();
            assert!(expected <= cpus);
            if expected < cpus {
                println!("NOT TESTED with {cpus} CPUs, all of them: {has_all}");
            }
            assert_eq!(1 + HELPERS.get(), expected);
        };
        thread::spawn(prepare).join().unwrap();
    }
}

#[expect(
    clippy::single_range_in_vec_init,
    reason = "each layout is a list of ranges"
)]
/// Layouts with parts that begin and end anywhere, and with several ranges.
fn layouts() -> [Vec<Range<usize>>; 5] {
    [
        vec![0..PAGE],
        vec![0..3 * PART],
        vec![PAGE..2 * PART + 3 * PAGE],
        vec![0..HUGE_PAGE - PAGE, PART - PAGE..PART + PAGE],
        // As with RAM below and above 4 GiB.
        vec![0..PART + HUGE_PAGE + PAGE, 5 * PART..6 * PART - PAGE],
    ]
}

/// What the kernel would do, without any memory.
#[derive(Default)]
struct FakeRam {
    /// The pages that exist.
    pages: Mutex<HashSet<usize>>,
    threads: Mutex<HashSet<thread::ThreadId>>,
    changed: Condvar,
}

impl FakeRam {
    fn advise(&self, range: Range<usize>, advice: libc::c_int, combines: bool) -> io::Result<()> {
        assert!(range.start.is_multiple_of(PAGE) && range.end.is_multiple_of(PAGE));
        assert!(!range.is_empty());
        let mut pages = self.pages.lock().unwrap();
        match advice {
            libc::MADV_POPULATE_WRITE => pages.extend(range.step_by(PAGE)),
            libc::MADV_COLLAPSE => {
                assert_eq!(whole_blocks(&range), range);
                for block in range.step_by(HUGE_PAGE) {
                    let block = (block..block + HUGE_PAGE).step_by(PAGE);
                    if !combines || !block.clone().any(|page| pages.contains(&page)) {
                        return Err(io::Error::from_raw_os_error(libc::EINVAL));
                    }
                    // More would be cleared twice, and that takes most of the time.
                    let existing = block.clone().filter(|page| pages.contains(page)).count();
                    assert_eq!(existing, 1, "pages before they are combined");
                    pages.extend(block);
                }
            }
            advice => panic!("unexpected advice {advice}"),
        }
        Ok(())
    }

    /// Waits until `count` threads have called this.
    fn wait_for_threads(&self, count: usize) {
        let mut threads = self.threads.lock().unwrap();
        threads.insert(thread::current().id());
        self.changed.notify_all();
        while threads.len() < count {
            let limit = Duration::from_secs(120);
            let (next, waited) = self.changed.wait_timeout(threads, limit).unwrap();
            assert!(!waited.timed_out(), "only {} threads", next.len());
            threads = next;
        }
    }
}

/// Forgotten pages would not be noticed later: the guest gets them when it uses them.
#[test]
#[cfg_attr(miri, ignore = "takes too long")]
fn every_page_is_allocated_and_no_other() {
    for ranges in layouts() {
        for threads in [1, 2, 3, 8] {
            for combines in [false, true] {
                let ram = FakeRam::default();
                let advise = |range, advice| ram.advise(range, advice, combines);
                let error = allocate_all(&advise, &ranges, threads, None, &|| false).unwrap();
                let has_blocks = ranges.iter().any(|r| !whole_blocks(r).is_empty());
                assert_eq!(error.is_some(), has_blocks && !combines, "{ranges:x?}");
                let expected = ranges.iter().flat_map(|r| r.clone().step_by(PAGE));
                let expected: HashSet<_> = expected.collect();
                let pages = ram.pages.lock().unwrap();
                assert_eq!(pages.len(), expected.len(), "{ranges:x?} {threads}");
                assert!(*pages == expected, "{ranges:x?} {threads}");
            }
        }
    }
}

/// The same with the kernel. A page that is missing is a hole in the file.
#[test]
#[cfg_attr(miri, ignore = "Miri has no memfd")]
fn the_file_has_no_holes() {
    for ranges in layouts() {
        for threads in [1, 3, 8] {
            let len = ranges.last().unwrap().end;
            let mapping = Mapping::new(sealed_memfd(len as u64).unwrap(), len).unwrap();
            let pagemap = pagemap().unwrap();
            let status = prepare(
                &mapping,
                &ranges,
                RamAllocation::Prepared,
                threads,
                Ok(&pagemap),
                &|| false,
            )
            .unwrap();
            let blocks = ranges.iter().map(|r| whole_blocks(r).len() as u64);
            assert_eq!(status.checked, blocks.sum::<u64>());
            for range in &ranges {
                // SAFETY: the call has no memory operand.
                let hole = unsafe {
                    let start = range.start as libc::off_t;
                    libc::lseek(mapping.file.as_raw_fd(), start, libc::SEEK_HOLE)
                };
                assert!(hole >= range.end as i64, "{ranges:x?} {threads}: {hole:#x}");
            }
        }
    }
}

/// The others do the work of the threads that could not be created.
#[test]
#[cfg_attr(miri, ignore = "Miri has no seccomp")]
fn fewer_threads_allocate_everything_too() {
    let ranges = [0..12 * PART, 13 * PART..14 * PART + PAGE];
    for (possible, expected) in [(0, 1), (2, 3), (usize::MAX, 8)] {
        MOST_HELPERS.set(possible);
        let ram = FakeRam::default();
        let advise = |range, advice| {
            ram.wait_for_threads(expected);
            ram.advise(range, advice, true)
        };
        let result = allocate_all(&advise, &ranges, 8, None, &|| false);
        MOST_HELPERS.set(usize::MAX);
        assert!(result.unwrap().is_none());
        assert_eq!(ram.threads.lock().unwrap().len(), expected);
        let pages = ram.pages.lock().unwrap().len();
        assert_eq!(pages * PAGE, 13 * PART + PAGE);
    }
}

/// With the limit of the kernel, which is the same error as for the limit of a cgroup. It is for
/// all processes of the user, so this runs in a process that has it for itself.
#[test]
#[cfg_attr(miri, ignore = "Miri has no processes")]
fn a_process_that_may_have_no_more_threads_prepares_its_ram() {
    const INNER: &str = "TIVISOR_TEST_NO_THREADS";
    const NAME: &str =
        "memory::huge_pages::tests::a_process_that_may_have_no_more_threads_prepares_its_ram";
    if std::env::var_os(INNER).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "--nocapture", NAME])
            .env(INNER, "1")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        let errors = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{text}{errors}");
        assert!(text.contains("test result: ok. 1 passed"), "{text}");
        if text.contains("NOT TESTED") {
            println!("NOT TESTED: root has no limit");
        }
        return;
    }
    let none = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: the kernel only reads the structure.
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NPROC, &none) }, 0);
    if thread::Builder::new().spawn(|| ()).is_ok() {
        println!("NOT TESTED");
        return;
    }
    let len = 3 * PART;
    let mapping = Mapping::new(sealed_memfd(len as u64).unwrap(), len).unwrap();
    let advise = |range, advice| mapping.advise(range, advice);
    allocate_all(&advise, std::slice::from_ref(&(0..len)), 8, None, &|| false).unwrap();
    assert!(smaps(&mapping).0 >= len);
}

/// A VM must not start with RAM that is only partly prepared.
#[test]
#[cfg_attr(miri, ignore = "Miri has no seccomp")]
fn a_panic_of_another_thread_is_not_lost() {
    let ram = FakeRam::default();
    let advise = |_, _| {
        ram.wait_for_threads(2);
        assert!(thread::current().name() != Some("ram"), "a defect");
        Ok(())
    };
    let ranges = std::slice::from_ref(&(0..4 * PART));
    let result = panic::catch_unwind(AssertUnwindSafe(|| {
        let _ = allocate_all(&advise, ranges, 2, None, &|| false);
    }));
    let payload = result.unwrap_err();
    assert_eq!(payload.downcast_ref(), Some(&"a defect"));
}

/// Neither does the end of the VM have to wait for the others, nor does an error.
#[test]
fn all_threads_stop_if_one_does() {
    let ranges = std::slice::from_ref(&(0..4 * PART));
    let is_canceled = |done: Done| {
        assert_eq!(done.allocated, 0);
        matches!(done.end, Err(VmError::Canceled))
    };
    let advise = |_, _| Ok(());
    let work = Work::new(&advise, ranges, None);
    assert!(is_canceled(work.run(&|| true)));
    assert!(is_canceled(work.run(&|| false)));

    let advise = |_, _| Err(io::Error::from_raw_os_error(libc::EFAULT));
    let work = Work::new(&advise, ranges, None);
    let end = work.run(&|| false).end;
    assert!(matches!(end, Err(VmError::AllocateRam(_))), "{end:?}");
    assert!(is_canceled(work.run(&|| false)));

    let fails = AtomicBool::new(true);
    let advise = |_, _| {
        assert!(!fails.swap(false, Ordering::Relaxed), "a defect");
        Ok(())
    };
    let work = Work::new(&advise, ranges, None);
    assert!(panic::catch_unwind(AssertUnwindSafe(|| work.run(&|| false))).is_err());
    assert!(is_canceled(work.run(&|| false)));
}

/// This thread then only knows that it had to stop.
#[test]
#[cfg_attr(miri, ignore = "Miri has no seccomp")]
fn the_error_of_another_thread_is_returned() {
    let ram = FakeRam::default();
    let failed = AtomicBool::new(false);
    let advise = |_, _| {
        ram.wait_for_threads(2);
        if thread::current().name() == Some("ram") {
            failed.store(true, Ordering::Relaxed);
            return Err(io::Error::from_raw_os_error(libc::EFAULT));
        }
        while !failed.load(Ordering::Relaxed) {
            thread::yield_now();
        }
        Ok(())
    };
    let ranges = std::slice::from_ref(&(0..4 * PART));
    let result = allocate_all(&advise, ranges, 2, None, &|| false);
    assert!(matches!(result, Err(VmError::AllocateRam(_))), "{result:?}");
}

/// Each of them belongs to one thread, and is allocated at once. The error of the kernel stays, because
/// it has another reason than for the usual pages.
#[test]
fn reserved_pages_are_allocated_as_they_are() {
    const GIB: usize = 1 << 30;
    for (page, len) in [(HugePageSize::TwoMib, PART), (HugePageSize::OneGib, GIB)] {
        // The second range is behind a hole.
        let ranges = [0..2 * len + HUGE_PAGE, 4 * len..5 * len];
        let calls = Mutex::new(Vec::new());
        let advise = |range: Range<usize>, advice| {
            assert_eq!(advice, libc::MADV_POPULATE_WRITE);
            calls.lock().unwrap().push((range.start, range.end));
            Ok(())
        };
        assert!(
            allocate_all(&advise, &ranges, 8, Some(page), &|| false)
                .unwrap()
                .is_none()
        );
        let mut calls = calls.into_inner().unwrap();
        calls.sort_unstable();
        let expected = [
            (0, len),
            (len, 2 * len),
            (2 * len, 2 * len + HUGE_PAGE),
            (4 * len, 5 * len),
        ];
        assert_eq!(calls, expected);
        for (code, is_missing) in [
            (libc::EFAULT, true),
            (libc::ENOMEM, true),
            (libc::EPERM, false),
        ] {
            let advise = |_, _| Err(io::Error::from_raw_os_error(code));
            let error = allocate_all(&advise, &ranges, 8, Some(page), &|| false).unwrap_err();
            let (VmError::HugePages(HugePageError::NotAllocated { error, .. })
            | VmError::AllocateRam(error)) = &error
            else {
                panic!("{error:?}");
            };
            assert_eq!(error.raw_os_error(), Some(code));
            assert!(
                matches!(
                    allocate_all(&advise, &ranges, 1, Some(page), &|| false),
                    Err(VmError::HugePages(_))
                ) == is_missing
            );
        }
    }
}

/// The answer of this thread is for all of them.
#[test]
#[cfg_attr(miri, ignore = "Miri has no seccomp")]
fn a_request_to_end_cancels_all_threads() {
    let ram = FakeRam::default();
    let advise = |_, _| {
        ram.wait_for_threads(4);
        Ok(())
    };
    let canceled = || {
        ram.wait_for_threads(4);
        true
    };
    let ranges = std::slice::from_ref(&(0..4 * PART));
    let result = allocate_all(&advise, ranges, 4, None, &canceled);
    assert!(matches!(result, Err(VmError::Canceled)), "{result:?}");
}

const EAGAIN: i32 = libc::EAGAIN;
const ENOMEM: i32 = libc::ENOMEM;

/// Combines 8 blocks. `result` gets the number of the block, or `None` for all at once, and
/// how often that was tried before. Returns the result, the first error, and every attempt.
fn combine_8(
    result: impl Fn(Option<usize>, usize) -> i32,
    canceled: &dyn Fn() -> bool,
) -> (Result<(), VmError>, Option<i32>, Vec<Option<usize>>) {
    let start = 3 * HUGE_PAGE;
    let (mut attempts, mut error) = (Vec::new(), None);
    let combine = |blocks: Range<usize>| {
        let block = (blocks.len() == HUGE_PAGE).then(|| (blocks.start - start) / HUGE_PAGE);
        let before = attempts.iter().filter(|&&a| a == block).count();
        attempts.push(block);
        match result(block, before) {
            0 => Ok(()),
            error => Err(io::Error::from_raw_os_error(error)),
        }
    };
    let result = combine_blocks(start..start + 8 * HUGE_PAGE, combine, canceled, &mut error);
    (result, error.and_then(|e| e.raw_os_error()), attempts)
}

#[test]
fn blocks_are_combined_one_by_one_only_after_a_failure() {
    let (result, error, attempts) = combine_8(|_, _| 0, &|| false);
    assert!(result.is_ok());
    assert_eq!((error, attempts), (None, vec![None]));

    // Failures that do not follow each other do not end it.
    let fails = |block| match block {
        None | Some(1 | 3 | 5) => ENOMEM,
        _ => 0,
    };
    let (result, error, attempts) = combine_8(|block, _| fails(block), &|| false);
    assert!(result.is_ok());
    assert_eq!(error, Some(ENOMEM));
    let all: Vec<_> = [None].into_iter().chain((0..8).map(Some)).collect();
    assert_eq!(attempts, all);
}

#[test]
fn two_failures_in_a_row_end_the_attempts() {
    let fails = |block| match block {
        None | Some(1) => ENOMEM,
        Some(3) => libc::EBUSY,
        Some(4..) => libc::EINVAL,
        _ => 0,
    };
    let (result, error, attempts) = combine_8(|block, _| fails(block), &|| false);
    assert!(result.is_ok());
    // The first error is kept.
    assert_eq!(error, Some(ENOMEM));
    let expected = [None, Some(0), Some(1), Some(2), Some(3), Some(4)];
    assert_eq!(attempts, expected);
}

#[test]
fn a_block_in_use_is_tried_again() {
    let result = |block, before| match block {
        None => EAGAIN,
        // This one succeeds in the end, and the next one never.
        Some(2) if before < ATTEMPTS as usize - 1 => EAGAIN,
        Some(3) => EAGAIN,
        _ => 0,
    };
    let (result, error, attempts) = combine_8(result, &|| false);
    assert!(result.is_ok());
    assert_eq!(error, Some(EAGAIN));
    let count = |block| attempts.iter().filter(|&&a| a == block).count();
    assert_eq!(count(None), 1);
    for block in 0..8 {
        let again = matches!(block, 2 | 3);
        let expected = if again { ATTEMPTS as usize } else { 1 };
        assert_eq!(count(Some(block)), expected, "{block}");
    }
}

#[test]
fn combining_one_by_one_can_be_canceled() {
    let calls = Cell::new(0);
    let canceled = || {
        calls.set(calls.get() + 1);
        calls.get() == 3
    };
    let fails = |block: Option<usize>, _| if block.is_none() { ENOMEM } else { 0 };
    let (result, _, attempts) = combine_8(fails, &canceled);
    assert!(matches!(result, Err(VmError::Canceled)));
    assert_eq!(attempts, [None, Some(0), Some(1)]);
}

/// What the kernel does not tell is unknown and not missing.
#[test]
#[cfg_attr(miri, ignore = "Miri has no memfd")]
fn pages_whose_state_cannot_be_read_are_unknown() {
    const LEN: usize = 2 * HUGE_PAGE;
    let forbidden = || Err(io::Error::from_raw_os_error(libc::EACCES));
    // This file does not know the operation.
    let wrong = || File::open("/dev/null");
    for (pagemap, message) in [(forbidden(), "os error 13"), (wrong(), "os error 25")] {
        let pagemap = HostFile::from(pagemap);
        for (allocation, expected) in [
            (RamAllocation::OnDemand, HUGE_PAGE),
            (RamAllocation::Prepared, LEN),
        ] {
            let ram = memory(&[(0, LEN)]);
            let ranges = std::slice::from_ref(&(0..LEN));
            let result = prepare(&ram.mapping, ranges, allocation, 1, pagemap.file(), &|| {
                false
            });
            let status = result.unwrap();
            assert_eq!((status.checked, status.checked_huge), (0, 0));
            assert_eq!(status.unknown, expected as u64);
            assert!(!status.check_passed() && !status.pages_missing());
            let error = status.check_error.as_deref().unwrap();
            assert!(error.contains(message), "{error}");
            let text = status.to_string();
            assert!(text.starts_with("cannot check"), "{text}");
            assert!(text.contains(message), "{text}");
        }
    }
}

#[test]
fn a_status_shows_what_is_known() {
    let status = RamStatus {
        allocation: RamAllocation::Prepared,
        checked: 6 << 20,
        checked_huge: 4 << 20,
        unknown: 8 << 20,
        error: Some("first".into()),
        check_error: Some("second".into()),
    };
    assert!(status.pages_missing());
    let text = status.to_string();
    assert!(text.contains("only 4 of 6 MiB"), "{text}");
    let end = "(first) (the state of 8 MiB is unknown: second)";
    assert!(text.ends_with(end), "{text}");
}

/// The kernel refuses pages after the end of the file, as it does if there is no memory.
#[test]
#[cfg_attr(miri, ignore = "Miri has no memfd")]
fn missing_memory_is_an_error_and_not_a_signal() {
    let file = sealed_memfd(MIB as u64).unwrap();
    let mapping = Mapping::new(file, 4 * MIB).unwrap();
    for (allocation, start) in [
        (RamAllocation::Prepared, 0),
        (RamAllocation::OnDemand, 2 * MIB),
    ] {
        let result = prepare(
            &mapping,
            std::slice::from_ref(&(start..4 * MIB)),
            allocation,
            1,
            Ok(&pagemap().unwrap()),
            &|| false,
        );
        let Err(VmError::AllocateRam(error)) = result else {
            panic!("{result:?}");
        };
        assert_eq!(error.kind(), io::ErrorKind::OutOfMemory);
        assert!(error.to_string().contains("shared memory"), "{error}");
    }
}

/// Whether RAM in these ranges may be allocated.
fn check(allocation: RamAllocation, ranges: &[AddressRange]) -> Result<(), VmError> {
    CheckedAllocation::new(&HostFiles::open(), allocation, ranges).map(|_| ())
}

/// This does not even create the RAM, so it is safe if the check is wrong.
#[test]
#[cfg_attr(miri, ignore = "Miri cannot read /proc")]
fn ram_that_the_host_does_not_have_is_refused() {
    let ranges = [AddressRange::new(0, 1 << 46).unwrap()];
    let result = check(RamAllocation::Prepared, &ranges);
    let Err(VmError::AllocateRam(error)) = result else {
        panic!("{result:?}");
    };
    assert_eq!(error.kind(), io::ErrorKind::OutOfMemory);
    assert!(error.to_string().starts_with("67108864 MiB"), "{error}");
    // The same RAM is possible if the guest does not use all of it.
    check(RamAllocation::OnDemand, &ranges).unwrap();
}

#[test]
fn all_ranges_count_for_the_available_memory() {
    let range = |start| AddressRange::new(start, 2 << 20).unwrap();
    let ranges = [range(0), range(4 << 20)];
    MEMINFO.set(Some(|| Ok("MemAvailable: 4096 kB".into())));
    check(RamAllocation::Prepared, &ranges).unwrap();
    MEMINFO.set(Some(|| Ok("MemAvailable: 4095 kB".into())));
    let result = check(RamAllocation::Prepared, &ranges);
    MEMINFO.set(None);
    assert!(matches!(result, Err(VmError::AllocateRam(_))), "{result:?}");
}

#[test]
fn meminfo_is_understood() {
    let text = "MemTotal:       100 kB\nMemAvailable:    2048 kB\nBuffers: 1 kB\n";
    assert_eq!(available(text).unwrap(), 2 << 20);
    for text in ["", "MemAvailable: x kB", "MemAvailable: 5"] {
        assert!(available(text).is_err());
    }
}

/// Checks RAM of 8 GiB while the host has what `at` says, with a clock that only runs while this waits.
/// Returns the result and how long it took. `canceled` gets the time. This also checks that the user
/// learns about each wait of a second.
fn check_after(
    is_after_vm: bool,
    at: impl Fn(Duration) -> Result<Option<Look>, VmError>,
    canceled: impl Fn(Duration) -> bool,
) -> (Result<Duration, VmError>, Duration) {
    let time = Cell::new(Duration::ZERO);
    let mut told = Vec::new();
    let mut tell = || told.push(time.get());
    let clock = Clock {
        now: &|| time.get(),
        sleep: &|duration| {
            time.set(time.get() + duration);
            assert!(time.get() < Duration::from_secs(3600), "this never ends");
        },
    };
    let mut look = || at(time.get());
    let result = check_pages(
        8 << 30,
        is_after_vm.then_some(&mut tell as &mut dyn FnMut()),
        &mut look,
        &|| canceled(time.get()),
        &clock,
    );
    let time = time.get();
    if let Ok(waited) = result {
        assert_eq!(waited, time);
    }
    let second = Duration::from_secs(1);
    let expected = if time > second { vec![second] } else { vec![] };
    assert_eq!(told, expected, "{time:?}");
    (result, time)
}

/// The kernel has added pages, and there are this many bytes now.
fn found(available: u64) -> Result<Option<Look>, VmError> {
    Ok(Some(Look {
        available,
        adds: true,
        refusal: Some(HugePageError::TooLittleMemory {
            page: HugePageSize::TwoMib,
            needed: 4096,
            pool: HugePagePool {
                free: 0,
                reserved: 0,
                can_add: 4096,
                added: 0,
            },
            available,
            waited: Duration::ZERO,
        }),
    }))
}

fn is_refused(result: &Result<Duration, VmError>) -> bool {
    matches!(
        result,
        Err(VmError::HugePages(HugePageError::TooLittleMemory { .. }))
    )
}

#[test]
fn a_reset_waits_for_the_pages_of_the_last_vm() {
    let seconds = Duration::from_secs;
    let returns_after = |end: Duration, step: Duration| {
        move |time: Duration| {
            let steps = time.as_secs() / step.as_secs();
            let all = end.as_secs() / step.as_secs();
            found((8 << 30) * steps.min(all) / all)
        }
    };
    let never = |_| false;
    // Slower than measured, and with long pauses.
    for (end, step) in [(1, 1), (20, 1), (100, 1), (200, 20), (232, 29)] {
        let (result, time) = check_after(true, returns_after(seconds(end), seconds(step)), never);
        assert!(result.is_ok(), "{end} s: {result:?} after {time:?}");
        assert!(time >= seconds(end) && time < seconds(end + 1), "{time:?}");
    }
    // A new VM has nothing to wait for.
    let (result, time) = check_after(false, returns_after(seconds(1), seconds(1)), never);
    assert!(is_refused(&result), "{result:?}");
    assert_eq!(time, Duration::ZERO);

    // Nothing returns, or not enough. The error has the time. Memory that comes and goes is no progress.
    let (result, time) = check_after(true, |_| found(1 << 30), never);
    assert!(is_refused(&result), "{result:?}");
    assert!(time >= seconds(30) && time < seconds(31), "{time:?}");
    let error = result.unwrap_err().to_string();
    let end = " available (after 30 s of waiting for the memory of the last VM)";
    assert!(error.ends_with(end), "{error}");
    let some = |time: Duration| found(time.as_secs().min(10) * LEAST_RETURN);
    let (result, time) = check_after(true, some, never);
    assert!(is_refused(&result), "{result:?}");
    assert!(time >= seconds(40) && time < seconds(41), "{time:?}");
    let (result, time) = check_after(true, |time| found((time.as_secs() % 2) << 30), never);
    assert!(is_refused(&result), "{result:?}");
    assert!(time >= seconds(31) && time < seconds(32), "{time:?}");
    // It goes on forever: 30 seconds, and 30 for each GiB.
    let (result, time) = check_after(true, |time| found(time.as_secs() * LEAST_RETURN), never);
    assert!(is_refused(&result), "{result:?}");
    assert!(time >= seconds(270) && time < seconds(271), "{time:?}");
}

/// Other programs change the available memory a little all the time. That must not make the wait longer.
#[test]
fn little_memory_is_no_progress_for_a_reset() {
    let seconds = Duration::from_secs;
    let never = |_| false;
    // A MiB every 2 seconds, which has not become enough for progress after 30.
    let creeps = |time: Duration| found((1 << 30) + ((time.as_secs() / 2) << 20));
    let (result, time) = check_after(true, creeps, never);
    assert!(is_refused(&result), "{result:?}");
    assert!(time >= seconds(30) && time < seconds(31), "{time:?}");
    // Small steps are progress as soon as they are enough together.
    let slow = |time: Duration| found((7 << 30) + (time.as_secs() << 20).min(200 << 20));
    let (result, time) = check_after(true, slow, never);
    assert!(is_refused(&result), "{result:?}");
    assert!(
        time >= seconds(192 + 30) && time < seconds(192 + 31),
        "{time:?}"
    );
    // If less than that is missing, the RAM is there as soon as it is enough.
    for missing in [1, LEAST_RETURN - 1, LEAST_RETURN] {
        let returns = |time| found((8 << 30) - if time < seconds(20) { missing } else { 0 });
        let (result, time) = check_after(true, returns, never);
        assert_eq!(result.unwrap(), time);
        assert_eq!(time, seconds(20));
    }
}

#[test]
fn the_wait_for_pages_ends_at_once_if_that_helps_nobody() {
    let seconds = Duration::from_secs;
    let (result, time) = check_after(true, |_| found(0), |time| time >= seconds(3));
    assert!(matches!(result, Err(VmError::Canceled)), "{result:?}");
    assert!(time < seconds(3) + Duration::from_millis(100), "{time:?}");

    // The kernel neither adds pages nor takes them away, so it can tell the reason.
    let fixed = |_| {
        Ok(Some(Look {
            available: 0,
            adds: false,
            refusal: None,
        }))
    };
    let never = |_| false;
    // It has added pages for others, or for the last VM.
    let full = |_| {
        Ok(Some(Look {
            available: 0,
            adds: true,
            refusal: None,
        }))
    };
    let unknown = || Err(VmError::AvailableMemoryUnknown(io::Error::other("test")));
    for (result, least) in [
        (check_after(true, fixed, never), 0),
        (check_after(true, |_| Ok(None), never), 0),
        (check_after(true, full, never), 30),
    ] {
        let (result, time) = result;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(time.as_secs(), least);
    }
    let (result, _) = check_after(true, |_| unknown(), never);
    assert!(matches!(result, Err(VmError::AvailableMemoryUnknown(_))));
    // The number of GiB is limited.
    assert!(return_limit(u64::MAX) > return_limit(1 << 40));
}

/// Without the number, the RAM could use up the memory of the host.
#[test]
fn unknown_available_memory_is_an_error() {
    let ranges = [AddressRange::new(0, HUGE_PAGE as u64).unwrap()];
    let forbidden: fn() -> _ = || Err(io::Error::from_raw_os_error(libc::EACCES));
    let empty: fn() -> _ = || Ok(String::new());
    for (meminfo, message) in [(forbidden, "os error 13"), (empty, "MemAvailable")] {
        MEMINFO.set(Some(meminfo));
        let result = check(RamAllocation::Prepared, &ranges);
        let on_demand = check(RamAllocation::OnDemand, &ranges);
        MEMINFO.set(None);
        let Err(error @ VmError::AvailableMemoryUnknown(_)) = result else {
            panic!("{result:?}");
        };
        let error = error.to_string();
        assert!(error.contains("/proc/meminfo"), "{error}");
        assert!(error.contains(message), "{error}");
        // This does not need the number.
        assert!(on_demand.is_ok(), "{on_demand:?}");
    }
}

/// The check would otherwise mean nothing.
#[test]
#[should_panic = "larger than what was checked"]
#[cfg_attr(miri, ignore = "Miri has no memfd")]
fn ram_that_was_not_checked_is_not_prepared() {
    let checked = [AddressRange::new(0, MIB as u64).unwrap()];
    let files = HostFiles::open();
    let checked = CheckedAllocation::new(&files, RamAllocation::Prepared, &checked).unwrap();
    let ram = memory(&[(0, 2 * MIB)]);
    let _ = ram.prepare(&checked, &|| false);
}

/// Compares the method of before with the current one: it allocated all small pages first and
/// combined them later, in one thread. See `docs/testing.md` for the way to run it.
#[test]
#[ignore = "only measures"]
fn measure_the_time_to_prepare() {
    const LEN: usize = 16 << 30;
    const ROUNDS: usize = 5;
    if std::env::var_os("TIVISOR_MEASURE").is_none() {
        println!("NOT MEASURED, because TIVISOR_MEASURE is not set");
        return;
    }
    let files = HostFiles::open();
    if available_memory(&files).unwrap() < LEN as u64 * 5 / 4 {
        println!("NOT MEASURED, because less than 20 GiB are available");
        return;
    }
    let cpu_time = || {
        // SAFETY: zeros are valid for this type, and the call only writes to it.
        let usage = unsafe {
            let mut usage = std::mem::zeroed::<libc::rusage>();
            assert_eq!(libc::getrusage(libc::RUSAGE_SELF, &mut usage), 0);
            usage
        };
        let seconds = |time: libc::timeval| time.tv_sec as f64 + time.tv_usec as f64 / 1e6;
        seconds(usage.ru_utime) + seconds(usage.ru_stime)
    };
    let before = |mapping: &Mapping| {
        let advise = |range, advice| mapping.advise(range, advice);
        advise(0..LEN, libc::MADV_HUGEPAGE).unwrap();
        let mut error = None;
        for start in (0..LEN).step_by(PART) {
            let part = start..start + PART;
            populate(&advise, part.clone()).unwrap();
            let combine = |blocks| advise(blocks, libc::MADV_COLLAPSE);
            combine_blocks(part, combine, &|| false, &mut error).unwrap();
        }
    };
    let now = |mapping: &Mapping, threads| {
        let pagemap = files.pagemap.file();
        let ranges = std::slice::from_ref(&(0..LEN));
        let allocation = RamAllocation::Prepared;
        prepare(mapping, ranges, allocation, threads, pagemap, &|| false).unwrap();
    };
    let most = threads(LEN as u64, files.cpus);
    let methods = [
        "before".to_string(),
        "now, 1 thread".into(),
        format!("now, {most} threads"),
    ];
    let mut results = methods.each_ref().map(|_| Vec::new());
    for _ in 0..ROUNDS {
        for (method, results) in results.iter_mut().enumerate() {
            let mapping = Mapping::new(sealed_memfd(LEN as u64).unwrap(), LEN).unwrap();
            let (start, cpu) = (Instant::now(), cpu_time());
            match method {
                0 => before(&mapping),
                1 => now(&mapping, 1),
                _ => now(&mapping, most),
            }
            let time = start.elapsed().as_secs_f64();
            results.push((time, cpu_time() - cpu, count_huge(&mapping, 0..LEN)));
        }
    }
    let load = fs::read_to_string("/proc/loadavg").unwrap();
    let setting = fs::read_to_string("/sys/kernel/mm/transparent_hugepage/shmem_enabled");
    println!(
        "load {}, shmem_enabled {}",
        load.trim(),
        setting.unwrap().trim()
    );
    for (name, mut results) in methods.iter().zip(results) {
        results.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
        let per_gib = |seconds: f64| seconds / (LEN >> 30) as f64;
        let mut cpu: Vec<_> = results.iter().map(|r| r.1).collect();
        cpu.sort_unstable_by(f64::total_cmp);
        let huge = results.iter().map(|r| r.2).min().unwrap();
        println!(
            "{name}: for 1 GiB {:.3} s ({:.3} to {:.3}), CPU time {:.3} s; at least {} % in 2 MiB pages",
            per_gib(results[ROUNDS / 2].0),
            per_gib(results[0].0),
            per_gib(results[ROUNDS - 1].0),
            per_gib(cpu[ROUNDS / 2]),
            huge * 100 / LEN,
        );
    }
}
