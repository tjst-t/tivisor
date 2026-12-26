//! The tap device of the host (S-N2, D-39).

use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::NicError;
use super::header::{HEADER_LEN, Offloads};

/// The operations of a tap. The tests replace them. None of them waits for a frame or for room.
pub(in super::super) trait Tap: Send + Sync {
    /// Reads one frame with its header. Returns the number of bytes in the ranges. The rest of
    /// a longer frame is lost. The error is [`io::ErrorKind::WouldBlock`] if there is no frame.
    ///
    /// # Safety
    ///
    /// The ranges must be valid for writes until this returns.
    unsafe fn receive(&self, ranges: &[libc::iovec]) -> io::Result<usize>;

    /// Sends one frame with its header. The error is [`io::ErrorKind::WouldBlock`] if there is
    /// no room.
    ///
    /// # Safety
    ///
    /// The ranges must be valid for reads until this returns.
    unsafe fn send(&self, ranges: &[libc::iovec]) -> io::Result<usize>;

    /// Whether the tap can still be used. This changes nothing, so another VM may use it.
    fn check(&self) -> Result<(), NicError>;

    /// Prepares the tap for frames, and sets what those from [`Self::receive`] may leave to the
    /// guest. This can take long, because the host may have a lock for all of its networks.
    fn set_offloads(&self, offloads: Offloads) -> io::Result<()>;
}

/// Memory of the VMM for a system call.
pub(super) fn range(bytes: &mut [u8]) -> libc::iovec {
    libc::iovec {
        iov_base: bytes.as_mut_ptr().cast(),
        iov_len: bytes.len(),
    }
}

/// Repeats a call that a signal has interrupted.
fn repeat(mut call: impl FnMut() -> isize) -> io::Result<usize> {
    loop {
        match usize::try_from(call()) {
            Ok(count) => return Ok(count),
            Err(_) => {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
        }
    }
}

/// The real operations.
pub(in super::super) struct HostTap {
    pub(in super::super) file: Arc<OwnedFd>,
    /// The tap has the length of the header. It never changes again, and the guest decides how
    /// often the offloads do, so this saves calls.
    has_header_len: AtomicBool,
}

impl HostTap {
    /// Checks a descriptor, and prepares the tap.
    pub(in super::super) fn new(file: Arc<OwnedFd>) -> Result<Self, NicError> {
        let tap = Self::without_changes(file)?;
        // The guest of every host sees the same features (S-N1). The device sets what the
        // driver has chosen when it starts.
        tap.set_offloads(Offloads::ALL).map_err(|e| {
            if e.raw_os_error() == Some(libc::EINVAL) {
                NicError::NoOffloads
            } else {
                NicError::Host(e)
            }
        })?;
        Ok(tap)
    }

    /// Only checks a descriptor. [`Tap::set_offloads`] prepares the tap later.
    ///
    /// The host has no way to ask for the offloads that it supports, except to set them.
    pub(in super::super) fn without_changes(file: Arc<OwnedFd>) -> Result<Self, NicError> {
        // SAFETY: the call has no memory operand.
        let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
        if flags < 0 {
            return Err(io::Error::last_os_error().into());
        }
        if flags & libc::O_ACCMODE != libc::O_RDWR {
            return Err(NicError::Access);
        }
        if flags & libc::O_NONBLOCK == 0 {
            return Err(NicError::Blocks);
        }
        let tap = Self::unchecked(file);
        tap.check()?;
        Ok(tap)
    }

    /// The tests also use this for sockets.
    pub(in super::super) fn unchecked(file: Arc<OwnedFd>) -> Self {
        Self {
            file,
            has_header_len: AtomicBool::new(false),
        }
    }

    fn set_header_len(&self) -> io::Result<()> {
        let len = HEADER_LEN as libc::c_int;
        // SAFETY: the kernel only reads the number.
        check(unsafe { libc::ioctl(self.file.as_raw_fd(), libc::TUNSETVNETHDRSZ, &raw const len) })
    }
}

fn check(result: libc::c_int) -> io::Result<()> {
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// The flags with which the interface was opened.
fn mode(file: BorrowedFd<'_>) -> Result<libc::c_int, NicError> {
    // SAFETY: all bytes of this structure can be zero.
    let mut request: libc::ifreq = unsafe { std::mem::zeroed() };
    // SAFETY: the kernel writes only the structure.
    let result = unsafe { libc::ioctl(file.as_raw_fd(), libc::TUNGETIFF, &raw mut request) };
    check(result).map_err(|e| match e.raw_os_error() {
        // Another kind of file.
        Some(libc::ENOTTY | libc::EINVAL) => NicError::NotATap,
        Some(libc::EBADFD) => NicError::NoInterface,
        _ => NicError::Host(e),
    })?;
    // SAFETY: the kernel has set the flags, and before that they were zero.
    Ok(unsafe { request.ifr_ifru.ifru_flags }.into())
}

fn check_mode(mode: libc::c_int) -> Result<(), NicError> {
    let has = |flag| mode & flag != 0;
    if !has(libc::IFF_TAP) || has(libc::IFF_TUN) {
        return Err(NicError::NotATap);
    }
    if !has(libc::IFF_VNET_HDR) {
        return Err(NicError::Mode("IFF_VNET_HDR is missing"));
    }
    if has(libc::IFF_DETACH_QUEUE) {
        return Err(NicError::Mode("the queue is detached"));
    }
    Ok(())
}

impl Tap for HostTap {
    unsafe fn receive(&self, ranges: &[libc::iovec]) -> io::Result<usize> {
        let count = ranges.len() as libc::c_int;
        // SAFETY: the caller guarantees that the ranges are valid for writes.
        repeat(|| unsafe { libc::readv(self.file.as_raw_fd(), ranges.as_ptr(), count) })
    }

    unsafe fn send(&self, ranges: &[libc::iovec]) -> io::Result<usize> {
        let count = ranges.len() as libc::c_int;
        // SAFETY: the caller guarantees that the ranges are valid for reads.
        repeat(|| unsafe { libc::writev(self.file.as_raw_fd(), ranges.as_ptr(), count) })
    }

    fn check(&self) -> Result<(), NicError> {
        check_mode(mode(self.file.as_fd())?)
    }

    fn set_offloads(&self, offloads: Offloads) -> io::Result<()> {
        // A restore does not change the tap, so this can be the first change.
        if !self.has_header_len.load(Ordering::Relaxed) {
            self.set_header_len()?;
            self.has_header_len.store(true, Ordering::Relaxed);
        }
        let mut flags = 0;
        for (is_set, flag) in [
            (offloads.checksum, libc::TUN_F_CSUM),
            (offloads.tcp4, libc::TUN_F_TSO4),
            (offloads.tcp6, libc::TUN_F_TSO6),
        ] {
            if is_set {
                flags |= libc::c_ulong::from(flag);
            }
        }
        // SAFETY: the argument is a number.
        check(unsafe { libc::ioctl(self.file.as_raw_fd(), libc::TUNSETOFFLOAD, flags) })
    }
}

#[cfg(test)]
mod tests {
    use std::fs::OpenOptions;
    use std::os::unix::fs::OpenOptionsExt;

    use super::*;

    #[test]
    fn only_a_tap_with_headers_is_accepted() {
        let complete = libc::IFF_TAP | libc::IFF_NO_PI | libc::IFF_VNET_HDR;
        assert!(check_mode(complete).is_ok());
        assert!(check_mode(complete | libc::IFF_MULTI_QUEUE).is_ok());
        for (mode, expected) in [
            (complete & !libc::IFF_TAP | libc::IFF_TUN, "not a tap"),
            (complete & !libc::IFF_TAP, "not a tap"),
            (complete & !libc::IFF_VNET_HDR, "IFF_VNET_HDR is missing"),
            (complete | libc::IFF_DETACH_QUEUE, "the queue is detached"),
        ] {
            let error = check_mode(mode).unwrap_err().to_string();
            assert!(error.contains(expected), "{error}");
        }
    }

    #[test]
    fn other_files_are_refused() {
        let open = |write, flags| {
            let mut options = OpenOptions::new();
            let options = options.read(true).write(write).custom_flags(flags);
            let file = options.open("/dev/null").unwrap();
            HostTap::new(Arc::new(file.into())).err().unwrap()
        };
        assert!(matches!(open(false, libc::O_NONBLOCK), NicError::Access));
        assert!(matches!(open(true, 0), NicError::Blocks));
        assert!(matches!(open(true, libc::O_NONBLOCK), NicError::NotATap));
    }
}
