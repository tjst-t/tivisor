//! The thread `hotplug-check`: checks the file of one device that a VM shall get (3.1 in
//! `07-hotplug.md`).
//!
//! All of that can take forever if a storage does not answer. So each device has its own thread, and
//! nobody waits for it. The result of a check comes once: from the thread, or, after
//! [`LONGEST_CHECK`], from the thread `hotplug`. In the second case, the file stays open and registered
//! until the thread ends.

use std::io;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use super::ready::{self, NewDevice, NewFile, NotReady, ReadyDevice};
use crate::device_files::DeviceFiles;
use crate::seccomp::{self, Allowed};

/// From the request, in real time.
pub(crate) const LONGEST_CHECK: Duration = Duration::from_secs(30);

/// Also counts those that hang. Each one keeps a thread and a file.
pub(crate) const MOST_CHECKS: usize = 4;

/// Gets the result. It returns the device if nobody wants it any more. The thread of the check then closes
/// the file, which can take long.
///
/// It must not wait.
pub(crate) type Receiver =
    Box<dyn FnOnce(Result<ReadyDevice, NotReady>) -> Option<ReadyDevice> + Send>;

/// A check that somebody has asked for. Whoever takes the receiver first decides about the result.
#[derive(Clone)]
pub(crate) struct Check(Arc<Mutex<Option<Receiver>>>);

impl Check {
    fn receiver(&self) -> MutexGuard<'_, Option<Receiver>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Passes the result on, unless there was one. Returns the device if nobody wants it.
    fn end(&self, result: Result<ReadyDevice, NotReady>) -> Option<ReadyDevice> {
        // Not with the lock, so that the receiver can take any other one.
        let receiver = self.receiver().take();
        match receiver {
            Some(receiver) => receiver(result),
            None => result.ok(),
        }
    }

    /// As [`Self::end`], without a device.
    pub(super) fn fail(&self, error: NotReady) {
        let device = self.end(Err(error));
        debug_assert!(device.is_none(), "there was none");
    }

    /// Takes the check back. Returns false if the result came before that, or is just being passed on. If
    /// this returns true, the receiver is gone and is never called.
    ///
    /// The thread looks right before each change whether it was canceled. So it still makes at most the one
    /// that it is about to make: adding a flag to the file, locking it, or setting up the tap. The flag and
    /// the lock then stay as long as anybody has a duplicate of the descriptor.
    pub(crate) fn cancel(&self) -> bool {
        // Dropped without the lock, because the drop can use this check.
        let receiver = self.receiver().take();
        receiver.is_some()
    }

    fn is_over(&self) -> bool {
        self.receiver().is_none()
    }
}

/// How many checks there are.
#[derive(Debug, Clone, Default)]
pub(super) struct Slots(Arc<Mutex<usize>>);

impl Slots {
    /// Returns `None` if there are [`MOST_CHECKS`].
    pub(super) fn take(&self) -> Option<Slot> {
        let mut count = self.count();
        if *count == MOST_CHECKS {
            return None;
        }
        *count += 1;
        Some(Slot(self.clone()))
    }

    fn count(&self) -> MutexGuard<'_, usize> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
impl Slots {
    pub(super) fn len_for_test(&self) -> usize {
        *self.count()
    }
}

#[derive(Debug)]
pub(super) struct Slot(Slots);

impl Drop for Slot {
    fn drop(&mut self) {
        *self.0.count() -= 1;
    }
}

/// Learns that a check has nothing of the file any more. That is also so if somebody has got the device.
pub(crate) type OnClosed = Box<dyn FnOnce() + Send>;

struct Closed(Option<OnClosed>);

impl Drop for Closed {
    fn drop(&mut self) {
        if let Some(act) = self.0.take() {
            act();
        }
    }
}

/// The work of the thread. Nobody may drop it with a lock that [`OnClosed`] takes.
pub(super) struct Checking {
    check: Check,
    /// `None` if the thread has begun, also if it has panicked then.
    device: Option<NewDevice>,
    files: DeviceFiles,
    until: Instant,
    /// Called in each step.
    #[cfg(test)]
    on_step: Option<Box<dyn Fn(tests::Step) + Send>>,
    /// After everything above, so that the file is closed first.
    _slot: Slot,
    /// The last field, so that whoever learns it can begin another check.
    _closed: Closed,
}

impl Checking {
    pub(super) fn new(
        device: NewDevice,
        files: DeviceFiles,
        receiver: Receiver,
        on_closed: OnClosed,
        slot: Slot,
    ) -> (Self, Check) {
        let check = Check(Arc::new(Mutex::new(Some(receiver))));
        let checking = Self {
            check: check.clone(),
            device: Some(device),
            files,
            until: Instant::now() + LONGEST_CHECK,
            #[cfg(test)]
            on_step: None,
            _slot: slot,
            _closed: Closed(Some(on_closed)),
        };
        (checking, check)
    }

    pub(super) fn check(&self) -> Check {
        self.check.clone()
    }

    pub(super) fn until(&self) -> Instant {
        self.until
    }

    /// The file for the list of [`spawn`]. It stays open until [`Self::run`].
    pub(super) fn file(&self) -> Option<NewFile> {
        #[cfg(test)]
        self.reach(tests::Step::Create);
        self.device.as_ref().map(NewDevice::file)
    }

    /// Returns when the file is closed, or the device has somebody else who does that.
    pub(super) fn run(&mut self) {
        let Some(device) = self.device.take() else {
            return;
        };
        if self.check.is_over() {
            return;
        }
        let result = device.check(&self.files, || {
            #[cfg(test)]
            self.reach(tests::Step::BeforeChange);
            self.check.is_over()
        });
        #[cfg(test)]
        self.reach(tests::Step::AfterLock);
        // If nobody wants the device, this closes the file here.
        drop(self.check.end(result));
    }
}

#[cfg(test)]
impl Checking {
    fn reach(&self, step: tests::Step) {
        if let Some(act) = &self.on_step {
            act(step);
        }
    }
}

/// Creates the thread for the check of this file. Without one, there is nothing left to do.
pub(super) fn spawn(file: Option<NewFile>, run: impl FnOnce() + Send + 'static) -> io::Result<()> {
    seccomp::spawn("hotplug-check", allowed(file), run).map(drop)
}

pub(super) fn allowed(file: Option<NewFile>) -> Allowed {
    match file {
        Some(file) => ready::allowed(file),
        None => Allowed::common(),
    }
}

#[cfg(test)]
mod tests;
