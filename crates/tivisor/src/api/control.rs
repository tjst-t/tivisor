//! The threads that ask the VM. `api-control` does what ends soon, and waits for nothing but the
//! locks of the VM. `api-operation` pauses and resumes the VM, which can take long, one after the
//! other. The thread `api` never does any of that, so it can serve the other clients.
//!
//! `api-control` sees every request first, and decides alone whether it is done. An operation
//! belongs to no connection: it goes on if its client is gone.

use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc::{self, Receiver, SendError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use super::console::{Grant, Unavailable};
use super::operation::{self, Failure, Operation};
use super::records::{Found, Records};
use super::request::{self, Asked, Question};
use super::status::{Operator, Status, Summary};
use crate::json::TooLong;
use crate::machine::{OperationError, PowerButtonError};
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
type Waiting = (usize, Asked);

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
    let mut allowed = allowed_for_operations();
    allowed.add_signal(END_SIGNAL);
    allowed
}

/// The system calls of `api-operation`.
pub(crate) fn allowed_for_operations() -> Allowed {
    let mut allowed = Allowed::common();
    // The last use of a device can be here, which then gives back its interrupts.
    allowed.add_machine_handle();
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
            for ((connection, asked), before) in wanted {
                let reply = operating.operate(&asked, &before);
                if given.send(connection, reply).is_err() {
                    break;
                }
            }
        })?;
        seccomp::spawn("api-control", allowed(), move || {
            for (connection, asked) in asked {
                let sent = match answering.answer(&asked) {
                    Next::Reply(reply) => answers.send(connection, reply),
                    // There is never more than one, because the others are refused.
                    Next::Operate(before) => {
                        let sent = operations.send(((connection, asked), before));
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
    pub(super) fn ask(&self, connection: usize, asked: Asked) -> Result<(), Ended> {
        let sent = self.questions.send((connection, asked));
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
        if asked.is_for_other(instance) {
            return refusal(request::NotAsked::OtherInstance);
        }
        if let Some(id) = &asked.request_id {
            let found = self.shared().records.begin(id, question, Instant::now());
            let failure = match found {
                Found::New => {
                    *is_recorded = true;
                    None
                }
                Found::Done(reply) => return Ok(Decision::Done(reply, false)),
                Found::InProgress => Some(Failure::RequestInProgress),
                Found::Other => Some(Failure::RequestIdReused),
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
                Some(_) if asked.has_descriptors => refusal(request::NotAsked::ExtraDescriptors),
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
            if asked.has_descriptors {
                return refusal(request::NotAsked::ExtraDescriptors);
            }
            let reply = request::answer_console(instance, &self.status().1)?;
            return match console.grant(take_over, recent_bytes) {
                Ok(grant) => Ok(Decision::Console(reply, grant)),
                Err(reason) => unavailable(reason),
            };
        }
        // The others are possible in every state, and a client can ask for them often.
        let before = question.depends_on_state().then(|| self.status().1);
        if let Some(before) = &before {
            let running = self.shared().running;
            if let Some(failure) = operation::refusal(question, before, running) {
                return refused(failure, before);
            }
        }
        if asked.has_descriptors {
            return refusal(request::NotAsked::ExtraDescriptors);
        }
        *has_acted = question.changes_vm();
        let result = match (question, &before) {
            (Question::Pause { .. }, Some(before)) => {
                return Ok(Decision::Operate(Operation::Pause, before.clone()));
            }
            (Question::Resume { .. }, Some(before)) => {
                return Ok(Decision::Operate(Operation::Resume, before.clone()));
            }
            (Question::Terminate, _) => {
                self.operator.terminate();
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

    /// What `api-operation` does: what was accepted because of the state `before`. This waits until it
    /// is done.
    pub(super) fn operate(&self, asked: &Asked, before: &Summary) -> Reply {
        let result = catch_unwind(AssertUnwindSafe(|| {
            let result = match asked.question {
                Question::Pause { timeout } => self.operator.pause(timeout),
                Question::Resume { timeout } => self.operator.resume(timeout),
                _ => unreachable!("this can only pause and resume"),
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
        // First, so that whoever has the reply can ask for the next operation.
        self.shared().running = None;
        if asked.request_id.is_some() {
            self.record(asked, reply.as_ref().filter(|_| is_kept));
        }
        for_client(asked, reply.map_or(Reply::Close, Reply::Send))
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
