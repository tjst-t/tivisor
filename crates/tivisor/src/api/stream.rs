//! The socket of one connection: receives data with descriptors, and closes them and itself.
//!
//! The kernel closes the files of descriptors that nobody has received, on the thread that reads past
//! them or closes the socket. That can take as long as a file system wants, like any other close. So
//! this looks before it does either (4.1): nothing here closes a file of the client.

use std::io::{self, ErrorKind};
use std::mem::{self, MaybeUninit};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::ptr;

use super::descriptors::{Closer, Descriptor};

/// How many descriptors one request can have.
pub(super) const MAX_DESCRIPTORS: usize = 4;

/// The bytes of [`MAX_DESCRIPTORS`] numbers.
const NUMBERS: u32 = (MAX_DESCRIPTORS * mem::size_of::<libc::c_int>()) as u32;
/// The room for one control message with them. It is exactly full then, so one more descriptor
/// does not fit, even with the padding of the message.
// SAFETY: this only calculates.
const CONTROL_SIZE: usize = unsafe { libc::CMSG_SPACE(NUMBERS) } as usize;
const _: () = {
    // SAFETY: this only calculates.
    assert!(unsafe { libc::CMSG_LEN(NUMBERS) } as usize == CONTROL_SIZE);
};

/// Flags of `recvmsg`. It never waits, and no other program inherits the descriptors.
pub(super) const RECEIVE_FLAGS: libc::c_int = libc::MSG_DONTWAIT | libc::MSG_CMSG_CLOEXEC;
/// The same, and everything stays there for the next call.
pub(super) const PEEK_FLAGS: libc::c_int = RECEIVE_FLAGS | libc::MSG_PEEK;

/// How much is thrown away at once, and in how many parts at most, before the other connections get
/// their turn.
const PART: usize = 16 * 1024;
const PARTS: usize = 16;

/// What [`Stream::receive`] has got.
#[derive(Debug)]
pub(super) enum Received {
    /// The length can be less than what is there.
    Data {
        length: usize,
        descriptors: Vec<Descriptor>,
    },
    /// The other side sends nothing any more.
    End,
    /// There are descriptors, but too many others have to be closed first. Nothing was read.
    NoRoom,
    /// There are descriptors that nobody may send now, or too many. The connection has to be closed:
    /// they are still there.
    Refused,
}

/// How far [`Stream::close`] has come.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Closing {
    /// It is closed, or another thread does that.
    Done,
    /// There is more to throw away.
    Unfinished,
    /// The other thread has to close it, but too much waits there already.
    NoRoom,
}

/// A connection with a client.
#[derive(Debug)]
pub(super) struct Stream {
    /// `None` after it was closed.
    socket: Option<OwnedFd>,
    closer: Closer,
    /// [`Self::look`] sees everything that the client can have sent. Otherwise this must not read, and
    /// not close the socket itself.
    is_clear: bool,
    is_shut: bool,
}

impl AsFd for Stream {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.socket().as_fd()
    }
}

impl Drop for Stream {
    /// For the end of the thread, also after a panic: everything else calls [`Self::close`] until it
    /// is done.
    fn drop(&mut self) {
        if let Some(socket) = self.socket.take() {
            // The client learns it at once. An error changes nothing.
            let _ = shut(&socket);
            drop(self.closer.keep(socket));
        }
    }
}

impl Stream {
    pub(super) fn new(socket: OwnedFd, closer: &Closer) -> Self {
        Self {
            // Before the first look.
            is_clear: put_in_line(&socket).is_ok(),
            socket: Some(socket),
            closer: closer.clone(),
            is_shut: false,
        }
    }

    pub(super) fn socket(&self) -> &OwnedFd {
        self.socket.as_ref().expect("nobody uses it after the end")
    }

    /// Receives what is there, up to the length of the buffer. If there are descriptors, `accepts`
    /// decides with the data whether they can belong to a request.
    pub(super) fn receive(
        &self,
        buffer: &mut [u8],
        accepts: impl Fn(&[u8]) -> bool,
    ) -> io::Result<Received> {
        if !self.is_clear {
            return Ok(Received::Refused);
        }
        let seen = self.look(buffer)?;
        if !seen.is_truncated {
            return self.take(buffer, seen.length, Vec::new());
        }
        if !accepts(&buffer[..seen.length]) {
            return Ok(Received::Refused);
        }
        if !self.closer.has_room(MAX_DESCRIPTORS) {
            return Ok(Received::NoRoom);
        }
        let (seen, descriptors) = self.copy(buffer)?;
        // Without any, it was something else that came with the data. But if some are missing, that can
        // be all of them, because this process has too many.
        let is_whole = !seen.is_truncated;
        if !is_whole || !(descriptors.is_empty() || accepts(&buffer[..seen.length])) {
            return Ok(Received::Refused);
        }
        self.take(buffer, seen.length, descriptors)
    }

    /// What the next call would receive. If there are descriptors, it is [truncated]. If the buffer is
    /// full, they can also be those of the message after it.
    ///
    /// [truncated]: Transfer::is_truncated
    pub(super) fn look(&self, buffer: &mut [u8]) -> io::Result<Transfer> {
        transfer(self.socket(), buffer, PEEK_FLAGS, None)
    }

    /// The same, with copies of the descriptors. The files stay open when the others are thrown away.
    fn copy(&self, buffer: &mut [u8]) -> io::Result<(Transfer, Vec<Descriptor>)> {
        let mut descriptors = Vec::new();
        let mut keep = |file| descriptors.push(self.closer.keep(file));
        let seen = transfer(self.socket(), buffer, PEEK_FLAGS, Some(&mut keep))?;
        Ok((seen, descriptors))
    }

    /// Reads what was seen, and nothing that has come since: that can have descriptors.
    pub(super) fn take(
        &self,
        buffer: &mut [u8],
        length: usize,
        mut descriptors: Vec<Descriptor>,
    ) -> io::Result<Received> {
        if length == 0 {
            return Ok(Received::End);
        }
        let taken = transfer(self.socket(), &mut buffer[..length], RECEIVE_FLAGS, None)?;
        if !taken.is_truncated {
            // They are those of the next message, where they still are.
            descriptors.clear();
        }
        if taken.length != length && !descriptors.is_empty() {
            // Nobody knows whether they belong to this part.
            return Ok(Received::Refused);
        }
        Ok(Received::Data {
            length: taken.length,
            descriptors,
        })
    }

    /// Closes the connection, or does a part of that. Nobody may use it after the first call, and
    /// `epoll` must not have it any more.
    pub(super) fn close(&mut self) -> Closing {
        let Some(socket) = &self.socket else {
            return Closing::Done;
        };
        if !self.is_shut {
            // From here on, the client cannot send anything.
            self.is_shut = true;
            self.is_clear &= shut(socket).is_ok();
        }
        if self.is_clear {
            match self.throw_away() {
                Left::Nothing => {
                    self.socket = None;
                    return Closing::Done;
                }
                Left::Data => return Closing::Unfinished,
                Left::Descriptors => {}
            }
        }
        if !self.closer.has_room(1) {
            return Closing::NoRoom;
        }
        let socket = self.socket.take().expect("it is still there");
        drop(self.closer.keep(socket));
        Closing::Done
    }

    /// Reads without using it, up to the first descriptor.
    fn throw_away(&self) -> Left {
        let mut buffer = [0; PART];
        for _ in 0..PARTS {
            let length = match self.look(&mut buffer) {
                // This is only reported once, and only after all data.
                Err(e) if e.kind() == ErrorKind::ConnectionReset => continue,
                Ok(seen) if !seen.is_truncated => seen.length,
                // Nobody knows what is there if it fails.
                Ok(_) | Err(_) => return Left::Descriptors,
            };
            if length == 0 {
                return Left::Nothing;
            }
            if self.take(&mut buffer, length, Vec::new()).is_err() {
                return Left::Descriptors;
            }
        }
        Left::Data
    }
}

/// What is still there of a connection that ends.
enum Left {
    Nothing,
    Data,
    /// Or nobody knows it.
    Descriptors,
}

/// One call of `recvmsg`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Transfer {
    /// 0 is the end of what the other side sends.
    pub(super) length: usize,
    /// There was more than data, and there was no room for all of it.
    pub(super) is_truncated: bool,
}

/// Receives once. `keep` gets the descriptors. Without it, there is no room for them.
fn transfer(
    socket: &OwnedFd,
    buffer: &mut [u8],
    flags: libc::c_int,
    keep: Option<&mut dyn FnMut(OwnedFd)>,
) -> io::Result<Transfer> {
    /// Aligned like a control message.
    #[repr(C)]
    union Control {
        header: libc::cmsghdr,
        bytes: [u8; CONTROL_SIZE],
    }
    let mut control = MaybeUninit::<Control>::zeroed();
    let mut data = libc::iovec {
        iov_base: buffer.as_mut_ptr().cast(),
        iov_len: buffer.len(),
    };
    // SAFETY: all fields can be zero.
    let mut message: libc::msghdr = unsafe { mem::zeroed() };
    message.msg_iov = &mut data;
    message.msg_iovlen = 1;
    if keep.is_some() {
        message.msg_control = control.as_mut_ptr().cast();
        message.msg_controllen = CONTROL_SIZE as _;
    }
    // SAFETY: the message points to two buffers with the given lengths, which outlive the call.
    let length = unsafe { libc::recvmsg(socket.as_raw_fd(), &mut message, flags) };
    if length < 0 {
        return Err(io::Error::last_os_error());
    }

    // Before anything else is checked, so that none is forgotten.
    if let Some(keep) = keep {
        // SAFETY: the kernel has set the length of the control messages, which are in `control`.
        let mut header = unsafe { libc::CMSG_FIRSTHDR(&message) };
        while !header.is_null() {
            // SAFETY: it is a control message in `control`, which is aligned for it.
            let (level, kind, size) = unsafe {
                (
                    (*header).cmsg_level,
                    (*header).cmsg_type,
                    (*header).cmsg_len,
                )
            };
            if (level, kind) == (libc::SOL_SOCKET, libc::SCM_RIGHTS) {
                // SAFETY: this only calculates.
                let size = size - unsafe { libc::CMSG_LEN(0) } as usize;
                for i in 0..size / mem::size_of::<libc::c_int>() {
                    // SAFETY: the kernel has written this many numbers, maybe without alignment.
                    // Each is a new descriptor without another owner.
                    keep(unsafe {
                        let number = libc::CMSG_DATA(header).cast::<libc::c_int>().add(i);
                        OwnedFd::from_raw_fd(ptr::read_unaligned(number))
                    });
                }
            }
            // SAFETY: as above.
            header = unsafe { libc::CMSG_NXTHDR(&message, header) };
        }
    }
    Ok(Transfer {
        length: length as usize,
        is_truncated: message.msg_flags & libc::MSG_CTRUNC != 0,
    })
}

/// Everything that a client sends is a part of its requests, in the order in which it was sent.
fn put_in_line(socket: &OwnedFd) -> io::Result<()> {
    let is_on: libc::c_int = 1;
    // SAFETY: the value is valid for its size.
    check(unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_OOBINLINE,
            (&raw const is_on).cast(),
            mem::size_of_val(&is_on) as libc::socklen_t,
        )
    })
}

/// Ends both directions. The client still gets what was sent to it.
fn shut(socket: &OwnedFd) -> io::Result<()> {
    // SAFETY: the call has no memory operand.
    check(unsafe { libc::shutdown(socket.as_raw_fd(), libc::SHUT_RDWR) })
}

fn check(result: libc::c_int) -> io::Result<()> {
    match result {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}
