//! Changes of the devices behind root ports while the VM runs (6.1 in `07-hotplug.md`).
//!
//! Nothing in the product asks for such a change yet. The parts that use this come later.
//!
//! The devices are stopped and continue on the thread of an operation, and the control thread changes
//! the list of the devices. [`Changes`] keeps the two apart. It belongs to the state of the machine, so
//! one lock protects it. The control thread takes the changes from there when it may begin them, and
//! nobody ever waits with that lock.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, Weak, mpsc};
use std::time::Instant;

use crate::pci::{NotBehindPort, PciFunction};

/// What somebody wants to change behind a port.
pub(crate) enum Wanted {
    /// Put a device there, with these functions. Whoever creates it must have finished everything that
    /// can fail or take long.
    Add(Vec<Arc<dyn PciFunction>>),
    /// Take the device away.
    Remove,
}

impl fmt::Debug for Wanted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Add(_) => "Add",
            Self::Remove => "Remove",
        })
    }
}

/// Which changes are in progress and which ones have to wait. This only knows values, so that a test can
/// compare it with the table in the document. `W` is what the owner wants to keep for one that waits.
///
/// There is at most one change for each port, whether it waits or not. That limits the number of them, and
/// nobody has to know in which order two changes of one device happen.
#[derive(Debug)]
pub(crate) struct Changes<W> {
    /// The ports, and since when. A change begins when the device is shown or taken away, and ends when
    /// nothing of a removed device is left. Waiting for the guest is not a part of it.
    running: BTreeMap<u8, Instant>,
    /// In the order in which they came.
    waiting: Vec<(u8, W)>,
}

impl<W> Default for Changes<W> {
    fn default() -> Self {
        Self {
            running: BTreeMap::new(),
            waiting: Vec::new(),
        }
    }
}

impl<W> Changes<W> {
    /// Notes the change. [`Self::begin`] tells when it may begin. Returns it if there is another one for
    /// this port.
    pub(crate) fn request(&mut self, port: u8, wanted: W) -> Result<(), W> {
        if self.running.contains_key(&port) || self.waiting.iter().any(|(p, _)| *p == port) {
            return Err(wanted);
        }
        self.waiting.push((port, wanted));
        Ok(())
    }

    /// The changes that begin now, in the order in which they came. `is_held` tells whether somebody
    /// stops the devices or wants to, or has stopped them. Changes of other devices never delay one.
    pub(crate) fn begin(&mut self, is_held: bool) -> Vec<(u8, W)> {
        if is_held {
            return Vec::new();
        }
        let now = Instant::now();
        let begun = std::mem::take(&mut self.waiting);
        self.running
            .extend(begun.iter().map(|(port, _)| (*port, now)));
        begun
    }

    /// The change of this port is complete.
    pub(crate) fn end(&mut self, port: u8) {
        self.running.remove(&port);
    }

    /// Takes back a change that has not begun.
    pub(crate) fn cancel(&mut self, port: u8) -> Option<W> {
        let index = self.waiting.iter().position(|(p, _)| *p == port)?;
        Some(self.waiting.remove(index).1)
    }

    /// Takes all back that have not begun.
    pub(crate) fn cancel_all(&mut self) -> Vec<(u8, W)> {
        std::mem::take(&mut self.waiting)
    }

    pub(crate) fn has_waiting(&self) -> bool {
        !self.waiting.is_empty()
    }

    /// The ports whose changes have begun, and since when. As long as there is one, nobody may stop the
    /// devices.
    pub(crate) fn running(&self) -> impl Iterator<Item = (u8, Instant)> {
        self.running.iter().map(|(&port, &since)| (port, since))
    }
}

/// Learns when a change is complete.
pub(crate) trait Ports: Send + Sync {
    /// This can lock the state of the machine.
    fn change_ended(&self, port: u8);
}

/// The change of a port lasts until this is dropped. **Never drop it with the lock of the machine.**
pub(crate) struct PortInUse {
    port: u8,
    ports: Weak<dyn Ports>,
}

impl PortInUse {
    pub(crate) fn new(port: u8, ports: Weak<dyn Ports>) -> Self {
        Self { port, ports }
    }
}

impl Drop for PortInUse {
    fn drop(&mut self) {
        if let Some(ports) = self.ports.upgrade() {
            ports.change_ended(self.port);
        }
    }
}

/// A change that the control thread makes now.
pub(crate) struct Change {
    pub(crate) port: u8,
    pub(crate) wanted: Wanted,
    /// If nobody waits for the result any more, the control thread drops the device, which can take long.
    pub(crate) reply: mpsc::Sender<End>,
    /// The last field, so that everything else is gone first.
    pub(crate) in_use: PortInUse,
}

/// How a change has ended.
#[derive(Debug)]
pub(crate) enum End {
    /// The guest can find the device.
    Added,
    Removed(RemovedDevice),
    /// Nothing was changed. This is what was wanted.
    NotMade(NotMade, Wanted),
}

/// Why a change was not made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NotMade {
    /// Somebody has taken it back.
    Canceled,
    /// It waited, and the VM was reset. Whoever wanted it can use it for the next VM.
    Reset,
    /// It waited, and the VM has ended without another one.
    Ended,
    /// The port does not allow it.
    Refused(NotChanged),
    /// The host could not remove a BAR of a device, or a vCPU did not leave one, so the VM ends
    /// ([`UpdateError`](crate::pci_layout::UpdateError)).
    VmFailed,
}

/// Why the device behind a port was not replaced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NotChanged {
    /// There is no such root port.
    NoPort,
    /// Another device is there.
    InUse,
    /// There is no device to remove.
    Empty,
    /// The devices are stopped. It is a defect that somebody has asked.
    Stopped,
    /// It is no device for this place.
    Device(NotBehindPort),
}

/// A device that the guest cannot reach any more, and that begins nothing new. The threads of the vCPUs
/// and of the operations do not use it.
///
/// The change of the port lasts until this is dropped: until then, the VM cannot be saved, and no other
/// device can come there. Whoever has it drops the last reference to the device, on a thread that may
/// wait. The files of the device are closed then.
pub(crate) struct RemovedDevice {
    pub(crate) functions: Vec<Arc<dyn PciFunction>>,
    /// The VM has ended before the I/O of the device and the last access to it. The next VM waits for the
    /// I/O.
    pub(crate) vm_has_ended: bool,
    pub(crate) in_use: PortInUse,
}

impl fmt::Debug for RemovedDevice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemovedDevice")
            .field("port", &self.in_use.port)
            .field("vm_has_ended", &self.vm_has_ended)
            .finish_non_exhaustive()
    }
}
