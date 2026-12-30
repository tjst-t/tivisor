use std::cell::{Cell, RefCell};
use std::fs;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::process;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Instant;

use super::*;
use crate::address_map::AddressMap;
use crate::device_state::random_numbers;
use crate::host_files::HostFiles;
use crate::memory::{HugePageSize, RamAllocation, pages_for_tests, shmem_thp_is_allowed};
use crate::virtio::tests::OnDrop;

const KIB: u64 = 1 << 10;
const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;
const ID: SavedId = SavedId([5; 16]);

/// Nobody wants to know how far it is.
fn ignore(_: u64) {}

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

fn prepare(ram: &GuestMemory, allocation: RamAllocation) -> Result<RamStatus, VmError> {
    let ranges: Vec<_> = ram.file().1.iter().map(|&(guest, _)| guest).collect();
    ram.prepare(
        &CheckedAllocation::new(&HostFiles::open(), allocation, &ranges)?,
        &never,
    )
}

/// Copies a file to new RAM that is allocated in this way.
fn read_with(
    ram: GuestMemory,
    allocation: RamAllocation,
    source: &impl Source,
    canceled: &dyn Fn() -> bool,
) -> Result<(GuestMemory, RamStatus), RamFileError> {
    let ranges: Vec<_> = ram.file().1.iter().map(|&(guest, _)| guest).collect();
    let files = HostFiles::open();
    let allocation = CheckedAllocation::new(&files, allocation, &ranges).unwrap();
    read_from(ram, &allocation, ID, source, canceled)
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
    let mut data = vec![0; CHUNK.min((part.end - part.start) as usize)];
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
    write_ram(ram, ID, &file, &never, &ignore).unwrap();
    file
}

/// Copies a file to new RAM.
fn read_to_new(
    ram: GuestMemory,
    source: &impl Source,
    canceled: &dyn Fn() -> bool,
) -> Result<GuestMemory, RamFileError> {
    read_with(ram, RamAllocation::OnDemand, source, canceled).map(|(ram, _)| ram)
}

#[test]
fn all_pages_are_the_same_after_reading() {
    let ram = small();
    fill_all(&ram);
    let copy = read_to_new(small(), &written(&ram), &never).unwrap();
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

    let copy = read_to_new(small(), &file, &never).unwrap();
    assert_same(&ram, &copy);
    // The holes were not written. With 2 MiB pages, each page allocates more.
    if !shmem_thp_is_allowed() {
        assert_eq!(used(copy.file().0), pages.len() as u64 * 4 * KIB);
    }
}

/// Saves a VM with 4 GiB that has used `size` bytes.
fn unused_ram_stays_unused(size: u64) {
    let map = AddressMap::direct_boot(4 * GIB, 46).unwrap();
    let new = || GuestMemory::new(&map.ram_ranges()).unwrap();
    let ram = new();
    let prepared = prepare(&ram, RamAllocation::OnDemand);
    prepared.unwrap();
    let half = size / 2;
    fill(&ram, 16 * MIB..16 * MIB + half, 1);
    fill(&ram, 4 * GIB..4 * GIB + half, 2);
    let before = used(ram.file().0);
    let file = written(&ram);
    assert_eq!(used(ram.file().0), before);
    let on_disk = used(&file);
    assert!((size..size + 44 * MIB).contains(&on_disk), "{on_disk}");
    let copy = read_to_new(new(), &file, &never).unwrap();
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
    let ram = small();
    let prepared = prepare(&ram, RamAllocation::Prepared);
    prepared.unwrap();
    fill(&ram, 3 * MIB..4 * MIB, 1);
    let before = used(ram.file().0);
    let file = written(&ram);
    // Pages with only zeros are not saved, although all are allocated.
    assert!(used(&file) < 2 * MIB, "{}", used(&file));
    let allocation = RamAllocation::Prepared;
    let read = read_with(small(), allocation, &file, &never);
    let (copy, status) = read.unwrap();
    assert_eq!(status.allocation, allocation);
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
    let start = Instant::now();
    let copy = read_to_new(new(), &file, &never).unwrap();
    println!("read in {:?}", start.elapsed());
    assert_same(&ram, &copy);
}

#[test]
fn other_files_are_rejected() {
    let ram = small();
    fill(&ram, 0..MIB, 1);
    let file = written(&ram);
    let len = file.metadata().unwrap().len();
    // Preparing the RAM would ask first whether it is canceled. A damaged file must not be a
    // reason to allocate all of the RAM.
    let read = |file: &File| {
        let began = || panic!("it began");
        read_with(small(), RamAllocation::Prepared, file, &began).unwrap_err()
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
        let error = read_to_new(memory(ranges), &file, &never).unwrap_err();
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
        let error = read_to_new(small(), &file, &cut).unwrap_err();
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
    write_ram(&empty, ID, &file, &never, &ignore).unwrap();
    let copy = read_to_new(small(), &file, &never).unwrap();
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
    let error = write_ram(&ram, ID, &append, &never, &ignore).unwrap_err();
    assert!(matches!(error, RamFileError::Length { .. }), "{error}");
    let error = read_to_new(small(), &reader, &never).unwrap_err();
    assert!(!matches!(error, RamFileError::Io(_)), "{error}");
    // Without data, the header is at the wrong place.
    let error = write_ram(&small(), ID, &append, &never, &ignore).unwrap_err();
    assert!(matches!(error, RamFileError::Length { .. }), "{error}");
    let error = read_to_new(small(), &reader, &never).unwrap_err();
    assert!(matches!(error, RamFileError::Unfinished), "{error}");
    // Files that are only for reading or cannot grow, and pipes.
    let error = write_ram(&ram, ID, &reader, &never, &ignore).unwrap_err();
    assert!(matches!(error, RamFileError::Io(_)), "{error}");
    let fixed_size = crate::memory::sealed_memfd(0).unwrap();
    let error = write_ram(&ram, ID, &fixed_size, &never, &ignore).unwrap_err();
    assert!(matches!(error, RamFileError::Io(_)), "{error}");
    let (_reader, writer) = io::pipe().unwrap();
    let pipe = File::from(std::os::fd::OwnedFd::from(writer));
    let error = write_ram(&ram, ID, &pipe, &never, &ignore).unwrap_err();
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
    write_to(&ram, ID, &complete, &never, &ignore).unwrap();
    let order = complete.order.take();
    let expected = [
        "length", "length", "data", "data", "data", "sync", "header", "sync",
    ];
    assert_eq!(order, expected);
    for error in [libc::ENOSPC, libc::EIO, libc::EDQUOT] {
        for left in 0..expected.len() {
            let target = Failing::new(left as u32, error);
            let result = write_to(&ram, ID, &target, &never, &ignore).unwrap_err();
            assert!(
                matches!(&result, RamFileError::Io(e) if e.raw_os_error() == Some(error)),
                "{result}"
            );
            // Only the last operation makes no difference for the content.
            let read = read_to_new(small(), &target.file, &never);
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
    write_to(&ram, ID, &target, &never, &ignore).unwrap();
    let order = target.order.take();
    let parts: Vec<_> = order
        .split(|what| *what == "sync")
        .map(<[_]>::len)
        .collect();
    assert_eq!(parts, [2 + 64, 16, 1, 0]);
}

/// Also with RAM that the guest has never used, at the end or between the rest.
#[test]
fn the_progress_grows_until_all_of_the_ram() {
    let is_right = |ram: &GuestMemory, steps: usize| {
        let all: u64 = ram.file().1.iter().map(|(guest, _)| guest.len()).sum();
        let told = RefCell::new(Vec::new());
        let target = Failing::new(u32::MAX, 0);
        let tell = |done| {
            // The data are already in the file, so this does not promise too much.
            told.borrow_mut().push((done, target.order.borrow().len()));
        };
        write_to(ram, ID, &target, &never, &tell).unwrap();
        let told = told.into_inner();
        assert!(told.is_sorted() && told.len() >= steps, "{told:?}");
        assert_eq!(told.last().unwrap().0, all);
        told
    };
    let ram = memory(&[(0, 3 * MIB), (16 * MIB, 2 * MIB)]);
    is_right(&ram, 2);
    fill_all(&ram);
    let told = is_right(&ram, 5);
    for part in 1..=5 {
        assert!(told.contains(&(part * MIB, 2 + part as usize)), "{told:?}");
    }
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
    write_ram(&ram, ID, &disk_file(), &canceled_after(u32::MAX), &ignore).unwrap();
    let for_writing = asked.get();
    read_to_new(small(), &file, &canceled_after(u32::MAX)).unwrap();
    let for_reading = asked.get();
    // At least once for each chunk.
    assert!(
        for_writing > 11 && for_reading > 10,
        "{for_writing} {for_reading}"
    );
    for count in 0..for_writing {
        let target = disk_file();
        let error = write_ram(&ram, ID, &target, &canceled_after(count), &ignore).unwrap_err();
        assert!(matches!(error, RamFileError::Canceled), "{error}");
        assert_eq!(asked.get(), count + 1);
        let error = read_to_new(small(), &target, &never).unwrap_err();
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
    let error = write_to(&ram, ID, &target, &all_data, &ignore).unwrap_err();
    assert!(matches!(error, RamFileError::Canceled), "{error}");
    for count in 0..for_reading {
        let error = read_to_new(small(), &file, &canceled_after(count)).unwrap_err();
        assert!(matches!(error, RamFileError::Canceled), "{error}");
        assert_eq!(asked.get(), count + 1);
    }
}

/// The user sees no difference between the steps.
#[test]
fn preparing_the_ram_can_be_canceled_like_the_rest() {
    let file = written(&small());
    let allocation = RamAllocation::Prepared;
    // There is one question for each of the three ranges while the RAM is prepared.
    for count in 0..3 {
        let asked = Cell::new(0);
        let canceled = || asked.replace(asked.get() + 1) == count;
        let error = read_with(small(), allocation, &file, &canceled).unwrap_err();
        assert!(matches!(error, RamFileError::Canceled), "{count}: {error}");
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
    let copy = read_to_new(copy, &file, &never).unwrap();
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
        let _end = OnDrop(|| stop.store(true, Ordering::Relaxed));
        scope.spawn(|| {
            let mut random = random_numbers(1);
            while !stop.load(Ordering::Relaxed) {
                let page = random() % 1280 * 4 * KIB;
                ram.write(page, &[random() as u8; 8]).unwrap();
            }
        });
        for _ in 0..20 {
            write_ram(&ram, ID, &file, &never, &ignore).unwrap();
            read_to_new(small(), &file, &never).unwrap();
        }
    });
}

#[test]
fn small_gaps_are_written_with_the_pages_around_them() {
    // The document has this number.
    const GAP: usize = 8;
    let mut data = vec![0; (2 * GAP + 9) * PAGE + 10];
    assert!(used_pages(&data).is_empty());
    let last = 2 * GAP + 9;
    // The gap after page 3 is as long as possible, and the next one is longer.
    for page in [1, 2, 3, GAP + 4, 2 * GAP + 6, last] {
        data[page * PAGE + 5] = 1;
    }
    let runs = [PAGE..(GAP + 5) * PAGE, (2 * GAP + 6) * PAGE..data.len()];
    assert_eq!(used_pages(&data), runs);
}

/// RAM in which the guest has used one of so many pages.
fn one_page_of(pages: u64, size: u64) -> GuestMemory {
    let ram = memory(&[(0, size)]);
    for page in (0..size).step_by((pages * 4 * KIB) as usize) {
        fill(&ram, page..page + 4 * KIB, page + 1);
    }
    ram
}

/// How many writes there are between two times of waiting for the disk.
fn writes_at_once(target: &Failing) -> Vec<usize> {
    let order = target.order.take();
    let parts = order.split(|what| *what == "sync");
    parts
        .map(|part| part.iter().filter(|what| **what == "data").count())
        .collect()
}

/// The guest decides which pages it uses, but not how long saving takes.
#[test]
fn scattered_pages_need_few_writes() {
    let ram = one_page_of(2, 8 * MIB);
    let before = used(ram.file().0);
    let target = Failing::new(u32::MAX, 0);
    write_to(&ram, ID, &target, &never, &ignore).unwrap();
    assert_eq!(writes_at_once(&target), [8, 0, 0]);
    // The gaps were read, but that allocates nothing.
    assert_eq!(used(ram.file().0), before);
    let copy = read_to_new(memory(&[(0, 8 * MIB)]), &target.file, &never).unwrap();
    assert_same(&ram, &copy);

    // Gaps of 9 pages are too long. All numbers are written out, because they must not follow
    // a change of the constants: the document has the same.
    let ram = one_page_of(10, 96 * MIB);
    write_to(&ram, ID, &target, &never, &ignore).unwrap();
    let writes = writes_at_once(&target);
    // One page in every 40 KiB.
    assert_eq!(writes.iter().sum::<usize>(), 2458, "{writes:?}");
    // Twice after 1,024 writes and up to 26 more in the same MiB. Then before and after the
    // header.
    let [first, second, _, 0, 0] = writes[..] else {
        panic!("{writes:?}");
    };
    for count in [first, second] {
        assert!((1024..1024 + 26).contains(&count), "{writes:?}");
    }
}

#[test]
fn only_new_ram_is_accepted() {
    let ram = small();
    fill(&ram, 0..MIB, 1);
    let file = written(&ram);
    let refused = |ram| {
        let error = read_to_new(ram, &file, &never).unwrap_err();
        assert!(matches!(error, RamFileError::UsedRam), "{error}");
    };
    // A page that the file does not have, a page with only zeros, and the pages of `prepare`.
    let used = small();
    used.write(4 * GIB + 3 * MIB, &[1]).unwrap();
    refused(used);
    let used = small();
    used.write(4 * GIB, &[0]).unwrap();
    refused(used);
    // A page that somebody has only read.
    let used = small();
    used.read(4 * GIB, &mut [0]).unwrap();
    refused(used);
    for allocation in [RamAllocation::OnDemand, RamAllocation::Prepared] {
        let used = small();
        prepare(&used, allocation).unwrap();
        refused(used);
    }
    // What `read_ram` returns has the content.
    refused(read_to_new(small(), &file, &never).unwrap());
}

/// The kernel says that a file in such pages is data everywhere, also where nobody has used it.
#[test]
fn ram_in_reserved_pages_is_saved_and_read() {
    let Some(_pages) = pages_for_tests() else {
        return;
    };
    let files = HostFiles::open();
    for page in [HugePageSize::TwoMib, HugePageSize::OneGib] {
        let len = 2 * page.bytes();
        let ranges = [AddressRange::new(0, len).unwrap()];
        let allocation = RamAllocation::Reserved(page);
        let checked = CheckedAllocation::new(&files, allocation, &ranges).unwrap();
        let new = || checked.create(&ranges).unwrap();
        let usual = memory(&[(0, len)]);
        fill(&usual, MIB..MIB + 20 * KIB, 1);
        fill(&usual, len - 8 * KIB..len - 4 * KIB, 2);
        let file = written(&usual);
        let (ram, status) = read_with(new(), allocation, &file, &never).unwrap();
        assert!(status.check_passed());
        assert_same(&ram, &usual);
        // The pages without content need no space.
        let again = written(&ram);
        assert_eq!(used(&again), used(&file));
        drop(ram);
        assert_same(
            &read_to_new(memory(&[(0, len)]), &again, &never).unwrap(),
            &usual,
        );
        // One access to one page is enough to refuse it.
        let accesses: [fn(&GuestMemory, u64); 3] = [
            |ram, at| ram.write(at, &[1]).unwrap(),
            |ram, at| ram.write(at, &[0]).unwrap(),
            |ram, at| ram.read(at, &mut [0]).unwrap(),
        ];
        for access in accesses {
            for at in [0, len - 1] {
                let ram = new();
                access(&ram, at);
                let error = read_with(ram, allocation, &file, &never).unwrap_err();
                assert!(matches!(error, RamFileError::UsedRam), "{error}");
            }
        }
    }
}

/// A file whose system calls have unusual results.
struct Unusual {
    file: File,
    /// The most that one call reads.
    most: usize,
    /// This many calls fail first, always with the same error.
    failures: Cell<u32>,
    error: i32,
    /// Where data are said to begin after the start of the page.
    late: u64,
    /// Whether data are a hole as soon as they were found.
    vanishing: bool,
    /// The offsets of all calls.
    offsets: RefCell<Vec<u64>>,
}

impl Unusual {
    fn new(file: File) -> Self {
        Self {
            file,
            most: usize::MAX,
            failures: Cell::new(0),
            error: 0,
            late: 0,
            vanishing: false,
            offsets: RefCell::default(),
        }
    }
}

impl Source for Unusual {
    fn len(&self) -> io::Result<u64> {
        Source::len(&self.file)
    }
    fn load(&self, data: &mut [u8], offset: u64) -> io::Result<()> {
        self.file.load(data, offset)
    }
    fn seek(&self, from: u64, content: Content) -> io::Result<Option<u64>> {
        let found = self.file.seek(from, content)?;
        Ok(match content {
            Content::Data => found.map(|at| at + self.late),
            Content::Hole if self.vanishing => Some(from),
            Content::Hole => found,
        })
    }
    unsafe fn load_to(&self, targets: &[libc::iovec], offset: u64) -> io::Result<u64> {
        if let Some(left) = self.failures.get().checked_sub(1) {
            self.failures.set(left);
            return Err(io::Error::from_raw_os_error(self.error));
        }
        self.offsets.borrow_mut().push(offset);
        let mut first = targets[0];
        first.iov_len = first.iov_len.min(self.most);
        // SAFETY: this is a part of `targets`, for which the caller guarantees the same.
        unsafe { self.file.load_to(&[first], offset) }
    }
}

#[test]
fn unusual_results_of_the_file_system_do_no_harm() {
    let ram = small();
    // Data that begin after a hole.
    fill(&ram, MIB..2 * MIB + 8 * KIB, 1);
    fill(&ram, 4 * GIB + MIB..4 * GIB + 2 * MIB, 2);
    let read = |source: &Unusual| read_to_new(small(), source, &never);

    // Each call reads less than there is.
    let source = Unusual {
        most: 10_000,
        ..Unusual::new(written(&ram))
    };
    assert_same(&ram, &read(&source).unwrap());
    assert!(source.offsets.take().len() > 200);

    // A signal arrives before anything is read.
    let source = Unusual {
        failures: Cell::new(3),
        error: libc::EINTR,
        ..Unusual::new(written(&ram))
    };
    assert_same(&ram, &read(&source).unwrap());

    // Holes that end inside of a page. Reading still begins at the page.
    let source = Unusual {
        late: 512,
        ..Unusual::new(written(&ram))
    };
    assert_same(&ram, &read(&source).unwrap());
    let offsets = source.offsets.take();
    assert!(!offsets.is_empty());
    assert!(offsets.iter().all(|o| o % PAGE as u64 == 0), "{offsets:?}");

    // Somebody makes a hole where data were just found. Reading goes on after that, page by
    // page, and does not look at the same place forever.
    let source = Unusual {
        vanishing: true,
        ..Unusual::new(written(&ram))
    };
    let asked = Cell::new(0);
    let limited = || {
        asked.set(asked.get() + 1);
        // There are 514 pages with data, or a few more if the file system has larger holes. It
        // asks twice for each, and once for each range.
        assert!(asked.get() < 2000, "there is no progress");
        false
    };
    let copy = read_to_new(small(), &source, &limited).unwrap();
    assert_same(&ram, &copy);
    assert!(source.offsets.take().len() >= 514);

    // The host has no memory for the page, or the disk is broken.
    for (code, kind) in [
        (libc::EFAULT, io::ErrorKind::OutOfMemory),
        (libc::EIO, io::Error::from_raw_os_error(libc::EIO).kind()),
    ] {
        let source = Unusual {
            failures: Cell::new(1),
            error: code,
            ..Unusual::new(written(&ram))
        };
        let error = read(&source).unwrap_err();
        assert!(
            matches!(&error, RamFileError::Io(e) if e.kind() == kind),
            "{error}"
        );
    }
}

/// Everything else about waiting for the disk is tested with replaced files.
#[test]
fn files_really_wait_for_the_disk() {
    // The kernel refuses this for a pipe, so an error shows that it was asked.
    let (_reader, writer) = io::pipe().unwrap();
    let pipe = File::from(std::os::fd::OwnedFd::from(writer));
    let error = Target::sync(&pipe).unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::EINVAL));
    Target::sync(&disk_file()).unwrap();
}

#[test]
fn impossible_layouts_are_errors() {
    let range = |start, len| AddressRange::new(start, len).unwrap();
    let many = |count| Layout::new((0..count).map(|i| range(i * 8192, 4096)));
    assert_eq!(many(32).unwrap().parts.len(), 32);
    assert!(matches!(many(33), Err(RamFileError::OtherRanges)));
    let huge = [range(0, 1 << 63)];
    assert!(matches!(Layout::new(huge), Err(RamFileError::Io(_))));
}

/// Measures how long the disk needs.
struct Timed {
    file: File,
    syncs: RefCell<Vec<std::time::Duration>>,
    writes: Cell<u32>,
}

impl Target for Timed {
    fn len(&self) -> io::Result<u64> {
        Target::len(&self.file)
    }
    fn set_len(&self, len: u64) -> io::Result<()> {
        self.file.set_len(len)
    }
    fn store(&self, data: &[u8], offset: u64) -> io::Result<()> {
        self.writes.set(self.writes.get() + 1);
        self.file.store(data, offset)
    }
    fn sync(&self) -> io::Result<()> {
        let start = Instant::now();
        self.file.sync()?;
        self.syncs.borrow_mut().push(start.elapsed());
        Ok(())
    }
}

/// The results are in the document. The disk is also used by others, so this checks no time.
#[test]
#[ignore = "writes 5 GiB to the disk"]
fn time_for_ram_that_is_used_in_different_ways_long() {
    const SIZE: u64 = 512 * MIB;
    let above_gap = MAX_GAP as u64 / (4 * KIB) + 2;
    for round in 1..=3 {
        for pages in [1, 2, above_gap] {
            let ram = one_page_of(pages, SIZE);
            let target = Timed {
                file: disk_file(),
                syncs: RefCell::default(),
                writes: Cell::new(0),
            };
            let start = Instant::now();
            write_to(&ram, ID, &target, &never, &ignore).unwrap();
            let time = start.elapsed();
            let syncs = target.syncs.take();
            println!(
                "{round}: one page of {pages}: {time:.2?}, {} writes, {} syncs, longest {:.3?}, {} MiB",
                target.writes.get(),
                syncs.len(),
                syncs.iter().max().unwrap(),
                used(&target.file) / MIB,
            );
        }
    }
}
