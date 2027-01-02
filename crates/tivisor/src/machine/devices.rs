//! What is behind the ports for hotplug, in this VM and in the next one, and who waits for a change of it
//! (chapters 3, 4 and 6 in `07-hotplug.md`).
//!
//! [`Ports`] is a part of the state of the machine, and its lock protects it. So a change, the phase of its
//! job and the choice of the devices for the next VM never contradict each other. It knows only values, and
//! never waits. Whoever calls it does the work, without the lock: it creates the devices, and it gives what
//! comes back to the [`Cleaner`](crate::hotplug::Cleaner).
//!
//! **Whoever has asked for a change learns its steps with the lock of the machine** ([`Listener`]).

#[cfg(test)]
mod model;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::mem;
use std::sync::Arc;
use std::time::Duration;

use crate::control::MayDetach;

/// Gets the steps of a change. After [`Step::Ended`], there is none.
///
/// This is called with the lock of the machine. **It may lock the jobs and nothing else, and must not wait,
/// make a system call or send an event.** It must not use a [`MachineHandle`](super::MachineHandle), which
/// would wait for that lock forever. A test build finds that ([`Shared::lock`](super::Shared::lock)).
pub(crate) type Listener<R> = Box<dyn FnMut(Step<R>) + Send>;

/// `R` is what the clean-up of a device tells.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Step<R> {
    Phase(Phase),
    /// The guest uses the new device.
    Added,
    /// Nothing of the device is left that others could want, and its files are closed.
    Removed(R),
    Failed(Failure),
    /// Somebody has taken the change back, or does not wait for the guest any more.
    Canceled,
    /// The VM ends. Something of a device can still be there.
    Ending,
}

/// What a change waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Phase {
    /// The file of a new device is checked and locked.
    Checking,
    /// The guest must be ready to learn of devices.
    WaitingForOs,
    /// Somebody has paused the VM or saves it.
    WaitingForResume,
    /// The guest knows of the change.
    WaitingForGuest,
    /// The I/O of a device must end, so that the host can take back what it uses.
    WaitingForIo,
    /// The guest cannot reach the files of the device any more, and nobody can take that back.
    Destroying,
}

/// Why a change has not succeeded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Failure {
    NotCreated(NotCreated),
    /// The guest was never ready to learn of devices. It has not seen this one.
    GuestNotStarted,
    /// The device is there, but the guest has not done its part.
    GuestDidNotRespond,
    /// The guest has given the new device back, and never used it.
    RemovedByGuest,
    /// The I/O of the device did not end in time. The device works as before.
    IoNotFinished,
    /// The host could not stop the device. It works as before. The text is for people.
    NotRemoved(String),
    VmFailed,
}

impl Failure {
    /// The code in the API (8.2).
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "the jobs that ask for changes come later")
    )]
    pub(crate) fn code(&self) -> &'static str {
        match self {
            Self::NotCreated(NotCreated { cause, .. }) => match cause {
                Cause::UsedByVm | Cause::Locked => "DeviceInUse",
                Cause::Unusable | Cause::NoRoom | Cause::TimedOut | Cause::Host | Cause::Defect => {
                    "DeviceNotCreated"
                }
            },
            Self::GuestNotStarted => "GuestNotStarted",
            Self::GuestDidNotRespond => "GuestDidNotRespond",
            Self::RemovedByGuest => "RemovedByGuest",
            Self::IoNotFinished => "IoNotFinished",
            Self::NotRemoved(_) => "DeviceNotRemoved",
            Self::VmFailed => "VmFailed",
        }
    }
}

/// Why a VM does not get a device. Only the cause may decide about anything. The text is for people.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NotCreated {
    pub(crate) cause: Cause,
    pub(crate) text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Cause {
    /// Another device of this VM has the same disk or tap, or still closes it.
    UsedByVm,
    /// Somebody else has locked the disk.
    Locked,
    /// It is the wrong file, or an option does not fit.
    Unusable,
    /// The VM has not enough addresses or threads for it.
    NoRoom,
    /// The host did not finish the checks in time.
    TimedOut,
    /// The host refused something, such as a thread.
    Host,
    /// This must not happen.
    Defect,
}

impl Cause {
    pub(crate) fn with(self, text: impl ToString) -> NotCreated {
        NotCreated {
            cause: self,
            text: text.to_string(),
        }
    }
}

fn tell<R>(listener: &mut Listener<R>, step: Step<R>) {
    #[cfg(test)]
    let _inside = super::port_devices::InListener::new();
    listener(step);
}

/// What a removal waits for that the guest does not know of yet. It learns it at once unless the VM is held.
fn phase_of_removal(is_held: bool) -> Phase {
    match is_held {
        true => Phase::WaitingForResume,
        false => Phase::WaitingForGuest,
    }
}

/// The same if the host takes the files back.
fn phase_of_detach(is_held: bool) -> Phase {
    match is_held {
        true => Phase::WaitingForResume,
        false => Phase::WaitingForIo,
    }
}

/// A change that somebody waits for.
struct Job<R> {
    /// See [`Ports::cancel`].
    number: u64,
    listener: Listener<R>,
    phase: Phase,
    /// How long the guest may take, for each thing that it has to do. If the host takes the files back, how
    /// long the I/O may take, which the control thread counts.
    limit: Duration,
    /// How long it has taken, without the time in which the VM did not run. A reset does not change this.
    waited: Duration,
}

impl<R> Job<R> {
    fn new(number: u64, mut listener: Listener<R>, limit: Duration, phase: Phase) -> Self {
        tell(&mut listener, Step::Phase(phase));
        Self {
            number,
            listener,
            phase,
            limit,
            waited: Duration::ZERO,
        }
    }

    fn enter(&mut self, phase: Phase) {
        if self.phase != phase {
            self.phase = phase;
            tell(&mut self.listener, Step::Phase(phase));
        }
    }

    fn end(mut self, step: Step<R>) {
        tell(&mut self.listener, step);
    }

    fn waits_for_guest(&self) -> bool {
        matches!(self.phase, Phase::WaitingForOs | Phase::WaitingForGuest)
    }

    /// Whether the guest has taken too long.
    fn is_late(&self) -> bool {
        self.waits_for_guest() && self.waited >= self.limit
    }
}

/// What is behind one port.
enum Place<D, R> {
    Empty,
    /// A device comes when its check has succeeded. Nobody can put it into a VM before that, because it does
    /// not exist.
    Checking {
        job: Job<R>,
    },
    /// The device waits for the guest or for the end of a pause. The smallest `order` comes first.
    Ready {
        device: Arc<D>,
        job: Job<R>,
        order: u64,
    },
    /// The VM has the device, or gets it now.
    Chosen(Chosen<D, R>),
    /// The guest cannot reach the device any more, and something of it is still there.
    Leaving {
        job: Option<Job<R>>,
    },
    /// There is no device. Somebody waits for the files of the one that should have come, and that this has
    /// taken back.
    Closing {
        /// Of the addition.
        number: u64,
        job: Job<R>,
    },
    /// The host has taken the files back, and the guest may still have the device.
    Detached(Detached<R>),
    /// Nothing of the device is left, but whoever had to learn that has panicked. Nobody knows what is true
    /// then, so this port does not change any more (4.3).
    Stuck,
}

impl<D, R> Place<D, R> {
    /// The number of the job, if there is one.
    fn job_number(&self) -> Option<u64> {
        let job = match self {
            Self::Checking { job } | Self::Ready { job, .. } | Self::Closing { job, .. } => {
                Some(job)
            }
            Self::Chosen(chosen) => match &chosen.wait {
                Wait::No => None,
                Wait::Use(job) | Wait::Removal { job, .. } | Wait::Detach { job, .. } => Some(job),
            },
            Self::Leaving { job } => job.as_ref(),
            Self::Detached(detached) => detached.job.as_ref(),
            Self::Empty | Self::Stuck => None,
        };
        job.map(|job| job.number)
    }

    /// Why nobody can put a device there.
    fn why_not_free(&self) -> Option<Refusal> {
        Some(match self {
            Self::Empty => return None,
            Self::Checking { .. } | Self::Ready { .. } => Refusal::Adding { is_shown: false },
            Self::Chosen(chosen) => match chosen.wait {
                Wait::No => Refusal::HasDevice,
                Wait::Use(_) => Refusal::Adding { is_shown: true },
                Wait::Removal { .. } | Wait::Detach { .. } => Refusal::Removing,
            },
            Self::Leaving { .. } | Self::Closing { .. } => Refusal::Removing,
            Self::Detached(detached) => match detached.job {
                Some(_) => Refusal::Removing,
                None => Refusal::Detached,
            },
            Self::Stuck => Refusal::Stuck,
        })
    }
}

struct Chosen<D, R> {
    device: Arc<D>,
    /// Of the addition. Nobody uses that of a device from the start.
    number: u64,
    /// A guest could find it. Otherwise it is closed if the VM fails.
    was_shown: bool,
    wait: Wait<R>,
    /// The guest was asked to give it back, and the next VM does not get it.
    is_requested: bool,
}

/// The place where a device was, and what was there.
type Taken<'a, D, R> = (&'a mut Place<D, R>, Chosen<D, R>);

/// What somebody waits for, with a device that the VM has.
enum Wait<R> {
    No,
    /// For the guest to use it.
    Use(Job<R>),
    /// For the guest to give it back.
    Removal {
        job: Job<R>,
        /// The guest was told for this job ([`Begin::Ask`]).
        is_asked: bool,
    },
    /// For the host to take the files back.
    Detach {
        job: Job<R>,
        step: DetachStep,
    },
}

/// How far the control thread is with taking back what a device uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DetachStep {
    /// It does not know of it.
    Waits,
    /// It waits for the I/O ([`Begin::Detach`]).
    Stops,
    /// The same, but it has to let the device continue.
    Canceled,
    /// The I/O has ended, and the device loses its files now. It is too late for anything else.
    Decided,
}

/// A device without files.
struct Detached<R> {
    guest: GuestPart,
    /// What the clean-up of the files has told. `None` while they are open.
    result: Option<R>,
    /// While the files are open, somebody waits for that. After it, for the guest.
    job: Option<Job<R>>,
    /// The guest was told for the job that waits for it.
    is_asked: bool,
}

/// What is left of a device without files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GuestPart {
    /// The guest can find it.
    Present,
    /// The guest has given it back. [`Ports::destroyed`] follows.
    Leaving,
    /// Nothing. It has gone with its VM.
    Gone,
}

/// A part of a device that ends for itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Part {
    /// See [`Ports::destroyed`].
    Device,
    /// See [`Ports::files_closed`].
    Files,
}

impl<R> Wait<R> {
    fn job(&mut self) -> Option<&mut Job<R>> {
        match self {
            Self::No => None,
            Self::Use(job) | Self::Removal { job, .. } | Self::Detach { job, .. } => Some(job),
        }
    }

    fn take(&mut self) -> Option<Job<R>> {
        match mem::replace(self, Self::No) {
            Self::No => None,
            Self::Use(job) | Self::Removal { job, .. } | Self::Detach { job, .. } => Some(job),
        }
    }
}

/// Why a change cannot be asked for.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Refusal {
    NoPort,
    /// There is no device to remove.
    Empty,
    /// There is a device, and nobody waits for anything.
    HasDevice,
    /// Somebody waits for a new device. If it is shown, the VM has it or gets it now, so it is too late to
    /// take it back without the guest.
    Adding {
        is_shown: bool,
    },
    /// Somebody waits for the removal of the device, or for a new device, something of the last one is left.
    Removing,
    /// The guest has not given the last device back, whose files the host has taken. A reset also ends that.
    Detached,
    /// So many new devices wait or are still open that no other one may come ([`MOST_UNSEEN`]).
    TooMany,
    /// The port cannot change any more.
    Stuck,
}

/// What can be done now.
#[derive(Debug)]
pub(super) enum Begin<D> {
    /// Create this device and show it. [`Ports::shown`] or [`Ports::not_shown`] follows.
    Show(u8, Arc<D>),
    /// Ask the guest to give this one back.
    Ask(u8),
    /// Take back what this one uses, if its I/O ends within this time. [`Ports::may_detach`] and
    /// [`Ports::detached`] follow, or [`Ports::not_detached`].
    Detach(u8, Duration),
}

/// What [`Ports::cancel`] has done.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Cancel {
    /// The job has ended with [`Step::Canceled`].
    Done,
    /// The device will work again soon, and then the job ends with [`Step::Canceled`]. It can still end in
    /// another way, for example because the guest gives the device back.
    Asked,
    /// The device goes, and nobody can take that back.
    TooLate,
    /// The job has ended, or there was none with this number.
    Unknown,
}

/// The devices of the next VM.
#[derive(Debug)]
pub(super) struct Next<D> {
    /// What it gets, in the order of the ports.
    pub(super) devices: Vec<(u8, Arc<D>)>,
    /// What it does not get any more. [`Ports::destroyed`] follows for each.
    pub(super) leaving: Vec<(u8, Arc<D>)>,
}

/// The devices that no VM gets, for example because the VM has failed. They were never shown. Somebody has
/// to close them, and [`Ports::closed`] follows for each.
pub(super) type Unused<D> = Vec<UnusedDevice<D>>;

#[derive(Debug)]
pub(super) struct UnusedDevice<D> {
    pub(super) port: u8,
    /// Of its addition.
    pub(super) number: u64,
    pub(super) device: Arc<D>,
}

/// Who still has the file of a device that no VM gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Holder {
    /// The thread that checks it, which can hang.
    Check,
    /// The clean-up of [`Unused`].
    CleanUp,
}

/// How many new devices there can be that no guest has seen, together with those that nobody wants any more
/// and that are not closed yet. Without this, somebody who adds devices and takes them back could fill the
/// process with files and threads that a storage without answers never lets go.
pub(crate) const MOST_UNSEEN: usize = 8;

/// Somebody still has the file of an addition that nobody wants any more.
#[derive(Debug)]
struct Closing {
    port: u8,
    number: u64,
    holder: Holder,
}

pub(super) struct Ports<D, R> {
    places: BTreeMap<u8, Place<D, R>>,
    /// The ports whose disk was there from the start and never went away. Only those can be in the
    /// `bootorder` of the next VM (3.3).
    from_start: BTreeSet<u8>,
    /// Counts the jobs and the devices.
    count: u64,
    /// The additions that nobody wants any more, whose files can be open.
    closing: Vec<Closing>,
}

impl<D, R> Default for Ports<D, R> {
    fn default() -> Self {
        Self {
            places: BTreeMap::new(),
            from_start: BTreeSet::new(),
            count: 0,
            closing: Vec::new(),
        }
    }
}

impl<D, R: Clone> Ports<D, R> {
    /// These ports, with the devices from the start of the process. Fails with a port that is there twice.
    pub(super) fn new(ports: impl IntoIterator<Item = (u8, Option<D>)>) -> Result<Self, u8> {
        let mut table = Self::default();
        for (port, device) in ports {
            let place = match device {
                None => Place::Empty,
                Some(device) => {
                    table.from_start.insert(port);
                    Place::Chosen(Chosen {
                        device: Arc::new(device),
                        number: 0,
                        // The process has locked it for this VM, whatever happens to the first guest.
                        was_shown: true,
                        wait: Wait::No,
                        is_requested: false,
                    })
                }
            };
            if table.places.insert(port, place).is_some() {
                return Err(port);
            }
        }
        Ok(table)
    }

    /// The slots of the ports, in ascending order.
    pub(super) fn slots(&self) -> impl Iterator<Item = u8> {
        self.places.keys().copied()
    }

    /// After [`Self::new`], for a VM that continues from saved data. The guest was asked to give this device
    /// back, and nobody waits for that any more, or the disk from the start was away.
    pub(super) fn set_restored(&mut self, port: u8, is_requested: bool, leaves_boot_order: bool) {
        if leaves_boot_order {
            self.from_start.remove(&port);
        }
        if let Some(chosen) = self.chosen(port) {
            chosen.is_requested = is_requested;
        }
    }

    /// The number that [`Self::request_device`] returns next, or why that would fail now.
    pub(super) fn next_number(&self, port: u8) -> Result<u64, Refusal> {
        let place = self.places.get(&port).ok_or(Refusal::NoPort)?;
        match place.why_not_free() {
            Some(reason) => Err(reason),
            None if self.unseen() >= MOST_UNSEEN => Err(Refusal::TooMany),
            None => Ok(self.count + 1),
        }
    }

    #[cfg(test)]
    pub(super) fn last_number_for_test(&self) -> u64 {
        self.count
    }

    /// Another reference to the device behind this port.
    #[cfg(test)]
    pub(super) fn device_for_test(&self, port: u8) -> Option<Arc<D>> {
        match self.places.get(&port)? {
            Place::Ready { device, .. } | Place::Chosen(Chosen { device, .. }) => {
                Some(Arc::clone(device))
            }
            _ => None,
        }
    }

    /// See [`MOST_UNSEEN`].
    fn unseen(&self) -> usize {
        let is_unseen = |place: &&Place<D, R>| match place {
            Place::Checking { .. } | Place::Ready { .. } => true,
            Place::Chosen(chosen) => !chosen.was_shown,
            _ => false,
        };
        self.places.values().filter(is_unseen).count() + self.closing.len()
    }

    /// Takes the port for a new device. The number is for [`Self::check_ended`] and [`Self::cancel`].
    pub(super) fn request_device(
        &mut self,
        port: u8,
        limit: Duration,
        listener: Listener<R>,
    ) -> Result<u64, Refusal> {
        let number = self.next_number(port)?;
        self.count = number;
        let job = Job::new(number, listener, limit, Phase::Checking);
        self.places.insert(port, Place::Checking { job });
        Ok(number)
    }

    /// Whether anybody wants the result of this check.
    pub(super) fn is_checking(&self, number: u64) -> bool {
        let mut places = self.places.values();
        places.any(|place| matches!(place, Place::Checking { job } if job.number == number))
    }

    /// The devices that the next VM would get if there was a reset now and the guest had not given any back.
    /// One more may only come if all of them fit together (S-F4).
    pub(super) fn devices(&self) -> impl Iterator<Item = (u8, &D)> {
        self.places.iter().filter_map(|(port, place)| match place {
            Place::Ready { device, .. } | Place::Chosen(Chosen { device, .. }) => {
                Some((*port, &**device))
            }
            _ => None,
        })
    }

    /// The result of a check. Returns the device if nobody wants it any more. Call [`Self::look`] after this,
    /// which also corrects the phase. Unless the device is accepted, [`Self::closed`] follows.
    pub(super) fn check_ended(
        &mut self,
        port: u8,
        number: u64,
        result: Result<D, NotCreated>,
    ) -> Option<D> {
        let place = self.places.get_mut(&port);
        let Some(place) =
            place.filter(|p| matches!(p, Place::Checking { job } if job.number == number))
        else {
            return result.ok();
        };
        let Place::Checking { job } = mem::replace(place, Place::Empty) else {
            unreachable!("it was looked at");
        };
        match result {
            Ok(device) => {
                self.count += 1;
                *place = Place::Ready {
                    device: Arc::new(device),
                    job,
                    order: self.count,
                };
            }
            Err(reason) => {
                // Whoever has checked the file closes it after this.
                self.closing.push(Closing {
                    port,
                    number,
                    holder: Holder::Check,
                });
                job.end(Step::Failed(Failure::NotCreated(reason)));
            }
        }
        None
    }

    /// The file of an addition that nobody wants is closed, as far as this one had it. It can be called for
    /// every check, also if somebody has got the device. `result` is for who waits for it.
    pub(super) fn closed(&mut self, number: u64, holder: Holder, result: R) {
        let is_this = |c: &Closing| c.number == number && c.holder == holder;
        let Some(index) = self.closing.iter().position(is_this) else {
            return;
        };
        self.closing.swap_remove(index);
        if self.is_closing(number) {
            return;
        }
        for place in self.places.values_mut() {
            if matches!(place, Place::Closing { number: n, .. } if *n == number)
                && let Place::Closing { job, .. } = mem::replace(place, Place::Stuck)
            {
                // As in `destroyed`.
                job.end(Step::Removed(result));
                *place = Place::Empty;
                return;
            }
        }
    }

    /// Whether the file of this addition can still be open, although nobody wants it any more.
    pub(super) fn is_closing(&self, number: u64) -> bool {
        self.closing.iter().any(|closing| closing.number == number)
    }

    /// The ports of the additions whose file is or may be open, although no VM has it: it is checked, or nobody
    /// wants it any more.
    pub(super) fn with_open_additions(&self) -> impl Iterator<Item = u8> {
        let places = self.places.iter();
        let checked = places.filter(|(_, place)| matches!(place, Place::Checking { .. }));
        let closing = self.closing.iter().map(|closing| closing.port);
        checked.map(|(port, _)| *port).chain(closing)
    }

    fn unused(&mut self, port: u8, number: u64, device: Arc<D>) -> UnusedDevice<D> {
        self.closing.push(Closing {
            port,
            number,
            holder: Holder::CleanUp,
        });
        UnusedDevice {
            port,
            number,
            device,
        }
    }

    /// Asks for the removal of a device. [`Self::begin`] tells when to begin. `is_held` is the one for that.
    /// If `is_forced`, the host takes the files back without the guest.
    ///
    /// A device that no guest has seen is taken back at once. Its addition is canceled, and the removal ends
    /// when the file is closed. Then this also returns the device, if there is one already.
    ///
    /// The number is for [`Self::cancel`].
    pub(super) fn request_removal(
        &mut self,
        port: u8,
        is_forced: bool,
        limit: Duration,
        listener: Listener<R>,
        is_held: bool,
    ) -> Result<(u64, Option<UnusedDevice<D>>), Refusal> {
        let number = self.count + 1;
        let job = |phase| Job::new(number, listener, limit, phase);
        let place = self.places.get_mut(&port).ok_or(Refusal::NoPort)?;
        let mut unused = None;
        match place {
            Place::Empty => return Err(Refusal::Empty),
            Place::Chosen(Chosen {
                wait: wait @ Wait::No,
                ..
            }) => {
                *wait = match is_forced {
                    true => Wait::Detach {
                        job: job(phase_of_detach(is_held)),
                        step: DetachStep::Waits,
                    },
                    false => Wait::Removal {
                        job: job(phase_of_removal(is_held)),
                        is_asked: false,
                    },
                };
            }
            Place::Leaving { job: old @ None } => *old = Some(job(Phase::Destroying)),
            Place::Detached(detached) if detached.job.is_none() => match &detached.result {
                Some(result) if is_forced => {
                    let result = result.clone();
                    job(Phase::Destroying).end(Step::Removed(result));
                }
                Some(_) if detached.guest == GuestPart::Present => {
                    detached.is_asked = false;
                    detached.job = Some(job(phase_of_removal(is_held)));
                }
                _ => detached.job = Some(job(Phase::Destroying)),
            },
            Place::Checking { .. } | Place::Ready { .. } => {
                let (addition, device) = match mem::replace(place, Place::Empty) {
                    Place::Checking { job } => (job, None),
                    Place::Ready { device, job, .. } => (job, Some(device)),
                    _ => unreachable!("it was looked at"),
                };
                let added = addition.number;
                if device.is_none() {
                    // Before the listener, which can panic: the thread of the check still has the file.
                    self.closing.push(Closing {
                        port,
                        number: added,
                        holder: Holder::Check,
                    });
                }
                addition.end(Step::Canceled);
                // The check can hang, and nothing but the wait for it can be taken back then.
                let phase = match device {
                    Some(_) => Phase::Destroying,
                    None => Phase::Checking,
                };
                let job = job(phase);
                *place = Place::Closing { number: added, job };
                unused = device.map(|device| self.unused(port, added, device));
            }
            place => return Err(place.why_not_free().unwrap_or(Refusal::Empty)),
        }
        self.count = number;
        Ok((number, unused))
    }

    /// Ends the job with this number, if nobody has to finish it. What the guest was asked for stays as it
    /// is. Also returns a device that no guest has seen and that nobody wants any more.
    ///
    /// For [`Cancel::Asked`], the control thread has to look ([`Self::look`]).
    pub(super) fn cancel(&mut self, number: u64) -> (Cancel, Option<UnusedDevice<D>>) {
        let mut places = self.places.iter_mut();
        let found = places.find(|(_, place)| place.job_number() == Some(number));
        let Some((&port, place)) = found else {
            return (Cancel::Unknown, None);
        };
        let job = match place {
            Place::Checking { .. } | Place::Ready { .. } => {
                let (job, device) = match mem::replace(place, Place::Empty) {
                    Place::Checking { job } => (job, None),
                    Place::Ready { device, job, .. } => (job, Some(device)),
                    _ => unreachable!("it was looked at"),
                };
                if device.is_none() {
                    // As in `request_removal`.
                    self.closing.push(Closing {
                        port,
                        number,
                        holder: Holder::Check,
                    });
                }
                job.end(Step::Canceled);
                let unused = device.map(|device| self.unused(port, number, device));
                return (Cancel::Done, unused);
            }
            Place::Closing { job, .. } if job.phase != Phase::Destroying => {
                match mem::replace(place, Place::Empty) {
                    Place::Closing { job, .. } => Some(job),
                    _ => unreachable!("it was looked at"),
                }
            }
            Place::Chosen(chosen) => {
                if let Wait::Detach { step, .. } = &mut chosen.wait {
                    match step {
                        DetachStep::Waits => {}
                        DetachStep::Stops | DetachStep::Canceled => {
                            *step = DetachStep::Canceled;
                            return (Cancel::Asked, None);
                        }
                        DetachStep::Decided => return (Cancel::TooLate, None),
                    }
                }
                chosen.wait.take()
            }
            Place::Detached(Detached { job, .. }) => {
                job.take_if(|job| job.phase != Phase::Destroying)
            }
            _ => None,
        };
        let Some(job) = job else {
            return (Cancel::TooLate, None);
        };
        job.end(Step::Canceled);
        (Cancel::Done, None)
    }

    /// Corrects the phases of what has to wait, and returns whether anything can begin now ([`Self::begin`]).
    /// The arguments are the same, and [`Self::vm_ran`] comes before this too.
    pub(super) fn look(&mut self, is_held: bool, guest_is_ready: bool) -> bool {
        let mut can_begin = false;
        for place in self.places.values_mut() {
            match place {
                Place::Ready { job, .. } if is_held => job.enter(Phase::WaitingForResume),
                Place::Ready { job, .. } if !guest_is_ready => job.enter(Phase::WaitingForOs),
                Place::Ready { .. } => can_begin = true,
                Place::Chosen(Chosen {
                    wait:
                        Wait::Removal {
                            job,
                            is_asked: false,
                        },
                    ..
                }) => {
                    job.enter(phase_of_removal(is_held));
                    can_begin |= !is_held;
                }
                Place::Detached(Detached {
                    result: Some(_),
                    job: Some(job),
                    is_asked: false,
                    guest: GuestPart::Present,
                }) => {
                    job.enter(phase_of_removal(is_held));
                    can_begin |= !is_held;
                }
                Place::Chosen(Chosen {
                    wait: Wait::Detach { job, step },
                    ..
                }) => match step {
                    DetachStep::Waits => {
                        job.enter(phase_of_detach(is_held));
                        can_begin |= !is_held;
                    }
                    // Also while the VM is held: the device waits for nothing else.
                    DetachStep::Canceled => can_begin = true,
                    DetachStep::Stops | DetachStep::Decided => {}
                },
                _ => {}
            }
        }
        can_begin
    }

    /// Returns what can begin now, in the order in which the devices became ready. Call this whenever one of
    /// the arguments or a place has changed, and [`Self::vm_ran`] before it: a job that begins to wait for
    /// the guest must not get the time before that.
    ///
    /// `is_held`: somebody stops the VM or has stopped it. `guest_is_ready`: the guest of this VM has once
    /// allowed the event (3.2).
    pub(super) fn begin(&mut self, is_held: bool, guest_is_ready: bool) -> Vec<Begin<D>> {
        if !self.look(is_held, guest_is_ready) || is_held {
            return Vec::new();
        }
        let mut begun = Vec::new();
        let mut ready = Vec::new();
        for (port, place) in &mut self.places {
            match place {
                Place::Ready { order, .. } if guest_is_ready => ready.push((*order, *port)),
                Place::Chosen(chosen) => match &mut chosen.wait {
                    Wait::Removal { is_asked, .. } => {
                        if !mem::replace(is_asked, true) {
                            chosen.is_requested = true;
                            begun.push(Begin::Ask(*port));
                        }
                    }
                    Wait::Detach { job, step } if *step == DetachStep::Waits => {
                        *step = DetachStep::Stops;
                        begun.push(Begin::Detach(*port, job.limit));
                    }
                    _ => {}
                },
                Place::Detached(Detached {
                    result: Some(_),
                    job: Some(_),
                    is_asked,
                    guest: GuestPart::Present,
                }) => {
                    if !mem::replace(is_asked, true) {
                        begun.push(Begin::Ask(*port));
                    }
                }
                _ => {}
            }
        }
        ready.sort_unstable();
        for (_, port) in ready {
            if let Some(device) = self.choose(port) {
                begun.push(Begin::Show(port, device));
            }
        }
        begun
    }

    /// The VM gets the device that is ready behind this port.
    fn choose(&mut self, port: u8) -> Option<Arc<D>> {
        let place = self.places.get_mut(&port)?;
        match mem::replace(place, Place::Empty) {
            Place::Ready {
                device, mut job, ..
            } => {
                // The guest has done its first part.
                job.waited = Duration::ZERO;
                job.enter(Phase::WaitingForGuest);
                *place = Place::Chosen(Chosen {
                    device: Arc::clone(&device),
                    number: job.number,
                    was_shown: false,
                    wait: Wait::Use(job),
                    is_requested: false,
                });
                Some(device)
            }
            other => {
                *place = other;
                None
            }
        }
    }

    fn chosen(&mut self, port: u8) -> Option<&mut Chosen<D, R>> {
        match self.places.get_mut(&port) {
            Some(Place::Chosen(chosen)) => Some(chosen),
            _ => None,
        }
    }

    /// The guest can find the device of [`Begin::Show`]. Returns it if it is new.
    pub(super) fn shown(&mut self, port: u8) -> Option<&D> {
        let chosen = self.chosen(port)?;
        let is_new = !mem::replace(&mut chosen.was_shown, true);
        is_new.then_some(&*chosen.device)
    }

    /// It did not get into the VM. Returns it. The port is free, unless somebody waits for the removal.
    pub(super) fn not_shown(&mut self, port: u8, reason: Failure) -> Option<UnusedDevice<D>> {
        let place = self.places.get_mut(&port)?;
        if !matches!(place, Place::Chosen(chosen) if !chosen.was_shown) {
            return None;
        }
        let Place::Chosen(Chosen {
            device,
            number,
            wait,
            ..
        }) = mem::replace(place, Place::Empty)
        else {
            unreachable!("it was looked at");
        };
        match wait {
            Wait::No => {}
            Wait::Use(job) => job.end(Step::Failed(reason)),
            // Nobody has waited for the addition any more, and now there is nothing to take away.
            Wait::Removal { mut job, .. } | Wait::Detach { mut job, .. } => {
                job.enter(Phase::Destroying);
                *place = Place::Closing { number, job };
            }
        }
        Some(self.unused(port, number, device))
    }

    /// The I/O of the device of [`Begin::Detach`] has ended if `has_stopped`. Then the answer decides: after
    /// [`MayDetach::Yes`], nobody can take it back, and [`Self::detached`] or [`Self::not_stopped`] follows.
    pub(super) fn may_detach(&mut self, port: u8, has_stopped: bool) -> MayDetach {
        if let Some(chosen) = self.chosen(port)
            && let Wait::Detach { step, .. } = &mut chosen.wait
        {
            match step {
                DetachStep::Canceled => return MayDetach::Canceled,
                _ if has_stopped => *step = DetachStep::Decided,
                _ => {}
            }
        }
        MayDetach::Yes
    }

    /// The device needs more time after all.
    pub(super) fn not_stopped(&mut self, port: u8) {
        if let Some(chosen) = self.chosen(port)
            && let Wait::Detach { step, .. } = &mut chosen.wait
            && *step == DetachStep::Decided
        {
            *step = DetachStep::Stops;
        }
    }

    /// The device has no files any more, also if nobody waits for that now. Returns it for the clean-up.
    /// [`Self::files_closed`] follows. The port stays in use, also after that, until the guest gives the
    /// device back ([`Self::given_back`]) or the VM is over.
    pub(super) fn detached(&mut self, port: u8) -> Option<Arc<D>> {
        let (place, mut chosen) = self.take_chosen(port)?;
        let mut job = chosen.wait.take();
        if let Some(job) = &mut job {
            job.enter(Phase::Destroying);
        }
        *place = Place::Detached(Detached {
            guest: GuestPart::Present,
            result: None,
            job,
            is_asked: true,
        });
        Some(chosen.device)
    }

    /// The VM loses this device. Another disk behind this port must not take its place in the boot order, also
    /// not the same one again. If a listener panics before the caller has set the new place, the port stays
    /// stuck, and no other VM gets the device (4.3).
    fn take_chosen(&mut self, port: u8) -> Option<Taken<'_, D, R>> {
        let place = self.places.get_mut(&port)?;
        match mem::replace(place, Place::Stuck) {
            Place::Chosen(chosen) => {
                self.from_start.remove(&port);
                Some((place, chosen))
            }
            other => {
                *place = other;
                None
            }
        }
    }

    /// The device of [`Begin::Detach`] works as before. If the guest was asked to give it back before that,
    /// it still is.
    pub(super) fn not_detached(&mut self, port: u8, reason: Failure) {
        if let Some(chosen) = self.chosen(port)
            && let Wait::Detach { step, .. } = &chosen.wait
            && *step != DetachStep::Waits
        {
            let step = match step {
                DetachStep::Canceled => Step::Canceled,
                _ => Step::Failed(reason),
            };
            if let Some(job) = chosen.wait.take() {
                job.end(step);
            }
        }
    }

    /// The VM ends, and the device of [`Begin::Detach`] had to stop until now. Returns whether somebody has
    /// taken that back. Then the job ends here, and the next VM has the device. Otherwise it does not get it, and
    /// [`Self::given_back`] has to follow with the same lock.
    pub(super) fn stays_after_vm(&mut self, port: u8) -> bool {
        let is_canceled = self.canceled().any(|other| other == port);
        if is_canceled && let Some(job) = self.chosen(port).and_then(|c| c.wait.take()) {
            job.end(Step::Canceled);
        }
        is_canceled
    }

    /// The devices that have to continue because somebody has taken [`Begin::Detach`] back.
    /// [`Self::not_detached`] follows, whatever the reason is then.
    pub(super) fn canceled(&self) -> impl Iterator<Item = u8> {
        let places = self.places.iter();
        places.filter_map(|(port, place)| match place {
            Place::Chosen(Chosen {
                wait:
                    Wait::Detach {
                        step: DetachStep::Canceled,
                        ..
                    },
                ..
            }) => Some(*port),
            _ => None,
        })
    }

    /// The guest uses the device.
    pub(super) fn is_used(&mut self, port: u8) {
        if let Some(chosen) = self.chosen(port)
            && matches!(chosen.wait, Wait::Use(_))
            && let Some(job) = chosen.wait.take()
        {
            job.end(Step::Added);
        }
    }

    /// The guest gives the device back, whether somebody has asked for it or not. Returns it, for the
    /// clean-up. [`Self::destroyed`] follows.
    ///
    /// There is nothing to return if the host has taken its files. [`Self::destroyed`] follows all the same.
    pub(super) fn given_back(&mut self, port: u8) -> Option<Arc<D>> {
        if let Some(Place::Detached(detached)) = self.places.get_mut(&port) {
            if detached.guest == GuestPart::Present {
                detached.guest = GuestPart::Leaving;
                if let Some(job) = &mut detached.job {
                    job.enter(Phase::Destroying);
                }
            }
            return None;
        }
        self.leave(port)
    }

    fn leave(&mut self, port: u8) -> Option<Arc<D>> {
        let (place, chosen) = self.take_chosen(port)?;
        let job = match chosen.wait {
            Wait::No => None,
            Wait::Use(job) => {
                job.end(Step::Failed(Failure::RemovedByGuest));
                None
            }
            Wait::Removal { mut job, .. } | Wait::Detach { mut job, .. } => {
                job.enter(Phase::Destroying);
                Some(job)
            }
        };
        *place = Place::Leaving { job };
        Some(chosen.device)
    }

    /// Whether the port is free as soon as this part has ended. It is for what has to happen before that.
    pub(super) fn is_last_part(&self, port: u8, part: Part) -> bool {
        match (self.places.get(&port), part) {
            (Some(Place::Leaving { .. }), Part::Device) => true,
            (Some(Place::Detached(detached)), Part::Device) => {
                detached.guest == GuestPart::Leaving && detached.result.is_some()
            }
            (Some(Place::Detached(detached)), Part::Files) => detached.guest == GuestPart::Gone,
            _ => false,
        }
    }

    /// Nothing of the device that the guest or a reset has given back is left. Its files are closed, unless
    /// the host has taken them before. Returns false if it was not there.
    pub(super) fn destroyed(&mut self, port: u8, result: R) -> bool {
        let is_free = self.is_last_part(port, Part::Device);
        let Some(place) = self.places.get_mut(&port) else {
            return false;
        };
        let (job, result) = match place {
            Place::Leaving { job } => (job.take(), result),
            Place::Detached(detached) if detached.guest == GuestPart::Leaving => {
                detached.guest = GuestPart::Gone;
                match &detached.result {
                    Some(result) => (detached.job.take(), result.clone()),
                    None => return true,
                }
            }
            _ => return false,
        };
        debug_assert!(is_free);
        // If the listener panics, the port stays like this.
        *place = Place::Stuck;
        if let Some(job) = job {
            job.end(Step::Removed(result));
        }
        *place = Place::Empty;
        true
    }

    /// The files that the host has taken from the device are closed.
    pub(super) fn files_closed(&mut self, port: u8, result: R) {
        let Some(place @ Place::Detached(_)) = self.places.get_mut(&port) else {
            return;
        };
        // As above.
        let Place::Detached(mut detached) = mem::replace(place, Place::Stuck) else {
            unreachable!("it was looked at");
        };
        detached.result = Some(result.clone());
        if let Some(job) = detached.job.take() {
            job.end(Step::Removed(result));
        }
        *place = match detached.guest {
            GuestPart::Gone => Place::Empty,
            _ => Place::Detached(detached),
        };
    }

    /// The ports that [`Self::next_vm`] frees, because nothing of their device is left but what the guest
    /// has.
    pub(super) fn freed_by_reset(&self) -> impl Iterator<Item = u8> {
        self.places
            .iter()
            .filter(|(_, place)| {
                let Place::Detached(detached) = place else {
                    return false;
                };
                detached.guest == GuestPart::Present && detached.result.is_some()
            })
            .map(|(port, _)| *port)
    }

    /// Chooses the devices of the next VM. Call this once for each VM, right before its devices are created,
    /// and [`Self::vm_ran`] before it.
    /// A device whose check ends later waits for the guest of that VM.
    pub(super) fn next_vm(&mut self) -> Next<D> {
        let mut next = Next {
            devices: Vec::new(),
            leaving: Vec::new(),
        };
        let ports: Vec<u8> = self.places.keys().copied().collect();
        for port in ports {
            self.end_detached_with_vm(port);
            self.choose(port);
            let Some(chosen) = self.chosen(port) else {
                continue;
            };
            // Also if the VM was paused, so that the guest does not know of it yet.
            let goes = matches!(chosen.wait, Wait::Removal { .. } | Wait::Detach { .. });
            if chosen.is_requested || goes {
                next.leaving
                    .extend(self.leave(port).map(|device| (port, device)));
            } else {
                next.devices.push((port, Arc::clone(&chosen.device)));
            }
        }
        next
    }

    /// The guest that had a device without files is gone.
    fn end_detached_with_vm(&mut self, port: u8) {
        if let Some(place @ Place::Detached(_)) = self.places.get_mut(&port)
            && let Place::Detached(detached) = place
            // Otherwise `destroyed` still comes, and must not find another device.
            && detached.guest == GuestPart::Present
        {
            detached.guest = GuestPart::Gone;
            if let Some(result) = detached.result.take() {
                let job = detached.job.take();
                // As in `destroyed`.
                *place = Place::Stuck;
                if let Some(job) = job {
                    job.end(Step::Removed(result));
                }
                *place = Place::Empty;
            }
        }
    }

    /// The vCPUs of the VM with these devices begin. Returns the new ones.
    pub(super) fn vm_begins(&mut self) -> Vec<(u8, Arc<D>)> {
        let mut new = Vec::new();
        for (port, place) in &mut self.places {
            if let Place::Chosen(chosen) = place
                && !mem::replace(&mut chosen.was_shown, true)
            {
                new.push((*port, Arc::clone(&chosen.device)));
            }
        }
        new
    }

    /// The disks that the next VM may have in its `bootorder`.
    pub(super) fn can_be_in_boot_order(&self, port: u8) -> bool {
        self.from_start.contains(&port)
    }

    /// The jobs that wait for the guest.
    fn waiting_jobs(&mut self) -> impl Iterator<Item = &mut Job<R>> {
        let jobs = self.places.values_mut().filter_map(|place| match place {
            Place::Ready { job, .. } => Some(job),
            Place::Chosen(chosen) => chosen.wait.job(),
            Place::Detached(detached) => detached.job.as_mut(),
            _ => None,
        });
        jobs.filter(|job| job.waits_for_guest())
    }

    /// Whether [`Self::vm_ran`] has something to count.
    pub(super) fn waits_for_guest(&mut self) -> bool {
        self.waiting_jobs().next().is_some()
    }

    /// How long the jobs have waited for the guest that now do.
    #[cfg(test)]
    pub(super) fn waited_for_test(&mut self) -> Vec<Duration> {
        self.waiting_jobs().map(|job| job.waited).collect()
    }

    /// The VM has run for this time since the last call. This ends nothing ([`Self::end_late`]).
    pub(super) fn vm_ran(&mut self, time: Duration) {
        for job in self.waiting_jobs() {
            job.waited += time;
        }
    }

    /// Ends the jobs whose guest has taken too long. Returns what it was never ready for.
    pub(super) fn end_late(&mut self) -> Unused<D> {
        let mut unused = Vec::new();
        for (port, place) in &mut self.places {
            match place {
                Place::Ready { job, .. } => {
                    if job.is_late()
                        && let Place::Ready { device, job, .. } = mem::replace(place, Place::Empty)
                    {
                        unused.push((*port, job.number, device));
                        job.end(Step::Failed(Failure::GuestNotStarted));
                    }
                }
                Place::Chosen(chosen) => {
                    if chosen.wait.job().is_some_and(|job| job.is_late())
                        && let Some(job) = chosen.wait.take()
                    {
                        job.end(Step::Failed(Failure::GuestDidNotRespond));
                    }
                }
                Place::Detached(detached) => {
                    if let Some(job) = detached.job.take_if(|job| job.is_late()) {
                        job.end(Step::Failed(Failure::GuestDidNotRespond));
                    }
                }
                _ => {}
            }
        }
        self.all_unused(unused)
    }

    fn all_unused(&mut self, devices: Vec<(u8, u64, Arc<D>)>) -> Unused<D> {
        let devices = devices.into_iter();
        let unused = devices.map(|(port, number, device)| self.unused(port, number, device));
        unused.collect()
    }

    /// The VM has failed, and nobody knows whether there will be another one. What no guest has seen goes, and
    /// another VM does not get it.
    ///
    /// All jobs end, except for those that only wait for a file that nobody uses any more: the clean-up goes
    /// on, and the failure changes nothing about it. Those of devices that the guest has given back do end.
    ///
    /// Whoever has taken a change back before this still learns that.
    pub(super) fn vm_failed(&mut self) -> Unused<D> {
        let canceled: Vec<u8> = self.canceled().collect();
        for port in canceled {
            self.stays_after_vm(port);
        }
        self.end_jobs(false, || Step::Failed(Failure::VmFailed))
    }

    /// There will be no other VM.
    pub(super) fn vm_ends(&mut self) -> Unused<D> {
        self.end_jobs(true, || Step::Ending)
    }

    fn end_jobs(&mut self, is_last: bool, step: impl Fn() -> Step<R>) -> Unused<D> {
        let mut unused = Vec::new();
        for (port, place) in &mut self.places {
            let (next, job, device) = match mem::replace(place, Place::Empty) {
                Place::Empty => continue,
                Place::Checking { job } => {
                    self.closing.push(Closing {
                        port: *port,
                        number: job.number,
                        holder: Holder::Check,
                    });
                    (Place::Empty, Some(job), None)
                }
                Place::Ready { device, job, .. } => {
                    let number = job.number;
                    (Place::Empty, Some(job), Some((number, device)))
                }
                Place::Chosen(mut chosen) => {
                    let job = chosen.wait.take();
                    match chosen.was_shown {
                        true => (Place::Chosen(chosen), job, None),
                        false => (Place::Empty, job, Some((chosen.number, chosen.device))),
                    }
                }
                // The clean-up goes on.
                Place::Leaving { job } => (Place::Leaving { job: None }, job, None),
                Place::Closing { job, .. } if is_last => (Place::Empty, Some(job), None),
                Place::Detached(mut detached) if is_last || detached.result.is_some() => {
                    let job = detached.job.take();
                    (Place::Detached(detached), job, None)
                }
                other @ (Place::Closing { .. } | Place::Detached(_) | Place::Stuck) => {
                    (other, None, None)
                }
            };
            *place = next;
            if let Some(job) = job {
                job.end(step());
            }
            unused.extend(device.map(|(number, device)| (*port, number, device)));
        }
        self.all_unused(unused)
    }
}
