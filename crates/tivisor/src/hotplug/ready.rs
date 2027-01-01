//! Devices that are checked and locked, so that a VM can have them (3.1 in `07-hotplug.md`).
//!
//! **No device without a lock ever gets to a VM.** Only a value of [`ReadyDevice`] can become a device
//! behind a port, and only this module creates such a value, after everything was successful.

use std::error::Error;
use std::fmt;
use std::io;
use std::os::fd::{AsFd, AsRawFd, OwnedFd, RawFd};
use std::sync::Arc;

use crate::bars::BarId;
use crate::config_space::Bar;
use crate::device_files::{DeviceFile, DeviceFiles, NotRegistered};
use crate::device_names::DeviceId;
use crate::machine::Cause;
use crate::pci::{LeftOpen, PciSlot};
use crate::received::{KCMP_FILE, SIGNALS};
use crate::seccomp::{Allowed, Argument};
use crate::virtio::{
    Disk, DiskError, DiskOptions, Nic, NicError, NicOptions, OffloadLimit, VirtioPci,
};
use crate::vm::Vm;

/// A file that somebody else has opened, for a device that a VM shall get while it runs. Nothing of it is
/// checked.
#[derive(Debug)]
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "the jobs that ask for changes come later")
)]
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

/// A [`ReadyDevice`] and its name.
#[derive(Debug)]
pub(crate) struct PortDevice {
    pub(crate) ready: ReadyDevice,
    /// As long as a VM has the device, it is among the [`DeviceNames`](crate::device_names::DeviceNames).
    pub(crate) name: DeviceId,
}

impl PortDevice {
    /// As [`ReadyDevice::connect`].
    pub(crate) fn connect(&self, vm: &Vm) -> io::Result<Arc<VirtioPci>> {
        #[cfg(test)]
        if tests::NOT_CREATED.lock().unwrap().contains(&self.name.id) {
            return Err(io::ErrorKind::OutOfMemory.into());
        }
        self.ready.connect(vm)
    }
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

impl NotReady {
    pub(crate) fn cause(&self) -> Cause {
        match self {
            Self::Registration(NotRegistered::SameDisk | NotRegistered::SameTap) => Cause::UsedByVm,
            Self::Disk(DiskError::InUse { .. }) => Cause::Locked,
            Self::Registration(NotRegistered::TooManyThreads) => Cause::NoRoom,
            Self::Registration(NotRegistered::Unknown(_))
            | Self::Disk(
                DiskError::Lock(_) | DiskError::AlignmentUnknown(_) | DiskError::Host(_),
            )
            | Self::Nic(NicError::Host(_))
            | Self::NoThread(_) => Cause::Host,
            Self::Disk(_) | Self::Nic(_) | Self::SendsSignals => Cause::Unusable,
            Self::TimedOut => Cause::TimedOut,
            // Whoever has canceled a check does not get its result.
            Self::Canceled | Self::Panicked => Cause::Defect,
        }
    }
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
                 maybe locked, until it does. Whoever has a duplicate of the descriptor keeps the \
                 lock for longer"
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

    /// Checks the file, registers it, and then changes and locks it. This can take forever. Right before
    /// each change, it looks whether the check `is_over`, and nothing that can take long is between the
    /// two. But a check that ends just after the look does not prevent that one change.
    ///
    /// The order matters: a duplicate of a descriptor has the same flags and the same lock. So a change
    /// before the comparison would already be one of the other device.
    ///
    /// The flags are read only once before the changes. Otherwise somebody with a duplicate could add one
    /// in between that this thread may not set, and that would end the process.
    pub(crate) fn check(
        self,
        files: &DeviceFiles,
        mut is_over: impl FnMut() -> bool,
    ) -> Result<ReadyDevice, NotReady> {
        let before_change = || match is_over() {
            true => Err(NotReady::Canceled),
            false => Ok(()),
        };
        let kind = match self {
            Self::Disk { file, options } => {
                let received = Disk::check_received(file.as_fd(), options.read_only)?;
                check_signals(received.flags)?;
                let file = DeviceFile::from(file);
                let identity = received.identity;
                files.add_disk(&file, identity, options.read_only, options.io_threads)?;
                let disk = Disk::receive_file(file, &received, options, before_change);
                Kind::Disk(disk?)
            }
            Self::Nic {
                tap,
                options,
                limit,
            } => {
                let flags = Nic::check_received(tap.as_fd())?;
                check_signals(flags)?;
                let tap = DeviceFile::from(tap);
                files.add_tap(&tap)?;
                let nic = Nic::receive_file(tap, flags, options, limit, before_change);
                Kind::Nic(nic?)
            }
        };
        Ok(ReadyDevice(kind))
    }
}

/// The thread may not change the flags of such a file, which would end the process.
fn check_signals(flags: libc::c_int) -> Result<(), NotReady> {
    match flags & SIGNALS {
        0 => Ok(()),
        _ => Err(NotReady::SendsSignals),
    }
}

impl ReadyDevice {
    /// For a disk from before the start of the VM. This registers and locks it, whatever the caller has
    /// done already. The same open file can be locked again.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "there are no arguments for these ports yet")
    )]
    pub(crate) fn from_disk(disk: Disk, files: &DeviceFiles) -> Result<Self, NotReady> {
        let options = disk.options();
        let (read_only, io_threads) = (options.read_only, options.io_threads);
        let identity = Disk::check_received(disk.file().as_fd(), read_only)?.identity;
        files.add_disk(disk.file(), identity, read_only, io_threads)?;
        Disk::lock(disk.file().as_fd(), read_only)?;
        Ok(Self(Kind::Disk(disk)))
    }

    /// For a network interface from before the start of the VM. `is_received` tells whether somebody else
    /// has opened the tap, and can therefore have a duplicate.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "there are no arguments for these ports yet")
    )]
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

    /// The device for this VM. It keeps the RAM of the VM, but `self` does not.
    fn connect(&self, vm: &Vm) -> io::Result<Arc<VirtioPci>> {
        match &self.0 {
            Kind::Disk(disk) => VirtioPci::disk_behind_port(vm, disk),
            Kind::Nic(nic) => VirtioPci::nic_behind_port(vm, nic),
        }
    }

    /// The file, if no VM has a device for it any more.
    pub(super) fn left_open(&self) -> LeftOpen {
        match &self.0 {
            Kind::Disk(disk) => disk.left_open(),
            Kind::Nic(nic) => nic.left_open(),
        }
    }

    /// If it is a network interface.
    pub(crate) fn offload_limit(&self) -> Option<&OffloadLimit> {
        match &self.0 {
            Kind::Disk(_) => None,
            Kind::Nic(nic) => Some(nic.offload_limit()),
        }
    }

    /// What [`Self::connect`] needs addresses for behind this port, for the calculation before that (S-F4).
    pub(crate) fn bars(port: u8) -> [(BarId, Bar); 1] {
        let (bar, kind) = VirtioPci::ONLY_BAR;
        let slot = PciSlot::behind_port(port, 0);
        [(BarId { slot, bar }, kind)]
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
