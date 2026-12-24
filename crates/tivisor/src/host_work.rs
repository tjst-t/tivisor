//! What a PCI function reports while it does something for the control thread: how much
//! the host kernel had to do, and when I/O is finished (S-E7, D-28).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};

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
        let done = Arc::<AtomicBool>::default();
        self.io.push(UnfinishedIo {
            slot,
            done: Arc::clone(&done),
        });
        IoCompletion {
            done,
            control: Weak::clone(&self.control),
        }
    }
}
