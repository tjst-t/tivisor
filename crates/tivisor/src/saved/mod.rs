//! The state of a VM as data that can be stored.
//!
//! `docs/spec/01-vm-execution/04-saved-state.md` describes the format. RAM is in another file.
//!
//! The data contain secrets of the guest, and nothing in them shows whether somebody has
//! changed them. Encryption and authentication are up to whoever stores them.

use std::fmt;
use std::fs::File;
use std::io::{self, Read};

mod configuration;
mod file;
pub(crate) mod format;
// Miri has no shared memory files.
#[cfg(not(miri))]
mod ram;
#[cfg(test)]
mod tests;

pub use configuration::{Configuration, CpuidEntry, DeviceKind, DeviceSlot, VcpuConfiguration};
pub use format::{FormatError, ItemError};
#[cfg(not(miri))]
pub use ram::RamFileError;

use file::Target;
use format::{HEADER_LEN, Header, decode, encode, sections};

/// Connects a saved state with the file of its RAM. It is different each time a VM is saved.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct SavedId(pub(crate) [u8; 16]);

impl SavedId {
    /// Creates a random ID.
    pub fn random() -> io::Result<Self> {
        random_id().map(Self)
    }
}

/// Returns bytes that nobody has got before.
pub(crate) fn random_id() -> io::Result<[u8; 16]> {
    let mut id = [0; 16];
    loop {
        // SAFETY: the kernel writes at most `id.len()` bytes to `id`.
        let len = unsafe { libc::getrandom(id.as_mut_ptr().cast(), id.len(), 0) };
        // So few bytes are never only a part of the request.
        if usize::try_from(len) == Ok(id.len()) {
            return Ok(id);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

impl fmt::Display for SavedId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}

impl fmt::Debug for SavedId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SavedId({self})")
    }
}

/// Which definition of a machine the VM has. It decides what the guest finds where, so it
/// never changes for a VM (S-G5, D-13).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum MachineVersion {
    /// The first version of the machine for direct boot of Linux.
    DirectBoot1,
}

/// Gives each machine its type and its version. It does not compile if one is missing.
macro_rules! machines {
    ($($machine:ident = $kind:literal, version $version:literal);+ $(;)?) => {
        impl MachineVersion {
            /// The type and the version.
            fn numbers(self) -> (u16, u16) {
                match self {
                    $(Self::$machine => ($kind, $version)),+
                }
            }

            #[deny(unreachable_patterns)]
            fn from_numbers(kind: u16, version: u16) -> Option<Self> {
                match (kind, version) {
                    $(($kind, $version) => Some(Self::$machine),)+
                    _ => None,
                }
            }
        }
    };
}

// The document has the same list.
machines! {
    DirectBoot1 = 1, version 1;
}

impl MachineVersion {
    /// Finds what no VM with this machine can have. The text names what is wrong.
    fn check(self, configuration: &Configuration) -> Result<(), &'static str> {
        let addresses = &configuration.addresses;
        let possible = match self {
            Self::DirectBoot1 => addresses.is_direct_boot(),
        };
        possible
            .then_some(())
            .ok_or("the address ranges for this type of machine")
    }
}

/// Everything about a stopped VM except for its RAM.
#[derive(Debug, Clone, PartialEq)]
pub struct SavedState {
    /// The file with the RAM has the same.
    pub id: SavedId,
    /// The definition of the machine.
    pub machine: MachineVersion,
    /// The state itself.
    pub contents: Contents,
}

/// The parts of a [`SavedState`]. Each is one section in the data.
#[derive(Debug, Clone, PartialEq)]
pub struct Contents {
    /// What never changes while the VM exists.
    pub configuration: Configuration,
}

// The document has the same list, and says what to do when it changes. Numbers of types are never
// used again for something else.
sections!(Contents {
    configuration: Configuration = 1, version 1;
});

/// Why a [`SavedState`] could not be read or written.
#[derive(Debug)]
pub enum SavedStateError {
    /// The file could not be read or written.
    Io(io::Error),
    /// The data are wrong.
    Format(FormatError),
}

impl fmt::Display for SavedStateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "cannot access the saved state: {e}"),
            Self::Format(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for SavedStateError {}

impl From<io::Error> for SavedStateError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<FormatError> for SavedStateError {
    fn from(e: FormatError) -> Self {
        Self::Format(e)
    }
}

impl SavedState {
    /// Returns the data. Fails if they would not be accepted by [`Self::from_bytes`].
    pub fn to_bytes(&self) -> Result<Vec<u8>, FormatError> {
        let Self {
            id,
            machine,
            contents,
        } = self;
        let header = Header {
            machine: *machine,
            id: *id,
        };
        let data = encode(&header, contents)?;
        self.check()?;
        Ok(data)
    }

    /// Checks data that may come from anywhere. They must not have anything before or after
    /// the state.
    pub fn from_bytes(data: &[u8]) -> Result<Self, FormatError> {
        let (Header { machine, id }, contents) = decode(data)?;
        let state = Self {
            id,
            machine,
            contents,
        };
        state.check()?;
        Ok(state)
    }

    /// Checks what needs more than one section, or the header.
    fn check(&self) -> Result<(), FormatError> {
        let checked = self.machine.check(&self.contents.configuration);
        checked.map_err(|item| FormatError::Section {
            section: "configuration",
            error: ItemError::Value(item),
        })
    }

    /// Replaces the content of `file` by the data, and returns when they are on the disk.
    ///
    /// The data contain secrets of the guest, so only the owner should have access to the file.
    /// After creating it, the caller also has to wait until its name is on the disk. After a
    /// failure, the caller has to delete the file: it can contain a part of the secrets, or even
    /// a complete state that was not on the disk yet.
    pub fn write_to(&self, file: &File) -> Result<(), SavedStateError> {
        self.store_in(file)
    }

    fn store_in(&self, target: &impl Target) -> Result<(), SavedStateError> {
        let data = self.to_bytes()?;
        target.set_len(0)?;
        target.store(&data, 0)?;
        target.sync()?;
        Ok(())
    }

    /// Reads and checks a state that is everything until the end of `input`.
    pub fn read_from(mut input: impl Read) -> Result<Self, SavedStateError> {
        /// The length in the header can be wrong, so memory is only allocated for this much
        /// more than was already there.
        const STEP: usize = 512 << 10;

        let mut data = vec![0; HEADER_LEN];
        input.read_exact(&mut data).map_err(|e| match e.kind() {
            io::ErrorKind::UnexpectedEof => FormatError::Truncated.into(),
            _ => SavedStateError::Io(e),
        })?;
        let start = data.first_chunk().ok_or(FormatError::Truncated)?;
        let (_, len) = Header::read(start)?;
        while data.len() < len {
            let step = STEP.min(len - data.len());
            data.reserve_exact(step);
            if input.by_ref().take(step as u64).read_to_end(&mut data)? < step {
                return Err(FormatError::Truncated.into());
            }
        }
        if input.take(1).read_to_end(&mut Vec::new())? != 0 {
            return Err(FormatError::ExtraData.into());
        }
        Ok(Self::from_bytes(&data)?)
    }
}
