//! Devices that are checked and locked, so that a VM can have them (3.1 in `07-hotplug.md`).
//!
//! **No device without a lock ever gets to a VM.** Only a value of [`ReadyDevice`] can become a device
//! behind a port, and only this module creates such a value, after everything was successful.

use std::error::Error;
use std::fmt;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};

use crate::device_files::{DeviceFile, DeviceFiles, NotRegistered};
use crate::received::{self, KCMP_FILE, SIGNALS};
use crate::seccomp::{Allowed, Argument};
use crate::virtio::{Disk, DiskError, DiskOptions, Nic, NicError, NicOptions, OffloadLimit};

/// A file that somebody else has opened, for a device that a VM shall get while it runs. Nothing of it is
/// checked.
#[derive(Debug)]
pub(crate) enum NewDevice {
    Disk {
        file: OwnedFd,
        options: DiskOptions,
    },
    Nic {
        tap: OwnedFd,
        options: NicOptions,
        /// The one of all interfaces of the VM.
        limit: OffloadLimit,
    },
}

/// What a VM can have behind a port for hotplug. It has nothing of a VM, so it can wait for the next one.
///
/// The file is checked, and no other device of the process uses it in a way that does not fit
/// ([`DeviceFiles`]). That of a disk is also locked. All of this ends when the file is closed.
#[derive(Debug)]
pub(crate) struct ReadyDevice(Kind);

#[derive(Debug)]
enum Kind {
    Disk(Disk),
    Nic(Nic),
}

/// Why there is no [`ReadyDevice`].
#[derive(Debug)]
pub(crate) enum NotReady {
    Disk(DiskError),
    Nic(NicError),
    Registration(NotRegistered),
    /// The file was opened with `O_ASYNC`.
    SendsSignals,
    /// This took more than [`LONGEST_CHECK`](super::check::LONGEST_CHECK).
    TimedOut,
    /// Somebody has taken it back.
    Canceled,
    /// The host has no thread for the check.
    NoThread(io::Error),
    /// This is a defect.
    Panicked,
}

impl fmt::Display for NotReady {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Disk(e) => e.fmt(f),
            Self::Nic(e) => e.fmt(f),
            Self::Registration(e) => e.fmt(f),
            Self::SendsSignals => write!(f, "the file is open with O_ASYNC"),
            Self::TimedOut => write!(
                f,
                "the host did not finish the checks of the file in time. The file stays open, and \
                 maybe locked, until it does"
            ),
            Self::Canceled => write!(f, "it was canceled"),
            Self::NoThread(e) => e.fmt(f),
            Self::Panicked => write!(f, "the check has failed, which is a defect in TiVisor"),
        }
    }
}

impl Error for NotReady {}

impl From<DiskError> for NotReady {
    fn from(error: DiskError) -> Self {
        Self::Disk(error)
    }
}

impl From<NicError> for NotReady {
    fn from(error: NicError) -> Self {
        Self::Nic(error)
    }
}

impl From<NotRegistered> for NotReady {
    fn from(error: NotRegistered) -> Self {
        Self::Registration(error)
    }
}

/// The file of a [`NewDevice`].
#[derive(Debug, Clone, Copy)]
pub(super) enum NewFile {
    Disk(RawFd),
    Tap(RawFd),
}

impl NewDevice {
    pub(super) fn file(&self) -> NewFile {
        match self {
            Self::Disk { file, .. } => NewFile::Disk(file.as_raw_fd()),
            Self::Nic { tap, .. } => NewFile::Tap(tap.as_raw_fd()),
        }
    }

    /// Checks the file, registers it, and then changes and locks it. This can take forever. Before the
    /// first change, it looks whether the check `is_over`.
    ///
    /// The order matters: a duplicate of a descriptor has the same flags and the same lock. So a change
    /// before the comparison would already be one of the other device.
    pub(super) fn check(
        self,
        files: &DeviceFiles,
        is_over: impl FnOnce() -> bool,
    ) -> Result<ReadyDevice, NotReady> {
        let kind = match self {
            Self::Disk { file, options } => {
                let identity = Disk::identify(file.as_fd(), options.read_only)?;
                check_signals(file.as_fd())?;
                let file = DeviceFile::from(file);
                files.add_disk(&file, identity, options.read_only, options.io_threads)?;
                if is_over() {
                    return Err(NotReady::Canceled);
                }
                Kind::Disk(Disk::receive_file(file, options)?)
            }
            Self::Nic {
                tap,
                options,
                limit,
            } => {
                Nic::check_received(tap.as_fd())?;
                check_signals(tap.as_fd())?;
                let tap = DeviceFile::from(tap);
                files.add_tap(&tap)?;
                if is_over() {
                    return Err(NotReady::Canceled);
                }
                Kind::Nic(Nic::receive_file(tap, options, limit)?)
            }
        };
        Ok(ReadyDevice(kind))
    }
}

/// The thread may not change the flags of such a file, which would end the process.
fn check_signals(file: BorrowedFd<'_>) -> Result<(), NotReady> {
    match received::flags(file) {
        Ok(flags) if flags & SIGNALS == 0 => Ok(()),
        Ok(_) => Err(NotReady::SendsSignals),
        Err(e) => Err(DiskError::from(e).into()),
    }
}

impl ReadyDevice {
    /// For a disk from before the start of the VM. This registers and locks it, whatever the caller has
    /// done already. The same open file can be locked again.
    pub(crate) fn from_disk(disk: Disk, files: &DeviceFiles) -> Result<Self, NotReady> {
        let options = disk.options();
        let (read_only, io_threads) = (options.read_only, options.io_threads);
        let identity = Disk::identify(disk.file().as_fd(), read_only)?;
        files.add_disk(disk.file(), identity, read_only, io_threads)?;
        Disk::lock(disk.file().as_fd(), read_only)?;
        Ok(Self(Kind::Disk(disk)))
    }

    /// For a network interface from before the start of the VM. `is_received` tells whether somebody else
    /// has opened the tap, and can therefore have a duplicate.
    pub(crate) fn from_nic(
        nic: Nic,
        is_received: bool,
        files: &DeviceFiles,
    ) -> Result<Self, NotReady> {
        if is_received {
            files.add_tap(nic.file())?;
        }
        Ok(Self(Kind::Nic(nic)))
    }
}

/// The system calls for [`NewDevice::check`] with this file.
pub(super) fn allowed(file: NewFile) -> Allowed {
    match file {
        NewFile::Disk(file) => allowed_for_disk(file),
        NewFile::Tap(tap) => allowed_for_nic(tap),
    }
}

/// The system calls for the check of a disk with this file. None of them can open a file, or look at one
/// that is not open.
fn allowed_for_disk(file: RawFd) -> Allowed {
    let mut allowed = allowed_for_flags(file);
    for call in [libc::SYS_fstat, libc::SYS_lseek, libc::SYS_preadv2] {
        allowed.add_for_file(call, file);
    }
    let file = Argument::Is(0, file as u32);
    let lock = Argument::Is(1, libc::F_OFD_SETLK as u32);
    allowed.add(libc::SYS_fcntl, [file, lock]);
    let [no_path, only_open] = ONLY_OPEN_FILES;
    allowed.add(libc::SYS_statx, [file, no_path, only_open]);
    allowed
}

/// The same for a network interface.
fn allowed_for_nic(tap: RawFd) -> Allowed {
    let mut allowed = allowed_for_flags(tap);
    let file = Argument::Is(0, tap as u32);
    for operation in TAP_OPERATIONS {
        let operation = Argument::Is(1, operation as u32);
        allowed.add(libc::SYS_ioctl, [file, operation]);
    }
    // The other file is the one of any device.
    allowed.add(libc::SYS_kcmp, only_own_files());
    allowed
}

fn allowed_for_flags(file: RawFd) -> Allowed {
    let mut allowed = Allowed::common();
    let file = Argument::Is(0, file as u32);
    allowed.add(
        libc::SYS_fcntl,
        [file, Argument::Is(1, libc::F_GETFL as u32)],
    );
    let [change, without_signals] = CHANGE_FLAGS;
    allowed.add(libc::SYS_fcntl, [file, change, without_signals]);
    allowed
}

/// Changes the flags of a file, but not so that it sends signals.
const CHANGE_FLAGS: [Argument; 2] = [
    Argument::Is(1, libc::F_SETFL as u32),
    Argument::LongWithout(2, SIGNALS as u32),
];

/// For `statx`.
const ONLY_OPEN_FILES: [Argument; 2] = [
    Argument::LongIs(1, 0),
    Argument::Is(2, libc::AT_EMPTY_PATH as u32),
];

const TAP_OPERATIONS: [libc::Ioctl; 3] =
    [libc::TUNGETIFF, libc::TUNSETVNETHDRSZ, libc::TUNSETOFFLOAD];

/// For `kcmp`: whether two descriptors of this process are the same open file, and nothing else.
fn only_own_files() -> [Argument; 3] {
    let process = std::process::id();
    [
        Argument::Is(0, process),
        Argument::Is(1, process),
        Argument::Is(2, KCMP_FILE as u32),
    ]
}

/// Also allows what the check of a disk needs, with any file. This is for the whole process, and for the
/// thread that creates the one for the check.
pub(crate) fn add_checks_of_disks(allowed: &mut Allowed) {
    add_checks_of_flags(allowed);
    for call in [libc::SYS_fstat, libc::SYS_lseek, libc::SYS_preadv2] {
        allowed.add(call, []);
    }
    allowed.add(libc::SYS_fcntl, [Argument::Is(1, libc::F_OFD_SETLK as u32)]);
    allowed.add(libc::SYS_statx, ONLY_OPEN_FILES);
}

/// The same for a network interface.
pub(crate) fn add_checks_of_nics(allowed: &mut Allowed) {
    add_checks_of_flags(allowed);
    for operation in TAP_OPERATIONS {
        allowed.add_operation(operation);
    }
    allowed.add(libc::SYS_kcmp, only_own_files());
}

fn add_checks_of_flags(allowed: &mut Allowed) {
    allowed.add(libc::SYS_fcntl, [Argument::Is(1, libc::F_GETFL as u32)]);
    allowed.add(libc::SYS_fcntl, CHANGE_FLAGS);
}

#[cfg(test)]
pub(crate) mod tests;
