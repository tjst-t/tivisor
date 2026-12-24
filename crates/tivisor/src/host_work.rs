//! What a PCI function reports to the control thread: how much the host kernel had to do,
//! when I/O is finished (S-E7, D-28), and that the device is broken (S-Q5).

use std::collections::BTreeMap;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};

/// Counts slow operations of the host kernel, for which there is a limit (D-28): adding
/// or removing an ioeventfd, an irqfd or a memory region, for example.
///
/// Count each operation when it is made, also if it fails, and also those that revert
/// others after an error. Otherwise a guest could cause any number of them.
#[derive(Debug, Default)]
pub struct SlowOperations(u32);

impl SlowOperations {
    /// Counts this many operations.
    pub fn add(&mut self, count: u32) {
        self.0 = self.0.saturating_add(count);
    }

    /// The number of operations until now.
    pub fn count(&self) -> u32 {
        self.0
    }
}

/// Lets the control thread look again at what it waits for.
pub(crate) trait Wake: Send + Sync {
    fn wake(&self);
}

/// Tells the control thread that the I/O of a function is finished. Until then, the vCPU
/// that asked for it waits.
///
/// A function can get another one before it has completed the last. It must keep all of them
/// and complete each, because the vCPU waits for every one.
///
/// Dropping this value does not count as finished: the vCPU then waits until the VM
/// ends. This is on purpose, because the guest reuses its RAM as soon as it continues.
#[derive(Debug)]
#[must_use = "a vCPU waits until `complete` is called"]
pub struct IoCompletion {
    done: Arc<AtomicBool>,
    /// Weak, so that I/O that never ends does not keep the control thread alive.
    control: Weak<dyn Wake>,
}

impl IoCompletion {
    /// Reports that all of the I/O is finished. This does not block, and any thread can
    /// call it.
    pub fn complete(self) {
        self.done.store(true, Ordering::Release);
        // Without a control thread nobody waits.
        if let Some(control) = self.control.upgrade() {
            control.wake();
        }
    }
}

/// The other side of an [`IoCompletion`].
#[derive(Debug)]
pub(crate) struct UnfinishedIo {
    /// The device whose I/O this is.
    pub(crate) slot: u8,
    done: Arc<AtomicBool>,
}

impl UnfinishedIo {
    pub(crate) fn is_done(&self) -> bool {
        self.done.load(Ordering::Acquire)
    }
}

/// Why devices failed, for each slot, until the control thread has looked at it.
type Failures = Arc<Mutex<BTreeMap<u8, String>>>;

/// Lets a function tell the operator that its device does not work until the guest resets
/// it (S-Q5).
pub struct FailureReporter {
    slot: u8,
    failures: Failures,
    control: Weak<dyn Wake>,
}

impl FailureReporter {
    /// Reports a failure. This does not block, and any thread can call it. However often
    /// it is called, at most one failure of each device is stored.
    pub fn report(&self, error: String) {
        let mut failures = self.failures.lock().unwrap_or_else(PoisonError::into_inner);
        let is_first = failures.insert(self.slot, error).is_none();
        drop(failures);
        if is_first && let Some(control) = self.control.upgrade() {
            control.wake();
        }
    }
}

impl fmt::Debug for FailureReporter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FailureReporter")
            .field("slot", &self.slot)
            .finish_non_exhaustive()
    }
}

/// The other side of all [`FailureReporter`]s of a VM.
#[derive(Debug, Default)]
pub(crate) struct ReportedFailures(Failures);

impl ReportedFailures {
    pub(crate) fn reporter(&self, slot: u8, control: Weak<dyn Wake>) -> FailureReporter {
        FailureReporter {
            slot,
            failures: Arc::clone(&self.0),
            control,
        }
    }

    /// The failures since the last call.
    pub(crate) fn take(&self) -> BTreeMap<u8, String> {
        std::mem::take(&mut *self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

/// What one update causes in the functions.
#[derive(Debug)]
pub(crate) struct HostWork {
    pub(crate) operations: SlowOperations,
    /// I/O that was in flight. Some of it can be finished already.
    pub(crate) io: Vec<UnfinishedIo>,
    control: Weak<dyn Wake>,
}

impl HostWork {
    pub(crate) fn new(control: Weak<dyn Wake>) -> Self {
        Self {
            operations: SlowOperations::default(),
            io: Vec::new(),
            control,
        }
    }

    /// For an update that no vCPU waits for.
    pub(crate) fn without_control() -> Self {
        struct Nobody;
        impl Wake for Nobody {
            fn wake(&self) {}
        }
        Self::new(Weak::<Nobody>::new())
    }

    /// Begins to wait for the I/O of the device in this slot.
    pub(crate) fn wait_for_io(&mut self, slot: u8) -> IoCompletion {
        self.for_function(slot).1()
    }

    /// What the function in this slot needs for its work. The second part begins to wait
    /// for its I/O.
    pub(crate) fn for_function(
        &mut self,
        slot: u8,
    ) -> (&mut SlowOperations, impl FnMut() -> IoCompletion) {
        let Self {
            operations,
            io,
            control,
        } = self;
        let wait_for_io = move || {
            let done = Arc::<AtomicBool>::default();
            io.push(UnfinishedIo {
                slot,
                done: Arc::clone(&done),
            });
            IoCompletion {
                done,
                control: Weak::clone(control),
            }
        };
        (operations, wait_for_io)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn too_many_operations_do_not_overflow() {
        let mut operations = SlowOperations::default();
        operations.add(3);
        operations.add(u32::MAX - 4);
        assert_eq!(operations.count(), u32::MAX - 1);
        for count in [1, 1, u32::MAX] {
            operations.add(count);
            assert_eq!(operations.count(), u32::MAX);
        }
    }
}
