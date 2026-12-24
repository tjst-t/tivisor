use std::cell::{Cell, RefCell};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::process;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Instant;

use super::*;
use crate::address_map::AddressMap;
use crate::device_state::random_numbers;
use crate::memory::{RamAllocation, shmem_thp_is_allowed};

const KIB: u64 = 1 << 10;
const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;
const ID: SavedId = SavedId([5; 16]);

fn never() -> bool {
    false
}

fn memory(ranges: &[(u64, u64)]) -> GuestMemory {
    let range = |&(start, len)| AddressRange::new(start, len).unwrap();
    GuestMemory::new(&ranges.iter().map(range).collect::<Vec<_>>()).unwrap()
}

/// Low and high RAM. No range ends at a multiple of 2 MiB, and the second one begins inside of
/// such a block.
fn small() -> GuestMemory {
    memory(&[
        (0, 5 * MIB + 12 * KIB),
        (8 * MIB + 4 * KIB, 4 * KIB),
        (4 * GIB, 3 * MIB + 4 * KIB),
    ])
}

/// A file on a disk that is already deleted.
fn disk_file() -> File {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let number = NEXT.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("tivisor-ram-{}-{number}", process::id()));
    let mut options = File::options();
    let file = options.read(true).write(true).create_new(true).open(&path);
    let file = file.unwrap();
    fs::remove_file(path).unwrap();
    file
}

fn used(file: &File) -> u64 {
    file.metadata().unwrap().blocks() * 512
}

/// Fills a part of the RAM with random bytes, without its mapping.
fn fill(ram: &GuestMemory, part: Range<u64>, seed: u64) {
    let mut random = random_numbers(seed);
    let mut data = vec![0; CHUNK];
    let mut next = part.start;
    while next < part.end {
        for bytes in data.as_chunks_mut::<8>().0 {
            *bytes = random().to_le_bytes();
        }
        let len = (part.end - next).min(CHUNK as u64);
        let (file, ranges) = ram.file();
        let (guest, offset) = ranges
            .into_iter()
            .find(|(guest, _)| guest.contains(next, 1))
            .unwrap();
        let len = len.min(guest.end() - next);
        let at = offset + (next - guest.start());
        file.write_all_at(&data[..len as usize], at).unwrap();
        next += len;
    }
}

fn fill_all(ram: &GuestMemory) {
    let (_, ranges) = ram.file();
    for (seed, (guest, _)) in (1..).zip(ranges) {
        fill(ram, guest.start()..guest.end(), seed);
    }
}

/// Compares all pages. It allocates nothing.
fn assert_same(a: &GuestMemory, b: &GuestMemory) {
    let ((a, ranges), (b, others)) = (a.file(), b.file());
    assert_eq!(ranges, others);
    let mut data = [vec![0; CHUNK], vec![0; CHUNK]];
    for (guest, offset) in ranges {
        for next in (0..guest.len()).step_by(CHUNK) {
            let len = (guest.len() - next).min(CHUNK as u64) as usize;
            for (file, data) in [a, b].into_iter().zip(&mut data) {
                file.read_exact_at(&mut data[..len], offset + next).unwrap();
            }
            let address = guest.start() + next;
            assert!(data[0][..len] == data[1][..len], "{address:#x}");
        }
    }
}

fn written(ram: &GuestMemory) -> File {
    let file = disk_file();
    write_ram(ram, ID, &file, &never).unwrap();
    file
}

#[test]
fn all_pages_are_the_same_after_reading() {
    let ram = small();
    fill_all(&ram);
    let copy = small();
    read_ram(&copy, ID, &written(&ram), &never).unwrap();
    assert_same(&ram, &copy);
}

#[test]
fn single_pages_have_the_documented_place() {
    let ram = small();
    // The first and the last page of each range, and one page between holes.
    let pages = [
        (0, 2 * MIB),
        (5 * MIB + 8 * KIB, 7 * MIB + 8 * KIB),
        (3 * MIB, 5 * MIB),
        (8 * MIB + 4 * KIB, 8 * MIB + 4 * KIB),
        (4 * GIB, 10 * MIB),
        (4 * GIB + 3 * MIB, 13 * MIB),
    ];
    for (value, (address, _)) in (1..).zip(pages) {
        ram.write(address + 4095, &[value]).unwrap();
    }
    // This page is allocated, but has only zeros.
    ram.write(MIB, &[0]).unwrap();
    let file = written(&ram);

    let mut expected = vec![0; (13 * MIB + 4 * KIB) as usize];
    let mut header = b"TVRAM\0\0\0".to_vec();
    header.extend([1, 0, 0, 0, 3, 0, 0, 0]);
    header.extend([5; 16]);
    for value in [
        expected.len() as u64,
        0,
        5 * MIB + 12 * KIB,
        2 * MIB,
        8 * MIB + 4 * KIB,
        4 * KIB,
        8 * MIB + 4 * KIB,
        4 * GIB,
        3 * MIB + 4 * KIB,
        10 * MIB,
    ] {
        header.extend(value.to_le_bytes());
    }
    expected[..header.len()].copy_from_slice(&header);
    let checksum = crc32(&expected[..4092]);
    expected[4092..4096].copy_from_slice(&checksum.to_le_bytes());
    for (value, (_, place)) in (1..).zip(pages) {
        expected[place as usize + 4095] = value;
    }
    let mut data = vec![0; expected.len()];
    file.read_exact_at(&mut data, 0).unwrap();
    assert!(data == expected);
    assert_eq!(file.metadata().unwrap().len(), expected.len() as u64);

    let copy = small();
    read_ram(&copy, ID, &file, &never).unwrap();
    assert_same(&ram, &copy);
    // The holes were not written. With 2 MiB pages, each page allocates more.
    if !shmem_thp_is_allowed() {
        assert_eq!(used(copy.file().0), pages.len() as u64 * 4 * KIB);
    }
}

/// Saves a VM with 4 GiB that has used `size` bytes.
fn unused_ram_stays_unused(size: u64) {
    let map = AddressMap::direct_boot(4 * GIB, 46).unwrap();
    let new = || {
        let ram = GuestMemory::new(&map.ram_ranges()).unwrap();
        let prepared = ram.prepare(RamAllocation::OnDemand, &never, &mut |_| {});
        prepared.unwrap();
        ram
    };
    let ram = new();
    let half = size / 2;
    fill(&ram, 16 * MIB..16 * MIB + half, 1);
    fill(&ram, 4 * GIB..4 * GIB + half, 2);
    let before = used(ram.file().0);
    let file = written(&ram);
    assert_eq!(used(ram.file().0), before);
    let on_disk = used(&file);
    assert!((size..size + 44 * MIB).contains(&on_disk), "{on_disk}");
    let copy = new();
    read_ram(&copy, ID, &file, &never).unwrap();
    // A 2 MiB page at the start, if the host gives one.
    assert!(used(copy.file().0) <= size + 2 * MIB);
    assert_same(&ram, &copy);
}

#[test]
fn unused_ram_is_neither_allocated_nor_saved() {
    unused_ram_stays_unused(16 * MIB);
}

#[test]
#[ignore = "writes 256 MiB to the disk"]
fn unused_ram_is_neither_allocated_nor_saved_long() {
    unused_ram_stays_unused(256 * MIB);
}

/// Both ways to allocate (D-11).
#[test]
fn prepared_ram_can_be_read_and_written() {
    let new = || {
        let ram = small();
        let prepared = ram.prepare(RamAllocation::Prepared, &never, &mut |_| {});
        prepared.unwrap();
        ram
    };
    let ram = new();
    fill(&ram, 3 * MIB..4 * MIB, 1);
    let before = used(ram.file().0);
    let file = written(&ram);
    // Pages with only zeros are not saved, although all are allocated.
    assert!(used(&file) < 2 * MIB, "{}", used(&file));
    let copy = new();
    read_ram(&copy, ID, &file, &never).unwrap();
    assert_same(&ram, &copy);
    assert_eq!(used(ram.file().0), before);
    assert_eq!(used(copy.file().0), before);
}

/// The time of this is in the document.
#[test]
#[ignore = "needs 8 GiB of memory and 4 GiB on the disk"]
fn four_gib_are_the_same_after_reading_long() {
    let text = fs::read_to_string("/proc/meminfo").unwrap();
    let mut lines = text.lines();
    let available = lines.find_map(|l| l.strip_prefix("MemAvailable:")).unwrap();
    let kib: u64 = available.trim().trim_end_matches(" kB").parse().unwrap();
    assert!(kib > 16 << 20, "NOT TESTED, only {kib} KiB are available");

    let map = AddressMap::direct_boot(4 * GIB, 46).unwrap();
    assert_eq!(map.ram_ranges().len(), 2);
    let new = || GuestMemory::new(&map.ram_ranges()).unwrap();
    let ram = new();
    fill_all(&ram);
    let start = Instant::now();
    let file = written(&ram);
    println!("written in {:?}", start.elapsed());
    let copy = new();
    let start = Instant::now();
    read_ram(&copy, ID, &file, &never).unwrap();
    println!("read in {:?}", start.elapsed());
    assert_same(&ram, &copy);
}

#[test]
fn other_files_are_rejected() {
    let ram = small();
    fill(&ram, 0..MIB, 1);
    let file = written(&ram);
    let len = file.metadata().unwrap().len();
    let read = |file: &File| {
        let copy = small();
        let error = read_ram(&copy, ID, file, &never).unwrap_err();
        assert_eq!(used(copy.file().0), 0, "it began");
        error
    };
    let mut header = [0; HEADER_LEN];
    file.read_exact_at(&mut header, 0).unwrap();
    let with = |at: usize, value: u8, repair: bool| {
        let mut header = header;
        header[at] = value;
        if repair {
            let checksum = crc32(&header[..CHECKSUM_AT]);
            header[CHECKSUM_AT..].copy_from_slice(&checksum.to_le_bytes());
        }
        file.write_all_at(&header, 0).unwrap();
        read(&file)
    };
    assert!(matches!(with(0, 0, true), RamFileError::NotRamFile));
    let error = with(8, 2, false);
    assert!(matches!(error, RamFileError::Version { found: 2, .. }));
    assert!(matches!(with(1000, 1, false), RamFileError::Checksum));
    // Everything after the ID.
    for at in (32..112).chain([112, 1000, 4091]) {
        let value = header[at] ^ 1;
        assert!(matches!(with(at, value, false), RamFileError::Checksum));
        let error = with(at, value, true);
        assert!(matches!(error, RamFileError::OtherRanges), "{at}: {error}");
    }
    let error = with(16, 6, true);
    let mut other = ID;
    other.0[0] = 6;
    assert!(
        matches!(error, RamFileError::OtherState { found, expected } if (found, expected) == (other, ID))
    );
    file.write_all_at(&header, 0).unwrap();

    // Another VM.
    for ranges in [
        &[(0, 5 * MIB + 12 * KIB)][..],
        &[
            (0, 5 * MIB + 12 * KIB),
            (8 * MIB + 4 * KIB, 4 * KIB),
            (4 * GIB, 3 * MIB),
        ],
    ] {
        let error = read_ram(&memory(ranges), ID, &file, &never).unwrap_err();
        assert!(matches!(error, RamFileError::OtherRanges), "{error}");
    }

    // The wrong length, also where only a hole is missing.
    for wrong in [0, 1, 4095, 4096, 3 * MIB, len - 1, len + 1] {
        file.set_len(wrong).unwrap();
        // What was cut off may be a part of the header.
        if wrong >= 4096 {
            file.write_all_at(&header, 0).unwrap();
        }
        let error = read(&file);
        assert!(
            matches!(error, RamFileError::Length { found, expected } if (found, expected) == (wrong, len)),
            "{error}"
        );
    }
}

/// The last one is cut off between two ranges, where the end of the file looks like a hole.
#[test]
fn a_file_that_is_cut_off_while_it_is_read_is_rejected() {
    let ram = small();
    fill_all(&ram);
    for (after, len) in [(2, 4 * MIB), (3, 3 * MIB + 5), (4, 0), (8, 0)] {
        let file = written(&ram);
        let asked = Cell::new(0);
        let cut = || {
            asked.set(asked.get() + 1);
            if asked.get() == after {
                file.set_len(len).unwrap();
            }
            false
        };
        let error = read_ram(&small(), ID, &file, &cut).unwrap_err();
        assert!(
            matches!(error, RamFileError::Length { found, .. } if found == len),
            "{after}: {error}"
        );
    }
}

#[test]
fn nothing_is_left_of_an_old_file() {
    let ram = small();
    fill_all(&ram);
    let file = written(&ram);
    file.write_all_at(&[1; 5000], 20 * MIB).unwrap();
    let empty = small();
    write_ram(&empty, ID, &file, &never).unwrap();
    let copy = small();
    read_ram(&copy, ID, &file, &never).unwrap();
    assert_same(&empty, &copy);
}

#[test]
fn unusable_descriptors_are_errors() {
    let ram = small();
    fill(&ram, 0..MIB, 1);
    let path = std::env::temp_dir().join(format!("tivisor-append-{}", process::id()));
    let mut options = File::options();
    let append = options.append(true).create_new(true).open(&path).unwrap();
    let reader = File::open(&path).unwrap();
    fs::remove_file(path).unwrap();
    let error = write_ram(&ram, ID, &append, &never).unwrap_err();
    assert!(matches!(error, RamFileError::Length { .. }), "{error}");
    let error = read_ram(&small(), ID, &reader, &never).unwrap_err();
    assert!(matches!(error, RamFileError::Unfinished), "{error}");
    // Files that are only for reading or cannot grow, and pipes.
    let error = write_ram(&ram, ID, &reader, &never).unwrap_err();
    assert!(matches!(error, RamFileError::Io(_)), "{error}");
    let fixed_size = crate::memory::sealed_memfd(0).unwrap();
    let error = write_ram(&ram, ID, &fixed_size, &never).unwrap_err();
    assert!(matches!(error, RamFileError::Io(_)), "{error}");
    let (_reader, writer) = io::pipe().unwrap();
    let pipe = File::from(std::os::fd::OwnedFd::from(writer));
    let error = write_ram(&ram, ID, &pipe, &never).unwrap_err();
    assert!(matches!(error, RamFileError::Io(_)), "{error}");
}

/// A file on a disk that becomes full, or whose operations fail.
struct Failing {
    file: File,
    /// How many operations succeed before one fails. Those after it succeed again.
    left: Cell<u32>,
    /// The error of that one.
    error: i32,
    /// The operations that succeeded.
    order: RefCell<Vec<&'static str>>,
}

impl Failing {
    fn new(left: u32, error: i32) -> Self {
        Self {
            file: disk_file(),
            left: Cell::new(left),
            error,
            order: RefCell::default(),
        }
    }

    fn step(&self, what: &'static str) -> io::Result<()> {
        let left = self.left.get().checked_sub(1);
        self.left.set(left.unwrap_or(u32::MAX));
        if left.is_none() {
            return Err(io::Error::from_raw_os_error(self.error));
        }
        self.order.borrow_mut().push(what);
        Ok(())
    }
}

impl Target for Failing {
    fn len(&self) -> io::Result<u64> {
        Target::len(&self.file)
    }
    fn set_len(&self, len: u64) -> io::Result<()> {
        self.step("length")?;
        self.file.set_len(len)
    }
    fn store(&self, data: &[u8], offset: u64) -> io::Result<()> {
        // A full disk takes a part.
        let result = self.step(if offset == 0 { "header" } else { "data" });
        let len = if result.is_ok() {
            data.len()
        } else if offset == 0 {
            0
        } else {
            data.len() / 2
        };
        FileExt::write_all_at(&self.file, &data[..len], offset)?;
        result
    }
    fn sync(&self) -> io::Result<()> {
        self.step("sync")?;
        self.file.sync_all()
    }
}

/// `/dev/full` has no length, and a small file system needs rights to mount it. So the errors
/// are made here.
#[test]
fn every_failure_is_an_error_and_leaves_no_valid_file() {
    let ram = small();
    fill(&ram, 0..3 * MIB, 1);
    let complete = Failing::new(u32::MAX, 0);
    write_to(&ram, ID, &complete, &never).unwrap();
    let order = complete.order.take();
    let expected = [
        "length", "length", "data", "data", "data", "sync", "header", "sync",
    ];
    assert_eq!(order, expected);
    for error in [libc::ENOSPC, libc::EIO, libc::EDQUOT] {
        for left in 0..expected.len() {
            let target = Failing::new(left as u32, error);
            let result = write_to(&ram, ID, &target, &never).unwrap_err();
            assert!(
                matches!(&result, RamFileError::Io(e) if e.raw_os_error() == Some(error)),
                "{result}"
            );
            // Only the last operation makes no difference for the content.
            let read = read_ram(&small(), ID, &target.file, &never);
            assert_eq!(read.is_ok(), left == expected.len() - 1, "{left}");
        }
    }
}

/// The data must not collect in the memory of the host, where waiting for them takes long.
#[test]
fn the_disk_gets_the_data_in_parts() {
    let ram = memory(&[(0, 80 * MIB)]);
    fill_all(&ram);
    let target = Failing::new(u32::MAX, 0);
    write_to(&ram, ID, &target, &never).unwrap();
    let order = target.order.take();
    let parts: Vec<_> = order
        .split(|what| *what == "sync")
        .map(<[_]>::len)
        .collect();
    assert_eq!(parts, [2 + 64, 16, 1, 0]);
}

#[test]
fn copying_can_be_canceled_at_any_time() {
    let ram = small();
    fill_all(&ram);
    let file = written(&ram);
    let asked = Cell::new(0);
    let canceled_after = |count: u32| {
        asked.set(0);
        let asked = &asked;
        move || {
            asked.set(asked.get() + 1);
            asked.get() > count
        }
    };
    write_ram(&ram, ID, &disk_file(), &canceled_after(u32::MAX)).unwrap();
    let for_writing = asked.get();
    read_ram(&small(), ID, &file, &canceled_after(u32::MAX)).unwrap();
    let for_reading = asked.get();
    // At least once for each chunk.
    assert!(
        for_writing > 11 && for_reading > 10,
        "{for_writing} {for_reading}"
    );
    for count in 0..for_writing {
        let target = disk_file();
        let error = write_ram(&ram, ID, &target, &canceled_after(count)).unwrap_err();
        assert!(matches!(error, RamFileError::Canceled), "{error}");
        assert_eq!(asked.get(), count + 1);
        let error = read_ram(&small(), ID, &target, &never).unwrap_err();
        assert!(matches!(error, RamFileError::Unfinished), "{error}");
    }
    // When only the header is missing.
    let target = Failing::new(u32::MAX, 0);
    let all_data = || {
        target
            .order
            .borrow()
            .iter()
            .filter(|o| **o == "data")
            .count()
            == 11
    };
    let error = write_to(&ram, ID, &target, &all_data).unwrap_err();
    assert!(matches!(error, RamFileError::Canceled), "{error}");
    for count in 0..for_reading {
        let error = read_ram(&small(), ID, &file, &canceled_after(count)).unwrap_err();
        assert!(matches!(error, RamFileError::Canceled), "{error}");
        assert_eq!(asked.get(), count + 1);
    }
}

#[test]
fn what_is_read_is_in_the_record_of_changed_pages() {
    let ram = small();
    ram.write(4 * GIB + 8 * KIB, &[1]).unwrap();
    ram.write(4 * KIB, &[1]).unwrap();
    let file = written(&ram);
    let copy = small();
    copy.start_recording();
    read_ram(&copy, ID, &file, &never).unwrap();
    let changed = copy.take_changed_pages();
    let changed: Vec<_> = changed.iter().flat_map(|c| c.addresses()).collect();
    assert_eq!(changed, [4 * KIB, 4 * GIB + 8 * KIB]);
}

/// A guest that was not stopped gives a useless file, but nothing worse.
#[test]
fn ram_can_change_while_it_is_written() {
    let ram = small();
    let file = disk_file();
    let stop = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let mut random = random_numbers(1);
            // The limit is for a failure in the other thread.
            for _ in 0..1_000_000_000u64 {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                let page = random() % 1280 * 4 * KIB;
                ram.write(page, &[random() as u8; 8]).unwrap();
            }
        });
        for _ in 0..20 {
            write_ram(&ram, ID, &file, &never).unwrap();
            read_ram(&small(), ID, &file, &never).unwrap();
        }
        stop.store(true, Ordering::Relaxed);
    });
}

#[test]
fn only_pages_with_content_are_used() {
    let mut data = vec![0; 6 * PAGE + 10];
    assert!(used_pages(&data).is_empty());
    for at in [PAGE, 3 * PAGE - 1, 4 * PAGE + 5, 6 * PAGE + 9] {
        data[at] = 1;
    }
    let runs = [PAGE..3 * PAGE, 4 * PAGE..5 * PAGE, 6 * PAGE..data.len()];
    assert_eq!(used_pages(&data), runs);
}

#[test]
fn impossible_layouts_are_errors() {
    let range = |start, len| AddressRange::new(start, len).unwrap();
    let many = (0..33).map(|i| range(i * 8192, 4096));
    assert!(matches!(Layout::new(many), Err(RamFileError::OtherRanges)));
    let huge = [range(0, 1 << 63)];
    assert!(matches!(Layout::new(huge), Err(RamFileError::Io(_))));
}
