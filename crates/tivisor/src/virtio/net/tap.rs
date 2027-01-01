//! The tap device of the host (S-N2, D-39).

use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::NicError;
use super::header::{HEADER_LEN, Offloads};
use crate::device_files::DeviceFile;
use crate::received;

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

    /// Whether [`Self::set_offloads`] still has to set the length of the header before that. Once
    /// this is false, it stays so.
    fn needs_header_len(&self) -> bool;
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

/// What the VMM changes in a tap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Setting {
    HeaderLen(libc::c_int),
    /// The flags `TUN_F_*`.
    Offloads(libc::c_ulong),
}

impl Setting {
    fn offloads(offloads: Offloads) -> Self {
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
        Self::Offloads(flags)
    }

    fn apply(self, tap: BorrowedFd<'_>) -> io::Result<()> {
        let tap = tap.as_raw_fd();
        check(match self {
            // SAFETY: the kernel only reads the number.
            Self::HeaderLen(len) => unsafe {
                libc::ioctl(tap, libc::TUNSETVNETHDRSZ, &raw const len)
            },
            // SAFETY: the argument is a number.
            Self::Offloads(flags) => unsafe { libc::ioctl(tap, libc::TUNSETOFFLOAD, flags) },
        })
    }
}

/// Which change of a tap has failed.
#[derive(Debug)]
enum NotSet {
    HeaderLen(io::Error),
    Offloads(io::Error),
}

impl From<NotSet> for io::Error {
    fn from(error: NotSet) -> Self {
        let (what, error) = match error {
            NotSet::HeaderLen(e) => ("the length of the frame header", e),
            NotSet::Offloads(e) => ("the offloads", e),
        };
        Self::new(
            error.kind(),
            format!("cannot set {what} of the tap: {error}"),
        )
    }
}

impl From<NotSet> for NicError {
    fn from(error: NotSet) -> Self {
        match error {
            // This is how the kernel answers if it does not know one of them.
            NotSet::Offloads(e) if e.raw_os_error() == Some(libc::EINVAL) => Self::NoOffloads,
            error => Self::Host(error.into()),
        }
    }
}

/// The real operations.
pub(in super::super) struct HostTap {
    pub(in super::super) file: Arc<DeviceFile>,
    /// The tap has the length of the header. It never changes again, and the guest decides how
    /// often the offloads do, so this saves calls.
    has_header_len: AtomicBool,
}

impl HostTap {
    /// Checks a descriptor, and prepares the tap. `before_change` is called right before the first change,
    /// and its error ends this.
    pub(in super::super) fn new<E: From<NicError>>(
        file: Arc<DeviceFile>,
        before_change: impl FnOnce() -> Result<(), E>,
    ) -> Result<Self, E> {
        let tap = Self::without_changes(file)?;
        before_change()?;
        // The guest of every host sees the same features (S-N1). The device sets what the
        // driver has chosen when it starts.
        tap.set_with(Offloads::ALL, |setting| setting.apply(tap.file.as_fd()))
            .map_err(NicError::from)?;
        Ok(tap)
    }

    /// Only checks a descriptor. [`Tap::set_offloads`] prepares the tap later.
    ///
    /// The host has no way to ask for the offloads that it supports, except to set them.
    pub(in super::super) fn without_changes(file: Arc<DeviceFile>) -> Result<Self, NicError> {
        let flags = received::flags(file.as_fd())?;
        check_access(flags)?;
        if flags & libc::O_NONBLOCK == 0 {
            return Err(NicError::Blocks);
        }
        let tap = Self::unchecked(file);
        tap.check()?;
        Ok(tap)
    }

    /// The tests also use this for sockets.
    pub(in super::super) fn unchecked(file: Arc<DeviceFile>) -> Self {
        Self {
            file,
            has_header_len: AtomicBool::new(false),
        }
    }

    /// [`Tap::set_offloads`] with `apply` for each system call.
    fn set_with(
        &self,
        offloads: Offloads,
        mut apply: impl FnMut(Setting) -> io::Result<()>,
    ) -> Result<(), NotSet> {
        // A restore does not change the tap, so this can be the first change.
        if self.needs_header_len() {
            let len = Setting::HeaderLen(HEADER_LEN as libc::c_int);
            apply(len).map_err(NotSet::HeaderLen)?;
            self.has_header_len.store(true, Ordering::Relaxed);
        }
        apply(Setting::offloads(offloads)).map_err(NotSet::Offloads)
    }
}

fn check_access(flags: libc::c_int) -> Result<(), NicError> {
    match flags & libc::O_ACCMODE {
        libc::O_RDWR => Ok(()),
        _ => Err(NicError::Access),
    }
}

/// Adds `O_NONBLOCK` to a tap that somebody else has opened, with the flags from [`check_received`]. That
/// belongs to the open file, and not to the tap, so a restore can do this too.
pub(super) fn prepare(file: BorrowedFd<'_>, flags: libc::c_int) -> Result<(), NicError> {
    received::add_flag(file, flags, libc::O_NONBLOCK)?;
    Ok(())
}

/// Checks a tap that somebody else has opened. This changes nothing. Returns the flags of the file.
pub(super) fn check_received(file: BorrowedFd<'_>) -> Result<libc::c_int, NicError> {
    let flags = received::flags(file)?;
    if flags & libc::O_PATH != 0 {
        return Err(NicError::OnlyAName);
    }
    check_mode(mode(file)?)?;
    check_access(flags)?;
    Ok(flags)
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
        self.set_with(offloads, |setting| setting.apply(self.file.as_fd()))?;
        Ok(())
    }

    fn needs_header_len(&self) -> bool {
        !self.has_header_len.load(Ordering::Relaxed)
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

    /// The guest would read wrong headers if the device began although one of the two has failed.
    #[test]
    fn the_offloads_change_only_after_the_header_has_its_length() {
        let header = Setting::HeaderLen(12);
        let all = libc::TUN_F_CSUM | libc::TUN_F_TSO4 | libc::TUN_F_TSO6;
        let all = Setting::Offloads(all.into());
        let none = Setting::Offloads(0);
        // The `ioctl` of the tap never runs, so any file will do.
        let file = OpenOptions::new().read(true).open("/dev/null").unwrap();
        let tap = HostTap::unchecked(Arc::new(file.into()));
        let change = |offloads, refused: Option<Setting>| {
            let mut calls = Vec::new();
            let result = tap.set_with(offloads, |setting| {
                calls.push(setting);
                match refused {
                    Some(refused) if refused == setting => {
                        Err(io::Error::from_raw_os_error(libc::EINVAL))
                    }
                    _ => Ok(()),
                }
            });
            (calls, result)
        };

        // However often it fails, the next call begins with it again.
        for _ in 0..2 {
            let (calls, result) = change(Offloads::ALL, Some(header));
            assert_eq!(calls, [header]);
            let error = NicError::from(result.unwrap_err()).to_string();
            assert!(error.contains("the length of the frame header"), "{error}");
            assert!(error.contains("Invalid argument"), "{error}");
            assert!(tap.needs_header_len());
        }
        // Only this one means that the host does not support them.
        let (calls, result) = change(Offloads::ALL, Some(all));
        assert_eq!(calls, [header, all]);
        let error = result.unwrap_err();
        assert!(matches!(error, NotSet::Offloads(_)), "{error:?}");
        assert!(matches!(NicError::from(error), NicError::NoOffloads));
        assert!(!tap.needs_header_len());
        // The length is never set again.
        for (offloads, expected) in [(Offloads::ALL, all), (Offloads::default(), none)] {
            let (calls, result) = change(offloads, None);
            assert_eq!(calls, [expected]);
            assert!(result.is_ok());
        }

        let error = NotSet::Offloads(io::Error::from_raw_os_error(libc::EPERM));
        let error = NicError::from(error);
        assert!(matches!(error, NicError::Host(_)), "{error}");
        assert!(
            error.to_string().contains("the offloads of the tap"),
            "{error}"
        );
    }

    /// The device learns about a failure of the real calls.
    #[test]
    fn a_file_that_refuses_the_header_is_an_error() {
        let file = OpenOptions::new().read(true).open("/dev/null").unwrap();
        let tap = HostTap::unchecked(Arc::new(file.into()));
        let error = tap.set_offloads(Offloads::ALL).unwrap_err().to_string();
        assert!(error.contains("the length of the frame header"), "{error}");
        assert!(tap.needs_header_len());
    }

    #[test]
    fn other_files_are_refused() {
        let open = |write, flags| {
            let mut options = OpenOptions::new();
            let options = options.read(true).write(write).custom_flags(flags);
            let file = options.open("/dev/null").unwrap();
            HostTap::new(Arc::new(file.into()), || Ok::<_, NicError>(()))
                .err()
                .unwrap()
        };
        assert!(matches!(open(false, libc::O_NONBLOCK), NicError::Access));
        assert!(matches!(open(true, 0), NicError::Blocks));
        assert!(matches!(open(true, libc::O_NONBLOCK), NicError::NotATap));
    }
}
