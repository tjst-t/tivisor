//! Receives data with descriptors, and closes them.
//!
//! A descriptor can be of any file. Closing it can take as long as its file system wants, so
//! only the thread `api-close` does that. [`Descriptor`] ensures it whatever happens.

use std::fs::File;
use std::mem::{self, MaybeUninit};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Sender};
use std::{io, ptr};

use crate::seccomp::{self, Allowed};

/// How many descriptors one request can have.
pub(super) const MAX_DESCRIPTORS: usize = 4;
/// How many descriptors can wait to be closed before no more are received. Those of requests that
/// are not complete yet come later, so with 16 connections there can be up to 124.
const MAX_CLOSING: usize = 64;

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

/// The thread that closes descriptors. It ends when nobody has a copy of this any more.
#[derive(Debug, Clone)]
pub(super) struct Closer {
    queue: Sender<OwnedFd>,
    /// Those in the queue, and the one that is being closed.
    waiting: Arc<AtomicUsize>,
}

/// The system calls of the thread `api-close`. It only waits and closes, for which everything has
/// the calls.
pub(super) fn allowed() -> Allowed {
    Allowed::common().always()
}

impl Closer {
    pub(super) fn new() -> io::Result<Self> {
        let (queue, descriptors) = mpsc::channel::<OwnedFd>();
        let waiting = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&waiting);
        seccomp::spawn("api-close", allowed(), move || {
            for descriptor in descriptors {
                drop(descriptor);
                counter.fetch_sub(1, Ordering::Release);
            }
        })?;
        Ok(Self { queue, waiting })
    }

    /// Whether the descriptors of one more request can be closed later.
    pub(super) fn has_room(&self) -> bool {
        self.waiting.load(Ordering::Acquire) + MAX_DESCRIPTORS <= MAX_CLOSING
    }

    /// Without a thread. The descriptors stay in the queue that this returns.
    #[cfg(test)]
    pub(super) fn stuck() -> (Self, mpsc::Receiver<OwnedFd>) {
        let (queue, descriptors) = mpsc::channel();
        let waiting = Arc::default();
        (Self { queue, waiting }, descriptors)
    }
}

/// A descriptor from a client. When it is dropped, [`Closer`] closes it.
#[derive(Debug)]
pub(super) struct Descriptor {
    /// Only `None` while this is dropped.
    file: Option<File>,
    closer: Closer,
}

impl Descriptor {
    /// It can be anything that has a descriptor, so whoever uses it checks it first.
    pub(super) fn file(&self) -> &File {
        self.file.as_ref().expect("only the drop takes it")
    }
}

impl Drop for Descriptor {
    fn drop(&mut self) {
        if let Some(file) = self.file.take() {
            self.closer.waiting.fetch_add(1, Ordering::Relaxed);
            // The thread only ends early if it has a defect. Then this closes the descriptor.
            let _ = self.closer.queue.send(file.into());
        }
    }
}

/// What [`receive`] has got.
#[derive(Debug)]
pub(super) struct Received {
    /// 0 is the end of what the other side sends.
    pub(super) length: usize,
    pub(super) descriptors: Vec<Descriptor>,
    /// There were more descriptors than this may receive. The kernel has closed those.
    pub(super) is_truncated: bool,
}

/// Flags of `recvmsg`. It never waits, and no other program inherits the descriptors.
pub(super) const RECEIVE_FLAGS: libc::c_int = libc::MSG_DONTWAIT | libc::MSG_CMSG_CLOEXEC;

/// Receives what is there, up to the length of the buffer.
pub(super) fn receive(
    socket: &OwnedFd,
    buffer: &mut [u8],
    closer: &Closer,
) -> io::Result<Received> {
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
    if closer.has_room() {
        message.msg_control = control.as_mut_ptr().cast();
        message.msg_controllen = CONTROL_SIZE as _;
    }
    // SAFETY: the message points to two buffers with the given lengths, which outlive the call.
    let length = unsafe { libc::recvmsg(socket.as_raw_fd(), &mut message, RECEIVE_FLAGS) };
    if length < 0 {
        return Err(io::Error::last_os_error());
    }

    // Before anything else is checked, so that none is forgotten.
    let mut descriptors = Vec::new();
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
                let file = unsafe {
                    let number = libc::CMSG_DATA(header).cast::<libc::c_int>().add(i);
                    OwnedFd::from_raw_fd(ptr::read_unaligned(number))
                };
                descriptors.push(Descriptor {
                    file: Some(file.into()),
                    closer: closer.clone(),
                });
            }
        }
        // SAFETY: as above.
        header = unsafe { libc::CMSG_NXTHDR(&message, header) };
    }
    Ok(Received {
        length: length as usize,
        descriptors,
        is_truncated: message.msg_flags & libc::MSG_CTRUNC != 0,
    })
}
