//! The state of a virtio device, for saving and restoring a VM (S-Q9).
//!
//! It is taken while the device is stopped, so no I/O is in flight, and all data and status
//! bytes are in RAM. What the guest can still wait for is in [`VirtioState::rings`].

use super::registers::RegistersState;
use crate::msix::MsixVector;
use crate::virtqueue::QueueState;

/// Everything about a device that is neither in the configuration space nor in RAM.
///
/// The configuration space identifies the kind of the device, so that is not repeated here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VirtioState {
    /// The registers.
    pub registers: RegistersState,
    /// Whether the device has begun to use its queues. If the driver has set DRIVER_OK and this
    /// is false, the start still waits, for example for the bus master bit.
    pub running: bool,
    /// The position of each queue. It is there if the device runs and the driver has enabled
    /// the queue. A device that failed does not run (S-Q5).
    pub rings: Vec<Option<QueueState>>,
    /// The table and the pending bits of MSI-X.
    pub vectors: Vec<MsixVector>,
    /// What belongs to the kind of the device.
    pub backend: BackendState,
}

/// The state that belongs to a kind of device.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum BackendState {
    /// The device has nothing more to save.
    Empty,
}
