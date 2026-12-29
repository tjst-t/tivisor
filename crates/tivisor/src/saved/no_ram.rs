//! Stands for the file of the RAM in Miri, which has no shared memory files. No test there saves
//! a whole VM.

use std::fmt;
use std::fs::File;
use std::io;

use super::SavedId;
use crate::address_map::AddressMap;
use crate::memory::{CheckedAllocation, GuestMemory, RamStatus};

/// Why the RAM was not written or read.
#[derive(Debug)]
#[non_exhaustive]
pub enum RamFileError {
    /// There is no such file.
    Io(io::Error),
    /// The operation was canceled.
    Canceled,
    /// The file belongs to another saved state.
    OtherState {
        /// The ID in the file.
        found: SavedId,
        /// The ID in the state.
        expected: SavedId,
    },
    /// The file has the wrong length.
    Length {
        /// Its length.
        found: u64,
        /// The length for the RAM of this VM.
        expected: u64,
    },
}

impl fmt::Display for RamFileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "cannot access the file with the RAM: {e}"),
            Self::Canceled => write!(f, "copying the RAM was canceled"),
            Self::OtherState { .. } | Self::Length { .. } => write!(f, "this never happens"),
        }
    }
}

impl std::error::Error for RamFileError {}

pub(super) fn check_ram(_: &AddressMap, _: SavedId, _: &File) -> Result<(), RamFileError> {
    Err(RamFileError::Io(io::ErrorKind::Unsupported.into()))
}

pub(crate) fn read_ram(
    _: GuestMemory,
    _: &CheckedAllocation<'_>,
    _: SavedId,
    _: &File,
    _: &dyn Fn() -> bool,
) -> Result<(GuestMemory, RamStatus), RamFileError> {
    Err(RamFileError::Io(io::ErrorKind::Unsupported.into()))
}

pub(crate) fn write_ram(
    _: &GuestMemory,
    _: SavedId,
    _: &File,
    _: &dyn Fn() -> bool,
    _: &dyn Fn(u64),
) -> Result<(), RamFileError> {
    Err(RamFileError::Io(io::ErrorKind::Unsupported.into()))
}
