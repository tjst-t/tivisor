//! The record and its bytes.

use std::fmt;
use std::str::FromStr;

use super::StoreError;
use crate::saved::format::{Item, codes, crc32, read_all, record};
use crate::saved::random_id;
use crate::saved::{ItemError, SavedId};

const MAGIC: [u8; 8] = *b"TVOWNER\0";
/// Changes whenever anything in the format changes.
const VERSION: u32 = 2;
/// Magic number and version.
const HEADER_LEN: usize = 12;
const CHECKSUM_LEN: usize = 4;
/// No record is longer. A reader never needs more memory for the data.
pub(super) const MAX_LEN: usize = 1024;

const MAX_HOST_LEN: usize = 255;
const MAX_HASH_LEN: usize = 64;

/// Why data are not a record that this version can use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RecordError {
    /// The magic number is missing.
    NotRecord,
    /// The format has another version.
    Version {
        /// The version in the data.
        found: u32,
        /// The only version that can be read.
        supported: u32,
    },
    /// The data are longer than any record.
    TooLong,
    /// The data were damaged, or are not complete.
    Checksum,
    /// The content is wrong.
    Content(ItemError),
}

impl fmt::Display for RecordError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotRecord => write!(f, "this is not an ownership record of TiVisor"),
            Self::Version { found, supported } => write!(
                f,
                "the ownership record has version {found} of the format, but only version \
                 {supported} is supported"
            ),
            Self::TooLong => write!(f, "the ownership record is longer than {MAX_LEN} bytes"),
            Self::Checksum => write!(f, "the ownership record is damaged: its checksum is wrong"),
            Self::Content(error) => write!(f, "the ownership record {error}"),
        }
    }
}

impl std::error::Error for RecordError {}

/// Distinguishes a record from all that were there before, and from all that somebody else tried
/// to write. Each new record has another one, also if the contents are the same.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Revision([u8; 16]);

impl fmt::Display for Revision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}

impl fmt::Debug for Revision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Revision({self})")
    }
}

impl FromStr for Revision {
    type Err = TextError;

    /// Only accepts what [`Display`](fmt::Display) writes.
    fn from_str(text: &str) -> Result<Self, TextError> {
        let bytes = from_hex(text).ok_or(TextError::Revision)?;
        bytes.try_into().map(Self).map_err(|_| TextError::Revision)
    }
}

/// Why a text is not what a command has shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextError {
    /// It should be a [`Revision`].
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
                "a generation has the form 0000000000000001-0000000000000001:01..., with 66 digits \
                 after the colon, which are 0 to 9 and a to f"
            ),
        }
    }
}

impl std::error::Error for TextError {}

/// Only with small letters, so that each value has one text.
fn from_hex(text: &str) -> Option<Vec<u8>> {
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

/// The contents with their revision. Its contents never change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    revision: [u8; 16],
    contents: Contents,
}

record!(Record {
    revision: [u8; 16],
    contents: Contents,
});

/// What a record says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Contents {
    /// Who may run the VM.
    pub owner: Owner,
    /// The current state of the UEFI variables and the TPM.
    pub generations: Generations,
    /// Whether the VM was stopped properly.
    pub usage: Usage,
    /// The VM Generation ID (S-A7).
    pub generation_id: [u8; 16],
    /// What was set back to an earlier state since the VM ran. The next start tells the guest.
    pub rollback: Option<Rollback>,
    /// The saved data with the last state of the VM, which has not continued since. Only these data
    /// fit to its disks, and a start without them loses what was in its memory. Always `None` while
    /// the VM is in use.
    pub saved_state: Option<SavedId>,
}

record!(Contents {
    owner: Owner,
    generations: Generations,
    usage: Usage,
    generation_id: [u8; 16],
    rollback: Option<Rollback>,
    saved_state: Option<SavedId>,
} check Contents::check);

impl Contents {
    /// For a VM that has never run. `variables` were prepared for it, if it keeps its UEFI variables.
    ///
    /// The number of the owner is that of the variables. With a smaller one, a store that was used
    /// before could not be used any more.
    pub fn of_new_vm(host: HostId, generation_id: [u8; 16], variables: Option<Generation>) -> Self {
        let number = variables.as_ref().map_or(1, |v| v.number.owner);
        Self {
            owner: Owner { host, number },
            generations: Generations {
                variables,
                tpm: None,
            },
            usage: Usage::Stopped,
            generation_id,
            rollback: None,
            saved_state: None,
        }
    }

    fn check(&self) -> Result<(), &'static str> {
        let newest = self.owner.number;
        let mut generations = self.generations.iter();
        if generations.any(|generation| generation.number.owner > newest) {
            return Err("a generation of a later owner");
        }
        if self.usage == Usage::InUse && self.saved_state.is_some() {
            return Err("a saved state of a VM that is in use");
        }
        Ok(())
    }
}

/// The host that may run the VM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Owner {
    /// The host.
    pub host: HostId,
    /// Increases whenever the owner changes. The first is 1.
    pub number: u64,
}

record!(Owner { host: HostId, number: u64 } check |owner: &Owner| {
    if owner.number == 0 { Err("the number of the owner is 0") } else { Ok(()) }
});

/// The name of a host. TiVisor only compares it.
#[derive(Clone, PartialEq, Eq)]
pub struct HostId {
    bytes: Vec<u8>,
}

record!(HostId { bytes: Vec<u8> [MAX_HOST_LEN] } check |host: &HostId| {
    if host.bytes.is_empty() { Err("the host has no name") } else { Ok(()) }
});

impl HostId {
    /// `None` unless there are 1 to 255 bytes.
    pub fn new(bytes: &[u8]) -> Option<Self> {
        (1..=MAX_HOST_LEN).contains(&bytes.len()).then(|| Self {
            bytes: bytes.to_vec(),
        })
    }

    /// The name.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }
}

impl fmt::Display for HostId {
    /// The name can contain anything, so it is printed with quotes and without control characters.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "\"{}\"", self.bytes.escape_ascii())
    }
}

impl fmt::Debug for HostId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "HostId({self})")
    }
}

/// The state of what the VM keeps outside of its disks. `None` for what has no state.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Generations {
    /// The UEFI variables.
    pub variables: Option<Generation>,
    /// The TPM.
    pub tpm: Option<Generation>,
}

record!(Generations {
    variables: Option<Generation>,
    tpm: Option<Generation>,
});

impl Generations {
    fn iter(&self) -> impl Iterator<Item = &Generation> {
        self.variables.iter().chain(&self.tpm)
    }
}

/// One complete state in a store for variables or a TPM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Generation {
    /// Which one it is.
    pub number: GenerationNumber,
    /// 1 to 64 bytes that change with the content. TiVisor only compares them, so they also have
    /// to change with the method that calculates them.
    pub hash: Vec<u8>,
}

record!(Generation {
    number: GenerationNumber,
    hash: Vec<u8> [MAX_HASH_LEN],
} check |generation: &Generation| {
    if generation.hash.is_empty() { Err("a generation has no hash") } else { Ok(()) }
});

/// The first byte of the hash of a generation of UEFI variables, for SHA-256.
const HASH_SHA256: u8 = 1;
/// That byte and the hash.
const HASH_SHA256_LEN: usize = 33;

impl fmt::Display for Generation {
    /// The number is written like the name of the file with the variables.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let GenerationNumber { owner, sequence } = self.number;
        write!(f, "{owner:016x}-{sequence:016x}:")?;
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
            let (number, hash) = text.split_once(':')?;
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
            let is_known = hash.len() == HASH_SHA256_LEN && hash.first() == Some(&HASH_SHA256);
            is_known.then_some(Self { number, hash })
        };
        parse().ok_or(TextError::Generation)
    }
}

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

record!(GenerationNumber { owner: u64, sequence: u64 } check |number: &GenerationNumber| {
    if number.owner == 0 { Err("a generation without an owner") } else { Ok(()) }
});

/// Whether the VM was stopped properly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Usage {
    /// The VM runs, or it ended without being stopped. The record cannot tell which.
    InUse,
    /// The VM was stopped, and the generations are the last ones.
    Stopped,
}

codes!(Usage: u8 as "the usage" { InUse = 1, Stopped = 2 });

/// What was set back to an earlier state. At least one of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rollback {
    disk: bool,
    variables: bool,
    tpm: bool,
}

record!(Rollback { disk: bool, variables: bool, tpm: bool } check |rollback: &Rollback| {
    let Rollback { disk, variables, tpm } = *rollback;
    if disk || variables || tpm { Ok(()) } else { Err("a rollback of nothing") }
});

impl Rollback {
    /// Everything, for example because the VM continues from a snapshot.
    pub const ALL: Self = Self {
        disk: true,
        variables: true,
        tpm: true,
    };

    /// `None` if nothing was set back.
    pub const fn new(disk: bool, variables: bool, tpm: bool) -> Option<Self> {
        let rollback = Self {
            disk,
            variables,
            tpm,
        };
        if disk || variables || tpm {
            Some(rollback)
        } else {
            None
        }
    }

    /// At least one of the disks.
    pub fn disk(self) -> bool {
        self.disk
    }

    /// The UEFI variables.
    pub fn variables(self) -> bool {
        self.variables
    }

    /// The TPM.
    pub fn tpm(self) -> bool {
        self.tpm
    }

    /// What at least one of them has.
    pub fn and(self, other: Self) -> Self {
        Self {
            disk: self.disk || other.disk,
            variables: self.variables || other.variables,
            tpm: self.tpm || other.tpm,
        }
    }
}

impl Record {
    /// Gives the contents a new revision. Fails if no record can have them.
    pub fn new(contents: Contents) -> Result<Self, StoreError> {
        let revision = random_id()?;
        let record = Self { revision, contents };
        record.to_bytes()?;
        Ok(record)
    }

    /// Keeps the revision, which is always a mistake. Tests check that it is noticed.
    pub(super) fn with_contents(&self, contents: Contents) -> Self {
        let revision = self.revision;
        Self { revision, contents }
    }

    /// The revision.
    pub fn revision(&self) -> Revision {
        Revision(self.revision)
    }

    /// The contents.
    pub fn contents(&self) -> &Contents {
        &self.contents
    }

    /// Returns the data. [`Self::from_bytes`] accepts them.
    pub fn to_bytes(&self) -> Result<Vec<u8>, RecordError> {
        let mut data = Vec::with_capacity(MAX_LEN);
        data.extend(MAGIC);
        data.extend(VERSION.to_le_bytes());
        self.write(&mut data).map_err(RecordError::Content)?;
        data.extend(crc32(&data).to_le_bytes());
        Ok(data)
    }

    /// Checks data that may come from anywhere. They must not have anything before or after the
    /// record.
    pub fn from_bytes(data: &[u8]) -> Result<Self, RecordError> {
        let header = data.first_chunk::<HEADER_LEN>();
        let [magic @ .., v0, v1, v2, v3] = header.ok_or(RecordError::NotRecord)?;
        if *magic != MAGIC {
            return Err(RecordError::NotRecord);
        }
        // Before everything that another version could do differently.
        let version = u32::from_le_bytes([*v0, *v1, *v2, *v3]);
        if version != VERSION {
            return Err(RecordError::Version {
                found: version,
                supported: VERSION,
            });
        }
        if data.len() > MAX_LEN {
            return Err(RecordError::TooLong);
        }
        let (rest, checksum) = data
            .split_last_chunk::<CHECKSUM_LEN>()
            .ok_or(RecordError::Checksum)?;
        // With less than a header and a checksum, the checksum overlaps the header.
        let content = rest.get(HEADER_LEN..).ok_or(RecordError::Checksum)?;
        if crc32(rest) != u32::from_le_bytes(*checksum) {
            return Err(RecordError::Checksum);
        }
        // The lists are only bytes, so they never need more than the data.
        read_all(content, MAX_LEN).map_err(RecordError::Content)
    }
}

impl From<ItemError> for RecordError {
    fn from(e: ItemError) -> Self {
        Self::Content(e)
    }
}
