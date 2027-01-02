//! Compares the table with facts about devices and jobs, which were written down from `07-hotplug.md` and not
//! from the code: chapter 3 (additions), 4 (removals), 5 and 6 (resets, failures and the end).
//!
//! The test plays everybody around the table: the thread that checks a file, the control thread, the clean-up,
//! the guest and the operator. So each of them only does what it can do at that moment.

use std::sync::{Arc, Mutex};

use super::*;

const LIMIT: Duration = Duration::from_secs(60);
const PORTS: u8 = 3;

type Steps = Arc<Mutex<Vec<Step<u32>>>>;

/// What is true about a device. A device is a number, which its clean-up also tells as the result.
#[derive(Debug, Clone)]
struct Device {
    port: u8,
    value: u32,
    /// The number of the addition. `None` for one from the start.
    addition: Option<u64>,
    is_checked: bool,
    /// The VM gets it, and nobody can change that without the guest.
    is_chosen: bool,
    is_seen: bool,
    /// It never comes.
    is_unwanted: bool,
    /// The guest was asked to give it back.
    is_asked: bool,
    /// The host has decided to take the files.
    is_cut: bool,
    /// Neither this VM nor the next one has it.
    is_back: bool,
    /// Nothing of it is left except for the files.
    is_destroyed: bool,
    is_closed: bool,
}

impl Device {
    fn has_gone(&self) -> bool {
        self.is_back && self.is_destroyed && self.is_closed
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    Add,
    Remove,
    Force,
}

#[derive(Debug)]
struct JobFacts {
    number: u64,
    kind: Kind,
    device: u32,
    steps: Steps,
    /// What the time of the guest counts for. For an addition, this is the last reason why the device could not
    /// come yet.
    waits: Waits,
    /// What the document says. `None` while it goes on.
    expected: Option<Step<u32>>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Waits {
    /// For the operator, a check, the host or nothing.
    No,
    Now,
    /// The same, and nothing changes that any more but the guest or the end of the VM.
    UntilGuest,
}

/// The control thread has stopped a device, or is about to.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Stop {
    device: u32,
    is_canceled: bool,
    is_decided: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum CleanUp {
    Device,
    Files,
    Unused,
}

struct World {
    table: Ports<u32, u32>,
    random: u64,
    devices: Vec<Device>,
    jobs: Vec<JobFacts>,
    /// The threads that check a file, and whether they have passed on the result.
    checks: Vec<(u32, bool)>,
    stops: Vec<Stop>,
    cleanups: Vec<(u32, CleanUp)>,
    has_failed: bool,
    log: Vec<String>,
}

/// What no device of a guest tells.
const UNUSED: u32 = 0;

impl World {
    fn new(seed: u64) -> Self {
        let first = [(0, Some(1000)), (1, None), (2, None)];
        let device = Device {
            port: 0,
            value: 1000,
            addition: None,
            is_checked: true,
            is_chosen: true,
            is_seen: true,
            is_unwanted: false,
            is_asked: false,
            is_cut: false,
            is_back: false,
            is_destroyed: false,
            is_closed: false,
        };
        Self {
            table: Ports::new(first).unwrap(),
            random: seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1,
            devices: vec![device],
            jobs: Vec::new(),
            checks: Vec::new(),
            stops: Vec::new(),
            cleanups: Vec::new(),
            has_failed: false,
            log: Vec::new(),
        }
    }

    fn below(&mut self, below: u64) -> u64 {
        self.random ^= self.random << 13;
        self.random ^= self.random >> 7;
        self.random ^= self.random << 17;
        self.random % below
    }

    fn device(&mut self, value: u32) -> &mut Device {
        self.devices.iter_mut().find(|d| d.value == value).unwrap()
    }

    /// The job that goes on for this device.
    fn job_of(&mut self, device: u32) -> Option<&mut JobFacts> {
        let mut jobs = self.jobs.iter_mut();
        jobs.find(|job| job.device == device && job.expected.is_none())
    }

    /// The device that keeps this port in use. One that never comes does that only for whoever waits.
    fn user(&mut self, port: u8) -> Option<Device> {
        let waited: Vec<_> = self.jobs.iter().filter(|j| j.expected.is_none()).collect();
        let waited: Vec<_> = waited.iter().map(|job| job.device).collect();
        let mut devices = self.devices.iter().filter(|d| {
            d.port == port
                && match d.is_unwanted {
                    true => waited.contains(&d.value),
                    false => !d.has_gone(),
                }
        });
        let user = devices.next().cloned();
        assert!(devices.next().is_none(), "two devices: {:?}", self.log);
        user
    }

    fn end_job_of(&mut self, device: u32, step: Step<u32>) {
        if let Some(job) = self.job_of(device) {
            job.expected = Some(step);
        }
    }

    fn listener() -> (Listener<u32>, Steps) {
        let steps = Steps::default();
        let ours = Arc::clone(&steps);
        (Box::new(move |step| ours.lock().unwrap().push(step)), steps)
    }

    /// Nobody gets these, so somebody closes them.
    fn close(&mut self, unused: Unused<u32>, expected: &[u32]) {
        let mut values: Vec<u32> = unused.iter().map(|u| *u.device).collect();
        values.sort_unstable();
        let mut expected = expected.to_vec();
        expected.sort_unstable();
        assert_eq!(values, expected, "{:?}", self.log);
        for unused in unused {
            let value = Arc::try_unwrap(unused.device).expect("the last reference");
            assert_eq!(Some(unused.number), self.device(value).addition);
            assert_eq!(unused.port, self.device(value).port);
            self.device(value).is_unwanted = true;
            self.cleanups.push((value, CleanUp::Unused));
        }
    }

    fn add(&mut self, port: u8) {
        let is_unseen = |d: &&Device| !d.is_seen && !(d.is_unwanted && d.is_closed);
        let unseen = self.devices.iter().filter(is_unseen).count();
        let is_free = self.user(port).is_none();
        let (listener, steps) = Self::listener();
        let result = self.table.request_device(port, LIMIT, listener);
        let can_come = is_free && unseen < MOST_UNSEEN;
        assert_eq!(result.is_ok(), can_come, "{unseen} {:?}", self.log);
        if is_free && !can_come {
            assert_eq!(result, Err(Refusal::TooMany));
        }
        let Ok(number) = result else {
            return;
        };
        let value = self.devices.len() as u32;
        self.devices.push(Device {
            port,
            value,
            addition: Some(number),
            is_checked: false,
            is_chosen: false,
            is_seen: false,
            ..self.devices[0].clone()
        });
        let new = self.devices.last_mut().unwrap();
        (new.is_asked, new.is_cut, new.is_back) = (false, false, false);
        (new.is_destroyed, new.is_closed) = (false, false);
        self.checks.push((value, false));
        self.jobs.push(JobFacts {
            number,
            kind: Kind::Add,
            device: value,
            steps,
            waits: Waits::No,
            expected: None,
        });
    }

    fn remove(&mut self, port: u8, is_forced: bool, is_held: bool) {
        let user = self.user(port);
        let (listener, steps) = Self::listener();
        let result = self
            .table
            .request_removal(port, is_forced, LIMIT, listener, is_held);
        let job = user.as_ref().and_then(|d| {
            let job = self.job_of(d.value)?;
            Some(job.kind)
        });
        let can_go = match (&user, job) {
            (None, _) => false,
            (Some(_), None) => true,
            // An addition that nobody has seen can be taken back.
            (Some(device), Some(kind)) => kind == Kind::Add && !device.is_chosen,
        };
        assert_eq!(result.is_ok(), can_go, "{user:?} {job:?} {:?}", self.log);
        let Ok((number, unused)) = result else {
            return;
        };
        let device = user.unwrap();
        let mut expected = None;
        if job.is_some() {
            self.end_job_of(device.value, Step::Canceled);
            self.device(device.value).is_unwanted = true;
            let to_close: &[u32] = match device.is_checked {
                true => &[device.value],
                false => &[],
            };
            self.close(unused.into_iter().collect(), to_close);
        } else {
            assert!(unused.is_none());
            if device.is_cut && device.is_closed && is_forced {
                expected = Some(Step::Removed(device.value));
            }
        }
        self.jobs.push(JobFacts {
            number,
            kind: match is_forced {
                true => Kind::Force,
                false => Kind::Remove,
            },
            device: device.value,
            steps,
            waits: match is_forced || is_held {
                true => Waits::No,
                false => Waits::Now,
            },
            expected,
        });
    }

    /// Somebody looks at what has to wait (3.2 and 4.1). What waits only for the guest also does that while
    /// the VM is paused.
    fn looked(&mut self, is_held: bool, is_ready: bool) {
        for job in &mut self.jobs {
            if job.expected.is_some() || job.waits == Waits::UntilGuest {
                continue;
            }
            let device = self.devices.iter().find(|d| d.value == job.device).unwrap();
            let may_wait = match job.kind {
                Kind::Add => device.is_checked && !device.is_unwanted,
                Kind::Remove => !device.is_back && !device.is_unwanted,
                Kind::Force => false,
            };
            if !may_wait || is_held {
                job.waits = Waits::No;
            } else if job.kind == Kind::Remove || !is_ready {
                job.waits = Waits::Now;
            }
        }
    }

    fn waits_only_for_guest(&mut self, device: u32) {
        if let Some(job) = self.job_of(device) {
            job.waits = Waits::UntilGuest;
        }
    }

    fn cancel(&mut self, job: usize) {
        let JobFacts { number, device, .. } = self.jobs[job];
        let (kind, has_ended) = (self.jobs[job].kind, self.jobs[job].expected.is_some());
        let is_late =
            self.jobs[job].steps.lock().unwrap().last() == Some(&Step::Phase(Phase::Destroying));
        let (answer, unused) = self.table.cancel(number);
        let facts = self.device(device).clone();
        let stop = self.stops.iter_mut().find(|stop| stop.device == device);
        let mut to_close = Vec::new();
        let expected = if has_ended {
            Cancel::Unknown
        } else if kind == Kind::Add && !facts.is_chosen {
            if facts.is_checked {
                to_close.push(device);
            }
            Cancel::Done
        } else if let Some(stop) = stop.filter(|_| kind == Kind::Force) {
            match stop.is_decided {
                true => Cancel::TooLate,
                false => {
                    stop.is_canceled = true;
                    Cancel::Asked
                }
            }
        } else if facts.is_unwanted && !facts.is_checked {
            // Only the wait for a check that can hang.
            Cancel::Done
        } else if facts.is_unwanted || facts.is_back || facts.is_cut && !facts.is_closed {
            Cancel::TooLate
        } else {
            Cancel::Done
        };
        assert_eq!(answer, expected, "{facts:?} {:?}", self.log);
        if answer == Cancel::TooLate && !self.is_decided(device) {
            assert!(is_late, "the phase says that it can be taken back");
        }
        if answer == Cancel::Done {
            self.end_job_of(device, Step::Canceled);
            if kind == Kind::Add && !facts.is_chosen {
                self.device(device).is_unwanted = true;
            }
        }
        self.close(unused.into_iter().collect(), &to_close);
    }

    fn is_decided(&self, device: u32) -> bool {
        let mut stops = self.stops.iter();
        stops.any(|stop| stop.device == device && stop.is_decided)
    }

    fn check(&mut self) {
        if self.checks.is_empty() {
            return;
        }
        let index = self.below(self.checks.len() as u64) as usize;
        let (value, is_passed) = self.checks[index];
        let device = self.device(value).clone();
        let number = device.addition.unwrap();
        if !is_passed && !(device.is_unwanted && self.below(2) == 0) {
            self.checks[index].1 = true;
            let has_failed = self.below(4) == 0;
            let result = match has_failed {
                true => Err(Cause::Locked.with("locked")),
                false => Ok(value),
            };
            let back = self.table.check_ended(device.port, number, result);
            let is_returned = device.is_unwanted && !has_failed;
            assert_eq!(back, is_returned.then_some(value));
            if device.is_unwanted {
                return;
            }
            if has_failed {
                let reason = Cause::Locked.with("locked");
                self.end_job_of(value, Step::Failed(Failure::NotCreated(reason)));
                self.device(value).is_unwanted = true;
            } else {
                self.device(value).is_checked = true;
            }
            return;
        }
        self.checks.swap_remove(index);
        assert_eq!(
            self.table.is_closing(number),
            device.is_unwanted && !device.is_closed,
            "{device:?}"
        );
        self.table.closed(number, Holder::Check, UNUSED);
        if device.is_unwanted && !device.is_checked {
            self.device(value).is_closed = true;
            self.end_job_of(value, Step::Removed(UNUSED));
            assert!(!self.table.is_closing(number));
        }
    }

    /// Only the control thread does this, while the VM runs.
    fn begin(&mut self) {
        let (is_held, is_ready) = (self.below(3) == 0, self.below(3) != 0);
        let begun = self.table.begin(is_held, is_ready);
        self.looked(is_held, is_ready);
        for begun in begun {
            assert!(!is_held);
            match begun {
                Begin::Show(port, device) => {
                    let value = *device;
                    drop(device);
                    let facts = self.device(value);
                    assert!(facts.is_checked && !facts.is_chosen && !facts.is_unwanted);
                    facts.is_chosen = true;
                    self.waits_only_for_guest(value);
                    // Somebody can lose the patience in between.
                    if self.below(4) == 0
                        && let Some(job) = self.jobs.iter().position(|j| j.device == value)
                    {
                        self.cancel(job);
                        let (is_forced, is_held) = (self.below(2) == 0, self.below(2) == 0);
                        self.remove(port, is_forced, is_held);
                    }
                    if self.below(4) == 0 {
                        self.not_shown(port, value);
                    } else {
                        assert_eq!(self.table.shown(port), Some(&value));
                        self.device(value).is_seen = true;
                    }
                }
                Begin::Ask(port) => {
                    let device = self.user(port).unwrap();
                    assert_eq!(self.job_of(device.value).unwrap().kind, Kind::Remove);
                    assert!(!device.is_back);
                    self.device(device.value).is_asked = true;
                    self.waits_only_for_guest(device.value);
                }
                Begin::Detach(port, limit) => {
                    assert_eq!(limit, LIMIT);
                    let device = self.user(port).unwrap();
                    assert_eq!(self.job_of(device.value).unwrap().kind, Kind::Force);
                    self.stops.push(Stop {
                        device: device.value,
                        is_canceled: false,
                        is_decided: false,
                    });
                }
            }
        }
        let canceled: Vec<u8> = self.table.canceled().collect();
        let stops = self.stops.iter().filter(|stop| stop.is_canceled);
        let mut expected: Vec<_> = stops.map(|stop| stop.device).collect();
        expected.sort_unstable();
        let mut values = Vec::new();
        for port in canceled {
            values.push(self.user(port).unwrap().value);
        }
        values.sort_unstable();
        assert_eq!(values, expected);
    }

    fn not_shown(&mut self, port: u8, value: u32) {
        let reason = match self.below(2) {
            0 => Failure::VmFailed,
            _ => Failure::NotCreated(Cause::Host.with("no thread")),
        };
        let unused = self.table.not_shown(port, reason.clone()).unwrap();
        if self.job_of(value).is_some_and(|job| job.kind == Kind::Add) {
            self.end_job_of(value, Step::Failed(reason));
        }
        self.close(vec![unused], &[value]);
    }

    /// The control thread goes on with a device that it has stopped.
    fn go_on(&mut self) {
        if self.stops.is_empty() {
            return;
        }
        let index = self.below(self.stops.len() as u64) as usize;
        let Stop {
            device,
            is_canceled,
            is_decided,
        } = self.stops[index];
        let port = self.device(device).port;
        if is_decided {
            if self.below(4) == 0 {
                self.table.not_stopped(port);
                self.stops[index].is_decided = false;
                return;
            }
            self.stops.remove(index);
            let taken = self.table.detached(port).unwrap();
            assert_eq!(Arc::try_unwrap(taken), Ok(device));
            self.device(device).is_cut = true;
            self.cleanups.push((device, CleanUp::Files));
            return;
        }
        let has_stopped = self.below(3) != 0;
        let decision = self.table.may_detach(port, has_stopped);
        assert_eq!(decision == MayDetach::Canceled, is_canceled);
        if decision == MayDetach::Yes && has_stopped {
            self.stops[index].is_decided = true;
            return;
        }
        self.stops.remove(index);
        self.table.not_detached(port, Failure::IoNotFinished);
        let step = match is_canceled {
            true => Step::Canceled,
            false => Step::Failed(Failure::IoNotFinished),
        };
        self.end_job_of(device, step);
    }

    fn give_back(&mut self, port: u8) {
        let Some(device) = self.user(port).filter(|d| d.is_seen && !d.is_back) else {
            return;
        };
        if self.is_decided(device.value) {
            // The control thread does one after the other.
            return;
        }
        self.stops.retain(|stop| stop.device != device.value);
        let taken = self.table.given_back(port);
        let expected = (!device.is_cut).then_some(device.value);
        assert_eq!(taken.map(|d| *d), expected);
        self.device(device.value).is_back = true;
        self.cleanups.push((device.value, CleanUp::Device));
        if self
            .job_of(device.value)
            .is_some_and(|job| job.kind == Kind::Add)
        {
            self.end_job_of(device.value, Step::Failed(Failure::RemovedByGuest));
        }
    }

    fn clean_up(&mut self) {
        if self.cleanups.is_empty() {
            return;
        }
        let index = self.below(self.cleanups.len() as u64) as usize;
        let (value, kind) = self.cleanups.swap_remove(index);
        let device = self.device(value).clone();
        match kind {
            CleanUp::Device => {
                self.device(value).is_destroyed = true;
                // Nothing else knows the files if the host has them not.
                let result = match device.is_cut {
                    true => UNUSED,
                    false => value,
                };
                if !device.is_cut {
                    self.device(value).is_closed = true;
                }
                let is_last = self.device(value).has_gone();
                assert_eq!(self.table.is_last_part(device.port, Part::Device), is_last);
                assert!(self.table.destroyed(device.port, result));
                if is_last {
                    self.end_job_of(value, Step::Removed(value));
                }
            }
            CleanUp::Files => {
                self.device(value).is_closed = true;
                let is_last = self.device(value).has_gone();
                assert_eq!(self.table.is_last_part(device.port, Part::Files), is_last);
                self.table.files_closed(device.port, value);
                self.end_job_of(value, Step::Removed(value));
            }
            CleanUp::Unused => {
                let number = device.addition.unwrap();
                assert!(self.table.is_closing(number));
                self.table.closed(number, Holder::CleanUp, UNUSED);
                self.device(value).is_closed = true;
                self.end_job_of(value, Step::Removed(UNUSED));
                assert!(!self.table.is_closing(number));
            }
        }
    }

    /// The control thread of a VM that ends. The devices that had to stop go, except for those that somebody
    /// has taken back before.
    fn end_vm(&mut self) {
        while let Some(stop) = self.stops.last().copied() {
            let job = self.jobs.iter().rposition(|job| job.device == stop.device);
            // Somebody can take it back right before the decision, or too late.
            let can_cancel = job.filter(|_| self.below(4) == 0);
            if let Some(job) = can_cancel {
                self.cancel(job);
            }
            let stop = self.stops.pop().unwrap_or(stop);
            let device = self.device(stop.device).clone();
            if stop.is_decided {
                // The control thread had this to do first.
                let taken = self.table.detached(device.port).unwrap();
                assert_eq!(*taken, device.value);
                self.device(stop.device).is_cut = true;
                self.cleanups.push((stop.device, CleanUp::Files));
            } else if self.table.stays_after_vm(device.port) {
                assert!(stop.is_canceled);
                self.end_job_of(stop.device, Step::Canceled);
            } else {
                assert!(!stop.is_canceled);
                let taken = self.table.given_back(device.port).unwrap();
                assert_eq!(*taken, device.value);
                self.device(stop.device).is_back = true;
                self.cleanups.push((stop.device, CleanUp::Device));
            }
            if let Some(job) = job.filter(|_| self.below(4) == 0) {
                self.cancel(job);
            }
        }
    }

    fn reset(&mut self) {
        if !self.has_failed {
            self.end_vm();
        }
        self.has_failed = false;
        let freed: Vec<u8> = self.table.freed_by_reset().collect();
        let next = self.table.next_vm();
        let mut expected_freed = Vec::new();
        let (mut stay, mut leave) = (Vec::new(), Vec::new());
        for port in 0..PORTS {
            let Some(device) = self.user(port) else {
                continue;
            };
            let value = device.value;
            if device.is_unwanted || device.is_back || !device.is_checked {
                continue;
            }
            if device.is_cut {
                // The guest that had it is gone.
                let facts = self.device(value);
                (facts.is_back, facts.is_destroyed) = (true, true);
                if device.is_closed {
                    expected_freed.push(port);
                    self.end_job_of(value, Step::Removed(value));
                }
                continue;
            }
            if !device.is_chosen {
                self.device(value).is_chosen = true;
                self.waits_only_for_guest(value);
            }
            let job = self.job_of(value).map(|job| job.kind);
            if device.is_asked || matches!(job, Some(Kind::Remove | Kind::Force)) {
                leave.push((port, value));
                self.device(value).is_back = true;
                self.cleanups.push((value, CleanUp::Device));
            } else {
                stay.push((port, value));
            }
        }
        let plain = |list: &[(u8, Arc<u32>)]| -> Vec<(u8, u32)> {
            list.iter()
                .map(|(port, device)| (*port, **device))
                .collect()
        };
        assert_eq!(freed, expected_freed, "{:?}", self.log);
        assert_eq!(plain(&next.devices), stay, "{:?}", self.log);
        assert_eq!(plain(&next.leaving), leave, "{:?}", self.log);
        drop(next);
        if self.below(4) == 0 {
            // The next VM cannot be created.
            self.fail(false);
            return;
        }
        let new = self.table.vm_begins();
        let unseen = stay.iter().filter(|(_, value)| {
            let mut devices = self.devices.iter();
            devices.any(|d| d.value == *value && !d.is_seen)
        });
        assert_eq!(plain(&new), unseen.copied().collect::<Vec<_>>());
        for (_, value) in stay {
            self.device(value).is_seen = true;
        }
    }

    fn fail(&mut self, is_over: bool) {
        self.end_vm();
        self.has_failed = true;
        let unused = match is_over {
            false => self.table.vm_failed(),
            true => self.table.vm_ends(),
        };
        let (mut to_close, mut expected) = (Vec::new(), Vec::new());
        for port in 0..PORTS {
            let Some(device) = self.user(port) else {
                continue;
            };
            // What only waits for a file that no guest can use any more goes on.
            let only_closes = device.is_unwanted || device.is_cut && !device.is_closed;
            if is_over || !only_closes {
                expected.push(device.value);
            }
            if !device.is_seen && !device.is_unwanted {
                if device.is_checked {
                    to_close.push(device.value);
                }
                self.device(device.value).is_unwanted = true;
            }
        }
        for value in expected {
            let step = match is_over {
                false => Step::Failed(Failure::VmFailed),
                true => Step::Ending,
            };
            self.end_job_of(value, step);
        }
        self.close(unused, &to_close);
    }

    fn lose_patience(&mut self) {
        self.table.vm_ran(LIMIT);
        let mut to_close = Vec::new();
        for index in 0..self.jobs.len() {
            if self.jobs[index].expected.is_some() {
                continue;
            }
            let JobFacts {
                device,
                kind,
                waits,
                ..
            } = self.jobs[index];
            let facts = self.device(device).clone();
            // The guest has done its part, or nobody asks it any more.
            if waits == Waits::No || facts.is_back || facts.is_unwanted {
                continue;
            }
            let failure = if kind == Kind::Add && !facts.is_chosen {
                to_close.push(device);
                Failure::GuestNotStarted
            } else {
                Failure::GuestDidNotRespond
            };
            self.jobs[index].expected = Some(Step::Failed(failure));
        }
        let unused = self.table.end_late();
        self.close(unused, &to_close);
    }

    /// Everybody has learned what is right, and only that.
    fn compare(&mut self) {
        for job in &self.jobs {
            let steps = job.steps.lock().unwrap();
            let is_end = |step: &&Step<u32>| !matches!(step, Step::Phase(_));
            let ends: Vec<_> = steps.iter().filter(is_end).collect();
            let expected: Vec<_> = job.expected.iter().collect();
            assert_eq!(ends, expected, "{job:?} {:?}", self.log);
            let phases = steps.iter().filter(|step| !is_end(step)).count();
            assert!(steps[..phases].iter().all(|step| !is_end(&step)));
            // Nobody can come back from there (8.2).
            let destroying = Step::Phase(Phase::Destroying);
            let begin = steps[..phases].iter().position(|step| *step == destroying);
            assert!(begin.is_none_or(|index| index + 1 == phases), "{steps:?}");
        }
        for port in 0..PORTS {
            let is_free = self.user(port).is_none();
            let reason = self.table.next_number(port).err();
            assert_eq!(
                matches!(reason, None | Some(Refusal::TooMany)),
                is_free,
                "{reason:?} {:?}",
                self.log
            );
            // The disk from the start is a boot disk until its files or itself go.
            let first = &self.devices[0];
            let can_boot = first.port == port && !first.is_cut && !first.is_back;
            assert_eq!(self.table.can_be_in_boot_order(port), can_boot);
        }
    }

    fn step(&mut self) {
        let port = self.below(PORTS.into()) as u8;
        let what = self.below(17);
        self.log.push(format!("{what} {port}"));
        match what {
            // The VM has failed, so the operator can only reset it, and no control thread is there.
            0..=9 if self.has_failed => match what {
                0..=3 => self.clean_up(),
                4..=6 => self.check(),
                _ if self.below(4) == 0 => self.reset(),
                _ => {}
            },
            0 | 1 => self.add(port),
            2 | 3 => {
                let (is_forced, is_held) = (self.below(2) == 0, self.below(2) == 0);
                self.remove(port, is_forced, is_held);
            }
            4 | 5 => self.begin(),
            6 | 7 => self.go_on(),
            8 => self.give_back(port),
            9 => {
                let user = self
                    .user(port)
                    .filter(|d| d.is_seen && !d.is_cut && !d.is_back);
                self.table.is_used(port);
                if let Some(device) = user
                    && self
                        .job_of(device.value)
                        .is_some_and(|j| j.kind == Kind::Add)
                {
                    self.end_job_of(device.value, Step::Added);
                }
            }
            10 | 11 => self.check(),
            12 | 13 => self.clean_up(),
            14 if !self.jobs.is_empty() => {
                // Mostly those that can still go on.
                let count = self.jobs.len() as u64;
                let index = count - 1 - self.below(count.min(4));
                self.cancel(index as usize);
            }
            15 => match self.below(4) {
                0 => self.fail(false),
                1 if !self.has_failed => self.lose_patience(),
                _ => self.reset(),
            },
            _ => {
                let (is_held, is_ready) = (self.below(2) == 0, self.below(2) == 0);
                self.table.look(is_held, is_ready);
                self.looked(is_held, is_ready);
            }
        }
    }
}

#[test]
fn the_table_does_what_the_document_says() {
    let mut ends = BTreeMap::<String, u32>::new();
    for seed in 1..=6000 {
        let mut world = World::new(seed);
        for _ in 0..80 {
            world.step();
            world.compare();
        }
        world.fail(true);
        world.compare();
        while !world.cleanups.is_empty() {
            world.clean_up();
            world.compare();
        }
        while !world.checks.is_empty() {
            world.check();
        }
        // Nothing is open except for what the last VM has.
        for device in &world.devices {
            assert!(device.is_closed || device.is_seen && !device.is_cut && !device.is_back);
        }
        assert!(world.table.closing.is_empty());
        for job in &world.jobs {
            let end = match job.expected.as_ref().unwrap() {
                Step::Removed(_) => "Removed".into(),
                Step::Failed(failure) => failure.code().into(),
                step => format!("{step:?}"),
            };
            *ends.entry(format!("{:?} {end}", job.kind)).or_default() += 1;
        }
    }
    println!("{ends:#?}");
    // The random steps are only worth something if they come to every end.
    let all = [
        (
            "Add",
            &["Added", "Canceled", "DeviceInUse", "DeviceNotCreated"][..],
        ),
        (
            "Add",
            &["GuestNotStarted", "GuestDidNotRespond", "RemovedByGuest"],
        ),
        ("Remove", &["Removed", "Canceled", "GuestDidNotRespond"]),
        ("Force", &["Removed", "Canceled", "IoNotFinished"]),
    ];
    for (kind, names) in all {
        for end in names.iter().chain(&["VmFailed", "Ending"]) {
            let count = ends.get(&format!("{kind} {end}")).copied().unwrap_or(0);
            assert!(count >= 20, "{kind} {end}: {count}");
        }
    }
}
