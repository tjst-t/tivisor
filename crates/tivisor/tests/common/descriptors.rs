//! Sends descriptors to another process.

use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;

/// Sends data together with descriptors, in one call. Returns how much of the data was sent.
pub fn send_descriptors(
    socket: &UnixStream,
    data: &[u8],
    descriptors: &[RawFd],
) -> io::Result<usize> {
    send_with_flags(socket, data, descriptors, 0)
}

/// The same, with more flags of `sendmsg`.
pub fn send_with_flags(
    socket: &UnixStream,
    data: &[u8],
    descriptors: &[RawFd],
    flags: libc::c_int,
) -> io::Result<usize> {
    let size = size_of_val(descriptors) as u32;
    // SAFETY: these only calculate.
    let (space, length) = unsafe { (libc::CMSG_SPACE(size), libc::CMSG_LEN(size)) };
    // As numbers of 64 bits, because a control message has to be aligned like them.
    let mut control = vec![0_u64; space.div_ceil(8) as usize];
    let mut data = libc::iovec {
        iov_base: data.as_ptr().cast_mut().cast(),
        iov_len: data.len(),
    };
    // SAFETY: all fields can be zero.
    let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
    message.msg_iov = &mut data;
    message.msg_iovlen = 1;
    if !descriptors.is_empty() {
        message.msg_control = control.as_mut_ptr().cast();
        message.msg_controllen = space as _;
        // SAFETY: there is room for one control message with these descriptors.
        unsafe {
            let header = libc::CMSG_FIRSTHDR(&message);
            (*header).cmsg_level = libc::SOL_SOCKET;
            (*header).cmsg_type = libc::SCM_RIGHTS;
            (*header).cmsg_len = length as _;
            let numbers = libc::CMSG_DATA(header).cast::<RawFd>();
            numbers.copy_from_nonoverlapping(descriptors.as_ptr(), descriptors.len());
        }
    }
    // SAFETY: the message points to buffers with the given lengths.
    let sent = unsafe { libc::sendmsg(socket.as_raw_fd(), &message, libc::MSG_NOSIGNAL | flags) };
    usize::try_from(sent).map_err(|_| io::Error::last_os_error())
}
