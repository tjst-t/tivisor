//! Pauses the VM because a disk keeps a write that has failed (S-J5), without waiting for anything:
//! this runs on the control thread, which the vCPUs need for their pause.
//!
//! The reason is separate from the pause of the operator ([`State::hold`]). While one of the two is
//! there, no vCPU runs. The reason stays until [`MachineHandle::resume_from`](super::MachineHandle)
//! removes it or the VM is reset, but it is withdrawn if the guest resets the disk before all vCPUs
//! are paused, or if the last disk that waits is removed: there is nothing left to try again then.

use std::sync::Weak;

use super::{Hold, Shared, State};
use crate::control::{Control, DiskPauseStep, Event};
use crate::pci::PciSlot;
use crate::vcpu_threads::ThreadsHandle;

/// Lets the control thread pause the VM.
pub(super) fn connect(shared: Weak<Shared>, control: &mut Control) {
    control.on_disk_pause(move |step| {
        let Some(shared) = shared.upgrade() else {
            return;
        };
        match step {
            DiskPauseStep::Begin => shared.begin_disk_pause(),
            DiskPauseStep::VcpusPaused => shared.complete_disk_pause(),
            DiskPauseStep::DiskRemoved => shared.end_disk_pause(),
        }
    });
}

/// The PCI slots of the disks that could not write what the guest wanted. The guest has never got a
/// result for these writes. One write is never in two lists, but a disk can be.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FailedWrites {
    /// The disk keeps the writes, and they are lost with the VM.
    pub waiting: Vec<PciSlot>,
    /// The disk tries the writes again, and does not have all the results yet. Nobody knows what it
    /// has written.
    pub unknown: Vec<PciSlot>,
    /// The writes are lost, because the guest has reset the disk before they were repeated
    /// successfully. It can have written the same again after that, but only the guest knows this. A
    /// reset of the VM begins a new list.
    pub dropped: Vec<PciSlot>,
    /// The disk was removed, and nobody knows that all of these writes were repeated successfully
    /// before. It can have been in an earlier VM of the machine, and there can be another device in the
    /// slot now.
    pub removed: Vec<PciSlot>,
}

impl State {
    /// Whether a disk of the VM keeps failed requests that have to pause it.
    pub(super) fn disk_waits(&self) -> bool {
        !self.waiting_disks().is_empty()
    }

    /// The slots of these disks, if there is a VM.
    pub(super) fn waiting_disks(&self) -> Vec<PciSlot> {
        let progress = self.progress.as_ref();
        progress.map_or_else(Vec::new, |progress| progress.disks.slots())
    }

    /// See [`super::MachineHandle::failed_writes`], but always those of now.
    pub(super) fn failed_writes(&self) -> FailedWrites {
        match &self.progress {
            Some(progress) => progress.disks.failed_writes(),
            None => FailedWrites {
                removed: self.lost_with_removed.slots(),
                ..FailedWrites::default()
            },
        }
    }

    /// Whether nobody wants the vCPUs to be paused.
    pub(super) fn may_run(&self) -> bool {
        self.hold == Hold::No && self.disk_hold == Hold::No
    }

    /// After a reason has gone: lets the vCPUs run if it was the last one, and otherwise tells the
    /// others. This has no effect on a VM that runs or ends.
    pub(super) fn continue_if_allowed(&mut self, vcpus: &ThreadsHandle) {
        if self.may_run() {
            self.run_vcpus(vcpus);
        } else {
            vcpus.send_event(Event::PauseReasonsChanged(self.pause_reasons()));
        }
    }

    /// The guest gets the time to turn its power off, so no disk may pause it any more. The disk
    /// that waits can delay that until the end of this time. A pause that is complete stays.
    pub(super) fn withdraw_disk_pause(&mut self) {
        if self.disk_hold == Hold::Wanted {
            self.disk_hold = Hold::No;
            if let Some(vcpus) = self.announced_vcpus().cloned()
                && self.may_run()
            {
                self.run_vcpus(&vcpus);
            }
        }
    }
}

impl Shared {
    fn begin_disk_pause(&self) {
        #[cfg(test)]
        std::thread::sleep(*self.disk_pause_delay.lock().unwrap());
        let mut state = self.lock();
        // Another disk, or another write of this one, can have begun it already.
        if state.cancels_operations || state.disk_hold != Hold::No || !state.disk_waits() {
            return;
        }
        let vcpus = state.announced_vcpus().cloned();
        if let Some(vcpus) = vcpus.filter(|vcpus| !vcpus.is_ending()) {
            state.disk_hold = Hold::Wanted;
            state.guest_stops();
            vcpus.pause_and_tell();
            drop(state);
            // This is not the last reference, because the control thread of the VM is here.
            drop(vcpus);
        }
    }

    fn complete_disk_pause(&self) {
        let mut state = self.lock();
        let Some(vcpus) = state.announced_vcpus().cloned() else {
            return;
        };
        if state.disk_hold != Hold::Wanted || !vcpus.is_paused() {
            return;
        }
        if state.disk_waits() {
            state.disk_hold = Hold::Complete;
            vcpus.send_event(Event::PauseReasonsChanged(state.pause_reasons()));
        } else {
            state.disk_hold = Hold::No;
            if state.may_run() {
                state.run_vcpus(&vcpus);
            }
        }
        drop(state);
        // Whoever resumes the VM can wait for this.
        self.changed.notify_all();
    }

    /// A device was removed. If it was the last disk that waits, nobody can remove the reason any more.
    /// A pause that is not complete yet ends itself.
    fn end_disk_pause(&self) {
        let mut state = self.lock();
        let Some(vcpus) = state.announced_vcpus().cloned() else {
            return;
        };
        if state.disk_hold != Hold::Complete || state.disk_waits() {
            return;
        }
        state.disk_hold = Hold::No;
        state.continue_if_allowed(&vcpus);
        drop(state);
        self.changed.notify_all();
        // This is not the last reference, because the control thread of the VM is here.
        drop(vcpus);
    }
}
