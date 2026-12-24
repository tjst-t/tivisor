//! Virtio devices on PCI (S-Q1 to S-Q5, D-30, D-35).
//!
//! [`VirtioPci`] contains everything that all devices have in common. What a device does
//! with its requests is a [`Backend`], which knows nothing about PCI, registers or
//! interrupts.
//!
//! # Threads
//!
//! - vCPUs access only the registers. Their lock is held for a moment, never during I/O.
//! - The [`DeviceThread`] processes the queues of all devices in turn. It must not make
//!   system calls that can take forever, so a backend with slow I/O needs threads of its own.
//! - The control thread starts and resets devices (D-28).
//!
//! The last two share the *engine* of a device: its backend and queues. Interrupts are
//! requested only with the lock of the engine. Whoever has stopped the queues under that
//! lock therefore knows that no interrupt follows.
//!
//! The order of the locks is: engine, MSI-X, configuration space, registers. A vCPU never
//! takes the lock of the engine.
//!
//! # Adding a device
//!
//! Implement [`Backend`], and add a constructor like [`VirtioPci::rng`]. The function that
//! builds the backend gets a [`Signal`] and an [`IoTracker`]. Each time the signal is sent,
//! the device thread calls [`Backend::process`] once. [`IoTracker`] sends it when I/O ends,
//! and a [`DataBudget`] sends it when there is room again.

mod in_flight;
mod pci;
mod registers;
mod rng;
#[cfg(test)]
mod tests;
mod thread;

use std::fmt;
use std::io;
use std::sync::Arc;

use crate::pci::SlowOperations;
use crate::virtqueue::{Batch, CompleteError, DataBudget, Queue, Request, Taken, Violation};

pub(crate) use in_flight::IoTracker;
pub use pci::VirtioPci;
pub use thread::DeviceThread;
pub(crate) use thread::Signal;

/// Feature bits that belong to the queues and to this transport.
const INDIRECT_DESCRIPTORS: u64 = 1 << 28;
const EVENT_INDEX: u64 = 1 << 29;
const VERSION_1: u64 = 1 << 32;

/// Most requests that a device processes before others have their turn (S-Q6).
const BATCH: u32 = 64;

/// The fixed properties of a device. The guest sees all of them, so they must stay the same
/// for an existing VM (S-Q1).
#[derive(Debug, Clone)]
pub(crate) struct Description {
    /// The virtio device type.
    pub(crate) device_type: u16,
    /// Base class, subclass and programming interface.
    pub(crate) class: [u8; 3],
    /// Features of this device type. Those of the queues are added.
    pub(crate) features: u64,
    /// Whether a subset of the features is usable. Only the dependencies in the virtio
    /// specification may be checked here (S-Q3).
    pub(crate) accepts_features: fn(u64) -> bool,
    /// The largest size of each queue.
    pub(crate) queue_sizes: Vec<u16>,
    /// The device configuration at first. A device without one has four zeros, because
    /// some drivers refuse an empty one (S-Q2).
    pub(crate) config: Vec<u8>,
}

/// Limits for the requests of a queue, as described at
/// [`QueueOptions`](crate::virtqueue::QueueOptions).
#[derive(Debug, Clone)]
pub(crate) struct QueueLimits {
    pub(crate) max_request: u64,
    pub(crate) budget: Arc<DataBudget>,
}

/// Why a device stopped. Only a reset by the guest makes it work again, with one exception
/// (S-Q5).
#[derive(Debug)]
pub(crate) enum Fault {
    /// The guest broke a rule of the queues.
    Violation(Violation),
    /// The host returned an error that cannot be told to the guest in another way.
    Host(io::Error),
    /// The backend panicked, or returned a request to the wrong queue.
    Bug,
    /// The backend panicked in [`Backend::reset`]. The device does not work any more, also not
    /// after another reset of it.
    ResetFailed,
}

impl From<Violation> for Fault {
    fn from(violation: Violation) -> Self {
        Self::Violation(violation)
    }
}

impl From<CompleteError> for Fault {
    fn from(error: CompleteError) -> Self {
        match error {
            CompleteError::Violation(violation) => Self::Violation(violation),
            CompleteError::UnknownRequest => Self::Bug,
        }
    }
}

impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Violation(v) => write!(f, "the driver broke a rule: {v}"),
            Self::Host(e) => write!(f, "the host returned an error: {e}"),
            Self::Bug => write!(f, "a bug in the VMM"),
            Self::ResetFailed => write!(
                f,
                "a bug in the VMM during the reset of the device, so only a reset of the VM helps"
            ),
        }
    }
}

/// Whether [`Backend::process`] has to be called again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub(crate) enum Turn {
    /// Not before the next signal.
    Finished,
    /// After the other devices had their turn, because the limit of the batch was reached.
    Again,
}

/// What a device does. The calls never overlap.
///
/// Before the kernel gets a request, the backend calls [`IoTracker::begin`]. Requests that
/// wait for anything else, such as a rate limit or a frame, do not count as I/O (S-Q4).
///
/// The end of the VM drops the backend, even if I/O is in flight. The drop must not wait for
/// it (D-37).
///
/// An access to a queue or to the RAM is allowed only in [`Self::process`]. Between the
/// calls the device can be paused, for example while the guest forbids it to access RAM. A
/// backend whose I/O ends at such a time keeps the request, and returns it to the guest in
/// the next call of `process`.
pub(crate) trait Backend: Send {
    /// The limits for a queue that is about to start.
    fn queue_limits(&self, index: usize) -> QueueLimits;

    /// Prepares for the features that the driver chose. This runs on the control thread and
    /// must not wait for I/O. An error stops the device.
    fn start(&mut self, features: u64, operations: &mut SlowOperations) -> io::Result<()> {
        let _ = (features, operations);
        Ok(())
    }

    /// Returns finished requests to the guest and processes new ones.
    ///
    /// This is called after each signal and after everything that could have hidden one. It
    /// does not say what has happened, so the backend looks at all queues. The interrupts
    /// for returned requests are sent after this returns, also after an error.
    fn process(&mut self, queues: &mut Queues, batch: &mut Batch) -> Result<Turn, Fault>;

    /// Forgets all requests, features and settings of the driver. No I/O is in flight now.
    /// The queues are gone already, so the requests are only dropped. After a panic in here,
    /// the device does not work any more.
    fn reset(&mut self) {}
}

/// The queues of a running device. A queue that the driver did not enable is missing.
#[derive(Debug, Default)]
pub(crate) struct Queues {
    list: Vec<Option<Queue>>,
    /// The queue that is processed first in this turn.
    first: usize,
}

impl Queues {
    /// The indexes of all queues, in the order for this turn. Each turn begins with another
    /// queue, so that a busy one cannot use up every batch.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "used by the first device with several queues")
    )]
    pub(crate) fn order(&self) -> impl Iterator<Item = usize> + use<> {
        let (first, count) = (self.first, self.list.len());
        (0..count).map(move |i| (first + i) % count)
    }

    /// A queue, if the driver has enabled it.
    pub(crate) fn get(&mut self, index: usize) -> Option<&mut Queue> {
        self.list.get_mut(index)?.as_mut()
    }

    fn next_turn(&mut self) {
        self.first = (self.first + 1) % self.list.len().max(1);
    }
}

/// Whether a request respects [`QueueLimits::max_request`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Length {
    Allowed,
    /// The device must not process the request, but return an error to the guest.
    TooLong,
}

/// Passes requests to `handle` until the queue is empty or a limit is reached. `handle`
/// can return requests to the queue.
///
/// This is for devices that take every request at once. A device that takes only as many as
/// it needs has to use the queue itself.
pub(crate) fn take_all(
    queue: &mut Queue,
    batch: &mut Batch,
    mut handle: impl FnMut(&mut Queue, Request, Length) -> Result<(), Fault>,
) -> Result<Turn, Fault> {
    loop {
        queue.pause_notifications();
        loop {
            match queue.take(batch)? {
                Taken::Request(request) => handle(queue, request, Length::Allowed)?,
                Taken::TooLong(request) => handle(queue, request, Length::TooLong)?,
                Taken::Empty => break,
                Taken::BatchLimit => return Ok(Turn::Again),
                // The budget sends a signal.
                Taken::DataLimit | Taken::Stopped => return Ok(Turn::Finished),
            }
        }
        if !queue.resume_notifications()? {
            return Ok(Turn::Finished);
        }
    }
}
