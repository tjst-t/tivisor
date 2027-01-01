//! The device for the UEFI variables, and the thread that asks the process that keeps them (S-S2,
//! D-15).
//!
//! `docs/spec/03-firmware-boot/07-variable-interface.md` describes the device, and
//! `06-variable-service.md` (4 and 5) who waits for whom. Nothing here knows what a variable is: a
//! request of the guest is copied once, its outer length is checked, and the other process does the
//! rest.
//!
//! - `request` decides what to do with a request. It has no state.
//! - `device` has the registers and the phase. Each VM has a new one.
//! - `thread` has the connection. It stays the same after a reset.
//!
//! **Neither the guest nor the other process is trusted.** If the connection fails, the guest gets no
//! answer, and the VM has to end: with an error, the firmware could go on without protection.

mod device;
mod request;
mod thread;

pub use device::VariableDeviceState;
pub(crate) use device::{VariableDevice, Waited};
pub(crate) use thread::add_calls;
pub use thread::{CallError, Notice, RenewError, Variables, VariablesFault};

#[cfg(test)]
pub(crate) mod tests;
