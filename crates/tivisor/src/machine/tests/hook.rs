//! Lets a test act at a point that would otherwise need luck.

use std::cell::RefCell;

/// A moment when the machine has no lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::machine) enum Point {
    /// [`Machine::run`](crate::machine::Machine::run) has begun, and the state tells about the VM.
    Begun,
    /// A restored VM has to continue, and the caller does not know that yet
    /// ([`Machine::before_continuing`](crate::machine::Machine::before_continuing)).
    Continues,
    /// A VM that starts from now on must not run before the pause ends.
    PauseWanted,
    /// All vCPUs are paused, but the pause does not know yet whether that is still true.
    Paused,
    /// The pause has succeeded, but its operation is not over.
    PauseDone,
    /// A resume may begin. A prepared VM continues from now on.
    ResumeWanted,
    /// A resume has let the vCPUs run, and does not know yet whether they do.
    Resumed,
    /// A resume has done its work, and next waits for the disks if there is a reason.
    WaitsForDisks,
    /// It is decided that the machine ends, and the RAM still exists.
    Over,
    /// The VM has ended with an error, and the machine has not acted on that.
    HasFailed,
    /// The machine has forgotten the last VM, and [`Machine::run`](crate::machine::Machine::run) has
    /// not returned.
    Forgotten,
    /// There must be no VM yet, because something of the last one is left. The machine has looked
    /// at least once and will look again.
    LastVmExists,
    /// The state says that the VM runs, but [`Event::Started`](crate::control::Event::Started) was
    /// not sent yet.
    Starting,
    /// It was sent, and the vCPUs do not run yet.
    Announced,
    /// Another process for the UEFI variables was asked to use them, and nobody has looked for its answer.
    ActivationAsked,
    /// The devices of a restored VM run, and its vCPUs do not run yet. Other VMs come here too.
    Restored,
    /// Somebody has read the state of the VM for [`MachineHandle::status`], and next asks its
    /// devices.
    ///
    /// [`MachineHandle::status`]: crate::machine::MachineHandle::status
    StatusRead,
    /// Somebody has read the state of the VM, and next asks its devices why it cannot be saved.
    StateRead,
    /// The control thread will create the devices that have to appear now.
    DevicesChosen,
    /// A device has stopped or needed too long, and the control thread next asks whether it may lose its files.
    MayDetach,
    /// It is decided that the device loses its files, and it still has them.
    DetachDecided,
    /// The VM has ended while a device had to stop, and the control thread next decides whether the next VM has
    /// it.
    TakesFromEndedVm,
    /// It has just decided that.
    TakenFromEndedVm,
    /// A save has a VM whose vCPUs are paused, and next waits for the changes of its devices that have
    /// begun.
    WaitsForChanges,
    /// A save has a VM whose vCPUs are paused, and this is before its first step.
    VcpusPaused,
    /// The same after the step that has read the clocks.
    ClocksRead,
    /// After the step that has stopped the devices.
    DevicesStopped,
    /// After the step that has read the vCPUs.
    VcpusRead,
    /// After the step that has read the devices.
    DevicesRead,
    /// Both files are written, but it is not decided whether the save has succeeded.
    Written,
    /// A save that has failed does not want the VM to be paused any more.
    Withdrawn,
    /// The save has succeeded, but still keeps the VM.
    Saved,
}

type Act = Box<dyn FnOnce()>;

thread_local! {
    static HOOK: RefCell<Option<(Point, Act)>> = const { RefCell::new(None) };
}

/// The next time that this thread reaches the point, it calls `act`.
pub(super) fn set(point: Point, act: impl FnOnce() + 'static) {
    HOOK.set(Some((point, Box::new(act))));
}

pub(in crate::machine) fn reach(point: Point) {
    let act = HOOK.with_borrow_mut(|hook| hook.take_if(|(p, _)| *p == point));
    if let Some((_, act)) = act {
        act();
    }
}
