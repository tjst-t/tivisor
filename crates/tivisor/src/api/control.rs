//! The thread `api-control`, which asks the VM. It does what ends soon, and waits for nothing but
//! the locks of the VM. The thread `api` never does that, so it can serve the other clients.

use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc::{self, Receiver, SendError, Sender};

use super::request::{self, Question};
use super::status::{Operator, Summary};
use crate::seccomp::{self, Allowed};
use crate::virtio::Signal;

/// A question, and the connection that waits for the answer. That one has no other question until
/// then, so there are only a few at a time.
struct Asked {
    connection: usize,
    question: Question,
}

/// The reply for this connection, with the NUL byte at its end. `None` if there is none because of
/// a defect. The connection has to be closed then.
pub(super) struct Answered {
    pub(super) connection: usize,
    pub(super) reply: Option<Vec<u8>>,
}

/// Asks the thread. It ends when this is dropped.
pub(super) struct Asking {
    questions: Sender<Asked>,
    answers: Receiver<Answered>,
}

/// The system calls of the thread.
pub(crate) fn allowed() -> Allowed {
    let mut allowed = Allowed::common();
    // The last use of a device can be here, which then gives back its interrupts.
    allowed.add_machine_handle();
    allowed
}

impl Asking {
    /// Starts the thread. It sends the signal after each answer.
    pub(super) fn start(operator: Box<dyn Operator + Send>, signal: Signal) -> io::Result<Self> {
        let (questions, asked) = mpsc::channel::<Asked>();
        let (sender, answers) = mpsc::channel();
        seccomp::spawn("api-control", allowed(), move || {
            let mut answering = Answering {
                operator,
                last: None,
            };
            for Asked {
                connection,
                question,
            } in asked
            {
                let reply = answering.answer(question);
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
    pub(super) fn ask(&self, connection: usize, question: Question) -> Result<(), Ended> {
        let asked = Asked {
            connection,
            question,
        };
        self.questions.send(asked).map_err(|SendError(_)| Ended)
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
    fn answer(&mut self, question: Question) -> Option<Vec<u8>> {
        // The panic hook tells the reason. The next request can still work.
        let result = catch_unwind(AssertUnwindSafe(|| {
            let status = self.operator.status();
            self.last = Some(status.summary());
            request::answer_question(question, self.operator.instance(), &status)
        }));
        match result {
            Ok(Ok(reply)) => Some(reply),
            _ => request::write_internal_error(self.last.as_ref()?).ok(),
        }
    }
}
