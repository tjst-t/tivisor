//! What a device does after the host has taken its file back (4.2 in `07-hotplug.md`).
//!
//! The guest still sees the device until it gives it back, and can also reset and start it again. From now
//! on, nothing that it asks for succeeds, and every request ends at once. This has no file, needs no
//! thread besides that of the device, and never fails for a reason of the host. So nobody has to hear
//! about it.

use std::io;
use std::sync::Arc;

use super::{Backend, BackendState, Fault, QueueLimits, Queues, RegistersState, Turn, blk, net};
use crate::pci::{DeviceNotRestored, FlushCompletion, SlowOperations};
use crate::virtqueue::{Batch, Completion, DataBudget, Request, Taken, Written};

/// What kind of device it was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Disk,
    Nic,
}

pub(super) struct Detached {
    kind: Kind,
    budget: Arc<DataBudget>,
}

impl Detached {
    pub(super) fn new(kind: Kind) -> Self {
        Self {
            kind,
            // Nothing is copied, so nothing ever waits.
            budget: DataBudget::new(u64::MAX, || {}),
        }
    }

    /// The end of a request, which tells the guest that it has failed.
    fn refuse(&self, index: usize, request: Request) -> Result<Completion, Fault> {
        let is_command = self.kind == Kind::Nic && index == net::CONTROL;
        if self.kind == Kind::Nic && !is_command {
            // There is no error for a frame. The guest sees that the cable is not connected.
            return Ok(request.finish(Written::Ranges(&[]), 0));
        }
        if request.writable_len() == 0 {
            return Err(Fault::Driver("a request has no place for the result"));
        }
        if is_command {
            request.write(0, &[net::COMMAND_FAILED]).ok_or(Fault::Bug)?;
            let written = Written::Ranges(std::slice::from_ref(&(0..1)));
            return Ok(request.finish(written, 1));
        }
        let len = blk::reply_error(&request);
        Ok(request.finish(Written::Ranges(&[]), len))
    }
}

impl Backend for Detached {
    fn queue_limits(&self, _: usize) -> QueueLimits {
        QueueLimits {
            max_request: u32::MAX.into(),
            budget: Arc::clone(&self.budget),
        }
    }

    fn start(&mut self, _: u64, _: &mut SlowOperations) -> io::Result<()> {
        Ok(())
    }

    fn process(&mut self, queues: &mut Queues, batch: &mut Batch) -> Result<Turn, Fault> {
        for index in queues.order() {
            // The buffers for frames stay with the guest: none comes.
            if self.kind == Kind::Nic && index == net::RECEIVE {
                continue;
            }
            let Some(queue) = queues.get(index) else {
                continue;
            };
            loop {
                queue.pause_notifications();
                loop {
                    let request = match queue.take(batch)? {
                        Taken::Request(request) | Taken::TooLong(request) => request,
                        Taken::Empty => break,
                        Taken::BatchLimit => return Ok(Turn::Again),
                        Taken::DataLimit | Taken::Stopped => return Ok(Turn::Finished),
                    };
                    queue.complete([self.refuse(index, request)?])?;
                }
                if !queue.resume_notifications()? {
                    break;
                }
            }
        }
        Ok(Turn::Finished)
    }

    fn stop(&mut self, _: &mut Queues, _: bool) -> Result<(), Fault> {
        Ok(())
    }

    fn flush(&mut self, done: FlushCompletion) {
        done.complete(Ok(()));
    }

    fn reset(&mut self) {}

    /// Such a VM cannot be saved, and nobody asks.
    fn state(&self) -> Option<BackendState> {
        None
    }

    fn check_state(&self, _: &RegistersState, _: &BackendState) -> Result<(), DeviceNotRestored> {
        Err(DeviceNotRestored::OtherKind)
    }

    fn set_state(&mut self, _: &RegistersState, _: &BackendState) -> Result<(), DeviceNotRestored> {
        Err(DeviceNotRestored::OtherKind)
    }
}
