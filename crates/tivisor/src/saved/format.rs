//! How values, sections and the header become bytes, and back.
//!
//! The input is not trusted. Every length and count is compared with what is left of the input
//! before memory is allocated for it.
//!
//! [`record`], [`codes`] and [`sections`] create both directions from one list. The list has to
//! name every field or variant, otherwise it does not compile.

use std::cell::Cell;
use std::fmt;

use super::{MachineVersion, SavedId};

const MAGIC: [u8; 8] = *b"TVSTATE\0";
/// Changes whenever something changes that is not inside of a section.
///
/// A test has the history of it.
pub(super) const VERSION: u32 = 1;
/// Magic number, version, machine, ID and length.
pub(super) const HEADER_LEN: usize = 40;
const CHECKSUM_LEN: usize = 4;
/// Type, version and length.
const SECTION_HEADER_LEN: usize = 8;
/// No VM needs so much. 255 vCPUs need about 4 MiB.
const MAX_LEN: usize = 64 << 20;
/// How much memory the lists of a state can need, in addition to the length of the sections.
/// With the data themselves and everything else, that stays below the limit of the document:
/// twice the length and 1 MiB.
const EXTRA_MEMORY: usize = 512 << 10;

/// Why data are not a saved state that this version can use.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum FormatError {
    /// The magic number is missing.
    NotSavedState,
    /// The format has another version.
    Version {
        /// The version in the data.
        found: u32,
        /// The only version that can be read.
        supported: u32,
    },
    /// The VM has an unknown type of machine, or an unknown version of it.
    Machine {
        /// The number of the type.
        kind: u16,
        /// The number of the version.
        version: u16,
    },
    /// The data are larger than any saved state, or too small for one.
    Length(u64),
    /// The data end too early.
    Truncated,
    /// Something follows after the end.
    ExtraData,
    /// The data were damaged.
    Checksum,
    /// The type of a section is unknown.
    UnknownSection(u16),
    /// A section exists twice.
    DuplicateSection(&'static str),
    /// A section does not exist.
    MissingSection(&'static str),
    /// A section has another version.
    SectionVersion {
        /// The name of the section.
        section: &'static str,
        /// Its version in the data.
        found: u16,
        /// The only version that can be read.
        supported: u16,
    },
    /// The content of a section is wrong.
    Section {
        /// The name of the section.
        section: &'static str,
        /// What is wrong.
        error: ItemError,
    },
}

/// What is wrong in a section.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ItemError {
    /// The section ends before its last item.
    Truncated,
    /// The section goes on after its last item.
    ExtraData,
    /// A list is too long.
    TooMany {
        /// How many items there are.
        count: u64,
        /// How many there can be.
        max: usize,
    },
    /// The lists up to here need too much memory for the length of the data.
    Memory,
    /// An item has a value that it can never have.
    Value(&'static str),
}

impl fmt::Display for FormatError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotSavedState => write!(f, "this is not a saved state of TiVisor"),
            Self::Version { found, supported } => write!(
                f,
                "the saved state has version {found} of the format, but only version \
                 {supported} is supported"
            ),
            Self::Machine { kind, version } => write!(
                f,
                "the saved VM has version {version} of machine type {kind}, which is not \
                 supported"
            ),
            Self::Length(len) => write!(f, "a saved state cannot have {len} bytes"),
            Self::Truncated => write!(f, "the saved state is not complete"),
            Self::ExtraData => write!(f, "there are more data after the saved state"),
            Self::Checksum => write!(f, "the saved state is damaged: its checksum is wrong"),
            Self::UnknownSection(kind) => {
                write!(
                    f,
                    "the saved state has a section of the unknown type {kind}"
                )
            }
            Self::DuplicateSection(name) => {
                write!(f, "the saved state has two sections \"{name}\"")
            }
            Self::MissingSection(name) => {
                write!(f, "the saved state has no section \"{name}\"")
            }
            Self::SectionVersion {
                section,
                found,
                supported,
            } => write!(
                f,
                "the section \"{section}\" of the saved state has version {found}, but only \
                 version {supported} is supported"
            ),
            Self::Section { section, error } => {
                write!(f, "the section \"{section}\" of the saved state {error}")
            }
        }
    }
}

impl fmt::Display for ItemError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => write!(f, "ends too early"),
            Self::ExtraData => write!(f, "is too long"),
            Self::TooMany { count, max } => {
                write!(f, "has a list of {count} items, but {max} are the limit")
            }
            Self::Memory => write!(f, "needs too much memory for its length"),
            Self::Value(item) => write!(f, "has an impossible value: {item}"),
        }
    }
}

impl std::error::Error for FormatError {}
impl std::error::Error for ItemError {}

/// The bytes of a section that were not read yet.
pub(crate) struct Reader<'a> {
    data: &'a [u8],
    /// How many bytes can still be allocated.
    memory: usize,
}

impl Reader<'_> {
    fn array<const N: usize>(&mut self) -> Result<[u8; N], ItemError> {
        let (taken, rest) = self.data.split_first_chunk().ok_or(ItemError::Truncated)?;
        self.data = rest;
        Ok(*taken)
    }
}

/// Reads a value from data that must have nothing else. Lists can allocate `memory` bytes.
pub(crate) fn read_all<T: Item>(data: &[u8], memory: usize) -> Result<T, ItemError> {
    let mut input = Reader { data, memory };
    let item = T::read(&mut input)?;
    match input.data {
        [] => Ok(item),
        _ => Err(ItemError::ExtraData),
    }
}

/// A value with a fixed place in a section.
pub(crate) trait Item: Sized {
    /// The least number of bytes that any value needs. Never zero, because it limits how many
    /// items a list can have.
    const MIN_LEN: usize;

    /// Fails if [`Self::read`] would not accept the value.
    fn write(&self, out: &mut Vec<u8>) -> Result<(), ItemError>;
    fn read(input: &mut Reader<'_>) -> Result<Self, ItemError>;
}

macro_rules! integers {
    ($($type:ty),+) => {$(
        impl Item for $type {
            const MIN_LEN: usize = size_of::<$type>();

            fn write(&self, out: &mut Vec<u8>) -> Result<(), ItemError> {
                out.extend(self.to_le_bytes());
                Ok(())
            }

            fn read(input: &mut Reader<'_>) -> Result<Self, ItemError> {
                Ok(<$type>::from_le_bytes(input.array()?))
            }
        }
    )+};
}
integers!(u8, u16, u32, u64);

impl Item for bool {
    const MIN_LEN: usize = 1;

    fn write(&self, out: &mut Vec<u8>) -> Result<(), ItemError> {
        u8::from(*self).write(out)
    }

    fn read(input: &mut Reader<'_>) -> Result<Self, ItemError> {
        match u8::read(input)? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(ItemError::Value("a flag that is neither 0 nor 1")),
        }
    }
}

/// A flag, and the value only if the flag is 1.
impl<T: Item> Item for Option<T> {
    const MIN_LEN: usize = 1;

    fn write(&self, out: &mut Vec<u8>) -> Result<(), ItemError> {
        self.is_some().write(out)?;
        self.iter().try_for_each(|value| value.write(out))
    }

    fn read(input: &mut Reader<'_>) -> Result<Self, ItemError> {
        bool::read(input)?.then(|| T::read(input)).transpose()
    }
}

/// Only the values. Their number is a part of the format.
impl<T: Item, const N: usize> Item for [T; N] {
    const MIN_LEN: usize = N * T::MIN_LEN;

    fn write(&self, out: &mut Vec<u8>) -> Result<(), ItemError> {
        self.iter().try_for_each(|value| value.write(out))
    }

    fn read(input: &mut Reader<'_>) -> Result<Self, ItemError> {
        let values: Vec<T> = read_items(input, N)?;
        // The vector does not stay.
        input.memory += N * size_of::<T>();
        values.try_into().map_err(|_| ItemError::Truncated)
    }
}

fn read_items<T: Item>(input: &mut Reader<'_>, count: usize) -> Result<Vec<T>, ItemError> {
    const { assert!(T::MIN_LEN > 0) };
    if count > input.data.len() / T::MIN_LEN {
        return Err(ItemError::Truncated);
    }
    // A value can need far more memory than bytes, for example an option that is not there.
    let memory = count.checked_mul(size_of::<T>());
    let left = memory.and_then(|memory| input.memory.checked_sub(memory));
    input.memory = left.ok_or(ItemError::Memory)?;
    let mut items = Vec::with_capacity(count);
    for _ in 0..count {
        items.push(T::read(input)?);
    }
    Ok(items)
}

/// The least number of bytes of a list, for its count.
pub(crate) const LIST_MIN_LEN: usize = 4;

/// Writes how many items there are, and then the items.
pub(crate) fn write_list<T: Item>(
    items: &[T],
    max: usize,
    out: &mut Vec<u8>,
) -> Result<(), ItemError> {
    let count = items.len() as u64;
    match u32::try_from(count) {
        Ok(count) if items.len() <= max => count.write(out)?,
        _ => return Err(ItemError::TooMany { count, max }),
    }
    items.iter().try_for_each(|item| item.write(out))
}

/// Reads at most `max` items.
pub(crate) fn read_list<T: Item>(input: &mut Reader<'_>, max: usize) -> Result<Vec<T>, ItemError> {
    let count = u32::read(input)?;
    match usize::try_from(count) {
        Ok(count) if count <= max => read_items(input, count),
        _ => Err(ItemError::TooMany {
            count: count.into(),
            max,
        }),
    }
}

/// Makes a struct an [`Item`] that consists of its fields, in the order of the list.
///
/// ```text
/// record!(Type {
///     number: u32,
///     list: Vec<u64> [100], // at most 100 items
/// } check Type::check);
/// ```
///
/// `check` is optional. It is a function from `&Type` to `Result<(), &'static str>`, where the
/// text names what is wrong. It runs in both directions, after the checks of the fields.
///
/// If the list has all fields of a struct of the KVM API, in their order and with the padding,
/// the bytes are the same as in the memory of the kernel.
macro_rules! record {
    (@min_len $type:ty) => { <$type as $crate::saved::format::Item>::MIN_LEN };
    (@min_len $type:ty, $max:expr) => { $crate::saved::format::LIST_MIN_LEN };
    (@write $out:ident, $value:ident) => { $crate::saved::format::Item::write($value, $out)? };
    (@write $out:ident, $value:ident, $max:expr) => {
        $crate::saved::format::write_list($value, $max, $out)?
    };
    (@read $input:ident, $type:ty) => {
        <$type as $crate::saved::format::Item>::read($input)?
    };
    (@read $input:ident, $type:ty, $max:expr) => {
        $crate::saved::format::read_list($input, $max)?
    };
    ($record:ty { $($field:ident: $type:ty $([$max:expr])?),+ $(,)? } $(check $check:expr)?) => {
        impl $crate::saved::format::Item for $record {
            const MIN_LEN: usize =
                0 $(+ $crate::saved::format::record!(@min_len $type $(, $max)?))+;

            fn write(&self, out: &mut Vec<u8>) -> Result<(), $crate::saved::ItemError> {
                let Self { $($field),+ } = self;
                $($crate::saved::format::record!(@write out, $field $(, $max)?);)+
                $($check(self).map_err($crate::saved::ItemError::Value)?;)?
                Ok(())
            }

            fn read(
                input: &mut $crate::saved::format::Reader<'_>,
            ) -> Result<Self, $crate::saved::ItemError> {
                let record = Self {
                    $($field: $crate::saved::format::record!(@read input, $type $(, $max)?)),+
                };
                $($check(&record).map_err($crate::saved::ItemError::Value)?;)?
                Ok(record)
            }
        }
    };
}
pub(crate) use record;

/// Makes an enum without data an [`Item`]. The text describes it in errors.
///
/// ```text
/// codes!(Type: u8 as "kind of something" { First = 1, Second = 2 });
/// ```
macro_rules! codes {
    ($type:ty: $int:ty as $name:literal { $($variant:ident = $code:literal),+ $(,)? }) => {
        impl $crate::saved::format::Item for $type {
            const MIN_LEN: usize = size_of::<$int>();

            fn write(&self, out: &mut Vec<u8>) -> Result<(), $crate::saved::ItemError> {
                let code: $int = match self {
                    $(Self::$variant => $code),+
                };
                $crate::saved::format::Item::write(&code, out)
            }

            #[deny(unreachable_patterns)]
            fn read(
                input: &mut $crate::saved::format::Reader<'_>,
            ) -> Result<Self, $crate::saved::ItemError> {
                match <$int as $crate::saved::format::Item>::read(input)? {
                    $($code => Ok(Self::$variant),)+
                    _ => Err($crate::saved::ItemError::Value($name)),
                }
            }
        }
    };
}
pub(crate) use codes;

/// How a section is marked in the data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SectionType {
    /// The type. It must never be used for something else later.
    pub(crate) kind: u16,
    /// Changes whenever anything inside of the section changes.
    pub(crate) version: u16,
    /// For errors.
    pub(crate) name: &'static str,
}

/// All sections of a state. [`sections`] implements it.
pub(crate) trait Sections: Sized {
    const TYPES: &'static [SectionType];

    fn write(&self, out: &mut Vec<u8>) -> Result<(), FormatError>;
    fn read(found: &FoundSections<'_>) -> Result<Self, FormatError>;
}

/// Makes each field of a struct a section. Each field needs an [`Item`].
///
/// ```text
/// sections!(Type { field: FieldType = 1, version 1 });
/// ```
///
/// The number is the type of the section, and its name is the name of the field.
macro_rules! sections {
    ($type:ty { $($field:ident: $item:ty = $kind:literal, version $version:literal);+ $(;)? }) => {
        impl $crate::saved::format::Sections for $type {
            const TYPES: &'static [$crate::saved::format::SectionType] = &[$(
                $crate::saved::format::SectionType {
                    kind: $kind,
                    version: $version,
                    name: stringify!($field),
                }
            ),+];

            fn write(&self, out: &mut Vec<u8>) -> Result<(), $crate::saved::FormatError> {
                let Self { $($field),+ } = self;
                let mut types = Self::TYPES.iter();
                $($crate::saved::format::write_section(types.next(), $field, out)?;)+
                Ok(())
            }

            fn read(
                found: &$crate::saved::format::FoundSections<'_>,
            ) -> Result<Self, $crate::saved::FormatError> {
                let mut types = Self::TYPES.iter();
                Ok(Self {
                    $($field: found.read::<$item>(types.next())?),+
                })
            }
        }
    };
}
pub(crate) use sections;

pub(crate) fn write_section(
    section: Option<&SectionType>,
    item: &impl Item,
    out: &mut Vec<u8>,
) -> Result<(), FormatError> {
    let section = section.expect("there is a type for each field");
    out.extend(section.kind.to_le_bytes());
    out.extend(section.version.to_le_bytes());
    let len_at = out.len();
    out.extend([0; 4]);
    item.write(out).map_err(|error| FormatError::Section {
        section: section.name,
        error,
    })?;
    let len = out.len() - len_at - 4;
    // `encode` refuses more than `MAX_LEN` bytes, so a length that does not fit is never used.
    out[len_at..len_at + 4].copy_from_slice(&(len as u32).to_le_bytes());
    Ok(())
}

/// The content of each section, not checked yet.
pub(crate) struct FoundSections<'a> {
    list: Vec<(SectionType, &'a [u8])>,
    /// How many bytes can still be allocated for all of them.
    memory: Cell<usize>,
}

impl<'a> FoundSections<'a> {
    /// Finds the sections in `data`, which must have nothing else.
    pub(super) fn new(mut data: &'a [u8], types: &[SectionType]) -> Result<Self, FormatError> {
        let memory = Cell::new(data.len() + EXTRA_MEMORY);
        let mut found: Vec<(SectionType, _)> = Vec::with_capacity(types.len());
        while !data.is_empty() {
            let (header, rest) = data
                .split_first_chunk::<SECTION_HEADER_LEN>()
                .ok_or(FormatError::Truncated)?;
            let [k0, k1, v0, v1, len @ ..] = *header;
            let (kind, version) = (u16::from_le_bytes([k0, k1]), u16::from_le_bytes([v0, v1]));
            let section = *types
                .iter()
                .find(|t| t.kind == kind)
                .ok_or(FormatError::UnknownSection(kind))?;
            if version != section.version {
                return Err(FormatError::SectionVersion {
                    section: section.name,
                    found: version,
                    supported: section.version,
                });
            }
            if found.iter().any(|(known, _)| *known == section) {
                return Err(FormatError::DuplicateSection(section.name));
            }
            let content = usize::try_from(u32::from_le_bytes(len))
                .ok()
                .and_then(|len| rest.split_at_checked(len));
            let (content, rest) = content.ok_or(FormatError::Truncated)?;
            found.push((section, content));
            data = rest;
        }
        Ok(Self {
            list: found,
            memory,
        })
    }

    pub(crate) fn read<T: Item>(&self, section: Option<&SectionType>) -> Result<T, FormatError> {
        let section = section.expect("there is a type for each field");
        let found = self.list.iter().find(|(known, _)| known == section);
        let (_, content) = found.ok_or(FormatError::MissingSection(section.name))?;
        let mut input = Reader {
            data: content,
            memory: self.memory.get(),
        };
        let item = T::read(&mut input).and_then(|item| match input.data {
            [] => Ok(item),
            _ => Err(ItemError::ExtraData),
        });
        self.memory.set(input.memory);
        item.map_err(|error| FormatError::Section {
            section: section.name,
            error,
        })
    }
}

/// What is in front of the sections.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Header {
    pub(super) machine: MachineVersion,
    pub(super) id: SavedId,
}

impl Header {
    fn write(&self, len: usize) -> [u8; HEADER_LEN] {
        let (kind, version) = self.machine.numbers();
        let mut header = [0; HEADER_LEN];
        header[0..8].copy_from_slice(&MAGIC);
        header[8..12].copy_from_slice(&VERSION.to_le_bytes());
        header[12..14].copy_from_slice(&kind.to_le_bytes());
        header[14..16].copy_from_slice(&version.to_le_bytes());
        header[16..32].copy_from_slice(&self.id.0);
        header[32..40].copy_from_slice(&(len as u64).to_le_bytes());
        header
    }

    /// Also returns the length of everything, which is possible.
    ///
    /// The checksum is not known here. An unknown version has to be reported although nobody
    /// knows where that version has a checksum.
    pub(super) fn read(data: &[u8; HEADER_LEN]) -> Result<(Self, usize), FormatError> {
        let mut input = Reader { data, memory: 0 };
        let mut read = || -> Result<_, ItemError> {
            Ok((
                input.array()?,
                u32::read(&mut input)?,
                [u16::read(&mut input)?, u16::read(&mut input)?],
                SavedId(input.array()?),
                u64::read(&mut input)?,
            ))
        };
        let (magic, version, [kind, machine], id, len): ([u8; 8], _, _, _, _) =
            read().map_err(|_| FormatError::Truncated)?;
        if magic != MAGIC {
            return Err(FormatError::NotSavedState);
        }
        if version != VERSION {
            return Err(FormatError::Version {
                found: version,
                supported: VERSION,
            });
        }
        let machine = MachineVersion::from_numbers(kind, machine).ok_or(FormatError::Machine {
            kind,
            version: machine,
        })?;
        let possible = HEADER_LEN + CHECKSUM_LEN..=MAX_LEN;
        let known = usize::try_from(len).ok().filter(|l| possible.contains(l));
        let len = known.ok_or(FormatError::Length(len))?;
        Ok((Self { machine, id }, len))
    }
}

pub(super) fn encode<S: Sections>(header: &Header, sections: &S) -> Result<Vec<u8>, FormatError> {
    let mut out = vec![0; HEADER_LEN];
    sections.write(&mut out)?;
    let len = out.len() + CHECKSUM_LEN;
    if len > MAX_LEN {
        return Err(FormatError::Length(len as u64));
    }
    // If this fails, the VM still exists. Later it would be lost.
    S::read(&FoundSections::new(&out[HEADER_LEN..], S::TYPES)?)?;
    out[..HEADER_LEN].copy_from_slice(&header.write(len));
    out.extend(crc32(&out).to_le_bytes());
    Ok(out)
}

/// Needs exactly the bytes that `encode` returned.
pub(super) fn decode<S: Sections>(data: &[u8]) -> Result<(Header, S), FormatError> {
    let start = data.first_chunk().ok_or(FormatError::Truncated)?;
    let (header, len) = Header::read(start)?;
    if data.len() > len {
        return Err(FormatError::ExtraData);
    }
    let (content, checksum) = data
        .split_last_chunk()
        .filter(|_| data.len() == len)
        .ok_or(FormatError::Truncated)?;
    if crc32(content) != u32::from_le_bytes(*checksum) {
        return Err(FormatError::Checksum);
    }
    let sections = content.get(HEADER_LEN..).ok_or(FormatError::Truncated)?;
    let sections = S::read(&FoundSections::new(sections, S::TYPES)?)?;
    Ok((header, sections))
}

/// The CRC-32 of Ethernet, gzip and PNG. It finds damage, but not changes made on purpose.
pub(crate) fn crc32(data: &[u8]) -> u32 {
    const TABLE: [u32; 256] = {
        let mut table = [0; 256];
        let mut i = 0;
        while i < 256 {
            let mut value = i as u32;
            let mut bit = 0;
            while bit < 8 {
                value = (value >> 1) ^ ((value & 1) * 0xedb8_8320);
                bit += 1;
            }
            table[i] = value;
            i += 1;
        }
        table
    };
    !data.iter().fold(!0, |crc: u32, byte| {
        (crc >> 8) ^ TABLE[usize::from(crc as u8 ^ byte)]
    })
}
