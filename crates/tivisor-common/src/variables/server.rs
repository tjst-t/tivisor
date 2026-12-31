//! The side of the process with the variables.

use std::os::fd::OwnedFd;
use std::time::{Duration, Instant};
use std::{io, mem};

use super::Fault;
use super::client::check_nothing_arrives;
use super::messages::{
    Asked, Hello, Kind, MAX_REQUEST, Note, Outcome, Refusal, Reply, Request, VERSION, saving,
};
use super::order::Order;
use super::packet::{Incoming, Message, Outgoing};
use super::socket::{Socket, wait};

/// How long the VMM can need for the rest of a message, and to read the answers.
const TRANSFER: Duration = Duration::from_secs(30);

/// The connection of the process with the variables. It handles one request at a time, and waits.
///
/// After the first [`Fault`], the socket is not used any more and everything returns the same one again.
/// The process has to end then. [`Fault::Closed`] is the usual end. **The VMM notices a fault only when
/// this is dropped.** It may end the process at once then, so whoever has this writes the reason before.
#[derive(Debug)]
pub struct Server {
    socket: Result<Socket, Fault>,
    /// The socket after a fault.
    unused: Option<Socket>,
    order: Order,
    /// The request without an answer.
    asked: Option<Asked>,
    is_saving: bool,
    /// The number of the last request.
    number: u64,
    transfer: Duration,
}

impl Server {
    /// Uses a connected UNIX socket of the type `SOCK_SEQPACKET`. It only accepts [`Request::Load`]
    /// for a restore (7.4). This needs more system calls than [`add_calls`](super::add_calls) allows, so
    /// it comes before the thread restricts itself.
    pub fn new(socket: OwnedFd, is_for_restore: bool) -> io::Result<Self> {
        Ok(Self {
            socket: Ok(Socket::new(socket)?),
            unused: None,
            order: Order::new(is_for_restore),
            asked: None,
            is_saving: false,
            number: 0,
            transfer: TRANSFER,
        })
    }

    /// Tests do not wait that long. Returns the last value.
    #[cfg(test)]
    pub(super) fn set_transfer(&mut self, transfer: Duration) -> Duration {
        mem::replace(&mut self.transfer, transfer)
    }

    /// Waits for the first request, compares the versions and answers. If they do not fit, the VMM
    /// gets the reason, and this fails with it.
    pub fn greet(&mut self) -> Result<Hello, Fault> {
        self.greet_or(|_| {})
    }

    /// As [`Self::greet`], but calls `before_refusal` with the error before the VMM gets the reason. The
    /// VMM may end the process as soon as it has that.
    pub fn greet_or(&mut self, before_refusal: impl FnOnce(Fault)) -> Result<Hello, Fault> {
        let message = self.guard(Self::receive)?;
        if message.kind != Kind::Hello.number() {
            return self.guard(|_, _| Err("a request comes at the wrong time".into()));
        }
        match self.guard(|_, _| Ok(Hello::read(&message.content)?))? {
            Ok(hello) => {
                self.guard(|server, _| Ok(server.order.accept(&Request::Hello(hello.clone()))?))?;
                self.reply(Reply::Hello {
                    version: VERSION,
                    max_request: MAX_REQUEST as u32,
                })?;
                Ok(hello)
            }
            Err(text) => {
                let fault = "the versions do not fit".into();
                before_refusal(fault);
                self.reply(Reply::Refused(Refusal {
                    outcome: Outcome::Unchanged,
                    note: Note::new(&text),
                }))?;
                self.socket = Err(fault);
                Err(fault)
            }
        }
    }

    /// Waits for the next request, as long as it takes. It has the right time and size, but its
    /// content is not trusted.
    pub fn receive_request(&mut self) -> Result<Request, Fault> {
        self.guard(|server, socket| {
            let Message { kind, content, .. } = server.receive(socket)?;
            let kind = Kind::from_number(kind).ok_or("a request has an unknown kind")?;
            let request = Request::read(kind, content)?;
            server.order.accept(&request)?;
            Ok(request)
        })
    }

    fn receive(&mut self, socket: &mut Socket) -> Result<Message, Fault> {
        if self.asked.is_some() {
            return Err("the last request has no reply".into());
        }
        let mut incoming = Incoming::default();
        let mut deadline = None;
        loop {
            while let Some(packet) = socket.receive()? {
                let number = self.number + 1;
                let order = &self.order;
                let message = incoming.add(packet, |kind, found, len| {
                    if found != number {
                        return Err("a request has the wrong number");
                    }
                    let kind = Kind::from_number(kind).ok_or("a request has an unknown kind")?;
                    if !order.allows(kind) {
                        return Err("a request comes at the wrong time");
                    }
                    kind.check_len(len)
                })?;
                if let Some(message) = message {
                    self.number = number;
                    self.is_saving = false;
                    self.asked = Kind::from_number(message.kind).map(|kind| Asked {
                        kind,
                        len: message.content.len(),
                    });
                    return Ok(message);
                }
            }
            // Without a request, there is nothing to do and nothing to wait for.
            if incoming.has_begun() {
                let end = *deadline.get_or_insert_with(|| Instant::now() + self.transfer);
                if Instant::now() >= end {
                    return Err(Fault::TimedOut);
                }
            }
            wait(socket, libc::POLLIN, deadline)?;
        }
    }

    /// Tells the VMM that the request of the guest was correct and is being stored now. Only once for
    /// each. `was_delayed` if there were too many changes (11).
    pub fn saving(&mut self, was_delayed: bool) -> Result<(), Fault> {
        self.guard(|server, socket| {
            let is_guest = server.asked.is_some_and(|asked| asked.kind == Kind::Guest);
            if !is_guest || mem::replace(&mut server.is_saving, true) {
                return Err("nothing can be stored now".into());
            }
            let (kind, content) = saving(was_delayed)?;
            server.send(socket, kind, content)
        })
    }

    /// Answers the last request. After [`Reply::Refused`], the connection is closed.
    pub fn reply(&mut self, reply: Reply) -> Result<(), Fault> {
        let is_refused = matches!(reply, Reply::Refused(_));
        self.guard(|server, socket| {
            let asked = server.asked.take().ok_or("there is nothing to answer")?;
            // The VMM has to wait for this.
            check_nothing_arrives(socket)?;
            server.order.answer(&reply)?;
            let (kind, content) = reply.into_message(asked)?;
            server.send(socket, kind, content)
        })?;
        if is_refused {
            self.socket = Err(Fault::Closed);
        }
        Ok(())
    }

    fn send(&self, socket: &Socket, kind: u16, content: Vec<u8>) -> Result<(), Fault> {
        let mut outgoing = Outgoing::new(Message {
            kind,
            number: self.number,
            content,
        });
        let deadline = Instant::now() + self.transfer;
        while !outgoing.send(|packet| socket.send(packet))? {
            if Instant::now() >= deadline {
                return Err(Fault::TimedOut);
            }
            wait(socket, libc::POLLOUT, Some(deadline))?;
        }
        Ok(())
    }

    /// Ends the use of the connection after a fault.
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
        self.socket = match &result {
            Ok(_) => Ok(socket),
            Err(fault) => {
                self.unused = Some(socket);
                Err(*fault)
            }
        };
        result
    }
}
