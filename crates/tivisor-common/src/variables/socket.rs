//! The system calls for a connection. None of them waits, except [`wait`].

use std::os::fd::{AsRawFd, OwnedFd};
use std::time::{Duration, Instant};
use std::{io, mem};

use super::Fault;
use super::packet::MAX_PACKET;
use crate::seccomp::{Allowed, Argument};

pub(super) const SEND_FLAGS: libc::c_int = libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL;
const RECEIVE_FLAGS: libc::c_int = libc::MSG_DONTWAIT;
/// Since Linux 6.16. The crate `libc` does not have it yet.
pub(super) const SO_PASSRIGHTS: libc::c_int = 83;

/// A connected socket of the right type.
#[derive(Debug)]
pub(super) struct Socket {
    file: OwnedFd,
    buffer: Box<[u8]>,
}

impl Socket {
    /// Fails if it is another file, or if it is not connected.
    pub(super) fn new(file: OwnedFd) -> io::Result<Self> {
        check_connected(&file)?;
        refuse_descriptors(&file)?;
        Ok(Self::with_buffer(file))
    }

    /// The same for a socket that has just arrived, with the few system calls that are left then. If
    /// it is not connected, the first packet fails. Whoever has sent it has to refuse descriptors.
    pub(super) fn received(file: OwnedFd) -> io::Result<Self> {
        check_type(&file)?;
        Ok(Self::with_buffer(file))
    }

    fn with_buffer(file: OwnedFd) -> Self {
        Self {
            file,
            buffer: vec![0; MAX_PACKET].into(),
        }
    }

    /// Sends a packet. Returns false if there is no room for it now.
    pub(super) fn send(&self, packet: &[u8]) -> Result<bool, Fault> {
        send(&self.file, packet)
    }

    /// The next packet, if there is one.
    ///
    /// After the end of the connection was seen, a packet that has arrived can still be there, if the
    /// other process has sent it and ended at this moment. So this looks once more, and only once.
    /// Nothing can be added after the end.
    pub(super) fn receive(&mut self) -> Result<Option<&[u8]>, Fault> {
        let len = match self.receive_once()? {
            Some(0) => self.receive_once()?.unwrap_or(0),
            Some(len) => len,
            None => return Ok(None),
        };
        // An empty packet looks like the end too, and is just as wrong. With another packet after it,
        // it is ignored. That does no harm, and the two cannot be told apart.
        match len {
            0 => Err(Fault::Closed),
            len => Ok(Some(&self.buffer[..len])),
        }
    }

    /// Puts the next packet into the buffer. Its length is 0 at the end.
    fn receive_once(&mut self) -> Result<Option<usize>, Fault> {
        let mut data = libc::iovec {
            iov_base: self.buffer.as_mut_ptr().cast(),
            iov_len: self.buffer.len(),
        };
        // SAFETY: all fields can be zero.
        let mut message: libc::msghdr = unsafe { mem::zeroed() };
        message.msg_iov = &raw mut data;
        message.msg_iovlen = 1;
        // Without a buffer for them, the kernel closes descriptors that come with the packet. That
        // happens in this thread, and can take long. See `refuse_descriptors`.
        // SAFETY: the message points to a buffer of this length, which outlives the call.
        let received =
            unsafe { libc::recvmsg(self.file.as_raw_fd(), &raw mut message, RECEIVE_FLAGS) };
        let Some(len) = is_ready(received)? else {
            return Ok(None);
        };
        if message.msg_flags & libc::MSG_TRUNC != 0 {
            return Err("a packet is too long".into());
        }
        // Also with the credentials of the sender, if whoever has created the socket wanted them.
        if message.msg_flags & libc::MSG_CTRUNC != 0 {
            return Err("there is something besides the data of a packet".into());
        }
        Ok(Some(len))
    }
}

/// What [`check_type`] reads.
pub(super) const TYPE_OPTIONS: [libc::c_int; 2] = [libc::SO_DOMAIN, libc::SO_TYPE];

/// Fails if it is another file than a UNIX socket of the right type.
fn check_type(file: &OwnedFd) -> io::Result<()> {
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
    let [domain, kind] = TYPE_OPTIONS;
    if option(domain)? != libc::AF_UNIX || option(kind)? != libc::SOCK_SEQPACKET {
        let text = "this is no UNIX socket of the type SOCK_SEQPACKET";
        return Err(io::Error::new(io::ErrorKind::InvalidInput, text));
    }
    Ok(())
}

/// Fails if it is another file than a UNIX socket of the right type, or if it is not connected.
pub(super) fn check_connected(file: &OwnedFd) -> io::Result<()> {
    check_type(file)?;
    // This also fails for a socket that waits for connections.
    let mut address = mem::MaybeUninit::<libc::sockaddr_un>::uninit();
    let mut len = size_of::<libc::sockaddr_un>() as libc::socklen_t;
    // SAFETY: the kernel writes at most `len` bytes to the address, which nobody reads.
    let result =
        unsafe { libc::getpeername(file.as_raw_fd(), address.as_mut_ptr().cast(), &raw mut len) };
    crate::check(result.into())?;
    Ok(())
}

/// Sends a packet. Returns false if there is no room for it now.
pub(super) fn send(file: &OwnedFd, packet: &[u8]) -> Result<bool, Fault> {
    // SAFETY: the packet is valid for the call, and there is no address.
    let sent = unsafe {
        libc::sendto(
            file.as_raw_fd(),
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

/// From now on, the other process gets an error if it sends descriptors.
///
/// Otherwise, the kernel closes them in the thread that receives the packet, also without a buffer for
/// them. To close some files takes as long as the other process wants, so it could make this one wait
/// longer than any time limit. **Without this option of the kernel, the limits only hold because the
/// other process cannot send descriptors**: [`add_calls`] does not allow `sendmsg`. They also hold only
/// for what is sent after this.
pub(super) fn refuse_descriptors(file: &OwnedFd) -> io::Result<()> {
    let value: libc::c_int = 0;
    // SAFETY: the value is valid for the call.
    let result = unsafe {
        libc::setsockopt(
            file.as_raw_fd(),
            libc::SOL_SOCKET,
            SO_PASSRIGHTS,
            (&raw const value).cast(),
            size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    unless_missing(crate::check(result.into()))
}

/// Accepts the error of an older kernel, which does not have the option.
pub(super) fn unless_missing(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(e) if e.raw_os_error() == Some(libc::ENOPROTOOPT) => Ok(()),
        result => result,
    }
}

impl AsRawFd for Socket {
    fn as_raw_fd(&self) -> i32 {
        self.file.as_raw_fd()
    }
}

/// `None` if the call has to be made again later.
pub(super) fn is_ready(result: isize) -> Result<Option<usize>, Fault> {
    if let Ok(len) = usize::try_from(result) {
        return Ok(Some(len));
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::EAGAIN | libc::EINTR) => Ok(None),
        _ => Err(error.into()),
    }
}

/// The time for `poll`. Never less than what is left, or `poll` would be called again and again in the
/// last millisecond.
pub(super) fn milliseconds(left: Duration) -> libc::c_int {
    libc::c_int::try_from(left.as_millis() + 1).unwrap_or(libc::c_int::MAX)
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
        milliseconds(deadline.saturating_duration_since(Instant::now()))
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
///
/// No call here can send descriptors, and nobody may add one, such as `sendmsg`, `sendmmsg` or those of
/// `io_uring`: the time limits of the other side depend on it (4.1).
pub fn add_calls(allowed: &mut Allowed, files: u32) {
    let without_address = [Argument::Is(3, SEND_FLAGS as u32), Argument::LongIs(4, 0)];
    allowed.add(libc::SYS_sendto, without_address);
    allowed.add(libc::SYS_recvmsg, [Argument::Is(2, RECEIVE_FLAGS as u32)]);
    allowed.add(libc::SYS_poll, [Argument::LongIs(1, 1)]);
    if files != 1 {
        allowed.add(libc::SYS_poll, [Argument::LongIs(1, files)]);
    }
}
