//! The thread `api-control`, which asks the VM. It does what ends soon, and waits for nothing but
//! the locks of the VM. The thread `api` never does that, so it can serve the other clients.

use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc::{self, Receiver, SendError, Sender};

use super::request::{self, Asked, Question};
use super::status::{Operator, Summary};
use crate::seccomp::{self, Allowed};
use crate::virtio::Signal;

/// The signal with which this thread may ask another one of the process to do something, see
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
    /// The client does not want one.
    Nothing,
    /// There is none because of a defect, so the connection has to be closed.
    Close,
}

/// Asks the thread. It ends when this is dropped.
pub(super) struct Asking {
    questions: Sender<Waiting>,
    answers: Receiver<Answered>,
}

/// The system calls of the thread.
pub(crate) fn allowed() -> Allowed {
    let mut allowed = Allowed::common();
    // The last use of a device can be here, which then gives back its interrupts.
    allowed.add_machine_handle();
    allowed.add_signal(END_SIGNAL);
    allowed
}

impl Asking {
    /// Starts the thread. It sends the signal after each answer.
    pub(super) fn start(operator: Box<dyn Operator + Send>, signal: Signal) -> io::Result<Self> {
        let (questions, asked) = mpsc::channel::<Waiting>();
        let (sender, answers) = mpsc::channel();
        seccomp::spawn("api-control", allowed(), move || {
            let mut answering = Answering {
                operator,
                last: None,
            };
            for (connection, asked) in asked {
                let reply = answering.answer(&asked);
                let answered = Answered { connection, reply };
                if sender.send(answered).is_err() {
                    break;
                }
                signal.send();
            }
        })?;
        Ok(Self { questions, answers })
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

struct Answering {
    operator: Box<dyn Operator + Send>,
    /// The newest one that is known, for an error that prevents another one.
    last: Option<Summary>,
}

impl Answering {
    fn answer(&mut self, asked: &Asked) -> Reply {
        // The panic hook tells the reason. The next request can still work.
        let result = catch_unwind(AssertUnwindSafe(|| {
            let (instance, events) = (self.operator.instance(), self.operator.events());
            let refusal = asked.refusal(instance, events);
            if refusal.is_none()
                && let Question::Subscribe { after } = asked.question
                && let Some(position) = events.begin(after)
            {
                return Ok(Reply::Subscribe(position));
            }
            if refusal.is_none() && asked.question == Question::Terminate {
                self.operator.terminate();
            }
            let status = self.operator.status();
            self.last = Some(status.summary());
            let reply = match refusal {
                Some(refusal) => request::write_refusal(refusal, instance, &status),
                None => request::answer_question(asked.question, instance, &status),
            };
            reply.map(Reply::Send)
        }));
        let reply = match (result, &self.last) {
            (Ok(Ok(reply)), _) => Some(reply),
            (_, Some(last)) => request::write_internal_error(last).ok().map(Reply::Send),
            (_, None) => None,
        };
        match reply {
            _ if !asked.wants_reply => Reply::Nothing,
            Some(reply) => reply,
            None => Reply::Close,
        }
    }
}
