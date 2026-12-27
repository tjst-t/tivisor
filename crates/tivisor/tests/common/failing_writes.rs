//! Lets the writes of another process to its disks fail for a while, as if the host could not do
//! them. This needs no privilege: a filter of the process asks this one about each `pwritev2`.
//!
//! Nothing else of the process uses this system call.

use std::io::{self, IoSliceMut};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};
use std::{mem, ptr, thread};

use crate::descriptors::send_descriptors;

/// Decides about the writes of one process.
pub struct Writes {
    socket: UnixStream,
    /// The number of the error, or 0.
    error: Arc<AtomicI32>,
}

impl Writes {
    /// Call this before the process starts. All its writes have to wait for [`Self::watch`].
    pub fn of(command: &mut Command) -> Self {
        let (socket, for_child) = UnixStream::pair().unwrap();
        let instruction = |code: u32, jf, k| libc::sock_filter {
            code: code as u16,
            jt: 0,
            jf,
            k,
        };
        let ret = libc::BPF_RET | libc::BPF_K;
        // The number of the call is at the start of `seccomp_data`.
        let program = [
            instruction(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, 0, 0),
            instruction(
                libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K,
                1,
                libc::SYS_pwritev2 as u32,
            ),
            instruction(ret, 0, libc::SECCOMP_RET_USER_NOTIF),
            instruction(ret, 0, libc::SECCOMP_RET_ALLOW),
        ];
        // SAFETY: the function makes system calls, which are allowed after a fork, and reserves a
        // little memory, which the C library also allows then.
        unsafe {
            command.pre_exec(move || {
                let listener = install(&program)?;
                send_descriptors(&for_child, b"x", &[listener.as_raw_fd()]).map(drop)
            })
        };
        Self {
            socket,
            error: Arc::default(),
        }
    }

    /// Answers for the process, which has started, until it ends.
    pub fn watch(&self) {
        let listener = receive(&self.socket);
        let error = Arc::clone(&self.error);
        thread::spawn(move || while answer(&listener, &error) {});
    }

    /// From now on, every write fails with this error.
    pub fn fail(&self, error: i32) {
        self.error.store(error, Ordering::SeqCst);
    }

    /// From now on, the kernel does the writes again.
    pub fn work(&self) {
        self.fail(0);
    }
}

/// Adds the filter to this process, and returns the descriptor that gets its questions.
fn install(program: &[libc::sock_filter]) -> io::Result<OwnedFd> {
    let program = libc::sock_fprog {
        len: program.len() as u16,
        filter: program.as_ptr().cast_mut(),
    };
    // SAFETY: this call has no pointers.
    if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0_u64, 0_u64, 0_u64) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the pointers are valid, and the kernel only reads.
    let listener = unsafe {
        libc::syscall(
            libc::SYS_seccomp,
            libc::SECCOMP_SET_MODE_FILTER,
            libc::SECCOMP_FILTER_FLAG_NEW_LISTENER,
            &raw const program,
        )
    };
    match RawFd::try_from(listener) {
        // SAFETY: the kernel has just created it, and nobody else knows it.
        Ok(listener) if listener >= 0 => Ok(unsafe { OwnedFd::from_raw_fd(listener) }),
        _ => Err(io::Error::last_os_error()),
    }
}

/// Receives the one descriptor that [`send_descriptors`] has sent with one byte.
fn receive(socket: &UnixStream) -> OwnedFd {
    let mut byte = [0];
    let mut data = IoSliceMut::new(&mut byte);
    // As numbers of 64 bits, because a control message has to be aligned like them.
    let mut control = [0_u64; 4];
    // SAFETY: all fields can be zero.
    let mut message: libc::msghdr = unsafe { mem::zeroed() };
    message.msg_iov = ptr::from_mut(&mut data).cast();
    message.msg_iovlen = 1;
    message.msg_control = control.as_mut_ptr().cast();
    message.msg_controllen = size_of_val(&control) as _;
    // SAFETY: the message points to buffers with the given lengths.
    let received =
        unsafe { libc::recvmsg(socket.as_raw_fd(), &raw mut message, libc::MSG_CMSG_CLOEXEC) };
    assert_eq!(received, 1, "{}", io::Error::last_os_error());
    // SAFETY: the kernel has filled the message. If there is a header, it is complete.
    unsafe {
        let header = libc::CMSG_FIRSTHDR(&raw const message);
        assert!(!header.is_null(), "there is no descriptor");
        assert_eq!((*header).cmsg_type, libc::SCM_RIGHTS);
        OwnedFd::from_raw_fd(libc::CMSG_DATA(header).cast::<RawFd>().read_unaligned())
    }
}

/// Answers one question. Returns false if the process has ended.
fn answer(listener: &OwnedFd, error: &AtomicI32) -> bool {
    let mut ready = libc::pollfd {
        fd: listener.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: the pointer is valid for one entry.
    let count = unsafe { libc::poll(&raw mut ready, 1, -1) };
    if count < 0 || ready.revents & libc::POLLIN == 0 {
        return count < 0;
    }
    // SAFETY: all fields can be zero, and the kernel wants that.
    let mut question: libc::seccomp_notif = unsafe { mem::zeroed() };
    // SAFETY: the pointer is valid for what the kernel writes.
    let result = unsafe {
        libc::ioctl(
            listener.as_raw_fd(),
            libc::SECCOMP_IOCTL_NOTIF_RECV,
            &raw mut question,
        )
    };
    if result != 0 {
        // A signal has ended the call of the process.
        return true;
    }
    let error = error.load(Ordering::SeqCst);
    let answer = libc::seccomp_notif_resp {
        id: question.id,
        val: 0,
        error: -error,
        flags: match error {
            0 => libc::SECCOMP_USER_NOTIF_FLAG_CONTINUE as u32,
            _ => 0,
        },
    };
    // SAFETY: the pointer is valid for what the kernel reads. If this fails, the call has ended.
    unsafe {
        libc::ioctl(
            listener.as_raw_fd(),
            libc::SECCOMP_IOCTL_NOTIF_SEND,
            &raw const answer,
        )
    };
    true
}
