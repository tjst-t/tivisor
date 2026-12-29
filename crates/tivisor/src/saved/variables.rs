//! The UEFI variables of a VM, if another process keeps them (7.5 in `06-variable-service.md`).

use std::fmt;

use tivisor_common::generation::Generation;
use tivisor_common::variables::{MAX_SAVED, Phase, Saved};

use super::format::{codes, record};
use crate::firmware::info::Info;
use crate::uefi_variables::VariableDeviceState;

codes!(Phase: u8 as "how far the start of the guest was" {
    Start = 0,
    EndOfDxe = 1,
    ReadyToBoot = 2,
    Runtime = 3,
});

/// What the device had, and what the other process has said about the variables.
///
/// The variables themselves are only for that process. The VMM does not look at them.
#[derive(Clone, PartialEq, Eq)]
pub struct VariablesState {
    /// The information about the image of the firmware ([`Firmware::info`]). The image must be of the
    /// kind that uses the device, and nobody can see that in the image.
    ///
    /// [`Firmware::info`]: crate::firmware::Firmware::info
    pub image_info: Vec<u8>,
    /// The registers.
    pub device: VariableDeviceState,
    /// The generation that the variables had. The ownership record decides with it, and the other
    /// process compares it with [`Self::state`].
    pub generation: Generation,
    /// The state of the other process, in a format of its own.
    pub state: Vec<u8>,
}

record!(VariablesState {
    image_info: Vec<u8> [Info::MAX_LEN],
    device: VariableDeviceState,
    generation: Generation,
    state: Vec<u8> [MAX_SAVED],
} check VariablesState::check);

impl VariablesState {
    fn check(&self) -> Result<(), &'static str> {
        if !self.generation.is_of_variables() {
            return Err("the hash of the generation");
        }
        if self.state.is_empty() {
            return Err("the state of the process that keeps them");
        }
        Ok(())
    }

    /// What the other process has to get before the VM continues.
    pub fn to_load(&self) -> Saved {
        Saved {
            generation: self.generation.clone(),
            phase: self.device.phase,
            state: self.state.clone(),
        }
    }
}

/// The state can have secrets of the guest.
impl fmt::Debug for VariablesState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VariablesState")
            .field("device", &self.device)
            .field("generation", &self.generation)
            .field("state", &format_args!("{} bytes", self.state.len()))
            .finish_non_exhaustive()
    }
}
