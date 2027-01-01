//! Virtio devices on PCI (S-Q1 to S-Q5, D-30, D-35).
//!
//! [`VirtioPci`] contains everything that all devices have in common. What a device does
//! with its requests is a `Backend`, which knows nothing about PCI, registers or
//! interrupts.
//!
//! # Threads
//!
//! - vCPUs access only the registers. Their lock is held for a moment, never during I/O.
//! - Each device has a thread that processes its queues (`DeviceThread`). It must not make
//!   system calls that can take forever, so a backend with slow I/O needs threads of its own.
//! - The control thread starts and resets devices (D-28).
//! - Whoever saves the VM stops all devices with [`Devices`](crate::devices::Devices), from
//!   any other thread.
//!
//! The last three share the *engine* of a device: its backend and queues. Interrupts are
//! requested only with the lock of the engine. Whoever has stopped the queues under that
//! lock therefore knows that no interrupt follows.
//!
//! The order of the locks is: engine, MSI-X, configuration space, registers. A vCPU never
//! takes the lock of the engine.
//!
//! # Adding a device
//!
//! Implement `Backend`, and add a constructor like [`VirtioPci::rng`]. The function that
//! builds the backend gets a `Signal` and an `IoTracker`. Each time the signal is sent,
//! the device thread calls `Backend::process` once. `IoTracker` sends it when I/O ends,
//! and a `DataBudget` sends it when there is room again.
//!
//! # Requests with slow I/O
//!
//! 1. `Backend::process` takes a request, calls `IoTracker::begin`, and passes the
//!    `IoInFlight` to a thread for I/O.
//! 2. That thread writes the result to the buffers and calls
//!    `IoInFlight::finish`.
//! 3. The device thread returns the request to the guest. If the guest does not allow access
//!    to RAM, that happens later. It can also happen after the VM was restored, from nothing
//!    but the number of the request and its length.
//!
//! If the request has to be tried again later, the thread for I/O calls
//! `IoInFlight::put_back` instead, and the device thread returns the request to
//! its queue.

mod blk;
mod detached;
mod in_flight;
mod net;
mod pci;
mod registers;
mod rng;
mod state;
#[cfg(test)]
pub(crate) mod tests;
mod thread;

use std::fmt;
use std::io;
use std::sync::Arc;

use crate::device_files::DeviceFile;
use crate::pci::{
    DeviceNotRestored, FailureReporter, FlushCompletion, RecordedContent, SlowOperations,
};
use crate::virtqueue::{Batch, CompleteError, DataBudget, Queue, Request, Taken, Violation};

pub use blk::{
    Disk, DiskContent, DiskError, DiskOptions, DiskState, MOST_IO_THREADS, RecordedBlock,
    WriteErrors, WrittenBlocks,
};
pub(crate) use blk::{Disks, FileIdentity};
use in_flight::EndedIo;
pub(crate) use in_flight::IoTracker;
pub(crate) use net::Interfaces;
pub use net::{Nic, NicError, NicOptions, NicState, NicStatistics, OffloadLimit};
pub use pci::VirtioPci;
pub use registers::{QueueRegistersState, RegistersState};
pub use state::{BackendState, VirtioState};
pub(crate) use thread::Signal;

pub use crate::virtqueue::{Position, QueueState};

/// Feature bits that belong to the queues and to this transport.
const INDIRECT_DESCRIPTORS: u64 = 1 << 28;
const EVENT_INDEX: u64 = 1 << 29;
const VERSION_1: u64 = 1 << 32;
/// What every device offers besides its own features.
const COMMON_FEATURES: u64 = VERSION_1 | EVENT_INDEX | INDIRECT_DESCRIPTORS;

/// Most requests that a device processes in one turn. Then whoever stops the device can do that, and
/// the next turn begins with another queue (S-Q6).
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
    /// The driver broke a rule of the device.
    Driver(&'static str),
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
            Self::Driver(rule) => write!(f, "the driver broke a rule: {rule}"),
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
    /// At once, because the limit of the batch was reached. Whoever waits for the device comes
    /// first.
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
/// An access to a queue is allowed only in [`Self::process`] and [`Self::stop`]. Between the
/// calls the device can be stopped, for example while the guest forbids it to access RAM.
/// RAM can also be accessed as long as an [`in_flight::IoInFlight`] exists for the request:
/// whoever stops the device waits for that. The thread that learns the result of the I/O
/// therefore writes everything that belongs to it, such as a status byte, and then calls
/// [`in_flight::IoInFlight::finish`]. The device returns the request to the guest when it may,
/// without the backend.
pub(crate) trait Backend: Send {
    /// The limits for a queue that is about to start.
    fn queue_limits(&self, index: usize) -> QueueLimits;

    /// An open tap that the backend uses in [`Self::process`]. The device thread may read and write
    /// frames with it, and with no other file. It calls `process` also when there are new frames or
    /// there is room for them again. The answer must always be the same.
    fn tap(&self) -> Option<Arc<DeviceFile>> {
        None
    }

    /// Called once, before the guest runs. The backend can use `failures` to report errors that
    /// do not stop the device. If this is called again, it has to keep the first one, as the
    /// device does.
    fn connect(&mut self, failures: &FailureReporter) {
        let _ = failures;
    }

    /// Prepares for the features that the driver chose. This runs on the control thread, or on
    /// the thread that lets the devices continue if the driver started the device while they
    /// were stopped. It must not wait for I/O. An error stops the device.
    ///
    /// A restore calls this too, on another thread and before [`Self::set_state`]. The old VM
    /// can still run then and use the same disk or network, and it continues if the restore
    /// fails later. So this must not change anything on the host that outlives the device or
    /// that somebody else can notice. An error ends the restore.
    fn start(&mut self, features: u64, operations: &mut SlowOperations) -> io::Result<()> {
        let _ = (features, operations);
        Ok(())
    }

    /// Processes new requests.
    ///
    /// This is called after each signal and after everything that could have hidden one. It
    /// does not say what has happened, so the backend looks at all queues. The interrupts
    /// for returned requests are sent after this returns, also after an error.
    fn process(&mut self, queues: &mut Queues, batch: &mut Batch) -> Result<Turn, Fault>;

    /// Gives up all requests that the backend has, because the device stops (S-Q4). The queues
    /// already return no new ones.
    ///
    /// Requests that wait for a limit of the rate begin now, and what exceeds the limit is
    /// subtracted later. Requests that wait for something that may never come, such as a
    /// frame, go back with [`Queue::put_back`]. If `may_begin` is false, the guest does not
    /// allow I/O now, or a vCPU waits for the end of it, and all of them go back. What is done
    /// with a request at once is returned as in `process`, also without access to RAM.
    ///
    /// The device has stopped when the I/O has ended. [`Self::process`] is called again when it
    /// continues, also if it was not stopped until then.
    ///
    /// There is no default, because a request that is forgotten here would be lost.
    fn stop(&mut self, queues: &mut Queues, may_begin: bool) -> Result<(), Fault>;

    /// As [`PciFunction::flush`](crate::pci::PciFunction::flush). Also called if the device has
    /// failed. What takes time needs a thread of the backend and [`IoTracker::begin_host_work`].
    fn flush(&mut self, done: FlushCompletion) {
        done.complete(Ok(()));
    }

    /// Somebody waits for the end of the I/O, such as a vCPU that resets the device, and
    /// [`IoTracker::is_waited_for`] returns true. The backend puts back the requests that the
    /// kernel does not have, if they would end only after something else, such as
    /// [`Self::flush`].
    fn give_up_waiting(&mut self) {}

    /// How many requests [`Self::give_up_waiting`] would put back.
    #[cfg(test)]
    fn waiting_for_flush(&self) -> usize {
        0
    }

    /// Forgets all requests, features and settings of the driver. No I/O is in flight now.
    /// The queues are gone already, so the requests are only dropped. After a panic in here,
    /// the device does not work any more.
    fn reset(&mut self) {}

    /// The state that is not in the registers, the queues or RAM. The device is stopped.
    ///
    /// Without this, a VM with the device cannot be saved. The answer must be the same as long
    /// as the device exists.
    fn state(&self) -> Option<BackendState> {
        None
    }

    /// Whether the device can continue with a state. This is called before everything else, so
    /// that the error tells what is different, such as the size of a disk. The other checks would
    /// only find that the registers are not possible for this device.
    ///
    /// Nothing in `registers` was checked yet. They already have the changes of the device
    /// configuration that the driver does not know yet.
    fn check_state(
        &self,
        registers: &RegistersState,
        state: &BackendState,
    ) -> Result<(), DeviceNotRestored> {
        let _ = registers;
        match state {
            BackendState::Empty => Ok(()),
            BackendState::Disk(_) | BackendState::Nic(_) => Err(DeviceNotRestored::OtherKind),
        }
    }

    /// Continues with a state in a new VM, after [`Self::start`] if the device was running.
    /// Nothing may begin before the next call of [`Self::process`]. An error ends the restore.
    /// Both arguments are those of [`Self::check_state`].
    ///
    /// As in [`Self::start`], the old VM can still run and use the same disk or network. So this
    /// must not change anything on the host either.
    fn set_state(
        &mut self,
        registers: &RegistersState,
        state: &BackendState,
    ) -> Result<(), DeviceNotRestored> {
        let _ = (registers, state);
        Ok(())
    }

    /// As [`Saveable::check_content`](crate::pci_state::Saveable::check_content).
    fn check_content(&self) -> Result<Option<RecordedContent>, DeviceNotRestored> {
        Ok(None)
    }

    /// Called after [`Self::set_state`] when the state of all devices of the VM was good
    /// ([`Saveable::all_restored`](crate::pci_state::Saveable::all_restored)).
    fn all_restored(&mut self) {}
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
    pub(crate) fn order(&self) -> impl Iterator<Item = usize> + use<> {
        let (first, count) = (self.first, self.list.len());
        (0..count).map(move |i| (first + i) % count)
    }

    /// A queue, if the driver has enabled it.
    pub(crate) fn get(&mut self, index: usize) -> Option<&mut Queue> {
        self.list.get_mut(index)?.as_mut()
    }

    fn running(&mut self) -> impl Iterator<Item = &mut Queue> {
        self.list.iter_mut().flatten()
    }

    /// Passes a request, whose I/O has ended, to its queue.
    fn end_io(&mut self, ended: EndedIo) -> Result<(), CompleteError> {
        let origin = match &ended {
            EndedIo::Finished(completion) => completion.origin(),
            EndedIo::PutBack(request) => request.origin(),
        };
        let queue = self.running().find(|queue| queue.has_taken(origin));
        let queue = queue.ok_or(CompleteError::UnknownRequest)?;
        match ended {
            EndedIo::Finished(completion) => queue.end_later(completion),
            EndedIo::PutBack(request) => queue.put_back_later(request),
        }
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
