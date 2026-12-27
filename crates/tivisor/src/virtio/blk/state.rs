//! What a saved VM keeps of a disk (S-J3, S-Q9).
//!
//! The properties that the guest sees are in the saved device configuration and in the offered
//! features, so they are not repeated here. The content of the disk is not saved, only what
//! recognizes it ([`DiskContent`]), and nothing here changes it.

use std::io;

use super::super::RegistersState;
use super::content::count_different;
use super::pool::Buffer;
use super::{Disk, DiskContent, ID_LEN, SECTOR, feature};
use crate::device_state::InvalidState;
use crate::pci::{DeviceNotRestored, Property};
use crate::pci_state::RecordedContent;
use crate::saved::format::record;

/// The state of a disk that is neither in the registers, nor in the queues, nor in RAM.
///
/// Requests are not here: those that have ended or go back are in the queues, and their data and
/// status bytes are in RAM (D-35).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskState {
    /// The identifier that the guest can read ([`DiskOptions::id`](super::DiskOptions::id)).
    pub id: Vec<u8>,
    /// The error number of the first flush that failed. Every later flush fails too, so this
    /// must not be lost.
    pub flush_error: Option<u32>,
    /// Recognizes the content.
    pub content: Box<DiskContent>,
}

record!(DiskState {
    id: Vec<u8> [ID_LEN],
    flush_error: Option<u32>,
    content: Box<DiskContent>,
});

/// For errors.
const DEVICE: &str = "disk";

/// The largest error number of Linux.
const MAX_ERROR: u32 = 4095;

/// Why a flush has failed.
#[derive(Debug)]
pub(super) struct FlushError {
    number: u32,
    text: String,
}

impl FlushError {
    pub(super) fn new(error: &io::Error) -> Self {
        // The host always gives a number.
        let number = error.raw_os_error().unwrap_or(libc::EIO);
        Self {
            number: number.unsigned_abs(),
            text: error.to_string(),
        }
    }

    pub(super) fn text(&self) -> &str {
        &self.text
    }
}

/// What the guest sees of a disk, except for the identifier.
#[derive(Debug, PartialEq, Eq)]
struct Visible {
    /// Bytes.
    size: u128,
    logical_block: u32,
    /// The exponent and the number of logical blocks.
    physical_block: (u8, u16),
    /// In logical blocks.
    optimal_io: u32,
    read_only: bool,
    discard: bool,
}

impl Visible {
    /// `None` if the configuration is too short.
    fn new(features: u64, config: &[u8]) -> Option<Self> {
        let number = |at| Some(u32::from_le_bytes(*config.get(at..)?.first_chunk()?));
        let sectors = u64::from_le_bytes(*config.first_chunk()?);
        Some(Self {
            size: u128::from(sectors) * u128::from(SECTOR),
            logical_block: number(20)?,
            physical_block: (
                *config.get(24)?,
                u16::from_le_bytes(*config.get(26..)?.first_chunk()?),
            ),
            optimal_io: number(28)?,
            read_only: features & feature::READ_ONLY != 0,
            discard: features & feature::DISCARD != 0,
        })
    }
}

fn differs(
    property: Property,
    saved: impl ToString,
    disk: impl ToString,
) -> Result<(), DeviceNotRestored> {
    DeviceNotRestored::check_same(DEVICE, property, saved, disk)
}

impl Disk {
    pub(super) fn state(&self) -> DiskState {
        DiskState {
            id: self.0.options.id.as_bytes().to_vec(),
            flush_error: self.0.flush_error.get().map(|error| error.number),
            content: Box::new(self.0.writes().state(self.size(), self.0.loses_discarded())),
        }
    }

    /// Whether this is the disk that the guest knows. It has already read the properties and
    /// does not ask again, so all of them must be the same.
    ///
    /// What the host needs for direct I/O can be different. [`Disk::new`] has compared that with
    /// the logical block, and the buffers of the threads do the rest.
    pub(super) fn check_state(
        &self,
        registers: &RegistersState,
        state: &DiskState,
    ) -> Result<(), DeviceNotRestored> {
        // Names all fields, so that none can be forgotten.
        let DiskState {
            id,
            flush_error,
            content,
        } = state;
        let wrong = |item| InvalidState {
            device: DEVICE,
            item,
        };
        let description = self.description();
        let config = &registers.config;
        // Read once, because the disk can grow at any time.
        let own_config = self.config(registers.offered_features);
        let own = Visible::new(description.features, &own_config);
        let own = own.expect("the configuration of a disk has all of it");
        let saved = Visible::new(registers.offered_features, config);
        let saved = saved.ok_or(wrong("the size of the device configuration"))?;

        let bytes = |size: &dyn std::fmt::Display| format!("{size} bytes");
        differs(Property::Size, bytes(&saved.size), bytes(&own.size))?;
        differs(
            Property::LogicalBlock,
            bytes(&saved.logical_block),
            bytes(&own.logical_block),
        )?;
        let physical = |v: &Visible| {
            let (exponent, count) = v.physical_block;
            format!("{count} logical blocks (2 to the power of {exponent})")
        };
        differs(Property::PhysicalBlock, physical(&saved), physical(&own))?;
        let optimal = |v: &Visible| format!("{} logical blocks", v.optimal_io);
        differs(Property::OptimalIo, optimal(&saved), optimal(&own))?;
        let access = |v: &Visible| if v.read_only { "read-only" } else { "writable" };
        differs(Property::Access, access(&saved), access(&own))?;
        let discard = |v: &Visible| if v.discard { "enabled" } else { "disabled" };
        differs(Property::Discard, discard(&saved), discard(&own))?;
        let text = |id: &[u8]| format!("\"{}\"", id.escape_ascii());
        let own_id = self.0.options.id.as_bytes();
        differs(Property::Identifier, text(id), text(own_id))?;
        InvalidState::check(
            DEVICE,
            &[
                (
                    // The limits, and what is always 0.
                    *config == own_config,
                    "the device configuration",
                ),
                (
                    // Such a disk is never flushed.
                    flush_error.is_none_or(|e| (1..=MAX_ERROR).contains(&e) && !own.read_only),
                    "the error of a flush",
                ),
                (
                    // The size is the same, and at most 2^64 bytes.
                    content.fits(own.size as u64),
                    "the place of a block",
                ),
            ],
        )?;
        Ok(())
    }

    /// Whether the disk still has what the saved VM has recorded. Only reads. [`Self::check_state`]
    /// has accepted the state.
    pub(super) fn check_content(
        &self,
        state: &DiskState,
    ) -> Result<RecordedContent, DeviceNotRestored> {
        let saved = &state.content;
        let mut read = |position, buffer: &mut [u8]| self.0.read_content(position, buffer);
        let different = count_different(saved, self.size(), &mut Buffer::new(), &mut read);
        let different = different.map_err(|e| DeviceNotRestored::ContentNotRead(e.to_string()))?;
        if different != 0 {
            return Err(DeviceNotRestored::OtherContent {
                compared: saved.blocks.len(),
                different,
                flush_had_failed: state.flush_error.is_some(),
            });
        }
        Ok(saved.recorded())
    }

    /// Continues with an error that was checked. From now on, the disk never forgets it, for
    /// example because of a reset of the VM before the first request.
    pub(super) fn set_flush_error(&self, number: u32) {
        let error = io::Error::from_raw_os_error(number.cast_signed());
        // If there is an error of this host already, it says the same.
        let _ = self.0.flush_error.set(FlushError::new(&error));
    }
}
