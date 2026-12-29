//! The thread that serves all connections.

use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixListener;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};
use std::{fmt, io, mem, ptr};

use super::connection::{Connection, Limits, Next, ROOM_PAUSE, SEND_FLAGS, Shared, is_temporary};
use super::console;
use super::control::{Answered, Asking, Reply};
use super::descriptors::Closer;
use super::rate::Rate;
use super::request::{self, Question};
use super::save;
use super::socket::BACKLOG;
use super::status::Operator;
use super::stream::{Closing, PEEK_FLAGS, RECEIVE_FLAGS, Stream};
use crate::seccomp::{self, Allowed, Argument, SIGNAL_LEN};
use crate::virtio::Signal;

/// How many connections there can be at the same time.
pub(super) const MAX_CONNECTIONS: usize = 16;
/// How many of these can last until the VM ends ([`Question::is_lasting`]). The others are always
/// left for short requests. Otherwise forgotten subscribers could prevent that an operator ends the
/// VM.
pub(super) const MAX_LASTING: usize = 12;
/// How long no connection is accepted after the host could not create one, for example because
/// the process has too many descriptors. The next attempt would only fail again.
const PAUSE: Duration = Duration::from_secs(1);

/// Flags of `accept4`. No other program inherits a connection, and nothing waits for a client.
const ACCEPT_FLAGS: libc::c_int = libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK;
const ACCEPTED: Argument = Argument::Is(3, ACCEPT_FLAGS as u32);

/// The system calls of the thread, besides those that all threads need.
///
/// `sendmsg` is not among them, because it could give the other descriptors of the process, such
/// as the disks, to a client.
pub(super) fn allowed(
    listener: &impl AsRawFd,
    epoll: &impl AsRawFd,
    wake: &impl AsRawFd,
) -> Allowed {
    // A client may be as dangerous as a guest.
    let mut allowed = Allowed::common().always();
    allowed.add_for_file(libc::SYS_epoll_wait, epoll.as_raw_fd());
    allowed.add_for_file(libc::SYS_epoll_ctl, epoll.as_raw_fd());
    let listener = Argument::Is(0, listener.as_raw_fd() as u32);
    allowed.add(libc::SYS_accept4, [listener, ACCEPTED]);
    add_transfers(&mut allowed);
    // Clears a signal.
    let wake = Argument::Is(0, wake.as_raw_fd() as u32);
    allowed.add(libc::SYS_read, [wake, Argument::LongIs(2, SIGNAL_LEN)]);
    allowed
}

/// Allows what the thread does with a connection.
fn add_transfers(allowed: &mut Allowed) {
    let peer = [
        Argument::Is(1, libc::SOL_SOCKET as u32),
        Argument::Is(2, libc::SO_PEERCRED as u32),
    ];
    allowed.add(libc::SYS_getsockopt, peer);
    let in_line = [
        Argument::Is(1, libc::SOL_SOCKET as u32),
        Argument::Is(2, libc::SO_OOBINLINE as u32),
    ];
    allowed.add(libc::SYS_setsockopt, in_line);
    for flags in [RECEIVE_FLAGS, PEEK_FLAGS] {
        allowed.add(libc::SYS_recvmsg, [Argument::Is(2, flags as u32)]);
    }
    let both = Argument::Is(1, libc::SHUT_RDWR as u32);
    allowed.add(libc::SYS_shutdown, [both]);
    let without_address = [Argument::Is(3, SEND_FLAGS as u32), Argument::LongIs(4, 0)];
    allowed.add(libc::SYS_sendto, without_address);
}

/// Adds what the threads need to the list of the process, which has the other calls already.
pub(crate) fn add_calls(allowed: &mut Allowed) {
    allowed.add(libc::SYS_accept4, [ACCEPTED]);
    add_transfers(allowed);
    save::add_calls(allowed);
}

/// Serves the clients until it is dropped.
///
/// The drop only asks the thread to end. It does not wait, because a client could delay that.
pub struct Server {
    closing: Arc<AtomicBool>,
    replies: Replies,
}

/// Lets the process end without losing replies and events.
#[derive(Clone)]
pub struct Replies {
    awaiting: Sender<Awaiting>,
    wake: Signal,
}

impl fmt::Debug for Replies {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Replies").finish_non_exhaustive()
    }
}

impl Replies {
    /// Waits until the replies to all requests that the server has begun are sent, but not longer
    /// than `timeout`. If the last event has come ([`Events::add_end`]), this includes that all
    /// subscribers get it. The server continues to serve its clients, but nobody waits for later
    /// requests.
    ///
    /// [`Events::add_end`]: super::Events::add_end
    pub fn finish(&self, timeout: Duration) {
        let _ = self.when_sent().recv_timeout(timeout);
    }

    /// Asks for the end of that wait: it is when nobody can send to the receiver any more.
    pub(super) fn when_sent(&self) -> Receiver<()> {
        let (awaiting, is_done) = mpsc::channel();
        // If the thread has ended already, or ends now, it drops this.
        if self.awaiting.send(Awaiting(awaiting)).is_ok() {
            self.wake.send();
        }
        is_done
    }
}

/// Somebody waits until this is dropped.
struct Awaiting(#[expect(dead_code, reason = "only its end matters")] Sender<()>);

impl fmt::Debug for Server {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Server").finish_non_exhaustive()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.closing.store(true, Ordering::Release);
        self.replies.wake.send();
    }
}

impl Server {
    /// For the end of the process.
    pub fn replies(&self) -> Replies {
        self.replies.clone()
    }

    /// Accepts connections of this user, of root and of `other` on a socket that already listens.
    ///
    /// `on_failure` is called on the thread of the server if that cannot continue because of a
    /// defect. The socket and all connections are closed then. It must not make system calls
    /// that the thread may not make.
    pub fn start(
        listener: UnixListener,
        operator: impl Operator + Send + Sync + 'static,
        other: Option<libc::uid_t>,
        on_failure: impl FnOnce() + Send + 'static,
    ) -> io::Result<Self> {
        // SAFETY: the call has no memory operand and cannot fail.
        let user = unsafe { libc::geteuid() };
        let operator = Arc::new(operator);
        let answer = request::answer;
        Self::start_with(
            listener,
            Users { this: user, other },
            Limits::DEFAULT,
            answer,
            operator,
            Closer::new()?,
            on_failure,
        )
    }

    /// As `start`, but for other users, and with other limits and answers.
    pub(super) fn start_with(
        listener: UnixListener,
        users: Users,
        limits: Limits,
        answer: fn(&[u8], usize) -> request::Answer,
        operator: Arc<dyn Operator + Send + Sync>,
        closer: Closer,
        on_failure: impl FnOnce() + Send + 'static,
    ) -> io::Result<Self> {
        // The connection can be gone when `accept4` is called.
        listener.set_nonblocking(true)?;
        // It listens already. This only sets the number of those that can wait, in case that
        // whoever created the socket has chosen another one.
        // SAFETY: the call has no memory operand.
        if unsafe { libc::listen(listener.as_raw_fd(), BACKLOG) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let now = Instant::now();
        let closing = Arc::new(AtomicBool::new(false));
        let wake = Signal::new()?;
        let events = operator.events().clone();
        events.wake(wake.clone());
        let epoll = Epoll::new()?;
        epoll.change(wake.as_fd(), WAKE, 0, libc::EPOLLIN as u32)?;
        let (awaiting, awaited) = mpsc::channel();
        let serving = Serving {
            closing: Arc::clone(&closing),
            awaited,
            _console: operator.console().start(wake.clone())?,
            asking: Asking::start(operator, wake.clone())?,
            wake: wake.clone(),
            users,
            clients: [const { None }; MAX_CONNECTIONS],
            accepts: Accepts::At(now),
            shared: Shared {
                rate: Rate::new(limits.all_requests, limits.all_requests, now),
                closer,
                limits,
                answer,
                events,
            },
            listener,
            epoll,
        };
        let (listener, epoll) = (&serving.listener, &serving.epoll.0);
        seccomp::spawn("api", allowed(listener, epoll, &wake.as_fd()), move || {
            // The panic hook tells the reason. Everything is closed when the closure ends.
            if catch_unwind(AssertUnwindSafe(move || serving.run())).is_err() {
                on_failure();
            }
        })?;
        let replies = Replies { awaiting, wake };
        Ok(Self { closing, replies })
    }
}

struct Epoll(OwnedFd);

/// Only that the client has gone. This is always reported for a file that is there at all.
const GONE: u32 = libc::EPOLLHUP as u32;

/// Identify what is not a connection.
const WAKE: u64 = u64::MAX;
const LISTENER: u64 = u64::MAX - 1;

impl Epoll {
    fn new() -> io::Result<Self> {
        // SAFETY: the call has no memory operand.
        let fd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` was just created and has no other owner.
        Ok(Self(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    /// Changes the events of a file from `old` to `new`. Without any, the file is removed,
    /// because the end of a connection is reported even if nobody asked for it.
    fn change(&self, file: BorrowedFd<'_>, id: u64, old: u32, new: u32) -> io::Result<()> {
        let operation = match (old, new) {
            _ if old == new => return Ok(()),
            (0, _) => libc::EPOLL_CTL_ADD,
            (_, 0) => libc::EPOLL_CTL_DEL,
            _ => libc::EPOLL_CTL_MOD,
        };
        let mut event = libc::epoll_event {
            events: new,
            u64: id,
        };
        let (epoll, file) = (self.0.as_raw_fd(), file.as_raw_fd());
        // SAFETY: both descriptors are open, and the kernel only reads `event`.
        match unsafe { libc::epoll_ctl(epoll, operation, file, &mut event) } {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    }

    /// Waits for events, but not longer than `timeout`. Returns whom they are for, and whether that
    /// client has gone.
    fn wait(&self, timeout: Option<Duration>) -> impl Iterator<Item = (u64, bool)> + use<> {
        // Also for the listener and the signal.
        let mut events = [libc::epoll_event { events: 0, u64: 0 }; MAX_CONNECTIONS + 2];
        // SAFETY: the buffer is valid for the given number of events.
        let count = unsafe {
            libc::epoll_wait(
                self.0.as_raw_fd(),
                events.as_mut_ptr(),
                events.len() as libc::c_int,
                milliseconds(timeout),
            )
        };
        // The only error is an interruption by a signal of the process.
        events
            .into_iter()
            .take(count.max(0) as usize)
            .map(|e| (e.u64, e.events & GONE != 0))
    }
}

/// The time for `epoll_wait`, rounded up. Otherwise that would return too early again and again.
/// -1 is without an end.
pub(super) fn milliseconds(timeout: Option<Duration>) -> libc::c_int {
    timeout.map_or(-1, |timeout| {
        let ms = timeout.as_nanos().div_ceil(1_000_000);
        ms.try_into().unwrap_or(libc::c_int::MAX)
    })
}

struct Client {
    connection: Connection,
    next: Next,
    /// What `epoll` reports for it.
    events: u32,
    /// Somebody waits for the reply that it has begun.
    is_awaited: bool,
    /// It is one of the [`MAX_LASTING`], or has asked for that and has no answer yet.
    is_lasting: bool,
    /// The same, and it is for the console.
    is_console: bool,
}

/// Whether the next connection can be accepted.
enum Accepts {
    /// `epoll` reports the next one.
    WhenConnected,
    At(Instant),
}

struct Serving {
    closing: Arc<AtomicBool>,
    awaited: Receiver<Awaiting>,
    asking: Asking,
    /// The thread for the input of the console ends together with this.
    _console: console::Running,
    /// For `closing`, for the answers of the other thread, and for events of the VM.
    wake: Signal,
    /// Besides root.
    users: Users,
    clients: [Option<Client>; MAX_CONNECTIONS],
    accepts: Accepts,
    shared: Shared,
    listener: UnixListener,
    epoll: Epoll,
}

impl Serving {
    fn run(mut self) {
        let mut awaiting = None;
        while !self.closing.load(Ordering::Acquire) {
            let mut events = [const { None }; MAX_CONNECTIONS];
            let mut is_connected = false;
            for (id, is_gone) in self.epoll.wait(self.timeout()) {
                match id {
                    WAKE => self.wake.clear(),
                    LISTENER => is_connected = true,
                    id => events[id as usize] = Some(is_gone),
                }
            }
            // After the signal was cleared, so that nothing is overlooked.
            if let Ok(new) = self.awaited.try_recv() {
                awaiting = Some(new);
                for client in self.clients.iter_mut().flatten() {
                    client.is_awaited = client.connection.is_answering(&self.shared.events);
                }
            }
            while let Some(answered) = self.asking.take_answer() {
                self.pass_answer(answered);
            }
            for (id, event) in events.into_iter().enumerate() {
                self.serve(id, event);
            }
            self.accept(is_connected);
            // At the end of a reply, there is a moment without the next one.
            for client in self.clients.iter_mut().flatten() {
                client.is_awaited &= client.connection.is_answering(&self.shared.events);
            }
            if !self.clients.iter().flatten().any(|c| c.is_awaited) {
                awaiting = None;
            }
        }
        drop(awaiting);
    }

    /// How long nothing has to be done if there is no event.
    fn timeout(&self) -> Option<Duration> {
        let now = Instant::now();
        let clients = self.clients.iter().flatten();
        let clients = clients.filter_map(|client| client.next.deadline(now));
        let accept = match self.accepts {
            Accepts::WhenConnected => None,
            Accepts::At(time) => Some(time),
        };
        let first = clients.chain(accept).min()?;
        Some(first.saturating_duration_since(now))
    }

    /// Lets one connection do something, if it is its turn. `event` tells whether the client has gone.
    fn serve(&mut self, id: usize, event: Option<bool>) {
        let Some(client) = &mut self.clients[id] else {
            return;
        };
        let now = Instant::now();
        let has_event = event.is_some();
        let is_gone = match client.next {
            // Nothing else is reported then.
            Next::Event => has_event,
            // Nobody wants its last input any more.
            Next::Console { .. } => event == Some(true),
            _ => false,
        };
        if is_gone {
            self.close(id);
            return;
        }
        let is_next = match client.next {
            // Without an event of the VM, this only finds out that there is none.
            Next::Now | Next::Event | Next::Console { .. } => true,
            Next::Readable(time) | Next::Writable(time) => has_event || now >= time,
            Next::At(time) => now >= time,
            Next::Answered => false,
        };
        if !is_next {
            return;
        }
        if client.connection.is_closing() {
            self.close(id);
            return;
        }
        let step = client.connection.step(&mut self.shared, now);
        let is_open = step.is_ok_and(|next| {
            let events = match next {
                Next::Readable(_) => libc::EPOLLIN as u32,
                Next::Writable(_) => libc::EPOLLOUT as u32,
                Next::Event => GONE,
                Next::Console { reads, writes, .. } => {
                    let reads = if reads { libc::EPOLLIN as u32 } else { 0 };
                    let writes = if writes { libc::EPOLLOUT as u32 } else { 0 };
                    GONE | reads | writes
                }
                // Also between two events, or it would keep its place until it has looked for the
                // next one, see `has_room`.
                Next::Now if client.is_lasting => GONE,
                Next::Now | Next::At(_) | Next::Answered => 0,
            };
            let old = mem::replace(&mut client.events, events);
            client.next = next;
            let file = client.connection.as_fd();
            self.epoll.change(file, id as u64, old, events).is_ok()
        });
        // At the end, because a connection that waits for an answer must not be closed.
        if !(is_open && self.ask(id)) {
            self.close(id);
        }
    }

    /// Begins to close a connection, or continues that. It keeps its place until that is done, because
    /// the number of files that other threads have to close has a limit.
    fn close(&mut self, id: usize) {
        let Some(client) = &mut self.clients[id] else {
            return;
        };
        if !client.connection.is_closing() {
            // Its end would be reported again and again. If this fails, that only costs time.
            let old = mem::replace(&mut client.events, 0);
            let file = client.connection.as_fd();
            let _ = self.epoll.change(file, id as u64, old, 0);
            // Nobody waits for it any more, and others can have what it had.
            client.is_awaited = false;
            client.is_lasting = false;
            client.is_console = false;
        }
        match client.connection.close(Instant::now()) {
            Some(next) => client.next = next,
            None => self.clients[id] = None,
        }
    }

    /// Passes on what the other thread has to answer, if there is something. Returns `false` if
    /// that thread is gone.
    fn ask(&mut self, id: usize) -> bool {
        let client = self.clients[id].as_mut();
        let question = client.and_then(|client| {
            let question = client.connection.take_question()?;
            Some((question, client.connection.take_descriptors()))
        });
        let Some((mut asked, descriptors)) = question else {
            return true;
        };
        if asked.question.is_lasting() {
            let (is_console, takes_over) = match asked.question {
                Question::OpenConsole { take_over, .. } => (true, take_over),
                _ => (false, false),
            };
            asked.has_room = self.has_room(takes_over);
            if let Some(client) = &mut self.clients[id] {
                client.is_lasting = asked.has_room;
                client.is_console = asked.has_room && is_console;
            }
        }
        self.asking.ask(id, asked, descriptors).is_ok()
    }

    /// Whether one more connection can last. One that has gone before the request must not count,
    /// so this looks again if there seems to be no room. If it `takes_over` the console, the others
    /// that have that, or want it, do not count: only the last one stays.
    fn has_room(&mut self, takes_over: bool) -> bool {
        let count = |clients: &[Option<Client>]| {
            let clients = clients.iter().flatten();
            let counts = |c: &&Client| c.is_lasting && !(takes_over && c.is_console);
            clients.filter(counts).count()
        };
        if count(&self.clients) < MAX_LASTING {
            return true;
        }
        for (id, is_gone) in self.epoll.wait(Some(Duration::ZERO)) {
            let id = id as usize;
            // Not the listener and the signal.
            if let Some(Some(client)) = self.clients.get(id)
                && is_gone
                && client.is_lasting
            {
                self.close(id);
            }
        }
        count(&self.clients) < MAX_LASTING
    }

    /// Gives the connection the answer that it waits for. Until then, it cannot be closed, so this
    /// is still the one that has asked.
    fn pass_answer(&mut self, Answered { connection, reply }: Answered) {
        let Some(client) = &mut self.clients[connection] else {
            return;
        };
        let (limits, now) = (&self.shared.limits, Instant::now());
        // If it was refused, it can still ask for something else.
        client.is_lasting &= matches!(reply, Reply::Subscribe(_) | Reply::Console(..));
        client.is_console &= client.is_lasting;
        match reply {
            Reply::Send(reply) => client.connection.reply(reply, limits, now),
            Reply::Subscribe(position) => client.connection.subscribe(position),
            Reply::Console(reply, grant) => client.connection.open_console(reply, grant),
            Reply::Nothing => {
                // The next request can begin at once, and nobody waits for that one.
                client.is_awaited = false;
                client.connection.continue_without_reply(limits, now);
            }
            Reply::Close => {
                self.close(connection);
                return;
            }
        }
        client.next = Next::Now;
    }

    /// Accepts one connection, if there is one and it is time for it.
    fn accept(&mut self, is_connected: bool) {
        let now = Instant::now();
        let is_next = match self.accepts {
            Accepts::WhenConnected => is_connected,
            Accepts::At(time) => now >= time,
        };
        if !is_next {
            return;
        }
        // The next one could have to be closed at once, by the other thread.
        let has_room = self.shared.closer.has_room(1);
        let accepts = match has_room.then(|| accept(&self.listener)) {
            None => Accepts::At(now + ROOM_PAUSE),
            Some(Ok(socket)) => {
                self.add(socket, now);
                // It counts like a request. Otherwise a new connection for each one would avoid
                // the limits.
                match self.shared.rate.count(now) {
                    Duration::ZERO => Accepts::WhenConnected,
                    wait => Accepts::At(now + wait),
                }
            }
            Some(Err(e)) if is_temporary(&e) || e.raw_os_error() == Some(libc::ECONNABORTED) => {
                Accepts::WhenConnected
            }
            Some(Err(_)) => Accepts::At(now + PAUSE),
        };
        let events = |accepts: &Accepts| match accepts {
            Accepts::WhenConnected => libc::EPOLLIN as u32,
            Accepts::At(_) => 0,
        };
        let (old, new) = (events(&self.accepts), events(&accepts));
        let changed = self.epoll.change(self.listener.as_fd(), LISTENER, old, new);
        self.accepts = match changed {
            Ok(()) => accepts,
            // Only possible if it was not there before.
            Err(_) => Accepts::At(now + PAUSE),
        };
    }

    /// Begins to serve a new connection. If that is not possible or not allowed, it is closed.
    fn add(&mut self, socket: OwnedFd, now: Instant) {
        let mut stream = Stream::new(socket, &self.shared.closer);
        let is_allowed = peer(stream.socket()).is_ok_and(|user| self.users.has(user));
        let free = self.clients.iter_mut().find(|client| client.is_none());
        if let Some(free) = free.filter(|_| is_allowed) {
            *free = Some(Client {
                connection: Connection::new(stream, &self.shared.limits, now),
                next: Next::Now,
                events: 0,
                is_awaited: false,
                is_lasting: false,
                is_console: false,
            });
        } else if stream.close() != Closing::Done {
            // The other thread does the rest. There is room, or this would not have been accepted.
            drop(stream);
        }
    }
}

fn accept(listener: &UnixListener) -> io::Result<OwnedFd> {
    // SAFETY: the address is not wanted, so both pointers may be null.
    let fd = unsafe {
        libc::accept4(
            listener.as_raw_fd(),
            ptr::null_mut(),
            ptr::null_mut(),
            ACCEPT_FLAGS,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` was just created and has no other owner.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// The effective user of the other side, when it connected.
pub(super) fn peer(socket: &OwnedFd) -> io::Result<libc::uid_t> {
    let mut peer = libc::ucred {
        pid: 0,
        // Nobody.
        uid: libc::uid_t::MAX,
        gid: 0,
    };
    let mut size = mem::size_of_val(&peer) as libc::socklen_t;
    // SAFETY: the buffer is valid for the given size.
    let result = unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut peer).cast(),
            &mut size,
        )
    };
    match result {
        0 => Ok(peer.uid),
        _ => Err(io::Error::last_os_error()),
    }
}

/// Who can connect, besides root.
#[derive(Debug, Clone, Copy)]
pub(super) struct Users {
    /// The one of this process.
    pub(super) this: libc::uid_t,
    pub(super) other: Option<libc::uid_t>,
}

impl Users {
    pub(super) fn has(self, user: libc::uid_t) -> bool {
        user == self.this || user == 0 || Some(user) == self.other
    }
}
