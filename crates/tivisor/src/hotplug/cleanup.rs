//! The thread `hotplug-cleanup`: does the last work for one removed device (4.3 in `07-hotplug.md`).

use std::collections::VecDeque;
use std::fmt;
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, RawFd};
use std::panic::{self, AssertUnwindSafe};
use std::sync::{Arc, Weak, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use super::{End, Gone, PortDevice, PortInUse, Ports, RemovedDevice};
use crate::control::Event;
use crate::host_work::UnfinishedIo;
use crate::pci::{PciFunction, PciSlot};
use crate::seccomp::{self, Allowed};

/// Creates the thread. If it needs a flush, it can only flush `file`.
pub(super) fn spawn(file: Option<RawFd>, run: impl FnOnce() + Send + 'static) -> io::Result<()> {
    seccomp::spawn("hotplug-cleanup", allowed(file), run).map(drop)
}

/// The system calls of the thread, for a device whose last flush is for this file.
pub(super) fn allowed(file: Option<RawFd>) -> Allowed {
    let mut allowed = Allowed::common();
    if let Some(file) = file {
        allowed.add_for_file(libc::SYS_fdatasync, file);
    }
    allowed
}

/// What the host still has of a device that was removed ([`PciFunction::left_open`]).
pub struct LeftOpen {
    file: Box<dyn OpenFile>,
    /// What comes before that, in this order.
    first: VecDeque<Box<dyn FnOnce() + Send>>,
}

impl fmt::Debug for LeftOpen {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LeftOpen").finish_non_exhaustive()
    }
}

impl LeftOpen {
    pub(crate) fn new(file: impl OpenFile + 'static) -> Self {
        Self {
            file: Box::new(file),
            first: VecDeque::new(),
        }
    }

    /// Does this before anything else with the file, but after what an earlier call has wanted. It can take
    /// long. It is done once, also if it panics.
    pub(crate) fn do_first(&mut self, act: impl FnOnce() + Send + 'static) {
        self.first.push_back(Box::new(act));
    }

    /// Whether there is something to flush before the end.
    pub(crate) fn needs_flush(&self) -> bool {
        self.file.to_flush().is_some()
    }
}

/// A file that a removed device has used. All methods are called on one thread at a time. If one
/// panics, another thread calls it again later, but [`Self::flush`] is only called once.
pub(crate) trait OpenFile: Send {
    /// The file whose data have to survive a power failure of the host. `None` if there are none.
    fn to_flush(&self) -> Option<BorrowedFd<'_>>;

    /// Makes that sure. This can take forever.
    fn flush(&mut self) -> Result<(), FlushFailure>;

    /// Closes the file if nobody else has a reference to it. Returns false if somebody has. When it
    /// returns true, the file is closed, and its locks are gone unless another process has it too. This
    /// can take forever.
    fn close(&mut self) -> bool;

    /// Gives up what keeps others from closing the file. From now on, [`Self::close`] also returns true when
    /// one of them has closed it.
    fn leave_to_others(&mut self);

    /// The writes that are lost. This is complete when [`Self::close`] has returned true.
    fn lost(&self) -> LostWrites;
}

/// Something that ends with its last reference. Whoever has this wants to be the last.
pub(crate) enum Reference<T> {
    Own(Arc<T>),
    /// Somebody else can be the last instead.
    Weak(Weak<T>),
    Gone,
}

/// Somebody else has a reference.
pub(crate) struct IsShared;

impl<T> Reference<T> {
    /// Takes the value if this is the last reference. `None` if nobody can get it any more: this one has taken
    /// it before, or somebody else was the last. **That one can still be dropping it**, so this does not tell
    /// that a file in it is closed.
    pub(crate) fn take(&mut self) -> Result<Option<T>, IsShared> {
        match std::mem::replace(self, Self::Gone) {
            Self::Own(value) => match Arc::try_unwrap(value) {
                Ok(value) => Ok(Some(value)),
                Err(value) => {
                    *self = Self::Own(value);
                    Err(IsShared)
                }
            },
            Self::Weak(value) => match value.upgrade().map(Arc::try_unwrap) {
                Some(Ok(value)) => Ok(Some(value)),
                // The reference of this moment is given up again, and can have become the last one.
                Some(Err(_)) => {
                    *self = Self::Weak(value);
                    Err(IsShared)
                }
                None => Ok(None),
            },
            Self::Gone => Ok(None),
        }
    }

    pub(crate) fn leave_to_others(&mut self) {
        if let Self::Own(value) = self {
            *self = Self::Weak(Arc::downgrade(value));
        }
    }
}

/// Why the data of a disk may not survive a power failure of the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FlushFailure {
    pub(crate) error: String,
    /// The operator does not know about it yet.
    pub(crate) is_new: bool,
}

/// The writes of a disk that had failed and that the guest got no result for, from when the disk was
/// attached until it was removed, also over resets of the VM.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct LostWrites {
    /// Those that had not begun again after the last failure.
    pub(crate) failed: u64,
    /// Those that were tried again, without a result. Nobody knows what the host has written.
    pub(crate) unknown: u64,
}

/// The result of the last flush.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Flushed {
    Done,
    /// The text tells why.
    Failed(String),
    /// The disk is read-only, or the device is no disk.
    NotNeeded,
}

/// What a device has left. The device is gone, and its files are closed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Removed {
    pub(crate) flushed: Flushed,
    pub(crate) lost: LostWrites,
}

/// The rest of the work for a device. It knows what is done already, so that another thread can go on.
pub(super) struct Cleaning {
    functions: Vec<Arc<dyn PciFunction>>,
    ready: Option<Arc<PortDevice>>,
    io: Vec<UnfinishedIo>,
    left: Option<LeftOpen>,
    /// The guest still has the device.
    is_detached: bool,
    /// `None` if the flush has not begun.
    flushed: Option<Flushed>,
    lost: LostWrites,
    /// When to tell the operator that this takes long, unless that is done.
    pub(super) report_at: Option<Instant>,
    reply: mpsc::Sender<End>,
    /// The last field, so that everything else is gone first.
    in_use: PortInUse,
}

impl Cleaning {
    pub(super) fn new(device: RemovedDevice, reply: mpsc::Sender<End>) -> Self {
        let RemovedDevice {
            functions,
            ready,
            detached,
            io,
            report_at,
            in_use,
        } = device;
        Self {
            functions,
            ready,
            io,
            is_detached: detached.is_some(),
            left: detached,
            flushed: None,
            lost: LostWrites::default(),
            report_at,
            reply,
            in_use,
        }
    }

    pub(super) fn slot(&self) -> PciSlot {
        PciSlot::behind_port(self.in_use.port, 0)
    }

    pub(super) fn ports(&self) -> Weak<dyn Ports> {
        Weak::clone(&self.in_use.ports)
    }

    /// Before the device is dropped.
    pub(super) fn find_files(&mut self) {
        let mut files = self.functions.iter().filter_map(|f| f.left_open());
        if let Some(left) = files.next() {
            self.left = Some(left);
        }
        debug_assert!(
            files.next().is_none(),
            "only devices with one function can be removed"
        );
        drop(files);
        // After this, the value above is enough to find the file, and only that closes it.
        if let Some(device) = self.ready.take()
            && self.left.is_none()
        {
            self.left = Some(device.ready.left_open());
        }
    }

    /// It stays open as long as this exists.
    pub(super) fn file_to_flush(&self) -> Option<RawFd> {
        let may_flush = self.flushed.is_none() && !self.in_use.is_discarded;
        let is_open = self.left.as_ref().filter(|_| may_flush);
        is_open.and_then(|left| left.file.to_flush().map(|file| file.as_raw_fd()))
    }

    /// Goes on until the files are closed.
    pub(super) fn run(&mut self) {
        // First, because it keeps the RAM of its VM, and the next VM waits for that.
        while let Some(function) = self.functions.pop() {
            drop(function);
        }
        // It can still be in flight if the VM has ended.
        wait_until(|| self.io.iter().all(UnfinishedIo::is_done));
        while let Some(act) = self.left.as_mut().and_then(|left| left.first.pop_front()) {
            act();
        }
        if self.in_use.is_discarded {
            return self.close_unused();
        }
        if self.flushed.is_none() {
            self.flush();
        }
        if let Some(left) = &mut self.left {
            wait_until(|| left.file.close());
            self.lost = left.file.lost();
        }
        // The list of the VM does not have what an earlier VM has lost. This is before the port is free.
        if self.lost != LostWrites::default()
            && let Some(ports) = self.in_use.ports.upgrade()
        {
            ports.has_lost_writes(self.slot());
        }
    }

    /// The device was never in the VM, so the guest has written nothing with it, and the port can have
    /// another device. So nothing here may look like a failure of that one.
    fn close_unused(&mut self) {
        /// Much more than the threads of a device without I/O need.
        const PATIENCE: Duration = Duration::from_secs(1);
        let Some(left) = &mut self.left else {
            return;
        };
        let until = Instant::now() + PATIENCE;
        let mut is_closed = false;
        wait_until(|| {
            is_closed = left.file.close();
            is_closed || Instant::now() >= until
        });
        if !is_closed {
            // Whoever has it too can wait for this one in the same way, for example to clean up a device
            // that has used the file. Then that one closes it.
            left.file.leave_to_others();
            wait_until(|| left.file.close());
        }
    }

    fn flush(&mut self) {
        let Some(left) = self.left.as_mut().filter(|left| left.needs_flush()) else {
            self.flushed = Some(Flushed::NotNeeded);
            return;
        };
        // After a panic, nobody knows more, and a second flush could wrongly succeed. This is a failure
        // like others, so that the operator learns it and the file gets closed.
        let result = panic::catch_unwind(AssertUnwindSafe(|| left.file.flush()));
        let result = result.unwrap_or_else(|_| {
            Err(FlushFailure {
                error: "the flush has panicked".into(),
                is_new: true,
            })
        });
        let Err(FlushFailure { error, is_new }) = result else {
            self.flushed = Some(Flushed::Done);
            return;
        };
        let text = format!("cannot flush the disk after its removal: {error}");
        // Before the event, so that nothing can cause a second flush.
        self.flushed = Some(Flushed::Failed(error));
        if is_new && let Some(ports) = self.in_use.ports.upgrade() {
            let slot = self.slot();
            ports.report(Event::DiskError { slot, error: text });
        }
    }

    /// Everything is done. This tells it.
    pub(super) fn finish(self) {
        let removed = Removed {
            flushed: self.flushed.unwrap_or(Flushed::NotNeeded),
            lost: self.lost,
        };
        let (mut in_use, reply) = (self.in_use, self.reply);
        // The port is only free if the device is gone.
        in_use.gone = Some(match self.is_detached {
            true => Gone::Files(removed.clone()),
            false => Gone::Device(removed.clone()),
        });
        // First, so that whoever gets the result can use the port. After a panic, the port stays in use,
        // because nobody knows more. But nothing of the device is left, so the result comes all the same.
        let _ = panic::catch_unwind(AssertUnwindSafe(|| drop(in_use)));
        let _ = reply.send(match self.is_detached {
            true => End::Detached(removed),
            false => End::Removed(removed),
        });
    }
}

/// Asks again and again, because nobody tells it. The first times are close together, as the threads of
/// a device usually end within a moment.
fn wait_until(mut is_true: impl FnMut() -> bool) {
    const LONGEST: Duration = Duration::from_millis(500);
    let mut interval = Duration::from_millis(1);
    while !is_true() {
        thread::sleep(interval);
        interval = (interval * 2).min(LONGEST);
    }
}
