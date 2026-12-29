//! The thread `variables`, the only one that uses the connection to the other process.
//!
//! The lock here is the innermost one: whoever has it only changes the state and sends a signal. The
//! thread calls the function for its notices without any lock.

use std::os::fd::{AsRawFd, RawFd};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use std::{error, fmt, io};

use tivisor_common::generation::Generation;
use tivisor_common::variables::{self, Client, Fault, Note, Progress, Reply, Request};

use crate::seccomp::{self, Allowed, Argument, SIGNAL_LEN};
use crate::virtio::Signal;

/// Whoever waits for a reply looks this often whether it still has to.
pub(super) const LOOK_INTERVAL: Duration = Duration::from_millis(20);

/// The descriptors for which the thread waits: the connection and the signal.
const FILES: u32 = 2;

/// Allows what the thread needs for the connection.
pub(crate) fn add_calls(allowed: &mut Allowed) {
    variables::add_calls(allowed, FILES);
}

/// The system calls of the thread. `signal` wakes it.
fn allowed(signal: RawFd) -> Allowed {
    let mut allowed = Allowed::common().always();
    add_calls(&mut allowed);
    let clear = [
        Argument::Is(0, signal as u32),
        Argument::LongIs(2, SIGNAL_LEN),
    ];
    allowed.add(libc::SYS_read, clear);
    allowed
}

/// Why nobody can use the variables any more.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VariablesFault {
    /// The connection to the process that keeps them.
    Connection(Fault),
    /// The process has refused to use the generation of this start. Whatever it says, it is not known
    /// whether it has changed something.
    Refused,
    /// Nobody has told the VM which generation to use ([`Machine::use_variables`]).
    ///
    /// [`Machine::use_variables`]: crate::machine::Machine::use_variables
    NotPrepared,
    /// The thread has a defect.
    Defect,
}

impl fmt::Display for VariablesFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Connection(fault) => write!(f, "{fault}"),
            Self::Refused => write!(
                f,
                "the process that keeps them has refused to begin, and may have changed them"
            ),
            Self::NotPrepared => write!(f, "TiVisor has a defect: they were not prepared"),
            Self::Defect => write!(f, "TiVisor has a defect: the thread for them has panicked"),
        }
    }
}

impl error::Error for VariablesFault {}

/// Something that the VM has to know.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notice {
    /// This is the last one. A vCPU that waits for a reply only learns it after this, so whoever gets
    /// the notice can keep all vCPUs from running first.
    Failed(VariablesFault),
    /// The process has delayed a change, because the guest makes too many.
    Delayed,
    /// The generation of this start is in use (`Variables::activate`), so the guest can run.
    Activated,
    /// The process wants to tell the user something. This comes before the notice about what it did.
    Note(Note),
}

/// Why [`Variables::call`] has no reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallError {
    /// The variables cannot be used any more.
    Failed(VariablesFault),
    /// The caller does not want the reply any more.
    Canceled,
    /// The connection has ended in the normal way, or another call has replaced this one.
    Ended,
}

impl fmt::Display for CallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Failed(fault) => write!(f, "{fault}"),
            Self::Canceled => write!(f, "nobody needs the answer any more"),
            Self::Ended => write!(f, "the connection has already ended"),
        }
    }
}

impl error::Error for CallError {}

/// How the thread has ended.
#[derive(Debug, Clone, Copy)]
enum End {
    /// After [`Reply::Finished`] or [`Reply::Refused`].
    Finished,
    /// [`Variables`] is gone.
    Unused,
    Failed(VariablesFault),
}

/// A request and who gets its reply. The channel has room for it, so the thread never waits.
#[derive(Debug)]
struct Job {
    number: u64,
    request: Request,
    limit: Option<Instant>,
    reply: SyncSender<Reply>,
}

type OnNotice = Arc<dyn Fn(Notice) + Send + Sync>;

/// Who gets the reply to the request that is in progress.
enum Receiving {
    Caller(SyncSender<Reply>),
    /// Whoever gets the notices, about [`Request::Activate`].
    Notices,
}

/// At most one job of each kind waits, however often the guest or the operator asks.
#[derive(Default)]
struct State {
    /// For the start. This comes before all others.
    activate: Option<Generation>,
    /// Of the guest.
    guest: Option<Job>,
    /// Of the VMM. This comes after the guest has got its reply.
    call: Option<Job>,
    /// How many jobs there were.
    number: u64,
    /// For the request that is in progress.
    limit: Option<Instant>,
    is_unused: bool,
    end: Option<End>,
    /// Everybody knows about the end, so there are no jobs any more.
    is_closed: bool,
    on_notice: Option<OnNotice>,
}

struct Shared {
    state: Mutex<State>,
    wake: Signal,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn notify(&self, notice: Notice) {
        let on_notice = self.lock().on_notice.clone();
        if let Some(f) = on_notice {
            f(notice);
        }
    }

    /// Nobody can ask for anything after this.
    fn end(&self, end: End) {
        let on_notice = {
            let mut state = self.lock();
            state.end = Some(end);
            state.on_notice.clone()
        };
        if let (End::Failed(fault), Some(f)) = (end, on_notice) {
            f(Notice::Failed(fault));
        }
        // Only now, because whoever waits for these replies then learns that there are none.
        let mut state = self.lock();
        state.is_closed = true;
        let jobs = (state.guest.take(), state.call.take());
        drop(state);
        drop(jobs);
    }
}

/// Ends the thread when the last user is gone.
struct Owner(Arc<Shared>);

impl Drop for Owner {
    fn drop(&mut self) {
        self.0.lock().is_unused = true;
        self.0.wake.send();
        // Nobody waits for the thread: it could need a lock of whoever drops this.
    }
}

/// The connection to the process that keeps the UEFI variables of the VM. All copies are the same one,
/// which stays the same after a reset. The connection is closed when the last copy is dropped.
#[derive(Clone)]
pub struct Variables(Arc<Owner>);

impl fmt::Debug for Variables {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Variables").finish_non_exhaustive()
    }
}

impl Variables {
    /// Creates the thread. The [`Client`] has to exist before the process restricts itself, and this
    /// comes after that.
    pub fn start(client: Client) -> io::Result<Self> {
        let shared = Arc::new(Shared {
            state: Mutex::default(),
            wake: Signal::new()?,
        });
        let for_thread = Arc::clone(&shared);
        let signal = shared.wake.as_fd().as_raw_fd();
        // The thread ends by itself.
        drop(seccomp::spawn("variables", allowed(signal), move || {
            run(&for_thread, client);
        })?);
        Ok(Self(Arc::new(Owner(shared))))
    }

    fn shared(&self) -> &Shared {
        &self.0.0
    }

    /// Calls `f` for every [`Notice`] from now on, on the thread of the variables and without a lock.
    /// If they have failed already, that is the first one, and it comes on this thread before this
    /// returns. `f` must not wait for this thread, and not for a reply, and must not keep a copy of
    /// this.
    pub fn on_notice(&self, f: impl Fn(Notice) + Send + Sync + 'static) {
        let f: OnNotice = Arc::new(f);
        let mut state = self.shared().lock();
        state.on_notice = Some(Arc::clone(&f));
        let end = state.end;
        drop(state);
        if let Some(End::Failed(fault)) = end {
            f(Notice::Failed(fault));
        }
    }

    /// Why nobody can use the variables any more.
    pub fn fault(&self) -> Option<VariablesFault> {
        match self.shared().lock().end {
            Some(End::Failed(fault)) => Some(fault),
            _ => None,
        }
    }

    /// Uses this generation, which has to be the prepared one. This does not wait:
    /// [`Notice::Activated`] tells that the guest can run, and otherwise there is
    /// [`Notice::Failed`]. If the connection has ended already, the result is why, and there may be no
    /// notice.
    pub(crate) fn activate(&self, generation: Generation) -> Result<(), VariablesFault> {
        let shared = self.shared();
        let mut state = shared.lock();
        match state.end {
            Some(End::Failed(fault)) => return Err(fault),
            Some(_) => return Err(VariablesFault::Connection(Fault::Closed)),
            None => {}
        }
        state.activate = Some(generation);
        shared.wake.send();
        Ok(())
    }

    /// Sends a request of the guest. The result is disconnected if there will be no reply.
    pub(super) fn ask(&self, request: Request) -> Receiver<Reply> {
        let (_, reply) = self.add(request, None, |state| &mut state.guest);
        reply
    }

    /// Sends a request of the VMM and waits for the reply. That is after the reply to a request of
    /// the guest that is in progress. One that has not begun is given up: only a VM that has gone
    /// leaves one.
    ///
    /// The process has until `limit` for both, if that is earlier than usual, and has failed after
    /// that. `is_canceled` is called again and again, and ends only the wait. A request that has not
    /// begun is then not sent.
    pub fn call(
        &self,
        request: Request,
        limit: Option<Instant>,
        is_canceled: impl Fn() -> bool,
    ) -> Result<Reply, CallError> {
        let (number, reply) = self.add(request, limit, |state| {
            state.guest = None;
            if let Some(limit) = limit {
                // The thread can still have to look at an earlier one.
                state.limit = Some(state.limit.map_or(limit, |other| other.min(limit)));
            }
            &mut state.call
        });
        loop {
            match reply.recv_timeout(LOOK_INTERVAL) {
                Ok(reply) => return Ok(reply),
                Err(RecvTimeoutError::Timeout) if is_canceled() => {
                    let mut state = self.shared().lock();
                    drop(state.call.take_if(|job| job.number == number));
                    return Err(CallError::Canceled);
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(self.fault().map_or(CallError::Ended, CallError::Failed));
                }
            }
        }
    }

    /// A job that has not begun is replaced.
    fn add(
        &self,
        request: Request,
        limit: Option<Instant>,
        place: impl FnOnce(&mut State) -> &mut Option<Job>,
    ) -> (u64, Receiver<Reply>) {
        let (sender, reply) = sync_channel(1);
        let shared = self.shared();
        let mut state = shared.lock();
        state.number += 1;
        let number = state.number;
        // Between the end and the notice, it has to wait for the notice like the earlier ones.
        if !state.is_closed {
            *place(&mut state) = Some(Job {
                number,
                request,
                limit,
                reply: sender,
            });
            shared.wake.send();
        }
        (number, reply)
    }
}

/// The thread.
fn run(shared: &Shared, mut client: Client) {
    // Kept until everybody knows about a fault.
    let mut current = None;
    let result = catch_unwind(AssertUnwindSafe(|| {
        handle_jobs(shared, &mut client, &mut current)
    }));
    // Closes the connection.
    drop(client);
    shared.end(match result {
        Ok(Ok(end)) => end,
        Ok(Err(fault)) => End::Failed(VariablesFault::Connection(fault)),
        Err(_) => End::Failed(VariablesFault::Defect),
    });
    drop(current);
}

/// Also looks at the connection while there is nothing to do, to notice its end.
fn handle_jobs(
    shared: &Shared,
    client: &mut Client,
    current: &mut Option<Receiving>,
) -> Result<End, Fault> {
    loop {
        // First, so that whatever comes after this wakes the thread.
        shared.wake.clear();
        let (job, activate, limit) = {
            let mut state = shared.lock();
            if state.is_unused {
                return Ok(End::Unused);
            }
            let limit = state.limit.take();
            if let Some(limit) = limit {
                client.limit_to(limit);
            }
            let activate = state.activate.take_if(|_| current.is_none());
            let job = match (&current, &activate) {
                (None, None) => state.guest.take().or_else(|| state.call.take()),
                _ => None,
            };
            (job, activate, limit)
        };
        if let Some(generation) = activate {
            *current = Some(Receiving::Notices);
            // The limit of a call that already waits for this.
            client.start(Request::Activate(generation), limit)?;
        } else if let Some(job) = job {
            *current = Some(Receiving::Caller(job.reply));
            client.start(job.request, job.limit)?;
        }
        match client.proceed()? {
            Progress::Waiting => wait(client, &shared.wake)?,
            Progress::Saving { was_delayed: false } => {}
            Progress::Saving { was_delayed: true } => shared.notify(Notice::Delayed),
            Progress::Reply(reply) => {
                let is_last = matches!(reply, Reply::Refused(_) | Reply::Finished(_));
                match current.take() {
                    Some(Receiving::Caller(receiver)) => {
                        // Nobody needs it any more if the VM ends.
                        let _ = receiver.send(reply);
                    }
                    Some(Receiving::Notices) => {
                        let (note, is_active) = match reply {
                            Reply::Activated { note } => (note, true),
                            Reply::Refused(refusal) => (refusal.note, false),
                            _ => return Ok(End::Failed(VariablesFault::Defect)),
                        };
                        if !note.is_empty() {
                            shared.notify(Notice::Note(note));
                        }
                        if !is_active {
                            return Ok(End::Failed(VariablesFault::Refused));
                        }
                        shared.notify(Notice::Activated);
                    }
                    None => {}
                }
                if is_last {
                    return Ok(End::Finished);
                }
            }
        }
    }
}

/// Waits for the connection, the signal or the end of the time.
fn wait(client: &Client, signal: &Signal) -> Result<(), Fault> {
    let entry = |fd, events| libc::pollfd {
        fd,
        events,
        revents: 0,
    };
    let mut entries = [
        entry(client.descriptor().ok_or(Fault::Closed)?, client.events()),
        entry(signal.as_fd().as_raw_fd(), libc::POLLIN),
    ];
    let timeout = client.deadline().map_or(-1, |deadline| {
        let left = deadline.saturating_duration_since(Instant::now());
        // Not less, or this would be called again and again in the last millisecond.
        i32::try_from(left.as_millis() + 1).unwrap_or(i32::MAX)
    });
    // SAFETY: the entries are valid for the call.
    if unsafe { libc::poll(entries.as_mut_ptr(), FILES.into(), timeout) } < 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EINTR) {
            return Err(error.into());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lists;

    #[test]
    fn the_list_is_known() {
        lists::check("variables", &allowed(7), &[(7, "WAKE")]);
    }

    /// The peer needs a socket, which Miri does not have.
    #[cfg(not(miri))]
    mod activation {
        use std::sync::mpsc::channel;

        use tivisor_common::variables::{Outcome, Refusal, Timeouts};

        use super::*;
        use crate::uefi_variables::tests::peer::{Service, Step, Usual, pair};
        use crate::uefi_variables::tests::prepare;

        const LONG: Duration = Duration::from_secs(60);

        fn started(
            activate: impl Fn(Reply) -> Vec<Step> + Send + 'static,
        ) -> (Variables, Generation, Receiver<Notice>, Service) {
            let (ours, theirs) = pair();
            let mut usual = Usual::default();
            let service = Service::start(theirs, false, move |request, _| {
                let reply = usual.answer(request);
                match request {
                    Request::Activate(_) => activate(reply),
                    _ => vec![Step::Reply(reply)],
                }
            });
            let variables = Variables::start(Client::new(ours, Timeouts::USUAL).unwrap()).unwrap();
            let generation = prepare(&variables);
            let (sender, notices) = channel();
            variables.on_notice(move |notice| {
                let _ = sender.send(notice);
            });
            (variables, generation, notices, service)
        }

        #[test]
        fn the_note_comes_before_what_it_is_about() {
            for is_refused in [false, true] {
                let (variables, generation, notices, service) = started(move |_| {
                    let note = Note::new("text");
                    let outcome = Outcome::Unknown;
                    vec![Step::Reply(match is_refused {
                        true => Reply::Refused(Refusal { outcome, note }),
                        false => Reply::Activated { note },
                    })]
                });
                variables.activate(generation).unwrap();
                let next = || notices.recv_timeout(LONG).unwrap();
                assert_eq!(next(), Notice::Note(Note::new("text")));
                let expected = match is_refused {
                    true => Notice::Failed(VariablesFault::Refused),
                    false => Notice::Activated,
                };
                assert_eq!(next(), expected);
                drop(variables);
                service.end();
            }
        }

        /// The thread finds both at the same time. The limit of the later one also counts for the first.
        #[test]
        fn a_call_waits_for_the_activation_and_limits_it() {
            for is_answered in [true, false] {
                let (variables, generation, notices, service) = started(move |reply| {
                    is_answered
                        .then_some(Step::Reply(reply))
                        .into_iter()
                        .collect()
                });
                let limit = Duration::from_secs(if is_answered { 60 } else { 1 });
                let start = Instant::now();
                let (sender, reply) = sync_channel(1);
                {
                    let mut state = variables.shared().lock();
                    state.activate = Some(generation);
                    state.limit = Some(start + limit);
                    state.call = Some(Job {
                        number: u64::MAX,
                        request: Request::Finish,
                        limit: Some(start + limit),
                        reply: sender,
                    });
                }
                variables.shared().wake.send();
                let notice = notices.recv_timeout(LONG).unwrap();
                if is_answered {
                    assert_eq!(notice, Notice::Activated);
                    let reply = reply.recv_timeout(LONG).unwrap();
                    assert!(matches!(reply, Reply::Finished(_)));
                } else {
                    let fault = VariablesFault::Connection(Fault::TimedOut);
                    assert_eq!(notice, Notice::Failed(fault));
                    // Without the limit, it has 15 seconds.
                    assert!(start.elapsed() < Duration::from_secs(10));
                    assert!(reply.recv_timeout(LONG).is_err());
                }
                drop(variables);
                let requests = service.end().1;
                assert!(matches!(
                    requests[2..],
                    [Request::Activate(_), Request::Finish] | [Request::Activate(_)]
                ));
            }
        }
    }
}
