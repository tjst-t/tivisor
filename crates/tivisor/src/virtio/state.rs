//! The state of a virtio device, for saving and restoring a VM (S-Q9).
//!
//! It is taken while the device is stopped, so no I/O is in flight, and all data and status
//! bytes are in RAM. What the guest can still wait for is in [`VirtioState::rings`].

use super::blk::DiskState;
use super::net::NicState;
use super::registers::{MAX_QUEUES, RegistersState};
use crate::msix::{MAX_VECTORS, MsixVector};
use crate::pci::MAX_FUNCTIONS;
use crate::saved::format::{MAX_LEN, codes, record};
use crate::virtqueue::{MAX_QUEUE_SIZE, QueueState};

/// Everything about a device that is neither in the configuration space nor in RAM.
///
/// The configuration space identifies the kind of the device, so that is not repeated here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VirtioState {
    /// The registers.
    pub registers: RegistersState,
    /// Whether the device configuration has changed while the device was stopped. The driver
    /// does not know it yet, and learns it when the device continues.
    pub config_changed: bool,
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

/// One for each queue, and one for changes of the configuration.
const MAX_SAVED_VECTORS: usize = MAX_QUEUES + 1;
/// Another number would need a new version of the section with the PCI devices.
const _: () = assert!(MAX_SAVED_VECTORS == MAX_VECTORS as usize);

/// No device has more queues than this now. [`VirtioPci::new`](super::pci::VirtioPci::new) checks it.
pub(super) const MOST_QUEUES: usize = 3;

/// The guest decides how many requests are finished but not in the used ring yet. With the largest
/// queues in all functions, they must leave enough of the file for the vCPUs. A device with many more
/// queues needs another limit.
const _: () = {
    const REQUEST_LEN: usize = 6;
    let requests = MAX_FUNCTIONS * MOST_QUEUES * MAX_QUEUE_SIZE as usize;
    assert!(requests * REQUEST_LEN <= MAX_LEN / 2);
};

record!(VirtioState {
    registers: RegistersState,
    config_changed: bool,
    running: bool,
    rings: Vec<Option<QueueState>> [MAX_QUEUES],
    vectors: Vec<MsixVector> [MAX_SAVED_VECTORS],
    backend: BackendState,
});

/// The state that belongs to a kind of device.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum BackendState {
    /// The device has nothing more to save.
    Empty,
    /// Of a disk.
    Disk(DiskState),
    /// Of a network interface.
    Nic(NicState),
}

codes!(BackendState: u16 as "the kind of the state of a virtio device" {
    Empty = 1,
    Disk(state: DiskState) = 2,
    Nic(state: NicState) = 3,
});
