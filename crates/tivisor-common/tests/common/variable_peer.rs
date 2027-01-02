//! The other side of a connection for the UEFI variables, for the tests of several crates.
//!
//! - [`Raw`] and [`Packet`] send and receive any bytes. They have their own code for the format, so a
//!   mistake of the product is not made twice.
//! - [`Service`] is a process with variables that does what a test wants, also what is wrong or too
//!   late. It keeps no variables.

use std::io::{self, Read};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use tivisor_common::generation::{Generation, GenerationNumber, Reason, StoreId};
use tivisor_common::variables::{
    Candidate, Fault, Note, Opened, Phase, Recorded, Reply, Request, Saved, Server,
};

/// No test waits longer for a packet.
const LIMIT: Duration = Duration::from_secs(20);
/// How long the end of a connection can take. A test that has made a mistake possible fails then, and does
/// not wait for ever. Nothing that works comes near it.
const LONGEST: Duration = Duration::from_secs(60);

/// Two connected sockets.
pub fn pair() -> (OwnedFd, OwnedFd) {
    let mut files = [0; 2];
    let kind = libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC;
    // SAFETY: there is room for the two descriptors.
    let result = unsafe { libc::socketpair(libc::AF_UNIX, kind, 0, files.as_mut_ptr()) };
    assert_eq!(result, 0, "{}", io::Error::last_os_error());
    // SAFETY: they are new and have no other owner.
    files
        .map(|file| unsafe { OwnedFd::from_raw_fd(file) })
        .into()
}

/// A packet, right or wrong.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Packet {
    pub kind: u16,
    pub reserved: u16,
    pub total: u32,
    pub number: u64,
    pub position: u32,
    pub len: u32,
    pub content: Vec<u8>,
}

impl Packet {
    /// A whole message.
    pub fn new(kind: u16, number: u64, content: &[u8]) -> Self {
        let mut all = Self::split(kind, number, content);
        assert_eq!(all.len(), 1, "the message needs more packets");
        all.remove(0)
    }

    /// All packets of a message.
    pub fn split(kind: u16, number: u64, content: &[u8]) -> Vec<Self> {
        let mut parts: Vec<_> = content.chunks(32768).collect();
        if parts.is_empty() {
            parts.push(&[]);
        }
        let packet = |(i, part): (usize, &[u8])| Self {
            kind,
            reserved: 0,
            total: content.len() as u32,
            number,
            position: 32768 * i as u32,
            len: part.len() as u32,
            content: part.into(),
        };
        parts.into_iter().enumerate().map(packet).collect()
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let header = [
            &self.kind.to_le_bytes()[..],
            &self.reserved.to_le_bytes(),
            &self.total.to_le_bytes(),
            &self.number.to_le_bytes(),
            &self.position.to_le_bytes(),
            &self.len.to_le_bytes(),
        ];
        [&header.concat()[..], &self.content].concat()
    }
}

/// One end of a connection, without any rules.
#[derive(Debug)]
pub struct Raw(UnixStream);

impl Raw {
    pub fn new(socket: OwnedFd) -> Self {
        // The type only gives the calls that are needed here. The socket still has packets.
        let socket = UnixStream::from(socket);
        socket.set_read_timeout(Some(LIMIT)).unwrap();
        socket.set_write_timeout(Some(LIMIT)).unwrap();
        Self(socket)
    }

    /// Sends a packet. Fails if the other side has closed the connection.
    pub fn send(&self, packet: &[u8]) -> io::Result<()> {
        // SAFETY: the packet is valid for the call.
        let sent = unsafe {
            let (data, len) = (packet.as_ptr().cast(), packet.len());
            libc::send(self.0.as_raw_fd(), data, len, libc::MSG_NOSIGNAL)
        };
        match sent {
            -1 => Err(io::Error::last_os_error()),
            _ => Ok(()),
        }
    }

    /// Sends a message.
    pub fn send_message(&self, kind: u16, number: u64, content: &[u8]) -> io::Result<()> {
        let all = Packet::split(kind, number, content);
        all.iter()
            .try_for_each(|packet| self.send(&packet.to_bytes()))
    }

    /// The next packet. `None` after the end of the connection.
    pub fn receive(&self) -> Option<Vec<u8>> {
        let mut buffer = vec![0; 1 << 16];
        match (&self.0).read(&mut buffer) {
            Ok(0) => None,
            Ok(len) => {
                buffer.truncate(len);
                Some(buffer)
            }
            Err(e) if e.kind() == io::ErrorKind::ConnectionReset => None,
            Err(e) => panic!("nothing arrives: {e}"),
        }
    }

    /// The kind and the content of the next message.
    pub fn receive_message(&self) -> Option<(u16, Vec<u8>)> {
        let mut all = Vec::new();
        loop {
            let packet = self.receive()?;
            let kind = u16::from_le_bytes([packet[0], packet[1]]);
            let total = u32::from_le_bytes(packet[4..8].try_into().unwrap());
            all.extend(&packet[24..]);
            if all.len() == total as usize {
                return Some((kind, all));
            }
        }
    }

    /// Ignores everything until the other side closes the connection.
    pub fn wait_for_end(&self) {
        while self.receive().is_some() {}
    }
}

/// One of the things that a [`Service`] does after a request.
#[derive(Debug)]
pub enum Step {
    Wait(Duration),
    /// Reads and sends nothing until the test says so, or has dropped the other end.
    WaitFor(Receiver<()>),
    /// The change is being stored, and whether it was delayed.
    Saving(bool),
    Reply(Reply),
    /// Any bytes, instead of what is correct. The number of the last request is in
    /// [`Service`]'s call.
    Packet(Vec<u8>),
    /// The process ends.
    End,
}

/// A generation of the store of [`Usual`].
pub fn generation(sequence: u64) -> Generation {
    Generation {
        store: StoreId::from_bytes([0x5a; 16]),
        number: GenerationNumber { owner: 1, sequence },
        hash: Generation::hash_of([sequence as u8; 32]),
    }
}

/// Correct answers. The guest gets its own bytes back.
#[derive(Debug)]
pub struct Usual {
    pub generation: Generation,
    pub phase: Phase,
}

impl Default for Usual {
    fn default() -> Self {
        Self {
            generation: generation(1),
            phase: Phase::Start,
        }
    }
}

impl Usual {
    pub fn answer(&mut self, request: &Request) -> Reply {
        match request {
            Request::Hello(_) => unreachable!("the server answers this itself"),
            Request::Open(Recorded { .. }) => Reply::Opened(Box::new(Opened {
                is_new: false,
                store: Some(self.generation.store),
                candidate: Some(Candidate {
                    generation: self.generation.clone(),
                    reason: Reason::Guest,
                    is_prepared: false,
                    source: None,
                    secure_boot: true,
                }),
                newest: None,
                unused: Vec::new(),
                note: Note::default(),
            })),
            Request::Load(saved) => {
                self.phase = saved.phase;
                Reply::Loaded {
                    is_candidate: saved.generation == self.generation,
                }
            }
            Request::Prepare { creates } => {
                if *creates {
                    self.generation = generation(self.generation.number.sequence + 1);
                }
                Reply::Prepared {
                    generation: self.generation.clone(),
                    note: Note::default(),
                }
            }
            Request::Activate(_) => Reply::Activated {
                note: Note::default(),
            },
            Request::Guest(request) => Reply::Guest(request.bytes().into()),
            Request::Phase(phase) => {
                self.phase = *phase;
                Reply::Phase
            }
            Request::Reset => {
                self.phase = Phase::Start;
                Reply::Reset
            }
            Request::Save => Reply::Saved(Saved {
                generation: self.generation.clone(),
                phase: self.phase,
                state: b"the variables".into(),
            }),
            Request::Finish => Reply::Finished(Some(self.generation.clone())),
        }
    }
}

/// A process with variables, as a thread.
pub struct Service {
    thread: JoinHandle<Fault>,
    requests: Receiver<Request>,
}

impl Service {
    /// Calls `script` for each request after `Hello`, with its number. Without a [`Step::Reply`], it
    /// does not answer any more.
    pub fn start(
        socket: OwnedFd,
        is_for_restore: bool,
        script: impl FnMut(&Request, u64) -> Vec<Step> + Send + 'static,
    ) -> Self {
        let (sender, requests) = channel();
        let raw = Raw::new(socket.as_fd().try_clone_to_owned().unwrap());
        let server = Server::new(socket, is_for_restore).unwrap();
        let thread = thread::spawn(move || serve(server, &raw, &sender, script));
        Self { thread, requests }
    }

    /// One that does everything right.
    pub fn usual(socket: OwnedFd, is_for_restore: bool) -> Self {
        let mut usual = Usual::default();
        let script = move |request: &Request, _| vec![Step::Reply(usual.answer(request))];
        Self::start(socket, is_for_restore, script)
    }

    /// Waits until the connection has ended. Returns why, and the requests after `Hello`.
    ///
    /// # Panics
    ///
    /// Panics if the other side keeps the connection for a minute.
    #[track_caller]
    pub fn end(self) -> (Fault, Vec<Request>) {
        let start = Instant::now();
        while !self.thread.is_finished() {
            assert!(start.elapsed() < LONGEST, "the connection does not end");
            thread::sleep(Duration::from_millis(1));
        }
        let fault = self.thread.join().unwrap();
        (fault, self.requests.into_iter().collect())
    }
}

fn serve(
    mut server: Server,
    raw: &Raw,
    requests: &Sender<Request>,
    mut script: impl FnMut(&Request, u64) -> Vec<Step>,
) -> Fault {
    let mut run = || {
        server.greet()?;
        for number in 2.. {
            let request = server.receive_request()?;
            let _ = requests.send(request.clone());
            let mut has_replied = false;
            for step in script(&request, number) {
                match step {
                    Step::Wait(time) => thread::sleep(time),
                    Step::WaitFor(signal) => drop(signal.recv()),
                    Step::Saving(was_delayed) => server.saving(was_delayed)?,
                    Step::Reply(reply) => {
                        has_replied = true;
                        server.reply(reply)?;
                    }
                    Step::Packet(packet) => raw.send(&packet)?,
                    Step::End => return Ok(()),
                }
            }
            if !has_replied {
                raw.wait_for_end();
                return Ok(());
            }
        }
        Ok(())
    };
    match run() {
        Ok(()) => Fault::Closed,
        Err(fault) => fault,
    }
}
