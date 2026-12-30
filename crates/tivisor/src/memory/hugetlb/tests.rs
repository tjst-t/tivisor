use std::collections::BTreeSet;
use std::os::unix::fs::FileExt;
use std::sync::Mutex;

use super::*;
use crate::address_map::AddressMap;
use crate::host_files::HostFiles;
use crate::memory::huge_pages::look_for_pages;
use crate::memory::huge_pages::tests::{MEMINFO, prepare_ram};
use crate::memory::{CheckedAllocation, GuestMemory, RamAllocation, place};
use crate::range_map::AddressRange;
use crate::vm::VmError;
use HugePageSize::{OneGib, TwoMib};

const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;

/// Lets one test after the other use the pages of the host. `None` if there are none for tests.
///
/// They belong to the whole host, so tests only use them if somebody says so:
/// `HUGE_PAGES_2M=1024 HUGE_PAGES_1G=4 scripts/test-on-kernel.sh 6.12`
pub(crate) fn pages_for_tests() -> Option<std::sync::MutexGuard<'static, ()>> {
    static LOCK: Mutex<()> = Mutex::new(());
    if std::env::var_os("TIVISOR_HUGE_PAGES").is_none() {
        println!("NOT TESTED, because TIVISOR_HUGE_PAGES is not set");
        return None;
    }
    Some(
        LOCK.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    )
}

fn range(start: u64, len: u64) -> AddressRange {
    AddressRange::new(start, len).unwrap()
}

/// A file with this content.
fn file(content: &str) -> HostFile {
    let file = crate::memory::sealed_memfd(content.len() as u64).unwrap();
    file.write_all_at(content.as_bytes(), 0).unwrap();
    Ok(file).into()
}

fn create(files: &HostFiles, page: HugePageSize, len: u64) -> Result<GuestMemory, VmError> {
    let ranges = [range(0, len)];
    CheckedAllocation::new(files, RamAllocation::Reserved(page), &ranges)?.create(&ranges)
}

#[test]
fn the_numbers_of_the_host_are_understood() {
    let files = |numbers: [&str; 4]| PoolFiles {
        page: TwoMib,
        files: numbers.map(file),
    };
    let pool = files(["7\n", "3\n", "5\n", "1\n"]).read().unwrap();
    let expected = HugePagePool {
        free: 7,
        reserved: 3,
        can_add: 4,
        added: 1,
    };
    assert_eq!(pool, expected);
    assert_eq!(pool.available(), 8);
    // Somebody has changed the limit after the pages were added, or the numbers do not fit.
    let pool = files(["1\n", "2\n", "0\n", "9\n"]).read().unwrap();
    assert_eq!((pool.can_add, pool.available()), (0, 0));
    files(["1\n", "2\n", "x\n", "9\n"]).read().unwrap_err();

    let mut host = HostFiles::open();
    assert!(host.huge_page_pool(TwoMib).is_err());
    host.huge_pages = Some(files(["7\n", "3\n", "5\n", "1\n"]));
    assert_eq!(host.huge_page_pool(TwoMib).unwrap(), expected);
    // These are other pages.
    assert!(host.huge_page_pool(OneGib).is_err());
}

#[test]
fn ram_has_to_be_a_multiple() {
    let files = HostFiles::open();
    for (page, ram, text) in [
        (TwoMib, 5 * MIB, "4 or 6 MiB are"),
        (TwoMib, MIB, "; 2 MiB are"),
        (OneGib, 3 * GIB - 2 * MIB, "2048 or 3072 MiB are"),
        (OneGib, 0x1000, "; 1024 MiB are"),
    ] {
        let error = create(&files, page, ram).unwrap_err();
        assert!(
            matches!(error, VmError::HugePages(HugePageError::Size { .. })),
            "{error:?}"
        );
        let error = error.to_string();
        assert!(error.contains(text), "{error}");
        assert!(error.contains(&format!("{page}, the size")), "{error}");
    }
    assert_eq!(multiples_around(u64::MAX, OneGib).1, None);
}

/// The kernel would end other processes to find the memory for the pages that it may add.
#[test]
fn pages_for_which_the_host_has_no_memory_are_refused() {
    let files = |numbers: [&str; 4]| {
        let mut files = HostFiles::open();
        files.huge_pages = Some(PoolFiles {
            page: TwoMib,
            files: numbers.map(file),
        });
        files
    };
    let check = |files: &HostFiles, pages: u64| {
        let ranges = [range(0, pages * TwoMib.bytes())];
        CheckedAllocation::new(files, RamAllocation::Reserved(TwoMib), &ranges).map(|_| ())
    };
    // 4 pages are free and not promised, and the kernel may add 100.
    let some = files(["7\n", "3\n", "101\n", "1\n"]);
    let none = files(["7\n", "3\n", "0\n", "0\n"]);
    let unknown = files(["7\n", "3\n", "x\n", "0\n"]);
    // Enough for 3 pages.
    MEMINFO.set(Some(|| Ok("MemAvailable: 6144 kB".into())));
    let results = [4, 7].map(|pages| check(&some, pages));
    let refused = [8, 104].map(|pages| check(&some, pages));
    let too_many = check(&some, 105);
    // It cannot add any, so it finds that out at once.
    let others = [check(&none, 1000), check(&unknown, 1000)];
    let limit = some.huge_page_pool(TwoMib).unwrap();
    let limit = limit.available_with(TwoMib, || crate::memory::available_memory(&some));
    MEMINFO.set(Some(|| Ok("MemAvailable: 999999999 kB".into())));
    let too_many = [too_many, check(&some, 105)];
    MEMINFO.set(Some(|| Err(io::ErrorKind::PermissionDenied.into())));
    let without = [check(&some, 4), check(&none, 5)];
    let not_known = check(&some, 5);
    MEMINFO.set(None);
    for result in results.into_iter().chain(others).chain(without) {
        result.unwrap();
    }
    assert!(matches!(not_known, Err(VmError::AvailableMemoryUnknown(_))));
    assert_eq!(limit.unwrap(), 7 * TwoMib.bytes());
    for (result, mib) in refused.into_iter().zip([8, 200]) {
        let error = result.unwrap_err();
        let VmError::HugePages(HugePageError::TooLittleMemory { .. }) = &error else {
            panic!("{error:?}");
        };
        let error = error.to_string();
        let expected = format!(
            "only 4 free ones that are not promised to others. It may add more, but {mib} MiB are \
             necessary for that, and only 6 MiB"
        );
        assert!(error.contains(&expected), "{error}");
    }
    // The kernel would say so without a limit: no memory is needed for what cannot be added.
    let pool = none.huge_page_pool(TwoMib).unwrap();
    let limit = pool.available_with(TwoMib, || panic!("nobody needs this"));
    assert_eq!(limit.unwrap(), 4 * TwoMib.bytes());
    // It would take the memory for 100 pages before it finds that out.
    for result in too_many {
        let error = result.unwrap_err();
        assert!(
            matches!(
                &error,
                VmError::HugePages(HugePageError::TooFewPages { .. })
            ),
            "{error:?}"
        );
        let error = error.to_string();
        let expected = "needs 105 pages of 2 MiB, but the host has only 4 free ones that are not \
                        promised to others, and may add only 100";
        assert!(error.contains(expected), "{error}");
    }
}

/// Memory can only come back later if the kernel adds pages, or has added some that it takes away.
#[test]
fn a_reset_only_waits_if_the_kernel_adds_pages() {
    MEMINFO.set(Some(|| Ok("MemAvailable: 6144 kB".into())));
    let result = [
        ("0", "0", false),
        ("5", "0", true),
        ("5", "2", true),
        // It has added all that it may, or may not add any more.
        ("5", "5", true),
        ("0", "2", true),
    ]
    .map(|(most, added, adds)| {
        let mut files = HostFiles::open();
        files.huge_pages = Some(PoolFiles {
            page: TwoMib,
            files: ["1", "0", most, added].map(file),
        });
        let found = look_for_pages(&files, 100, TwoMib);
        (found.map(|found| found.unwrap().adds), adds, most, added)
    });
    MEMINFO.set(None);
    for (found, adds, most, added) in result {
        assert_eq!(found.unwrap(), adds, "{added} of {most}");
    }
}

/// Each page of 1 GiB fits to addresses of the guest, so the CPU can use it as a whole.
#[test]
fn the_ram_of_every_vm_consists_of_whole_pages() {
    for page in [TwoMib, OneGib] {
        // Below and above 3 GiB, and above 1 TiB.
        for ram in [1, 2, 3, 4, 7, 1011, 1012, 3000].map(|gib| gib * GIB) {
            for map in [AddressMap::direct_boot(ram, 46), AddressMap::uefi(ram, 46)] {
                let ranges = map.unwrap().ram_ranges();
                let (placements, len) = place(&ranges, page.bytes() as usize).unwrap();
                assert_eq!(len as u64, ram, "there is a hole");
                for p in placements {
                    for value in [p.guest.start(), p.guest.len(), p.offset as u64] {
                        assert!(value.is_multiple_of(page.bytes()), "{ram:#x}: {p:x?}");
                    }
                }
            }
        }
    }
    // Another layout. The middle of the ranges still fits.
    let ranges = [range(MIB, GIB), range(2 * GIB + 3 * MIB, 2 * GIB)];
    let (placements, _) = place(&ranges, GIB as usize).unwrap();
    let offsets = placements.iter().map(|p| p.offset as u64);
    // The first range ends at 1 GiB + 1 MiB of the file.
    assert!(offsets.eq([MIB, GIB + 3 * MIB]));
}

/// No host has so many pages. This is also what happens on a host without any.
#[test]
#[cfg_attr(miri, ignore = "Miri has no memfd")]
fn too_few_pages_are_an_error() {
    let mut files = HostFiles::open();
    for page in [TwoMib, OneGib] {
        files.huge_pages = Some(PoolFiles::open(page));
        let needed = (64 << 40) / page.bytes();
        match create(&files, page, 64 << 40).unwrap_err() {
            VmError::HugePages(HugePageError::NotReserved {
                needed: n, error, ..
            }) => {
                assert_eq!(n, needed);
                assert_eq!(error.raw_os_error(), Some(libc::ENOMEM));
            }
            VmError::HugePages(HugePageError::Unsupported { .. }) if page == OneGib => {
                println!("NOT TESTED for {page}, because this host has no such pages");
            }
            error => panic!("{error:?}"),
        }
    }
    // The error for a size that no x86 CPU has.
    let error = crate::memory::memfd(libc::MFD_HUGETLB | libc::MFD_HUGE_16MB).unwrap_err();
    let code = error.raw_os_error();
    assert!(
        matches!(code, Some(libc::ENODEV | libc::EINVAL | libc::ENOSYS)),
        "{error}"
    );
}

#[test]
fn an_error_tells_what_can_be_the_reason() {
    let error = || io::Error::from_raw_os_error(libc::ENOMEM);
    let text = |free, reserved, can_add| {
        HugePageError::NotReserved {
            page: TwoMib,
            needed: 8,
            pool: Some(HugePagePool {
                free,
                reserved,
                can_add,
                added: 0,
            }),
            waited: Duration::ZERO,
            error: error(),
        }
        .to_string()
    };
    let few = text(9, 2, 0);
    assert!(few.contains("did not reserve 8 pages of 2 MiB"), "{few}");
    assert!(
        few.contains("9 free ones now, of which 2 are promised"),
        "{few}"
    );
    assert!(!few.contains("cgroup") && !few.contains("may add"), "{few}");
    let enough = text(10, 2, 0);
    assert!(
        enough.contains("possible reasons are the limit hugetlb.2MB.rsvd.max"),
        "{enough}"
    );
    assert!(!enough.contains("too little free memory"), "{enough}");
    assert!(enough.contains("a NUMA policy or cpuset"), "{enough}");
    let added = text(9, 2, 1);
    assert!(added.contains("may add 1 if it has the memory"), "{added}");
    assert!(added.contains("too little free memory"), "{added}");
    let unknown = HugePageError::NotReserved {
        page: OneGib,
        needed: 1,
        pool: None,
        waited: Duration::from_millis(3999),
        error: error(),
    };
    let unknown = unknown.to_string();
    assert!(
        unknown.contains("hugepages-1048576kB does not tell"),
        "{unknown}"
    );
    let wait = " (after 3 s of waiting for the memory of the last VM); ";
    assert!(unknown.contains(wait), "{unknown}");
    assert!(!few.contains("waiting"), "{few}");
    let missing = HugePageError::NotAllocated {
        page: OneGib,
        error: io::Error::from_raw_os_error(libc::EFAULT),
    };
    let missing = missing.to_string();
    assert!(missing.contains("hugetlb.1GB.max"), "{missing}");
    assert!(missing.contains("Possible reasons"), "{missing}");
}

/// Uses pages of the host.
#[test]
#[cfg(not(miri))]
fn ram_gets_all_of_its_pages() {
    let Some(_pages) = pages_for_tests() else {
        return;
    };
    let mut files = HostFiles::open();
    for page in [TwoMib, OneGib] {
        files.huge_pages = Some(PoolFiles::open(page));
        let pool = || files.huge_page_pool(page).unwrap();
        let before = pool();
        let len = 2 * page.bytes();
        let ram = create(&files, page, len).unwrap();
        // They are promised, but not allocated.
        let reserved = HugePagePool {
            reserved: before.reserved + 2,
            ..before
        };
        assert_eq!(pool(), reserved);
        assert!(ram.is_new().unwrap());
        let status = prepare_ram(&ram, RamAllocation::Reserved(page), &|| false).unwrap();
        assert_eq!((status.checked, status.checked_huge), (len, len));
        assert!(status.check_passed());
        let allocated = HugePagePool {
            free: before.free - 2,
            ..before
        };
        assert_eq!(pool(), allocated);
        assert!(!ram.is_new().unwrap());
        assert!(is_not_dumped(ram.mapping.host.as_ptr() as u64));
        // All of it is zero, separate, and usable up to the end.
        for place in [0, page.bytes() - 1, page.bytes(), len - 1] {
            let mut byte = [9];
            ram.read(place, &mut byte).unwrap();
            assert_eq!(byte, [0]);
            ram.write(place, &[place as u8 | 1]).unwrap();
        }
        let mut both = [0; 2];
        ram.read(page.bytes() - 1, &mut both).unwrap();
        assert_eq!(both, [0xff, 1]);
        // Nobody can take the memory away by changing the size.
        for size in [0, page.bytes(), 3 * page.bytes()] {
            let error = ram.mapping.file.set_len(size).unwrap_err();
            assert_eq!(error.raw_os_error(), Some(libc::EPERM));
        }
        assert_eq!(pool(), allocated);
        drop(ram);
        assert_eq!(pool(), before);
        // As a restore has to notice it: one access is enough, also if it only reads.
        let ram = create(&files, page, len).unwrap();
        ram.read(page.bytes(), &mut [0]).unwrap();
        assert!(!ram.is_new().unwrap());
    }
}

/// Whether the mapping at this address stays out of core dumps, which it does because of `dd`.
#[cfg(not(miri))]
fn is_not_dumped(address: u64) -> bool {
    let maps = std::fs::read_to_string("/proc/self/smaps").unwrap();
    let start = format!("{address:x}-");
    let mut lines = maps.lines().skip_while(|line| !line.starts_with(&start));
    let flags = lines.find_map(|line| line.strip_prefix("VmFlags:"));
    let flags = flags.expect("the mapping begins at the address");
    assert!(flags.split_whitespace().any(|flag| flag == "ht"), "{flags}");
    flags.split_whitespace().any(|flag| flag == "dd")
}

/// RAM above 4 GiB is a range of its own. A page that is missing there would end the process later.
#[test]
#[cfg(not(miri))]
fn every_range_gets_its_pages() {
    let Some(_pages) = pages_for_tests() else {
        return;
    };
    let mut files = HostFiles::open();
    for page in [TwoMib, OneGib] {
        files.huge_pages = Some(PoolFiles::open(page));
        let before = files.huge_page_pool(page).unwrap();
        let ranges = [range(0, page.bytes()), range(4 * GIB, 2 * page.bytes())];
        let allocation = RamAllocation::Reserved(page);
        let checked = CheckedAllocation::new(&files, allocation, &ranges).unwrap();
        let ram = checked.create(&ranges).unwrap();
        ram.prepare(&checked, &|| false).unwrap();
        let expected = HugePagePool {
            free: before.free - 3,
            ..before
        };
        assert_eq!(files.huge_page_pool(page).unwrap(), expected);
        drop(ram);
        assert_eq!(files.huge_page_pool(page).unwrap(), before);
    }
}

/// Nothing in this process gives back a part of the RAM. A hole in the file would be one, and the
/// seals do not prevent it.
#[test]
#[cfg_attr(miri, ignore = "Miri cannot read files")]
fn only_disks_can_get_holes() {
    fn search(directory: &std::path::Path, found: &mut BTreeSet<String>) {
        for entry in std::fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                search(&path, found);
            } else if !path.ends_with("tests.rs")
                && !path.components().any(|c| c.as_os_str() == "tests")
            {
                let text = std::fs::read_to_string(&path).unwrap();
                let code = text.lines().filter(|l| !l.trim_start().starts_with("//"));
                let calls = ["FALLOC_FL", "MADV_REMOVE", "MADV_DONTNEED", "MADV_FREE"];
                if code
                    .into_iter()
                    .any(|l| calls.iter().any(|c| l.contains(c)))
                {
                    let name = path.strip_prefix(env!("CARGO_MANIFEST_DIR")).unwrap();
                    found.insert(name.to_str().unwrap().into());
                }
            }
        }
    }
    let mut found = BTreeSet::new();
    let source = concat!(env!("CARGO_MANIFEST_DIR"), "/src");
    search(source.as_ref(), &mut found);
    assert_eq!(found, BTreeSet::from(ONLY_FOR_DISKS.map(String::from)));
}

const ONLY_FOR_DISKS: [&str; 1] = ["src/virtio/blk/host.rs"];
