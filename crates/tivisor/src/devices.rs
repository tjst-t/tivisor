//! Stops all devices of a VM at once, so that it can be saved (S-L1, S-Q9).

use std::collections::BTreeSet;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Weak, mpsc};
use std::time::{Duration, Instant};

use crate::blockers::DeviceFacts;
use crate::control::Control;
use crate::host_work::{FlushCompletion, FlushResult, SlowOperations, StopCompletion, StopResult};
use crate::limit::Limit;
use crate::pci::PciSlot;
use crate::pci::{PciFunction, PciRoot};
use crate::pci_list::List;
use crate::saved::{DeviceKind, DeviceSlot};

/// The devices of a VM that can work while its vCPUs are paused.
///
/// Several of these can exist for a VM, but only one at a time can stop its devices.
///
/// This does not keep the VM alive. Each VM has other devices, also after a reset
/// ([`Control::devices`](crate::control::Control::devices)).
#[derive(Clone)]
pub struct Devices(Option<Weak<PciRoot>>);

/// Whether a device works. The texts tell why not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Health {
    /// It works, or the guest does not use it.
    Works,
    /// It does nothing until the guest resets it
    /// ([`Event::DeviceFailed`](crate::control::Event::DeviceFailed)).
    Failed(String),
    /// It keeps requests of the guest until the operator lets it try them again
    /// ([`Event::DiskWaits`](crate::control::Event::DiskWaits)).
    Waits(String),
}

/// A device that did not stop in time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unfinished {
    /// The slot.
    pub slot: PciSlot,
    /// When its oldest I/O began. `None` if that has just ended.
    pub since: Option<Instant>,
}

/// Why the devices did not stop. Unless somebody else has stopped them, those that still exist
/// work again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotStopped {
    /// The I/O of these devices took too long.
    Unfinished(Vec<Unfinished>),
    /// The devices are stopped already, or somebody else waits for that. This attempt has
    /// changed nothing.
    InUse,
    /// The device in this slot has gone or has lost the request, although the VM has not ended. This is
    /// a defect of the VMM.
    Lost(PciSlot),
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
            Self::InUse => write!(f, "the devices are already being stopped"),
            Self::Lost(slot) => write!(
                f,
                "TiVisor has a defect: the device in PCI slot {slot} has gone while it was being stopped"
            ),
            Self::Ended => write!(f, "the VM has ended"),
        }
    }
}

impl std::error::Error for NotStopped {}

/// Why what the stopped devices have written may not survive a power failure of the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NotFlushed {
    /// The host has failed for the device in this slot.
    Failed { slot: PciSlot, error: String },
    /// It took too long, or the VM has ended.
    NotStopped(NotStopped),
}

impl From<NotStopped> for NotFlushed {
    fn from(error: NotStopped) -> Self {
        Self::NotStopped(error)
    }
}

impl fmt::Debug for Devices {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Devices").finish_non_exhaustive()
    }
}

impl Devices {
    pub(crate) fn new(root: Option<&Arc<PciRoot>>) -> Self {
        Self(root.map(Arc::downgrade))
    }

    /// Whether the VM has ended. This takes no reference, which could delay the end.
    fn are_gone(&self) -> bool {
        self.0.as_ref().is_some_and(|root| root.strong_count() == 0)
    }

    /// Stops all devices, and waits until their I/O has ended. The vCPUs must be paused.
    ///
    /// Afterwards no device accesses RAM or sends an interrupt, and all interrupts from before
    /// that have reached the vCPUs or wait in the devices. If this takes longer than `timeout`,
    /// all devices continue. What the disks have written can still be only in a cache of the host.
    ///
    /// This holds no lock while it waits, so the VM can end and the guest can reset a device in
    /// the meantime. Do not call this on the control thread.
    pub fn stop(&mut self, timeout: Duration) -> Result<StoppedDevices, NotStopped> {
        self.stop_within(&Limit::new(timeout))
    }

    /// As [`Self::stop`]. If somebody cancels it, the error is the same as if the time was over.
    pub(crate) fn stop_within(&self, limit: &Limit<'_>) -> Result<StoppedDevices, NotStopped> {
        if self.root()?.is_some_and(|root| !root.begin_stop()) {
            return Err(NotStopped::InUse);
        }
        // From here on, all devices continue unless this function returns this value.
        let stopped = StoppedDevices::new(self.clone());
        let (sender, results) = mpsc::channel();
        let mut waiting = BTreeSet::new();
        // The references are gone before this waits. They could delay the end of the VM.
        self.for_each(|slot, function| {
            waiting.insert(slot);
            function.stop(StopCompletion::new(slot, sender.clone()));
        })?;
        drop(sender);
        self.wait_for_all(waiting, &results, limit, |slot, result| match result {
            StopResult::Stopped => Ok(()),
            StopResult::Gone if !self.are_gone() => Err(NotStopped::Lost(slot)),
            StopResult::Gone => Err(NotStopped::Ended),
        })?;
        Ok(stopped)
    }

    /// Waits until each of these devices has sent a result, and `check` has accepted it.
    fn wait_for_all<T, E: From<NotStopped>>(
        &self,
        mut waiting: BTreeSet<PciSlot>,
        results: &Receiver<(PciSlot, T)>,
        limit: &Limit<'_>,
        check: impl Fn(PciSlot, T) -> Result<(), E>,
    ) -> Result<(), E> {
        while !waiting.is_empty() {
            let result = limit.wait(
                |look| match look {
                    None => results.recv().map_err(RecvTimeoutError::from),
                    Some(look) => {
                        results.recv_timeout(look.saturating_duration_since(Instant::now()))
                    }
                },
                |e| *e == RecvTimeoutError::Timeout,
            );
            match result {
                Ok((slot, result)) => {
                    check(slot, result)?;
                    waiting.remove(&slot);
                }
                Err(RecvTimeoutError::Disconnected) => return Err(NotStopped::Ended.into()),
                Err(RecvTimeoutError::Timeout) => {
                    let mut unfinished = Vec::new();
                    self.for_each(|slot, function| {
                        if waiting.contains(&slot) {
                            let since = function.oldest_io();
                            unfinished.push(Unfinished { slot, since });
                        }
                    })?;
                    return Err(NotStopped::Unfinished(unfinished).into());
                }
            }
        }
        Ok(())
    }

    /// What can prevent a save. This stops and changes nothing. If the VM ends at the same time,
    /// this can have to free its devices, and then waits for their threads. Fails if the VM has
    /// ended.
    pub(crate) fn facts(&self) -> Result<Vec<DeviceFacts>, NotStopped> {
        let Some(root) = self.root()? else {
            return Ok(Vec::new());
        };
        let list = root.list();
        let facts = list.functions().map(|(slot, function)| DeviceFacts {
            slot,
            is_saveable: root.is_fixed(slot) || kind_of(&**function).is_some(),
            oldest_io: function.oldest_io(),
            failed_io: function.failed_io(),
            detached: function.detached_since(),
        });
        Ok(facts.collect())
    }

    /// Whether each device works, with its slot. Like [`Self::facts`], this can have to free the
    /// devices if the VM ends at the same time.
    pub(crate) fn health(&self) -> Result<Vec<(PciSlot, Health)>, NotStopped> {
        let mut all = Vec::new();
        self.for_each(|slot, function| all.push((slot, function.health())))?;
        Ok(all)
    }

    /// Whether both are the devices of the same VM.
    pub(crate) fn is_same(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (Some(root), Some(other)) => Weak::ptr_eq(root, other),
            _ => false,
        }
    }

    /// `None` if the VM has no devices. Fails if the VM has ended.
    pub(crate) fn root(&self) -> Result<Option<Arc<PciRoot>>, NotStopped> {
        let root = self.0.as_ref().map(Weak::upgrade);
        root.map(|root| root.ok_or(NotStopped::Ended)).transpose()
    }

    /// Fails if the VM has ended.
    fn for_each(&self, mut f: impl FnMut(PciSlot, &dyn PciFunction)) -> Result<(), NotStopped> {
        if let Some(root) = self.root()? {
            root.list()
                .functions()
                .for_each(|(slot, function)| f(slot, &**function));
        }
        Ok(())
    }
}

/// The devices for the saved configuration. Those that belong to the type of machine are not among them,
/// and [`Devices::facts`] tells about others without a kind.
pub(crate) fn kinds(list: &List) -> Vec<DeviceSlot> {
    let functions = list.functions();
    let kinds = functions.filter_map(|(slot, function)| Some((slot, kind_of(&**function)?)));
    kinds
        .map(|(slot, kind)| DeviceSlot { slot, kind })
        .collect()
}

/// What the saved configuration calls the device. `None` if it cannot be saved.
fn kind_of(function: &dyn PciFunction) -> Option<DeviceKind> {
    function.saveable()?.kind()
}

/// The devices of a restored VM, from [`Control::restored`]. They access no RAM and send no
/// interrupts until [`Self::resume`] is called, and nobody else can stop them.
///
/// If this is dropped, they never work. A restore that fails later must have no effect, because
/// the old VM can still use the same disks.
#[must_use = "the devices do not work until `resume` is called"]
pub struct RestoredDevices(Devices);

impl fmt::Debug for RestoredDevices {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RestoredDevices").finish_non_exhaustive()
    }
}

impl RestoredDevices {
    /// `root` counts as stopped already.
    pub(crate) fn new(root: &Arc<PciRoot>) -> Self {
        Self(Devices::new(Some(root)))
    }

    /// Lets the devices work, right before the vCPUs run. Each looks at its queues once and
    /// sends an interrupt for each of them, because some can have been lost with the old VM
    /// (S-L2).
    ///
    /// `control` came with these devices. It shows that somebody can still learn about their
    /// failures, which can happen at once. They are reported when [`Control::run`] is called,
    /// so that has to follow. With the one of another VM, this is an error, and the devices
    /// never work.
    pub fn resume(self, control: &Control) -> Result<(), OtherControl> {
        if !self.0.is_same(&control.devices()) {
            return Err(OtherControl);
        }
        self.continue_all();
        Ok(())
    }

    fn continue_all(self) {
        drop(StoppedDevices::new(self.0));
    }

    /// As [`Self::resume`], for a test whose control thread runs already.
    #[cfg(test)]
    pub(crate) fn resume_for_test(self) {
        self.continue_all();
    }
}

/// The [`Control`] belongs to other devices.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OtherControl;

impl fmt::Display for OtherControl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the control thread belongs to another VM")
    }
}

impl std::error::Error for OtherControl {}

/// All devices of a VM are stopped. They continue when this is dropped.
#[derive(Debug)]
#[must_use = "the devices continue when this is dropped"]
pub struct StoppedDevices {
    devices: Devices,
    is_abandoned: AtomicBool,
}

impl StoppedDevices {
    fn new(devices: Devices) -> Self {
        Self {
            devices,
            is_abandoned: AtomicBool::new(false),
        }
    }

    /// Makes everything survive a power failure of the host that the disks have told the guest to
    /// be written (S-J3). All disks do that at the same time.
    ///
    /// The host cannot cancel it. If this returns an error, it can still work on some of them. The
    /// devices can continue nevertheless, and the next stop waits for its end. If it fails
    /// later, the disk remembers that like any failed flush.
    ///
    /// A disk whose flush has failed before is no error, because the saved state tells that.
    pub(crate) fn flush(&self, limit: &Limit<'_>) -> Result<(), NotFlushed> {
        #[cfg(test)]
        tests::LAST_FLUSH.set(limit.deadline());
        let (sender, results) = mpsc::channel();
        let mut waiting = BTreeSet::new();
        self.devices.for_each(|slot, function| {
            waiting.insert(slot);
            function.flush(FlushCompletion::new(slot, sender.clone(), limit.deadline()));
        })?;
        drop(sender);
        let check = |slot, result| match result {
            FlushResult::Flushed => Ok(()),
            // At once, so that the guest does not wait for the other disks.
            FlushResult::Failed(error) => Err(NotFlushed::Failed { slot, error }),
            FlushResult::Lost if !self.devices.are_gone() => Err(NotFlushed::Failed {
                slot,
                error: "the device has lost the result of the flush".to_owned(),
            }),
            FlushResult::Lost | FlushResult::Ended => Err(NotStopped::Ended.into()),
        };
        self.devices.wait_for_all(waiting, &results, limit, check)
    }

    /// The VM ends, so the devices stay as they are when this is dropped. If they continued, a
    /// disk could still change after the VM was saved.
    pub(crate) fn abandon(&self) {
        self.is_abandoned.store(true, Ordering::Relaxed);
    }
}

impl Drop for StoppedDevices {
    fn drop(&mut self) {
        if self.is_abandoned.load(Ordering::Relaxed) {
            return;
        }
        let devices = &self.devices;
        // The guest cannot cause this, so there is no limit for these operations.
        let mut operations = SlowOperations::default();
        // After the end of the VM there is nothing to do.
        let _ = devices.for_each(|_, function| function.resume(&mut operations));
        // Last, so that these devices do not continue after somebody else has stopped them.
        if let Ok(Some(root)) = devices.root() {
            root.end_stop();
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::{Mutex, OnceLock};

    use std::cell::Cell;

    use super::*;
    use crate::bus::ConfigChange;
    use crate::config_space::{ConfigSpace, Decoding, Identity};
    use crate::host_work::IoCompletion;

    thread_local! {
        /// The deadline of the last flush for a save on this thread.
        pub(crate) static LAST_FLUSH: Cell<Option<Instant>> = const { Cell::new(None) };
    }

    /// A device that asks somebody else to stop all devices while it continues.
    #[derive(Default)]
    struct Continuing {
        others: OnceLock<Devices>,
        results: Mutex<Vec<Option<NotStopped>>>,
    }

    impl PciFunction for Continuing {
        fn config_read(&self, _: usize, _: &mut [u8]) {}
        fn config_write(&self, _: usize, _: &[u8]) -> Option<ConfigChange> {
            None
        }
        fn decoding(&self) -> Decoding {
            ConfigSpace::new(&Identity::default()).decoding()
        }
        fn bus_master_disabled(&self, _: &mut SlowOperations, io: IoCompletion) {
            io.complete();
        }
        fn stop(&self, stopped: StopCompletion) {
            stopped.complete();
        }
        fn resume(&self, _: &mut SlowOperations) {
            let mut results = self.results.lock().unwrap();
            // Only once, because the end of a successful stop comes here too.
            if results.is_empty() {
                results.push(None);
                drop(results);
                let mut others = Devices(self.others.get().unwrap().0.clone());
                let result = others.stop(Duration::MAX).err();
                self.results.lock().unwrap()[0] = result;
            }
        }
        fn oldest_io(&self) -> Option<Instant> {
            None
        }
    }

    /// Otherwise a device could continue that somebody else has just stopped.
    #[test]
    fn a_stop_ends_after_all_devices_continue() {
        let device = Arc::new(Continuing::default());
        let mut root = PciRoot::new();
        root.add(1, Arc::<Continuing>::clone(&device)).unwrap();
        let root = Arc::new(root);
        let _ = device.others.set(Devices::new(Some(&root)));
        let mut devices = Devices::new(Some(&root));
        drop(devices.stop(Duration::MAX).unwrap());
        assert_eq!(*device.results.lock().unwrap(), [Some(NotStopped::InUse)]);
        // Now it is possible.
        drop(devices.stop(Duration::MAX).unwrap());
    }

    /// A disk that has a bug and never tells the result of a flush, or that has none.
    struct Flushing {
        is_broken: bool,
    }

    impl PciFunction for Flushing {
        fn config_read(&self, _: usize, _: &mut [u8]) {}
        fn config_write(&self, _: usize, _: &[u8]) -> Option<ConfigChange> {
            None
        }
        fn decoding(&self) -> Decoding {
            ConfigSpace::new(&Identity::default()).decoding()
        }
        fn bus_master_disabled(&self, _: &mut SlowOperations, io: IoCompletion) {
            io.complete();
        }
        fn stop(&self, stopped: StopCompletion) {
            stopped.complete();
        }
        fn flush(&self, done: FlushCompletion) {
            if !self.is_broken {
                done.complete(Ok(()));
            }
        }
        fn resume(&self, _: &mut SlowOperations) {}
        fn oldest_io(&self) -> Option<Instant> {
            None
        }
    }

    /// Nobody knows then whether the data is durable, so it must not look like a success.
    #[test]
    fn a_flush_without_a_result_is_an_error() {
        for is_broken in [false, true] {
            let mut root = PciRoot::new();
            for (slot, is_broken) in [(1, false), (2, is_broken), (3, false)] {
                root.add(slot, Arc::new(Flushing { is_broken })).unwrap();
            }
            let root = Arc::new(root);
            let mut devices = Devices::new(Some(&root));
            let stopped = devices.stop(Duration::MAX).unwrap();
            let expected = if is_broken {
                let error = "the device has lost the result of the flush".to_owned();
                Err(NotFlushed::Failed {
                    slot: 2.into(),
                    error,
                })
            } else {
                Ok(())
            };
            assert_eq!(stopped.flush(&Limit::new(Duration::MAX)), expected);
        }
    }
}
