//! How the VMM asks `tivisor-variables keep` for a new process with the UEFI variables
//! (05-isolation/03-launcher.md, 6.2).
//!
//! This is another connection than the one for the variables. There is one kind of request, which has
//! no content, and one answer to it. **Neither side trusts the other one**: whatever is not exactly as
//! expected ends the connection.
//!
//! While the connection is open, `keep` waits for requests. **So the VMM closes it only when it ends**:
//! `keep` kills a process that still runs some time after that.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::time::Instant;
use std::{io, mem};

use super::client::check_nothing_arrives;
use super::socket::{
    SEND_FLAGS, Socket, TYPE_OPTIONS, check_connected, is_ready, refuse_descriptors, send, wait,
};
use super::{Fault, Problem};
use crate::seccomp::{Allowed, Argument};

const MAGIC: [u8; 8] = *b"TiVkeep\0";
const VERSION: u16 = 1;
const LEN: usize = 24;
/// The kind of the only request. The answers follow it, so none of them can be taken for a request.
const RESTART: u16 = 1;
/// The program does not start another one while it runs, so the kernel can close it with `exec`.
const RECEIVE_FLAGS: libc::c_int = libc::MSG_DONTWAIT | libc::MSG_CMSG_CLOEXEC;

/// What became of a request.
#[derive(Debug)]
pub enum Restart {
    /// A new process waits for the first request at this connection. The earlier one has ended.
    Started(OwnedFd),
    /// There were too many. The earlier process was not touched.
    NoneLeft,
    /// It is not known whether the earlier process has ended, so there is no new one. The next request
    /// tries again.
    NotEnded,
    /// The earlier process has ended, but the host could not create a new one.
    NotStarted,
}

impl Restart {
    fn kind(&self) -> u16 {
        match self {
            Self::Started(_) => 2,
            Self::NoneLeft => 3,
            Self::NotEnded => 4,
            Self::NotStarted => 5,
        }
    }
}

/// The answer to a request.
#[derive(Debug)]
pub struct Answer {
    /// What became of it.
    pub result: Restart,
    /// How many requests can still follow.
    pub left: u32,
}

/// The fields of a packet. Both directions have the same ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Packet {
    kind: u16,
    /// That of the request, from 1.
    number: u32,
    left: u32,
}

impl Packet {
    fn to_bytes(self) -> [u8; LEN] {
        let mut bytes = [0; LEN];
        bytes[..8].copy_from_slice(&MAGIC);
        bytes[8..10].copy_from_slice(&VERSION.to_le_bytes());
        bytes[10..12].copy_from_slice(&self.kind.to_le_bytes());
        bytes[12..16].copy_from_slice(&self.number.to_le_bytes());
        bytes[16..20].copy_from_slice(&self.left.to_le_bytes());
        bytes
    }

    fn read(bytes: &[u8]) -> Result<Self, Problem> {
        let long = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().expect("4 bytes"));
        if bytes.len() != LEN || bytes[..8] != MAGIC || long(20) != 0 {
            return Err("this is no message about a restart".into());
        }
        let (version, kind) = (long(8) as u16, (long(8) >> 16) as u16);
        if version != VERSION {
            return Err("a message about a restart has another version".into());
        }
        Ok(Self {
            kind,
            number: long(12),
            left: long(16),
        })
    }
}

/// The side of the VMM. Nothing waits, except [`Self::wait`].
///
/// After the first [`Fault`], the connection is closed, and everything returns the same one again. There
/// are no more restarts then.
#[derive(Debug)]
pub struct RestartClient {
    socket: Result<OwnedFd, Fault>,
    /// Of the last request.
    number: u32,
    is_waiting: bool,
}

impl RestartClient {
    /// Uses a connected UNIX socket of the type `SOCK_SEQPACKET`. Before the thread restricts itself.
    pub fn new(socket: OwnedFd) -> io::Result<Self> {
        check_connected(&socket)?;
        Ok(Self {
            socket: Ok(socket),
            number: 0,
            is_waiting: false,
        })
    }

    /// Asks for a new process. The VMM has closed the connection to the earlier one before this. The
    /// answer can take 20 seconds, or longer if the host is slow.
    pub fn ask(&mut self) -> Result<(), Fault> {
        self.guard(|client, socket| {
            if client.is_waiting {
                return Err("the last request for a restart has no answer".into());
            }
            // Otherwise it could look like the answer.
            if receive(socket)?.is_some() {
                return Err("something arrives before a request".into());
            }
            client.number = client.number.checked_add(1).ok_or("too many requests")?;
            let packet = Packet {
                kind: RESTART,
                number: client.number,
                left: 0,
            };
            if !send(socket, &packet.to_bytes())? {
                return Err("there is no room for a request".into());
            }
            client.is_waiting = true;
            Ok(())
        })
    }

    /// The answer, if it is there. Also if there is no request, this finds out whether `keep` has ended.
    pub fn receive(&mut self) -> Result<Option<Answer>, Fault> {
        self.guard(|client, socket| {
            let Some((packet, mut files)) = receive(socket)? else {
                return Ok(None);
            };
            if !mem::take(&mut client.is_waiting) || packet.number != client.number {
                return Err("an answer about a restart belongs to no request".into());
            }
            let file = files.pop();
            if !files.is_empty() {
                return Err("an answer about a restart has too many descriptors".into());
            }
            let result = match (packet.kind, file) {
                (2, Some(file)) => Restart::Started(file),
                (3, None) => Restart::NoneLeft,
                (4, None) => Restart::NotEnded,
                (5, None) => Restart::NotStarted,
                _ => return Err("an answer about a restart is not correct".into()),
            };
            let left = packet.left;
            Ok(Some(Answer { result, left }))
        })
    }

    /// Waits for the answer.
    pub fn wait(&mut self, deadline: Instant) -> Result<Answer, Fault> {
        loop {
            if let Some(answer) = self.receive()? {
                return Ok(answer);
            }
            self.guard(|_, socket| {
                if Instant::now() >= deadline {
                    return Err(Fault::TimedOut);
                }
                wait(socket, libc::POLLIN, Some(deadline))
            })?;
        }
    }

    /// For a thread that waits for something else too. `None` after a fault.
    pub fn descriptor(&self) -> Option<RawFd> {
        self.socket.as_ref().ok().map(AsRawFd::as_raw_fd)
    }

    fn guard<T>(
        &mut self,
        f: impl FnOnce(&mut Self, &OwnedFd) -> Result<T, Fault>,
    ) -> Result<T, Fault> {
        guard(self, |client| &mut client.socket, |client, s| f(client, s))
    }
}

/// Closes the connection after a fault. A panic leaves a closed one.
fn guard<C, S, T>(
    connection: &mut C,
    socket_of: impl Fn(&mut C) -> &mut Result<S, Fault>,
    f: impl FnOnce(&mut C, &mut S) -> Result<T, Fault>,
) -> Result<T, Fault> {
    let mut socket = match mem::replace(socket_of(connection), Err(Fault::Closed)) {
        Ok(socket) => socket,
        Err(fault) => {
            *socket_of(connection) = Err(fault);
            return Err(fault);
        }
    };
    let result = f(connection, &mut socket);
    *socket_of(connection) = match &result {
        Ok(_) => Ok(socket),
        Err(fault) => Err(*fault),
    };
    result
}

/// The next packet with its descriptors. As with [`Socket`], one can still be there after the end.
fn receive(socket: &OwnedFd) -> Result<Option<(Packet, Vec<OwnedFd>)>, Fault> {
    for _ in 0..2 {
        let Some((data, len, files)) = receive_once(socket)? else {
            return Ok(None);
        };
        if len != 0 {
            return Ok(Some((Packet::read(&data[..len])?, files)));
        }
    }
    Err(Fault::Closed)
}

type Received = ([u8; LEN], usize, Vec<OwnedFd>);

fn receive_once(socket: &OwnedFd) -> Result<Option<Received>, Fault> {
    const DESCRIPTOR: u32 = size_of::<RawFd>() as u32;
    // SAFETY: the function only calculates.
    const SPACE: usize = unsafe { libc::CMSG_SPACE(DESCRIPTOR) } as usize;
    #[repr(align(8))]
    struct Space([u8; SPACE]);

    let mut bytes = [0; LEN];
    let mut space = Space([0; SPACE]);
    let mut data = libc::iovec {
        iov_base: bytes.as_mut_ptr().cast(),
        iov_len: bytes.len(),
    };
    // SAFETY: all fields can be zero.
    let mut message: libc::msghdr = unsafe { mem::zeroed() };
    message.msg_iov = &raw mut data;
    message.msg_iovlen = 1;
    message.msg_control = space.0.as_mut_ptr().cast();
    message.msg_controllen = SPACE;
    // SAFETY: the message points to buffers of these lengths, which outlive the call.
    let received = unsafe { libc::recvmsg(socket.as_raw_fd(), &raw mut message, RECEIVE_FLAGS) };
    let Some(len) = is_ready(received)? else {
        return Ok(None);
    };
    // All of them, before anything can fail: the space for one has room for two.
    let mut files = Vec::new();
    // SAFETY: the kernel has filled the space, and has set its length.
    let mut header = unsafe { libc::CMSG_FIRSTHDR(&raw const message) };
    while !header.is_null() {
        // SAFETY: the header is inside of the space, and so is as much data as its length says. New
        // descriptors have no other owner.
        unsafe {
            let is_files =
                (*header).cmsg_level == libc::SOL_SOCKET && (*header).cmsg_type == libc::SCM_RIGHTS;
            if is_files {
                let first = libc::CMSG_DATA(header).cast::<RawFd>();
                let len = (*header).cmsg_len - libc::CMSG_LEN(0) as usize;
                for index in 0..len / size_of::<RawFd>() {
                    files.push(OwnedFd::from_raw_fd(first.add(index).read_unaligned()));
                }
            }
            header = libc::CMSG_NXTHDR(&raw const message, header);
        }
    }
    if message.msg_flags & (libc::MSG_TRUNC | libc::MSG_CTRUNC) != 0 {
        return Err("a message about a restart is too long".into());
    }
    Ok(Some((bytes, len, files)))
}

/// The side of `keep`. Nothing waits.
///
/// After the first [`Fault`], the connection is closed, and everything returns the same one again.
#[derive(Debug)]
pub struct RestartServer {
    socket: Result<Socket, Fault>,
    number: u32,
    is_asked: bool,
}

impl RestartServer {
    /// Uses a connected UNIX socket of the type `SOCK_SEQPACKET`. The VMM cannot send descriptors after
    /// this, if the kernel can prevent it. Before the process restricts itself.
    pub fn new(socket: OwnedFd) -> io::Result<Self> {
        Ok(Self {
            socket: Ok(Socket::new(socket)?),
            number: 0,
            is_asked: false,
        })
    }

    /// Whether the VMM asks for a new process. This also finds out whether the VMM has ended.
    pub fn is_asked(&mut self) -> Result<bool, Fault> {
        self.guard(|server, socket| {
            if server.is_asked {
                return Err("the last request for a restart has no answer".into());
            }
            let Some(packet) = socket.receive()? else {
                return Ok(false);
            };
            let packet = Packet::read(packet)?;
            let expected = Packet {
                kind: RESTART,
                number: server.number.wrapping_add(1),
                left: 0,
            };
            if packet != expected {
                return Err("a request for a restart is not correct".into());
            }
            server.number = packet.number;
            server.is_asked = true;
            Ok(true)
        })
    }

    /// Answers the request. The other process gets its own copy of the descriptor.
    pub fn answer(&mut self, answer: Answer) -> Result<(), Fault> {
        self.guard(|server, socket| {
            if !mem::take(&mut server.is_asked) {
                return Err("there is no request for a restart".into());
            }
            // The VMM has to wait for this.
            check_nothing_arrives(socket)?;
            let packet = Packet {
                kind: answer.result.kind(),
                number: server.number,
                left: answer.left,
            };
            let file = match &answer.result {
                Restart::Started(file) => Some(file),
                _ => None,
            };
            send_with(socket.as_raw_fd(), &packet.to_bytes(), file)
        })
    }

    /// Nothing can come after this. The VMM learns that there are no more restarts.
    pub fn close(&mut self) {
        self.socket = Err(Fault::Closed);
    }

    /// For a process that waits for something else too. `None` after a fault.
    pub fn descriptor(&self) -> Option<RawFd> {
        self.socket.as_ref().ok().map(AsRawFd::as_raw_fd)
    }

    fn guard<T>(
        &mut self,
        f: impl FnOnce(&mut Self, &mut Socket) -> Result<T, Fault>,
    ) -> Result<T, Fault> {
        guard(self, |server| &mut server.socket, f)
    }
}

/// Only one packet is ever on its way, so there is always room for it.
fn send_with(socket: RawFd, bytes: &[u8; LEN], file: Option<&OwnedFd>) -> Result<(), Fault> {
    const DESCRIPTOR: u32 = size_of::<RawFd>() as u32;
    // SAFETY: the function only calculates.
    const SPACE: usize = unsafe { libc::CMSG_SPACE(DESCRIPTOR) } as usize;
    #[repr(align(8))]
    struct Space([u8; SPACE]);

    let mut space = Space([0; SPACE]);
    let mut data = libc::iovec {
        iov_base: bytes.as_ptr().cast_mut().cast(),
        iov_len: bytes.len(),
    };
    // SAFETY: all fields can be zero.
    let mut message: libc::msghdr = unsafe { mem::zeroed() };
    message.msg_iov = &raw mut data;
    message.msg_iovlen = 1;
    if let Some(file) = file {
        message.msg_control = space.0.as_mut_ptr().cast();
        message.msg_controllen = SPACE;
        // SAFETY: the space has room for one header and one descriptor, and is aligned.
        unsafe {
            let header = libc::CMSG_FIRSTHDR(&raw const message);
            (*header).cmsg_level = libc::SOL_SOCKET;
            (*header).cmsg_type = libc::SCM_RIGHTS;
            (*header).cmsg_len = libc::CMSG_LEN(DESCRIPTOR) as usize;
            let place = libc::CMSG_DATA(header).cast::<RawFd>();
            place.write_unaligned(file.as_raw_fd());
        }
    }
    // SAFETY: the message points to buffers of these lengths, which the kernel only reads.
    let sent = unsafe { libc::sendmsg(socket, &raw const message, SEND_FLAGS) };
    match is_ready(sent)? {
        Some(_) => Ok(()),
        None => Err("there is no room for an answer".into()),
    }
}

/// A new connection for the variables. Both ends refuse descriptors, also after they were sent to another
/// process, if the kernel can do that.
pub fn connection() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut ends = [0; 2];
    let kind = libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC;
    // SAFETY: the kernel writes two descriptors.
    let result = unsafe { libc::socketpair(libc::AF_UNIX, kind, 0, ends.as_mut_ptr()) };
    crate::check(result.into())?;
    // SAFETY: they are new and have no other owner.
    let [one, other] = ends.map(|end| unsafe { OwnedFd::from_raw_fd(end) });
    refuse_descriptors(&one)?;
    refuse_descriptors(&other)?;
    Ok((one, other))
}

/// Adds what [`RestartClient`] and [`Client::for_received`](super::Client::for_received) need besides
/// [`add_calls`](super::add_calls).
pub fn add_client_calls(allowed: &mut Allowed) {
    allowed.add(libc::SYS_recvmsg, [Argument::Is(2, RECEIVE_FLAGS as u32)]);
    for option in TYPE_OPTIONS {
        let level = Argument::Is(1, libc::SOL_SOCKET as u32);
        allowed.add(
            libc::SYS_getsockopt,
            [level, Argument::Is(2, option as u32)],
        );
    }
}

/// Adds what [`RestartServer`] needs besides [`add_calls`](super::add_calls): the only call that sends
/// descriptors, and only through this socket. A process with a connection for the variables must not have
/// it, see there.
pub fn add_server_calls(allowed: &mut Allowed, socket: RawFd) {
    let to_the_vmm = Argument::Is(0, socket as u32);
    let flags = Argument::Is(2, SEND_FLAGS as u32);
    allowed.add(libc::SYS_sendmsg, [to_the_vmm, flags]);
}

#[cfg(test)]
mod tests;
