//! Saved states from outside: what is written can be read, and whatever is read cannot do harm
//! (S-G4). This does not need KVM.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::fs::File;
use std::io::{self, Read, Seek};
use std::os::fd::FromRawFd;

use tivisor::address_map::{AddressMap, Region, RegionKind};
use tivisor::range_map::AddressRange;
use tivisor::saved::{
    Configuration, Contents, CpuidEntry, DeviceKind, DeviceSlot, FormatError, ItemError,
    MachineVersion, SavedId, SavedState, SavedStateError, VcpuConfiguration,
};
use tivisor::topology::Topology;

/// Counts what each thread has allocated.
struct Counting;

thread_local! {
    static USED: Cell<usize> = const { Cell::new(0) };
    static PEAK: Cell<usize> = const { Cell::new(0) };
}

fn count(added: usize, removed: usize) {
    // Memory from another thread can be released here, so the count can get below 0.
    let used = USED.get().wrapping_add(added);
    if used < usize::MAX / 2 {
        PEAK.set(PEAK.get().max(used));
    }
    USED.set(used.wrapping_sub(removed));
}

// SAFETY: everything is passed on to the allocator of the system.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count(layout.size(), 0);
        // SAFETY: the caller guarantees the same.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, memory: *mut u8, layout: Layout) {
        count(0, layout.size());
        // SAFETY: the caller guarantees the same.
        unsafe { System.dealloc(memory, layout) }
    }

    unsafe fn realloc(&self, memory: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        // The old and the new memory can exist at the same time.
        count(size, layout.size());
        // SAFETY: the caller guarantees the same.
        unsafe { System.realloc(memory, layout, size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// The result of `call`, and how much memory it needed at the same time.
fn with_peak<T>(call: impl FnOnce() -> T) -> (T, usize) {
    let before = USED.get();
    PEAK.set(before);
    let result = call();
    (result, PEAK.get().wrapping_sub(before))
}

/// Reads data as from a file, and checks the limit for the memory.
fn read(data: &[u8]) -> Result<SavedState, FormatError> {
    let (result, peak) = with_peak(|| SavedState::read_from(data));
    let limit = 2 * data.len() + (1 << 20);
    assert!(peak <= limit, "{peak} bytes for {} bytes", data.len());
    result.map_err(|e| match e {
        SavedStateError::Format(e) => e,
        SavedStateError::Io(e) => panic!("{e}"),
    })
}

/// The CRC-32 as the document describes it, bit by bit.
fn checksum(data: &[u8]) -> u32 {
    let mut value = u32::MAX;
    for byte in data {
        value ^= u32::from(*byte);
        for _ in 0..8 {
            let carry = value & 1;
            value >>= 1;
            if carry == 1 {
                value ^= 0xedb8_8320;
            }
        }
    }
    !value
}

/// Makes the length in the header and the checksum correct.
fn repair(data: &mut [u8]) {
    let len = data.len();
    data[32..40].copy_from_slice(&(len as u64).to_le_bytes());
    let value = checksum(&data[..len - 4]);
    data[len - 4..].copy_from_slice(&value.to_le_bytes());
}

fn entry(function: u32) -> CpuidEntry {
    CpuidEntry {
        function,
        index: 1,
        flags: 1,
        eax: 0x1111_1111,
        ebx: 0x2222_2222,
        ecx: 0x3333_3333,
        edx: 0x4444_4444,
    }
}

fn state(vcpus: u32, leaves: u32, ram: u64) -> SavedState {
    let cpuid: Vec<_> = (0..leaves).map(entry).collect();
    let configuration = Configuration {
        topology: Topology::one_package(vcpus),
        vcpus: vec![VcpuConfiguration { cpuid }; vcpus as usize],
        addresses: AddressMap::direct_boot(ram, 46).unwrap(),
        devices: [1, 31]
            .map(|slot| DeviceSlot {
                slot,
                kind: DeviceKind::VirtioRng,
            })
            .to_vec(),
    };
    SavedState {
        id: SavedId::random().unwrap(),
        machine: MachineVersion::DirectBoot1,
        contents: Contents { configuration },
    }
}

fn small() -> Vec<u8> {
    state(2, 2, 8 << 30).to_bytes().unwrap()
}

/// A file in memory.
fn memory_file() -> File {
    // SAFETY: the name is a valid C string, and the result is checked.
    let fd = unsafe { libc::memfd_create(c"test".as_ptr(), libc::MFD_CLOEXEC) };
    assert!(fd >= 0, "{}", io::Error::last_os_error());
    // SAFETY: nothing else owns the new descriptor.
    unsafe { File::from_raw_fd(fd) }
}

#[test]
fn what_is_written_is_read() {
    let gib = 1 << 30;
    for state in [
        state(1, 1, 2 << 20),
        state(2, 3, 8 * gib),
        // RAM on both sides of the hole at 1 TiB.
        state(4, 5, 1100 * gib),
        // The largest configuration.
        state(255, 256, gib),
    ] {
        let data = state.to_bytes().unwrap();
        assert_eq!(read(&data).unwrap(), state);
        assert_eq!(SavedState::from_bytes(&data).unwrap(), state);

        let mut file = memory_file();
        state.write_to(&file).unwrap();
        file.rewind().unwrap();
        assert_eq!(SavedState::read_from(&file).unwrap(), state);
    }
}

/// This is the document as code, so that the format cannot change by accident.
#[test]
fn the_configuration_has_the_documented_bytes() {
    let state = state(2, 1, 2 << 20);
    let regions = [
        (0, 0xa_0000, 1),
        (0xa_0000, 0x6_0000, 2),
        (0x10_0000, 0x10_0000, 1),
        (0xc000_0000, 0x2000_0000, 3),
        (0xe000_0000, 0x1000_0000, 4),
        (0xfec0_0000, 0x1000, 5),
        (0xfed4_0000, 0x6000, 6),
        (0xfee0_0000, 0x10_0000, 7),
        (0xfef0_0000, 0x1000, 8),
        (0xfef0_1000, 0x3000, 9),
        (0xfd_0000_0000, 0x3_0000_0000, 10),
        (0x3000_0000_0000, 0xfff_ffff_0000, 3),
    ];

    let mut content = Vec::new();
    let u32s = |out: &mut Vec<u8>, values: &[u32]| {
        out.extend(values.iter().flat_map(|value| value.to_le_bytes()));
    };
    u32s(&mut content, &[1, 2, 1]);
    u32s(&mut content, &[2]);
    for _ in 0..2 {
        u32s(&mut content, &[1]);
        let registers = [0x1111_1111, 0x2222_2222, 0x3333_3333, 0x4444_4444];
        u32s(&mut content, &[0, 1, 1]);
        u32s(&mut content, &registers);
    }
    u32s(&mut content, &[regions.len() as u32]);
    for (start, len, kind) in regions {
        content.extend(u64::to_le_bytes(start));
        content.extend(u64::to_le_bytes(len));
        content.push(kind);
    }
    u32s(&mut content, &[2]);
    content.extend([1, 1, 0, 31, 1, 0]);

    let mut data = b"TVSTATE\0".to_vec();
    data.extend([1, 0, 0, 0, 1, 0, 1, 0]);
    let id = state.id.to_string();
    data.extend((0..16).map(|i| u8::from_str_radix(&id[2 * i..2 * i + 2], 16).unwrap()));
    data.extend([0; 8]);
    data.extend([1, 0, 1, 0]);
    u32s(&mut data, &[content.len() as u32]);
    data.extend(content);
    data.extend([0; 4]);
    repair(&mut data);
    assert_eq!(state.to_bytes().unwrap(), data);
}

#[test]
fn other_versions_are_named() {
    let changed = |at: usize, value: u16| {
        let mut data = small();
        data[at..at + 2].copy_from_slice(&value.to_le_bytes());
        repair(&mut data);
        read(&data).unwrap_err()
    };
    let error = changed(8, 2);
    assert_eq!(
        error,
        FormatError::Version {
            found: 2,
            supported: 1
        }
    );
    assert!(error.to_string().contains("version 2"), "{error}");
    let error = changed(14, 3);
    assert_eq!(
        error,
        FormatError::Machine {
            kind: 1,
            version: 3
        }
    );
    assert!(error.to_string().contains("version 3"), "{error}");
    let error = changed(42, 4);
    assert_eq!(
        error,
        FormatError::SectionVersion {
            section: "configuration",
            found: 4,
            supported: 1
        }
    );
    assert!(error.to_string().contains("version 4"), "{error}");

    // Another version can have its checksum and its length anywhere.
    let mut data = small();
    data[8] = 2;
    data[32..40].fill(0xff);
    assert!(matches!(read(&data), Err(FormatError::Version { .. })));
    data[0] = 0;
    assert_eq!(read(&data), Err(FormatError::NotSavedState));
}

#[test]
fn an_impossible_configuration_is_neither_written_nor_read() {
    let wrong = |change: &dyn Fn(&mut Configuration), item| {
        let mut state = state(2, 1, 8 << 30);
        change(&mut state.contents.configuration);
        let section = "configuration";
        let error = ItemError::Value(item);
        assert_eq!(
            state.to_bytes(),
            Err(FormatError::Section { section, error })
        );
    };
    wrong(&|c| drop(c.vcpus.pop()), "the number of vCPUs");
    wrong(
        &|c| c.topology = Topology::one_package(0),
        "the topology of the vCPUs",
    );
    wrong(
        &|c| c.addresses = AddressMap::new([]).unwrap(),
        "there is no RAM",
    );
    wrong(&|c| c.vcpus[1].cpuid.clear(), "there is no CPUID");
    let twice = "a CPUID leaf exists twice";
    wrong(&|c| c.vcpus[1].cpuid.push(entry(0)), twice);
    // The flags and the values make no difference.
    let other = CpuidEntry {
        flags: 0,
        eax: 0,
        ..entry(0)
    };
    wrong(&|c| c.vcpus[0].cpuid.insert(0, other), twice);
    // Layouts of no machine: without the IOAPIC, with two TPMs, and with too much RAM.
    let layout = "the address ranges for this type of machine";
    let region = |start, len, kind| {
        let range = AddressRange::new(start, len).unwrap();
        Region { range, kind }
    };
    let is_fixed = |kind| {
        use RegionKind::{HostReserved, IdentityMap, LocalApic, Tss};
        matches!(kind, HostReserved | IdentityMap | LocalApic | Tss)
    };
    let change = |c: &mut Configuration, change: &dyn Fn(&mut Vec<Region>)| {
        let mut regions: Vec<_> = c.addresses.regions().collect();
        regions.retain(|r| !is_fixed(r.kind));
        change(&mut regions);
        c.addresses = AddressMap::new(regions).unwrap();
    };
    wrong(
        &|c| change(c, &|r| r.retain(|r| r.kind != RegionKind::IoApic)),
        layout,
    );
    wrong(
        &|c| change(c, &|r| r.push(region(0xfed5_0000, 0x1000, RegionKind::Tpm))),
        layout,
    );
    wrong(
        &|c| change(c, &|r| r.push(region(1 << 50, 1 << 50, RegionKind::Ram))),
        layout,
    );
    let device = "the slot of a device";
    wrong(&|c| c.devices[0].slot = 0, device);
    wrong(&|c| c.devices[1].slot = 32, device);
    wrong(&|c| c.devices[1].slot = 1, device);
    wrong(&|c| c.devices.reverse(), device);

    // Where the values are in the section, which begins at 48.
    let data = state(1, 1, 2 << 20).to_bytes().unwrap();
    let regions = 48 + 12 + 4 + 4 + 28 + 4;
    let count = usize::from(data[regions - 4]);
    let devices = regions + 17 * count + 4;
    assert_eq!(data.len(), devices + 6 + 4);
    let read_with = |change: &dyn Fn(&mut Vec<u8>)| {
        let mut data = data.clone();
        change(&mut data);
        repair(&mut data);
        match read(&data).unwrap_err() {
            FormatError::Section { error, .. } => error,
            other => panic!("{other}"),
        }
    };
    let value = |item| ItemError::Value(item);
    // 256 vCPUs, and a number of them that overflows.
    assert_eq!(
        read_with(&|d| d[52..56].copy_from_slice(&256_u32.to_le_bytes())),
        value("the topology of the vCPUs")
    );
    assert_eq!(
        read_with(&|d| d[48..60].copy_from_slice(&[0, 0, 1, 0, 0, 0, 1, 0, 1, 0, 0, 0])),
        value("the topology of the vCPUs")
    );
    assert_eq!(read_with(&|d| d[52] = 2), value("the number of vCPUs"));
    let ranges = value("the address ranges");
    // Overlap, not aligned, no length, end after 2^64.
    assert_eq!(read_with(&|d| d[regions + 17] = 1), ranges);
    assert_eq!(read_with(&|d| d[regions + 8 + 1] = 0xf0), ranges);
    assert_eq!(read_with(&|d| d[regions + 8..regions + 16].fill(0)), ranges);
    assert_eq!(
        read_with(&|d| d[regions + 8..regions + 16].fill(255)),
        ranges
    );
    // The order.
    assert_eq!(
        read_with(&|d| d[regions..regions + 34].rotate_left(17)),
        ranges
    );
    // A second region of a kind that has a fixed place.
    assert_eq!(read_with(&|d| d[regions + 16] = 9), ranges);
    // Without one of the regions that every VM has. The last one is the window for BARs.
    for kind in 7..=10 {
        assert_eq!(
            read_with(&|d| {
                let starts = (0..count).map(|i| regions + 17 * i);
                let start = starts.into_iter().find(|&at| d[at + 16] == kind).unwrap();
                d.drain(start..start + 17);
                d[regions - 4] -= 1;
                let len = d.len() as u32 - 52;
                d[44..48].copy_from_slice(&len.to_le_bytes());
            }),
            ranges
        );
    }
    // RAM at the place of the IOAPIC, and at the place of the memory for the tables.
    for index in [5, 1] {
        assert_eq!(
            read_with(&|d| d[regions + 17 * index + 16] = 1),
            value(layout)
        );
    }
    assert_eq!(
        read_with(&|d| d[regions + 16] = 11),
        value("the use of an address range")
    );
    assert_eq!(read_with(&|d| d[devices + 3] = 1), value(device));
    assert_eq!(
        read_with(&|d| d[devices + 1] = 2),
        value("the kind of a device")
    );
}

/// The length in the header is only a claim.
#[test]
fn wrong_lengths_need_no_memory() {
    let data = small();
    for len in [0, 43, (64 << 20) + 1, 1 << 40, u64::MAX] {
        let mut data = data.clone();
        data[32..40].copy_from_slice(&len.to_le_bytes());
        assert_eq!(read(&data), Err(FormatError::Length(len)));
        assert_eq!(SavedState::from_bytes(&data), Err(FormatError::Length(len)));
    }
    for (len, error) in [
        (64 << 20, FormatError::Truncated),
        (data.len() as u64 + 1, FormatError::Truncated),
        (data.len() as u64 - 1, FormatError::ExtraData),
        (44, FormatError::ExtraData),
    ] {
        let mut data = data.clone();
        data[32..40].copy_from_slice(&len.to_le_bytes());
        assert_eq!(read(&data), Err(error.clone()), "{len}");
        assert_eq!(SavedState::from_bytes(&data), Err(error), "{len}");
    }
}

#[test]
fn an_error_of_the_file_is_reported() {
    struct Broken<'a>(&'a [u8]);
    impl Read for Broken<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            match self.0.read(buffer)? {
                0 => Err(io::Error::from_raw_os_error(libc::EIO)),
                len => Ok(len),
            }
        }
    }
    let data = small();
    for len in [0, 39, 40, 100, data.len()] {
        let result = SavedState::read_from(Broken(&data[..len]));
        assert!(matches!(result, Err(SavedStateError::Io(_))), "{len}");
    }
    // Only for reading.
    let null = File::open("/dev/null").unwrap();
    let error = state(1, 1, 2 << 20).write_to(&null).unwrap_err();
    assert!(matches!(error, SavedStateError::Io(_)), "{error}");
}

#[test]
fn nothing_is_left_of_an_old_file() {
    let mut file = memory_file();
    state(4, 9, 2 << 20).write_to(&file).unwrap();
    // The position is at the end now, or anywhere else.
    file.seek(io::SeekFrom::Start(7)).unwrap();
    let state = state(1, 1, 2 << 20);
    state.write_to(&file).unwrap();
    file.rewind().unwrap();
    assert_eq!(SavedState::read_from(&file).unwrap(), state);
}

/// The same random numbers in every run.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, end: usize) -> usize {
        (self.next() % end as u64) as usize
    }
}

/// Reads `total` damaged states and random data.
///
/// The checksum hides everything behind it from damaged data, so most cases have a correct one.
/// These may be valid. Then what was read must give the same data again.
fn read_damaged(total: usize) {
    let valid = small();
    let mut random = Random(0x9e37_79b9_7f4a_7c15);
    let cases = Cell::new(0);
    let mut accepted = 0;
    let mut check = |data: &[u8]| {
        cases.set(cases.get() + 1);
        if let Ok(state) = read(data) {
            accepted += 1;
            assert_eq!(state.to_bytes().unwrap(), data);
        }
    };

    // Every position once, and each time another value.
    for at in 0..valid.len() {
        let mut data = valid.clone();
        data[at] ^= 1 + random.below(255) as u8;
        assert!(SavedState::from_bytes(&data).is_err(), "{at}");
        check(&data);
        repair(&mut data);
        check(&data);
    }
    // Every length.
    for len in 0..valid.len() {
        let mut data = valid[..len].to_vec();
        assert!(SavedState::from_bytes(&data).is_err(), "{len}");
        check(&data);
        if len >= 44 {
            repair(&mut data);
            check(&data);
        }
    }
    while cases.get() < total {
        let mut data = match cases.get() % 4 {
            // One byte.
            0 => {
                let mut data = valid.clone();
                let at = random.below(valid.len());
                data[at] = random.next() as u8;
                data
            }
            // Several numbers, which often are extreme.
            1 => {
                let mut data = valid.clone();
                for _ in 0..1 + random.below(4) {
                    let at = 40 + random.below(valid.len() - 48);
                    let value = [0, 1, 0xff, 0x7fff_ffff, u32::MAX, random.next() as u32];
                    let value = value[random.below(6)].to_le_bytes();
                    data[at..at + 4].copy_from_slice(&value);
                }
                data
            }
            // A piece is missing or there twice.
            2 => {
                let at = 40 + random.below(valid.len() - 40);
                let len = random.below(valid.len() - at);
                let piece = &valid[at..at + len];
                match random.below(2) {
                    0 => [&valid[..at], &valid[at + len..]].concat(),
                    _ => [&valid[..at], piece, &valid[at..]].concat(),
                }
            }
            // Random data after a correct header, partly with a correct section header.
            _ => {
                let start = [0, 40, 48, 60][random.below(4)];
                let mut data = valid[..start].to_vec();
                for _ in 0..random.below(300) {
                    data.push(random.next() as u8 & [0xff, 1][random.below(2)]);
                }
                if start >= 48 {
                    let len = data.len().saturating_sub(48 + 4) as u32;
                    data[44..48].copy_from_slice(&len.to_le_bytes());
                }
                data
            }
        };
        if data.len() >= 44 && random.below(8) != 0 {
            repair(&mut data);
        }
        check(&data);
    }
    assert!(accepted > 0 && accepted < total / 2, "{accepted}");
}

#[test]
fn damaged_states_are_harmless() {
    read_damaged(20_000);
}

#[test]
#[ignore = "takes minutes"]
fn damaged_states_are_harmless_long() {
    read_damaged(1_000_000);
}
