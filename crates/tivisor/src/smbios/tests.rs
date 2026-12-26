//! Reads the tables only with what DSP0134 says, and not with the constants of the code.

use std::collections::BTreeSet;

use super::*;
use crate::address_map::{PAGE_SIZE, Region, RegionKind};
use crate::range_map::AddressRange;

const KIB: u64 = 1 << 10;
const GIB: u64 = 1 << 30;
const TIB: u64 = 1 << 40;

/// Type, length in version 3.0, offsets of string numbers, offsets of handles.
type Layout = (u8, u8, &'static [usize], &'static [usize]);

const LAYOUTS: [Layout; 9] = [
    (0, 0x18, &[0x04, 0x05, 0x08], &[]),
    (1, 0x1b, &[0x04, 0x05, 0x06, 0x07, 0x19, 0x1a], &[]),
    // With no contained elements.
    (3, 0x16, &[0x04, 0x06, 0x07, 0x08, 0x15], &[]),
    (
        4,
        0x30,
        &[0x04, 0x07, 0x10, 0x20, 0x21, 0x22],
        &[0x1a, 0x1c, 0x1e],
    ),
    (16, 0x17, &[], &[0x0b]),
    (
        17,
        0x28,
        &[0x10, 0x11, 0x17, 0x18, 0x19, 0x1a],
        &[0x04, 0x06],
    ),
    (19, 0x1f, &[], &[0x0c]),
    (32, 0x0b, &[], &[]),
    (127, 0x04, &[], &[]),
];

#[derive(Debug)]
struct Found {
    /// The formatted part, with the header.
    data: Vec<u8>,
    strings: Vec<String>,
}

impl Found {
    fn number<const N: usize>(&self, offset: usize) -> u64 {
        let mut bytes = [0; 8];
        bytes[..N].copy_from_slice(&self.data[offset..offset + N]);
        u64::from_le_bytes(bytes)
    }

    fn byte(&self, offset: usize) -> u8 {
        self.data[offset]
    }

    fn word(&self, offset: usize) -> u16 {
        self.number::<2>(offset) as u16
    }

    fn dword(&self, offset: usize) -> u32 {
        self.number::<4>(offset) as u32
    }

    fn qword(&self, offset: usize) -> u64 {
        self.number::<8>(offset)
    }

    /// The string of the field at `offset`. Empty if it is not specified.
    fn text(&self, offset: usize) -> &str {
        match self.byte(offset) {
            0 => "",
            number => &self.strings[usize::from(number) - 1],
        }
    }
}

/// Splits the structures and checks everything that is true for all of them.
fn read(mut rest: &[u8]) -> Vec<Found> {
    let mut all = Vec::new();
    while !rest.is_empty() {
        let len = usize::from(rest[1]);
        let (data, after) = rest.split_at(len);
        // At least one text or an empty one, and then an empty one.
        let end = 2 + after.windows(2).position(|pair| pair == [0, 0]).unwrap();
        let (texts, next) = after.split_at(end);
        let texts = texts.strip_suffix(&[0, 0]).unwrap();
        let strings: Vec<_> = if texts.is_empty() {
            Vec::new()
        } else {
            let texts = texts.split(|&b| b == 0);
            texts
                .map(|text| String::from_utf8(text.to_vec()).unwrap())
                .collect()
        };
        all.push(Found {
            data: data.to_vec(),
            strings,
        });
        rest = next;
    }

    let types: Vec<_> = all.iter().map(|s| s.byte(0)).collect();
    assert!(types.is_sorted(), "{types:?}");
    for kind in [0, 1, 3, 16, 32, 127] {
        assert_eq!(types.iter().filter(|t| **t == kind).count(), 1, "{kind}");
    }
    let handles: BTreeSet<_> = all.iter().map(|s| s.word(2)).collect();
    assert_eq!(handles.len(), all.len(), "a handle exists twice");
    assert!(handles.last().unwrap() < &0xff00);
    for structure in &all {
        let kind = structure.byte(0);
        let layout = LAYOUTS.iter().find(|layout| layout.0 == kind);
        let (_, len, strings, references) = layout.unwrap_or_else(|| panic!("type {kind}"));
        assert_eq!(structure.byte(1), *len, "type {kind}");
        // Every string is used once, and every number has its string.
        let mut numbers: Vec<_> = strings.iter().map(|&at| structure.byte(at)).collect();
        numbers.retain(|&number| number != 0);
        numbers.sort_unstable();
        let expected: Vec<_> = (1..=structure.strings.len() as u8).collect();
        assert_eq!(numbers, expected, "type {kind}");
        for &at in *references {
            let handle = structure.word(at);
            assert!(
                handles.contains(&handle) || handle >= 0xfffe,
                "type {kind}: {handle:#x}"
            );
        }
    }
    all
}

/// Checks an entry point and returns the address and the length of the structures.
fn read_entry_point(entry: &[u8]) -> (u64, usize) {
    assert_eq!(entry.len(), 0x18);
    assert_eq!(entry[..5], *b"_SM3_");
    let sum: u32 = entry.iter().map(|b| u32::from(*b)).sum();
    assert_eq!(sum % 256, 0);
    // Length, version 3.0.0, revision of the entry point, reserved.
    assert_eq!(entry[6..12], [0x18, 3, 0, 0, 1, 0]);
    let len = u32::from_le_bytes(entry[12..16].try_into().unwrap());
    let address = u64::from_le_bytes(entry[16..].try_into().unwrap());
    (address, len as usize)
}

fn identity() -> SystemIdentity {
    SystemIdentity {
        uuid: Uuid::parse("00112233-4455-6677-8899-AABBCCDDEEFF"),
        serial_number: SerialNumber::new("a serial number"),
    }
}

fn build(identity: &SystemIdentity, topology: Topology, map: &AddressMap) -> Vec<u8> {
    structures(&Hardware {
        identity,
        topology: &topology,
        processor: [0x0102_0304, 0x0506_0708],
        map,
    })
}

fn direct_boot(ram: u64) -> AddressMap {
    AddressMap::direct_boot(ram, 46).unwrap()
}

fn only(all: &[Found], kind: u8) -> Vec<&Found> {
    all.iter().filter(|s| s.byte(0) == kind).collect()
}

#[test]
fn direct_boot_has_the_entry_point_where_guests_search() {
    let map = direct_boot(5 * GIB);
    let identity = identity();
    let hardware = Hardware {
        identity: &identity,
        topology: &Topology::one_package(4),
        processor: [1, 2],
        map: &map,
    };
    let tables = tables(&hardware);
    let (address, len) = read_entry_point(&tables[..0x18]);
    assert!((0xf_0000..0x10_0000).contains(&START) && START.is_multiple_of(16));
    let start = (address - START) as usize;
    assert!(start >= 0x18);
    assert_eq!(tables.len(), start + len);
    assert_eq!(tables[start..], structures(&hardware));
    read(&tables[start..]);
}

#[test]
fn the_files_for_firmware_agree_about_the_length() {
    let map = AddressMap::uefi(5 * GIB, 46).unwrap();
    let hardware = Hardware {
        identity: &SystemIdentity::default(),
        topology: &Topology::one_package(4),
        processor: [1, 2],
        map: &map,
    };
    let [(entry_name, entry), (name, content)] = firmware_files(&hardware);
    assert_eq!(entry_name, "etc/smbios/smbios-anchor");
    assert_eq!(name, "etc/smbios/smbios-tables");
    assert_eq!(read_entry_point(&entry), (0, content.len()));
    read(&content);
}

#[test]
fn the_system_has_the_given_identity() {
    let map = direct_boot(GIB);
    let all = read(&build(&identity(), Topology::one_package(1), &map));
    let system = only(&all, 1)[0];
    assert_eq!(system.text(4), "TiVisor");
    assert_eq!(system.text(5), "TiVisor VM");
    assert_eq!(system.text(7), "a serial number");
    // The example of the specification.
    assert_eq!(
        system.data[8..24],
        [
            0x33, 0x22, 0x11, 0x00, 0x55, 0x44, 0x77, 0x66, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd,
            0xee, 0xff
        ]
    );
    // The power switch.
    assert_eq!(system.byte(0x18), 6);

    let nothing = SystemIdentity::default();
    let all = read(&build(&nothing, Topology::one_package(1), &map));
    let system = only(&all, 1)[0];
    assert_eq!((system.text(5), system.text(7)), ("TiVisor VM", ""));
    assert_eq!(system.data[8..24], [0; 16]);
}

#[test]
fn the_firmware_and_the_chassis_are_those_of_a_vm() {
    let maps = [direct_boot(GIB), AddressMap::uefi(GIB, 46).unwrap()];
    // The size of the ROM is 64 KiB * (n + 1), and bit 3 stands for UEFI.
    for (map, rom_size, features) in [(&maps[0], 0, 0b1_0000), (&maps[1], 63, 0b1_1000)] {
        let all = read(&build(&identity(), Topology::one_package(1), map));
        let firmware = only(&all, 0)[0];
        assert_eq!(firmware.text(4), "TiVisor");
        assert_eq!(firmware.text(5), "1");
        assert_eq!(firmware.word(6), 0);
        let date: Vec<_> = firmware.text(8).split('/').collect();
        assert_eq!(date, ["12", "26", "2026"]);
        assert_eq!(firmware.byte(9), rom_size);
        // PCI is supported.
        assert_eq!(firmware.qword(10), 1 << 7);
        assert_eq!(firmware.data[0x12..], [1, features, 255, 255, 255, 255]);

        let chassis = only(&all, 3)[0];
        assert_eq!(chassis.text(4), "TiVisor");
        assert_eq!(chassis.byte(5), 1);
        assert_eq!(chassis.data[9..13], [3, 3, 3, 3]);
        assert_eq!(chassis.data[13..], [0; 9]);
    }
}

#[test]
fn every_package_has_its_cores_and_threads() {
    let map = direct_boot(GIB);
    // Packages, cores, threads, and the features: 64 bits, several cores, several threads.
    for ([packages, cores, threads], features) in [
        ([1, 1, 1], 0b0_0100),
        ([1, 255, 1], 0b0_1100),
        ([2, 1, 2], 0b1_0100),
        ([3, 5, 2], 0b1_1100),
        ([255, 1, 1], 0b0_0100),
    ] {
        let topology = Topology::new(packages, cores, threads);
        let all = read(&build(&identity(), topology, &map));
        let processors = only(&all, 4);
        assert_eq!(processors.len(), packages as usize);
        for (i, p) in processors.iter().enumerate() {
            assert_eq!(p.text(4), format!("CPU {i}"));
            assert_eq!((p.byte(5), p.byte(6), p.text(7)), (3, 1, "TiVisor"));
            assert_eq!((p.dword(8), p.dword(12)), (0x0102_0304, 0x0506_0708));
            assert_eq!(p.data[0x10..0x18], [0; 8]);
            assert_eq!((p.byte(0x18), p.byte(0x19)), (0b0100_0001, 1));
            assert_eq!(p.data[0x1a..0x20], [0xff; 6]);
            let all_threads = cores * threads;
            assert_eq!(
                p.data[0x23..0x26],
                [cores as u8, cores as u8, all_threads as u8]
            );
            assert_eq!((p.word(0x26), p.word(0x28)), (features, 1));
            let counts = [p.word(0x2a), p.word(0x2c), p.word(0x2e)];
            assert_eq!(counts.map(u32::from), [cores, cores, all_threads]);
        }
    }
}

/// The size of a memory device in MiB.
fn device_mib(device: &Found) -> u64 {
    match device.word(0x0c) {
        0x7fff => {
            let size = device.dword(0x1c);
            // Smaller devices use the other field.
            assert!((0x7fff..1 << 31).contains(&size));
            size.into()
        }
        size => {
            assert!((1..0x7fff).contains(&size), "{size:#x}");
            assert_eq!(device.dword(0x1c), 0);
            size.into()
        }
    }
}

/// The first and the last byte of a range.
fn range_bytes(range: &Found) -> (u64, u64) {
    let extended = (range.qword(0x0f), range.qword(0x17));
    match (range.dword(4), range.dword(8)) {
        (0xffff_ffff, 0xffff_ffff) => extended,
        (first, last) => {
            assert!(first < last && last != 0xffff_ffff);
            assert_eq!(extended, (0, 0));
            (u64::from(first) * KIB, u64::from(last) * KIB + (KIB - 1))
        }
    }
}

#[test]
fn the_memory_is_that_of_the_layout() {
    let sizes = [
        2 * MIB,
        32 * GIB - 2 * MIB,
        32 * GIB - MIB,
        32 * GIB,
        2 * TIB - PAGE_SIZE,
        2 * TIB,
        2 * TIB + PAGE_SIZE,
        5 * TIB + 3 * MIB,
        47 * TIB,
    ];
    for ram in sizes {
        let map = direct_boot(ram);
        let all = read(&build(&identity(), Topology::one_package(1), &map));
        let array = only(&all, 16)[0];
        let array_bytes = match array.dword(7) {
            0x8000_0000 => array.qword(0x0f),
            kib => {
                assert!(kib < 0x8000_0000);
                assert_eq!(array.qword(0x0f), 0);
                u64::from(kib) * KIB
            }
        };
        assert_eq!(array_bytes, ram);
        assert_eq!(array.data[4..7], [1, 3, 3]);

        let devices = only(&all, 17);
        assert_eq!(usize::from(array.word(0x0d)), devices.len());
        let sizes: Vec<_> = devices.iter().map(|d| device_mib(d)).collect();
        assert_eq!(sizes.iter().sum::<u64>(), ram / MIB, "{ram:#x}");
        assert!(sizes.iter().all(|&mib| mib <= 2 << 20));
        assert_eq!(sizes.len() as u64, (ram / MIB).div_ceil(2 << 20));
        for (i, device) in devices.iter().enumerate() {
            assert_eq!(device.word(4), array.word(2));
            assert_eq!(device.word(6), 0xfffe);
            assert_eq!((device.word(8), device.word(10)), (64, 64));
            assert_eq!((device.byte(0x0e), device.byte(0x0f)), (1, 0));
            assert_eq!(device.text(0x10), format!("RAM {i}"));
            assert_eq!((device.byte(0x12), device.word(0x13)), (7, 2));
            assert_eq!(device.word(0x15), 0);
            assert_eq!(device.text(0x17), "TiVisor");
            assert_eq!(device.byte(0x1b), 0);
            assert_eq!(device.data[0x20..], [0; 8]);
        }

        let ranges = only(&all, 19);
        let found: Vec<_> = ranges.iter().map(|r| range_bytes(r)).collect();
        let expected = map.ram_ranges();
        let expected: Vec<_> = expected.iter().map(|r| (r.start(), r.end() - 1)).collect();
        assert_eq!(found, expected);
        for range in ranges {
            assert_eq!((range.word(0x0c), range.byte(0x0e)), (array.word(2), 1));
        }
    }
}

/// The last KiB below 4 TiB has the number that says that the address is in the other field.
#[test]
fn addresses_from_the_end_of_4_tib_are_in_bytes() {
    let kinds = |end: u64| {
        let range = AddressRange::new(TIB, end - TIB).unwrap();
        let kind = RegionKind::Ram;
        let map = AddressMap::new([Region { range, kind }]).unwrap();
        let all = read(&build(&identity(), Topology::one_package(1), &map));
        let range = only(&all, 19)[0];
        assert_eq!(range_bytes(range), (TIB, end - 1));
        range.dword(8) == 0xffff_ffff
    };
    assert!(!kinds(4 * TIB - PAGE_SIZE));
    assert!(kinds(4 * TIB));
    assert!(kinds(5 * TIB));
}

/// The largest tables that a VM can have still fit into the area for them.
#[test]
fn the_largest_tables_fit() {
    let identity = SystemIdentity {
        serial_number: SerialNumber::new(&"n".repeat(255)),
        ..identity()
    };
    let tables = tables(&Hardware {
        identity: &identity,
        topology: &Topology::new(255, 1, 1),
        processor: [1, 2],
        map: &direct_boot(47 * TIB),
    });
    assert!(tables.len() as u64 <= END - START, "{}", tables.len());
    println!("{} bytes", tables.len());
}

/// If this test fails, guests see another machine than before. The version of the machines for
/// saved VMs has to change with that.
#[test]
fn the_tables_do_not_change() {
    let map = direct_boot(5 * GIB);
    let tables = build(&identity(), Topology::one_package(4), &map);
    let expected = [
        &b"\0\x18\0\0\x01\x02\0\0\x03\0\x80\0\0\0\0\0\0\0\x01\x10\xff\xff\xff\xff"[..],
        b"TiVisor\x001\x0012/26/2026\0\0",
        b"\x01\x1b\x01\0\x01\x02\0\x03\x33\x22\x11\0\x55\x44\x77\x66",
        b"\x88\x99\xaa\xbb\xcc\xdd\xee\xff\x06\0\0",
        b"TiVisor\0TiVisor VM\0a serial number\0\0",
        b"\x03\x16\x02\0\x01\x01\0\0\0\x03\x03\x03\x03\0\0\0\0\0\0\0\0\0",
        b"TiVisor\0\0",
        b"\x04\x30\x03\0\x01\x03\x01\x02\x04\x03\x02\x01\x08\x07\x06\x05",
        b"\0\0\0\0\0\0\0\0\x41\x01\xff\xff\xff\xff\xff\xff",
        b"\0\0\0\x04\x04\x04\x0c\0\x01\0\x04\0\x04\0\x04\0",
        b"CPU 0\0TiVisor\0\0",
        b"\x10\x17\x04\0\x01\x03\x03\0\0\x50\0\xfe\xff\x01\0\0\0\0\0\0\0\0\0",
        b"\0\0",
        b"\x11\x28\x05\0\x04\0\xfe\xff\x40\0\x40\0\0\x14\x01\0\x01\0\x07\x02",
        b"\0\0\0\x02\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0",
        b"RAM 0\0TiVisor\0\0",
        b"\x13\x1f\x06\0\0\0\0\0\xff\xff\x2f\0\x04\0\x01\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0",
        b"\0\0",
        b"\x13\x1f\x07\0\0\0\x40\0\xff\xff\x5f\0\x04\0\x01\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0",
        b"\0\0",
        b"\x20\x0b\x08\0\0\0\0\0\0\0\0\0\0",
        b"\x7f\x04\x09\0\0\0",
    ];
    assert_eq!(tables, expected.concat());
}

#[test]
fn uuids_have_one_form() {
    let text = "00112233-4455-6677-8899-aabbccddeeff";
    let uuid = Uuid::parse(text).unwrap();
    assert_eq!(uuid.to_string(), text);
    assert_eq!(Uuid::parse(&text.to_uppercase()), Some(uuid));
    for wrong in [
        "",
        "00112233445566778899aabbccddeeff",
        "{00112233-4455-6677-8899-aabbccddeeff}",
        "00112233-4455-6677-8899-aabbccddeef",
        "00112233-4455-6677-8899-aabbccddeeff0",
        "001122334-455-6677-8899-aabbccddeeff",
        "00112233-4455-6677-8899-aabbccddeefg",
        "+0112233-4455-6677-8899-aabbccddeeff",
        "00112233-4455-6677-8899-aabbccddeeff-",
        "00112233-4455-6677-8899-aabbccddee\u{e9}",
        "00000000-0000-0000-0000-000000000000",
        "ffffffff-ffff-ffff-ffff-FFFFFFFFFFFF",
    ] {
        assert_eq!(Uuid::parse(wrong), None, "{wrong:?}");
    }
    assert!(Uuid::parse("00000000-0000-0000-0000-000000000001").is_some());
}

#[test]
fn serial_numbers_are_printable() {
    let longest = "~".repeat(255);
    for text in ["1", "a b", "ds=nocloud;s=http://192.0.2.1/", &longest] {
        assert!(SerialNumber::new(text).is_some(), "{text:?}");
    }
    let too_long = "~".repeat(256);
    for text in ["", " ", " a", "a ", "a\0b", "a\n", "\u{7f}", "é", &too_long] {
        assert!(SerialNumber::new(text).is_none(), "{text:?}");
    }
}
