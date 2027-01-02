//! Changes of the devices behind root ports, and whoever stops the devices (6.1 in `07-hotplug.md`).
//!
//! An operation stops the devices and lets them continue, and the control thread changes them. Both
//! decide with the lock of the machine whether they may begin, so they are never at work at the same
//! time:
//!
//! - From the start of a save, and as long as the operator pauses the VM ([`State::hold`]), no change
//!   begins. The control thread does not wait for that, but leaves the changes in the state. Whoever
//!   ends the pause lets it look again, after the devices have continued.
//! - A save waits until the changes that have begun are complete, before it stops the devices. A pause
//!   does not wait for them, because it does not stop the devices.

use std::collections::BTreeSet;
use std::sync::{Arc, Weak, mpsc};
use std::time::Instant;

use super::devices::Holder;
use super::{Action, Hold, MachineHandle, Operation, OperationError, Phase, Shared, State};
use crate::control::{Control, DeviceChanges, Event, FromEndedVm, MayDetach};
use crate::devices::{NotStopped, Unfinished};
use crate::hotplug::{
    Change, Cleaner, End, Gone, NotChanged, NotMade, PortDevice, PortInUse, Ports, RemovedDevice,
    Wanted,
};
use crate::limit::Limit;
use crate::pci::{PciFunction, PciSlot};
use crate::save::SaveError;
use crate::stop::REPEAT;

/// A change that has not begun.
#[derive(Debug)]
pub(super) struct Waiting {
    wanted: Wanted,
    reply: mpsc::Sender<End>,
}

/// Changes that will not begin. **Tell that only without the lock of the machine**: if nobody waits for
/// the answer, a device is dropped, and that waits for its threads.
#[must_use = "somebody waits for the answer"]
pub(super) struct Withdrawn(Vec<(u8, Waiting)>);

impl Withdrawn {
    pub(super) fn tell(self, reason: NotMade) {
        self.tell_or(reason, |_, _| {});
    }

    /// The same. `discard` gets what nobody waits for.
    fn tell_or(self, reason: NotMade, mut discard: impl FnMut(u8, Wanted)) {
        for (port, Waiting { wanted, reply }) in self.0 {
            if let Err(mpsc::SendError(End::NotMade(_, wanted))) =
                reply.send(End::NotMade(reason, wanted))
            {
                discard(port, wanted);
            }
        }
    }
}

/// Whether no change of the devices may begin, because somebody stops them, wants to, or has done that.
/// A disk that pauses the VM ([`State::disk_hold`]) does not count, because it can be the one to remove.
fn holds_changes(hold: Hold, is_saving: bool) -> bool {
    // A save that has failed withdraws its pause before its devices continue.
    hold != Hold::No || is_saving
}

impl State {
    pub(super) fn holds_changes(&self) -> bool {
        let action = self.operating.as_ref().map(|o| o.action);
        holds_changes(self.hold, action == Some(Action::Save))
    }

    /// Whether the VM is the one that the operator means, and stays for now. A failure of a vCPU is known
    /// before the vCPUs have to end, so both count.
    pub(super) fn has_changeable_devices(&self) -> bool {
        let vcpus = self.announced_vcpus();
        !self.is_last() && !self.reset && vcpus.is_some_and(|vcpus| !vcpus.is_ending())
    }

    /// Whether the guest can still use its devices, so that it can give one back.
    fn may_lose_devices(&self) -> bool {
        let is_running = |phase: &Phase| match phase {
            Phase::Running { vcpus, .. } => !vcpus.is_ending(),
            _ => false,
        };
        !self.is_last() && !self.reset && is_running(&self.phase)
    }

    /// Call this when something begins or ends to hold the changes, or there is a new one. The control thread
    /// then begins those that can begin.
    pub(super) fn look_at_changes(&mut self) {
        let can_begin = self.look_at_ports();
        if (can_begin || self.changes.has_waiting() && !self.holds_changes())
            && let Some(vcpus) = self.announced_vcpus()
        {
            vcpus.look_at_device_changes();
        }
    }

    /// The VM will not make the changes that wait, because it is reset or ends.
    pub(super) fn withdraw_changes(&mut self) -> Withdrawn {
        Withdrawn(self.changes.cancel_all())
    }
}

/// Lets the control thread get the changes that it may begin.
pub(super) fn connect(shared: Weak<Shared>, cleaner: Option<Arc<Cleaner>>, control: &mut Control) {
    control.change_devices_for(OfMachine { shared, cleaner });
}

struct OfMachine {
    shared: Weak<Shared>,
    /// `None` if there are no ports for hotplug, and so no device that can go.
    cleaner: Option<Arc<Cleaner>>,
}

impl DeviceChanges for OfMachine {
    fn begin(&mut self) -> Vec<Change> {
        let shared = self.shared.upgrade();
        shared.map_or_else(Vec::new, |shared| {
            let mut changes = shared.begin_changes();
            changes.extend(shared.begin_port_changes());
            changes
        })
    }

    fn added(&mut self, port: u8) {
        if let Some(shared) = self.shared.upgrade() {
            shared.added(port);
        }
    }

    fn not_added(
        &mut self,
        port: u8,
        functions: Vec<Arc<dyn PciFunction>>,
        reason: NotMade,
    ) -> Option<Vec<Arc<dyn PciFunction>>> {
        match self.shared.upgrade() {
            Some(shared) => shared.not_added(port, functions, reason),
            None => Some(functions),
        }
    }

    fn is_used(&mut self, port: u8) {
        if let Some(shared) = self.shared.upgrade() {
            shared.is_used(port);
        }
    }

    fn removed(&mut self, port: u8) -> Option<Arc<PortDevice>> {
        self.shared.upgrade()?.removed(port)
    }

    fn begin_removal_by_guest(&mut self, port: u8) -> Option<Change> {
        let shared = self.shared.upgrade()?;
        shared.begin_removal_by_guest(port, self.cleaner.as_deref())
    }

    fn canceled(&mut self) -> BTreeSet<u8> {
        let shared = self.shared.upgrade();
        shared.map_or_else(BTreeSet::new, |shared| {
            let mut state = shared.lock();
            let mut ports = state.changes.take_canceled();
            ports.extend(state.canceled_ports());
            ports
        })
    }

    fn may_detach(&mut self, port: u8, has_stopped: bool) -> MayDetach {
        match self.shared.upgrade() {
            Some(shared) => shared.may_detach(port, has_stopped),
            None => MayDetach::VmEnds,
        }
    }

    fn not_stopped(&mut self, port: u8) {
        if let Some(shared) = self.shared.upgrade() {
            shared.not_stopped(port);
        }
    }

    fn not_detached(&mut self, port: u8, reason: NotMade) {
        if let Some(shared) = self.shared.upgrade() {
            shared.not_detached(port, reason);
        }
    }

    fn take_from_ended_vm(&mut self, port: u8) -> FromEndedVm {
        match self.shared.upgrade() {
            Some(shared) => shared.take_from_ended_vm(port),
            None => FromEndedVm::Gone(None),
        }
    }

    fn may_lose_devices(&mut self) -> bool {
        let shared = self.shared.upgrade();
        shared.is_some_and(|shared| shared.lock().may_lose_devices())
    }

    fn detached(&mut self, port: u8) -> Option<Arc<PortDevice>> {
        self.shared.upgrade()?.detached(port)
    }

    fn clean_up(&mut self, device: RemovedDevice, reply: mpsc::Sender<End>) {
        debug_assert!(
            self.cleaner.is_some(),
            "a device without a port for hotplug"
        );
        if let Some(cleaner) = &self.cleaner {
            cleaner.clean(device, reply);
        }
    }

    fn discard(&mut self, port: u8, functions: Vec<Arc<dyn PciFunction>>) {
        debug_assert!(
            self.cleaner.is_some(),
            "a device without a port for hotplug"
        );
        if let (Some(shared), Some(cleaner)) = (self.shared.upgrade(), &self.cleaner) {
            shared.discard(port, functions, cleaner);
        }
    }
}

impl Shared {
    fn begin_changes(self: &Arc<Self>) -> Vec<Change> {
        let mut state = self.lock();
        let is_held = state.holds_changes() || !state.has_changeable_devices();
        let begun = state.changes.begin(is_held).into_iter();
        let ports = Arc::downgrade(self) as Weak<dyn Ports>;
        let change = |(port, Waiting { wanted, reply })| Change {
            port,
            wanted,
            reply,
            in_use: PortInUse::new(port, Weak::clone(&ports)),
        };
        begun.map(change).collect()
    }

    /// The guest gives the device behind this port back. This does not wait for the end of a pause or a
    /// save, which itself waits for the vCPU that has done this, and then for the end of the change.
    ///
    /// This is on the control thread. If nobody wants a device back, `cleaner` drops it.
    pub(super) fn begin_removal_by_guest(
        self: &Arc<Self>,
        port: u8,
        cleaner: Option<&Cleaner>,
    ) -> Option<Change> {
        let mut state = self.lock();
        // A VM that is about to end keeps its devices, so that the next one gets them.
        if !state.may_lose_devices() {
            return None;
        }
        // The rest of a change that has begun knows the device.
        let waiting = state.changes.begin_removal_by_guest(port).ok()?;
        drop(state);
        let mut change = Change::removal_by_guest(port);
        change.in_use = PortInUse::new(port, Arc::downgrade(self) as _);
        match waiting {
            // The guest was faster.
            Some(Waiting {
                wanted: Wanted::Remove,
                reply,
            }) => change.reply = reply,
            // It was wrong when it was asked for.
            Some(waiting @ Waiting { .. }) => {
                let reason = NotMade::Refused(NotChanged::InUse);
                Withdrawn(vec![(port, waiting)]).tell_or(reason, |port, wanted| {
                    if let (Wanted::Add(functions), Some(cleaner)) = (wanted, cleaner) {
                        self.discard(port, functions, cleaner);
                    }
                });
            }
            None => {}
        }
        Some(change)
    }

    /// The device was never in the VM. As for a removed one, whoever wants all files waits for its end.
    /// But there is no event if that takes long: another device can be behind the port.
    fn discard(
        self: &Arc<Self>,
        port: u8,
        functions: Vec<Arc<dyn PciFunction>>,
        cleaner: &Cleaner,
    ) {
        self.lock().changes.begin_discard(port);
        let in_use = PortInUse::discarded(port, None, Arc::downgrade(self) as _);
        let mut device = RemovedDevice::new(functions, Instant::now(), in_use);
        device.report_at = None;
        cleaner.clean(device, mpsc::channel().0);
    }
}

impl Ports for Shared {
    fn change_ended(&self, port: u8, gone: Option<Gone>) {
        // Both with one lock. Otherwise somebody who has waited for the end of the change could find the port
        // in use.
        let mut state = self.lock();
        if let Some(gone) = gone {
            state.has_gone(port, gone);
        }
        state.changes.end(port);
        drop(state);
        // A save can wait for this, and whoever wants the files of the devices.
        self.changed.notify_all();
    }

    fn discard_ended(&self, port: u8, number: Option<u64>) {
        let mut state = self.lock();
        state.changes.end_discard(port);
        if let Some(number) = number {
            state.addition_is_closed(number, Holder::CleanUp);
        }
        drop(state);
        self.changed.notify_all();
    }

    fn has_lost_writes(&self, slot: PciSlot) {
        self.lock().lost_with_removed.add(slot);
    }

    fn report(&self, event: Event) {
        let state = self.lock();
        state.late_events.add(event);
        if let Some(vcpus) = state.announced_vcpus() {
            vcpus.look_at_device_changes();
        }
    }

    fn count_time(&self) -> bool {
        self.count_guest_time()
    }
}

impl MachineHandle {
    /// Puts a device behind a root port or takes it away. This does not wait. The receiver gets the
    /// result.
    ///
    /// While the operator pauses the VM or saves it, the change waits. If the VM is reset or ends before
    /// it begins, it is given back ([`NotMade`]). A removal takes until its files are
    /// closed.
    ///
    /// `boot` is the number of the VM that the device was made for
    /// ([`ResetStatistics::count`](super::ResetStatistics::count)). A device
    /// uses the RAM and the interrupts of that VM, so no other one may get it. If there is another one
    /// already, the change is given back as if it had waited.
    ///
    /// The errors give the change back too. [`OperationError::Busy`]: there is another change of this
    /// port, or the VM is being reset.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "the jobs that ask for changes come later")
    )]
    pub(crate) fn change_device(
        &self,
        port: u8,
        wanted: Wanted,
        boot: u64,
    ) -> Result<mpsc::Receiver<End>, (OperationError, Wanted)> {
        let mut state = self.0.lock();
        let now = state.vm_state();
        if !now.allows(Action::Reconfigure) {
            return Err((OperationError::NotAllowed(now), wanted));
        }
        if state.is_last() {
            return Err((OperationError::Ended, wanted));
        }
        if !state.has_changeable_devices() {
            return Err((OperationError::Busy, wanted));
        }
        let (reply, result) = mpsc::channel();
        if state.statistics.count != boot {
            let _ = reply.send(End::NotMade(NotMade::Reset, wanted));
            return Ok(result);
        }
        if !state.has_hotplug {
            // The control thread would give the same answer. But if nobody waits for it then, there is no
            // `Cleaner` that could drop the device.
            let reason = NotMade::Refused(NotChanged::NoPort);
            let _ = reply.send(End::NotMade(reason, wanted));
            return Ok(result);
        }
        if let Wanted::Detach(_) = wanted
            && state.hotplug.has(port)
        {
            // The table of the ports would keep the file, and the change would never end. There is
            // `MachineHandle::detach_device` for these.
            let reason = NotMade::Refused(NotChanged::NoFile);
            let _ = reply.send(End::NotMade(reason, wanted));
            return Ok(result);
        }
        if let Err(Waiting { wanted, .. }) = state.changes.request(port, Waiting { wanted, reply })
        {
            return Err((OperationError::Busy, wanted));
        }
        state.look_at_changes();
        Ok(result)
    }

    /// Takes back a change of this port that has not begun, or that waits for the I/O of the device that the
    /// host wants back ([`Wanted::Detach`]). Returns false if there is no change. Otherwise the receiver of
    /// the result learns whether it was early enough ([`NotMade::Canceled`]).
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "the jobs that ask for changes come later")
    )]
    pub(crate) fn cancel_device_change(&self, port: u8) -> bool {
        let mut state = self.0.lock();
        let canceled = state.changes.cancel(port);
        let is_running = canceled.is_none() && state.changes.cancel_running(port);
        if is_running && let Some(vcpus) = state.announced_vcpus() {
            vcpus.look_at_device_changes();
        }
        drop(state);
        let found = canceled.is_some() || is_running;
        Withdrawn(canceled.map(|c| (port, c)).into_iter().collect()).tell(NotMade::Canceled);
        found
    }
}

impl Operation<'_> {
    /// Waits until the changes that have begun are complete. No other one can begin during this
    /// operation, which is a save. Otherwise a new device would not stop, and one that is removed would
    /// never answer.
    pub(super) fn wait_for_changes(&self, limit: &Limit<'_>) -> Result<(), SaveError> {
        #[cfg(test)]
        super::tests::hook::reach(super::tests::hook::Point::WaitsForChanges);
        loop {
            // Before the look at the state, so that the last one is after the end of the limit.
            let is_over = limit.is_over();
            let state = self.shared.lock();
            self.check(&state)?;
            let running = state.changes.running().map(|(port, since)| Unfinished {
                slot: PciSlot::behind_port(port, 0),
                since: Some(since),
            });
            let running: Vec<_> = running.collect();
            if running.is_empty() {
                return Ok(());
            }
            if is_over {
                return Err(SaveError::Devices(NotStopped::Unfinished(running)));
            }
            let left = limit.next_look().map_or(REPEAT, |look| {
                look.saturating_duration_since(Instant::now())
            });
            let _ = self.shared.changed.wait_timeout(state, left.min(REPEAT));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The rows of the table in 6.1 of `07-hotplug.md` for "stopping, stopped": from the start of a stop
    /// until the devices have continued, also after a pause that stops no device, and while a save has
    /// taken its pause back already. A disk is not among the reasons.
    #[test]
    fn a_pause_and_a_save_hold_the_changes() {
        for (hold, is_saving, expected) in [
            (Hold::No, false, false),
            (Hold::Wanted, false, true),
            (Hold::Complete, false, true),
            (Hold::No, true, true),
            (Hold::Wanted, true, true),
            (Hold::Complete, true, true),
        ] {
            assert_eq!(
                holds_changes(hold, is_saving),
                expected,
                "{hold:?} {is_saving}"
            );
        }
    }
}
