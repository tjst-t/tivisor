//! The entropy device (virtio-rng).

use std::io;
use std::sync::Arc;

use super::{
    Backend, BackendState, Description, Fault, QueueLimits, Queues, Signal, Turn, take_all,
};
use crate::virtqueue::{Batch, DataBudget, Written};

/// Most bytes for one request. The device may return less than the driver asks for, but
/// never nothing (S-W5). Without a limit, one request could keep the thread busy for minutes.
pub(super) const MAX_BYTES: usize = 4096;

/// Fills the buffer with random bytes.
type Source = fn(&mut [u8]) -> io::Result<()>;

pub(super) struct Rng {
    source: Source,
    budget: Arc<DataBudget>,
}

impl Rng {
    pub(super) const DEVICE_TYPE: u16 = 4;

    /// Fails if the host has no random numbers yet, which is possible only while it boots.
    pub(super) fn new(signal: Signal) -> io::Result<Self> {
        Self::with_source(host_random, signal)
    }

    pub(super) fn with_source(source: Source, signal: Signal) -> io::Result<Self> {
        source(&mut [0])?;
        Ok(Self {
            source,
            // Each request ends before the next one is taken, so nothing ever waits.
            budget: DataBudget::new(u64::MAX, move || signal.send()),
        })
    }

    pub(super) fn description() -> Description {
        Description {
            device_type: Self::DEVICE_TYPE,
            class: [0xff, 0, 0],
            features: 0,
            accepts_features: |_| true,
            queue_sizes: vec![8],
            config: vec![0; 4],
        }
    }
}

impl Backend for Rng {
    fn queue_limits(&self, _: usize) -> QueueLimits {
        QueueLimits {
            max_request: u64::MAX,
            budget: Arc::clone(&self.budget),
        }
    }

    fn process(&mut self, queues: &mut Queues, batch: &mut Batch) -> Result<Turn, Fault> {
        let Some(queue) = queues.get(0) else {
            return Ok(Turn::Finished);
        };
        take_all(queue, batch, |queue, request, _| {
            let mut bytes = [0; MAX_BYTES];
            let len = request.writable_len().min(MAX_BYTES as u64) as usize;
            let bytes = &mut bytes[..len];
            (self.source)(bytes).map_err(Fault::Host)?;
            let written = request.write(0, bytes);
            debug_assert!(written.is_some());
            let done = request.finish(Written::Ranges(&[]), len as u32);
            queue.complete([done]).map_err(Fault::from)
        })
    }

    fn stop(&mut self, _: &mut Queues, _: bool) -> Result<(), Fault> {
        // Each request ends in `process`.
        Ok(())
    }

    fn state(&self) -> Option<BackendState> {
        Some(BackendState::Empty)
    }
}

/// Reads the random numbers of the host. Any amount of them can be read without making the
/// others worse. This does not wait.
fn host_random(mut bytes: &mut [u8]) -> io::Result<()> {
    while !bytes.is_empty() {
        // SAFETY: the buffer is valid for the given length.
        let count =
            unsafe { libc::getrandom(bytes.as_mut_ptr().cast(), bytes.len(), libc::GRND_NONBLOCK) };
        match usize::try_from(count) {
            Ok(count) => bytes = &mut bytes[count..],
            Err(_) => {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
        }
    }
    Ok(())
}
