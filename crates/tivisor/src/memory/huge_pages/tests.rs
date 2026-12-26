use std::cell::Cell;
use std::fs;
use std::time::Instant;

use super::*;
use crate::address_map::AddressMap;
use crate::host_files::HostFile;
use crate::memory::sealed_memfd;
use crate::range_map::AddressRange;

const MIB: usize = 1 << 20;

type ReadMeminfo = fn() -> io::Result<String>;

thread_local! {
    /// Replaces `/proc/meminfo` for this thread.
    pub(crate) static MEMINFO: Cell<Option<ReadMeminfo>> = const { Cell::new(None) };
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

/// Creates RAM until everything that is checked is in 2 MiB pages.
///
/// The host can run out of free ones for a moment. That is no fault of this program, so it
/// is tried again, and the message tells the difference.
#[track_caller]
pub(crate) fn create_huge<T>(mut create: impl FnMut() -> (T, RamStatus)) -> (T, RamStatus) {
    let start = Instant::now();
    let mut attempts = 0;
    loop {
        attempts += 1;
        let (ram, status) = create();
        if status.check_passed() {
            println!("the RAM is in 2 MiB pages after {attempts} attempts");
            return (ram, status);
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
        assert!(
            start.elapsed() < Duration::from_secs(300),
            "NOT TESTED, the host has no free 2 MiB pages (see /proc/buddyinfo): {status:?}"
        );
        thread::sleep(Duration::from_millis(100));
    }
}

fn pagemap() -> io::Result<File> {
    File::open("/proc/self/pagemap")
}

/// Checks and prepares the RAM.
fn prepare_ram(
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
    let start = mapping.host.as_ptr().addr();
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
                    inside = (start..start + mapping.len).contains(&from);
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
    let (ram, status) = create_huge(|| {
        let ram = memory(&layout);
        let status = prepare_ram(&ram, RamAllocation::Prepared, &|| false).unwrap();
        (ram, status)
    });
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
    let (ram, status) = if allowed {
        create_huge(create)
    } else {
        create()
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
    let (ram, _) = create_huge(|| {
        let ram = memory(&[(0, BLOCKS * HUGE_PAGE)]);
        let mut status = RamStatus {
            allocation: RamAllocation::Prepared,
            ..RamStatus::default()
        };
        for block in (0..BLOCKS).step_by(3) {
            let range = block * HUGE_PAGE..(block + 1) * HUGE_PAGE;
            populate(&ram.mapping, range.clone()).unwrap();
            let mut combine = |block| ram.mapping.advise(block, libc::MADV_COLLAPSE);
            if let Err(e) = combine_block(range, &mut combine) {
                status.checked = 1;
                status.error = Some(e.to_string());
            }
        }
        (ram, status)
    });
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
            let status =
                prepare(&ram.mapping, ranges, allocation, pagemap.file(), &|| false).unwrap();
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
