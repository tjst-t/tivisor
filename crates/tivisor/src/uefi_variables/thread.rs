//! The thread `variables`, the only one that uses the connection to the other process.
//!
//! The lock here is the innermost one: whoever has it only changes the state and sends a signal. The
//! thread calls the function for its notices without any lock.
//!
//! With a connection to `tivisor-variables keep`, the thread goes on after a fault, and can get another
//! process for the variables ([`Variables::renew`]). Nobody else uses that connection.

use std::os::fd::{AsRawFd, RawFd};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use std::{error, fmt, io};

use tivisor_common::generation::Generation;
use tivisor_common::variables::restart::{self, Restart, RestartClient};
use tivisor_common::variables::{self, Client, Fault, Note, Progress, Reply, Request, Timeouts};

use crate::seccomp::{self, Allowed, Argument, SIGNAL_LEN};
use crate::virtio::Signal;

/// Whoever waits for a reply looks this often whether it still has to.
pub(super) const LOOK_INTERVAL: Duration = Duration::from_millis(20);

/// The descriptors for which the thread waits: one connection and the signal. With the other connection,
/// there is one more.
const FILES: u32 = 2;

/// Allows what the thread needs for its connections.
pub(crate) fn add_calls(allowed: &mut Allowed, can_renew: bool) {
    variables::add_calls(allowed, FILES);
    if can_renew {
        allowed.add(libc::SYS_poll, [Argument::LongIs(1, FILES + 1)]);
        restart::add_client_calls(allowed);
    }
}

/// The system calls of the thread. `signal` wakes it.
fn allowed(signal: RawFd, can_renew: bool) -> Allowed {
    let mut allowed = Allowed::common().always();
    add_calls(&mut allowed, can_renew);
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
    /// The last process has failed, and there is no new one.
    NotRenewed(RenewError),
    /// The last process has failed, and the new one could not be prepared. Whoever has tried it has told
    /// why ([`Machine::renew_variables_with`]).
    ///
    /// [`Machine::renew_variables_with`]: crate::machine::Machine::renew_variables_with
    NotReopened,
    /// The last process has failed, and then the connection to the new one, before it could use the
    /// variables.
    NewConnection(Fault),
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
            Self::NotRenewed(error) => {
                write!(
                    f,
                    "the process for them has failed, and there is no new one: {error}"
                )
            }
            Self::NewConnection(fault) => write!(
                f,
                "the process for them has failed, and then the new one too: {fault}"
            ),
            Self::NotReopened => write!(
                f,
                "the process for them has failed, and a new one could not be prepared"
            ),
        }
    }
}

impl error::Error for VariablesFault {}

/// Something that the VM has to know.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notice {
    /// This is the last one of this connection. A vCPU that waits for a reply only learns it after
    /// this, so whoever gets the notice can keep all vCPUs from running first.
    Failed {
        fault: VariablesFault,
        /// See [`Variables::connection`].
        connection: u64,
    },
    /// From now on, [`Variables::renew`] does not work, although it did. If that is because of the same
    /// reason as a fault, this comes first.
    NotRenewable,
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

/// Why there is no new connection ([`Variables::renew`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenewError {
    /// The last one has not failed, or nobody can start another process.
    NotPossible,
    /// Something is wrong with `tivisor-variables keep`.
    Connection(Fault),
    /// It has started too many.
    NoneLeft,
    /// It does not know whether the earlier process has ended.
    NotEnded,
    /// The host could not create another process.
    NotStarted,
    /// What it has sent cannot be used.
    WrongSocket,
    /// The caller does not want it any more.
    Canceled,
}

impl fmt::Display for RenewError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotPossible => write!(f, "nobody can start another process for them"),
            Self::Connection(fault) => write!(f, "tivisor-variables keep: {fault}"),
            Self::NoneLeft => write!(
                f,
                "tivisor-variables keep has started as many processes as it may"
            ),
            Self::NotEnded => write!(
                f,
                "tivisor-variables keep does not know whether the earlier process has ended"
            ),
            Self::NotStarted => write!(f, "tivisor-variables keep could not start another process"),
            Self::WrongSocket => write!(
                f,
                "tivisor-variables keep has sent something else than a connection"
            ),
            Self::Canceled => write!(f, "nobody needs the new connection any more"),
        }
    }
}

impl error::Error for RenewError {}

/// How a connection has ended.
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

/// Whoever waits for a new connection. The channel has room for the result.
#[derive(Debug)]
struct Renewal {
    number: u64,
    limit: Instant,
    result: SyncSender<Result<u64, RenewError>>,
}

/// Whether a new connection is possible.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Restarts {
    /// It never was.
    #[default]
    None,
    Possible,
    /// Not any more.
    Gone,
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
    /// How many new connections there were.
    renewed: u64,
    restarts: Restarts,
    renewal: Option<Renewal>,
    /// Of the current connection.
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

    /// Nobody can ask for anything after this, unless there is a new connection.
    fn end(&self, end: End) {
        let on_notice = {
            let mut state = self.lock();
            state.end = Some(end);
            state.on_notice.clone().zip(Some(state.connection()))
        };
        if let (End::Failed(fault), Some((f, connection))) = (end, on_notice) {
            f(Notice::Failed { fault, connection });
        }
        // Only now, because whoever waits for these replies then learns that there are none.
        let mut state = self.lock();
        state.is_closed = true;
        let jobs = (state.guest.take(), state.call.take());
        drop(state);
        drop(jobs);
    }

    /// No new connection is possible after this. `error` is for whoever waits for one.
    fn lose_restarts(&self, error: RenewError) {
        self.forget_restarts();
        self.refuse_renewal(error);
    }

    /// The same, but whoever waits can still get one.
    fn forget_restarts(&self) {
        let mut state = self.lock();
        if state.restarts != Restarts::Possible {
            return;
        }
        state.restarts = Restarts::Gone;
        drop(state);
        self.notify(Notice::NotRenewable);
    }

    fn refuse_renewal(&self, error: RenewError) {
        let renewal = self.lock().renewal.take();
        if let Some(renewal) = renewal {
            let _ = renewal.result.send(Err(error));
        }
    }

    /// The signal, for [`poll`].
    fn entry(&self) -> (RawFd, libc::c_short) {
        (self.wake.as_fd().as_raw_fd(), libc::POLLIN)
    }

    /// Everybody can use the new connection from now on. Returns false if nobody has waited for it.
    fn begin_again(&self) -> bool {
        let mut state = self.lock();
        let Some(renewal) = state.renewal.take() else {
            return false;
        };
        state.renewed += 1;
        // There are no jobs, because nobody could add one.
        state.activate = None;
        state.limit = None;
        state.end = None;
        state.is_closed = false;
        let connection = state.connection();
        drop(state);
        let _ = renewal.result.send(Ok(connection));
        true
    }
}

impl State {
    /// See [`Variables::connection`].
    fn connection(&self) -> u64 {
        self.renewed + 1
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
/// which stays the same after a reset, unless it has failed ([`Self::renew`]). It is closed when the last
/// copy is dropped.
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
        Self::start_with(client, None)
    }

    /// The same with a way to get a new connection after a fault.
    ///
    /// The thread closes `restarts` when the last copy of this is dropped, or earlier if no new connection
    /// is possible any more. `keep` takes that for the end of the VMM, and kills the process for the
    /// variables some time later. So a VMM that goes on after that keeps a copy of the socket until it ends.
    pub fn start_with(client: Client, restarts: Option<RestartClient>) -> io::Result<Self> {
        let can_renew = restarts.is_some();
        let state = State {
            restarts: match can_renew {
                true => Restarts::Possible,
                false => Restarts::None,
            },
            ..State::default()
        };
        let shared = Arc::new(Shared {
            state: Mutex::new(state),
            wake: Signal::new()?,
        });
        let for_thread = Arc::clone(&shared);
        let signal = shared.wake.as_fd().as_raw_fd();
        // The thread ends by itself.
        drop(seccomp::spawn(
            "variables",
            allowed(signal, can_renew),
            move || run(&for_thread, client, restarts),
        )?);
        Ok(Self(Arc::new(Owner(shared))))
    }

    fn shared(&self) -> &Shared {
        &self.0.0
    }

    /// Calls `f` for every [`Notice`] from now on, on the thread of the variables and without a lock.
    /// If they have failed already, or cannot be renewed any more, that is the first one, and it comes on
    /// this thread before this returns. `f` must not wait for this thread, and not for a reply, and must not keep a copy of
    /// this.
    pub fn on_notice(&self, f: impl Fn(Notice) + Send + Sync + 'static) {
        let f: OnNotice = Arc::new(f);
        let mut state = self.shared().lock();
        state.on_notice = Some(Arc::clone(&f));
        let (end, connection) = (state.end, state.connection());
        let is_gone = state.restarts == Restarts::Gone;
        drop(state);
        if is_gone {
            f(Notice::NotRenewable);
        }
        if let Some(End::Failed(fault)) = end {
            f(Notice::Failed { fault, connection });
        }
    }

    /// The number of the current connection, from 1. Each new one has the next number.
    pub fn connection(&self) -> u64 {
        self.shared().lock().connection()
    }

    /// Whether [`Self::renew`] can work after a fault. This can change at any time, see
    /// [`Notice::NotRenewable`].
    pub fn can_renew(&self) -> bool {
        self.shared().lock().restarts == Restarts::Possible
    }

    /// Gets another process for the variables after a fault, and returns the number of the new connection.
    /// It is like the first one: [`Request::Hello`] comes next. Meanwhile, [`Self::fault`] does not
    /// change.
    ///
    /// `limit` is for the process that starts the other one. After that, it is not used again.
    /// `is_canceled` is called again and again. If nobody waits any more, a connection that arrives later
    /// is closed.
    pub fn renew(&self, limit: Instant, is_canceled: impl Fn() -> bool) -> Result<u64, RenewError> {
        let (sender, result) = sync_channel(1);
        let shared = self.shared();
        let number = {
            let mut state = shared.lock();
            let has_failed = matches!(state.end, Some(End::Failed(_)));
            if !has_failed || state.restarts != Restarts::Possible {
                return Err(RenewError::NotPossible);
            }
            state.number += 1;
            state.renewal = Some(Renewal {
                number: state.number,
                limit,
                result: sender,
            });
            state.number
        };
        shared.wake.send();
        loop {
            match result.recv_timeout(LOOK_INTERVAL) {
                Ok(result) => return result,
                Err(RecvTimeoutError::Timeout) if is_canceled() => {
                    let mut state = shared.lock();
                    let is_this = |renewal: &mut Renewal| renewal.number == number;
                    // Otherwise there is a result by now.
                    if state.renewal.take_if(is_this).is_some() {
                        return Err(RenewError::Canceled);
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                // Another one has taken its place.
                Err(RecvTimeoutError::Disconnected) => return Err(RenewError::Canceled),
            }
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

    /// Sends a request of the guest. The result is disconnected if there will be no reply. That is also
    /// so if this is not the current [`Self::connection`]: another VM uses that.
    pub(super) fn ask(&self, request: Request, connection: u64) -> Receiver<Reply> {
        let (_, reply) = self.add(request, None, Some(connection), |state| &mut state.guest);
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
        let (number, reply) = self.add(request, limit, None, |state| {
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
        connection: Option<u64>,
        place: impl FnOnce(&mut State) -> &mut Option<Job>,
    ) -> (u64, Receiver<Reply>) {
        let (sender, reply) = sync_channel(1);
        let shared = self.shared();
        let mut state = shared.lock();
        state.number += 1;
        let number = state.number;
        // Between the end and the notice, it has to wait for the notice like the earlier ones.
        let is_current = connection.is_none_or(|connection| connection == state.connection());
        if !state.is_closed && is_current {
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
fn run(shared: &Shared, mut client: Client, restarts: Option<RestartClient>) {
    let mut restarts = Restarter {
        shared,
        client: restarts,
        is_asked: false,
    };
    loop {
        let timeouts = client.timeouts();
        // Kept until everybody knows about a fault.
        let mut current = None;
        let result = catch_unwind(AssertUnwindSafe(|| {
            handle_jobs(shared, &mut client, &mut current, &mut restarts)
        }));
        // Closes the connection.
        drop(client);
        let end = match result {
            Ok(Ok(end)) => end,
            Ok(Err(fault)) => End::Failed(VariablesFault::Connection(fault)),
            Err(_) => End::Failed(VariablesFault::Defect),
        };
        match end {
            // Nobody knows what this thread would do next.
            End::Failed(VariablesFault::Defect) => restarts.lose(RenewError::NotPossible),
            // Both processes may have ended together.
            End::Failed(_) => restarts.look(),
            End::Finished | End::Unused => {}
        }
        shared.end(end);
        drop(current);
        if !matches!(end, End::Failed(_)) {
            return;
        }
        let renewed = catch_unwind(AssertUnwindSafe(|| restarts.wait_for_renewal(timeouts)));
        match renewed {
            Ok(Some(new)) => client = new,
            Ok(None) => return,
            Err(_) => return restarts.lose(RenewError::NotPossible),
        }
    }
}

/// The connection to `keep`.
struct Restarter<'a> {
    shared: &'a Shared,
    /// `None` if there is none, or if it cannot be used any more.
    client: Option<RestartClient>,
    /// The answer to a request is not there. At most one request is ever on its way.
    is_asked: bool,
}

impl Restarter<'_> {
    fn lose(&mut self, error: RenewError) {
        self.client = None;
        self.shared.lose_restarts(error);
    }

    /// For `poll`, which ignores a negative one.
    fn descriptor(&self) -> RawFd {
        let client = self.client.as_ref();
        client.and_then(RestartClient::descriptor).unwrap_or(-1)
    }

    /// Finds out whether `keep` has ended while the variables are in use.
    fn look(&mut self) {
        if let Some(Err(fault)) = self.client.as_mut().map(RestartClient::receive) {
            self.lose(RenewError::Connection(fault));
        }
    }

    /// Waits until somebody wants a new connection, and gets it. `None` if the thread has to end.
    fn wait_for_renewal(&mut self, timeouts: Timeouts) -> Option<Client> {
        while self.client.is_some() {
            // First, so that whatever comes after this wakes the thread.
            self.shared.wake.clear();
            let limit = {
                let state = self.shared.lock();
                if state.is_unused {
                    return None;
                }
                state.renewal.as_ref().map(|renewal| renewal.limit)
            };
            let result = match self.proceed(limit, timeouts) {
                Ok(Some(client)) if self.shared.begin_again() => return Some(client),
                // Nobody waits for it any more. Closing it ends the new process.
                Ok(Some(_)) => Ok(()),
                Ok(None) => self.wait(limit),
                Err(fault) => Err(fault),
            };
            if let Err(fault) = result {
                self.lose(RenewError::Connection(fault));
            }
        }
        None
    }

    /// Does what is possible now. `limit` is that of whoever waits for a new connection.
    fn proceed(
        &mut self,
        limit: Option<Instant>,
        timeouts: Timeouts,
    ) -> Result<Option<Client>, Fault> {
        let Some(client) = &mut self.client else {
            return Ok(None);
        };
        // Something that is there counts, also if this looks only after the limit.
        let is_late = limit.is_some_and(|limit| Instant::now() >= limit);
        let Some(answer) = client.receive()? else {
            if is_late {
                return Err(Fault::TimedOut);
            }
            if limit.is_some() && !self.is_asked {
                client.ask()?;
                self.is_asked = true;
            }
            return Ok(None);
        };
        self.is_asked = false;
        let result = match answer.result {
            Restart::Started(socket) => {
                Client::for_received(socket, timeouts).map_err(|_| RenewError::WrongSocket)
            }
            Restart::NoneLeft => Err(RenewError::NoneLeft),
            Restart::NotEnded => Err(RenewError::NotEnded),
            Restart::NotStarted => Err(RenewError::NotStarted),
        };
        let is_last = answer.left == 0 || matches!(result, Err(RenewError::NoneLeft));
        if is_last {
            self.client = None;
            self.shared.forget_restarts();
        }
        match result {
            Ok(client) => Ok(Some(client)),
            Err(error) => {
                self.shared.refuse_renewal(error);
                Ok(None)
            }
        }
    }

    /// Waits for an answer, the signal or the limit.
    fn wait(&self, limit: Option<Instant>) -> Result<(), Fault> {
        let keep = self.descriptor();
        poll([(keep, libc::POLLIN), self.shared.entry(), (-1, 0)], limit)?;
        Ok(())
    }
}

/// Also looks at the connection while there is nothing to do, to notice its end.
fn handle_jobs(
    shared: &Shared,
    client: &mut Client,
    current: &mut Option<Receiving>,
    restarts: &mut Restarter,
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
            Progress::Waiting => {
                let connection = client.descriptor().ok_or(Fault::Closed)?;
                let connection = (connection, client.events());
                let keep = (restarts.descriptor(), libc::POLLIN);
                if poll([connection, shared.entry(), keep], client.deadline())? {
                    restarts.look();
                }
            }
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

/// Waits for one of the descriptors or the end of the time. A negative one is ignored. Returns whether
/// something happens at the last one.
fn poll(files: [(RawFd, libc::c_short); 3], deadline: Option<Instant>) -> Result<bool, Fault> {
    let mut entries = files.map(|(fd, events)| libc::pollfd {
        fd,
        events,
        revents: 0,
    });
    let timeout = deadline.map_or(-1, |deadline| {
        let left = deadline.saturating_duration_since(Instant::now());
        // Not less, or this would be called again and again in the last millisecond.
        i32::try_from(left.as_millis() + 1).unwrap_or(i32::MAX)
    });
    // Not more than necessary: a thread that never had a third one may only wait for two.
    let count = if files[2].0 < 0 { FILES } else { FILES + 1 };
    // SAFETY: the entries are valid for the call.
    if unsafe { libc::poll(entries.as_mut_ptr(), count.into(), timeout) } < 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EINTR) {
            return Err(error.into());
        }
    }
    Ok(entries[2].revents != 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lists;

    #[test]
    fn the_list_is_known() {
        lists::check("variables", &allowed(7, false), &[(7, "WAKE")]);
        let renewing = allowed(7, true);
        lists::check("variables with keep", &renewing, &[(7, "WAKE")]);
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

        fn failed(fault: VariablesFault) -> Notice {
            Notice::Failed {
                fault,
                connection: 1,
            }
        }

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
                    true => failed(VariablesFault::Refused),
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
                    assert_eq!(notice, failed(fault));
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
