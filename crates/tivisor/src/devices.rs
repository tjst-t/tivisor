//! Stops all devices of a VM at once, so that it can be saved (S-L1, S-Q9).

use std::collections::BTreeSet;
use std::fmt;
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Weak, mpsc};
use std::time::{Duration, Instant};

use crate::host_work::{SlowOperations, StopCompletion, StopResult};
use crate::pci::{PciFunction, PciRoot};

/// The devices of a VM that can work while its vCPUs are paused.
///
/// This does not keep the VM alive. Each VM has other devices, also after a reset
/// ([`Control::devices`](crate::control::Control::devices)).
pub struct Devices(Option<Weak<PciRoot>>);

/// A device that did not stop in time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unfinished {
    /// The slot.
    pub slot: u8,
    /// When its oldest I/O began. `None` if that has just ended.
    pub since: Option<Instant>,
}

/// Why the devices did not stop. Those that still exist work again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotStopped {
    /// The I/O of these devices took too long.
    Unfinished(Vec<Unfinished>),
    /// The VM has ended.
    Ended,
}

impl fmt::Display for NotStopped {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unfinished(devices) => {
                write!(f, "devices did not finish their I/O in time:")?;
                for (i, Unfinished { slot, since }) in devices.iter().enumerate() {
                    let comma = if i == 0 { "" } else { "," };
                    write!(f, "{comma} PCI slot {slot}")?;
                    if let Some(since) = since {
                        write!(f, " ({:.1} s)", since.elapsed().as_secs_f64())?;
                    }
                }
                Ok(())
            }
            Self::Ended => write!(f, "the VM has ended"),
        }
    }
}

impl std::error::Error for NotStopped {}

impl fmt::Debug for Devices {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Devices").finish_non_exhaustive()
    }
}

impl Devices {
    pub(crate) fn new(root: Option<&Arc<PciRoot>>) -> Self {
        Self(root.map(Arc::downgrade))
    }

    /// Stops all devices, and waits until their I/O has ended. The vCPUs must be paused.
    ///
    /// Afterwards no device accesses RAM or sends an interrupt, and all interrupts from before
    /// that have reached the vCPUs or wait in the devices. If this takes longer than `timeout`,
    /// all devices continue.
    ///
    /// This holds no lock while it waits, so the VM can end and the guest can reset a device in
    /// the meantime. Do not call this on the control thread.
    pub fn stop(&mut self, timeout: Duration) -> Result<StoppedDevices<'_>, NotStopped> {
        // A time that is too far away for the clock means no limit.
        let deadline = Instant::now().checked_add(timeout);
        // From here on, all devices continue unless this function returns this value.
        let stopped = StoppedDevices(self);
        let (sender, results) = mpsc::channel();
        let mut waiting = BTreeSet::new();
        // The references are gone before this waits. They could delay the end of the VM.
        stopped.0.for_each(|slot, function| {
            waiting.insert(slot);
            function.stop(StopCompletion::new(slot, sender.clone()));
        })?;
        drop(sender);
        while !waiting.is_empty() {
            let result = match deadline {
                None => results.recv().map_err(RecvTimeoutError::from),
                Some(deadline) => {
                    results.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                }
            };
            match result {
                Ok((slot, StopResult::Stopped)) => {
                    waiting.remove(&slot);
                }
                Ok((_, StopResult::Gone)) | Err(RecvTimeoutError::Disconnected) => {
                    return Err(NotStopped::Ended);
                }
                Err(RecvTimeoutError::Timeout) => {
                    let mut unfinished = Vec::new();
                    stopped.0.for_each(|slot, function| {
                        if waiting.contains(&slot) {
                            let since = function.oldest_io();
                            unfinished.push(Unfinished { slot, since });
                        }
                    })?;
                    return Err(NotStopped::Unfinished(unfinished));
                }
            }
        }
        Ok(stopped)
    }

    /// Fails if the VM has ended.
    fn for_each(&self, mut f: impl FnMut(u8, &dyn PciFunction)) -> Result<(), NotStopped> {
        let Some(root) = &self.0 else {
            return Ok(());
        };
        let root = root.upgrade().ok_or(NotStopped::Ended)?;
        root.functions()
            .for_each(|(slot, function)| f(slot, &**function));
        Ok(())
    }
}

/// All devices of a VM are stopped. They continue when this is dropped.
#[derive(Debug)]
#[must_use = "the devices continue when this is dropped"]
pub struct StoppedDevices<'a>(&'a Devices);

impl Drop for StoppedDevices<'_> {
    fn drop(&mut self) {
        // The guest cannot cause this, so there is no limit for these operations.
        let mut operations = SlowOperations::default();
        // After the end of the VM there is nothing to do.
        let _ = self
            .0
            .for_each(|_, function| function.resume(&mut operations));
    }
}
