//! What a PCI function reports to the control thread: how much the host kernel had to do,
//! when I/O is finished (S-E7, D-28), and that the device is broken (S-Q5). To whoever stops
//! the devices, it reports that it has stopped (S-Q9).

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak, mpsc};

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

/// Tells whoever stops all devices that this one has stopped.
///
/// Dropping this value means that the VM has ended. Whoever waits then gives up.
#[derive(Debug)]
#[must_use = "the stop fails unless `complete` is called"]
pub struct StopCompletion {
    slot: u8,
    result: mpsc::Sender<(u8, StopResult)>,
    is_stopped: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StopResult {
    Stopped,
    Gone,
}

impl StopCompletion {
    /// The result is sent together with the slot of the device.
    pub(crate) fn new(slot: u8, result: mpsc::Sender<(u8, StopResult)>) -> Self {
        Self {
            slot,
            result,
            is_stopped: false,
        }
    }

    /// Reports that the device has stopped. This does not block, and any thread can call it.
    pub fn complete(mut self) {
        self.is_stopped = true;
    }
}

impl Drop for StopCompletion {
    fn drop(&mut self) {
        let result = if self.is_stopped {
            StopResult::Stopped
        } else {
            StopResult::Gone
        };
        // This fails if nobody waits any more.
        let _ = self.result.send((self.slot, result));
    }
}

/// A failure that the operator does not know about yet.
#[derive(Debug)]
struct Failure {
    error: String,
    /// The device works again.
    recovered: bool,
    /// The control thread has seen this, but may not report it yet.
    delayed: bool,
}

/// The failures of the devices, for each slot.
type Failures = Arc<Mutex<BTreeMap<u8, Failure>>>;

fn lock(failures: &Failures) -> MutexGuard<'_, BTreeMap<u8, Failure>> {
    failures.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Lets a function tell the operator that its device does not work until the guest resets
/// it (S-Q5).
pub struct FailureReporter {
    slot: u8,
    failures: Failures,
    control: Weak<dyn Wake>,
}

impl FailureReporter {
    /// Reports a failure. This does not block, and any thread can call it. However often
    /// it is called, only the last failure of each device is stored.
    pub fn report(&self, error: String) {
        let mut failures = lock(&self.failures);
        let old = failures.get(&self.slot);
        let (is_new, delayed) = (old.is_none(), old.is_some_and(|f| f.delayed));
        let failure = Failure {
            error,
            recovered: false,
            delayed,
        };
        failures.insert(self.slot, failure);
        drop(failures);
        if is_new && let Some(control) = self.control.upgrade() {
            control.wake();
        }
    }

    /// Reports that the device works again, because the guest has reset it. If the operator
    /// was not told about the failure because of the limit for events, that is no longer
    /// necessary. This does not block.
    pub fn recovered(&self) {
        if let Entry::Occupied(mut failure) = lock(&self.failures).entry(self.slot) {
            if failure.get().delayed {
                failure.remove();
            } else {
                failure.get_mut().recovered = true;
            }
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

/// The other side of all [`FailureReporter`]s of a VM. The clones share the failures.
#[derive(Debug, Clone, Default)]
pub(crate) struct ReportedFailures(Failures);

impl ReportedFailures {
    pub(crate) fn reporter(&self, slot: u8, control: Weak<dyn Wake>) -> FailureReporter {
        FailureReporter {
            slot,
            failures: Arc::clone(&self.0),
            control,
        }
    }

    /// The failures that may be reported now. The others stay as long as the device does not
    /// work.
    pub(crate) fn take(&self, may_report: impl Fn(u8) -> bool) -> Vec<(u8, String)> {
        let mut failures = lock(&self.0);
        let now = failures.extract_if(.., |&slot, _| may_report(slot));
        let now = now.map(|(slot, failure)| (slot, failure.error)).collect();
        failures.retain(|_, failure| {
            failure.delayed = true;
            !failure.recovered
        });
        now
    }

    /// The slots whose failures were not reported because of the limit.
    pub(crate) fn delayed(&self) -> Vec<u8> {
        let failures = lock(&self.0);
        let delayed = failures.iter().filter(|(_, failure)| failure.delayed);
        delayed.map(|(&slot, _)| slot).collect()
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
    use std::sync::atomic::AtomicU32;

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

    #[test]
    fn a_failure_is_kept_until_it_is_reported_or_over() {
        struct Counter(AtomicU32);
        impl Wake for Counter {
            fn wake(&self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let control = Arc::new(Counter(AtomicU32::new(0)));
        let failures = ReportedFailures::default();
        let weak: Weak<dyn Wake> = Arc::<Counter>::downgrade(&control);
        let [first, second] = [1, 2].map(|slot| failures.reporter(slot, Weak::clone(&weak)));

        // Although the device works again, nobody has decided about this failure yet.
        first.report("a".into());
        first.recovered();
        assert_eq!(failures.take(|_| true), [(1, "a".into())]);
        first.report("b".into());
        first.recovered();
        assert_eq!(failures.take(|_| false), []);
        assert_eq!(failures.take(|_| true), []);

        // The last error of each device is kept.
        assert_eq!(control.0.load(Ordering::SeqCst), 2);
        first.report("c".into());
        first.report("d".into());
        second.report("e".into());
        assert_eq!(control.0.load(Ordering::SeqCst), 4);
        assert_eq!(failures.delayed(), [0; 0]);
        assert_eq!(failures.take(|slot| slot == 2), [(2, "e".into())]);
        assert_eq!(failures.delayed(), [1]);
        first.report("f".into());
        assert_eq!(failures.delayed(), [1]);
        assert_eq!(failures.take(|_| true), [(1, "f".into())]);
        assert_eq!(failures.delayed(), [0; 0]);

        first.report("g".into());
        assert_eq!(failures.take(|_| false), []);
        first.recovered();
        assert_eq!(failures.take(|_| true), []);
        // Nothing is left that could hide the next one.
        first.report("h".into());
        assert_eq!(control.0.load(Ordering::SeqCst), 6);
        assert_eq!(failures.take(|_| true), [(1, "h".into())]);
    }
}
