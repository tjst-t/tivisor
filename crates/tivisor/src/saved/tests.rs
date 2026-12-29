//! Tests of the framework with sections that only exist here.

use std::cell::{Cell, RefCell};

use super::format::{
    FoundSections, Item, ItemError, Layout, Reader, SectionType, Sections, VERSION, codes, crc32,
    decode, encode, memory_for, read_all, record, sections,
};
use super::*;
use crate::smbios::SystemIdentity;
use crate::topology::Topology;

#[path = "../../tests/common/saved_state.rs"]
mod example;
#[cfg(not(miri))]
mod formats;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Color {
    Red,
    Blue,
}

codes!(Color: u16 as "a color" { Red = 7, Blue = 0x102 });

#[derive(Debug, Clone, PartialEq)]
struct Point {
    x: u8,
    color: Color,
}

record!(Point { x: u8, color: Color } check |point: &Point| {
    if point.x == 13 { Err("an unlucky point") } else { Ok(()) }
});

#[derive(Debug, Clone, PartialEq)]
struct Everything {
    small: u8,
    medium: u16,
    large: u32,
    huge: u64,
    flag: bool,
    nothing: Option<u16>,
    something: Option<u16>,
    fixed: [u16; 3],
    list: Vec<Point>,
    lists: Vec<List>,
}

#[derive(Debug, Clone, PartialEq)]
struct List {
    bytes: Vec<u8>,
}

record!(List { bytes: Vec<u8> [4] });
record!(Everything {
    small: u8,
    medium: u16,
    large: u32,
    huge: u64,
    flag: bool,
    nothing: Option<u16>,
    something: Option<u16>,
    fixed: [u16; 3],
    list: Vec<Point> [2],
    lists: Vec<List> [3],
});

#[derive(Debug, Clone, PartialEq)]
struct Parts {
    first: Everything,
    second: u32,
}

sections!(Parts {
    first: Everything = 1, version 1;
    second: u32 = 0x203, version 5;
});

const HEADER: Header = Header {
    machine: MachineVersion::DirectBoot3,
    id: SavedId([9; 16]),
};

fn parts() -> Parts {
    Parts {
        first: Everything {
            small: 1,
            medium: 0x203,
            large: 0x0405_0607,
            huge: 0x0809_0a0b_0c0d_0e0f,
            flag: true,
            nothing: None,
            something: Some(0x1011),
            fixed: [0x1213, 0x1415, 0x1617],
            list: vec![
                Point {
                    x: 0x18,
                    color: Color::Red,
                },
                Point {
                    x: 0x19,
                    color: Color::Blue,
                },
            ],
            lists: vec![
                List { bytes: vec![] },
                List {
                    bytes: vec![0x20, 0x21, 0x22],
                },
            ],
        },
        second: 0x2324_2526,
    }
}

/// The same as [`parts`], byte for byte.
const FIRST: &[u8] = &[
    1, 3, 2, 7, 6, 5, 4, 15, 14, 13, 12, 11, 10, 9, 8, // Integers.
    1, 0, 1, 0x11, 0x10, // Flag and options.
    0x13, 0x12, 0x15, 0x14, 0x17, 0x16, // Array.
    2, 0, 0, 0, 0x18, 7, 0, 0x19, 2, 1, // List.
    2, 0, 0, 0, 0, 0, 0, 0, 3, 0, 0, 0, 0x20, 0x21, 0x22, // List of lists.
];
const SECOND: &[u8] = &[0x26, 0x25, 0x24, 0x23];

fn section(kind: u16, version: u16, content: &[u8]) -> Vec<u8> {
    let len = content.len() as u32;
    [
        &kind.to_le_bytes()[..],
        &version.to_le_bytes(),
        &len.to_le_bytes(),
        content,
    ]
    .concat()
}

/// A file with correct lengths and a correct checksum.
fn file(sections: &[Vec<u8>]) -> Vec<u8> {
    let content = sections.concat();
    let len = content.len() as u64 + 44;
    let mut file = [
        &b"TVSTATE\0"[..],
        &[4, 0, 0, 0, 1, 0, 3, 0],
        &[9; 16],
        &len.to_le_bytes(),
        &content,
    ]
    .concat();
    file.extend(crc32(&file).to_le_bytes());
    file
}

fn read(sections: &[Vec<u8>]) -> Result<Parts, FormatError> {
    decode(&file(sections)).map(|(_, parts)| parts)
}

fn read_first(content: &[u8]) -> Result<Parts, FormatError> {
    read(&[section(1, 1, content), section(0x203, 5, SECOND)])
}

#[test]
fn the_checksum_is_the_common_one() {
    assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
    assert_eq!(crc32(b""), 0);
}

#[test]
fn the_bytes_are_as_documented() {
    let data = encode(&HEADER, &parts()).unwrap();
    let expected = file(&[section(1, 1, FIRST), section(0x203, 5, SECOND)]);
    assert_eq!(data, expected);
    assert_eq!(decode(&data), Ok((HEADER, parts())));
}

#[test]
fn sections_can_have_any_order() {
    let sections = [section(0x203, 5, SECOND), section(1, 1, FIRST)];
    assert_eq!(read(&sections), Ok(parts()));
}

#[test]
fn wrong_sections_are_rejected() {
    let first = || section(1, 1, FIRST);
    let second = || section(0x203, 5, SECOND);
    let version = |section, found, supported| FormatError::SectionVersion {
        section,
        found,
        supported,
    };
    for (sections, error) in [
        (vec![], FormatError::MissingSection("first")),
        (vec![second()], FormatError::MissingSection("first")),
        (vec![first()], FormatError::MissingSection("second")),
        (
            vec![first(), second(), second()],
            FormatError::DuplicateSection("second"),
        ),
        (
            vec![first(), second(), section(4, 1, &[])],
            FormatError::UnknownSection(4),
        ),
        (vec![section(1, 0, FIRST), second()], version("first", 0, 1)),
        (
            vec![first(), section(0x203, 6, SECOND)],
            version("second", 6, 5),
        ),
        (vec![first(), second(), vec![0]], FormatError::Truncated),
        (
            vec![first(), section(0x203, 5, SECOND)[..11].to_vec()],
            FormatError::Truncated,
        ),
        (
            vec![first(), vec![3, 2, 5, 0, 255, 255, 255, 255]],
            FormatError::Truncated,
        ),
    ] {
        assert_eq!(read(&sections), Err(error));
    }
}

#[test]
fn wrong_items_are_rejected() {
    // The offset in the first section, what is there instead, and the error.
    for (at, bytes, error) in [
        (15, &[2][..], "a flag that is neither 0 nor 1"),
        (16, &[2], "a flag that is neither 0 nor 1"),
        (31, &[8], "a color"),
        (32, &[1], "a color"),
        (30, &[13], "an unlucky point"),
    ] {
        let mut content = FIRST.to_vec();
        content[at..at + bytes.len()].copy_from_slice(bytes);
        let error = FormatError::Section {
            section: "first",
            error: ItemError::Value(error),
        };
        assert_eq!(read_first(&content), Err(error), "{at}");
    }
    let too_many = |count, max| ItemError::TooMany { count, max };
    for (at, count, error) in [
        (26, 3, too_many(3, 2)),
        (26, u32::MAX, too_many(0xffff_ffff, 2)),
        (36, 4, too_many(4, 3)),
        (44, 5, too_many(5, 4)),
        (44, 4, ItemError::Truncated),
        (44, 2, ItemError::ExtraData),
    ] {
        let mut content = FIRST.to_vec();
        content[at..at + 4].copy_from_slice(&count.to_le_bytes());
        let section = "first";
        let error = FormatError::Section { section, error };
        assert_eq!(read_first(&content), Err(error), "{at} {count}");
    }
    for len in 0..FIRST.len() {
        let section = "first";
        let error = ItemError::Truncated;
        let error = FormatError::Section { section, error };
        assert_eq!(read_first(&FIRST[..len]), Err(error), "{len}");
    }
}

#[test]
fn what_could_not_be_read_is_not_written() {
    let refused = |parts: &Parts, error| {
        let section = "first";
        let error = FormatError::Section { section, error };
        assert_eq!(encode(&HEADER, parts), Err(error));
    };
    let mut unlucky = parts();
    unlucky.first.list[1].x = 13;
    refused(&unlucky, ItemError::Value("an unlucky point"));
    let mut long = parts();
    long.first.lists[1].bytes = vec![0; 5];
    refused(&long, ItemError::TooMany { count: 5, max: 4 });

    /// Larger than a whole state can be.
    struct Huge;
    impl Sections for Huge {
        const TYPES: &'static [SectionType] = &[];
        fn write(&self, out: &mut Vec<u8>) -> Result<(), FormatError> {
            out.resize(64 << 20, 0);
            Ok(())
        }
        fn read(_: &FoundSections<'_>) -> Result<Self, FormatError> {
            Ok(Self)
        }
        fn layouts() -> Vec<(SectionType, String, Layout)> {
            Vec::new()
        }
    }
    let error = FormatError::Length((64 << 20) + 4);
    assert_eq!(encode(&HEADER, &Huge), Err(error));
}

/// Memory for a list is allocated right before its first item is read.
#[test]
fn a_list_needs_enough_bytes_before_it_gets_memory() {
    thread_local!(static WORDS: Cell<u32> = const { Cell::new(0) });

    #[derive(Debug, PartialEq)]
    struct Word(u16);
    impl Item<ItemError> for Word {
        const MIN_LEN: usize = 2;
        fn write(&self, out: &mut Vec<u8>) -> Result<(), ItemError> {
            self.0.write(out)
        }
        fn read(input: &mut Reader<'_>) -> Result<Self, ItemError> {
            WORDS.set(WORDS.get() + 1);
            u16::read(input).map(Self)
        }
    }
    #[derive(Debug, PartialEq)]
    struct Words {
        list: Vec<Word>,
    }
    record!(Words { list: Vec<Word> [100] });

    let types = [SectionType {
        kind: 1,
        version: 1,
        name: "words",
        is_optional: false,
    }];
    let read = |count: u8| {
        let data = section(1, 1, &[count, 0, 0, 0, 1, 0, 2, 0]);
        let found = FoundSections::new(&data, &types).unwrap();
        found.read(types.first(), Words::read)
    };
    let section = "words";
    let error = ItemError::Truncated;
    assert_eq!(read(3), Err(FormatError::Section { section, error }));
    assert_eq!(WORDS.get(), 0);
    let list = vec![Word(1), Word(2)];
    assert_eq!(read(2), Ok(Words { list }));
    assert_eq!(WORDS.get(), 2);

    assert_eq!(Words::MIN_LEN, 4);
    assert_eq!(Point::MIN_LEN, 3);
    assert_eq!(Everything::MIN_LEN, 15 + 3 + 6 + 8);
}

#[test]
fn ids_are_different() {
    let [a, b] = [(); 2].map(|()| SavedId::random().unwrap());
    assert_ne!(a, b);
    assert_ne!(a.0, [0; 16]);
    assert_eq!(SavedId([0xa1; 16]).to_string(), "a1".repeat(16));
}

/// An option can need far more memory than its byte in the data.
#[test]
fn the_memory_for_all_lists_is_limited() {
    #[derive(Debug, Clone, PartialEq)]
    struct Options {
        list: Vec<Option<[u64; 64]>>,
    }
    record!(Options { list: Vec<Option<[u64; 64]>> [1 << 16] });
    #[derive(Debug, Clone, PartialEq)]
    struct TwoLists {
        first: Options,
        second: Options,
    }
    sections!(TwoLists {
        first: Options = 1, version 1;
        second: Options = 2, version 1;
    });

    const SIZE: usize = size_of::<Option<[u64; 64]>>();
    let content = |count: usize| {
        let mut content = (count as u32).to_le_bytes().to_vec();
        content.resize(4 + count, 0);
        content
    };
    let read = |first, second| {
        let data = file(&[
            section(1, 1, &content(first)),
            section(2, 1, &content(second)),
        ]);
        decode::<TwoLists>(&data).map(|(_, lists)| lists)
    };
    let error = |section| {
        let error = ItemError::Memory;
        Err(FormatError::Section { section, error })
    };
    assert_eq!(read(65_500, 0), error("first"));
    // Each of them would be small enough.
    let half = (300 << 10) / SIZE;
    assert!(read(half, 0).is_ok() && read(0, half).is_ok());
    assert_eq!(read(half, half), error("second"));

    // The same is an error while the VM still exists.
    let list = vec![None; half];
    let lists = TwoLists {
        first: Options { list: list.clone() },
        second: Options { list },
    };
    let refused = encode(&HEADER, &lists);
    assert_eq!(refused.map(drop), error("second").map(drop));

    // Data that are really there always fit, also in arrays.
    let list = vec![Some([7; 64]); 4000];
    let lists = TwoLists {
        first: Options { list: list.clone() },
        second: Options { list },
    };
    let data = encode(&HEADER, &lists).unwrap();
    assert_eq!(decode(&data), Ok((HEADER, lists)));
}

/// The limit grows with the data. The numbers are those of the document.
#[test]
fn the_memory_for_long_data_is_limited() {
    #[derive(Debug, Clone, PartialEq)]
    struct Options {
        list: Vec<Option<[u64; 64]>>,
    }
    record!(Options { list: Vec<Option<[u64; 64]>> [1 << 16] });
    sections!(Options {
        list: Vec<Option<[u64; 64]>> [1 << 16] = 1, version 1;
    });

    for (len, memory) in [
        (0, 524_288),
        (1_000, 525_788),
        (4_000_000, 6_524_288),
        (67_108_864, 101_187_584),
    ] {
        assert_eq!(memory_for(len), memory, "{len}");
    }

    const SIZE: usize = size_of::<Option<[u64; 64]>>();
    // About 4 MiB of values that are really there, and then options that have none.
    let used = 8192;
    let content = |empty: usize| {
        let mut content = ((used + empty) as u32).to_le_bytes().to_vec();
        for _ in 0..used {
            content.push(1);
            content.extend([7; 512]);
        }
        content.resize(content.len() + empty, 0);
        content
    };
    // The section begins with 8 bytes, and its content with the number of items. While an array is
    // read, its 512 bytes exist twice.
    let fits = |empty: usize| {
        let len = 8 + 4 + 513 * used + empty;
        (used + empty) * SIZE + 512 <= len + len / 2 + (512 << 10)
    };
    let most = (0..).take_while(|&empty| fits(empty)).last().unwrap();
    assert!(most > 1000);
    let read = |empty| {
        let data = file(&[section(1, 1, &content(empty))]);
        decode::<Options>(&data).map(|(_, options)| options.list.len())
    };
    assert_eq!(read(most), Ok(used + most));
    let (section, error) = ("list", ItemError::Memory);
    assert_eq!(read(most + 1), Err(FormatError::Section { section, error }));
}

/// Which sections each version of the format has.
///
/// If this fails because you have added or removed a section: increase `VERSION` in `format.rs`,
/// and add a line here. Never change a line. The document says what else to do.
#[test]
fn another_list_of_sections_has_another_version() {
    const HISTORY: &[(u32, &[u16])] = &[
        (1, &[1]),
        (2, &[1, 2, 3, 4, 5, 6, 7, 8]),
        (3, &[1, 2, 3, 4, 5, 6, 7, 8, 9]),
        (4, &[10, 1, 2, 3, 4, 5, 6, 7, 8, 9]),
    ];
    // Those that only some machines have need no other version: a program that does not know the section
    // refuses the machine. They were added with it, and this list never gets shorter either.
    const OPTIONAL: &[(u16, MachineVersion)] = &[(11, MachineVersion::UefiVariables1)];
    for (line, (version, _)) in (1..).zip(HISTORY) {
        assert_eq!(*version, line);
    }
    let kinds = |is_optional| -> Vec<u16> {
        let types = Contents::TYPES.iter();
        types
            .filter(|t| t.is_optional == is_optional)
            .map(|t| t.kind)
            .collect()
    };
    let optional: Vec<_> = OPTIONAL.iter().map(|(kind, _)| *kind).collect();
    assert_eq!(kinds(true), optional);
    for (_, machine) in OPTIONAL {
        assert!(machine.has_variables());
    }
    let kinds = kinds(false);
    assert_eq!(HISTORY.last(), Some(&(VERSION, &kinds[..])));
}

#[test]
fn the_file_is_emptied_then_written_and_then_on_the_disk() {
    #[derive(Default)]
    struct Steps(RefCell<Vec<(&'static str, u64)>>);
    impl Target for Steps {
        fn len(&self) -> io::Result<u64> {
            unreachable!("not needed")
        }
        fn set_len(&self, len: u64) -> io::Result<()> {
            self.0.borrow_mut().push(("length", len));
            Ok(())
        }
        fn store(&self, _: &[u8], offset: u64) -> io::Result<()> {
            self.0.borrow_mut().push(("data", offset));
            Ok(())
        }
        fn sync(&self) -> io::Result<()> {
            self.0.borrow_mut().push(("sync", 0));
            Err(io::ErrorKind::StorageFull.into())
        }
    }
    let mut state = SavedState {
        id: HEADER.id,
        machine: HEADER.machine,
        contents: example::contents(1, 1, 2 << 20),
    };
    let steps = Steps::default();
    let error = state.store_in(&steps).unwrap_err();
    assert!(matches!(error, SavedStateError::Io(_)), "{error}");
    assert_eq!(steps.0.take(), [("length", 0), ("data", 0), ("sync", 0)]);
    // An old file stays if there is nothing to write.
    state.contents.configuration.vcpus.clear();
    state.store_in(&steps).unwrap_err();
    assert_eq!(steps.0.take(), []);
}

/// Variants with data, and pairs.
#[test]
fn variants_can_have_data() {
    #[derive(Debug, Clone, PartialEq)]
    enum Shape {
        Nothing,
        Dot(Point),
        Line((Point, u16)),
    }
    codes!(Shape: u16 as "a shape" {
        Nothing = 1,
        Dot(point: Point) = 0x203,
        Line(ends: (Point, u16)) = 4,
    });
    let point = Point {
        x: 5,
        color: Color::Red,
    };
    let write = |shape: &Shape| {
        let mut out = Vec::new();
        shape.write(&mut out).map(|()| out)
    };
    let read = |data: &[u8]| read_all::<Shape>(data, 0);
    for (shape, data) in [
        (Shape::Nothing, &[1, 0][..]),
        (Shape::Dot(point.clone()), &[3, 2, 5, 7, 0]),
        (Shape::Line((point.clone(), 0x607)), &[4, 0, 5, 7, 0, 7, 6]),
    ] {
        assert_eq!(write(&shape).as_deref(), Ok(data));
        assert_eq!(read(data), Ok(shape));
        for len in 0..data.len() {
            assert_eq!(read(&data[..len]), Err(ItemError::Truncated));
        }
    }
    assert_eq!(read(&[2, 0]), Err(ItemError::Value("a shape")));
    // The checks of the data are not lost.
    let unlucky = ItemError::Value("an unlucky point");
    assert_eq!(read(&[3, 2, 13, 7, 0]), Err(unlucky));
    assert_eq!(write(&Shape::Dot(Point { x: 13, ..point })), Err(unlucky));
    assert_eq!(Shape::MIN_LEN, 2);
    assert_eq!(<(Point, u16)>::MIN_LEN, 5);
}

/// Shows the memory that the lists need. Returns how much of the memory beyond the length of the
/// data that is, in percent.
#[cfg(not(miri))]
fn extra_memory(name: &str, data: &[u8]) -> usize {
    let sections = &data[HEADER_LEN..data.len() - 4];
    let found = FoundSections::new(sections, Contents::TYPES).unwrap();
    let before = found.memory();
    Contents::read(&found).unwrap();
    let extra = (before - found.memory()).saturating_sub(sections.len());
    let limit = memory_for(sections.len()) - sections.len();
    let percent = extra * 100 / limit;
    let len = data.len();
    println!("{name}: {len} bytes, {extra} more in memory, {percent}% of the limit");
    percent
}

/// What the host gives a new VM must pass, or no VM can be saved. `tests/linux.rs` does the same
/// with a guest that runs.
#[test]
#[cfg(not(miri))]
fn real_vms_can_be_saved() {
    use crate::address_map::AddressMap;
    use crate::bus::DeviceBus;
    use crate::clock::ClockError;
    use crate::control::Control;
    use crate::host::Host;
    use crate::pci::PciRoot;
    use crate::power::PowerManagement;
    use crate::rtc::Rtc;
    use crate::serial::Serial;
    use crate::virtio::VirtioPci;
    use crate::vm::VmBuilder;
    use kvm_bindings::KVM_MAX_CPUID_ENTRIES;

    let host = Host::open().unwrap();
    let bits = host.guest_address_bits().unwrap();
    for (topology, ram, devices) in [
        (Topology::one_package(1), 2 << 20, 0),
        (Topology::one_package(6), 3 << 30, 1),
        (Topology::new(1, 1, 2), 8 << 30, 2),
        (Topology::new(2, 3, 2), 40 << 30, 3),
        (Topology::new(3, 5, 1), 4 << 20, 4),
        // The largest one.
        (Topology::one_package(255), 1 << 30, 31),
    ] {
        let map = AddressMap::direct_boot(ram, bits).unwrap();
        let vm = VmBuilder::new(&host, &map, topology).unwrap().build();
        let (_bus, mut editor) = DeviceBus::new(map.clone());
        let interrupts = vm.interrupts();
        interrupts.attach(&mut editor).unwrap();
        let power = PowerManagement::attach(interrupts, &mut editor).unwrap();
        let rtc = Rtc::attach(&mut editor, 0).unwrap();
        let serial = Serial::new(io::sink(), interrupts.line(crate::serial::COM1_IRQ));
        let mut root = PciRoot::new();
        for slot in 1..=devices {
            root.add(slot, VirtioPci::rng(&vm).unwrap()).unwrap();
        }
        root.configure(&map).unwrap();
        root.attach(&mut editor).unwrap();
        let (_handle, control) = Control::new(editor);

        let vcpus = vm.create_vcpus().unwrap();
        let mut attempts = (0..100).map(|_| {
            let clocks = vcpus.iter().map(|vcpu| vcpu.clock().unwrap());
            let clocks = vm.clocks(clocks.collect());
            if clocks.is_err() {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            clocks
        });
        // The host can be too busy, but not every time.
        let clocks = attempts.find(|c| !matches!(c, Err(ClockError::Imprecise { .. })));
        let (clocks, moment) = clocks.expect("the clocks can be read").unwrap();
        let states: Vec<_> = vcpus
            .iter()
            .map(|vcpu| vcpu.state_since(&moment).unwrap())
            .collect();
        let (ioapic, _) = interrupts.stop().state(&moment, &states).unwrap();
        let mut all_devices = control.devices();
        let _stopped = all_devices
            .stop(std::time::Duration::from_secs(60))
            .unwrap();
        let configuration = Configuration {
            topology,
            vcpus: vcpus
                .iter()
                .map(|vcpu| {
                    let cpuid = vcpu.fd().get_cpuid2(KVM_MAX_CPUID_ENTRIES).unwrap();
                    VcpuConfiguration::new(&cpuid)
                })
                .collect(),
            addresses: vm.address_map().clone(),
            devices: (1..=devices)
                .map(|slot| DeviceSlot {
                    slot: slot.into(),
                    kind: DeviceKind::VirtioRng,
                })
                .collect(),
            identity: SystemIdentity::default(),
        };
        let state = SavedState {
            id: HEADER.id,
            machine: HEADER.machine,
            contents: Contents {
                saved_by: SavedBy::this_program(),
                configuration,
                vcpus: states.into_iter().map(|s| s.into_state()).collect(),
                clocks,
                ioapic,
                rtc: rtc.state(),
                power: power.state(),
                serial: serial.state(),
                pci: control.pci_state().unwrap(),
                firmware: None,
                variables: None,
            },
        };
        let data = state.to_bytes().unwrap();
        assert_eq!(SavedState::from_bytes(&data).unwrap(), state);
        let name = format!(
            "{} vCPUs, {devices} devices, {} MSRs, {} CPUID leaves",
            vcpus.len(),
            state.contents.vcpus[0].msrs.len(),
            state.contents.configuration.vcpus[0].cpuid.len(),
        );
        assert!(extra_memory(&name, &data) < 50);
    }
}

/// Devices with as many queues as possible, whose guest makes the lists as large as it can.
#[test]
#[cfg(not(miri))]
fn the_largest_devices_can_be_saved() {
    use crate::pci::{DeviceState, SLOTS};
    use crate::virtio::{Position, QueueState};

    let slots: Vec<_> = (1..SLOTS as u8).collect();
    for (waiting, vcpus, msrs) in [
        (0, 1, 2),
        (0, 255, 400),
        (1, 1, 2),
        (16, 1, 2),
        (1024, 1, 2),
    ] {
        let mut contents = example::contents(vcpus, 1, 2 << 20);
        for vcpu in &mut contents.vcpus {
            vcpu.msrs.resize(msrs, vcpu.msrs[0]);
        }
        contents.pci = example::pci(&slots);
        let kind = DeviceKind::VirtioRng;
        let devices = slots.iter().map(|&slot| DeviceSlot {
            slot: slot.into(),
            kind,
        });
        contents.configuration.devices = devices.collect();
        for function in &mut contents.pci.functions[1..] {
            let DeviceState::Virtio(device) = &mut function.device else {
                unreachable!("the example has it");
            };
            let queue = device.registers.queues[0].clone();
            device.registers.queues = vec![queue; 127];
            device.vectors = vec![device.vectors[0]; 128];
            let ring = QueueState {
                position: Position {
                    next_available: 0,
                    next_used: 0,
                },
                put_back: vec![],
                ended: vec![(0, 0); waiting],
            };
            device.rings = vec![(waiting != 0).then_some(ring); 127];
        }
        let data = encode(&HEADER, &contents).unwrap();
        let name = format!("{waiting} requests in each queue, {vcpus} vCPUs");
        // Most of a very long state are requests, which always need two thirds of it.
        assert!(extra_memory(&name, &data) < if waiting < 1024 { 50 } else { 67 });
    }
}
