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
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::mem;
use std::sync::Arc;
use std::time::Duration;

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
    /// Nothing of the device is left.
    Removed(R),
    Failed(Failure),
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
    /// The guest cannot reach the device any more.
    Destroying,
}

/// Why a change has not succeeded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Failure {
    /// The device cannot be used, or the host could not create it. This is the reason.
    NotCreated(String),
    /// The guest was never ready to learn of devices. It has not seen this one.
    GuestNotStarted,
    /// The device is there, but the guest has not done its part.
    GuestDidNotRespond,
    /// The guest has given the new device back, and never used it.
    RemovedByGuest,
    VmFailed,
}

fn tell<R>(listener: &mut Listener<R>, step: Step<R>) {
    #[cfg(test)]
    let _inside = super::port_devices::InListener::new();
    listener(step);
}

/// A change that somebody waits for.
struct Job<R> {
    listener: Listener<R>,
    phase: Phase,
    /// How long the guest may take, for each thing that it has to do.
    limit: Duration,
    /// How long it has taken, without the time in which the VM did not run. A reset does not change this.
    waited: Duration,
    /// Whether the next time that the VM has run is from after the start of this wait. Nobody knows that of
    /// the first one, so it does not count: a guest may have a little more time than promised, but not less.
    counts: bool,
}

impl<R> Job<R> {
    fn new(mut listener: Listener<R>, limit: Duration, phase: Phase) -> Self {
        tell(&mut listener, Step::Phase(phase));
        Self {
            listener,
            phase,
            limit,
            waited: Duration::ZERO,
            counts: false,
        }
    }

    fn enter(&mut self, phase: Phase) {
        if self.phase != phase {
            self.phase = phase;
            self.counts = false;
            tell(&mut self.listener, Step::Phase(phase));
        }
    }

    fn end(mut self, step: Step<R>) {
        tell(&mut self.listener, step);
    }

    fn waits_for_guest(&self) -> bool {
        matches!(self.phase, Phase::WaitingForOs | Phase::WaitingForGuest)
    }

    /// The VM has run for this time. Returns whether the guest has taken too long.
    fn count(&mut self, time: Duration) -> bool {
        if !self.waits_for_guest() {
            return false;
        }
        if !mem::replace(&mut self.counts, true) {
            return false;
        }
        self.waited += time;
        self.waited >= self.limit
    }
}

/// What is behind one port.
enum Place<D, R> {
    Empty,
    /// A device comes when its check has succeeded. Nobody can put it into a VM before that, because it does
    /// not exist.
    Checking {
        id: u64,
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
}

struct Chosen<D, R> {
    device: Arc<D>,
    /// A guest could find it. Otherwise it is closed if the VM fails.
    was_shown: bool,
    wait: Wait<R>,
    /// The guest was asked to give it back, and the next VM does not get it.
    is_requested: bool,
}

/// What somebody waits for, with a device that the VM has.
enum Wait<R> {
    No,
    /// For the guest to use it.
    Use(Job<R>),
    /// For the guest to give it back.
    Removal(Job<R>),
}

impl<R> Wait<R> {
    fn job(&mut self) -> Option<&mut Job<R>> {
        match self {
            Self::No => None,
            Self::Use(job) | Self::Removal(job) => Some(job),
        }
    }

    fn take(&mut self) -> Option<Job<R>> {
        match mem::replace(self, Self::No) {
            Self::No => None,
            Self::Use(job) | Self::Removal(job) => Some(job),
        }
    }
}

/// Why a change cannot be asked for.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Refusal {
    NoPort,
    /// For a new device: there is one, or something of it. For a removal: there is a change already.
    InUse,
    Empty,
}

/// What can be done now.
#[derive(Debug)]
pub(super) enum Begin<D> {
    /// Create this device and show it. [`Ports::shown`] or [`Ports::not_shown`] follows.
    Show(u8, Arc<D>),
    /// Ask the guest to give this one back.
    Ask(u8),
}

/// The devices of the next VM.
#[derive(Debug)]
pub(super) struct Next<D> {
    /// What it gets, in the order of the ports.
    pub(super) devices: Vec<(u8, Arc<D>)>,
    /// What it does not get any more. [`Ports::destroyed`] follows for each.
    pub(super) leaving: Vec<(u8, Arc<D>)>,
}

/// The devices that no VM gets, for example because the VM has failed. They were never shown, and keep no
/// port. Somebody has to close them.
pub(super) type Unused<D> = Vec<(u8, Arc<D>)>;

pub(super) struct Ports<D, R> {
    places: BTreeMap<u8, Place<D, R>>,
    /// The ports whose disk was there from the start and never went away. Only those can be in the
    /// `bootorder` of the next VM (3.3).
    from_start: BTreeSet<u8>,
    /// How many checks and devices there were.
    count: u64,
}

impl<D, R> Default for Ports<D, R> {
    fn default() -> Self {
        Self::new([])
    }
}

impl<D, R> Ports<D, R> {
    /// These ports, with the devices from the start of the process.
    pub(super) fn new(ports: impl IntoIterator<Item = (u8, Option<D>)>) -> Self {
        let mut from_start = BTreeSet::new();
        let place = |(port, device): (u8, Option<D>)| {
            let Some(device) = device else {
                return (port, Place::Empty);
            };
            from_start.insert(port);
            let chosen = Chosen {
                device: Arc::new(device),
                // The process has locked it for this VM, whatever happens to the first guest.
                was_shown: true,
                wait: Wait::No,
                is_requested: false,
            };
            (port, Place::Chosen(chosen))
        };
        Self {
            places: ports.into_iter().map(place).collect(),
            from_start,
            count: 0,
        }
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
        match self.places.get(&port) {
            None => Err(Refusal::NoPort),
            Some(Place::Empty) => Ok(self.count + 1),
            Some(_) => Err(Refusal::InUse),
        }
    }

    /// Takes the port for a new device. The number is for [`Self::check_ended`].
    pub(super) fn request_device(
        &mut self,
        port: u8,
        limit: Duration,
        listener: Listener<R>,
    ) -> Result<u64, Refusal> {
        match self.places.get_mut(&port) {
            None => Err(Refusal::NoPort),
            Some(place @ Place::Empty) => {
                self.count += 1;
                *place = Place::Checking {
                    id: self.count,
                    job: Job::new(listener, limit, Phase::Checking),
                };
                Ok(self.count)
            }
            Some(_) => Err(Refusal::InUse),
        }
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
    /// which also corrects the phase.
    pub(super) fn check_ended(
        &mut self,
        port: u8,
        number: u64,
        result: Result<D, String>,
    ) -> Option<D> {
        let place = self.places.get_mut(&port);
        let Some(place) =
            place.filter(|p| matches!(p, Place::Checking { id, .. } if *id == number))
        else {
            return result.ok();
        };
        let Place::Checking { job, .. } = mem::replace(place, Place::Empty) else {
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
            Err(reason) => job.end(Step::Failed(Failure::NotCreated(reason))),
        }
        None
    }

    /// Asks for the removal of a device. [`Self::begin`] tells when the guest has to know of it. Until then,
    /// the phase is the one of a paused VM.
    pub(super) fn request_removal(
        &mut self,
        port: u8,
        limit: Duration,
        listener: Listener<R>,
    ) -> Result<(), Refusal> {
        match self.places.get_mut(&port) {
            None => Err(Refusal::NoPort),
            Some(Place::Empty) => Err(Refusal::Empty),
            Some(Place::Chosen(chosen)) if matches!(chosen.wait, Wait::No) => {
                let job = Job::new(listener, limit, Phase::WaitingForResume);
                chosen.wait = Wait::Removal(job);
                Ok(())
            }
            Some(Place::Leaving { job: place @ None }) => {
                *place = Some(Job::new(listener, limit, Phase::Destroying));
                Ok(())
            }
            Some(_) => Err(Refusal::InUse),
        }
    }

    /// Corrects the phases of what has to wait, and returns whether anything can begin now ([`Self::begin`]).
    /// The arguments are the same.
    pub(super) fn look(&mut self, is_held: bool, guest_is_ready: bool) -> bool {
        let mut can_begin = false;
        for place in self.places.values_mut() {
            match place {
                Place::Ready { job, .. } if is_held => job.enter(Phase::WaitingForResume),
                Place::Ready { job, .. } if !guest_is_ready => job.enter(Phase::WaitingForOs),
                Place::Ready { .. } => can_begin = true,
                Place::Chosen(Chosen {
                    wait: Wait::Removal(job),
                    ..
                }) if job.phase == Phase::WaitingForResume => can_begin |= !is_held,
                _ => {}
            }
        }
        can_begin
    }

    /// Returns what can begin now, in the order in which the devices became ready. Call this whenever one of
    /// the arguments or a place has changed.
    ///
    /// `is_held`: somebody stops the VM or has stopped it. `guest_is_ready`: the guest of this VM has once
    /// allowed the event (3.2).
    pub(super) fn begin(&mut self, is_held: bool, guest_is_ready: bool) -> Vec<Begin<D>> {
        if !self.look(is_held, guest_is_ready) {
            return Vec::new();
        }
        // Nothing begins while the VM is held, so it is not.
        let mut begun = Vec::new();
        let mut ready = Vec::new();
        for (port, place) in &mut self.places {
            match place {
                Place::Ready { order, .. } if guest_is_ready => ready.push((*order, *port)),
                Place::Chosen(chosen) => {
                    if let Wait::Removal(job) = &mut chosen.wait
                        && job.phase == Phase::WaitingForResume
                    {
                        job.enter(Phase::WaitingForGuest);
                        chosen.is_requested = true;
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

    /// The host could not create it. Returns it, and the port is free.
    pub(super) fn not_shown(&mut self, port: u8, reason: String) -> Option<Arc<D>> {
        let place = self.places.get_mut(&port)?;
        if !matches!(place, Place::Chosen(chosen) if !chosen.was_shown) {
            return None;
        }
        let Place::Chosen(mut chosen) = mem::replace(place, Place::Empty) else {
            unreachable!("it was looked at");
        };
        if let Some(job) = chosen.wait.take() {
            job.end(Step::Failed(Failure::NotCreated(reason)));
        }
        Some(chosen.device)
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
    pub(super) fn given_back(&mut self, port: u8) -> Option<Arc<D>> {
        self.leave(port)
    }

    fn leave(&mut self, port: u8) -> Option<Arc<D>> {
        let place = self.places.get_mut(&port)?;
        let Place::Chosen(chosen) = place else {
            return None;
        };
        let job = match mem::replace(&mut chosen.wait, Wait::No) {
            Wait::No => None,
            Wait::Use(job) => {
                job.end(Step::Failed(Failure::RemovedByGuest));
                None
            }
            Wait::Removal(mut job) => {
                job.enter(Phase::Destroying);
                Some(job)
            }
        };
        let old = mem::replace(place, Place::Leaving { job });
        // Another disk behind this port must not take its place, also not the same one again.
        self.from_start.remove(&port);
        match old {
            Place::Chosen(chosen) => Some(chosen.device),
            _ => None,
        }
    }

    /// Nothing of the device is left, and its files are closed. Returns false if it was not there.
    pub(super) fn destroyed(&mut self, port: u8, result: R) -> bool {
        let Some(place @ Place::Leaving { .. }) = self.places.get_mut(&port) else {
            return false;
        };
        if let Place::Leaving { job: Some(job) } = mem::replace(place, Place::Empty) {
            job.end(Step::Removed(result));
        }
        true
    }

    /// Chooses the devices of the next VM. Call this once for each VM, right before its devices are created.
    /// A device whose check ends later waits for the guest of that VM.
    pub(super) fn next_vm(&mut self) -> Next<D> {
        let mut next = Next {
            devices: Vec::new(),
            leaving: Vec::new(),
        };
        let ports: Vec<u8> = self.places.keys().copied().collect();
        for port in ports {
            self.choose(port);
            let Some(chosen) = self.chosen(port) else {
                continue;
            };
            // Also if the VM was paused, so that the guest does not know of it yet.
            if chosen.is_requested || matches!(chosen.wait, Wait::Removal(_)) {
                next.leaving
                    .extend(self.leave(port).map(|device| (port, device)));
            } else {
                next.devices.push((port, Arc::clone(&chosen.device)));
            }
        }
        next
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

    /// Whether [`Self::vm_ran`] has something to count.
    pub(super) fn waits_for_guest(&mut self) -> bool {
        self.places.values_mut().any(|place| {
            let job = match place {
                Place::Ready { job, .. } => Some(job),
                Place::Chosen(chosen) => chosen.wait.job(),
                _ => None,
            };
            job.is_some_and(|job| job.waits_for_guest())
        })
    }

    /// The VM has run for this time since the last call. Returns what the guest was never ready for.
    pub(super) fn vm_ran(&mut self, time: Duration) -> Unused<D> {
        let mut unused = Vec::new();
        for (port, place) in &mut self.places {
            match place {
                Place::Ready { job, .. } => {
                    if job.count(time)
                        && let Place::Ready { device, job, .. } = mem::replace(place, Place::Empty)
                    {
                        job.end(Step::Failed(Failure::GuestNotStarted));
                        unused.push((*port, device));
                    }
                }
                Place::Chosen(chosen) => {
                    if chosen.wait.job().is_some_and(|job| job.count(time))
                        && let Some(job) = chosen.wait.take()
                    {
                        job.end(Step::Failed(Failure::GuestDidNotRespond));
                    }
                }
                _ => {}
            }
        }
        unused
    }

    /// The VM has failed, and nobody knows whether there will be another one. All jobs end. What no guest
    /// has seen goes, and another VM does not get it.
    pub(super) fn vm_failed(&mut self) -> Unused<D> {
        self.end_jobs(|| Step::Failed(Failure::VmFailed))
    }

    /// There will be no other VM.
    pub(super) fn vm_ends(&mut self) -> Unused<D> {
        self.end_jobs(|| Step::Ending)
    }

    fn end_jobs(&mut self, step: impl Fn() -> Step<R>) -> Unused<D> {
        let mut unused = Vec::new();
        for (port, place) in &mut self.places {
            let (next, job, device) = match mem::replace(place, Place::Empty) {
                Place::Empty => continue,
                Place::Checking { job, .. } => (Place::Empty, Some(job), None),
                Place::Ready { device, job, .. } => (Place::Empty, Some(job), Some(device)),
                Place::Chosen(mut chosen) => {
                    let job = chosen.wait.take();
                    match chosen.was_shown {
                        true => (Place::Chosen(chosen), job, None),
                        false => (Place::Empty, job, Some(chosen.device)),
                    }
                }
                // The clean-up goes on.
                Place::Leaving { job } => (Place::Leaving { job: None }, job, None),
            };
            *place = next;
            if let Some(job) = job {
                job.end(step());
            }
            unused.extend(device.map(|device| (*port, device)));
        }
        unused
    }
}
