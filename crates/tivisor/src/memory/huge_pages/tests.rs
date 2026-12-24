use std::cell::Cell;
use std::time::Instant;

use super::*;
use crate::address_map::AddressMap;
use crate::memory::sealed_memfd;
use crate::range_map::AddressRange;

const MIB: usize = 1 << 20;

/// Whether the settings of the host allow 2 MiB pages in shared memory with
/// `MADV_HUGEPAGE`.
pub(crate) fn shmem_thp_is_allowed() -> bool {
    // A kernel without support does not have the file.
    let setting = fs::read_to_string("/sys/kernel/mm/transparent_hugepage/shmem_enabled");
    let setting = setting.unwrap_or_default();
    let status = fs::read_to_string("/proc/self/status").unwrap();
    // The parent process can forbid them too.
    status.contains("THP_enabled:\t1")
        && ["[always]", "[within_size]", "[advise]", "[force]"]
            .iter()
            .any(|s| setting.contains(s))
}

/// Creates RAM until everything that is checked is in 2 MiB pages.
///
/// The host can run out of free ones for a moment. That is no fault of this program, so it
/// is tried again, and the message tells the difference.
#[track_caller]
pub(crate) fn create_huge<T>(mut create: impl FnMut() -> (T, RamStatus)) -> (T, RamStatus) {
    let start = Instant::now();
    loop {
        let (ram, status) = create();
        if status.check_passed() {
            return (ram, status);
        }
        drop(ram);
        let error = status.error.as_deref().unwrap_or_default();
        // EAGAIN is a page in use, ENOMEM a lack of free pages, and EBUSY the limit of a
        // cgroup. An access on demand has no error.
        let on_demand = status.allocation == RamAllocation::OnDemand;
        let errors = ["error 11)", "error 12)", "error 16)"];
        let shortage = on_demand || errors.iter().any(|e| error.ends_with(e));
        assert!(shortage, "wrong: {status:?}");
        assert!(
            start.elapsed() < Duration::from_secs(300),
            "NOT TESTED, the host has no free 2 MiB pages (see /proc/buddyinfo): {status:?}"
        );
        thread::sleep(Duration::from_millis(100));
    }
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
        let status = ram.prepare(RamAllocation::Prepared, &|| false).unwrap();
        (ram, status)
    });
    assert_eq!(status.checked, 3 * HUGE_PAGE as u64);
    assert_eq!(status.error, None);
    let (allocated, huge) = smaps(&ram.mapping);
    // On hosts that allow it, the parts at the ends can be in huge pages too.
    assert!(huge >= 3 * HUGE_PAGE, "{huge:#x}");
    assert!(allocated >= 8 * MIB + 0x1000, "{allocated:#x}");
    assert_eq!(huge_bytes(&ram.mapping, 0..0).unwrap(), 0);

    // The memory is still zero and separate.
    ram.write(17 * MIB as u64, &[7]).unwrap();
    for (address, expected) in [(MIB, 0), (17 * MIB, 7), (18 * MIB, 0)] {
        let mut byte = [9];
        ram.read(address as u64, &mut byte).unwrap();
        assert_eq!(byte, [expected]);
    }
}

#[test]
#[cfg_attr(miri, ignore = "Miri has no memfd")]
fn ram_on_demand_depends_on_the_host() {
    let create = || {
        let ram = memory(&[(0x1000, 0x1000), (2 * MIB, 16 * MIB)]);
        let status = ram.prepare(RamAllocation::OnDemand, &|| true).unwrap();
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
        assert!(status.to_string().contains("shmem_enabled"), "{status}");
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
        let status = ram.prepare(allocation, &|| false).unwrap();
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
            if let Err(e) = collapse(&ram.mapping, range) {
                status.checked = 1;
                status.error = Some(e.to_string());
            }
        }
        (ram, status)
    });
    let mapping = &ram.mapping;
    let count = |range| huge_bytes(mapping, range).unwrap() / HUGE_PAGE as u64;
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
    let result = ram.prepare(RamAllocation::Prepared, &canceled);
    assert!(matches!(result, Err(VmError::Canceled)), "{result:?}");
    assert_eq!(calls.get(), 2);
    assert!(smaps(&ram.mapping).0 <= PART);
}

/// The kernel refuses pages after the end of the file, as it does if there is no memory.
#[test]
#[cfg_attr(miri, ignore = "Miri has no memfd")]
fn missing_memory_is_an_error_and_not_a_signal() {
    let file = sealed_memfd(MIB as u64).unwrap();
    let mapping = Mapping::new(&file, 4 * MIB).unwrap();
    for (allocation, start) in [
        (RamAllocation::Prepared, 0),
        (RamAllocation::OnDemand, 2 * MIB),
    ] {
        let result = prepare(
            &mapping,
            std::slice::from_ref(&(start..4 * MIB)),
            allocation,
            &|| false,
        );
        let Err(VmError::AllocateRam(error)) = result else {
            panic!("{result:?}");
        };
        assert_eq!(error.kind(), io::ErrorKind::OutOfMemory);
        assert!(error.to_string().contains("shared memory"), "{error}");
    }
}

#[test]
#[cfg_attr(miri, ignore = "Miri has no memfd")]
fn ram_that_the_host_does_not_have_is_refused_at_once() {
    let ram = memory(&[(0, 1 << 46)]);
    let never = || panic!("it began");
    let result = ram.prepare(RamAllocation::Prepared, &never);
    let Err(VmError::AllocateRam(error)) = result else {
        panic!("{result:?}");
    };
    assert_eq!(error.kind(), io::ErrorKind::OutOfMemory);
    assert!(error.to_string().starts_with("67108864 MiB"), "{error}");
    assert_eq!(smaps(&ram.mapping).0, 0);
    // The same RAM is possible if the guest does not use all of it.
    ram.prepare(RamAllocation::OnDemand, &never).unwrap();
}

#[test]
fn meminfo_is_understood() {
    let text = "MemTotal:       100 kB\nMemAvailable:    2048 kB\nBuffers: 1 kB\n";
    assert_eq!(available(text), Some(2 << 20));
    for text in ["", "MemAvailable: x kB", "MemAvailable: 5"] {
        assert_eq!(available(text), None);
    }
}
