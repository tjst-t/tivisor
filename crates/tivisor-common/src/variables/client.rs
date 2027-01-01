//! The side of the VMM.

use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::time::{Duration, Instant};
use std::{io, mem};

use super::Fault;
use super::messages::{Answer, Asked, Kind, Reply, Request, read_saving};
use super::order::Order;
use super::packet::{Incoming, Message, Outgoing};
use super::socket::{Socket, wait};

/// How long the VMM waits (4.1). Whatever arrives in small parts does not get more time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timeouts {
    /// For [`Kind::Hello`], [`Kind::Open`] and [`Kind::Load`] together. Only the time during which
    /// one of them has no reply counts.
    pub opening: Duration,
    /// For each of [`Kind::Prepare`] and [`Kind::Activate`].
    pub storing: Duration,
    /// For each other request.
    pub checking: Duration,
    /// After [`Progress::Saving`], instead of the rest of [`Self::checking`].
    pub saving: Duration,
}

impl Timeouts {
    /// Those of the product.
    pub const USUAL: Self = Self {
        opening: Duration::from_secs(10),
        storing: Duration::from_secs(15),
        checking: Duration::from_secs(5),
        saving: Duration::from_secs(15),
    };
}

/// What has arrived.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Progress {
    /// Nothing that is complete. Wait again.
    Waiting,
    /// The request of the guest was correct, and its change is being stored. There are up to
    /// [`Timeouts::saving`] from now on.
    Saving {
        /// It had to wait, because there were too many changes (11).
        was_delayed: bool,
    },
    /// The reply. After [`Reply::Refused`] and [`Reply::Finished`], there are no more requests, so the
    /// [`Client`] has to be dropped. The other process ends then, which would look like a fault.
    Reply(Reply),
}

/// The earlier one.
fn no_later_than(limit: Option<Instant>, deadline: Instant) -> Instant {
    limit.map_or(deadline, |limit| limit.min(deadline))
}

/// A request without a complete reply.
#[derive(Debug)]
struct Pending {
    asked: Asked,
    number: u64,
    outgoing: Outgoing,
    incoming: Incoming,
    started: Instant,
    deadline: Instant,
    /// The caller does not wait longer, whatever happens.
    limit: Option<Instant>,
    is_saving: bool,
}

/// The connection of a VMM. It handles one request at a time.
///
/// Nothing waits, except [`Self::call`]. A thread that has something else to do too waits for
/// [`Self::events`] of the socket until [`Self::deadline`], and then calls [`Self::proceed`]. It does
/// that also if there is no request, because then the other process must not send anything or end.
///
/// After the first [`Fault`], the socket is closed and everything returns the same one again.
#[derive(Debug)]
pub struct Client {
    socket: Result<Socket, Fault>,
    order: Order,
    pending: Option<Pending>,
    /// The number of the last request.
    number: u64,
    timeouts: Timeouts,
    /// What is left of [`Timeouts::opening`].
    opening: Duration,
}

impl Client {
    /// Uses a connected UNIX socket of the type `SOCK_SEQPACKET`. The first request has to be
    /// [`Request::Hello`]. This needs more system calls than [`add_calls`](super::add_calls) allows, so
    /// it comes before the thread restricts itself.
    pub fn new(socket: OwnedFd, timeouts: Timeouts) -> io::Result<Self> {
        Ok(Self::on(Socket::new(socket)?, timeouts))
    }

    /// Uses the socket of [`Restart::Started`](super::restart::Restart::Started), which both ends have
    /// to refuse descriptors on. A thread that has restricted itself can do this, with
    /// [`restart::add_client_calls`](super::restart::add_client_calls).
    pub fn for_received(socket: OwnedFd, timeouts: Timeouts) -> io::Result<Self> {
        Ok(Self::on(Socket::received(socket)?, timeouts))
    }

    fn on(socket: Socket, timeouts: Timeouts) -> Self {
        Self {
            socket: Ok(socket),
            order: Order::new(true),
            pending: None,
            number: 0,
            opening: timeouts.opening,
            timeouts,
        }
    }

    /// Those that this was created with.
    pub fn timeouts(&self) -> Timeouts {
        self.timeouts
    }

    /// Sends a request, or as much of it as there is room for. The last one needs its reply first.
    ///
    /// `limit` is for a caller who has less time than usual. It also holds while a change is being
    /// stored. See [`Self::limit_to`] for a request that was already sent.
    ///
    /// A request that the other process would not accept is not sent. This is an error in the VMM, but
    /// it ends the connection too, because nobody knows what it would have to do now.
    pub fn start(&mut self, request: Request, limit: Option<Instant>) -> Result<(), Fault> {
        self.guard(|client, socket| client.start_on(socket, request, limit))
    }

    fn start_on(
        &mut self,
        socket: &mut Socket,
        request: Request,
        limit: Option<Instant>,
    ) -> Result<(), Fault> {
        if self.pending.is_some() {
            return Err("a request comes before the reply to the last one".into());
        }
        // Otherwise it could look like the reply.
        check_nothing_arrives(socket)?;
        self.order.accept(&request)?;
        let kind = request.kind();
        let content = request.into_content()?;
        let time = match kind {
            Kind::Hello | Kind::Open | Kind::Load => self.opening,
            Kind::Prepare | Kind::Activate => self.timeouts.storing,
            _ => self.timeouts.checking,
        };
        let started = Instant::now();
        self.number += 1;
        let asked = Asked {
            kind,
            len: content.len(),
        };
        let mut pending = Pending {
            asked,
            number: self.number,
            outgoing: Outgoing::new(Message {
                kind: kind.number(),
                number: self.number,
                content,
            }),
            incoming: Incoming::default(),
            started,
            deadline: no_later_than(limit, started + time),
            limit,
            is_saving: false,
        };
        pending.outgoing.send(|packet| socket.send(packet))?;
        self.pending = Some(pending);
        Ok(())
    }

    /// Gives the current request less time, for example because the VM has to end. Never more.
    pub fn limit_to(&mut self, limit: Instant) {
        if let Some(pending) = &mut self.pending {
            pending.limit = Some(no_later_than(pending.limit, limit));
            pending.deadline = no_later_than(pending.limit, pending.deadline);
        }
    }

    /// Sends and receives what is possible now. Returns after each [`Progress`], so there can be
    /// more.
    pub fn proceed(&mut self) -> Result<Progress, Fault> {
        let progress = self.guard(Self::proceed_on)?;
        if let Progress::Reply(Reply::Refused(_)) = progress {
            self.socket = Err(Fault::Closed);
        }
        Ok(progress)
    }

    fn proceed_on(&mut self, socket: &mut Socket) -> Result<Progress, Fault> {
        let Some(pending) = &mut self.pending else {
            check_nothing_arrives(socket)?;
            return Ok(Progress::Waiting);
        };
        // Something that is there counts, also if this looks only after the deadline.
        let is_late = Instant::now() >= pending.deadline;
        if pending.outgoing.send(|packet| socket.send(packet))? {
            while let Some(packet) = socket.receive()? {
                let asked = pending.asked;
                let expected = pending.number;
                let check = |kind, number, len| {
                    if number != expected {
                        return Err("a reply has the number of another request");
                    }
                    asked.answer(kind, len).map(|_| ())
                };
                let Some(message) = pending.incoming.add(packet, check)? else {
                    continue;
                };
                let kind = asked.kind;
                let reply = match asked.answer(message.kind, message.content.len())? {
                    Answer::Saving => {
                        if mem::replace(&mut pending.is_saving, true) {
                            return Err("the change is being stored twice".into());
                        }
                        let was_delayed = read_saving(&message.content)?;
                        let end = Instant::now() + self.timeouts.saving;
                        pending.deadline = no_later_than(pending.limit, end);
                        return Ok(Progress::Saving { was_delayed });
                    }
                    Answer::Refused => Reply::read_refusal(kind, &message.content)?,
                    Answer::Reply => Reply::read(kind, message.content)?,
                };
                self.order.answer(&reply)?;
                if matches!(kind, Kind::Hello | Kind::Open | Kind::Load) {
                    self.opening = self.opening.saturating_sub(pending.started.elapsed());
                }
                self.pending = None;
                return Ok(Progress::Reply(reply));
            }
        }
        match is_late {
            true => Err(Fault::TimedOut),
            false => Ok(Progress::Waiting),
        }
    }

    /// Sends a request and waits for the reply. Only while nothing else can happen.
    pub fn call(&mut self, request: Request, limit: Option<Instant>) -> Result<Reply, Fault> {
        self.start(request, limit)?;
        loop {
            if let Progress::Reply(reply) = self.proceed()? {
                return Ok(reply);
            }
            let (events, deadline) = (self.events(), self.deadline());
            self.guard(|_, socket| wait(socket, events, deadline))?;
        }
    }

    /// Whether there is a request without its reply.
    pub fn is_waiting(&self) -> bool {
        self.pending.is_some()
    }

    /// When the reply must be there. `None` without a request.
    pub fn deadline(&self) -> Option<Instant> {
        self.pending.as_ref().map(|pending| pending.deadline)
    }

    /// The events for `poll`. The end of the connection is always one.
    pub fn events(&self) -> libc::c_short {
        let is_sent = |pending: &Pending| pending.outgoing.is_sent();
        match self.pending.as_ref().is_none_or(is_sent) {
            true => libc::POLLIN,
            false => libc::POLLOUT,
        }
    }

    /// The socket for `poll`. `None` after a fault.
    pub fn descriptor(&self) -> Option<RawFd> {
        self.socket.as_ref().ok().map(AsRawFd::as_raw_fd)
    }

    /// Closes the connection after a fault.
    fn guard<T>(
        &mut self,
        f: impl FnOnce(&mut Self, &mut Socket) -> Result<T, Fault>,
    ) -> Result<T, Fault> {
        // Meanwhile, `f` can use the rest. A panic leaves a closed connection.
        let mut socket = match mem::replace(&mut self.socket, Err(Fault::Closed)) {
            Ok(socket) => socket,
            Err(fault) => {
                self.socket = Err(fault);
                return Err(fault);
            }
        };
        let result = f(self, &mut socket);
        match &result {
            Ok(_) => self.socket = Ok(socket),
            Err(fault) => {
                self.socket = Err(*fault);
                self.pending = None;
            }
        }
        result
    }
}

/// The other process only answers, and nothing is left to be answered.
pub(super) fn check_nothing_arrives(socket: &mut Socket) -> Result<(), Fault> {
    match socket.receive()? {
        None => Ok(()),
        Some(_) => Err("a message comes at the wrong time".into()),
    }
}
