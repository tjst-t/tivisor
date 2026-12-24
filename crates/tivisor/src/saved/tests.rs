//! Tests of the framework with sections that only exist here.

use std::cell::Cell;

use super::format::{
    FoundSections, Item, ItemError, Reader, SectionType, Sections, codes, crc32, decode, encode,
    record, sections,
};
use super::*;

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
    machine: MachineVersion::DirectBoot1,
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
        &[1, 0, 0, 0, 1, 0, 1, 0],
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
    impl Item for Word {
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
    }];
    let read = |count: u8| {
        let data = section(1, 1, &[count, 0, 0, 0, 1, 0, 2, 0]);
        let found = FoundSections::new(&data, &types).unwrap();
        found.read::<Words>(types.first())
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
