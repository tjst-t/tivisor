//! One connection: receives a request, gets the answer and sends it, and then the next one. After
//! `Subscribe`, it only sends events. After `OpenConsole`, it carries the bytes of the serial port.

use std::io::{self, ErrorKind};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::time::{Duration, Instant};

use super::console::{Grant, Holds, INPUT, PART, Read, TAKEN_OVER};
use super::descriptors::{Closer, Descriptor, receive};
use super::events::{Events, Reply};
use super::rate::Rate;
use super::request::{Answer, Asked};
use crate::json::MESSAGE_SIZE;

/// How long a client may take, and how much it may ask for.
#[derive(Debug, Clone, Copy)]
pub(super) struct Limits {
    /// From the first byte of a request to the last one.
    pub(super) request: Duration,
    /// Until all of a reply is taken.
    pub(super) reply: Duration,
    /// Until a subscriber takes a further part of the events.
    pub(super) events: Duration,
    /// Without a request.
    pub(super) idle: Duration,
    /// Requests of one connection in a second. The same number is possible at once.
    pub(super) requests: u32,
    /// The same for all together. New connections count too.
    pub(super) all_requests: u32,
}

impl Limits {
    pub(super) const DEFAULT: Self = Self {
        request: Duration::from_secs(10),
        reply: Duration::from_secs(10),
        events: Duration::from_secs(60),
        idle: Duration::from_secs(5 * 60),
        requests: 50,
        all_requests: 200,
    };
}

/// How long a connection waits after a part of a request. Otherwise a client that sends single
/// bytes would keep the thread busy, because only whole requests count for the rate.
pub(super) const PAUSE: Duration = Duration::from_millis(10);

/// How long further output of the guest is collected after some was sent. A UART gives out single
/// bytes, and each would need system calls. The first one after a pause does not wait.
pub(super) const COLLECT: Duration = Duration::from_millis(5);

/// What all connections share.
pub(super) struct Shared {
    pub(super) limits: Limits,
    pub(super) rate: Rate,
    pub(super) closer: Closer,
    /// Does what a message asks for. The number is that of the descriptors that came with it.
    pub(super) answer: fn(&[u8], usize) -> Answer,
    /// For the subscribers.
    pub(super) events: Events,
}

/// When [`Connection::step`] has to be called again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Next {
    /// After all others had their turn.
    Now,
    /// When the client has sent something, and at the latest at this time.
    Readable(Instant),
    /// When there is room for more of the reply, and at the latest at this time.
    Writable(Instant),
    /// Not before this time.
    At(Instant),
    /// When [`Connection::reply`] has got the answer to [`Connection::take_question`]. There is no
    /// limit, because that thread waits for nothing. If the client is gone, this is only noticed
    /// then.
    Answered,
    /// When there is an event of the VM. If the client is gone, the connection has to be closed.
    Event,
    /// When there is something new of the guest, when the client has gone, or as this says.
    Console {
        /// When the client has sent something.
        reads: bool,
        /// When there is room for more of the output.
        writes: bool,
        /// Not later than this.
        until: Option<Instant>,
    },
}

impl Next {
    /// When it has to be called even if there is no event.
    pub(super) fn deadline(&self, now: Instant) -> Option<Instant> {
        match *self {
            Self::Now => Some(now),
            Self::Readable(time) | Self::Writable(time) | Self::At(time) => Some(time),
            Self::Answered | Self::Event => None,
            Self::Console { until, .. } => until,
        }
    }
}

/// The connection has to be closed, which happens when it is dropped.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Closed;

#[derive(Debug)]
enum State {
    Receiving {
        deadline: Instant,
    },
    /// There is a complete request, but there were too many before it.
    Delayed {
        until: Instant,
    },
    /// Another thread has to answer this. `None` if it was asked.
    Asking(Option<Asked>),
    Sending {
        reply: Vec<u8>,
        sent: usize,
        deadline: Instant,
    },
    Subscribed(Subscription),
    Console(Console),
}

/// The serial port. There is no limit for the time, because a client that does not read costs
/// nothing.
#[derive(Debug)]
struct Console {
    grant: Grant,
    /// First the reply, and then parts of the output.
    message: Vec<u8>,
    sent: usize,
    has_reply: bool,
    /// Until then, output is collected.
    collects_until: Option<Instant>,
    /// The client has not closed its side.
    is_read: bool,
}

/// What a subscriber gets. However slow it is, there is only one message for it at a time.
#[derive(Debug)]
struct Subscription {
    /// The last event of all messages until now.
    position: u64,
    /// The first message comes at once, also without any event.
    has_begun: bool,
    /// Empty if there is none now.
    message: Vec<u8>,
    sent: usize,
    /// After this message, the connection is closed.
    is_last: bool,
    /// When the client has to have taken more of the message.
    deadline: Instant,
}

#[derive(Debug)]
pub(super) struct Connection {
    socket: OwnedFd,
    /// The first `filled` bytes were received. The first of them begins a request.
    input: Box<[u8]>,
    filled: usize,
    /// There is no NUL before this position.
    searched: usize,
    /// They came with the first request in `input`, or with the one that another thread has to
    /// answer.
    descriptors: Vec<Descriptor>,
    rate: Rate,
    state: State,
}

impl AsFd for Connection {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.socket.as_fd()
    }
}

impl Connection {
    pub(super) fn new(socket: OwnedFd, limits: &Limits, now: Instant) -> Self {
        Self {
            socket,
            input: vec![0; MESSAGE_SIZE].into(),
            filled: 0,
            searched: 0,
            descriptors: Vec::new(),
            rate: Rate::new(limits.requests, limits.requests, now),
            state: State::Receiving {
                deadline: now + limits.idle,
            },
        }
    }

    /// Does the next part of the work, without waiting. That is not more than one request, so
    /// that the other connections get their turn.
    ///
    /// The deadlines only count after that. If this thread is late, what the client has sent in
    /// time is still used.
    pub(super) fn step(&mut self, shared: &mut Shared, now: Instant) -> Result<Next, Closed> {
        match &self.state {
            State::Receiving { .. } => self.receive(shared, now),
            State::Delayed { until } if now < *until => Ok(Next::At(*until)),
            State::Delayed { .. } => self.answer(shared, now),
            State::Asking(_) => Ok(Next::Answered),
            State::Sending { .. } => self.send(shared, now),
            State::Subscribed(_) => self.publish(shared, now),
            State::Console(_) => self.exchange(shared, now),
        }
    }

    /// What another thread has to answer. Returns it only once.
    pub(super) fn take_question(&mut self) -> Option<Asked> {
        match &mut self.state {
            State::Asking(question) => question.take(),
            _ => None,
        }
    }

    /// What came with that question. Whoever does not use them only has to drop them.
    pub(super) fn take_descriptors(&mut self) -> Vec<Descriptor> {
        std::mem::take(&mut self.descriptors)
    }

    /// Begins to send the answer of the other thread with the next [`Self::step`].
    pub(super) fn reply(&mut self, reply: Vec<u8>, limits: &Limits, now: Instant) {
        self.state = State::Sending {
            reply,
            sent: 0,
            deadline: now + limits.reply,
        };
    }

    /// Continues without an answer of the other thread, because the client does not want one.
    pub(super) fn continue_without_reply(&mut self, limits: &Limits, now: Instant) {
        self.begin_receiving(limits, now);
    }

    /// Sends the events after this one from the next [`Self::step`] on. There is no way back.
    pub(super) fn subscribe(&mut self, position: u64) {
        self.state = State::Subscribed(Subscription {
            position,
            has_begun: false,
            message: Vec::new(),
            sent: 0,
            is_last: false,
            // It is set for each message.
            deadline: Instant::now(),
        });
        // Nothing more is received.
        self.input = Box::default();
        self.filled = 0;
    }

    /// Sends the reply, and then connects the client to the serial port. There is no way back. What it
    /// has sent after the request is input already.
    pub(super) fn open_console(&mut self, reply: Vec<u8>, grant: Grant) {
        self.state = State::Console(Console {
            grant,
            message: reply,
            sent: 0,
            has_reply: false,
            collects_until: None,
            is_read: true,
        });
    }

    /// Whether something that the client has asked for is not finished, and can be soon.
    pub(super) fn is_answering(&self, events: &Events) -> bool {
        match &self.state {
            State::Receiving { .. } | State::Delayed { .. } => false,
            State::Asking(_) | State::Sending { .. } => true,
            State::Subscribed(subscription) => {
                !subscription.has_begun || !subscription.message.is_empty() || events.is_over()
            }
            State::Console(console) => !console.has_reply || console.grant.is_over(),
        }
    }

    /// The length of the first request without its NUL byte, if all of it is there.
    fn request_length(&mut self) -> Option<usize> {
        let new = &self.input[self.searched..self.filled];
        let position = new.iter().position(|&byte| byte == 0);
        self.searched += position.unwrap_or(new.len());
        position.map(|_| self.searched)
    }

    fn receive(&mut self, shared: &mut Shared, now: Instant) -> Result<Next, Closed> {
        if self.request_length().is_none() {
            let was_empty = self.filled == 0;
            let has_received = self.receive_more(&shared.closer)?;
            if self.request_length().is_none() {
                if self.filled == self.input.len() {
                    // Longer than a request may be.
                    return Err(Closed);
                }
                if was_empty && self.filled != 0 {
                    self.begin_receiving(&shared.limits, now);
                }
                return match self.state {
                    State::Receiving { deadline } if now < deadline => Ok(match has_received {
                        true => Next::At(now + PAUSE),
                        false => Next::Readable(deadline),
                    }),
                    _ => Err(Closed),
                };
            }
        }
        let wait = self.rate.count(now).max(shared.rate.count(now));
        if !wait.is_zero() {
            let until = now + wait;
            self.state = State::Delayed { until };
            return Ok(Next::At(until));
        }
        self.answer(shared, now)
    }

    /// Waits for the rest of a request, or for the next one.
    fn begin_receiving(&mut self, limits: &Limits, now: Instant) {
        // Only the time in which the client could send counts, not the one before a reply.
        let limit = if self.filled == 0 {
            limits.idle
        } else {
            limits.request
        };
        self.state = State::Receiving {
            deadline: now + limit,
        };
    }

    /// Receives once. Returns whether there was anything. Fails if the client has closed its side
    /// or breaks a rule.
    fn receive_more(&mut self, closer: &Closer) -> Result<bool, Closed> {
        let received = match receive(&self.socket, &mut self.input[self.filled..], closer) {
            Ok(received) => received,
            Err(e) if is_temporary(&e) => return Ok(false),
            Err(_) => return Err(Closed),
        };
        // From here on, the descriptors are closed wherever this ends.
        if received.is_truncated || received.length == 0 {
            return Err(Closed);
        }
        let new = &self.input[self.filled..][..received.length];
        if !received.descriptors.is_empty() {
            // The kernel can return the descriptors together with bytes that were sent before
            // or after them. They only belong to a request for sure if there is no other one
            // that they could belong to (5.1).
            let is_only_request = !new[..new.len() - 1].contains(&0);
            if self.filled != 0 || !is_only_request {
                return Err(Closed);
            }
            self.descriptors = received.descriptors;
        }
        self.filled += received.length;
        Ok(true)
    }

    /// Does what the first request asks for. All of it has to be there.
    fn answer(&mut self, shared: &mut Shared, now: Instant) -> Result<Next, Closed> {
        let length = self.request_length().ok_or(Closed)?;
        let descriptors = std::mem::take(&mut self.descriptors);
        let answer = (shared.answer)(&self.input[..length], descriptors.len());
        self.input.copy_within(length + 1..self.filled, 0);
        self.filled -= length + 1;
        self.searched = 0;
        match answer {
            Answer::Close => Err(Closed),
            Answer::Nothing => {
                self.begin_receiving(&shared.limits, now);
                Ok(Next::Now)
            }
            Answer::Ask(question) => {
                self.state = State::Asking(Some(question));
                self.descriptors = descriptors;
                Ok(Next::Answered)
            }
            Answer::Reply(reply) => {
                self.reply(reply, &shared.limits, now);
                self.send(shared, now)
            }
        }
    }

    fn send(&mut self, shared: &mut Shared, now: Instant) -> Result<Next, Closed> {
        let State::Sending {
            reply,
            sent,
            deadline,
        } = &mut self.state
        else {
            return Err(Closed);
        };
        match send(&self.socket, &reply[*sent..]) {
            Ok(length) => *sent += length,
            Err(e) if is_temporary(&e) => {}
            // Usually, the client is gone.
            Err(_) => return Err(Closed),
        }
        if *sent < reply.len() {
            return match now < *deadline {
                true => Ok(Next::Writable(*deadline)),
                false => Err(Closed),
            };
        }
        self.begin_receiving(&shared.limits, now);
        Ok(Next::Now)
    }

    /// Sends events, one message in each step.
    fn publish(&mut self, shared: &mut Shared, now: Instant) -> Result<Next, Closed> {
        let State::Subscribed(subscription) = &mut self.state else {
            return Err(Closed);
        };
        if subscription.message.is_empty() {
            let batch = shared.events.after(subscription.position);
            if subscription.has_begun && batch.is_empty() {
                return Ok(Next::Event);
            }
            let Reply {
                message,
                position,
                is_last,
            } = batch.write().map_err(|_| Closed)?;
            *subscription = Subscription {
                position,
                has_begun: true,
                message,
                sent: 0,
                is_last,
                deadline: now + shared.limits.events,
            };
        }
        match send(&self.socket, &subscription.message[subscription.sent..]) {
            Ok(0) => {}
            Ok(length) => {
                subscription.sent += length;
                subscription.deadline = now + shared.limits.events;
            }
            Err(e) if is_temporary(&e) => {}
            Err(_) => return Err(Closed),
        }
        if subscription.sent < subscription.message.len() {
            return match now < subscription.deadline {
                true => Ok(Next::Writable(subscription.deadline)),
                false => Err(Closed),
            };
        }
        if subscription.is_last {
            return Err(Closed);
        }
        subscription.message = Vec::new();
        Ok(Next::Now)
    }
}

impl Connection {
    /// Moves bytes between the client and the serial port, once in each direction.
    fn exchange(&mut self, shared: &mut Shared, now: Instant) -> Result<Next, Closed> {
        let State::Console(console) = &mut self.state else {
            return Err(Closed);
        };
        match console.grant.holds() {
            Holds::Yes => {}
            Holds::TakenOver if console.has_reply => {
                // Only once, whether there is room or not.
                let _ = send(&self.socket, TAKEN_OVER);
                return Err(Closed);
            }
            Holds::TakenOver | Holds::Failed => return Err(Closed),
        }

        if console.collects_until.is_some_and(|until| now >= until) {
            console.collects_until = None;
        }
        if console.message.is_empty() && console.collects_until.is_none() {
            match console.grant.read(&mut console.message) {
                Read::Data | Read::Nothing => {}
                Read::End => return Err(Closed),
            }
        }
        let mut has_more = false;
        if !console.message.is_empty() {
            match send(&self.socket, &console.message[console.sent..]) {
                Ok(length) => console.sent += length,
                Err(e) if is_temporary(&e) => {}
                Err(_) => return Err(Closed),
            }
            if console.sent == console.message.len() {
                has_more = !console.has_reply || console.sent >= PART;
                console.has_reply = true;
                console.message.clear();
                console.sent = 0;
                if !has_more {
                    console.collects_until = Some(now + COLLECT);
                }
            }
        }

        // First what came with the request.
        // As long as there is room, because only then a signal follows.
        while self.filled > 0 && console.grant.room() > 0 {
            let taken = console.grant.send(&self.input[..self.filled]);
            if taken == 0 {
                // Another client has taken over just now.
                return Ok(Next::Now);
            }
            self.input.copy_within(taken..self.filled, 0);
            self.filled -= taken;
        }
        let mut reads = false;
        if self.filled == 0 {
            // It is not needed any more.
            self.input = Box::default();
            if console.is_read {
                let mut buffer = [0; INPUT];
                let room = console.grant.room();
                if room > 0 {
                    match receive(&self.socket, &mut buffer[..room], &shared.closer) {
                        Ok(received) => {
                            // Nobody wants a descriptor here.
                            if received.is_truncated || !received.descriptors.is_empty() {
                                return Err(Closed);
                            }
                            // The output continues without the other direction.
                            console.is_read = received.length > 0;
                            // Only this thread adds input, so there is still room.
                            console.grant.send(&buffer[..received.length]);
                        }
                        Err(e) if is_temporary(&e) => {}
                        Err(_) => return Err(Closed),
                    }
                }
                reads = console.is_read && console.grant.room() > 0;
            }
        }
        Ok(Next::Console {
            reads,
            writes: !console.message.is_empty(),
            until: match has_more {
                true => Some(now),
                false => console.collects_until,
            },
        })
    }
}

/// Flags of `sendto`. It never waits, and there is no signal if the client is gone.
pub(super) const SEND_FLAGS: libc::c_int = libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL;

/// Sends as much as there is room for.
fn send(socket: &OwnedFd, data: &[u8]) -> io::Result<usize> {
    // SAFETY: the buffer is valid for the given length.
    let length = unsafe {
        libc::send(
            socket.as_raw_fd(),
            data.as_ptr().cast(),
            data.len(),
            SEND_FLAGS,
        )
    };
    usize::try_from(length).map_err(|_| io::Error::last_os_error())
}

pub(super) fn is_temporary(error: &io::Error) -> bool {
    matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted)
}
