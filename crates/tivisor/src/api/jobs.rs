//! What goes on after the reply to its request: so far only `Save` (6.5 in
//! `docs/spec/02-management-api/02-vmm-socket.md`).
//!
//! How a job has ended is decided once, in [`Jobs::finish`] or [`Jobs::end`], and never changes
//! after that. If the VM was saved before the end of the process was decided, it is always a success.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::events::Events;
use super::records::KEPT;
use super::request::Retry;
use super::status::write_blockers;
use crate::blockers::Blocker;
use crate::device_names::{DeviceId, DeviceNames};
use crate::json::ValueWriter;
use crate::pci::PartlyRecorded;
use crate::pci::PciSlot;
use crate::save::{Progress, SavedMoment, Success};
use crate::saved::SavedId;

/// How many there can be, with those that have ended in the last minutes ([`KEPT`]).
pub(super) const MAX_JOBS: usize = 16;

/// The longest message of an error, in bytes of the reply. All of the jobs fit into one.
const MESSAGE: usize = 1024;

const PREFIX: &str = "job-";

/// The ID in the API.
pub(super) fn name(number: u64) -> String {
    format!("{PREFIX}{number}")
}

/// The number of a job. 0 is never one, so it stands for every text that is no ID.
pub(super) fn number(name: &str) -> u64 {
    let number = name.strip_prefix(PREFIX).and_then(|n| n.parse().ok());
    number.filter(|n| self::name(*n) == name).unwrap_or(0)
}

/// Why a job has not succeeded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct JobError {
    pub(super) code: &'static str,
    pub(super) retry: Retry,
    pub(super) message: String,
    /// The PCI slot of the device that is the reason.
    pub(super) slot: Option<PciSlot>,
    pub(super) blockers: Vec<Blocker>,
}

impl JobError {
    pub(super) fn new(code: &'static str, retry: Retry, message: impl Into<String>) -> Self {
        Self {
            code,
            retry,
            message: message.into(),
            slot: None,
            blockers: Vec::new(),
        }
    }

    /// The VM ends before the job does.
    pub(super) fn ending() -> Self {
        let text = "the save was canceled because the VM ends";
        Self::new("Ending", Retry::Never, text)
    }

    pub(super) fn canceled() -> Self {
        let text = "the save was canceled";
        Self::new("Canceled", Retry::Now, text)
    }
}

/// How a job has ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Ended {
    Succeeded {
        /// The PCI slots of the disks that can lack data.
        disks_not_flushed: Vec<PciSlot>,
        disks_partly_recorded: Vec<PartlyRecorded>,
        /// Which VM was saved, and when. The number of the VM can be another one already.
        moment: SavedMoment,
        id: SavedId,
    },
    Failed(JobError),
    /// Somebody has decided that, and nothing has failed.
    Canceled(JobError),
}

impl From<Success> for Ended {
    fn from(success: Success) -> Self {
        Self::Succeeded {
            disks_not_flushed: success.disks_not_flushed,
            disks_partly_recorded: success.disks_partly_recorded,
            moment: success.moment,
            id: success.id,
        }
    }
}

impl Ended {
    fn state(&self) -> &'static str {
        match self {
            Self::Succeeded { .. } => "succeeded",
            Self::Failed(_) => "failed",
            Self::Canceled(_) => "canceled",
        }
    }

    fn error(&self) -> Option<&JobError> {
        match self {
            Self::Succeeded { .. } => None,
            Self::Failed(error) | Self::Canceled(error) => Some(error),
        }
    }
}

/// A job, as the API shows it.
#[derive(Debug, Clone)]
pub(super) struct Job {
    number: u64,
    request_id: String,
    /// Of all RAM.
    total: u64,
    progress: Arc<Progress>,
    /// Somebody wants it to end.
    cancel: Arc<AtomicBool>,
    /// Unix time in milliseconds.
    started: u64,
    /// The same for the end, and when that was for the limit.
    ended: Option<(Ended, u64, Instant)>,
    /// The number of the VM at the end. After a success, that is the one that was saved.
    boot: u64,
    /// Those of the devices at the end. Later, a slot can have another one, and what the job tells
    /// is not about that.
    names: Vec<(PciSlot, DeviceId)>,
}

impl Job {
    /// What was saved, after a success.
    pub(super) fn moment(&self) -> Option<SavedMoment> {
        match self.ended {
            Some((Ended::Succeeded { moment, .. }, ..)) => Some(moment),
            _ => None,
        }
    }

    /// The device that was in this slot when the job ended.
    fn name_of(&self, slot: PciSlot) -> String {
        match self.names.iter().find(|(s, _)| *s == slot) {
            Some((_, device)) => device.id.clone(),
            // A defect, but nobody may miss that data can be lost.
            None => format!("PCI slot {slot}"),
        }
    }

    /// Writes the type `Job` of the definition. `is_unchanged` tells whether the VM has not continued
    /// since then.
    pub(super) fn write(
        &self,
        is_unchanged: &dyn Fn(SavedMoment) -> bool,
        with_blockers: bool,
        to: ValueWriter<'_>,
    ) {
        let ended = self.ended.as_ref();
        to.object(|job| {
            job.member("id").string(&name(self.number));
            job.member("kind").string("save");
            job.member("request_id").string(&self.request_id);
            let state = ended.map_or("running", |(ended, ..)| ended.state());
            job.member("state").string(state);
            job.member("cancelable").boolean(ended.is_none());
            job.member("done_bytes").integer(self.progress.done());
            job.member("total_bytes").integer(self.total);
            job.member("started_ms").integer(self.started);
            if let Some((_, time, _)) = ended {
                job.member("ended_ms").integer(*time);
            }
            if let Some(moment) = self.moment() {
                job.member("boot").integer(self.boot);
                job.member("vm_unchanged").boolean(is_unchanged(moment));
            }
            let (not_flushed, partly_recorded) = match ended {
                Some((
                    Ended::Succeeded {
                        disks_not_flushed,
                        disks_partly_recorded,
                        ..
                    },
                    ..,
                )) => (&disks_not_flushed[..], &disks_partly_recorded[..]),
                _ => (&[][..], &[][..]),
            };
            job.member("disks_not_flushed").array(|disks| {
                for slot in not_flushed {
                    disks.element().string(&self.name_of(*slot));
                }
            });
            job.member("disks_partly_recorded").array(|disks| {
                for PartlyRecorded { slot, content } in partly_recorded {
                    disks.element().object(|to| {
                        to.member("disk").string(&self.name_of(*slot));
                        to.member("recorded").integer(content.recorded as u64);
                        to.member("chosen").integer(content.chosen as u64);
                    });
                }
            });
            if let Some(error) = ended.and_then(|(ended, ..)| ended.error()) {
                job.member("error").object(|to| {
                    to.member("code").string(error.code);
                    to.member("retry").string(error.retry.name());
                    to.member("message").shortened(&error.message, MESSAGE);
                    if let Some(slot) = error.slot {
                        to.member("device").string(&self.name_of(slot));
                    }
                    let blockers = match with_blockers {
                        true => &error.blockers[..],
                        false => &[],
                    };
                    write_blockers(blockers, &self.names, None, to.member("blockers"));
                });
            }
        });
    }
}

/// The thread that does the job has this.
pub(super) struct Running {
    pub(super) number: u64,
    pub(super) progress: Arc<Progress>,
    pub(super) cancel: Arc<AtomicBool>,
}

/// Why there cannot be a new job.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum NoJob {
    /// Too many have to be kept.
    Full,
    /// It is decided how the process ends.
    Over,
}

/// Data can be missing in what was saved last.
#[derive(Debug)]
struct Loss {
    /// The number of the VM at that moment. The data of another one are something else.
    boot: u64,
    text: String,
}

#[derive(Debug, Default)]
struct State {
    /// The oldest one is the first.
    jobs: Vec<Job>,
    /// How many there were.
    count: u64,
    loss: Option<Loss>,
    is_over: bool,
}

impl State {
    fn running(&mut self) -> Option<&mut Job> {
        self.jobs.iter_mut().find(|job| job.ended.is_none())
    }

    /// The last success stays. Somebody can still copy the disks of that VM, and then ask whether it
    /// has continued.
    fn forget(&mut self, now: Instant) {
        let successes = self.jobs.iter().filter(|job| job.moment().is_some());
        let last = successes.map(|job| job.number).max();
        self.jobs.retain(|job| {
            let ended = job.ended.as_ref();
            Some(job.number) == last
                || ended.is_none_or(|(.., end)| now.saturating_duration_since(*end) < KEPT)
        });
    }
}

#[derive(Debug, Default)]
struct Shared {
    state: Mutex<State>,
    /// A job has ended.
    changed: Condvar,
    events: Events,
}

/// The jobs of this process, also of earlier VMs before a reset. All copies are the same.
///
/// Nobody waits for anything while they have the lock of this, except for the one of the events.
/// Those of the VM can be held before it.
#[derive(Debug, Clone, Default)]
pub struct Jobs(Arc<Shared>);

impl Jobs {
    /// Each start and each end of a job is one of `events`.
    pub fn new(events: Events) -> Self {
        Self(Arc::new(Shared {
            events,
            ..Shared::default()
        }))
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether [`Self::begin`] can succeed.
    pub(super) fn has_room(&self, now: Instant) -> bool {
        let mut state = self.lock();
        state.forget(now);
        state.jobs.len() < MAX_JOBS
    }

    /// There must not be another one that runs. `boot` is the number of the VM, and `names` are those
    /// of its devices.
    pub(super) fn begin(
        &self,
        request_id: &str,
        total: u64,
        boot: u64,
        names: DeviceNames,
        now: Instant,
    ) -> Result<Running, NoJob> {
        let mut state = self.lock();
        state.forget(now);
        if state.is_over {
            return Err(NoJob::Over);
        }
        if state.jobs.len() >= MAX_JOBS {
            return Err(NoJob::Full);
        }
        state.count += 1;
        let job = Job {
            number: state.count,
            request_id: request_id.into(),
            total,
            progress: Arc::new(Progress::new(names)),
            cancel: Arc::default(),
            started: unix_ms(),
            ended: None,
            boot,
            names: Vec::new(),
        };
        let running = Running {
            number: job.number,
            progress: Arc::clone(&job.progress),
            cancel: Arc::clone(&job.cancel),
        };
        state.jobs.push(job);
        // With the lock, so that the end of the job cannot come before it.
        let events = &self.0.events;
        events.add_job(boot, name(running.number), "running", None);
        Ok(running)
    }

    /// Ends a job, unless that was decided before. `boot` is the number of the VM now. After a
    /// success, the number of the one that was saved counts.
    pub(super) fn finish(&self, number: u64, ended: Ended, boot: u64, now: Instant) {
        let mut state = self.lock();
        if state.running().is_some_and(|job| job.number == number) {
            self.end_running(&mut state, ended, boot, now);
        }
    }

    fn end_running(&self, state: &mut State, ended: Ended, boot: u64, now: Instant) {
        let Some(job) = state.running() else {
            return;
        };
        let boot = match &ended {
            Ended::Succeeded { moment, .. } => moment.boot,
            _ => boot,
        };
        let (number, code) = (job.number, ended.state());
        let text = ended.error().map(|error| error.message.clone());
        let loss = match &ended {
            Ended::Succeeded { .. } => Some(None),
            Ended::Failed(error) => Some(Some(format!(
                "the last save has failed, so there may be no saved data: {}",
                error.message
            ))),
            Ended::Canceled(error) if error.code == JobError::ending().code => Some(Some(
                "it ended during a save, so the files of that are not usable".to_owned(),
            )),
            // This is what somebody wanted, and an earlier failure still counts.
            Ended::Canceled(_) => None,
        };
        job.ended = Some((ended, unix_ms(), now));
        job.boot = boot;
        job.names = job.progress.names();
        if let Some(loss) = loss {
            state.loss = loss.map(|text| Loss { boot, text });
        }
        self.0.events.add_job(boot, name(number), code, text);
        self.0.changed.notify_all();
    }

    /// Asks a job to end. It can still succeed. Returns the job, if there is one.
    pub(super) fn cancel(&self, number: u64) -> Option<Job> {
        let job = self.get(number)?;
        if job.ended.is_none() {
            job.cancel.store(true, Ordering::Relaxed);
        }
        Some(job)
    }

    pub(super) fn get(&self, number: u64) -> Option<Job> {
        let state = self.lock();
        state.jobs.iter().find(|job| job.number == number).cloned()
    }

    /// The oldest one is the first.
    pub(super) fn all(&self) -> Vec<Job> {
        self.lock().jobs.clone()
    }

    /// The save that has succeeded last, and the ID of its data. It is never forgotten.
    pub fn last_success(&self) -> Option<(SavedMoment, SavedId)> {
        let state = self.lock();
        state.jobs.iter().rev().find_map(|job| match &job.ended {
            Some((Ended::Succeeded { moment, id, .. }, ..)) => Some((*moment, *id)),
            _ => None,
        })
    }

    /// The number of the one that is not finished.
    pub fn running(&self) -> Option<u64> {
        self.lock().running().map(|job| job.number)
    }

    /// The operator lets the VM continue, and so does not rely on the last save.
    pub(super) fn resumed(&self) {
        self.lock().loss = None;
    }

    /// Waits until no job runs, but not longer than this.
    pub fn wait(&self, timeout: Duration) {
        let is_running = |state: &mut State| state.running().is_some();
        let changed = &self.0.changed;
        let result = changed.wait_timeout_while(self.lock(), timeout, is_running);
        drop(result.unwrap_or_else(PoisonError::into_inner));
    }

    /// It is decided how the process ends. A job that still runs is canceled, whatever its thread
    /// does after that, and there is no other one. But if the VM is saved already, and only the
    /// thread has not told it yet, the job has succeeded: its files can be the only data of the
    /// guest. `boot` is the number of the VM.
    pub fn end(&self, boot: u64) {
        let mut state = self.lock();
        state.is_over = true;
        if let Some(job) = state.running() {
            let ended = match job.progress.close() {
                Some(success) => success.into(),
                None if job.cancel.load(Ordering::Relaxed) => Ended::Canceled(JobError::canceled()),
                None => Ended::Canceled(JobError::ending()),
            };
            self.end_running(&mut state, ended, boot, Instant::now());
        }
    }

    /// Why the end of the VM with this number can lose data: the last save has not succeeded, and
    /// nobody has let the VM continue since then.
    pub fn loss(&self, boot: u64) -> Option<String> {
        let state = self.lock();
        let loss = state.loss.as_ref().filter(|loss| loss.boot == boot)?;
        Some(loss.text.clone())
    }
}

fn unix_ms() -> u64 {
    let time = SystemTime::now().duration_since(UNIX_EPOCH);
    time.map_or(0, |time| time.as_millis() as u64)
}
