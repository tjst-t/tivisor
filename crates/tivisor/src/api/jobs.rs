//! What goes on after the reply to its request (6.5 in `docs/spec/02-management-api/02-vmm-socket.md`):
//! a save, of which only one can run, and the changes of devices ([`super::device_jobs`]).
//!
//! The two kinds only share the lock and the numbers. The limits, the last success and the data that
//! can be lost are about the saves alone, whatever happens to the devices.
//!
//! How a save has ended is decided once, in [`Jobs::finish`] or [`Jobs::end`], and never changes
//! after that. If the VM was saved before the end of the process was decided, it is always a success.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::device_jobs::{
    self, DeviceJob, DeviceJobs, NewChange, NoChange, Phase, RunningChange, Written,
};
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

/// How many saves there can be, with those that have ended in the last minutes ([`KEPT`]).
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
    /// Forgets what nobody can read, so that the memory for the jobs has a limit.
    pub(super) fn shorten(&mut self) {
        // Enough to see later that it is too long.
        let end = self.message.floor_char_boundary(MESSAGE + 4);
        self.message.truncate(end);
        self.message.shrink_to_fit();
    }

    #[cfg(test)]
    pub(super) fn memory(&self) -> usize {
        self.message.capacity() + size_of_val(&self.blockers[..])
    }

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

/// A save, as the API shows it.
#[derive(Debug, Clone)]
pub(super) struct SaveJob {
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

impl SaveJob {
    /// What was saved, and the ID of its data, after a success.
    fn success(&self) -> Option<(SavedMoment, SavedId)> {
        match self.ended {
            Some((Ended::Succeeded { moment, id, .. }, ..)) => Some((moment, id)),
            _ => None,
        }
    }

    fn moment(&self) -> Option<SavedMoment> {
        self.success().map(|(moment, _)| moment)
    }

    /// The device that was in this slot when the job ended.
    fn name_of(&self, slot: PciSlot) -> String {
        match self.names.iter().find(|(s, _)| *s == slot) {
            Some((_, device)) => device.id.clone(),
            // A defect, but nobody may miss that data can be lost.
            None => format!("PCI slot {slot}"),
        }
    }

    /// What all kinds of jobs have.
    fn shown(&self) -> Shown<'_> {
        let ended = self.ended.as_ref();
        Shown {
            number: self.number,
            kind: "save",
            request_id: &self.request_id,
            state: ended.map_or("running", |(ended, ..)| ended.state()),
            is_cancelable: ended.is_none(),
            done: self.progress.done(),
            total: self.total,
            started: self.started,
            ended: ended.map(|(_, time, _)| *time),
            error: ended.and_then(|(ended, ..)| ended.error()),
        }
    }

    /// The disks that the result warns about.
    fn disks(&self) -> (&[PciSlot], &[PartlyRecorded]) {
        match &self.ended {
            Some((
                Ended::Succeeded {
                    disks_not_flushed,
                    disks_partly_recorded,
                    ..
                },
                ..,
            )) => (disks_not_flushed, disks_partly_recorded),
            _ => (&[], &[]),
        }
    }

    #[cfg(test)]
    fn memory(&self) -> usize {
        let error = self.ended.as_ref().and_then(|(ended, ..)| ended.error());
        let (not_flushed, partly_recorded) = self.disks();
        let names = self.names.iter().map(|(_, device)| device.id.capacity());
        let names = names.sum::<usize>() + size_of_val(&self.names[..]);
        size_of::<Self>()
            + size_of::<Progress>()
            // There is a copy in the progress, and the lists of the success are there too.
            + 2 * (names + size_of_val(not_flushed) + size_of_val(partly_recorded))
            + self.request_id.capacity()
            + error.map_or(0, JobError::memory)
    }
}

/// The members of the type `Job` that all kinds have.
pub(super) struct Shown<'a> {
    pub(super) number: u64,
    pub(super) kind: &'static str,
    pub(super) request_id: &'a str,
    pub(super) state: &'static str,
    pub(super) is_cancelable: bool,
    pub(super) done: u64,
    pub(super) total: u64,
    pub(super) started: u64,
    pub(super) ended: Option<u64>,
    pub(super) error: Option<&'a JobError>,
}

/// How much of a job is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Detail {
    All,
    /// Without the blockers of an error.
    List,
    /// Also with only some disks.
    ShortList,
}

/// How many disks each list of a job has in a [`Detail::ShortList`].
const SHORT: usize = 8;

/// A job of any kind.
#[derive(Debug, Clone)]
pub(super) enum Job {
    Save(SaveJob),
    Device(DeviceJob),
}

impl Job {
    pub(super) fn number(&self) -> u64 {
        match self {
            Self::Save(job) => job.number,
            Self::Device(job) => job.number,
        }
    }

    /// What was saved, after a success.
    pub(super) fn moment(&self) -> Option<SavedMoment> {
        match self {
            Self::Save(job) => job.moment(),
            Self::Device(_) => None,
        }
    }

    /// Writes the type `Job` of the definition. `is_unchanged` tells whether the VM has not continued
    /// since then.
    pub(super) fn write(
        &self,
        is_unchanged: &dyn Fn(SavedMoment) -> bool,
        detail: Detail,
        to: ValueWriter<'_>,
    ) {
        let (shown, save, device) = match self {
            Self::Save(save) => (save.shown(), Some(save), None),
            Self::Device(device) => (device.shown(), None, Some(device)),
        };
        to.object(|job| {
            job.member("id").string(&name(shown.number));
            job.member("kind").string(shown.kind);
            job.member("request_id").string(shown.request_id);
            job.member("state").string(shown.state);
            job.member("cancelable").boolean(shown.is_cancelable);
            job.member("done_bytes").integer(shown.done);
            job.member("total_bytes").integer(shown.total);
            job.member("started_ms").integer(shown.started);
            if let Some(time) = shown.ended {
                job.member("ended_ms").integer(time);
            }
            if let Some((save, (moment, id))) = save.and_then(|save| Some((save, save.success()?)))
            {
                job.member("boot").integer(save.boot);
                job.member("vm_unchanged").boolean(is_unchanged(moment));
                job.member("saved_id").string(&id.to_string());
            }
            let (not_flushed, partly_recorded) = save.map_or((&[][..], &[][..]), SaveJob::disks);
            let name_of = |slot| match self {
                Self::Save(save) => save.name_of(slot),
                // It is only about this one.
                Self::Device(device) => device.device().id.clone(),
            };
            let most = match detail {
                Detail::ShortList => SHORT,
                Detail::All | Detail::List => usize::MAX,
            };
            job.member("disks_not_flushed").array(|disks| {
                for slot in not_flushed.iter().take(most) {
                    disks.element().string(&name_of(*slot));
                }
            });
            job.member("disks_partly_recorded").array(|disks| {
                for PartlyRecorded { slot, content } in partly_recorded.iter().take(most) {
                    disks.element().object(|to| {
                        to.member("disk").string(&name_of(*slot));
                        to.member("recorded").integer(content.recorded as u64);
                        to.member("chosen").integer(content.chosen as u64);
                    });
                }
            });
            let left_out =
                [not_flushed.len(), partly_recorded.len()].map(|n| n.saturating_sub(most));
            let left_out: usize = left_out.iter().sum();
            if left_out > 0 {
                job.member("disks_left_out").integer(left_out as u64);
            }
            if let Some(error) = shown.error {
                job.member("error").object(|to| {
                    to.member("code").string(error.code);
                    to.member("retry").string(error.retry.name());
                    to.member("message").shortened(&error.message, MESSAGE);
                    if let Some(slot) = error.slot {
                        to.member("device").string(&name_of(slot));
                    }
                    let blockers = match detail {
                        Detail::All => &error.blockers[..],
                        Detail::List | Detail::ShortList => &[],
                    };
                    let names = save.map_or(&[][..], |save| &save.names);
                    write_blockers(blockers, names, None, to.member("blockers"));
                });
            }
            if let Some(device) = device {
                job.member("change").object(|to| device.write_change(to));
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
    saves: Vec<SaveJob>,
    devices: DeviceJobs,
    /// How many there were, of both kinds.
    count: u64,
    loss: Option<Loss>,
    is_over: bool,
}

impl State {
    fn get(&self, number: u64) -> Option<Job> {
        let save = self.saves.iter().find(|job| job.number == number);
        let device = || self.devices.get(number).cloned().map(Job::Device);
        save.cloned().map(Job::Save).or_else(device)
    }

    /// The save that has not ended.
    fn running(&mut self) -> Option<&mut SaveJob> {
        self.saves.iter_mut().find(|job| job.ended.is_none())
    }

    /// The last save that has succeeded stays. Somebody can still copy the disks of that VM, and then
    /// ask whether it has continued.
    fn forget(&mut self, now: Instant) {
        let successes = self.saves.iter().filter(|job| job.moment().is_some());
        let last = successes.map(|job| job.number).max();
        self.devices.forget(now);
        self.saves.retain(|job| {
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
/// Nobody waits for anything while they have the lock of this, except for the locks of the events, of
/// the [`DeviceNames`] and of the names in the [`Progress`], which are only held for a moment. Those
/// of the VM can be held before it.
#[derive(Debug, Clone, Default)]
pub struct Jobs(Arc<Shared>);

impl Jobs {
    /// About how much memory all of this needs now.
    #[cfg(test)]
    pub(super) fn memory(&self) -> usize {
        let state = self.lock();
        let saves = state.saves.iter().map(SaveJob::memory).sum::<usize>();
        let devices = state.devices.all().iter().map(DeviceJob::memory);
        saves + devices.sum::<usize>()
    }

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

    /// Whether [`Self::begin`] can succeed. This also forgets the old ones of both kinds.
    pub(super) fn has_room(&self, now: Instant) -> bool {
        let mut state = self.lock();
        state.forget(now);
        state.saves.len() < MAX_JOBS
    }

    /// Begins a save. There must not be another one that runs. `boot` is the number of the VM, and
    /// `names` are those of its devices.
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
        if state.saves.len() >= MAX_JOBS {
            return Err(NoJob::Full);
        }
        state.count += 1;
        let job = SaveJob {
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
        state.saves.push(job);
        // With the lock, so that the end of the job cannot come before it.
        let events = &self.0.events;
        events.add_job(boot, name(running.number), "running", None, None);
        Ok(running)
    }

    /// Ends a save, unless that was decided before. `boot` is the number of the VM now. After a
    /// success, the number of the one that was saved counts.
    pub(super) fn finish(&self, number: u64, ended: Ended, boot: u64, now: Instant) {
        let mut state = self.lock();
        if state.running().is_some_and(|job| job.number == number) {
            self.end_running(&mut state, ended, boot, now);
        }
    }

    fn end_running(&self, state: &mut State, mut ended: Ended, boot: u64, now: Instant) {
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
        if let Ended::Failed(error) | Ended::Canceled(error) = &mut ended {
            error.shorten();
        }
        job.ended = Some((ended, unix_ms(), now));
        job.boot = boot;
        job.names = job.progress.names();
        if let Some(loss) = loss {
            state.loss = loss.map(|text| Loss { boot, text });
        }
        self.0.events.add_job(boot, name(number), code, None, text);
        self.0.changed.notify_all();
    }

    /// Whether there is room for the result of another request that changes a device, or how long until
    /// then.
    pub(super) fn time_until_room(&self, now: Instant) -> Duration {
        self.lock().devices.time_until_room(now)
    }

    /// Adds the event about the start or the end of a change. With the lock, so that the end cannot
    /// come before the start.
    fn tell_about_device(&self, state: &State, number: u64, boot: u64) {
        let Some(job) = state.devices.get(number) else {
            return;
        };
        let shown = job.shown();
        let message = shown.error.map(|error| error.message.clone());
        let device = Some(job.device().id.clone());
        let events = &self.0.events;
        events.add_job(boot, name(number), shown.state, device, message);
    }

    /// Asks a job to end. It can still succeed. Returns the job, if there is one.
    pub(super) fn cancel(&self, number: u64) -> Option<Job> {
        // With the lock, so that a change cannot come to its last phase meanwhile.
        let state = self.lock();
        let job = state.get(number)?;
        match &job {
            Job::Save(job) if job.ended.is_none() => job.cancel.store(true, Ordering::Relaxed),
            Job::Save(_) => {}
            Job::Device(job) => job.cancel(),
        }
        Some(job)
    }

    pub(super) fn get(&self, number: u64) -> Option<Job> {
        self.lock().get(number)
    }

    /// Those for the list. The oldest one is the first.
    pub(super) fn all(&self) -> Vec<Job> {
        let state = self.lock();
        let devices = state.devices.all().iter().filter(|job| job.is_listed());
        let devices = devices.cloned().map(Job::Device);
        let mut jobs: Vec<_> = devices
            .chain(state.saves.iter().cloned().map(Job::Save))
            .collect();
        jobs.sort_by_key(Job::number);
        jobs
    }

    /// The save that has succeeded last, and the ID of its data. It is never forgotten.
    pub fn last_success(&self) -> Option<(SavedMoment, SavedId)> {
        let state = self.lock();
        state.saves.iter().rev().find_map(SaveJob::success)
    }

    /// The number of the save that is not finished.
    pub fn running(&self) -> Option<u64> {
        self.lock().running().map(|job| job.number)
    }

    /// The operator lets the VM continue, and so does not rely on the last save.
    pub(super) fn resumed(&self) {
        self.lock().loss = None;
    }

    /// Waits until no save runs, but not longer than this. Nobody waits for the changes of devices:
    /// their files are only free when the process has ended.
    pub fn wait(&self, timeout: Duration) {
        let is_running = |state: &mut State| state.running().is_some();
        let changed = &self.0.changed;
        let result = changed.wait_timeout_while(self.lock(), timeout, is_running);
        drop(result.unwrap_or_else(PoisonError::into_inner));
    }

    /// It is decided how the process ends. Every job that still runs is canceled, whatever its thread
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
        for number in state.devices.end(Instant::now()) {
            self.tell_about_device(&state, number, boot);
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

/// The changes of devices.
#[cfg_attr(not(test), expect(dead_code, reason = "#385 begins these jobs"))]
impl Jobs {
    /// Begins to add or remove a device. `boot` is the number of the VM.
    pub(super) fn begin_change(
        &self,
        new: NewChange<'_>,
        boot: u64,
        now: Instant,
    ) -> Result<RunningChange, NoChange> {
        let mut state = self.lock();
        state.forget(now);
        if state.is_over {
            return Err(NoChange::Over);
        }
        let number = state.count + 1;
        let running = state.devices.begin(number, new, now)?;
        state.count = number;
        self.tell_about_device(&state, number, boot);
        Ok(running)
    }

    /// A change of a device goes on with this phase. If this returns false, somebody has canceled it, or
    /// it has ended, and its thread must not wait any longer. After [`Phase::Destroying`], nobody can
    /// cancel it.
    pub(super) fn advance(&self, number: u64, phase: Phase) -> bool {
        self.lock().devices.advance(number, phase)
    }

    /// What is known by now about the data of a device that is removed.
    pub(super) fn set_written(&self, number: u64, written: Written) {
        self.lock().devices.set_written(number, written);
    }

    /// Ends a change of a device, unless that was decided before. `boot` is the number of the VM now.
    pub(super) fn finish_change(
        &self,
        number: u64,
        ended: device_jobs::Ended,
        boot: u64,
        now: Instant,
    ) {
        let mut state = self.lock();
        if state.devices.finish(number, ended, now).is_some() {
            self.tell_about_device(&state, number, boot);
        }
    }
}

pub(super) fn unix_ms() -> u64 {
    let time = SystemTime::now().duration_since(UNIX_EPOCH);
    time.map_or(0, |time| time.as_millis() as u64)
}
