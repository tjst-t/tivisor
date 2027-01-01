//! How the process ends (10.1 in `docs/spec/02-management-api/02-vmm-socket.md`).
//!
//! The main thread, the thread for signals and the management API can all find out that the process
//! has to end, in any order. There are two decisions, and each is only made once:
//!
//! - The [`Outcome`]: the exit code, and the reason. The first one counts, except that a panic of
//!   the main thread always does.
//! - Who does the rest, in [`finish`]: that lets the last replies out, removes the socket, and waits
//!   for the messages. Only the main thread and the one for signals may do that, because the one of
//!   the API must not be able to remove files or to end the process. The API therefore asks the
//!   thread for signals.
//!
//! These are not the same, because the main thread waits for the output of the guest and for
//! backtraces in between. That can take long, and a signal ends it.

use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::thread::JoinHandleExt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::process;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use tivisor::api::{Console, EndReason, Events, Jobs, Replies, SocketFile};
use tivisor::device_names::DeviceNames;
use tivisor::isolation::IsolationStatus;
use tivisor::machine::{ChangedSinceSave, End, FailedWrites, MachineHandle, NotReopened, VmState};
use tivisor::pci::PciSlot;
use tivisor::save::SavedMoment;
use tivisor::saved::SavedId;
use tivisor::seccomp::{self, Allowed};
use tivisor_common::generation::Generation;

use super::ownership::{self, IfNotRun, LastState, Left, NotBegun, Others, Ownership, Ready};
use super::saved::{DO_NOT_REPEAT, NOTHING_CHANGED, without_beginning};
use super::variables::Service;
use super::{
    EXIT_DATA_LOST, EXIT_FAILED, EXIT_NOT_STARTED, SHUTDOWN_TIMEOUT, limit, without_advice,
};
use crate::output::Output;
use crate::signals::{self, EndSignals};

/// Added to the number of the signal that ended the VM, as shells do.
const EXIT_SIGNAL: u8 = 128;

/// How long the process waits for the receiver of the messages if the user does not want to wait.
const SIGNAL_TIMEOUT: Duration = Duration::from_secs(1);
/// How long the process waits for the clients of the API. At the same time, it waits for the receiver
/// of the messages, so this is not longer than those times.
const REPLY_TIMEOUT: Duration = Duration::from_secs(1);
/// How long the process waits for the end of a save that is canceled.
const SAVE_TIMEOUT: Duration = Duration::from_secs(1);
/// How long another process with the UEFI variables can take after a reset until it has opened the store.
const OPENING_TIMEOUT: Duration = Duration::from_secs(10);
/// How often the power button is tried again, and how late the end of that time can be noticed.
const POWER_OFF_INTERVAL: Duration = Duration::from_millis(100);
/// The same signal within this time is not a second one. `timeout`, for example, sends each
/// signal to its child and then to the whole process group.
const REPEAT_INTERVAL: Duration = Duration::from_secs(1);

/// How the process ends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Outcome {
    code: u8,
    reason: EndReason,
    /// More about the reason, for the event.
    message: Option<String>,
    /// Whether the message is an error that the VM does not know.
    is_unknown_to_vm: bool,
}

impl Outcome {
    fn new(code: u8, reason: EndReason, message: Option<String>) -> Self {
        Self {
            code,
            reason,
            message,
            is_unknown_to_vm: false,
        }
    }

    fn by_signal(signal: libc::c_int) -> Self {
        let message = ended_by(signal);
        Self::new(signal_code(signal), EndReason::Signal, Some(message))
    }

    /// `loss` is the reason why data can be missing.
    fn terminated(loss: Option<String>) -> Self {
        let code = if loss.is_some() { EXIT_DATA_LOST } else { 0 };
        Self::new(code, EndReason::Terminated, loss)
    }

    pub(super) fn not_created(error: &str) -> Self {
        Self {
            is_unknown_to_vm: true,
            ..Self::new(EXIT_NOT_STARTED, EndReason::Error, Some(error.into()))
        }
    }

    /// The main thread has panicked.
    fn panicked() -> Self {
        Self {
            is_unknown_to_vm: true,
            ..Self::new(EXIT_FAILED, EndReason::Error, Some(PANICKED.into()))
        }
    }
}

const PANICKED: &str = "the main thread panicked";
const ENDED_BY_API: &str = "the VM was ended through the API";

/// Who has ended the VM without asking the guest, or after the guest has not reacted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Cause {
    Signal(libc::c_int),
    Terminate,
}

/// The message for a VM that has not started. A restored one has not continued then, which the user
/// has to know.
pub(super) fn not_started(is_restored: bool, error: &str) -> String {
    if is_restored {
        format!("error: cannot restore the VM: {error}\n{NOTHING_CHANGED}")
    } else {
        format!("error: cannot start the VM: {error}")
    }
}

fn ended_by(signal: libc::c_int) -> String {
    format!("{} ended the VM", signals::name(signal))
}

/// Smaller than 128, so there is an exit code for each.
fn signal_code(signal: libc::c_int) -> u8 {
    EXIT_SIGNAL + signal as u8
}

/// What all threads that can end the process share.
///
/// Nobody waits for anything while they have the lock of this, except for the locks of the VM. The
/// API needs it for its replies.
pub(super) struct Interruption {
    pub(super) machine: Option<MachineHandle>,
    /// The VM comes from saved data.
    pub(super) is_restored: bool,
    /// The ID of these data, as soon as it is known.
    pub(super) given: Option<SavedId>,
    /// The size of its RAM in bytes. It is 0 as long as only the saved data know it.
    pub(super) ram: u64,
    /// What applies to the process now.
    pub(super) isolation: IsolationStatus,
    /// Those of the VM, and how the process ends. Their lock can be taken with the one of this.
    pub(super) events: Events,
    /// Those of the API. Their lock can be taken with the one of this too.
    pub(super) jobs: Jobs,
    /// The names of the devices, for both of these.
    pub(super) names: DeviceNames,
    /// The guest can write to a disk, so it gets time to do that before the end.
    pub(super) asks_guest: bool,
    /// How long it gets (`--shutdown-timeout`).
    pub(super) shutdown_timeout: Duration,
    /// What the first signal has asked the guest for.
    pub(super) request: Option<PowerOffRequest>,
    pub(super) cause: Option<Cause>,
    /// The messages already tell the reason.
    outcome: Option<Outcome>,
    /// The last event, which waits for the ownership record.
    end_event: Option<EndEvent>,
    /// What [`Self::failed_writes`] has found. The messages and the last event have to tell the same.
    failed_writes: Option<[Option<String>; 4]>,
    /// One thread does what [`finish`] does.
    is_finishing: bool,
    /// The API wants the thread for signals to do that.
    is_finish_wanted: bool,
    /// The main thread has panicked, which is more important than everything else. It can hold
    /// the lock at that moment, so this does not need it.
    pub(super) panicked: Arc<AtomicBool>,
    /// Those of the API, if there is one.
    pub(super) replies: Option<Replies>,
    /// The clients of the API that use the serial port, if there is an API. Its locks can be taken
    /// with the one of this.
    pub(super) console: Option<Console>,
    /// The record of the VM. The thread for signals keeps this until the process ends. Its lock can be
    /// taken with the one of this.
    pub(super) ownership: Ownership,
    /// For an end before there is a VM.
    pub(super) if_not_run: Option<IfNotRun>,
    /// The connection to `tivisor-variables keep`, which has to stay open until the process ends
    /// ([`super::variables::Arguments::connect_renewal`]).
    pub(super) keep: Option<OwnedFd>,
    /// The thread for signals, which never ends before the process.
    signals: Option<JoinHandle<()>>,
}

impl Default for Interruption {
    fn default() -> Self {
        let events = Events::default();
        Self {
            names: DeviceNames::default(),
            machine: None,
            is_restored: false,
            given: None,
            ram: 0,
            isolation: IsolationStatus::default(),
            jobs: Jobs::new(events.clone()),
            events,
            asks_guest: false,
            shutdown_timeout: SHUTDOWN_TIMEOUT,
            request: None,
            cause: None,
            outcome: None,
            end_event: None,
            failed_writes: None,
            is_finishing: false,
            is_finish_wanted: false,
            panicked: Arc::default(),
            replies: None,
            console: None,
            ownership: Ownership::default(),
            if_not_run: None,
            keep: None,
            signals: None,
        }
    }
}

/// What [`Events::add_end`] needs.
struct EndEvent {
    boot: u64,
    reason: EndReason,
    message: Option<String>,
}

/// The guest was asked to turn its power off.
pub(super) struct PowerOffRequest {
    /// The reason, and when it came.
    signal: libc::c_int,
    since: Instant,
    /// How long the guest may take from then on.
    timeout: Duration,
    /// Which VM knows about it, as its number of resets. After a reset, the guest has to be
    /// asked again.
    asked: Option<u64>,
    /// Nobody waits for the guest any more.
    is_over: bool,
}

impl PowerOffRequest {
    fn new(signal: libc::c_int, now: Instant, timeout: Duration) -> Self {
        Self {
            signal,
            since: now,
            timeout,
            asked: None,
            is_over: false,
        }
    }

    /// Whether this signal is only another one for the same request.
    fn is_repeated(&self, signal: libc::c_int, now: Instant) -> bool {
        signal == self.signal && now.saturating_duration_since(self.since) < REPEAT_INTERVAL
    }

    /// Asks the guest if necessary. `ask` returns which VM knows about it, if there is one.
    /// Returns true instead if the guest had enough time. A reset does not give it more.
    fn is_late(&mut self, now: Instant, resets: u64, ask: impl FnOnce() -> Option<u64>) -> bool {
        if now.saturating_duration_since(self.since) >= self.timeout {
            return true;
        }
        if self.asked != Some(resets) {
            self.asked = ask();
        }
        false
    }
}

impl Interruption {
    fn has_panicked(&self) -> bool {
        self.panicked.load(Ordering::SeqCst)
    }

    /// Decides how the process ends, unless that is already decided. Whoever calls this has told the
    /// user the reason if [`Self::is_over`] was false.
    ///
    /// This also adds the last event, but not before the ownership record says how the VM has ended:
    /// whoever gets the event may start the VM again. [`Self::tell_end`] does it then. If the main
    /// thread panics after that, the event is not corrected, because nothing may follow the last
    /// one, and some clients have it already.
    pub(super) fn decide(&mut self, outcome: Outcome) {
        if self.is_over() && !self.has_panicked() {
            return;
        }
        let boot = self.boot();
        // The first event counts.
        if self.end_event.is_none() {
            let message = self.message_with_losses(outcome.message.as_deref());
            self.end_event = Some(EndEvent {
                boot,
                reason: outcome.reason,
                message,
            });
        }
        self.outcome = Some(outcome);
        // After the status tells it. Nothing follows the last event.
        self.jobs.end(boot);
        if !self.ownership.is_in_use() {
            self.tell_end();
        }
        if let Some(console) = &self.console {
            console.end();
        }
    }

    /// The users of the API do not see the warnings, so the last event tells them too. They come
    /// first, because the end of a long message is cut off.
    fn message_with_losses(&mut self, message: Option<&str>) -> Option<String> {
        let losses = self.failed_writes().into_iter().flatten();
        // After `Terminate`, some of them are the reason for the exit code.
        let others = losses.filter(|loss| message.is_none_or(|text| !text.contains(loss)));
        let others = others.map(|loss| format!("data can be lost: {loss}"));
        let all = others.chain(message.map(String::from));
        all.reduce(|a, b| format!("{a}; {b}"))
    }

    /// Adds the last event if it is decided how the process ends. It is only added once.
    fn tell_end(&self) {
        if let Some(end) = &self.end_event {
            let message = end.message.clone();
            self.events.add_end(end.boot, end.reason, message);
            #[cfg(test)]
            super::defects::after_last_event();
        }
    }

    /// The same as [`Self::decide`] after the main thread has panicked. The user knows about the
    /// panic already, but not what it means for the saved data and the disks.
    pub(super) fn decide_panicked(&mut self, messages: &Output) {
        if self.is_restored {
            messages.message(DO_NOT_REPEAT);
        }
        // Whoever has ended the process before has told it already.
        if !self.is_over() {
            if self.machine.is_none() {
                self.tell_if_not_run(messages);
            }
            self.warn_about_failed_writes(messages);
        }
        self.decide(Outcome::panicked());
    }

    /// How the process ends after [`Self::terminate`], and what to tell the user.
    ///
    /// The result of a save is part of that, so it has to be decided before. [`wait_for_save`] has
    /// given it some time.
    fn terminated(&mut self) -> (Outcome, String) {
        self.jobs.end(self.boot());
        let [waiting, others @ ..] = self.failed_writes();
        // The error of a save can be long, and the event cuts off the end.
        let loss = [waiting, self.jobs.loss(self.boot())];
        let loss = loss
            .into_iter()
            .flatten()
            .reduce(|a, b| format!("{a}; {b}"));
        let mut text = match &loss {
            Some(loss) => format!("{ENDED_BY_API}\nwarning: data can be lost: {loss}"),
            None => ENDED_BY_API.into(),
        };
        // The guest has continued without the writes, perhaps for a long time, or they may have been
        // successful, as with all others that are in flight. So this does not change the exit code.
        for loss in others.into_iter().flatten() {
            text += &format!("\nwarning: data can be lost: {loss}");
        }
        (Outcome::terminated(loss), text)
    }

    /// Why the end can lose writes, if it does
    /// ([`WriteErrors::Pause`](tivisor::virtio::WriteErrors::Pause)): first those that the guest still
    /// waits for, then those that the disk was trying again, then those that the guest has lost with
    /// a reset of the disk, after they had failed, and then those of removed disks.
    ///
    /// If saved data have the last state of the VM, those that the disk was trying again are in it, so
    /// the restored VM tries them. The others are not: a VM cannot be saved while the guest waits, and
    /// nobody has the requests from before a reset or a removal.
    ///
    /// Only for whoever decides how the process ends: the first call counts, because the disks can
    /// still work at that moment.
    fn failed_writes(&mut self) -> [Option<String>; 4] {
        if self.failed_writes.is_none() {
            let machine = self.machine.as_ref();
            let mut losses = machine.map_or([None, None, None, None], find_failed_writes);
            if losses[1].is_some() && machine.is_some_and(|m| self.last_state(m).is_some()) {
                losses[1] = None;
            }
            self.failed_writes = Some(losses);
        }
        self.failed_writes.clone().unwrap()
    }

    /// Only `Terminate` changes the exit code because of this, but the user always has to know it. A
    /// guest can turn its power off without waiting for its writes.
    fn warn_about_failed_writes(&mut self, messages: &Output) {
        for loss in self.failed_writes().into_iter().flatten() {
            messages.message(&format!("warning: data can be lost: {loss}"));
        }
    }

    /// The number of the VM, as the events have it.
    fn boot(&self) -> u64 {
        let machine = self.machine.as_ref();
        machine.map_or(0, |machine| machine.reset_statistics().count)
    }

    /// The ID of the saved data that have the last state of the VM, if there are any. The VM has ended,
    /// so it never continues after this. A save that still runs is canceled first, because its data
    /// could become the last state too late.
    pub(super) fn last_state(&self, machine: &MachineHandle) -> Option<SavedId> {
        self.jobs.end(self.boot());
        let (moment, id) = self.jobs.last_success()?;
        machine.is_unchanged_since(moment).then_some(id)
    }

    /// The saved data to which the disks of the VM still fit after its end, and others that the record
    /// can still have. A VM that has never continued can be saved too.
    pub(super) fn data_for_disks(&self) -> (Option<LastState>, Option<Others>) {
        let Some(machine) = &self.machine else {
            return (None, None);
        };
        let how = self.how_without_error(machine);
        how.data_for_disks(self.is_restored, self.if_not_run)
    }

    /// How the VM has ended, if there was no error. The main thread and the one for signals both use
    /// this, so that they tell the same.
    pub(super) fn how_without_error(&self, machine: &MachineHandle) -> ownership::End {
        let last_state = self.last_state(machine);
        // A later save is the better one: the record gets it, so it can be restored as usual.
        if let (None, Some(id)) = (last_state, self.only_variables_have_begun(machine)) {
            return ownership::End::NothingRan(id);
        }
        ownership::End::of(machine.has_continued(), last_state)
    }

    /// The same after an error.
    pub(super) fn how_with_error(&self, machine: &MachineHandle) -> ownership::End {
        if self.has_done_nothing(machine) {
            return match self.last_state(machine) {
                Some(id) => ownership::End::FailedAfterSave(id),
                None => ownership::End::NotRun,
            };
        }
        let only_begun = self.only_variables_have_begun(machine);
        if !machine.variables_have_failed() {
            return match only_begun {
                Some(id) => ownership::End::FailedBeforeRun(id),
                None => ownership::End::Failed(None),
            };
        }
        // The reason is outside the VM, so its last state is as good as before. The save has succeeded,
        // and nothing has happened since. Nobody knows what the other process still does, so the record
        // stays in use.
        let saved = self.last_state(machine).map(LastState::Saved);
        ownership::End::Failed(saved.or(only_begun.map(LastState::NothingRan)))
    }

    /// The record could not get the UEFI variables of the next VM.
    pub(super) fn not_renewed(&mut self, error: &str, is_by_others: bool, messages: &Output) {
        messages.message(&format!(
            "error: cannot use the UEFI variables after the reset: {error}"
        ));
        if is_by_others {
            // They can have run the VM, so nobody knows any more whether the disks fit to the saved data.
            // That matters for a restored VM whose variables have failed before anything of it has run.
            self.given = None;
        }
    }

    /// The ID of the saved data of this VM if it was restored, but nothing of it has continued except
    /// that the other process was asked to use its UEFI variables. The disks are still as they were, and
    /// the record accepts these data again if [`Started::accepts_again`](
    /// tivisor::ownership::Started::accepts_again).
    fn only_variables_have_begun(&self, machine: &MachineHandle) -> Option<SavedId> {
        self.given.filter(|_| machine.has_only_begun_variables())
    }

    /// After an error: whether it is certain that the VM has done nothing at all. If a guest or a
    /// device may have done something, the user must not repeat a restore, and the ownership record
    /// must not say the same as before.
    ///
    /// The process that keeps the UEFI variables may change them from the moment when it is asked to
    /// begin, whether the guest then runs or not. Until then, nothing of a VM that waits is lost if
    /// that process fails.
    pub(super) fn has_done_nothing(&self, machine: &MachineHandle) -> bool {
        match (self.is_restored, machine.keeps_variables()) {
            (true, _) => machine.was_not_restored(),
            (false, false) => !machine.has_started(),
            (false, true) => {
                !machine.has_continued()
                    && (!machine.has_started() || machine.variables_have_failed())
            }
        }
    }

    /// Whether it is decided how the process ends. No VM may start then.
    pub(super) fn is_over(&self) -> bool {
        self.outcome.is_some()
    }

    /// Why the process ends, if the VM does not know it.
    pub(super) fn error(&self) -> Option<String> {
        if self.has_panicked() {
            // Before it is decided, the thread can still need long to end the VM.
            return Some(PANICKED.into());
        }
        let outcome = self.outcome.as_ref().filter(|o| o.is_unknown_to_vm)?;
        outcome.message.clone()
    }

    /// What the last event tells about the end.
    #[cfg(test)]
    pub(super) fn end_message(&self) -> Option<&str> {
        self.end_event.as_ref()?.message.as_deref()
    }

    #[cfg(test)]
    pub(super) fn is_finishing(&self) -> bool {
        self.is_finishing
    }

    /// Whether anybody but the guest has asked for the end.
    #[cfg(test)]
    pub(super) fn was_asked(&self) -> bool {
        self.cause.is_some() || self.request.is_some()
    }

    /// Whether somebody does not want to wait for the output for long. This is about a VM that has
    /// ended.
    ///
    /// The guest can turn its power off by itself at the same moment. Nobody knows that when the
    /// request comes. After [`Self::terminate`], only the result counts. But a signal always means
    /// that the user does not want to wait: one that comes a little later, when the result is known,
    /// even ends the process at once ([`Self::signal`]).
    pub(super) fn is_hurried(&self, machine: &MachineHandle) -> bool {
        self.request.is_some()
            || match self.cause {
                Some(Cause::Signal(_)) => true,
                Some(Cause::Terminate) => !machine.has_powered_off(),
                None => false,
            }
    }

    /// The VM, if nobody has asked for its end. The time for the guest after a signal has to end, so
    /// nobody may change the VM any more.
    pub(super) fn machine_in_use(&self) -> Option<&MachineHandle> {
        let is_ending = self.is_over() || self.cause.is_some() || self.request.is_some();
        self.machine.as_ref().filter(|_| !is_ending)
    }

    /// Tells the user that the VM waits, unless it ends already, also because its UEFI variables have
    /// failed. With the lock, so that this never comes after the message about the end.
    pub(super) fn tell_that_it_waits(&self, messages: &Output) {
        let machine = self.machine_in_use();
        if machine.is_some_and(|machine| !machine.variables_have_failed()) {
            messages.message("the VM waits for tivisor resume before its guest runs");
        }
    }

    /// Whether the guest still has time to turn its power off.
    pub(super) fn is_waiting(&self) -> bool {
        self.request.as_ref().is_some_and(|r| !r.is_over)
    }

    /// Ends the VM because of a signal, or asks the guest to do that unless it is paused. If there is
    /// no VM, it ends already, or the guest was asked before, the user does not want to wait any
    /// longer: it is then decided how the process ends, and this returns true if it has to end now.
    pub(super) fn signal(&mut self, signal: libc::c_int, messages: &Output) -> bool {
        let now = Instant::now();
        let request = self.request.as_ref();
        if self.is_finishing || request.is_some_and(|request| request.is_repeated(signal, now)) {
            return false;
        }
        if self.has_panicked() {
            // The message about the panic itself may come too late.
            messages.message(&format!("error: {PANICKED}"));
            self.decide_panicked(messages);
            return true;
        }
        if self.is_over() {
            return true;
        }
        let end_by = |shared: &mut Self, signal| {
            messages.message(&ended_by(signal));
            shared.warn_about_failed_writes(messages);
            // The main thread may not get the time for it.
            if shared.ownership.is_unused() {
                shared.tell_if_not_run(messages);
            }
            shared.decide(Outcome::by_signal(signal));
            true
        };
        let Some(machine) = self.machine.clone() else {
            return end_by(self, signal);
        };
        if let Some(result) = machine.result()
            && result != Ok(End::Requested)
        {
            // Neither has a VM whose reset waits for another process with the UEFI variables.
            let has_failed = machine.state() == VmState::Failed || machine.renews_variables();
            // Or somebody could still reset a VM that has failed.
            machine.end();
            if has_failed && self.cause.is_none() {
                // Nothing of it runs, so the main thread soon tells its error.
                self.cause = Some(Cause::Signal(signal));
                return false;
            }
            // The threads of the VM may still end, which can take long.
            self.report_end(&machine, result, messages);
            return true;
        }
        match (self.cause, &self.request) {
            (Some(Cause::Signal(first)), _) => return end_by(self, first),
            (Some(Cause::Terminate), _) => {
                let (outcome, text) = self.terminated();
                messages.message(&text);
                if self.ownership.is_unused() {
                    self.tell_if_not_run(messages);
                }
                self.decide(outcome);
                return true;
            }
            (None, Some(request)) => {
                let first = request.signal;
                messages.message(&format!(
                    "{} ended the VM, without waiting for the guest",
                    signals::name(first)
                ));
                self.warn_about_failed_writes(messages);
                self.decide(Outcome::by_signal(first));
                return true;
            }
            (None, None) => {}
        }
        // From now on, nobody can pause or resume the VM. A guest that has not run has nothing to
        // lose, and one that is paused cannot react. To let it run could destroy what it was paused
        // for, for example a copy of its disk. Whether it has run is decided together with the end,
        // or a restored VM could still begin to continue between the two.
        let stays_paused = machine.cancel_operations();
        if self.asks_guest && !stays_paused && machine.end_unless_started() {
            messages.message(&format!(
                "{}: waiting up to {} seconds for the guest to turn its power off; a second \
                 signal ends the VM at once, but if it is the same one, only after {} second",
                signals::name(signal),
                self.shutdown_timeout.as_secs(),
                REPEAT_INTERVAL.as_secs()
            ));
            self.request = Some(PowerOffRequest::new(signal, now, self.shutdown_timeout));
            let code = match signal {
                libc::SIGINT => "sigint",
                _ => "sigterm",
            };
            self.events.add_shutting_down(self.boot(), code);
            self.ask_guest(messages);
            return false;
        }
        machine.end();
        self.cause = Some(Cause::Signal(signal));
        false
    }

    /// The process ends, and there has never been a VM, so the user learns what that means. For example, this takes back the warning about
    /// saved data, so that nobody deletes them for nothing.
    ///
    /// Also if there is a VM that has never come to the record. Either the main thread or the one for
    /// signals does this, whoever is first.
    pub(super) fn tell_if_not_run(&mut self, messages: &Output) {
        if let Some(text) = self.if_not_run.take() {
            text.tell(messages);
        }
    }

    /// The main thread could not write that the VM is in use. If the record is as before, whoever decides
    /// how the process ends from now on tells what that means: the error of the main thread has it, and a
    /// signal does. If that is decided already, nobody reports the error, so this tells it.
    ///
    /// If [`warn_about_record`] was faster, the user believes that the record can say that the VM is in use,
    /// and knows which saved data fit to the disks. This then tells what is not so.
    pub(super) fn not_begun(&mut self, failure: &NotBegun, messages: &Output) {
        let was_told = self.ownership.is_told();
        match failure.record {
            Left::AsBefore if was_told => messages.message(ownership::STILL_USABLE),
            Left::AsBefore if self.is_over() => self.tell_if_not_run(messages),
            Left::AsBefore => {}
            Left::Unknown => {
                failure.warn(was_told, messages);
                // The record can also be as before, and then accept the others.
                if let Some(others) = self.if_not_run.take().and_then(IfNotRun::others) {
                    others.warn(messages);
                }
                failure.warn_about_variables(messages);
            }
            Left::ByOthers => {
                self.if_not_run = None;
                if was_told || failure.is_unknown() {
                    failure.warn(was_told, messages);
                } else if self.is_over() {
                    failure.warn_of_change(messages);
                }
            }
        }
    }

    /// Continues with the request to the guest.
    fn ask_guest(&mut self, messages: &Output) {
        let has_ended = self.has_panicked() || self.is_over();
        let (Some(machine), Some(request)) = (&self.machine, &mut self.request) else {
            return;
        };
        if request.is_over {
            return;
        }
        if has_ended {
            request.is_over = true;
            return;
        }
        if machine.result().is_some() {
            // If it has failed, it would otherwise wait for an operator, who cannot do anything after a
            // signal. The error still decides the exit code.
            machine.end();
            self.cause = Some(Cause::Signal(request.signal));
            request.is_over = true;
            return;
        }
        let resets = machine.reset_statistics().count;
        // An error means that this VM does not react yet, or that another one follows.
        let ask = || machine.ask_to_turn_off().ok();
        if request.is_late(Instant::now(), resets, ask) {
            messages.message(&format!(
                "warning: the guest did not turn its power off within {} seconds",
                request.timeout.as_secs()
            ));
            machine.end();
            self.cause = Some(Cause::Signal(request.signal));
            request.is_over = true;
        }
    }

    /// Ends the VM because the API was asked for it. If there is none yet, the process ends now. If
    /// anything ends already, this changes nothing.
    ///
    /// With `unchanged_since`, all of this is only done if the VM has not continued since that save.
    ///
    /// The thread for signals does the rest, also what [`Self::signal`] does after a further signal.
    pub(super) fn terminate(
        &mut self,
        unchanged_since: Option<SavedMoment>,
        messages: &Output,
    ) -> Result<(), ChangedSinceSave> {
        if self.is_over() || self.has_panicked() || self.cause.is_some() {
            // Whoever has asked for the end first, the caller learns whether data are lost by it.
            let machine = self.machine.as_ref();
            let is_unchanged = |moment| machine.is_some_and(|m| m.is_unchanged_since(moment));
            return match unchanged_since.is_none_or(is_unchanged) {
                true => Ok(()),
                false => Err(ChangedSinceSave),
            };
        }
        let Some(machine) = &self.machine else {
            if unchanged_since.is_some() {
                return Err(ChangedSinceSave);
            }
            let (outcome, text) = self.terminated();
            messages.message(&text);
            self.tell_if_not_run(messages);
            self.decide(outcome);
            self.is_finish_wanted = true;
            if let Some(signals) = &self.signals {
                // SAFETY: the thread does not end before the process. This can only fail for
                // signals that do not exist.
                unsafe { libc::pthread_kill(signals.as_pthread_t(), tivisor::api::END_SIGNAL) };
            }
            return Ok(());
        };
        let ends = match unchanged_since {
            Some(moment) => machine.end_if_unchanged_since(moment)?,
            None => machine.end(),
        };
        if !ends {
            // The main thread is about to tell how it has ended.
            return Ok(());
        }
        self.cause = Some(match &mut self.request {
            // The signal was first. Only the time for the guest ends.
            Some(request) => {
                request.is_over = true;
                Cause::Signal(request.signal)
            }
            None => Cause::Terminate,
        });
        Ok(())
    }

    /// Tells the user how the VM has ended, and decides the exit code. Nothing if that was done
    /// before.
    pub(super) fn report_end(
        &mut self,
        machine: &MachineHandle,
        result: Result<End, String>,
        messages: &Output,
    ) {
        if self.is_over() {
            // The thread for signals has decided it while the main thread wrote the record.
            if !self.ownership.is_in_use() {
                self.tell_end();
            }
            return;
        }
        // The text of this end has the warning already, together with the one about a save.
        let has_warned = result == Ok(End::Requested) && self.cause == Some(Cause::Terminate);
        let (outcome, end) = match result {
            Ok(End::PoweredOff) => (Outcome::new(0, EndReason::PoweredOff, None), None),
            // The process ends now, and with it what is left of the VM.
            Err(e) if machine.has_powered_off() => {
                let message =
                    format!("the power of the VM is off, but its end is not complete: {e}");
                let end = format!("warning: {message}");
                let outcome = Outcome::new(0, EndReason::PoweredOff, Some(message));
                (outcome, Some(end))
            }
            Ok(End::Requested) => match self.cause {
                Some(Cause::Terminate) => {
                    let (outcome, text) = self.terminated();
                    (outcome, Some(text))
                }
                // Nothing else asks for this.
                cause => {
                    let signal = match cause {
                        Some(Cause::Signal(signal)) => signal,
                        _ => libc::SIGTERM,
                    };
                    (Outcome::by_signal(signal), Some(ended_by(signal)))
                }
            },
            Err(e) if self.has_done_nothing(machine) => {
                let e = match self.is_restored {
                    true => without_beginning(&e),
                    false => &e,
                };
                let end = not_started(self.is_restored, e);
                let error = Some(without_advice(e).into());
                let outcome = Outcome::new(EXIT_NOT_STARTED, EndReason::Error, error);
                (outcome, Some(end))
            }
            Err(e) => {
                let mut end = format!("error: the VM cannot continue: {e}");
                // Otherwise, the user learns from the record what to do with the saved data.
                if self.is_restored && self.only_variables_have_begun(machine).is_none() {
                    end = format!("{end}\n{DO_NOT_REPEAT}");
                }
                (
                    Outcome::new(EXIT_FAILED, EndReason::Error, Some(e)),
                    Some(end),
                )
            }
        };
        let resets = machine.reset_statistics();
        if resets.count > 0 {
            messages.message(&format!("the VM was restarted {} times", resets.count));
        }
        if let Some(fault) = resets.last_triple_fault {
            messages.message(&format!("the last triple fault: {fault}"));
        }
        if let Some(end) = end {
            messages.message(&end);
        }
        if !has_warned {
            self.warn_about_failed_writes(messages);
        }
        self.decide(outcome);
    }
}

/// See [`Interruption::failed_writes`].
fn find_failed_writes(machine: &MachineHandle) -> [Option<String>; 4] {
    // Together, because a write moves from one to another.
    let writes = machine.failed_writes();
    #[cfg(test)]
    let writes = super::defects::end::failed_writes().unwrap_or(writes);
    describe_losses(&writes)
}

fn describe_losses(writes: &FailedWrites) -> [Option<String>; 4] {
    let text = |slots: &[PciSlot], reason| Some(format!("{}, {reason}", could_not_write(slots)?));
    [
        text(&writes.waiting, "and the guest still waited for that"),
        text(
            &writes.unknown,
            "and it is not known whether another attempt was successful",
        ),
        text(
            &writes.dropped,
            "and the guest has reset the disk before the write was repeated successfully",
        ),
        text(
            &writes.removed,
            "and the disk was removed before it was known that the write was repeated successfully",
        ),
    ]
}

/// `None` if there are no such disks.
fn could_not_write(slots: &[PciSlot]) -> Option<String> {
    let disks = match slots {
        [] => return None,
        [_] => "the disk",
        _ => "the disks",
    };
    let slots: Vec<_> = slots.iter().map(PciSlot::to_string).collect();
    let slots = slots.join(", ");
    Some(format!(
        "the host could not write to {disks} in PCI slot {slots}"
    ))
}

pub(super) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Waits until a save has ended together with its VM, but not for long: its files can be on storage
/// that does not answer. How the process ends depends on the result. Nobody may have the lock.
pub(super) fn wait_for_save(jobs: &Jobs) {
    let timeout = limit(SAVE_TIMEOUT);
    #[cfg(test)]
    let timeout = super::defects::end::save_timeout().unwrap_or(timeout);
    jobs.wait(timeout);
}

/// Lets the other process prepare the UEFI variables of the VM, just before the record is written.
/// `None` if somebody has asked for the end meanwhile: [`begin_record`] then does what is necessary. The
/// error is a message for the user.
pub(super) fn prepare_variables(
    interruption: &Mutex<Interruption>,
    waiting: &Mutex<Option<Ready>>,
    service: &Service,
) -> Result<Option<Generation>, String> {
    // Without this lock, because the other process can take long. Nobody else uses `waiting` before the
    // VM has ended.
    let is_over = || {
        let interruption = lock(interruption);
        interruption.is_over() || interruption.cause.is_some()
    };
    let mut waiting = lock(waiting);
    let ready = waiting
        .as_mut()
        .ok_or("TiVisor has a defect: a VM with UEFI variables has no record")?;
    match service.prepare_for(ready, is_over) {
        Ok(prepared) => Ok(Some(prepared)),
        Err(_) if is_over() => Ok(None),
        Err(e) => Err(ready.not_begun(e)),
    }
}

/// Does the same as at the start, for the next VM after the process with the UEFI variables has failed,
/// and another one has taken over (7.2 in `docs/spec/05-isolation/03-launcher.md`). `service` uses that one
/// already. Nothing of the last VM is left. Returns the generation that the record has, which the VM can
/// now begin to use.
///
/// If `gives_up` is true, somebody has asked for the end, and the caller tells that. After any other error,
/// the user has got the reason, and the VM ends. **No message says what to do**, as for a start.
pub(super) fn reopen_variables(
    interruption: &Mutex<Interruption>,
    service: &Service,
    messages: &Output,
    gives_up: &dyn Fn() -> bool,
) -> Result<Generation, NotReopened> {
    let fail = |error: String| {
        // Not `gives_up`: that is also true if the new process has failed, and the user has to learn that.
        let is_canceled = {
            let interruption = lock(interruption);
            interruption.is_over() || interruption.cause.is_some()
        };
        if !is_canceled {
            messages.message(&format!(
                "error: cannot use the UEFI variables after the reset: {error}"
            ));
        }
        NotReopened
    };
    let ownership = lock(interruption).ownership.clone();
    let found = {
        let recorded = ownership.recorded();
        let recorded = recorded.ok_or_else(|| fail(ownership::NO_RECORD.into()))?;
        let service = service.until(Instant::now() + limit(OPENING_TIMEOUT));
        service.greet(gives_up).map_err(fail)?;
        let found = service.open(recorded, None, gives_up);
        found.map_err(|e| fail(ownership.refused_by_store(&e, service.source())))?
    };
    let reopened = ownership.reopen(found);
    let reopened = reopened.map_err(|e| fail(e.to_string()))?;
    let prepared = service.prepare(reopened.is_new(), gives_up).map_err(fail)?;
    let renewal = {
        let interruption = lock(interruption);
        let is_over = interruption.is_over() || interruption.cause.is_some();
        // Nobody writes anything after it is decided that the VM ends.
        if is_over || interruption.has_panicked() {
            return Err(NotReopened);
        }
        ownership.announce_renewal()
    };
    let renewal = renewal.ok_or_else(|| fail(ownership::NO_RECORD.into()))?;
    #[cfg(test)]
    super::defects::before_record(interruption);
    // Also if somebody has asked for the end meanwhile: nobody else tells what is wrong with the record.
    let fails = |error: String, is_by_others| {
        let mut interruption = lock(interruption);
        interruption.not_renewed(&error, is_by_others, messages);
        interruption
    };
    let written = ownership.renew(renewal, reopened, prepared.clone(), fails);
    written.map(|()| prepared).map_err(|()| NotReopened)
}

/// Writes that the VM is in use, unless it is decided already how the process ends. If somebody has
/// asked for the end, this writes nothing either, and the VM does not run. Then `waiting` keeps its
/// lock, which must stay until nothing of the VM is left. The error is a message for the user.
pub(super) fn begin_record(
    interruption: &Mutex<Interruption>,
    waiting: &Mutex<Option<Ready>>,
    messages: &Output,
) -> Result<(), String> {
    let (ownership, ready) = {
        let interruption = lock(interruption);
        let mut waiting = lock(waiting);
        if waiting.is_none() {
            // There is no record.
            return Ok(());
        }
        if interruption.is_over() {
            // Nobody waits for the record any more.
            return Err("the process ends".into());
        }
        if interruption.cause.is_some() {
            if let Some(machine) = &interruption.machine {
                // Whoever has set the cause has done this too, and nothing takes it back.
                machine.end();
            }
            return Ok(());
        }
        let ready = waiting.take().expect("it is still there");
        interruption.ownership.announce(&ready);
        (interruption.ownership.clone(), ready)
    };
    #[cfg(test)]
    super::defects::before_record(interruption);
    let fails = |failure: &NotBegun| {
        let mut interruption = lock(interruption);
        interruption.not_begun(failure, messages);
        interruption
    };
    ownership.begin(ready, fails)
}

/// The last steps of the process, after it was decided how it ends: sends the replies that clients
/// wait for and the last event, removes the socket, and waits until the messages are written. The
/// limit for the messages is `timeout`, and begins now.
///
/// Returns the exit code, with which the caller ends the process. `None` if another thread does
/// that.
pub(super) fn finish(
    interruption: &Mutex<Interruption>,
    socket: Option<&SocketFile>,
    messages: &Output,
    timeout: Duration,
) -> Option<u8> {
    let replies = {
        let mut shared = lock(interruption);
        if std::mem::replace(&mut shared.is_finishing, true) {
            return None;
        }
        #[cfg(test)]
        super::defects::finishes(messages);
        // Nobody waits any longer for the record.
        shared.tell_end();
        shared.replies.take()
    };
    let start = Instant::now();
    // Nobody else would end the process if this panics.
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // Without the lock, because the replies need it.
        if let Some(replies) = replies {
            replies.finish(limit(REPLY_TIMEOUT));
        }
        if let Some(socket) = socket {
            socket.remove();
        }
        messages.finish(limit(timeout).saturating_sub(start.elapsed()));
    }));
    let shared = lock(interruption);
    let outcome = shared.outcome.as_ref();
    Some(match outcome {
        Some(outcome) if !shared.has_panicked() => outcome.code,
        _ => EXIT_FAILED,
    })
}

/// The thread for signals ends the process now, and has waited for the main thread. Warns if that has
/// not written how the VM has ended.
pub(super) fn warn_about_record(interruption: &Mutex<Interruption>, messages: &Output) {
    // Until the user knows it: the main thread can fail to write at this moment, and then has to see
    // whether there was a warning.
    let mut interruption = lock(interruption);
    if !interruption.ownership.is_in_use() {
        return;
    }
    let (last_state, others) = interruption.data_for_disks();
    // The user learns it now, and not from the main thread again.
    interruption.if_not_run = None;
    let ownership = &interruption.ownership;
    ownership.warn_in_use(last_state, others, messages);
}

/// The system calls of the thread `signals`.
pub(super) fn allowed(removes_socket: bool) -> Allowed {
    let mut allowed = Allowed::common();
    EndSignals::allow_wait(&mut allowed);
    allowed.add_machine_handle();
    allowed.add(libc::SYS_exit_group, []);
    if removes_socket {
        SocketFile::allow_remove(&mut allowed);
    }
    allowed
}

/// Starts the thread that receives the signals and ends the process if necessary. It then removes
/// `socket`.
pub(super) fn handle_signals(
    signals: EndSignals,
    messages: Output,
    socket: Option<SocketFile>,
) -> io::Result<Arc<Mutex<Interruption>>> {
    let interruption = Arc::<Mutex<Interruption>>::default();
    let shared = Arc::clone(&interruption);
    let thread = seccomp::spawn("signals", allowed(socket.is_some()), move || {
        let mut is_waiting = false;
        loop {
            let signal = if is_waiting {
                signals.wait_for(POWER_OFF_INTERVAL)
            } else {
                Some(signals.wait())
            };
            let ownership = lock(&shared).ownership.clone();
            let has_waited = signal.is_some() && ownership.is_ending();
            if has_waited {
                // Whoever learns how the VM has ended may start it again, so the record comes first.
                ownership.wait();
            }
            let ends_now = {
                let mut shared = lock(&shared);
                let ends_now = match signal {
                    // Every process of the user can send it, so it says nothing.
                    Some(tivisor::api::END_SIGNAL) => shared.is_finish_wanted,
                    Some(signal) => shared.signal(signal, &messages),
                    None => false,
                };
                if !ends_now {
                    // Also after a signal, or somebody could prevent this by sending them.
                    shared.ask_guest(&messages);
                }
                is_waiting = shared.is_waiting();
                ends_now
            };
            #[cfg(test)]
            if ends_now {
                super::defects::before_end_by_signal();
            }
            if ends_now && !has_waited && ownership.is_in_use() {
                // Nobody waits for the guest any more, but the main thread gets the time to write that
                // the VM is stopped.
                let machine = lock(&shared).machine.clone();
                if let Some(machine) = machine {
                    machine.end();
                }
                ownership.wait();
            }
            if ends_now {
                warn_about_record(&shared, &messages);
            }
            if ends_now
                && let Some(code) = finish(&shared, socket.as_ref(), &messages, SIGNAL_TIMEOUT)
            {
                process::exit(code.into());
            }
        }
    })?;
    lock(&interruption).signals = Some(thread);
    Ok(interruption)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::{Format, Line};

    fn finish_now(interruption: &Mutex<Interruption>) -> Option<u8> {
        let (_, writer) = io::pipe().unwrap();
        let messages = Output::new(writer, Format::Raw, Line::default(), None).unwrap();
        finish(interruption, None, &messages, Duration::ZERO)
    }

    #[test]
    fn only_one_thread_ends_the_process_and_the_first_outcome_counts() {
        let interruption = Mutex::<Interruption>::default();
        lock(&interruption).decide(Outcome::by_signal(libc::SIGTERM));
        lock(&interruption).decide(Outcome::terminated(None));
        assert_eq!(finish_now(&interruption), Some(143));
        assert_eq!(finish_now(&interruption), None);
        assert_eq!(lock(&interruption).events.last(), 1);
    }

    /// The main thread can panic when the end is already decided, and before it can say so.
    #[test]
    fn a_panic_of_the_main_thread_always_counts() {
        let interruption = Mutex::<Interruption>::default();
        lock(&interruption).decide(Outcome::terminated(None));
        lock(&interruption).panicked.store(true, Ordering::SeqCst);
        lock(&interruption).decide(Outcome::panicked());
        // The clients have got the last event already.
        assert_eq!(lock(&interruption).events.last(), 1);
        assert_eq!(finish_now(&interruption), Some(EXIT_FAILED));
    }

    /// The event cuts off the end of a long message. The reason can be that long, for example if
    /// several vCPUs have failed.
    #[test]
    fn the_losses_come_before_the_reason() {
        // More than a VM can have.
        let slots: Vec<_> = (0..32).map(PciSlot::from).collect();
        let losses = describe_losses(&FailedWrites {
            waiting: slots.clone(),
            unknown: slots.clone(),
            dropped: slots.clone(),
            removed: slots,
        });
        let reason = "x".repeat(5000);
        let interruption = Mutex::<Interruption>::default();
        let mut shared = lock(&interruption);
        shared.failed_writes = Some(losses.clone());
        shared.decide(Outcome::new(
            EXIT_FAILED,
            EndReason::Error,
            Some(reason.clone()),
        ));
        let all = losses.map(|loss| format!("data can be lost: {}; ", loss.unwrap()));
        let message = shared.end_message().unwrap();
        let rest = message.strip_prefix(&all.concat());
        assert_eq!(rest, Some(reason.as_str()), "{message}");
        // The shortest limit of an event, see `api/events.rs`.
        assert!(all.concat().len() < 1024, "{}", all.concat().len());
    }

    /// The disks can still work when it is decided, for example after a second signal.
    #[test]
    fn the_messages_and_the_event_tell_the_same_losses() {
        let mut shared = Interruption::default();
        assert_eq!(shared.failed_writes(), [None, None, None, None]);
        shared.failed_writes = Some([None, Some("a loss".into()), None, None]);
        let (outcome, text) = shared.terminated();
        assert!(
            text.ends_with("\nwarning: data can be lost: a loss"),
            "{text}"
        );
        shared.decide(outcome);
        assert_eq!(shared.end_message(), Some("data can be lost: a loss"));
    }

    /// The product waits as long as the documentation says.
    #[test]
    fn a_restart_does_not_give_the_guest_more_time() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut request = PowerOffRequest::new(libc::SIGTERM, start, SHUTDOWN_TIMEOUT);
        // Not enabled yet.
        assert!(!request.is_late(at(0), 0, || None));
        assert!(!request.is_late(at(100), 0, || Some(0)));
        let asked = || panic!("this VM knows it already");
        assert!(!request.is_late(at(20_000), 0, asked));
        // The restart is not complete, and then it is.
        assert!(!request.is_late(at(20_100), 1, || None));
        assert!(!request.is_late(at(20_200), 1, || Some(1)));
        assert!(!request.is_late(at(29_999), 1, asked));
        assert!(request.is_late(at(30_000), 1, asked));
        assert!(request.is_late(at(30_000), 2, asked));
    }

    #[test]
    fn the_guest_gets_the_longest_time_completely() {
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let timeout = Duration::from_secs(86_400);
        let mut request = PowerOffRequest::new(libc::SIGTERM, start, timeout);
        assert!(!request.is_late(at(86_399), 0, || Some(0)));
        assert!(request.is_late(at(86_400), 0, || Some(0)));
    }

    #[test]
    fn the_same_signal_counts_again_after_a_second() {
        let start = Instant::now();
        let request = PowerOffRequest::new(libc::SIGTERM, start, SHUTDOWN_TIMEOUT);
        for (signal, ms, expected) in [
            (libc::SIGTERM, 0, true),
            (libc::SIGTERM, 999, true),
            (libc::SIGTERM, 1000, false),
            (libc::SIGINT, 0, false),
            (libc::SIGINT, 999, false),
        ] {
            let now = start + Duration::from_millis(ms);
            assert_eq!(request.is_repeated(signal, now), expected, "{signal} {ms}");
        }
    }
}
