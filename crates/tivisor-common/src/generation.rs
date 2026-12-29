//! How one complete state of the UEFI variables or of a TPM is named (S-R4).
//!
//! The ownership record, the store of the variables, the messages between them and the commands all
//! use these names. `docs/spec/03-firmware-boot/04-ownership-record.md` describes the bytes (1.2) and
//! the text (5.2).

use std::fmt;
use std::str::FromStr;

use crate::codec::{Error, Item, LIST_MIN_LEN, Layout, Reader, list, read_list, write_list};
use crate::{codes, random};

const MAX_HASH_LEN: usize = 64;

/// Why a text is not what a command has shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextError {
    /// It should be the revision of a record.
    Revision,
    /// It should be a [`Generation`].
    Generation,
}

impl fmt::Display for TextError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Revision => write!(f, "a revision has 32 digits, which are 0 to 9 and a to f"),
            Self::Generation => write!(
                f,
                "a generation has the form STORE:0000000000000001-0000000000000001:01..., with 32 \
                 digits for STORE and 66 digits at the end, which are 0 to 9 and a to f"
            ),
        }
    }
}

impl std::error::Error for TextError {}

/// Only with small letters, so that each value has one text.
pub fn from_hex(text: &str) -> Option<Vec<u8>> {
    let digit = |byte: u8| match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    };
    let (pairs, []) = text.as_bytes().as_chunks::<2>() else {
        return None;
    };
    let byte = |[high, low]: &[u8; 2]| Some(digit(*high)? << 4 | digit(*low)?);
    pairs.iter().map(byte).collect()
}

/// Which store a generation belongs to. Whoever creates a store gives it a random one, also if the
/// contents are those of another store. A copy of a store is the same store.
///
/// It is for finding mistakes, like the store of another VM. It is no secret, so whoever can write a
/// store can use any of them.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct StoreId {
    bytes: [u8; 16],
}

impl<E: From<Error>> Item<E> for StoreId {
    const MIN_LEN: usize = 16;

    fn write(&self, out: &mut Vec<u8>) -> Result<(), E> {
        Item::<E>::write(&self.bytes, out)
    }

    fn read(input: &mut Reader<'_>) -> Result<Self, E> {
        <[u8; 16] as Item<E>>::read(input).map(Self::from_bytes)
    }

    fn layout(layout: &mut Layout) -> String {
        <[u8; 16] as Item<E>>::layout(layout)
    }
}

impl StoreId {
    /// Creates one for a new store.
    pub fn random() -> std::io::Result<Self> {
        random::id().map(Self::from_bytes)
    }

    /// The one with these bytes.
    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        Self { bytes }
    }

    /// The bytes.
    pub const fn to_bytes(self) -> [u8; 16] {
        self.bytes
    }
}

impl fmt::Display for StoreId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.bytes
            .iter()
            .try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}

impl fmt::Debug for StoreId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "StoreId({self})")
    }
}

/// One complete state in a store for variables or a TPM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Generation {
    /// The store that has it. The numbers of different stores say nothing about each other.
    pub store: StoreId,
    /// Which one it is.
    pub number: GenerationNumber,
    /// 1 to 64 bytes that change with the content. TiVisor only compares them, so they also have
    /// to change with the method that calculates them.
    pub hash: Vec<u8>,
}

impl<E: From<Error>> Item<E> for Generation {
    const MIN_LEN: usize =
        <StoreId as Item<E>>::MIN_LEN + <GenerationNumber as Item<E>>::MIN_LEN + LIST_MIN_LEN;

    fn write(&self, out: &mut Vec<u8>) -> Result<(), E> {
        let Self {
            store,
            number,
            hash,
        } = self;
        Item::<E>::write(store, out)?;
        Item::<E>::write(number, out)?;
        write_list::<u8, E>(hash, MAX_HASH_LEN, out)?;
        self.check().map_err(E::from)
    }

    fn read(input: &mut Reader<'_>) -> Result<Self, E> {
        let generation = Self {
            store: Item::<E>::read(input)?,
            number: Item::<E>::read(input)?,
            hash: read_list::<u8, E>(input, MAX_HASH_LEN)?,
        };
        generation.check()?;
        Ok(generation)
    }

    fn layout(layout: &mut Layout) -> String {
        let fields = [
            ("store", <StoreId as Item<E>>::layout(layout)),
            ("number", <GenerationNumber as Item<E>>::layout(layout)),
            ("hash", list(&<u8 as Item<E>>::layout(layout), MAX_HASH_LEN)),
        ];
        layout.record("Generation", &fields)
    }
}

impl Generation {
    /// The hash of UEFI variables with this SHA-256.
    pub fn hash_of(sha256: [u8; 32]) -> Vec<u8> {
        [&[HASH_SHA256][..], &sha256].concat()
    }

    /// Whether it has a hash like those of [`Self::hash_of`]. The record accepts others too.
    pub fn is_of_variables(&self) -> bool {
        self.hash.len() == HASH_SHA256_LEN && self.hash.first() == Some(&HASH_SHA256)
    }

    fn check(&self) -> Result<(), Error> {
        match self.hash.is_empty() {
            true => Err(Error::Value("a generation has no hash")),
            false => Ok(()),
        }
    }
}

/// The first byte of the hash of a generation of UEFI variables, for SHA-256.
const HASH_SHA256: u8 = 1;
/// That byte and the hash.
const HASH_SHA256_LEN: usize = 33;

impl fmt::Display for Generation {
    /// The number is written like the name of the file with the variables.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let GenerationNumber { owner, sequence } = self.number;
        write!(f, "{}:{owner:016x}-{sequence:016x}:", self.store)?;
        self.hash
            .iter()
            .try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}

impl FromStr for Generation {
    type Err = TextError;

    /// Only accepts what [`Display`](fmt::Display) writes for UEFI variables. A record can have a hash
    /// of any kind, but one that was not copied completely would be a generation that does not exist.
    fn from_str(text: &str) -> Result<Self, TextError> {
        let parse = || {
            let (store, rest) = text.split_once(':')?;
            let (number, hash) = rest.split_once(':')?;
            let store = StoreId::from_bytes(from_hex(store)?.try_into().ok()?);
            let (owner, sequence) = number.split_once('-')?;
            let [owner, sequence] = [owner, sequence].map(|digits| {
                let bytes: [u8; 8] = from_hex(digits)?.try_into().ok()?;
                Some(u64::from_be_bytes(bytes))
            });
            let number = GenerationNumber {
                owner: owner.filter(|owner| *owner != 0)?,
                sequence: sequence?,
            };
            let hash = from_hex(hash)?;
            let generation = Self {
                store,
                number,
                hash,
            };
            generation.is_of_variables().then_some(generation)
        };
        parse().ok_or(TextError::Generation)
    }
}

/// Why a generation of UEFI variables exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    /// The guest has changed a variable.
    Guest,
    /// The store was created.
    Created,
    /// A start uses the content of an earlier generation (6.5).
    Start,
    /// The VM was restored, and the content is from the saved data.
    Restored,
    /// Somebody has changed the store while the VM was stopped.
    Changed,
}

codes!(Error; Reason: u8 as "the reason for a generation" {
    Guest = 1,
    Created = 2,
    Start = 3,
    Restored = 4,
    Changed = 5,
});

/// Orders generations. A plain counter is not enough, because two hosts could use the same number
/// for different contents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct GenerationNumber {
    // The order of the fields decides the order of the values.
    /// The number of the owner who wrote it.
    pub owner: u64,
    /// The number among those of this owner.
    pub sequence: u64,
}

impl<E: From<Error>> Item<E> for GenerationNumber {
    const MIN_LEN: usize = 16;

    fn write(&self, out: &mut Vec<u8>) -> Result<(), E> {
        let Self { owner, sequence } = self;
        Item::<E>::write(owner, out)?;
        Item::<E>::write(sequence, out)?;
        self.check().map_err(E::from)
    }

    fn read(input: &mut Reader<'_>) -> Result<Self, E> {
        let number = Self {
            owner: Item::<E>::read(input)?,
            sequence: Item::<E>::read(input)?,
        };
        number.check()?;
        Ok(number)
    }

    fn layout(layout: &mut Layout) -> String {
        let fields = ["owner", "sequence"].map(|name| (name, <u64 as Item<E>>::layout(layout)));
        layout.record("GenerationNumber", &fields)
    }
}

impl GenerationNumber {
    fn check(&self) -> Result<(), Error> {
        match self.owner {
            0 => Err(Error::Value("a generation without an owner")),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::read_all;

    /// The ownership record has these bytes, and the store of the variables too.
    #[test]
    fn the_bytes_are_known() {
        let generation = Generation {
            store: StoreId::from_bytes([0x77; 16]),
            number: GenerationNumber {
                owner: 0x0102,
                sequence: 3,
            },
            hash: vec![0x21, 0x22],
        };
        let expected = [
            &[0x77; 16][..],
            &[2, 1, 0, 0, 0, 0, 0, 0, 3, 0, 0, 0, 0, 0, 0, 0],
            &[2, 0, 0, 0, 0x21, 0x22],
        ]
        .concat();
        let mut data = Vec::new();
        Item::<Error>::write(&generation, &mut data).unwrap();
        assert_eq!(data, expected);
        assert_eq!(read_all::<_, Error>(&data, 100), Ok(generation.clone()));
        for len in 0..data.len() {
            let found = read_all::<Generation, Error>(&data[..len], 100);
            assert_eq!(found, Err(Error::Truncated), "{len}");
        }

        let write = |generation: &Generation| {
            let mut data = Vec::new();
            (Item::<Error>::write(generation, &mut data), data)
        };
        let mut wrong = generation.clone();
        wrong.number.owner = 0;
        let error = Err(Error::Value("a generation without an owner"));
        assert_eq!(write(&wrong).0, error);
        let no_owner = [&data[..16], &[0; 8], &data[24..]].concat();
        assert_eq!(
            read_all::<Generation, Error>(&no_owner, 100).map(|_| ()),
            error
        );
        let mut wrong = generation.clone();
        wrong.hash.clear();
        let error = Err(Error::Value("a generation has no hash"));
        let (result, data) = write(&wrong);
        assert_eq!(result, error);
        assert_eq!(read_all::<Generation, Error>(&data, 100).map(|_| ()), error);
        let mut wrong = generation;
        wrong.hash = vec![1; 65];
        let error = Err(Error::TooMany { count: 65, max: 64 });
        assert_eq!(write(&wrong).0, error);
        wrong.hash.pop();
        assert_eq!(read_all::<_, Error>(&write(&wrong).1, 100), Ok(wrong));
    }

    /// The commands of the store and of the record exchange this text.
    #[test]
    fn the_hash_of_variables_has_a_text() {
        let generation = Generation {
            store: StoreId::from_bytes([0xab; 16]),
            number: GenerationNumber {
                owner: 1,
                sequence: 0x1f,
            },
            hash: Generation::hash_of([0x0c; 32]),
        };
        let text = [
            &"ab".repeat(16),
            ":0000000000000001-000000000000001f:01",
            &"0c".repeat(32),
        ]
        .concat();
        assert_eq!(generation.to_string(), text);
        assert_eq!(text.parse(), Ok(generation));
    }
}
