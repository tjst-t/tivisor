//! What a PCI function reports to the control thread: how much the host kernel had to do,
//! when I/O is finished (S-E7, D-28), and that the device is broken (S-Q5) or waits for the host
//! (D-37). To whoever stops the devices, it reports that it has stopped (S-Q9).

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak, mpsc};
use std::time::{Duration, Instant};

use crate::machine::FailedWrites;
use crate::pci::PciSlot;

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
#[derive(Debug, Clone)]
pub(crate) struct UnfinishedIo {
    /// The device whose I/O this is.
    pub(crate) slot: PciSlot,
    done: Arc<AtomicBool>,
}

impl UnfinishedIo {
    /// I/O that nobody waits for on a control thread.
    #[cfg(test)]
    pub(crate) fn begin(slot: PciSlot) -> (IoCompletion, Self) {
        let mut work = HostWork::without_control();
        let completion = work.wait_for_io(slot);
        (completion, work.io.remove(0))
    }

    pub(crate) fn is_done(&self) -> bool {
        self.done.load(Ordering::Acquire)
    }
}

/// Tells whoever stops all devices that this one has stopped.
///
/// Dropping this value means that the device is gone, usually because the VM has ended. Whoever waits
/// then gives up.
#[derive(Debug)]
#[must_use = "the stop fails unless `complete` is called"]
pub struct StopCompletion {
    slot: PciSlot,
    result: mpsc::Sender<(PciSlot, StopResult)>,
    is_stopped: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StopResult {
    Stopped,
    Gone,
}

impl StopCompletion {
    /// The result is sent together with the slot of the device.
    pub(crate) fn new(slot: PciSlot, result: mpsc::Sender<(PciSlot, StopResult)>) -> Self {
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

/// Tells whoever has stopped all devices that what this one has written survives a power failure of
/// the host, or that it does not.
///
/// Dropping this value means that the VM has ended, or that the device has a bug. Whoever waits
/// then gives up.
#[derive(Debug)]
#[must_use = "the flush fails unless `complete` is called"]
pub struct FlushCompletion {
    slot: PciSlot,
    results: mpsc::Sender<(PciSlot, FlushResult)>,
    result: FlushResult,
    /// `None` if there is no limit.
    deadline: Option<Instant>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FlushResult {
    Flushed,
    /// The text tells why.
    Failed(String),
    /// There is no result.
    Lost,
    /// The VM has ended, although its devices may still exist.
    Ended,
}

impl FlushCompletion {
    /// The result is sent together with the slot of the device.
    pub(crate) fn new(
        slot: PciSlot,
        results: mpsc::Sender<(PciSlot, FlushResult)>,
        deadline: Option<Instant>,
    ) -> Self {
        Self {
            slot,
            results,
            result: FlushResult::Lost,
            deadline,
        }
    }

    /// How long somebody still waits for the result.
    pub(crate) fn time_left(&self) -> Duration {
        self.deadline.map_or(Duration::MAX, |deadline| {
            deadline.saturating_duration_since(Instant::now())
        })
    }

    /// Reports the result, or why the host has failed. This does not block, and any thread can
    /// call it.
    pub fn complete(mut self, result: Result<(), String>) {
        self.result = match result {
            Ok(()) => FlushResult::Flushed,
            Err(error) => FlushResult::Failed(error),
        };
    }

    /// Nobody needs the flush, because the VM has ended.
    pub(crate) fn vm_ended(mut self) {
        self.result = FlushResult::Ended;
    }
}

impl Drop for FlushCompletion {
    fn drop(&mut self) {
        let result = std::mem::replace(&mut self.result, FlushResult::Lost);
        // This fails if nobody waits any more.
        let _ = self.results.send((self.slot, result));
    }
}

/// A failure that the operator does not know about yet.
#[derive(Debug)]
struct Failure {
    error: String,
    /// Only for [`FailureKind::DiskWaits`].
    cause: Option<WaitCause>,
    /// The device works again.
    recovered: bool,
    /// The control thread has seen this, but may not report it yet.
    delayed: bool,
    /// The device was removed. Its last errors never wait for the limit: there are only a few, because
    /// the operator has to put each device there, and later nobody would know which one was meant.
    is_of_removed: bool,
}

/// Why a disk waits for the operator (S-J5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitCause {
    /// The file system or the device has no space (`ENOSPC`).
    NoSpace,
    /// The limit for the space of a user or project is reached (`EDQUOT`).
    QuotaExceeded,
    /// The device could not write (`EIO`).
    IoError,
}

impl WaitCause {
    /// The cause for an error of a write, or `None` if the operator cannot be expected to
    /// remove it.
    pub(crate) fn of(error: &io::Error) -> Option<Self> {
        match error.raw_os_error()? {
            libc::ENOSPC => Some(Self::NoSpace),
            libc::EDQUOT => Some(Self::QuotaExceeded),
            libc::EIO => Some(Self::IoError),
            _ => None,
        }
    }
}

/// What has failed. The operator learns about each kind separately.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum FailureKind {
    /// The device does not work.
    Device,
    /// The host returned an error for a request to a disk, and the guest knows it.
    DiskError,
    /// A disk does not work until the operator lets it continue.
    DiskWaits,
}

/// The failures of the devices, for each slot and kind.
type Failures = Arc<Mutex<BTreeMap<(PciSlot, FailureKind), Failure>>>;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The slots of the disks that had failed writes without a result when they were removed, or have had
/// some since then. Nobody can write these any more, so whoever ends the process has to know it. This
/// stays the same object over all VMs, and nothing is ever forgotten.
#[derive(Debug, Clone, Default)]
pub(crate) struct LostWithRemoved(Arc<Mutex<BTreeSet<PciSlot>>>);

impl LostWithRemoved {
    pub(crate) fn add(&self, slot: PciSlot) {
        lock(&self.0).insert(slot);
    }

    pub(crate) fn slots(&self) -> Vec<PciSlot> {
        lock(&self.0).iter().copied().collect()
    }
}

/// The disks whose failed writes have to pause the VM (S-J5). Unlike the failures, this has no limit
/// for the events and nothing for a human. It keeps nothing of the VM.
#[derive(Debug, Clone, Default)]
pub(crate) struct PausingDisks(Arc<Mutex<Pausing>>);

#[derive(Debug, Default)]
struct Pausing {
    slots: BTreeSet<PciSlot>,
    /// Those that try their failed requests again, and do not have the results of all of them yet.
    trying: BTreeSet<PciSlot>,
    /// Those that the guest has reset before failed requests had a result. The VM never forgets
    /// them, but a removal moves them to the next list.
    dropped: BTreeSet<PciSlot>,
    lost_with_removed: LostWithRemoved,
    /// How many devices were removed from each slot. A reporter of an earlier one must neither pause the
    /// VM nor speak for the next device. This lock decides what comes first, the removal or the report.
    removed: BTreeMap<PciSlot, u64>,
    /// Whether a write has failed since [`PausingDisks::take_new`].
    is_new: bool,
}

impl Pausing {
    fn count_removed(&self, slot: PciSlot) -> u64 {
        self.removed.get(&slot).copied().unwrap_or(0)
    }
}

impl PausingDisks {
    /// As if the device that is in this slot now had it. It wakes nobody.
    #[cfg(test)]
    pub(crate) fn reporter_for_test(&self, slot: PciSlot) -> FailureReporter {
        struct Nobody;
        impl Wake for Nobody {
            fn wake(&self) {}
        }
        let failures = ReportedFailures {
            pausing: self.clone(),
            ..ReportedFailures::default()
        };
        failures.reporter(slot, Weak::<Nobody>::new())
    }

    /// The slots of those that keep failed requests now.
    pub(crate) fn slots(&self) -> Vec<PciSlot> {
        lock(&self.0).slots.iter().copied().collect()
    }

    /// All lists of one moment, so that a request is never in two of them, and never in none.
    pub(crate) fn failed_writes(&self) -> FailedWrites {
        let pausing = lock(&self.0);
        let list = |slots: &BTreeSet<PciSlot>| slots.iter().copied().collect();
        FailedWrites {
            waiting: list(&pausing.slots),
            unknown: list(&pausing.trying),
            dropped: list(&pausing.dropped),
            removed: pausing.lost_with_removed.slots(),
        }
    }

    /// Uses the list of the whole process instead of its own. This is for the start of a VM, before any
    /// device can fail.
    pub(crate) fn share_lost(&self, lost: &LostWithRemoved) {
        lock(&self.0).lost_with_removed = lost.clone();
    }

    /// Whether a disk tries failed requests again, and does not know yet whether all of that works.
    pub(crate) fn is_trying(&self) -> bool {
        !lock(&self.0).trying.is_empty()
    }

    /// Whether another write has failed since the last call. Its disk can have been reset meanwhile.
    pub(crate) fn take_new(&self) -> bool {
        std::mem::take(&mut lock(&self.0).is_new)
    }
}

/// Lets a function tell the operator that its device does not work until the guest resets
/// it (S-Q5), or that a disk has errors (S-J5).
#[derive(Clone)]
pub struct FailureReporter {
    slot: PciSlot,
    /// How many devices had been removed from the slot when this one came ([`Pausing::removed`]).
    removed_before: u64,
    failures: Failures,
    changes: Changes,
    pausing: PausingDisks,
    control: Weak<dyn Wake>,
}

/// Changes on the host that keep a device from its work. A vCPU waits for one only if the guest
/// stops the device in the meantime.
#[derive(Debug, Default)]
struct HostChanges {
    next_id: u64,
    unfinished: BTreeMap<u64, HostChange>,
}

type Changes = Arc<Mutex<HostChanges>>;

#[derive(Debug, Clone, Copy)]
pub(crate) struct HostChange {
    pub(crate) id: u64,
    pub(crate) slot: PciSlot,
    pub(crate) since: Instant,
    /// The operator knows about it.
    reported: bool,
}

/// The change lasts until this is dropped ([`FailureReporter::begin_change`]).
#[derive(Debug)]
#[must_use = "the change ends with the drop"]
pub(crate) struct UnfinishedChange {
    id: u64,
    changes: Changes,
}

impl Drop for UnfinishedChange {
    fn drop(&mut self) {
        // The control thread may still wake up for it once, and then finds nothing.
        lock(&self.changes).unfinished.remove(&self.id);
    }
}

impl FailureReporter {
    /// Begins a change on the host that no vCPU waits for, unless the guest stops the device in
    /// the meantime. If it takes too long, the operator learns that, as with I/O (D-37). This does
    /// not block.
    pub(crate) fn begin_change(&self) -> UnfinishedChange {
        let mut changes = lock(&self.changes);
        let id = changes.next_id;
        changes.next_id += 1;
        let change = HostChange {
            id,
            slot: self.slot,
            since: Instant::now(),
            reported: false,
        };
        changes.unfinished.insert(id, change);
        drop(changes);
        // It has to look at the time later.
        if let Some(control) = self.control.upgrade() {
            control.wake();
        }
        UnfinishedChange {
            id,
            changes: Arc::clone(&self.changes),
        }
    }

    /// Reports a failure. This does not block, and any thread can call it. However often
    /// it is called, only the last failure of each device is stored.
    pub fn report(&self, error: String) {
        self.report_kind(FailureKind::Device, error, None);
    }

    /// Reports that a request to a disk has failed. Otherwise like [`Self::report`].
    pub(crate) fn report_disk_error(&self, error: String) {
        self.report_kind(FailureKind::DiskError, error, None);
    }

    /// Reports that a disk waits for the operator. Otherwise like [`Self::report`].
    pub(crate) fn report_waiting_disk(&self, error: String, cause: WaitCause) {
        self.report_kind(FailureKind::DiskWaits, error, Some(cause));
    }

    /// Asks for a pause of the VM, because this disk waits. Call it after
    /// [`Self::report_waiting_disk`], so that the operator learns the reason first.
    ///
    /// After the removal of the disk, nothing waits any more: the write is lost, and this only notes that.
    pub(crate) fn pause_for_disk(&self) {
        let mut pausing = lock(&self.pausing.0);
        if self.is_removed(&pausing) {
            pausing.lost_with_removed.add(self.slot);
            return;
        }
        pausing.trying.remove(&self.slot);
        pausing.slots.insert(self.slot);
        pausing.is_new = true;
        drop(pausing);
        // Always, because an earlier failure of the disk does not mean that the VM is still paused.
        if let Some(control) = self.control.upgrade() {
            control.wake();
        }
    }

    /// See [`Self::is_removed`].
    #[cfg(test)]
    pub(crate) fn was_removed(&self) -> bool {
        self.is_removed(&lock(&self.pausing.0))
    }

    /// Whether the device was removed. What it still has in flight can fail later.
    fn is_removed(&self, pausing: &Pausing) -> bool {
        pausing.count_removed(self.slot) != self.removed_before
    }

    fn report_kind(&self, kind: FailureKind, error: String, cause: Option<WaitCause>) {
        // Until the failure is stored, so that the removal finds it.
        let pausing = lock(&self.pausing.0);
        let is_of_removed = self.is_removed(&pausing);
        let (kind, cause) = match kind {
            _ if !is_of_removed => (kind, cause),
            // Nobody needs the device any more.
            FailureKind::Device => return,
            // The guest does not get the error, so only the operator can learn that data are lost.
            FailureKind::DiskError | FailureKind::DiskWaits => (FailureKind::DiskError, None),
        };
        let key = (self.slot, kind);
        let mut failures = lock(&self.failures);
        let old = failures.get(&key);
        let (is_new, delayed) = (
            old.is_none(),
            old.is_some_and(|f| f.delayed && !is_of_removed),
        );
        let failure = Failure {
            error,
            cause,
            recovered: false,
            delayed,
            is_of_removed,
        };
        failures.insert(key, failure);
        drop(failures);
        drop(pausing);
        if is_new && let Some(control) = self.control.upgrade() {
            control.wake();
        }
    }

    /// Reports that the device works again, because the guest has reset it. If the operator
    /// was not told about the failure because of the limit for events, that is no longer
    /// necessary. This does not block.
    pub fn recovered(&self) {
        self.recovered_kind(FailureKind::Device);
    }

    /// Reports that a disk no longer waits. Otherwise like [`Self::recovered`].
    pub(crate) fn disk_continues(&self) {
        let mut pausing = lock(&self.pausing.0);
        if !self.is_removed(&pausing) {
            pausing.slots.remove(&self.slot);
        }
        drop(pausing);
        self.recovered_kind(FailureKind::DiskWaits);
    }

    /// The guest has reset the disk before failed requests had a result. Nobody can try them again,
    /// and whoever ends the VM has to know that.
    pub(crate) fn disk_lost_requests(&self) {
        let mut pausing = lock(&self.pausing.0);
        if self.is_removed(&pausing) {
            pausing.lost_with_removed.add(self.slot);
        } else {
            pausing.dropped.insert(self.slot);
            pausing.slots.remove(&self.slot);
            pausing.trying.remove(&self.slot);
        }
    }

    /// As [`Self::disk_continues`], because the failed requests are tried again.
    pub(crate) fn disk_tries_again(&self) {
        let mut pausing = lock(&self.pausing.0);
        // Not for a disk that does not pause the VM.
        if !self.is_removed(&pausing) && pausing.slots.remove(&self.slot) {
            pausing.trying.insert(self.slot);
        }
        drop(pausing);
        self.disk_continues();
    }

    /// All requests that had failed have a result.
    pub(crate) fn disk_works(&self) {
        let mut pausing = lock(&self.pausing.0);
        if !self.is_removed(&pausing) {
            pausing.trying.remove(&self.slot);
        }
    }

    fn recovered_kind(&self, kind: FailureKind) {
        let pausing = lock(&self.pausing.0);
        if self.is_removed(&pausing) {
            return;
        }
        if let Entry::Occupied(mut failure) = lock(&self.failures).entry((self.slot, kind)) {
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

/// See [`ReportedFailures::take`].
pub(crate) struct TakenFailure {
    pub(crate) key: (PciSlot, FailureKind),
    pub(crate) error: String,
    /// Only for [`FailureKind::DiskWaits`].
    pub(crate) cause: Option<WaitCause>,
    /// The next device in the slot has nothing to do with it.
    pub(crate) is_of_removed: bool,
}

impl From<((PciSlot, FailureKind), Failure)> for TakenFailure {
    fn from((key, failure): ((PciSlot, FailureKind), Failure)) -> Self {
        Self {
            key,
            error: failure.error,
            cause: failure.cause,
            is_of_removed: failure.is_of_removed,
        }
    }
}

/// The other side of all [`FailureReporter`]s of a VM. The clones share the failures.
#[derive(Debug, Clone, Default)]
pub(crate) struct ReportedFailures {
    failures: Failures,
    changes: Changes,
    pausing: PausingDisks,
}

impl ReportedFailures {
    pub(crate) fn reporter(&self, slot: PciSlot, control: Weak<dyn Wake>) -> FailureReporter {
        FailureReporter {
            slot,
            removed_before: lock(&self.pausing.0).count_removed(slot),
            failures: Arc::clone(&self.failures),
            changes: Arc::clone(&self.changes),
            pausing: self.pausing.clone(),
            control,
        }
    }

    pub(crate) fn pausing_disks(&self) -> &PausingDisks {
        &self.pausing
    }

    /// The changes that have not ended, and that the operator does not know about.
    pub(crate) fn unreported_changes(&self) -> Vec<HostChange> {
        let changes = lock(&self.changes);
        let unfinished = changes.unfinished.values();
        unfinished.filter(|c| !c.reported).copied().collect()
    }

    /// Whether the operator knows about a change of this device that has not ended.
    pub(crate) fn has_reported_change(&self, slot: PciSlot) -> bool {
        let changes = lock(&self.changes);
        let mut unfinished = changes.unfinished.values();
        unfinished.any(|c| c.slot == slot && c.reported)
    }

    /// Returns false if the change has ended in the meantime.
    pub(crate) fn set_reported(&self, change: HostChange) -> bool {
        let mut changes = lock(&self.changes);
        let change = changes.unfinished.get_mut(&change.id);
        change.map(|change| change.reported = true).is_some()
    }

    /// The failures that may be reported now, and all of removed devices. The others stay as long as
    /// the device does not work.
    pub(crate) fn take(
        &self,
        may_report: impl Fn((PciSlot, FailureKind)) -> bool,
    ) -> Vec<TakenFailure> {
        let mut failures = lock(&self.failures);
        let now = failures.extract_if(.., |&key, f| f.is_of_removed || may_report(key));
        let now = now.map(TakenFailure::from).collect();
        failures.retain(|_, failure| {
            failure.delayed = true;
            !failure.recovered
        });
        now
    }

    /// Only the failures of devices that were removed.
    pub(crate) fn take_of_removed(&self) -> Vec<TakenFailure> {
        let mut failures = lock(&self.failures);
        let removed = failures.extract_if(.., |_, f| f.is_of_removed);
        removed.map(TakenFailure::from).collect()
    }

    /// There is no device in this slot any more. Its failed requests that had no result are lost, and so
    /// are those that fail later. Its reporter can only tell that from now on. The process never forgets
    /// it, also not what the guest had lost with a reset of the disk before.
    pub(crate) fn remove_device(&self, slot: PciSlot) {
        let mut pausing = lock(&self.pausing.0);
        *pausing.removed.entry(slot).or_default() += 1;
        let lists = &mut *pausing;
        if lists.slots.remove(&slot) | lists.trying.remove(&slot) | lists.dropped.remove(&slot) {
            lists.lost_with_removed.add(slot);
        }
        let mut failures = lock(&self.failures);
        failures.remove(&(slot, FailureKind::Device));
        // The disk waits for nobody any more, but the operator may not know about the error yet.
        if let Some(mut failure) = failures.remove(&(slot, FailureKind::DiskWaits)) {
            failure.cause = None;
            let error = failures.entry((slot, FailureKind::DiskError));
            error.or_insert(failure);
        }
        if let Some(error) = failures.get_mut(&(slot, FailureKind::DiskError)) {
            error.is_of_removed = true;
        }
    }

    /// Whether a failed write of a device behind this port has no result yet.
    pub(crate) fn has_failed_writes_behind(&self, port: u8) -> bool {
        let pausing = lock(&self.pausing.0);
        let mut slots = pausing.slots.iter().chain(&pausing.trying);
        slots.any(|slot| *slot != port.into() && slot.device() == port)
    }

    /// The failures that were not reported because of the limit.
    pub(crate) fn delayed(&self) -> Vec<(PciSlot, FailureKind)> {
        let failures = lock(&self.failures);
        let delayed = failures.iter().filter(|(_, failure)| failure.delayed);
        delayed.map(|(&key, _)| key).collect()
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
    pub(crate) fn wait_for_io(&mut self, slot: PciSlot) -> IoCompletion {
        self.for_function(slot).1()
    }

    /// What the function in this slot needs for its work. The second part begins to wait
    /// for its I/O.
    pub(crate) fn for_function(
        &mut self,
        slot: PciSlot,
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

    use super::FailureKind::{Device, DiskError, DiskWaits};
    use super::*;

    type Taken = Vec<((PciSlot, FailureKind), String, Option<WaitCause>)>;

    fn take(
        failures: &ReportedFailures,
        may_report: impl Fn((PciSlot, FailureKind)) -> bool,
    ) -> Taken {
        let taken = failures.take(may_report).into_iter();
        taken.map(|f| (f.key, f.error, f.cause)).collect()
    }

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
    fn only_a_reported_change_of_this_device_is_known() {
        let failures = ReportedFailures::default();
        let nobody = HostWork::without_control().control;
        let [first, _second] = [1, 2].map(|slot| {
            failures
                .reporter(slot.into(), Weak::clone(&nobody))
                .begin_change()
        });
        let known = || [1, 2].map(|slot| failures.has_reported_change(slot.into()));
        assert_eq!(known(), [false, false]);
        let change = failures.unreported_changes()[0];
        assert_eq!(change.slot, 1.into());
        assert!(failures.set_reported(change));
        assert_eq!(known(), [true, false]);
        drop(first);
        assert_eq!(known(), [false, false]);
    }

    /// Whatever a disk does before or after its removal, it neither waits nor tries then, a write without
    /// a result is known as lost, and the next disk in the slot is not affected.
    #[test]
    fn a_removed_disk_only_reports_what_is_lost() {
        type Step = fn(&FailureReporter);
        type Steps<'a> = &'a [Step];
        let fail: Step = |disk| {
            disk.report_waiting_disk("no space".into(), WaitCause::NoSpace);
            disk.pause_for_disk();
        };
        let retry: Step = FailureReporter::disk_tries_again;
        let work: Step = FailureReporter::disk_works;
        let resume: Step = FailureReporter::disk_continues;
        let reset: Step = |disk| {
            disk.disk_lost_requests();
            disk.disk_continues();
        };
        let broken: Step = |disk| disk.report("broken".into());
        let refused: Step = |disk| disk.report_disk_error("refused".into());
        let slot = PciSlot::behind_port(3, 0);
        // The steps before and after the removal, whether data are lost, and the events.
        let cases: [(Steps, Steps, bool, &[&str]); 12] = [
            (&[], &[], false, &[]),
            (&[broken], &[], false, &[]),
            (&[], &[broken], false, &[]),
            (&[refused], &[], false, &["refused"]),
            (&[], &[refused], false, &["refused"]),
            (&[fail], &[], true, &["no space"]),
            (&[], &[fail], true, &["no space"]),
            (&[fail, retry], &[], true, &["no space"]),
            (&[fail, retry], &[work], true, &["no space"]),
            (&[fail, retry], &[fail], true, &["no space"]),
            (&[fail, retry, work], &[], false, &["no space"]),
            (&[fail], &[reset, retry, resume], true, &["no space"]),
        ];
        let nobody = HostWork::without_control().control;
        for (index, (before, after, is_lost, events)) in cases.into_iter().enumerate() {
            let failures = ReportedFailures::default();
            let disk = failures.reporter(slot, Weak::clone(&nobody));
            let pausing = failures.pausing_disks();
            before.iter().for_each(|step| step(&disk));
            pausing.take_new();
            failures.remove_device(slot);
            assert!(!failures.has_failed_writes_behind(3));
            let next = failures.reporter(slot, Weak::clone(&nobody));
            after.iter().for_each(|step| step(&disk));
            let removed = Vec::from_iter(is_lost.then_some(slot));
            let mut expected = FailedWrites {
                removed,
                ..FailedWrites::default()
            };
            assert_eq!(pausing.failed_writes(), expected, "{index}");
            assert!(!pausing.take_new(), "{index}");
            // The limit does not matter any more.
            let told = take(&failures, |_| false);
            let told: Vec<_> = told
                .iter()
                .map(|(key, e, cause)| (*key, &**e, *cause))
                .collect();
            let events = events.iter().map(|error| ((slot, DiskError), *error, None));
            assert!(told.iter().copied().eq(events), "{index}: {told:?}");

            // The next disk works as usual, and the old one changes nothing about it.
            fail(&next);
            assert!(pausing.take_new());
            assert!(failures.has_failed_writes_behind(3));
            // The limit delays the event. Only the next disk itself could say that nobody needs it.
            assert_eq!(take(&failures, |_| false), []);
            [retry, work, resume, broken]
                .iter()
                .for_each(|step| step(&disk));
            expected.waiting = vec![slot];
            assert_eq!(pausing.failed_writes(), expected, "{index}");
            assert_eq!(take(&failures, |_| true).len(), 1);
            retry(&next);
            work(&disk);
            expected.unknown = std::mem::take(&mut expected.waiting);
            assert_eq!(pausing.failed_writes(), expected, "{index}");
            work(&next);
            expected.unknown.clear();
            assert_eq!(pausing.failed_writes(), expected, "{index}");
        }
    }

    /// The same if a write fails just while the disk is removed.
    #[test]
    fn a_disk_can_fail_during_its_removal() {
        let slot = PciSlot::behind_port(3, 0);
        let nobody = HostWork::without_control().control;
        for _ in 0..2000 {
            let failures = ReportedFailures::default();
            let disk = failures.reporter(slot, Weak::clone(&nobody));
            let start = std::sync::Barrier::new(2);
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    start.wait();
                    disk.report_waiting_disk("no space".into(), WaitCause::NoSpace);
                    disk.pause_for_disk();
                });
                start.wait();
                failures.remove_device(slot);
            });
            let expected = FailedWrites {
                removed: vec![slot],
                ..FailedWrites::default()
            };
            assert_eq!(failures.pausing_disks().failed_writes(), expected);
            let told = take(&failures, |_| false);
            assert_eq!(told, [((slot, DiskError), "no space".into(), None)]);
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
        let [first, second] = [1, 2].map(|slot| failures.reporter(slot.into(), Weak::clone(&weak)));

        // Although the device works again, nobody has decided about this failure yet.
        first.report("a".into());
        first.recovered();
        assert_eq!(
            take(&failures, |_| true),
            [((1.into(), Device), "a".into(), None)]
        );
        first.report("b".into());
        first.recovered();
        assert_eq!(take(&failures, |_| false), []);
        assert_eq!(take(&failures, |_| true), []);

        // The last error of each device is kept.
        assert_eq!(control.0.load(Ordering::SeqCst), 2);
        first.report("c".into());
        first.report("d".into());
        second.report("e".into());
        assert_eq!(control.0.load(Ordering::SeqCst), 4);
        assert_eq!(failures.delayed(), []);
        assert_eq!(
            take(&failures, |(slot, _)| slot == 2.into()),
            [((2.into(), Device), "e".into(), None)]
        );
        assert_eq!(failures.delayed(), [(1.into(), Device)]);
        first.report("f".into());
        assert_eq!(failures.delayed(), [(1.into(), Device)]);
        assert_eq!(
            take(&failures, |_| true),
            [((1.into(), Device), "f".into(), None)]
        );
        assert_eq!(failures.delayed(), []);

        first.report("g".into());
        assert_eq!(take(&failures, |_| false), []);
        first.recovered();
        assert_eq!(take(&failures, |_| true), []);
        // The other kinds are independent.
        assert_eq!(control.0.load(Ordering::SeqCst), 5);
        first.report_disk_error("read".into());
        first.report_waiting_disk("write".into(), WaitCause::IoError);
        assert_eq!(take(&failures, |(_, kind)| kind == DiskError).len(), 1);
        assert_eq!(failures.delayed(), [(1.into(), DiskWaits)]);
        first.recovered();
        assert_eq!(failures.delayed(), [(1.into(), DiskWaits)]);
        first.disk_continues();
        assert_eq!(take(&failures, |_| true), []);
        // The cause belongs to the last error.
        first.report_waiting_disk("full".into(), WaitCause::NoSpace);
        first.report_waiting_disk("limit".into(), WaitCause::QuotaExceeded);
        assert_eq!(
            take(&failures, |_| true),
            [(
                (1.into(), DiskWaits),
                "limit".into(),
                Some(WaitCause::QuotaExceeded)
            )]
        );
        // Nothing is left that could hide the next one.
        first.report("h".into());
        assert_eq!(control.0.load(Ordering::SeqCst), 9);
        assert_eq!(
            take(&failures, |_| true),
            [((1.into(), Device), "h".into(), None)]
        );
    }
}
