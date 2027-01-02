//! Changes of the devices behind root ports while the VM runs (6.1 in `07-hotplug.md`).
//!
//! A guest can give a device back at any time ([`Changes::begin_removal_by_guest`]). Nothing in the product
//! asks for a change from the side of the host yet: [`crate::machine`] can do it, but the arguments and the
//! API for it come later. What is left of a removed device goes to the [`Cleaner`].
//!
//! The devices are stopped and continue on the thread of an operation, and the control thread changes
//! the list of the devices. [`Changes`] keeps the two apart. It belongs to the state of the machine, so
//! one lock protects it. The control thread takes the changes from there when it may begin them, and
//! nobody ever waits with that lock.

mod check;
mod cleaner;
mod cleanup;
mod ready;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io;
use std::sync::{Arc, Weak, mpsc};
use std::time::{Duration, Instant};

use crate::control::Event;
use crate::host_work::UnfinishedIo;
use crate::pci::{NotBehindPort, PciFunction, PciSlot};

pub(crate) use self::check::Check;
pub(crate) use self::cleaner::{Cleaner, NotBegun};
use self::cleanup::Cleaning;
pub use self::cleanup::LeftOpen;
pub(crate) use self::cleanup::{
    FlushFailure, Flushed, IsShared, LostWrites, OpenFile, Reference, Removed,
};
#[cfg(test)]
pub(crate) use self::ready::tests as ready_tests;
pub(crate) use self::ready::{
    NewDevice, NotReady, PortDevice, ReadyDevice, add_checks_of_disks, add_checks_of_nics,
};

/// What somebody wants to change behind a port.
pub(crate) enum Wanted {
    /// Put a device there, with these functions. Whoever creates it must have finished everything that
    /// can fail or take long.
    ///
    /// **The device keeps the RAM of the VM that it was made for, and the next VM waits for that.** So
    /// whoever has it, before the change or because it was given back, has to drop it as soon as this VM
    /// is reset or ends. Otherwise the reset fails after 30 seconds. What the next VM shall have too, such
    /// as the open file of a disk, has to be kept separately.
    Add(Vec<Arc<dyn PciFunction>>),
    /// Take the device away.
    Remove,
    /// Take back what the device uses, such as the file of a disk, although the guest still has the device
    /// (4.2 in `07-hotplug.md`). It stays there, everything that the guest asks it for fails, and the guest
    /// is asked to give it back.
    ///
    /// If its I/O has not ended after this time, nothing is taken back, and the device works as before.
    Detach(Duration),
}

impl fmt::Debug for Wanted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Add(_) => "Add",
            Self::Remove => "Remove",
            Self::Detach(_) => "Detach",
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
    running: BTreeMap<u8, Running>,
    /// The ports whose change shall be taken back, although it has begun. Only [`Wanted::Detach`] can be.
    canceled: BTreeSet<u8>,
    /// In the order in which they came.
    waiting: Vec<(u8, W)>,
    /// The ports of the devices that came back and that nobody wanted. They were never in the list of the
    /// devices, so they keep neither their port nor a save, only whoever wants all files.
    discarded: Vec<u8>,
}

#[derive(Debug)]
struct Running {
    since: Instant,
    /// How many [`PortInUse`] there are. There can be two after [`Changes::detached`].
    parts: u32,
    /// The guest can still give the device back.
    is_detached: bool,
}

impl Running {
    fn new() -> Self {
        Self {
            since: Instant::now(),
            parts: 1,
            is_detached: false,
        }
    }
}

impl<W> Default for Changes<W> {
    fn default() -> Self {
        Self {
            running: BTreeMap::new(),
            canceled: BTreeSet::new(),
            waiting: Vec::new(),
            discarded: Vec::new(),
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
        let begun = std::mem::take(&mut self.waiting);
        self.running
            .extend(begun.iter().map(|(port, _)| (*port, Running::new())));
        begun
    }

    /// Begins a change that the caller has kept itself until now, and that nothing holds. There is no other
    /// one of this port.
    pub(crate) fn start(&mut self, port: u8) {
        let running = self.running.entry(port);
        running
            .and_modify(|running| {
                // Both have to end then. Only a defect leads here, and the next line stops a test, so
                // none checks this.
                debug_assert!(false, "a port has two changes");
                running.parts += 1;
            })
            .or_insert_with(Running::new);
    }

    /// The guest gives its device back. This begins at once, also while changes are held: the vCPU that
    /// does it waits, and only when it continues can it stop. Whoever holds the changes waits for the end
    /// of this one as for the others.
    ///
    /// Returns the change of this port that waited, which must get an answer. Returns an error if one has
    /// begun already.
    pub(crate) fn begin_removal_by_guest(&mut self, port: u8) -> Result<Option<W>, HasBegun> {
        match self.running.get_mut(&port) {
            Some(running) if running.is_detached => {
                running.is_detached = false;
                running.parts += 1;
            }
            Some(_) => return Err(HasBegun),
            None => {
                self.running.insert(port, Running::new());
            }
        }
        Ok(self.cancel(port))
    }

    /// The device of this port has nothing of the host any more, but the guest still has it, and can give
    /// it back before the change ends.
    pub(crate) fn detached(&mut self, port: u8) {
        if let Some(running) = self.running.get_mut(&port) {
            running.is_detached = true;
        }
    }

    /// A part of the change of this port is complete. The change is if there is no other part.
    pub(crate) fn end(&mut self, port: u8) {
        if let Some(running) = self.running.get_mut(&port) {
            running.parts -= 1;
            if running.parts == 0 {
                self.running.remove(&port);
                self.canceled.remove(&port);
            }
        }
    }

    /// Asks the control thread to take back a change that has begun. It does that if it still can. Returns
    /// false if there is none for this port.
    pub(crate) fn cancel_running(&mut self, port: u8) -> bool {
        let is_running = self.running.contains_key(&port);
        if is_running {
            self.canceled.insert(port);
        }
        is_running
    }

    /// Those that [`Self::cancel_running`] has got since the last call.
    pub(crate) fn take_canceled(&mut self) -> BTreeSet<u8> {
        std::mem::take(&mut self.canceled)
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
        self.running.iter().map(|(&port, r)| (port, r.since))
    }

    /// A device for this port has to be dropped, although it was never there.
    pub(crate) fn begin_discard(&mut self, port: u8) {
        self.discarded.push(port);
    }

    /// Nothing of it is left.
    pub(crate) fn end_discard(&mut self, port: u8) {
        if let Some(index) = self.discarded.iter().position(|other| *other == port) {
            self.discarded.swap_remove(index);
        }
    }

    #[cfg(test)]
    pub(crate) fn discarded_for_test(&self) -> &[u8] {
        &self.discarded
    }

    /// The ports of all devices that can still have open files although they are not in the list.
    pub(crate) fn with_files(&self) -> BTreeSet<u8> {
        self.running
            .keys()
            .chain(&self.discarded)
            .copied()
            .collect()
    }
}

/// Another change of the same port has begun.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct HasBegun;

/// Learns when a change is complete. All methods can lock the state of the machine.
pub(crate) trait Ports: Send + Sync {
    /// What has gone, if something has.
    fn change_ended(&self, port: u8, gone: Option<Gone>);

    /// Nothing is left of a device that nobody wanted back ([`Changes::begin_discard`]). `number` is the one
    /// of [`PortInUse::discarded`].
    fn discard_ended(&self, port: u8, number: Option<u64>);

    /// Failed writes of the removed device are lost. It can have been in an earlier VM when they failed.
    fn has_lost_writes(&self, slot: PciSlot);

    /// Sends the event, which is about a removed device, as soon as somebody can do that.
    fn report(&self, event: Event);

    /// Somebody waits for the guest ([`Cleaner::watch`]), and some time has passed. Returns whether this has
    /// to be called again.
    fn count_time(&self) -> bool {
        false
    }
}

/// What has gone with a change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Gone {
    /// The device that was removed. Nothing of it is left.
    Device(Removed),
    /// Only its files, which the host has taken back.
    Files(Removed),
}

/// Nobody waits for the end of a change.
struct Nobody;

impl Ports for Nobody {
    fn change_ended(&self, _: u8, _: Option<Gone>) {}

    fn discard_ended(&self, _: u8, _: Option<u64>) {}

    fn has_lost_writes(&self, _: PciSlot) {}

    fn report(&self, _: Event) {}
}

/// The change of a port lasts until this is dropped. **Never drop it with the lock of the machine**, which the
/// drop takes itself: the thread would wait for itself forever. That is also true for everything that has
/// one, like a [`Change`] and a [`RemovedDevice`].
pub(crate) struct PortInUse {
    port: u8,
    ports: Weak<dyn Ports>,
    /// The device was never behind the port, so this keeps only its files.
    is_discarded: bool,
    /// For who has asked for the device that is discarded.
    number: Option<u64>,
    /// What the clean-up of a removed device tells.
    gone: Option<Gone>,
}

impl PortInUse {
    pub(crate) fn new(port: u8, ports: Weak<dyn Ports>) -> Self {
        Self {
            port,
            ports,
            is_discarded: false,
            number: None,
            gone: None,
        }
    }

    /// After [`Changes::begin_discard`]. The number is passed on to [`Ports::discard_ended`].
    pub(crate) fn discarded(port: u8, number: Option<u64>, ports: Weak<dyn Ports>) -> Self {
        Self {
            port,
            ports,
            is_discarded: true,
            number,
            gone: None,
        }
    }
}

impl Drop for PortInUse {
    fn drop(&mut self) {
        if let Some(ports) = self.ports.upgrade() {
            match self.is_discarded {
                false => ports.change_ended(self.port, self.gone.take()),
                true => ports.discard_ended(self.port, self.number),
            }
        }
    }
}

/// A change that the control thread makes now.
pub(crate) struct Change {
    pub(crate) port: u8,
    pub(crate) wanted: Wanted,
    pub(crate) reply: mpsc::Sender<End>,
    /// The last field, so that everything else is gone first.
    pub(crate) in_use: PortInUse,
}

impl Change {
    /// The removal of a device that the guest gives back, if nobody else changes the devices of this
    /// VM. That is never so in a [`Machine`](crate::machine::Machine). The control thread drops the
    /// device when nobody uses it any more.
    pub(crate) fn removal_by_guest(port: u8) -> Self {
        Self {
            port,
            wanted: Wanted::Remove,
            reply: mpsc::channel().0,
            in_use: PortInUse::new(port, Weak::<Nobody>::new()),
        }
    }
}

/// Why the host cannot take back what a device uses while the guest still has it.
#[derive(Debug)]
pub enum NotDetachable {
    /// The device has no file.
    NoFile,
    /// It would need another thread, which the host refuses.
    Host(io::Error),
}

/// How a change has ended.
#[derive(Debug)]
pub(crate) enum End {
    /// The guest can find the device.
    Added,
    /// Nothing of the device is left, and its files are closed.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "the jobs that read this come later")
    )]
    Removed(Removed),
    /// The device has nothing of the host any more, and its files are closed. The guest still has it, and the
    /// port is in use until the guest gives it back or the VM is reset.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "the jobs that read this come later")
    )]
    Detached(Removed),
    /// The device as the control thread passes it on, for the tests of that.
    #[cfg(test)]
    PassedOn(RemovedDevice),
    /// Nothing was changed. This is what was wanted.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "the jobs that read this come later")
    )]
    NotMade(NotMade, Wanted),
}

/// Why a change was not made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NotMade {
    /// Somebody has taken it back.
    Canceled,
    /// The I/O of the device did not end in time, so nothing was taken back.
    TimedOut,
    /// The host gave no thread for it. This is the number of the error, if it has one.
    NoThread(Option<i32>),
    /// The VM was reset before it began. Whoever wanted it can use it for the next VM.
    Reset,
    /// It waited, and the VM has ended without another one.
    Ended,
    /// The port does not allow it.
    Refused(NotChanged),
    /// The VM has failed: before the change began, or because the host could not remove a BAR of a device
    /// or a vCPU did not leave one ([`UpdateError`](crate::pci_layout::UpdateError)).
    VmFailed,
}

/// Why the device behind a port was not replaced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NotChanged {
    /// There is no such port for hotplug.
    NoPort,
    /// Another device is there.
    InUse,
    /// There is no device to remove.
    Empty,
    /// The device has no file that the host could take back, or has none any more. Or the machine creates it
    /// again for each VM, and nobody can take the file of these back yet.
    NoFile,
    /// The devices are stopped. It is a defect that somebody has asked.
    Stopped,
    /// It is no device for this place.
    Device(NotBehindPort),
}

/// A device that the guest cannot reach any more, and that begins nothing new. The threads of the vCPUs
/// and of the operations do not use it.
///
/// The change of the port lasts until this is dropped: until then, the VM cannot be saved, and no other
/// device can come there. **It also keeps the RAM of its VM, and the next VM waits for that**, as for
/// [`Wanted::Add`]. So it goes to the [`Cleaner`] at once. Never drop it on the control thread, which
/// must not wait for the threads and files of a device.
pub(crate) struct RemovedDevice {
    functions: Vec<Arc<dyn PciFunction>>,
    /// What the next VM would have created the device from.
    ready: Option<Arc<PortDevice>>,
    /// What is left of a device that the guest still has. Then there are no `functions`.
    detached: Option<LeftOpen>,
    /// The I/O that was not finished when the VM ended. The next VM waits for it. Empty if the VM went on:
    /// then the device was removed after its I/O.
    pub(crate) io: Vec<UnfinishedIo>,
    /// When to tell the operator that something of the device is still there. `None` if that is done.
    pub(crate) report_at: Option<Instant>,
    pub(crate) in_use: PortInUse,
}

impl RemovedDevice {
    pub(crate) fn new(
        functions: Vec<Arc<dyn PciFunction>>,
        report_at: Instant,
        in_use: PortInUse,
    ) -> Self {
        Self {
            functions,
            ready: None,
            detached: None,
            io: Vec::new(),
            report_at: Some(report_at),
            in_use,
        }
    }

    /// What is left after [`PciFunction::detach`].
    pub(crate) fn detached(left: LeftOpen, report_at: Instant, in_use: PortInUse) -> Self {
        Self {
            detached: Some(left),
            ..Self::new(Vec::new(), report_at, in_use)
        }
    }

    /// Also cleans this up. Without functions, no VM has a device for it any more.
    pub(crate) fn with_ready(mut self, device: Option<Arc<PortDevice>>) -> Self {
        self.ready = device;
        self
    }

    #[cfg(test)]
    pub(crate) fn functions(&self) -> &[Arc<dyn PciFunction>] {
        &self.functions
    }
}

impl fmt::Debug for RemovedDevice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemovedDevice")
            .field("port", &self.in_use.port)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    /// Another change of the same port can go on while a device that nobody wanted is dropped. The end of
    /// one must not count as the end of the other.
    #[test]
    fn a_dropped_device_does_not_end_the_change_of_its_port() {
        #[derive(Default)]
        struct Shared(Mutex<Changes<u32>>);

        impl Ports for Shared {
            fn change_ended(&self, port: u8, _: Option<Gone>) {
                self.0.lock().unwrap().end(port);
            }

            fn discard_ended(&self, port: u8, _: Option<u64>) {
                self.0.lock().unwrap().end_discard(port);
            }

            fn has_lost_writes(&self, _: PciSlot) {}

            fn report(&self, _: Event) {}
        }

        let shared = Arc::new(Shared::default());
        let ports = || Arc::downgrade(&shared) as Weak<dyn Ports>;
        let ports_with = || {
            let changes = shared.0.lock().unwrap();
            (
                Vec::from_iter(changes.running().map(|(port, _)| port)),
                Vec::from_iter(changes.with_files()),
            )
        };
        for change_ends_first in [false, true] {
            {
                let mut changes = shared.0.lock().unwrap();
                changes.request(6, 1).unwrap();
                assert_eq!(changes.begin(false), [(6, 1)]);
                changes.begin_discard(6);
            }
            let change = PortInUse::new(6, ports());
            let discarded = PortInUse::discarded(6, None, ports());
            if change_ends_first {
                drop(change);
                assert_eq!(ports_with(), (vec![], vec![6]));
                drop(discarded);
            } else {
                drop(discarded);
                assert_eq!(ports_with(), (vec![6], vec![6]));
                drop(change);
            }
            assert_eq!(ports_with(), (vec![], vec![]));
        }
    }

    /// The guest gives a device back whose file the host has just taken. The port is free only when both
    /// parts are complete, in whatever order, and the next device starts from the beginning.
    #[test]
    fn a_port_is_free_after_both_parts() {
        let mut changes = Changes::default();
        for value in 0..2 {
            changes.request(6, value).unwrap();
            assert_eq!(changes.begin(false), [(6, value)]);
            assert!(matches!(changes.begin_removal_by_guest(6), Err(HasBegun)));
            changes.detached(6);
            assert!(matches!(changes.begin_removal_by_guest(6), Ok(None)));
            // The guest can do this only once.
            assert!(matches!(changes.begin_removal_by_guest(6), Err(HasBegun)));
            changes.end(6);
            assert_eq!(changes.running().count(), 1);
            changes.end(6);
            assert_eq!(changes.running().count(), 0);
        }
    }

    /// The change can end before the control thread sees that somebody wants to take it back. The next
    /// change of the port must not be taken back for that.
    #[test]
    fn a_cancellation_ends_with_its_change() {
        let mut changes = Changes::default();
        assert!(!changes.cancel_running(6));
        for port in [6, 7] {
            changes.request(port, ()).unwrap();
        }
        changes.begin(false);
        assert!(changes.cancel_running(6));
        assert!(changes.cancel_running(7));
        changes.end(6);
        changes.request(6, ()).unwrap();
        changes.begin(false);
        assert_eq!(changes.take_canceled(), BTreeSet::from([7]));
        assert!(changes.take_canceled().is_empty());
    }

    /// What 6.1 of `07-hotplug.md` calls the state of the devices, for one other port and for the port
    /// of the change.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum State {
        Usual,
        /// A change of this port has begun.
        Changing(u8),
        /// Somebody stops the devices, waits for the changes before that, or has stopped them.
        Stopped,
        /// The same while a change of this port goes on.
        StoppedWhileChanging(u8),
    }

    #[derive(Debug, PartialEq, Eq)]
    enum Answer {
        Begins,
        Waits,
        Busy,
    }

    /// The table of 6.1, for a change of port 6.
    #[test]
    fn each_state_has_its_answer() {
        use Answer::*;
        use State::*;
        for (state, expected) in [
            (Usual, Begins),
            (Changing(7), Begins),
            (Changing(6), Busy),
            (Stopped, Waits),
            (StoppedWhileChanging(7), Waits),
            (StoppedWhileChanging(6), Busy),
        ] {
            let mut changes = Changes::default();
            if let Changing(port) | StoppedWhileChanging(port) = state {
                changes.request(port, 0).unwrap();
                assert_eq!(changes.begin(false), [(port, 0)]);
            }
            let is_held = matches!(state, Stopped | StoppedWhileChanging(_));
            let answer = match changes.request(6, 1) {
                Err(1) => Busy,
                Ok(()) if changes.begin(is_held) == [(6, 1)] => Begins,
                Ok(()) => Waits,
                Err(_) => unreachable!(),
            };
            assert_eq!(answer, expected, "{state:?}");
            assert_eq!(changes.has_waiting(), answer == Waits);
        }
    }

    #[derive(Debug, Clone, Copy)]
    enum Step {
        Request(u8),
        End(u8),
        /// The guest gives the device back.
        GiveBack(u8),
        Cancel(u8),
        CancelAll,
        Hold,
        Release,
    }

    const STEPS: [Step; 10] = [
        Step::Request(6),
        Step::Request(7),
        Step::End(6),
        Step::End(7),
        Step::GiveBack(6),
        Step::Cancel(6),
        Step::Cancel(7),
        Step::CancelAll,
        Step::Hold,
        Step::Release,
    ];

    /// Every sequence of a few steps. No change begins while they are held, all that wait begin after
    /// that and in their order, each is answered exactly once, and a port never has two.
    #[test]
    fn no_sequence_loses_a_change() {
        const LENGTH: u32 = 6;
        for sequence in 0..STEPS.len().pow(LENGTH) {
            let steps = (0..LENGTH).map(|i| STEPS[sequence / STEPS.len().pow(i) % STEPS.len()]);
            check(steps);
        }
    }

    fn check(steps: impl Iterator<Item = Step> + Clone) {
        let mut changes = Changes::default();
        // The numbers of the requests.
        let (mut waiting, mut running) = (Vec::new(), Vec::<(u8, u32)>::new());
        let mut is_held = false;
        for (number, step) in (0..).zip(steps.clone()) {
            match step {
                Step::Request(port) => {
                    let mut all = waiting.iter().chain(&running);
                    let is_free = all.all(|&(p, _)| p != port);
                    let result = changes.request(port, number);
                    assert_eq!(
                        result.is_ok(),
                        is_free,
                        "{:?}",
                        steps.clone().collect::<Vec<_>>()
                    );
                    if is_free {
                        waiting.push((port, number));
                    }
                }
                Step::End(port) => {
                    changes.end(port);
                    running.retain(|(p, _)| *p != port);
                }
                // The guest does not wait, and it is not held: it cannot do that while it stands still.
                Step::GiveBack(port) => {
                    let result = changes.begin_removal_by_guest(port);
                    if running.iter().any(|(p, _)| *p == port) {
                        assert_eq!(result, Err(HasBegun));
                    } else {
                        let index = waiting.iter().position(|(p, _)| *p == port);
                        let expected = index.map(|index| waiting.remove(index).1);
                        assert_eq!(result, Ok(expected));
                        running.push((port, number));
                    }
                }
                Step::Cancel(port) => {
                    let index = waiting.iter().position(|(p, _)| *p == port);
                    let expected = index.map(|index| waiting.remove(index).1);
                    assert_eq!(changes.cancel(port), expected);
                }
                Step::CancelAll => {
                    assert_eq!(changes.cancel_all(), std::mem::take(&mut waiting));
                }
                Step::Hold => is_held = true,
                Step::Release => is_held = false,
            }
            // The control thread looks after each step.
            let begun = changes.begin(is_held);
            if is_held {
                assert_eq!(begun, []);
            } else {
                assert_eq!(begun, waiting);
                running.append(&mut waiting);
            }
            assert_eq!(changes.has_waiting(), !waiting.is_empty());
            let mut ports: Vec<_> = running.iter().map(|(port, _)| *port).collect();
            ports.sort_unstable();
            assert!(changes.running().map(|(port, _)| port).eq(ports));
        }
    }
}
