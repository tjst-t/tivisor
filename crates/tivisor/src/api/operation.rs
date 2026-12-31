//! Which operations the state of the VM allows, and why one of them has failed (6.2 and 6.4 in
//! `docs/spec/02-management-api/02-vmm-socket.md`). This only knows values.

use std::time::Duration;

use super::device_jobs::Change;
use super::request::Question;
use super::save::{self, Rejection};
use super::status::Summary;
use crate::blockers::Blocker;
use crate::machine::{LateAnswer, OperationError, PowerButtonError, VmState};

/// What can take long. Only one of these can be in progress.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Operation {
    Pause,
    Resume,
    Save,
}

impl Operation {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Pause => "pause",
            Self::Resume => "resume",
            Self::Save => "save",
        }
    }
}

/// Why the guest cannot react to the power button.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum NotReady {
    /// It has not enabled the event.
    NotEnabled,
    Resetting,
}

/// Why an operation was not done, or not completely.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Failure {
    NotAllowed,
    Busy(Operation),
    /// These prevent a save. Never empty.
    Blocked(Vec<Blocker>),
    Rejected(Rejection),
    JobNotFound,
    /// The VM is not the one any more that a job has saved, or it is not certain.
    ChangedSinceSave,
    Ending,
    TimedOut(LateAnswer),
    /// The VM is not paused any more.
    ResumedLate(Vec<u32>),
    /// The VM had begun to continue, and then it ended or failed.
    ResumeInterrupted,
    /// The VM was restored, and is gone.
    StartFailed,
    GuestNotReady(NotReady),
    RequestInProgress,
    RequestIdReused,
    TooManyRequests,
    /// Too many changes of devices can still be repeated. There is room for another one after this
    /// time. Nothing else is refused because of them.
    TooManyChanges(Duration),
    /// Too many changes of devices are not finished.
    #[cfg_attr(not(test), expect(dead_code, reason = "#385 begins these jobs"))]
    TooManyRunningChanges,
    /// This job already changes the device in the port.
    #[cfg_attr(not(test), expect(dead_code, reason = "#385 begins these jobs"))]
    PortInUse(u64, Change),
    /// This process has a defect.
    Internal,
}

impl Failure {
    /// Whether the VM is as before, so that the same request can be done later.
    pub(super) fn has_no_effect(&self) -> bool {
        !matches!(
            self,
            Self::ResumedLate(_) | Self::ResumeInterrupted | Self::StartFailed | Self::Internal
        )
    }
}

/// Why the state does not allow this now. `running` is the operation that is in progress, and
/// `blockers` is what the VM tells about a save.
///
/// More than one column of the table can be true. The order here is the one that the table has.
pub(super) fn refusal(
    question: Question,
    now: &Summary,
    running: Option<Operation>,
    blockers: &[Blocker],
) -> Option<Failure> {
    use Failure::{Busy, Ending, GuestNotReady, NotAllowed};
    if !question.depends_on_state() {
        return None;
    }
    if question.changes_devices() {
        // The jobs wait until the VM continues, so a pause or a save prevents nothing.
        return match (now.state, now.activity) {
            ("ended", _) => Some(NotAllowed),
            (_, Some("ending" | "shutting_down")) => Some(Ending),
            ("creating" | "prepared" | "failed", _) => Some(NotAllowed),
            _ => None,
        };
    }
    let is_pause_or_resume = matches!(question, Question::Pause { .. } | Question::Resume { .. });
    let is_power_button = question == Question::PressPowerButton;
    match (now.state, now.activity) {
        ("ended", _) => Some(NotAllowed),
        (_, Some("ending" | "shutting_down")) => Some(Ending),
        (_, Some("resetting")) if is_power_button => Some(GuestNotReady(NotReady::Resetting)),
        ("creating", _) => Some(NotAllowed),
        (_, activity) if matches!(question, Question::Save { .. }) => {
            let is_busy =
                running.is_some() || matches!(activity, Some("pausing" | "resuming" | "saving"));
            let reasons = save::reasons(blockers, is_busy);
            (!reasons.is_empty()).then_some(Failure::Blocked(reasons))
        }
        ("failed", _) => (question != Question::Reset).then_some(NotAllowed),
        (state, activity) => {
            let running = running.or(match activity {
                Some("pausing") => Some(Operation::Pause),
                Some("resuming") => Some(Operation::Resume),
                Some("saving") => Some(Operation::Save),
                _ => None,
            });
            match running {
                Some(running) if is_pause_or_resume => Some(Busy(running)),
                Some(Operation::Save) if is_power_button => Some(Busy(Operation::Save)),
                _ => {
                    let is_possible = match question {
                        // A disk is another reason, which can end before the operator is ready.
                        Question::Pause { .. } => {
                            state == "running" || state == "paused" && !now.pause_reasons.operator
                        }
                        Question::Resume { reasons, .. } => {
                            state == "prepared" || reasons.overlaps(now.pause_reasons)
                        }
                        _ => state != "prepared",
                    };
                    (!is_possible).then_some(NotAllowed)
                }
            }
        }
    }
}

/// Whether something of the VM has continued, although not everything may have worked.
pub(super) fn has_resumed(result: &Result<(), OperationError>) -> bool {
    matches!(
        result,
        Ok(()) | Err(OperationError::ResumedLate(_) | OperationError::ResumeInterrupted)
    )
}

/// What to tell if the state allowed the operation, but the VM did not do it. `now` is the state
/// after that.
pub(super) fn failure(
    question: Question,
    error: OperationError,
    before: &Summary,
    now: &Summary,
    has_error: bool,
) -> Failure {
    match error {
        OperationError::TimedOut(answer) => Failure::TimedOut(answer),
        OperationError::ResumedLate(vcpus) => Failure::ResumedLate(vcpus),
        OperationError::ResumeInterrupted => Failure::ResumeInterrupted,
        // This is never the thread of the VM.
        OperationError::WrongThread => Failure::Internal,
        // It can have ended before the operation could begin.
        OperationError::Ended | OperationError::NotAllowed(VmState::Ended)
            if before.state == "prepared" && has_error =>
        {
            Failure::StartFailed
        }
        // It was not decided before, or the state would have been refused. The VM can have ended
        // already, even before the operation could begin.
        _ if is_last(now) => Failure::Ending,
        OperationError::Busy => {
            refusal(question, now, None, &[]).unwrap_or(Failure::Busy(Operation::Save))
        }
        OperationError::Ended | OperationError::NotAllowed(_) => {
            refusal(question, now, None, &[]).unwrap_or(Failure::NotAllowed)
        }
        OperationError::Canceled => Failure::Ending,
    }
}

/// The same for the power button.
pub(super) fn button_failure(error: PowerButtonError, now: &Summary) -> Failure {
    match error {
        PowerButtonError::NotEnabled => Failure::GuestNotReady(NotReady::NotEnabled),
        PowerButtonError::Saving => Failure::Busy(Operation::Save),
        _ if is_last(now) => Failure::Ending,
        // Another VM can follow. If not, the next attempt tells it.
        PowerButtonError::Starting | PowerButtonError::Ending => {
            refusal(Question::PressPowerButton, now, None, &[])
                .unwrap_or(Failure::GuestNotReady(NotReady::Resetting))
        }
        PowerButtonError::NotRunning => {
            refusal(Question::PressPowerButton, now, None, &[]).unwrap_or(Failure::NotAllowed)
        }
    }
}

/// Whether no other VM follows, whatever the operator does.
pub(super) fn is_last(now: &Summary) -> bool {
    now.state == "ended" || matches!(now.activity, Some("ending" | "shutting_down"))
}
