//! The system calls for a connection. None of them waits, except [`wait`].

use std::os::fd::{AsRawFd, OwnedFd};
use std::time::Instant;
use std::{io, mem};

use super::Fault;
use super::packet::MAX_PACKET;
use crate::seccomp::{Allowed, Argument};

const SEND_FLAGS: libc::c_int = libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL;
const RECEIVE_FLAGS: libc::c_int = libc::MSG_DONTWAIT;

/// A connected socket of the right type.
#[derive(Debug)]
pub(super) struct Socket {
    file: OwnedFd,
    buffer: Box<[u8]>,
}

impl Socket {
    /// Fails if it is another file, or if it is not connected.
    pub(super) fn new(file: OwnedFd) -> io::Result<Self> {
        let option = |option| {
            let mut value: libc::c_int = 0;
            let mut len = size_of::<libc::c_int>() as libc::socklen_t;
            // SAFETY: the value and its length are valid for the call.
            let result = unsafe {
                libc::getsockopt(
                    file.as_raw_fd(),
                    libc::SOL_SOCKET,
                    option,
                    (&raw mut value).cast(),
                    &raw mut len,
                )
            };
            crate::check(result.into()).map(|()| value)
        };
        let wrong = |text| Err(io::Error::new(io::ErrorKind::InvalidInput, text));
        if option(libc::SO_DOMAIN)? != libc::AF_UNIX
            || option(libc::SO_TYPE)? != libc::SOCK_SEQPACKET
        {
            return wrong("this is no UNIX socket of the type SOCK_SEQPACKET");
        }
        // This also fails for a socket that waits for connections.
        let mut address = mem::MaybeUninit::<libc::sockaddr_un>::uninit();
        let mut len = size_of::<libc::sockaddr_un>() as libc::socklen_t;
        // SAFETY: the kernel writes at most `len` bytes to the address, which nobody reads.
        let result = unsafe {
            libc::getpeername(file.as_raw_fd(), address.as_mut_ptr().cast(), &raw mut len)
        };
        crate::check(result.into())?;
        Ok(Self {
            file,
            buffer: vec![0; MAX_PACKET].into(),
        })
    }

    /// Sends a packet. Returns false if there is no room for it now.
    pub(super) fn send(&self, packet: &[u8]) -> Result<bool, Fault> {
        // SAFETY: the packet is valid for the call, and there is no address.
        let sent = unsafe {
            libc::sendto(
                self.file.as_raw_fd(),
                packet.as_ptr().cast(),
                packet.len(),
                SEND_FLAGS,
                std::ptr::null(),
                0,
            )
        };
        // A packet is always sent as a whole.
        is_ready(sent).map(|sent| sent.is_some())
    }

    /// The next packet, if there is one.
    pub(super) fn receive(&mut self) -> Result<Option<&[u8]>, Fault> {
        let mut data = libc::iovec {
            iov_base: self.buffer.as_mut_ptr().cast(),
            iov_len: self.buffer.len(),
        };
        // SAFETY: all fields can be zero.
        let mut message: libc::msghdr = unsafe { mem::zeroed() };
        message.msg_iov = &raw mut data;
        message.msg_iovlen = 1;
        // Without a buffer for them, the kernel closes descriptors that come with the packet.
        // SAFETY: the message points to a buffer of this length, which outlives the call.
        let received =
            unsafe { libc::recvmsg(self.file.as_raw_fd(), &raw mut message, RECEIVE_FLAGS) };
        let Some(len) = is_ready(received)? else {
            return Ok(None);
        };
        // An empty packet looks like this too, and is just as wrong.
        if len == 0 {
            return Err(Fault::Closed);
        }
        if message.msg_flags & libc::MSG_TRUNC != 0 {
            return Err("a packet is too long".into());
        }
        // Also with the credentials of the sender, if whoever has created the socket wanted them.
        if message.msg_flags & libc::MSG_CTRUNC != 0 {
            return Err("there is something besides the data of a packet".into());
        }
        Ok(Some(&self.buffer[..len]))
    }
}

impl AsRawFd for Socket {
    fn as_raw_fd(&self) -> i32 {
        self.file.as_raw_fd()
    }
}

/// `None` if the call has to be made again later.
fn is_ready(result: isize) -> Result<Option<usize>, Fault> {
    if let Ok(len) = usize::try_from(result) {
        return Ok(Some(len));
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::EAGAIN | libc::EINTR) => Ok(None),
        _ => Err(error.into()),
    }
}

/// Waits for one of the events, an error or the end of the connection. It can return earlier. Without
/// a `deadline`, nothing limits it.
pub(super) fn wait(
    socket: &impl AsRawFd,
    events: libc::c_short,
    deadline: Option<Instant>,
) -> Result<(), Fault> {
    let mut entry = libc::pollfd {
        fd: socket.as_raw_fd(),
        events,
        revents: 0,
    };
    let timeout = deadline.map_or(-1, |deadline| {
        let left = deadline.saturating_duration_since(Instant::now());
        // Not less, or this would be called again and again in the last millisecond.
        i32::try_from(left.as_millis() + 1).unwrap_or(i32::MAX)
    });
    // SAFETY: there is one entry, which is valid for the call.
    if unsafe { libc::poll(&raw mut entry, 1, timeout) } < 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EINTR) {
            return Err(error.into());
        }
    }
    Ok(())
}

/// Adds the system calls of a connection to the list of a thread. `files` is how many descriptors the
/// thread itself waits for at once. [`Client::call`](super::Client::call) and the
/// [`Server`](super::Server) wait only for the socket, which is always possible.
pub fn add_calls(allowed: &mut Allowed, files: u32) {
    let without_address = [Argument::Is(3, SEND_FLAGS as u32), Argument::LongIs(4, 0)];
    allowed.add(libc::SYS_sendto, without_address);
    allowed.add(libc::SYS_recvmsg, [Argument::Is(2, RECEIVE_FLAGS as u32)]);
    allowed.add(libc::SYS_poll, [Argument::LongIs(1, 1)]);
    if files != 1 {
        allowed.add(libc::SYS_poll, [Argument::LongIs(1, files)]);
    }
}
