//! The variables, and the bytes of a file with all of them (6.1 and 11).
//!
//! The files are not trusted. Every length and count is compared with its limit before memory is
//! allocated for it.

use std::fmt;

use tivisor_common::codec::{Error, Item, read_all};
use tivisor_common::generation::{Generation, GenerationNumber, StoreId};
use tivisor_common::sha256::sha256;
use tivisor_common::{codes, record};

const MAGIC: [u8; 8] = *b"TVUEFIV\0";
/// Changes whenever anything in the format changes.
const VERSION: u32 = 1;
/// Magic number and version.
const HEADER_LEN: usize = 12;
const HASH_LEN: usize = 32;
/// Everything in a file except the variables. The longest text and the longest hash need less.
const MAX_REST: usize = 4 << 10;
/// No file is longer.
pub const MAX_LEN: usize = (Limits::MAX.key_bytes + Limits::MAX.other_bytes) as usize + MAX_REST;

/// The longest [`About::note`] in bytes.
pub const MAX_NOTE: usize = 1024;
/// The longest name and value of one variable together, in bytes. The name counts with the zero at its
/// end, as in a request of the guest. The guest could not read a longer one
/// (07-variable-interface.md, 3.1).
pub const MAX_VARIABLE: usize = 65_460;

/// PK, KEK, db and dbx.
const KEYS: usize = 4;
const MAX_COUNT: usize = KEYS + Limits::MAX.other_count as usize;
/// How much memory the lists of a file can need.
const MEMORY: usize = MAX_LEN + MAX_COUNT * size_of::<Variable>();

/// All variables that stay when the VM is off, with the settings of the store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Content {
    /// The settings.
    pub settings: Settings,
    /// Ordered by GUID and name, so that the same variables always have the same bytes.
    pub variables: Vec<Variable>,
}

record!(Error; Content {
    settings: Settings,
    variables: Vec<Variable> [MAX_COUNT],
} check Content::check);

impl Content {
    fn check(&self) -> Result<(), &'static str> {
        let id = |variable: &Variable| (variable.guid, variable.name.clone());
        if !self.variables.is_sorted_by(|a, b| id(a) < id(b)) {
            return Err("variables in the wrong order");
        }
        let limits = &self.settings.limits;
        let (keys, others): (Vec<_>, Vec<_>) = self.variables.iter().partition(|v| v.is_key());
        let len = |variables: &[&Variable]| variables.iter().map(|v| v.stored_len()).sum::<usize>();
        if len(&keys) > limits.key_bytes as usize {
            return Err("the size of the keys");
        }
        if len(&others) > limits.other_bytes as usize {
            return Err("the size of the variables");
        }
        if others.len() > limits.other_count as usize {
            return Err("the number of variables");
        }
        Ok(())
    }
}

/// What the administrator decides, and not the guest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    /// Whether the firmware may use Secure Boot.
    pub secure_boot: bool,
    /// How much the guest can store.
    pub limits: Limits,
}

record!(Error; Settings { secure_boot: bool, limits: Limits });

/// How much the guest can store. Bytes are those in the file, so the name and everything else that
/// belongs to a variable counts too.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// PK, KEK, db and dbx together.
    pub key_bytes: u32,
    /// All other variables together.
    pub other_bytes: u32,
    /// Their number.
    pub other_count: u32,
    /// As [`Self::other_bytes`], but for what the operating system writes. The rest is for the
    /// firmware.
    pub runtime_bytes: u32,
    /// As [`Self::other_count`], in the same way.
    pub runtime_count: u32,
}

record!(Error; Limits {
    key_bytes: u32,
    other_bytes: u32,
    other_count: u32,
    runtime_bytes: u32,
    runtime_count: u32,
} check |limits: &Limits| {
    let max = Limits::MAX;
    let is_possible = limits.key_bytes <= max.key_bytes
        && limits.other_bytes <= max.other_bytes
        && limits.other_count <= max.other_count
        && limits.runtime_bytes <= limits.other_bytes
        && limits.runtime_count <= limits.other_count;
    if is_possible { Ok(()) } else { Err("a limit") }
});

impl Limits {
    /// The largest ones, which are also the usual ones.
    pub const MAX: Self = Self {
        key_bytes: 128 << 10,
        other_bytes: 384 << 10,
        other_count: 1024,
        runtime_bytes: 320 << 10,
        runtime_count: 896,
    };
}

/// One variable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Variable {
    /// Who defines the name, in the order of the bytes in memory.
    pub guid: [u8; 16],
    /// UTF-16, without the zero at the end. The guest chooses it, so it can have any other value.
    pub name: Vec<u16>,
    /// The attributes of UEFI.
    pub attributes: u32,
    /// At least one byte. UEFI has no empty variables.
    pub value: Vec<u8>,
    /// When the last signed change was made, according to its signature.
    pub time: Option<Time>,
    /// The hash that identifies who has signed the first change.
    pub signer: Option<[u8; 32]>,
}

record!(Error; Variable {
    guid: [u8; 16],
    name: Vec<u16> [MAX_VARIABLE / 2],
    attributes: u32,
    value: Vec<u8> [MAX_VARIABLE],
    time: Option<Time>,
    signer: Option<[u8; 32]>,
} check Variable::check);

impl Variable {
    /// It stays when the VM is off. Everything in a store has this attribute.
    pub const NON_VOLATILE: u32 = 0x01;
    /// The firmware can read it before the operating system runs.
    pub const BOOT_SERVICE_ACCESS: u32 = 0x02;
    /// The operating system can read it too.
    pub const RUNTIME_ACCESS: u32 = 0x04;
    /// It describes an error of the hardware.
    pub const HARDWARE_ERROR_RECORD: u32 = 0x08;
    /// Changes need a signature with a time.
    pub const TIME_BASED_AUTHENTICATED: u32 = 0x20;

    /// How many bytes of the [`Limits`] it uses.
    pub fn stored_len(&self) -> usize {
        let time = self.time.map_or(0, |_| <Time as Item<Error>>::MIN_LEN);
        let signer = self.signer.map_or(0, |signer| signer.len());
        // What does not depend on the variable: lengths and flags.
        let fixed = <Self as Item<Error>>::MIN_LEN;
        fixed + 2 * self.name.len() + self.value.len() + time + signer
    }

    /// PK, KEK, db and dbx have limits of their own.
    pub fn is_key(&self) -> bool {
        /// 8be4df61-93ca-11d2-aa0d-00e098032b8c
        const GLOBAL: [u8; 16] = [
            0x61, 0xdf, 0xe4, 0x8b, 0xca, 0x93, 0xd2, 0x11, 0xaa, 0x0d, 0x00, 0xe0, 0x98, 0x03,
            0x2b, 0x8c,
        ];
        /// d719b2cb-3d3a-4596-a3bc-dad00e67656f
        const SECURITY: [u8; 16] = [
            0xcb, 0xb2, 0x19, 0xd7, 0x3a, 0x3d, 0x96, 0x45, 0xa3, 0xbc, 0xda, 0xd0, 0x0e, 0x67,
            0x65, 0x6f,
        ];
        let keys: [&str; 2] = match self.guid {
            GLOBAL => ["PK", "KEK"],
            SECURITY => ["db", "dbx"],
            _ => return false,
        };
        keys.iter()
            .any(|key| key.encode_utf16().eq(self.name.iter().copied()))
    }

    fn check(&self) -> Result<(), &'static str> {
        const KNOWN: u32 = Variable::NON_VOLATILE
            | Variable::BOOT_SERVICE_ACCESS
            | Variable::RUNTIME_ACCESS
            | Variable::HARDWARE_ERROR_RECORD
            | Variable::TIME_BASED_AUTHENTICATED;
        let has = |attribute| self.attributes & attribute != 0;
        if self.name.is_empty() || self.name.contains(&0) {
            return Err("the name of a variable");
        }
        if self.value.is_empty() || 2 * (self.name.len() + 1) + self.value.len() > MAX_VARIABLE {
            return Err("the length of a variable");
        }
        if !has(Self::NON_VOLATILE)
            || has(!KNOWN)
            || has(Self::RUNTIME_ACCESS) && !has(Self::BOOT_SERVICE_ACCESS)
        {
            return Err("the attributes of a variable");
        }
        let is_signed = self.time.is_some() || self.signer.is_some();
        if is_signed && !has(Self::TIME_BASED_AUTHENTICATED) {
            return Err("the signature of a variable without signatures");
        }
        Ok(())
    }
}

/// The time of a signed change, in UTC. Later ones are greater.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[allow(missing_docs)]
pub struct Time {
    // The order of the fields decides the order of the values.
    pub year: u16,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
}

record!(Error; Time {
    year: u16,
    month: u8,
    day: u8,
    hour: u8,
    minute: u8,
    second: u8,
} check |time: &Time| {
    let Time { year, month, day, hour, minute, second } = *time;
    let is_possible = (1900..=9999).contains(&year)
        && (1..=12).contains(&month)
        && (1..=31).contains(&day)
        && hour < 24
        && minute < 60
        && second < 60;
    if is_possible { Ok(()) } else { Err("the time of a signature") }
});

/// Why a generation exists.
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

/// Where the content of a generation comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct About {
    /// Why it exists.
    pub reason: Reason,
    /// What the administrator has written about it. No control characters.
    pub note: String,
    /// The generation before it, or the one in the saved data.
    pub source: Option<Generation>,
}

/// The items before the content, in the order of the bytes.
struct Start {
    store: StoreId,
    number: GenerationNumber,
    reason: Reason,
    note: Vec<u8>,
    source: Option<Generation>,
}

record!(Error; Start {
    store: StoreId,
    number: GenerationNumber,
    reason: Reason,
    note: Vec<u8> [MAX_NOTE],
    source: Option<Generation>,
} check |start: &Start| {
    let note = str::from_utf8(&start.note);
    let is_text = note.is_ok_and(|note| !note.contains(char::is_control));
    if is_text { Ok(()) } else { Err("the text about a generation") }
});

/// Everything in a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Stored {
    /// Made from all bytes of the file. The hash depends on the store and the number too.
    pub(crate) generation: Generation,
    pub(crate) about: About,
    pub(crate) content: Content,
}

impl Stored {
    /// Creates a generation, and returns the bytes for its file. [`Self::from_bytes`] accepts them.
    pub(crate) fn to_file(
        store: StoreId,
        number: GenerationNumber,
        about: &About,
        content: &Content,
    ) -> Result<(Generation, Vec<u8>), Error> {
        let About {
            reason,
            note,
            source,
        } = about.clone();
        let start = Start {
            store,
            number,
            reason,
            note: note.into(),
            source,
        };
        let mut data = Vec::new();
        data.extend(MAGIC);
        data.extend(VERSION.to_le_bytes());
        start.write(&mut data)?;
        content.write(&mut data)?;
        let sha256 = sha256(&data);
        data.extend(sha256);
        let hash = Generation::hash_of(sha256);
        let generation = Generation {
            store,
            number,
            hash,
        };
        Ok((generation, data))
    }

    /// Checks data that may come from anywhere.
    pub(crate) fn from_bytes(data: &[u8]) -> Result<Self, FormatError> {
        let header = data.first_chunk::<HEADER_LEN>();
        let [magic @ .., v0, v1, v2, v3] = header.ok_or(FormatError::NotVariables)?;
        if *magic != MAGIC {
            return Err(FormatError::NotVariables);
        }
        // Before everything that another version could do differently.
        let version = u32::from_le_bytes([*v0, *v1, *v2, *v3]);
        if version != VERSION {
            return Err(FormatError::Version(version));
        }
        if data.len() > MAX_LEN {
            return Err(FormatError::TooLong);
        }
        let (rest, hash) = data
            .split_last_chunk::<HASH_LEN>()
            .ok_or(FormatError::Hash)?;
        // With less than a header and a hash, the hash overlaps the header.
        let items = rest.get(HEADER_LEN..).ok_or(FormatError::Hash)?;
        if sha256(rest) != *hash {
            return Err(FormatError::Hash);
        }
        let (start, content) =
            read_all::<(Start, Content), _>(items, MEMORY).map_err(FormatError::Content)?;
        let Start {
            store,
            number,
            reason,
            note,
            source,
        } = start;
        let note = String::from_utf8(note).map_err(|_| Error::Value("the text"))?;
        Ok(Self {
            generation: Generation {
                store,
                number,
                hash: Generation::hash_of(*hash),
            },
            about: About {
                reason,
                note,
                source,
            },
            content,
        })
    }
}

/// Why a file has no variables that this version can use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormatError {
    /// The magic number is missing.
    NotVariables,
    /// The format has another version.
    Version(u32),
    /// The file is longer than any correct one.
    TooLong,
    /// The file was damaged, or is not complete.
    Hash,
    /// The content is wrong.
    Content(Error),
}

impl From<Error> for FormatError {
    fn from(e: Error) -> Self {
        Self::Content(e)
    }
}

impl fmt::Display for FormatError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotVariables => write!(f, "it has no UEFI variables of TiVisor"),
            Self::Version(found) => write!(
                f,
                "it has version {found} of the format, but only version {VERSION} is supported"
            ),
            Self::TooLong => write!(f, "it is longer than {MAX_LEN} bytes"),
            Self::Hash => write!(f, "its hash is wrong"),
            Self::Content(e) => write!(f, "{}", Problem(*e)),
        }
    }
}

/// The text of an error of the codec.
pub(crate) struct Problem(pub(crate) Error);

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Error::Truncated => write!(f, "it ends too early"),
            Error::ExtraData => write!(f, "it goes on after its end"),
            Error::TooMany { count, max } => {
                write!(f, "it has a list of {count} items, but {max} are the limit")
            }
            Error::Memory => write!(f, "it needs too much memory"),
            Error::Value(item) => write!(f, "it has an impossible value: {item}"),
        }
    }
}
