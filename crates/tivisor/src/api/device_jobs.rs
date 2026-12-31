//! The jobs that add and remove devices (8.2 in `docs/spec/04-devices/07-hotplug.md`). They have
//! their own limits, so that no number of them can prevent a save or hide one.
//!
//! Unlike a save, more than one can run at a time, but only one for each port. [`Jobs`] has the lock
//! and the numbers for both kinds.
//!
//! [`Jobs`]: super::Jobs

use std::cmp::Reverse;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use super::jobs::{JobError, Shown, unix_ms};
use super::records::KEPT;
use super::request::Retry;
use crate::device_names::DeviceId;
use crate::json::ObjectWriter;

/// How many there can be in the list, with those that have ended.
pub(super) const MAX_LISTED: usize = 8;

/// How many are kept with those that are not in the list any more. Only jobs with a `request_id`
/// are, so that whoever repeats the request gets the result of the first one. The records of the
/// requests have the same limit.
pub(super) const MAX_KEPT: usize = 64;

/// What a job does with its device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Change {
    Add,
    Remove,
}

impl Change {
    /// The kind of the job in the API.
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Add => "add_device",
            Self::Remove => "remove_device",
        }
    }
}

/// How far a job is. Its last phase stays after its end, and tells what can have happened to the
/// device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Phase {
    /// The file is examined. The VM does not know the device yet.
    Checking,
    /// The operating system of the guest does not use the port yet.
    WaitingForOs,
    /// The guest has been told, and has to do something.
    WaitingForGuest,
    /// The guest does not decide any more, but I/O of the device has not ended.
    WaitingForIo,
    /// The VM is paused, and nothing changes until it continues.
    WaitingForResume,
    /// The device is gone for the guest, and the process gives up what is left of it.
    Destroying,
}

impl Phase {
    fn name(self) -> &'static str {
        match self {
            Self::Checking => "checking",
            Self::WaitingForOs => "waiting_for_os",
            Self::WaitingForGuest => "waiting_for_guest",
            Self::WaitingForIo => "waiting_for_io",
            Self::WaitingForResume => "waiting_for_resume",
            Self::Destroying => "destroying",
        }
    }

    /// Whether the job can still be stopped. Later, there is nothing to go back to.
    fn is_cancelable(self) -> bool {
        self != Self::Destroying
    }
}

/// What the last `fdatasync` of a removed device has done.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Flush {
    Flushed,
    Failed,
    /// It is no disk, or the guest could not write to it.
    NotNeeded,
}

impl Flush {
    fn name(self) -> &'static str {
        match self {
            Self::Flushed => "flushed",
            Self::Failed => "failed",
            Self::NotNeeded => "not_needed",
        }
    }
}

/// Which data of a removed device are missing on its disk (4.4). `None` is what is not known.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Written {
    pub(super) flush: Option<Flush>,
    /// Writes that have failed.
    pub(super) lost: Option<u64>,
    /// Writes whose last attempt has no result.
    pub(super) unknown: Option<u64>,
}

/// How a job has ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Ended {
    Succeeded,
    Failed(JobError),
    /// Nobody waits for the device any more. The device can still come or go.
    Canceled(JobError),
}

impl Ended {
    pub(super) fn state(&self) -> &'static str {
        match self {
            Self::Succeeded => "succeeded",
            Self::Failed(_) => "failed",
            Self::Canceled(_) => "canceled",
        }
    }

    pub(super) fn error(&self) -> Option<&JobError> {
        match self {
            Self::Succeeded => None,
            Self::Failed(error) | Self::Canceled(error) => Some(error),
        }
    }

    fn error_mut(&mut self) -> Option<&mut JobError> {
        match self {
            Self::Succeeded => None,
            Self::Failed(error) | Self::Canceled(error) => Some(error),
        }
    }

    fn of_canceled() -> Self {
        let text = "the job was canceled; the status of the VM tells what has become of the device";
        Self::Canceled(JobError::new("Canceled", Retry::Now, text))
    }

    /// This does not tell that the process has given up the files.
    fn of_ending() -> Self {
        let text = "the VM ends, so the job was given up; this process can still use the files of the \
                    device until it has ended";
        Self::Canceled(JobError::new("Ending", Retry::Never, text))
    }
}

/// A job, as the API shows it.
#[derive(Debug, Clone)]
pub(super) struct DeviceJob {
    pub(super) number: u64,
    /// Empty if the request had none.
    request_id: String,
    change: Change,
    device: DeviceId,
    port: u8,
    phase: Phase,
    written: Written,
    /// Somebody wants it to end.
    cancel: Arc<AtomicBool>,
    /// Unix time in milliseconds.
    started: u64,
    /// The same for the end, and when that was for the limits.
    ended: Option<(Ended, u64, Instant)>,
    /// Newer ones have taken its place in the list.
    is_listed: bool,
}

impl DeviceJob {
    /// For its events.
    pub(super) fn device(&self) -> &DeviceId {
        &self.device
    }

    fn is_cancelable(&self) -> bool {
        self.ended.is_none() && self.phase.is_cancelable()
    }

    pub(super) fn is_over(&self) -> bool {
        self.ended.is_some()
    }

    pub(super) fn is_listed(&self) -> bool {
        self.is_listed
    }

    /// Asks the job to end, if that is still possible.
    pub(super) fn cancel(&self) {
        if self.is_cancelable() {
            self.cancel.store(true, Ordering::Relaxed);
        }
    }

    /// What all kinds of jobs have.
    pub(super) fn shown(&self) -> Shown<'_> {
        let ended = self.ended.as_ref();
        Shown {
            number: self.number,
            kind: self.change.name(),
            request_id: &self.request_id,
            state: ended.map_or("running", |(ended, ..)| ended.state()),
            is_cancelable: self.is_cancelable(),
            done: 0,
            total: 0,
            started: self.started,
            ended: ended.map(|(_, time, _)| *time),
            error: ended.and_then(|(ended, ..)| ended.error()),
        }
    }

    /// Writes the type `DeviceChange` of the definition.
    pub(super) fn write_change(&self, to: &mut ObjectWriter<'_>) {
        to.member("device").string(&self.device.id);
        to.member("number").integer(self.device.number);
        to.member("port").integer(self.port);
        to.member("phase").string(self.phase.name());
        let Written {
            flush,
            lost,
            unknown,
        } = self.written;
        if let Some(flush) = flush {
            to.member("flush").string(flush.name());
        }
        if let Some(lost) = lost {
            to.member("writes_lost").integer(lost);
        }
        if let Some(unknown) = unknown {
            to.member("writes_unknown").integer(unknown);
        }
    }

    #[cfg(test)]
    pub(super) fn memory(&self) -> usize {
        let error = self.ended.as_ref().and_then(|(ended, ..)| ended.error());
        size_of::<Self>()
            + size_of::<AtomicBool>()
            + 2 * size_of::<usize>()
            + self.request_id.capacity()
            + self.device.id.capacity()
            + error.map_or(0, JobError::memory)
    }
}

/// The thread that changes the device has this.
#[derive(Debug)]
pub(super) struct RunningChange {
    pub(super) number: u64,
    /// Somebody has canceled the job, or the VM ends. The job can have its result already then.
    /// Whoever is in [`Phase::Destroying`] still has to give up everything.
    pub(super) cancel: Arc<AtomicBool>,
}

/// What a new job is about.
#[derive(Debug, Clone)]
pub(super) struct NewChange<'a> {
    /// `None` if the client does not repeat the request.
    pub(super) request_id: Option<&'a str>,
    pub(super) change: Change,
    pub(super) device: DeviceId,
    pub(super) port: u8,
}

/// Why there cannot be a new job.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum NoChange {
    /// Too many run.
    Full,
    /// Too many results have to be kept. There is room for the next one after this time.
    FullOfResults(Duration),
    /// This job already changes the device in the port.
    PortInUse(u64, Change),
    /// It is decided how the process ends.
    Over,
}

/// All that are kept. The oldest one is the first.
#[derive(Debug, Default)]
pub(super) struct DeviceJobs(Vec<DeviceJob>);

impl DeviceJobs {
    pub(super) fn all(&self) -> &[DeviceJob] {
        &self.0
    }

    pub(super) fn get(&self, number: u64) -> Option<&DeviceJob> {
        self.0.iter().find(|job| job.number == number)
    }

    fn running(&mut self, number: u64) -> Option<&mut DeviceJob> {
        let mut jobs = self.0.iter_mut();
        jobs.find(|job| job.number == number && !job.is_over())
    }

    pub(super) fn forget(&mut self, now: Instant) {
        self.0.retain(|job| {
            let ended = job.ended.as_ref();
            ended.is_none_or(|(.., end)| now.saturating_duration_since(*end) < KEPT)
        });
    }

    /// How long until the next result with a `request_id` is not kept any more. Zero if there is
    /// room for another one.
    pub(super) fn time_until_room(&self, now: Instant) -> Duration {
        let with_id = || self.0.iter().filter(|job| !job.request_id.is_empty());
        if with_id().count() < MAX_KEPT {
            return Duration::ZERO;
        }
        let ends = with_id().filter_map(|job| job.ended.as_ref().map(|(.., end)| *end));
        // Not all of them can run, so there is always one.
        ends.min().map_or(KEPT, |end| {
            KEPT.saturating_sub(now.saturating_duration_since(end))
        })
    }

    /// Adds a job with this number. The old ones have to be forgotten before.
    pub(super) fn begin(
        &mut self,
        number: u64,
        new: NewChange<'_>,
        now: Instant,
    ) -> Result<RunningChange, NoChange> {
        let mut running = self.0.iter().filter(|job| !job.is_over());
        if let Some(job) = running.clone().find(|job| job.port == new.port) {
            return Err(NoChange::PortInUse(job.number, job.change));
        }
        if running.by_ref().count() >= MAX_LISTED {
            return Err(NoChange::Full);
        }
        let time = self.time_until_room(now);
        if new.request_id.is_some() && !time.is_zero() {
            return Err(NoChange::FullOfResults(time));
        }
        while self.0.iter().filter(|job| job.is_listed).count() >= MAX_LISTED {
            self.leave_out_oldest();
        }
        let cancel = Arc::<AtomicBool>::default();
        self.0.push(DeviceJob {
            number,
            request_id: new.request_id.unwrap_or_default().into(),
            change: new.change,
            device: new.device,
            port: new.port,
            phase: Phase::Checking,
            written: Written::default(),
            cancel: Arc::clone(&cancel),
            started: unix_ms(),
            ended: None,
            is_listed: true,
        });
        Ok(RunningChange { number, cancel })
    }

    /// Takes the job from the list that has ended first. At least one has. Its small result stays if
    /// somebody can repeat the request.
    fn leave_out_oldest(&mut self) {
        let listed = self.0.iter().enumerate().filter(|(_, job)| job.is_listed);
        let oldest = listed.max_by_key(|(_, job)| {
            let end = job.ended.as_ref().map(|(.., end)| *end);
            (end.is_some(), Reverse((end, job.number)))
        });
        let Some((index, _)) = oldest else {
            return;
        };
        let job = &mut self.0[index];
        if job.request_id.is_empty() {
            self.0.remove(index);
            return;
        }
        job.is_listed = false;
        if let Some(error) = job.ended.as_mut().and_then(|(ended, ..)| ended.error_mut()) {
            error.message = "the details of this error are not kept any more".into();
        }
    }

    /// The job goes on with this phase. Returns false if it has to end instead, because somebody has
    /// canceled it before. It is also false, and changes nothing, if the device is gone already and
    /// the phase is an earlier one: the job could be canceled again then.
    pub(super) fn advance(&mut self, number: u64, phase: Phase) -> bool {
        let Some(job) = self.running(number) else {
            return false;
        };
        if job.cancel.load(Ordering::Relaxed) {
            return false;
        }
        if !job.phase.is_cancelable() && phase.is_cancelable() {
            return false;
        }
        job.phase = phase;
        true
    }

    /// What is known about the data by now.
    pub(super) fn set_written(&mut self, number: u64, written: Written) {
        if let Some(job) = self.running(number) {
            job.written = written;
        }
    }

    /// Ends a job. Returns it, unless that was decided before.
    pub(super) fn finish(
        &mut self,
        number: u64,
        mut ended: Ended,
        now: Instant,
    ) -> Option<&DeviceJob> {
        let job = self.running(number)?;
        if let Some(error) = ended.error_mut() {
            error.shorten();
            // There is no limit for them, and `code` tells enough.
            error.blockers = Vec::new();
        }
        job.ended = Some((ended, unix_ms(), now));
        Some(job)
    }

    /// Ends all jobs that run, because the VM ends, and returns their numbers.
    pub(super) fn end(&mut self, now: Instant) -> Vec<u64> {
        let running = self.0.iter_mut().filter(|job| !job.is_over());
        let end = |job: &mut DeviceJob| {
            let ended = match job.cancel.load(Ordering::Relaxed) {
                true => Ended::of_canceled(),
                false => Ended::of_ending(),
            };
            job.ended = Some((ended, unix_ms(), now));
            // Its thread does not have to wait for the guest any more.
            job.cancel.store(true, Ordering::Relaxed);
            job.number
        };
        running.map(end).collect()
    }
}

/// How a job ends that somebody has canceled.
pub(super) fn canceled() -> Ended {
    Ended::of_canceled()
}
