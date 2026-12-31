//! The threads that ask the VM. `api-control` does what ends soon, and waits for nothing but the
//! locks of the VM. `api-operation` pauses, resumes and saves the VM, which can take long, one after
//! the other. The thread `api` never does any of that, so it can serve the other clients.
//!
//! `api-control` sees every request first, and decides alone whether it is done. An operation
//! belongs to no connection: it goes on if its client is gone.

use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver, SendError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use super::console::{Grant, Unavailable};
use super::descriptors::Descriptor;
use super::device_jobs::{NewChange, NoChange};
use super::jobs::{Job, NoJob, Running};
use super::operation::{self, Failure, Operation};
use super::records::{Found, Records};
use super::request::{self, Asked, Question};
use super::save;
use super::status::{Operator, Status, Summary};
#[cfg(test)]
use crate::device_names::DeviceId;
use crate::json::TooLong;
use crate::machine::{ChangedSinceSave, OperationError, PowerButtonError};
use crate::save::SaveFiles;
use crate::seccomp::{self, Allowed};
use crate::virtio::Signal;

/// The signal with which `api-control` may ask another thread of the process to do something, see
/// [`Operator::terminate`]. The process must not use it for anything else.
///
/// It is not a real-time signal, because the host refuses to send those when all processes of the
/// user together have too many pending signals (`RLIMIT_SIGPENDING`).
pub const END_SIGNAL: libc::c_int = libc::SIGUSR2;

/// The connection that waits for the answer, and what it has asked. It has no other question until
/// then, so there are only a few at a time.
type Waiting = (usize, Asked, Vec<Descriptor>);

/// What follows for this connection.
pub(super) struct Answered {
    pub(super) connection: usize,
    pub(super) reply: Reply,
}

pub(super) enum Reply {
    /// With the NUL byte at its end.
    Send(Vec<u8>),
    /// The events after this one, until the client or the VM ends.
    Subscribe(u64),
    /// This reply, and then the serial port.
    Console(Vec<u8>, Grant),
    /// The client does not want one.
    Nothing,
    /// There is none because of a defect, so the connection has to be closed.
    Close,
}

/// Asks the threads. They end when this is dropped.
pub(super) struct Asking {
    questions: Sender<Waiting>,
    answers: Receiver<Answered>,
}

/// The system calls of `api-control`.
pub(crate) fn allowed() -> Allowed {
    let mut allowed = Allowed::common();
    // The last use of a device can be here, which then gives back its interrupts.
    allowed.add_machine_handle();
    allowed.add_signal(END_SIGNAL);
    allowed
}

/// The system calls of `api-operation`.
pub(crate) fn allowed_for_operations() -> Allowed {
    let mut allowed = Allowed::common();
    // The last use of a device can be here, which then gives back its interrupts.
    allowed.add_machine_handle();
    save::add_calls(&mut allowed);
    allowed
}

/// Where both threads give their answers.
#[derive(Clone)]
struct Answers {
    sender: Sender<Answered>,
    signal: Signal,
}

impl Answers {
    /// Fails if nobody wants answers any more.
    fn send(&self, connection: usize, reply: Reply) -> Result<(), Ended> {
        let sent = self.sender.send(Answered { connection, reply });
        sent.map_err(|SendError(_)| Ended)?;
        self.signal.send();
        Ok(())
    }
}

impl Asking {
    /// Starts the threads. They send the signal after each answer.
    pub(super) fn start(
        operator: Arc<dyn Operator + Send + Sync>,
        signal: Signal,
    ) -> io::Result<Self> {
        let (questions, asked) = mpsc::channel::<Waiting>();
        let (operations, wanted) = mpsc::channel();
        let (sender, receiver) = mpsc::channel();
        let answers = Answers { sender, signal };
        let answering = Answering::new(operator);
        let (operating, given) = (answering.clone(), answers.clone());
        seccomp::spawn("api-operation", allowed_for_operations(), move || {
            for ((connection, asked, descriptors), before) in wanted {
                let mut sent = Ok(());
                operating.operate(&asked, descriptors, &before, &mut |reply| {
                    sent = given.send(connection, reply);
                });
                if sent.is_err() {
                    break;
                }
            }
        })?;
        seccomp::spawn("api-control", allowed(), move || {
            for (connection, asked, descriptors) in asked {
                let sent = match answering.answer(&asked) {
                    Next::Reply(reply) => answers.send(connection, reply),
                    // There is never more than one, because the others are refused.
                    Next::Operate(before) => {
                        let sent = operations.send(((connection, asked, descriptors), before));
                        sent.map_err(|_| Ended)
                    }
                };
                if sent.is_err() {
                    break;
                }
            }
        })?;
        Ok(Self {
            questions,
            answers: receiver,
        })
    }

    /// Fails if the thread has ended.
    pub(super) fn ask(
        &self,
        connection: usize,
        asked: Asked,
        descriptors: Vec<Descriptor>,
    ) -> Result<(), Ended> {
        let sent = self.questions.send((connection, asked, descriptors));
        sent.map_err(|SendError(_)| Ended)
    }

    /// The next answer that is ready.
    pub(super) fn take_answer(&self) -> Option<Answered> {
        self.answers.try_recv().ok()
    }
}

/// The thread for the answers has ended.
#[derive(Debug)]
pub(super) struct Ended;

/// What both threads have to know. Nobody asks the VM while they have the lock.
#[derive(Default)]
struct Shared {
    /// What `api-operation` does, from the moment when it was accepted.
    running: Option<Operation>,
    records: Records,
    /// The newest state that is known, for an error that prevents another one.
    last: Option<Summary>,
}

/// What both threads do. The threads only wait for the requests.
#[derive(Clone)]
pub(super) struct Answering {
    operator: Arc<dyn Operator + Send + Sync>,
    shared: Arc<Mutex<Shared>>,
}

/// Who has the reply.
pub(super) enum Next {
    Reply(Reply),
    /// The other thread has to do it. This is the state that allows it.
    Operate(Summary),
}

/// What `api-control` does with a request.
enum Decision {
    /// It gets the events after this one.
    Subscribe(u64),
    /// It gets the serial port after this reply.
    Console(Vec<u8>, Grant),
    /// This is the reply, and whether it has to be the same if the client repeats the request.
    Done(Vec<u8>, bool),
    Operate(Operation, Summary),
}

impl Answering {
    pub(super) fn new(operator: Arc<dyn Operator + Send + Sync>) -> Self {
        Self {
            operator,
            shared: Arc::default(),
        }
    }

    fn shared(&self) -> MutexGuard<'_, Shared> {
        self.shared.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn status(&self) -> (Status, Summary) {
        let status = self.operator.status();
        let summary = status.summary();
        self.shared().last = Some(summary.clone());
        (status, summary)
    }

    /// What `api-control` does. It decides, and does everything except for what can take long.
    pub(super) fn answer(&self, asked: &Asked) -> Next {
        // Whether the record of the ID belongs to this request, and whether the VM was asked.
        let (mut is_recorded, mut has_acted) = (false, false);
        // The panic hook tells the reason. The next request can still work.
        let decision = catch_unwind(AssertUnwindSafe(|| {
            self.decide(asked, &mut is_recorded, &mut has_acted)
        }));
        let (reply, is_kept) = match decision {
            Ok(Ok(Decision::Operate(operation, before))) => {
                self.shared().running = Some(operation);
                return Next::Operate(before);
            }
            Ok(Ok(Decision::Subscribe(position))) => {
                return Next::Reply(for_client(asked, Reply::Subscribe(position)));
            }
            Ok(Ok(Decision::Console(reply, grant))) => {
                return Next::Reply(for_client(asked, Reply::Console(reply, grant)));
            }
            Ok(Ok(Decision::Done(reply, is_kept))) => (Some(reply), is_kept),
            Ok(Err(TooLong)) | Err(_) => (self.internal_error(), has_acted),
        };
        if is_recorded {
            self.record(asked, reply.as_ref().filter(|_| is_kept));
        }
        Next::Reply(for_client(asked, reply.map_or(Reply::Close, Reply::Send)))
    }

    fn decide(
        &self,
        asked: &Asked,
        is_recorded: &mut bool,
        has_acted: &mut bool,
    ) -> Result<Decision, TooLong> {
        let instance = self.operator.instance();
        let question = asked.question;
        let refused = |failure: Failure, summary: &Summary| {
            Ok(Decision::Done(
                request::write_failure(&failure, summary)?,
                !failure.has_no_effect(),
            ))
        };
        let refusal = |refusal| {
            let (_, summary) = self.status();
            let reply = request::write_refusal(refusal, instance, &summary)?;
            Ok(Decision::Done(reply, false))
        };
        let needs_instance = self.operator.requires_instance() && question.is_for_one_process();
        if needs_instance && asked.instance.is_none() {
            return refusal(request::NotAsked::MissingInstance);
        }
        if asked.is_for_other(instance) {
            return refusal(request::NotAsked::OtherInstance);
        }
        if let Some(id) = &asked.request_id {
            let jobs = self.operator.jobs();
            // This also forgets the old ones, together with their requests.
            jobs.has_room(Instant::now());
            let has_job = |number| jobs.get(number).is_some();
            let now = Instant::now();
            let found = self.shared().records.begin(id, question, now, has_job);
            let failure = match found {
                Found::New => {
                    *is_recorded = true;
                    None
                }
                Found::Done(reply) => return Ok(Decision::Done(reply, false)),
                // The descriptors are not compared. They are closed, because they are not used.
                Found::Job(number) => return self.show(jobs.get(number)),
                Found::InProgress => Some(Failure::RequestInProgress),
                Found::Other => Some(Failure::RequestIdReused),
                Found::Full if question.changes_devices() => {
                    Some(Failure::TooManyChanges(jobs.time_until_room(now)))
                }
                Found::Full => Some(Failure::TooManyRequests),
            };
            if let Some(failure) = failure {
                return refused(failure, &self.status().1);
            }
        }
        if let Question::Subscribe { after } = question {
            let position = self.operator.events().begin(after);
            return match position {
                None => refusal(request::NotAsked::UnknownEvent),
                Some(_) if !asked.has_room => refusal(request::NotAsked::NoRoom),
                Some(_) if asked.descriptors > 0 => refusal(request::NotAsked::ExtraDescriptors),
                Some(position) => Ok(Decision::Subscribe(position)),
            };
        }
        if let Question::OpenConsole {
            recent_bytes,
            take_over,
        } = question
        {
            let console = self.operator.console();
            let unavailable = |reason| match reason {
                Unavailable::InUse => refusal(request::NotAsked::ConsoleInUse),
                Unavailable::Failed => refused(Failure::Internal, &self.status().1),
            };
            if let Err(reason) = console.check(take_over) {
                return unavailable(reason);
            }
            if !asked.has_room {
                return refusal(request::NotAsked::NoRoom);
            }
            if asked.descriptors > 0 {
                return refusal(request::NotAsked::ExtraDescriptors);
            }
            let reply = request::answer_console(instance, &self.status().1)?;
            return match console.grant(take_over, recent_bytes) {
                Ok(grant) => Ok(Decision::Console(reply, grant)),
                Err(reason) => unavailable(reason),
            };
        }
        // The others are possible in every state, and a client can ask for them often.
        let (status, before) = question.depends_on_state().then(|| self.status()).unzip();
        if let (Some(status), Some(before)) = (&status, &before) {
            let running = self.shared().running;
            let blockers = &status.blockers;
            if let Some(failure) = operation::refusal(question, before, running, blockers) {
                return refused(failure, before);
            }
        }
        if let (Question::Save { state, ram, .. }, Some(before)) = (question, before.clone()) {
            // Nobody else begins a job, so there is still room when the other thread does it.
            if !self.operator.jobs().has_room(Instant::now()) {
                return refused(Failure::TooManyRequests, &before);
            }
            return match save::check_indices(state, ram, asked.descriptors) {
                Ok(()) => Ok(Decision::Operate(Operation::Save, before)),
                Err(rejection) => refused(Failure::Rejected(rejection), &before),
            };
        }
        if asked.descriptors > 0 {
            return refusal(request::NotAsked::ExtraDescriptors);
        }
        #[cfg(test)]
        if let Question::ChangeDevice {
            change,
            device,
            port,
        } = question
        {
            let new = NewChange {
                request_id: asked.request_id.as_deref(),
                change,
                device: DeviceId {
                    id: format!("disks/disk{device}"),
                    number: 100 + u64::from(device),
                },
                port,
            };
            return self.begin_change(new, before.as_ref().map_or(0, |before| before.boot));
        }
        let jobs = self.operator.jobs();
        match question {
            Question::GetJob { number } => return self.show(jobs.get(number)),
            Question::CancelJob { number } => return self.show(jobs.cancel(number)),
            Question::ListJobs => {
                let is_unchanged = |moment| self.operator.is_unchanged_since(moment);
                let reply = request::answer_jobs(&jobs.all(), &is_unchanged)?;
                return Ok(Decision::Done(reply, false));
            }
            _ => {}
        }
        *has_acted = question.changes_vm();
        let result = match (question, &before) {
            (Question::Pause { .. }, Some(before)) => {
                return Ok(Decision::Operate(Operation::Pause, before.clone()));
            }
            (Question::Resume { .. }, Some(before)) => {
                return Ok(Decision::Operate(Operation::Resume, before.clone()));
            }
            (Question::Terminate { unchanged_since }, _) => {
                let ended = match unchanged_since.map(|number| jobs.get(number)) {
                    None => self.operator.terminate(None),
                    Some(None) => return refused(Failure::JobNotFound, &self.status().1),
                    Some(Some(job)) => match job.moment() {
                        None => Err(ChangedSinceSave),
                        // Only this thread begins a save, so none can begin before the end. Its data
                        // would get lost, and its client expects them. If the VM ends anyway, they
                        // are lost already.
                        Some(moment)
                            if self.shared().running == Some(Operation::Save)
                                && self.operator.is_unchanged_since(moment)
                                && !operation::is_last(&self.status().1) =>
                        {
                            return refused(Failure::Busy(Operation::Save), &self.status().1);
                        }
                        moment => self.operator.terminate(moment),
                    },
                };
                if let Err(ChangedSinceSave) = ended {
                    return refused(Failure::ChangedSinceSave, &self.status().1);
                }
                Ok(None)
            }
            (Question::Reset, _) => self.operator.reset().map(Some).map_err(Error::Operation),
            (Question::PressPowerButton, _) => {
                let pressed = self.operator.press_power_button();
                pressed.map(|()| None).map_err(Error::Button)
            }
            _ => Ok(None),
        };
        let (status, now) = self.status();
        let failure = match result {
            Ok(boot) => {
                let reply = match boot {
                    Some(boot) => request::answer_reset(&now, boot),
                    None => request::answer_question(question, instance, &status),
                };
                return Ok(Decision::Done(reply?, true));
            }
            Err(Error::Button(error)) => operation::button_failure(error, &now),
            Err(Error::Operation(error)) => {
                let before = before.as_ref().unwrap_or(&now);
                operation::failure(question, error, before, &now, status.error().is_some())
            }
        };
        refused(failure, &now)
    }

    /// Begins the job of a request that adds or removes a device, which is checked already. The reply
    /// is the job.
    #[cfg_attr(not(test), expect(dead_code, reason = "#385 begins these jobs"))]
    fn begin_change(&self, new: NewChange<'_>, boot: u64) -> Result<Decision, TooLong> {
        let jobs = self.operator.jobs();
        let request_id = new.request_id;
        let failure = match jobs.begin_change(new, boot, Instant::now()) {
            Ok(running) => {
                // Before the reply, and whatever becomes of that: whoever repeats the request must find
                // the job.
                if let Some(id) = request_id {
                    self.shared().records.begins_job(id, running.number);
                }
                return self.show(jobs.get(running.number));
            }
            Err(NoChange::Full) => Failure::TooManyRunningChanges,
            Err(NoChange::FullOfResults(time)) => Failure::TooManyChanges(time),
            Err(NoChange::PortInUse(job, change)) => Failure::PortInUse(job, change),
            Err(NoChange::Over) => Failure::Ending,
        };
        let reply = request::write_failure(&failure, &self.status().1)?;
        Ok(Decision::Done(reply, false))
    }

    /// The state of a job.
    fn show(&self, job: Option<Job>) -> Result<Decision, TooLong> {
        let reply = match job {
            Some(job) => {
                let is_unchanged = |moment| self.operator.is_unchanged_since(moment);
                request::answer_job(&job, &is_unchanged)?
            }
            None => request::write_failure(&Failure::JobNotFound, &self.status().1)?,
        };
        Ok(Decision::Done(reply, false))
    }

    /// What `api-operation` does: what was accepted because of the state `before`. This waits until it
    /// is done, and calls `send` once with the reply. For a save, the reply comes before that.
    pub(super) fn operate(
        &self,
        asked: &Asked,
        descriptors: Vec<Descriptor>,
        before: &Summary,
        send: &mut dyn FnMut(Reply),
    ) {
        if let Question::Save { .. } = asked.question {
            self.save(asked, descriptors, before, send);
            return;
        }
        let result = catch_unwind(AssertUnwindSafe(|| {
            let result = match asked.question {
                Question::Pause { timeout } => self.operator.pause(timeout),
                Question::Resume { reasons, timeout } => {
                    let result = self.operator.resume(reasons, timeout);
                    // If the operator's own reason stays, nobody has said that the VM may continue.
                    let was_paused_by_operator = before.pause_reasons.operator;
                    if operation::has_resumed(&result)
                        && (reasons.operator || !was_paused_by_operator)
                    {
                        self.operator.jobs().resumed();
                    }
                    result
                }
                _ => unreachable!("only the others can take long"),
            };
            let (status, now) = self.status();
            Ok(match result {
                Ok(()) => {
                    let instance = self.operator.instance();
                    let reply = request::answer_question(asked.question, instance, &status)?;
                    (reply, true)
                }
                Err(error) => {
                    let has_error = status.error().is_some();
                    let failure =
                        operation::failure(asked.question, error, before, &now, has_error);
                    let reply = request::write_failure(&failure, &now)?;
                    (reply, !failure.has_no_effect())
                }
            })
        }));
        let (reply, is_kept) = match result {
            Ok(Ok((reply, is_kept))) => (Some(reply), is_kept),
            Ok(Err(TooLong)) | Err(_) => (self.internal_error(), true),
        };
        send(self.end_operation(asked, reply, is_kept));
    }

    /// Nothing is in progress any more. Returns the reply for the client.
    fn end_operation(&self, asked: &Asked, reply: Option<Vec<u8>>, is_kept: bool) -> Reply {
        // First, so that whoever has the reply can ask for the next operation.
        self.shared().running = None;
        if asked.request_id.is_some() {
            self.record(asked, reply.as_ref().filter(|_| is_kept));
        }
        for_client(asked, reply.map_or(Reply::Close, Reply::Send))
    }

    /// Saves the VM to the files of the client, which are closed at the end in every case. The job
    /// belongs to no connection.
    fn save(
        &self,
        asked: &Asked,
        descriptors: Vec<Descriptor>,
        before: &Summary,
        send: &mut dyn FnMut(Reply),
    ) {
        let begun = catch_unwind(AssertUnwindSafe(|| {
            self.begin_save(asked, &descriptors, before)
        }));
        let begun = match begun {
            Ok(Ok(Ok(begun))) => begun,
            Ok(Ok(Err(refused))) => return send(self.end_operation(asked, Some(refused), false)),
            Ok(Err(TooLong)) | Err(_) => {
                return send(self.end_operation(asked, self.internal_error(), true));
            }
        };
        let Begun {
            files,
            timeout,
            job,
            reply,
        } = begun;
        send(for_client(asked, reply.map_or(Reply::Close, Reply::Send)));
        let is_canceled = || job.cancel.load(Ordering::Relaxed);
        let saved = catch_unwind(AssertUnwindSafe(|| {
            let progress = &job.progress;
            self.operator.save(&files, timeout, &is_canceled, progress)
        }));
        let ended = match saved {
            Ok(result) => save::ended(result, is_canceled()),
            Err(_) => save::panicked(&job.progress),
        };
        // Before `finish`, which tells everybody that the job is over: they can use the files then,
        // for which this process must not need its descriptors any more, and ask for the next
        // operation.
        drop(descriptors);
        // Only for a job without a success, which knows its VM.
        let now = catch_unwind(AssertUnwindSafe(|| self.status().1.boot));
        self.shared().running = None;
        let boot = now.unwrap_or(before.boot);
        let jobs = self.operator.jobs();
        jobs.finish(job.number, ended, boot, Instant::now());
    }

    /// Checks the files and begins the job. The inner error is the reply if that is not possible.
    fn begin_save<'a>(
        &self,
        asked: &Asked,
        descriptors: &'a [Descriptor],
        before: &Summary,
    ) -> Result<Result<Begun<'a>, Vec<u8>>, TooLong> {
        let refused = |failure| Ok(Err(request::write_failure(&failure, &self.status().1)?));
        let (
            Question::Save {
                state,
                ram,
                timeout,
            },
            Some(id),
        ) = (asked.question, &asked.request_id)
        else {
            unreachable!("a request without these is refused before");
        };
        let files = SaveFiles {
            state: descriptors[state as usize].file(),
            ram: descriptors[ram as usize].file(),
        };
        if let Err(rejection) = save::check(&files) {
            return refused(Failure::Rejected(rejection));
        }
        let jobs = self.operator.jobs();
        let total = self.operator.status().ram;
        let names = self.operator.names();
        let job = match jobs.begin(id, total, before.boot, names, Instant::now()) {
            Ok(job) => job,
            Err(NoJob::Full) => return refused(Failure::TooManyRequests),
            Err(NoJob::Over) => return refused(Failure::Ending),
        };
        // Before the reply, so that whoever repeats the request finds the job. From here on, nothing
        // may fail, or the job would never end.
        self.shared().records.begins_job(id, job.number);
        let reply = jobs.get(job.number);
        // It still runs, so nobody asks for the change of the VM.
        let reply = reply.and_then(|job| request::answer_job(&job, &|_| false).ok());
        Ok(Ok(Begun {
            files,
            timeout,
            job,
            reply,
        }))
    }

    fn record(&self, asked: &Asked, reply: Option<&Vec<u8>>) {
        if let Some(id) = &asked.request_id {
            let mut shared = self.shared();
            shared.records.finish(id, reply.cloned(), Instant::now());
        }
    }

    /// `None` if no state is known.
    fn internal_error(&self) -> Option<Vec<u8>> {
        let last = self.shared().last.clone()?;
        request::write_failure(&Failure::Internal, &last).ok()
    }
}

/// A save whose job has begun.
struct Begun<'a> {
    files: SaveFiles<'a>,
    timeout: Duration,
    job: Running,
    /// `None` because of a defect.
    reply: Option<Vec<u8>>,
}

/// Why the VM has not done what it was asked for.
enum Error {
    Operation(OperationError),
    Button(PowerButtonError),
}

fn for_client(asked: &Asked, reply: Reply) -> Reply {
    if asked.wants_reply {
        reply
    } else {
        Reply::Nothing
    }
}
