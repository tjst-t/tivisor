//! Runs the commands for firmware, and compares both ways to give the tables to a guest.

use std::collections::BTreeMap;

use super::*;
use crate::fw_cfg::{Items, MAX_ITEM};
use crate::saved::MAX_VCPUS;

const GIB: u64 = 1 << 30;

fn uefi(ram_size: u64) -> AddressMap {
    AddressMap::uefi(ram_size, 46).unwrap()
}

fn text(field: &[u8]) -> &str {
    let end = field.iter().position(|&b| b == 0).expect("no zero");
    assert!(field[end..].iter().all(|&b| b == 0));
    std::str::from_utf8(&field[..end]).unwrap()
}

/// What firmware has after it has run all commands.
struct Loaded {
    /// The address of the file with the tables.
    start: u64,
    content: Vec<u8>,
    /// The addresses to which the changed fields point.
    targets: Vec<u64>,
    /// The tables with these fields, and the offsets and widths of the fields in them.
    fields: Vec<([u8; 4], usize, usize)>,
}

impl Loaded {
    /// Runs the commands in `files` as firmware does. The first free address is `free`.
    fn new(files: &[(&str, Vec<u8>)], free: u64) -> Self {
        let mut files: BTreeMap<&str, Vec<u8>> = files.iter().cloned().collect();
        let commands = files.remove("etc/table-loader").unwrap();
        assert_eq!(commands.len() % 128, 0);
        let mut addresses = BTreeMap::new();
        let mut targets = Vec::new();
        let mut places = Vec::new();
        let mut fields = Vec::new();
        for command in commands.chunks(128) {
            let field = |offset: usize| number(&command[offset..offset + 4]) as usize;
            let name = text(&command[4..60]);
            match field(0) {
                1 => {
                    let alignment = field(60) as u64;
                    assert!(alignment.is_power_of_two());
                    assert_eq!(command[64], 1);
                    let address = free.next_multiple_of(alignment);
                    assert_eq!(addresses.insert(name, address), None, "loaded twice");
                }
                2 => {
                    let target = text(&command[60..116]);
                    let (offset, width) = (field(116), usize::from(command[120]));
                    let place = &mut files.get_mut(name).unwrap()[offset..offset + width];
                    let old = number(place);
                    assert!(addresses.contains_key(name));
                    let address = addresses[target] + old;
                    place.copy_from_slice(&address.to_le_bytes()[..width]);
                    assert_eq!(number(place), address, "does not fit");
                    assert!((old as usize) < files[target].len());
                    targets.push(address);
                    places.push((offset, width));
                }
                3 => {
                    let (offset, start, len) = (field(60), field(64), field(68));
                    assert!(addresses.contains_key(name));
                    let file = files.get_mut(name).unwrap();
                    // Exactly one table, whose length is in its header.
                    assert_eq!(offset, start + 9);
                    assert_eq!(number(&file[start + 4..start + 8]) as usize, len);
                    assert_eq!(file[offset], 0);
                    // Addresses change the sum, so they come first.
                    let table = start..start + len;
                    let signature = file[start..start + 4].try_into().unwrap();
                    let inside = places.extract_if(.., |(offset, _)| table.contains(offset));
                    fields.extend(inside.map(|(offset, width)| (signature, offset - start, width)));
                    file[offset] = sum(&file[start..start + len]).wrapping_neg();
                }
                other => panic!("unknown command {other}"),
            }
        }
        assert!(places.is_empty(), "a checksum is missing");
        assert_eq!(files.len(), 1, "only the tables need a place");
        let (name, content) = files.pop_first().unwrap();
        Self {
            start: addresses[name],
            content,
            targets,
            fields,
        }
    }

    /// The table at this address, whose length and checksum must be right.
    fn table(&self, address: u64) -> &[u8] {
        let table = &self.content[(address - self.start) as usize..];
        let table = &table[..number(&table[4..8]) as usize];
        // Only the FACS has no checksum.
        assert!(table[..4] == *b"FACS" || sum(table) == 0);
        table
    }
}

/// Follows all addresses, as firmware does to find the tables.
#[test]
fn the_commands_make_correct_tables() {
    for vcpus in [1, 8, 9, 254, 255] {
        let ids: Vec<_> = (0..vcpus).collect();
        let map = uefi(3 * GIB);
        let files = firmware_files(&ids, &map, &[]);
        for free in [0x10_0000, 0x7f12_3000, 0xbfff_0001] {
            let loaded = Loaded::new(&files, free);
            assert_eq!(loaded.start % 64, 0);
            let (fadt, xsdt) = (*b"FACP", *b"XSDT");
            let fields = [
                (fadt, 36, 4),
                (fadt, 40, 4),
                (fadt, 140, 8),
                (xsdt, 36, 8),
                (xsdt, 44, 8),
                (xsdt, 52, 8),
            ];
            assert_eq!(loaded.fields, fields);
            let mut signatures = BTreeMap::new();
            for &target in &loaded.targets {
                let signature: [u8; 4] = loaded.table(target)[..4].try_into().unwrap();
                let first = *signatures.entry(signature).or_insert(target);
                assert_eq!(first, target, "two tables have the same name");
            }
            let names: Vec<_> = signatures.keys().collect();
            assert_eq!(names, [b"APIC", b"DSDT", b"FACP", b"FACS", b"MCFG"]);

            let fadt = loaded.table(signatures[b"FACP"]);
            assert_eq!(number(&fadt[36..40]), signatures[b"FACS"]);
            assert_eq!(signatures[b"FACS"] % 64, 0);
            assert_eq!(number(&fadt[40..44]), signatures[b"DSDT"]);
            assert_eq!(number(&fadt[140..148]), signatures[b"DSDT"]);
            assert_eq!(loaded.table(signatures[b"APIC"]), madt(&ids));
            assert_eq!(loaded.table(signatures[b"MCFG"]), mcfg());
            assert_eq!(loaded.table(signatures[b"DSDT"]), dsdt(&map, &[]));
        }
    }
}

/// So a guest finds the same tables, whoever puts them into RAM. This includes the XSDT, to
/// which no address points, and everything between the tables.
#[test]
fn both_ways_give_the_same_tables() {
    let ids: Vec<_> = (0..9).collect();
    let direct = tables(&ids, &map(), &[]);
    let loaded = Loaded::new(&firmware_files(&ids, &map(), &[]), START + RSDP_LEN as u64);
    let offset = (loaded.start - START) as usize;
    assert_eq!(direct[offset..], loaded.content);
    let xsdt = number(&direct[24..32]);
    assert_eq!(loaded.table(xsdt)[..4], *b"XSDT");
    assert!(direct[RSDP_LEN..offset].iter().all(|&b| b == 0));
}

/// The windows for BARs in the DSDT.
#[test]
fn the_root_has_the_windows_of_the_firmware() {
    // The number of bytes per value, the start and the length.
    let memory = |width: usize, start: u64, len: u64| {
        let tag = if width == 4 { 0x87 } else { 0x8a };
        let mut resource = vec![tag, 3 + 5 * width as u8, 0, 0, 0x0c, 1];
        for value in [0, start, start + len - 1, 0, len] {
            resource.extend(&value.to_le_bytes()[..width]);
        }
        resource
    };
    let ports = b"\x88\x0d\0\x01\x0c\x03\0\0\0\x10\xff\xff\0\0\0\xf0";
    // With 40 bits, the window is below the addresses that AMD hosts reserve.
    for (ram_size, bits, low, (high, high_len)) in [
        (GIB / 4, 46, 2 * GIB, (0x3000_0000_0000, 0xfff_ffff_0000)),
        (2 * GIB, 40, 2 * GIB, (0x80_0000_0000, 0x40_0000_0000)),
        (
            2 * GIB + 4096,
            46,
            3 * GIB,
            (0x3000_0000_0000, 0xfff_ffff_0000),
        ),
        (3 * GIB, 36, 3 * GIB, (0x8_0000_0000, 0x7_ffff_0000)),
    ] {
        let map = AddressMap::uefi(ram_size, bits).unwrap();
        let files = firmware_files(&[0], &map, &[]);
        let expected = [
            &ports[..],
            &memory(4, low, 0xe000_0000 - low),
            &memory(8, high, high_len),
            // Nothing else is passed on.
            b"\x79\0",
        ];
        let expected = expected.concat();
        let found = files[0].1.windows(expected.len());
        let count = found.filter(|part| *part == expected).count();
        assert_eq!(count, 1, "RAM: {ram_size:#x}, {bits} bits");
    }
}

/// The largest VM. The long entries for vCPUs need more room than the short ones.
#[test]
fn the_files_fit_into_the_configuration_device() {
    let ids: Vec<_> = (0x1_0000..).take(MAX_VCPUS).collect();
    let files = firmware_files(&ids, &uefi(3 * GIB), &[]);
    let names = files.each_ref().map(|(name, _)| *name);
    assert_eq!(names, ["etc/acpi/tables", "etc/table-loader"]);
    let mut items = Items::new();
    for (name, content) in &files {
        assert!(content.len() <= MAX_ITEM);
        items.add_file(name, content);
    }
}

/// Existing VMs must keep their tables (S-A1, S-G5). If this fails, the change needs a new
/// version of the machine.
#[test]
fn the_tables_do_not_change() {
    // FNV-1a.
    fn digest(data: &[u8]) -> u64 {
        data.iter().fold(0xcbf2_9ce4_8422_2325, |hash, &byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3)
        })
    }
    let mut wrong = Vec::new();
    for (vcpus, ram_size, bits, expected) in [
        (
            1,
            GIB,
            46,
            [
                0x758a_7e86_84e4_4e34,
                0xe02f_d3a3_82a0_fc66,
                0xb46e_2f71_8b33_0954,
            ],
        ),
        (
            1,
            5 * GIB,
            40,
            [
                0x11a9_4749_afc4_3f86,
                0x1db2_5d0e_a06d_24b4,
                0xb46e_2f71_8b33_0954,
            ],
        ),
        (
            9,
            GIB,
            46,
            [
                0xe352_4e91_25fd_e5c4,
                0x5987_1f15_56f6_533a,
                0xf5d1_3063_24b5_5294,
            ],
        ),
        (
            9,
            5 * GIB,
            40,
            [
                0x4173_4c8f_1cc1_cd56,
                0x9d8f_20e0_7231_58a0,
                0xf5d1_3063_24b5_5294,
            ],
        ),
        (
            255,
            GIB,
            46,
            [
                0x9b0c_6391_8679_1522,
                0x4dd2_6dac_59ef_36bd,
                0x8b8b_703f_dd3a_c66c,
            ],
        ),
        (
            255,
            5 * GIB,
            40,
            [
                0x00bc_b146_5688_2c44,
                0x6394_e1a1_4e0c_1f87,
                0x8b8b_703f_dd3a_c66c,
            ],
        ),
    ] {
        let ids: Vec<_> = (0..vcpus).collect();
        let direct = AddressMap::direct_boot(ram_size, bits).unwrap();
        let uefi = AddressMap::uefi(ram_size, bits).unwrap();
        let [(_, firmware_tables), (_, commands)] = firmware_files(&ids, &uefi, &[]);
        let found = [
            digest(&tables(&ids, &direct, &[])),
            digest(&firmware_tables),
            digest(&commands),
        ];
        let names = ["direct boot", "firmware", "commands"];
        for ((name, found), expected) in names.iter().zip(found).zip(expected) {
            if found != expected {
                wrong.push(format!(
                    "{name}, {vcpus} vCPUs, {ram_size:#x} bytes, {bits} bits: {found:#x}"
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
