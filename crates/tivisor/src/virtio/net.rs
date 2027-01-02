//! Network interfaces (virtio-net, S-N1 to S-N5 and S-N7, D-39).
//!
//! The device thread copies the frames between the guest and a tap device of the host. It never
//! waits for the tap: a frame that the tap has no room for stays with the device, and frames
//! that the guest has no buffers for stay in the tap.
//!
//! A saved VM brings its offloads and its link with it. Until the restored device continues, the
//! tap does not change, because the old VM can still use it (S-N7).

mod control;
mod header;
mod receive;
mod state;
mod tap;
mod transmit;

use std::error::Error;
use std::fmt;
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use super::pci::Source;
use super::{
    BATCH, Backend, BackendState, Description, Fault, IoTracker, QueueLimits, Queues,
    RegistersState, Signal, Turn, VirtioPci, blk,
};
use crate::device_files::{DeviceFile, WatchedFile};
use crate::hotplug::{FlushFailure, IsShared, LeftOpen, LostWrites, OpenFile, Reference};
use crate::pci::{DeviceNotRestored, FailureReporter, SlowOperations};
use crate::received;
use crate::virtqueue::{Batch, DataBudget};
use control::Control;
pub(super) use control::ERROR as COMMAND_FAILED;
pub use control::OffloadLimit;
pub(super) use header::Offloads;
use header::{HEADER_LEN, MAX_FRAME};
#[cfg(test)]
pub(super) use header::{check_received, is_large};
use receive::{Limits, Receiver};
pub use state::NicState;
use state::RestoredLink;
pub(super) use tap::HostTap;
pub(super) use tap::Tap;
use transmit::Sender;

/// The queues.
pub(super) const RECEIVE: usize = 0;
const TRANSMIT: usize = 1;
pub(super) const CONTROL: usize = 2;
const QUEUE_SIZE: u16 = 256;
const CONTROL_QUEUE_SIZE: u16 = 64;

/// Most ranges for one system call (`IOV_MAX`).
const MAX_RANGES: usize = 1024;

/// Limit for the buffers that wait for frames, with the memory of the VMM for them. The longest
/// frame needs less than 70 KiB, and one more buffer fits in any case that makes sense. The
/// data itself is in the RAM of the guest.
const RECEIVE_BUDGET: u64 = 1 << 20;

mod feature {
    pub(super) const CHECKSUM: u64 = 1 << 0;
    pub(super) const GUEST_CHECKSUM: u64 = 1 << 1;
    pub(super) const CONTROL_OFFLOADS: u64 = 1 << 2;
    pub(super) const MTU: u64 = 1 << 3;
    pub(super) const MAC: u64 = 1 << 5;
    pub(super) const GUEST_TSO4: u64 = 1 << 7;
    pub(super) const GUEST_TSO6: u64 = 1 << 8;
    pub(super) const HOST_TSO4: u64 = 1 << 11;
    pub(super) const HOST_TSO6: u64 = 1 << 12;
    pub(super) const MERGEABLE: u64 = 1 << 15;
    pub(super) const STATUS: u64 = 1 << 16;
    pub(super) const CONTROL_QUEUE: u64 = 1 << 17;
    pub(super) const GUEST_ANNOUNCE: u64 = 1 << 21;
    pub(super) const ALL: u64 = CHECKSUM
        | GUEST_CHECKSUM
        | CONTROL_OFFLOADS
        | MTU
        | MAC
        | GUEST_TSO4
        | GUEST_TSO6
        | HOST_TSO4
        | HOST_TSO6
        | MERGEABLE
        | STATUS
        | CONTROL_QUEUE
        | GUEST_ANNOUNCE;
}

/// What the driver allows the host to send.
fn guest_offloads(features: u64) -> Offloads {
    Offloads {
        checksum: features & feature::GUEST_CHECKSUM != 0,
        tcp4: features & feature::GUEST_TSO4 != 0,
        tcp6: features & feature::GUEST_TSO6 != 0,
    }
}

/// What the driver may send.
fn host_offloads(features: u64) -> Offloads {
    Offloads {
        checksum: features & feature::CHECKSUM != 0,
        tcp4: features & feature::HOST_TSO4 != 0,
        tcp6: features & feature::HOST_TSO6 != 0,
    }
}

/// The dependencies in virtio 1.3, 5.1.3.1.
fn accepts_features(features: u64) -> bool {
    let needs_control = feature::CONTROL_OFFLOADS | feature::GUEST_ANNOUNCE;
    guest_offloads(features).is_possible()
        && host_offloads(features).is_possible()
        && (features & needs_control == 0 || features & feature::CONTROL_QUEUE != 0)
}

/// Positions in the device configuration.
const CONFIG_STATUS: usize = 6;
const CONFIG_PAIRS: usize = 8;
const CONFIG_MTU: usize = 10;
const CONFIG_LEN: usize = 12;
/// Status in the device configuration.
const LINK_IS_UP: u16 = 1;

/// The properties of a network interface. The guest sees them, so they have to stay the same
/// for an existing VM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NicOptions {
    /// The address of the interface. This is what the driver starts with. Nothing here keeps
    /// the guest from using another one (S-N6).
    pub mac: [u8; 6],
    /// The largest IP packet that the network can carry, in bytes, from 68. It has to be the
    /// one of the tap.
    pub mtu: u16,
}

/// Why a file cannot be a network interface.
#[derive(Debug)]
#[non_exhaustive]
pub enum NicError {
    /// It is not a tap device.
    NotATap,
    /// No interface was chosen for the descriptor, or the interface was deleted.
    NoInterface,
    /// The interface was opened with the wrong flags.
    Mode(&'static str),
    /// The descriptor does not allow reading and writing.
    Access,
    /// The descriptor was opened without `O_NONBLOCK`.
    Blocks,
    /// The descriptor was opened with `O_PATH`.
    OnlyAName,
    /// The host cannot do what the device promises to the guest.
    NoOffloads,
    /// The option is not possible.
    Option(&'static str),
    /// The host refused to examine or prepare the tap.
    Host(io::Error),
}

impl fmt::Display for NicError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotATap => write!(f, "it is not a tap interface"),
            Self::NoInterface => write!(f, "the tap has no interface, or it was deleted"),
            Self::Mode(problem) => write!(f, "the tap was opened with the wrong flags: {problem}"),
            Self::Access => write!(f, "the tap must be open for reading and writing"),
            Self::Blocks => write!(f, "the tap is open without O_NONBLOCK"),
            Self::OnlyAName => received::ONLY_A_NAME.fmt(f),
            Self::NoOffloads => write!(
                f,
                "the host does not support checksums and TCP segments that others complete"
            ),
            Self::Option(problem) => problem.fmt(f),
            Self::Host(e) => write!(f, "the host cannot prepare the tap: {e}"),
        }
    }
}

impl Error for NicError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Host(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for NicError {
    fn from(error: io::Error) -> Self {
        Self::Host(error)
    }
}

/// A number that only grows.
#[derive(Debug, Default)]
struct Counter(AtomicU64);

impl Counter {
    fn add(&self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }

    fn get(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

#[derive(Debug, Default)]
struct Counters {
    received: Counter,
    dropped_received: Counter,
    sent: Counter,
    dropped_sent: Counter,
}

/// The frames of a [`Nic`] since it was created, over all VMs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct NicStatistics {
    /// Frames that the guest has got.
    pub received: u64,
    /// Frames from the tap that the guest has not got: they did not fit in its buffers, were
    /// not allowed by its driver, or came before the driver has started. Those that the tap
    /// itself has dropped are not included.
    pub dropped_received: u64,
    /// Frames that the tap has accepted.
    pub sent: u64,
    /// Frames of the guest that the tap has not got: the device or the host has refused them,
    /// or the link was down.
    pub dropped_sent: u64,
}

/// A network interface: an open tap device of the host with one queue.
///
/// It exists longer than the VM. Each new VM gets a device for it with [`VirtioPci::nic`], and
/// at most one VM may use it at a time. The clones are the same interface.
#[derive(Clone)]
pub struct Nic(Arc<Inner>);

struct Inner {
    /// Also in `tap`.
    file: Arc<DeviceFile>,
    tap: Arc<dyn Tap>,
    options: NicOptions,
    limit: OffloadLimit,
    counters: Counters,
    /// How often the operator has connected or disconnected the cable. It is connected at first,
    /// so it is each time that the number is even.
    link_changes: AtomicU64,
    setting: Mutex<Setting>,
    /// Whoever changes the offloads of the tap holds this until the host has finished.
    changing: Mutex<()>,
    /// The number of devices until now.
    devices: AtomicU64,
    /// The device of the newest VM.
    device: Mutex<Device>,
    /// See [`Nic::before_next_change_of_link_for_test`].
    #[cfg(test)]
    before_change: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

/// The offloads of the tap. Its lock is held only for a moment, also during a change.
#[derive(Default)]
struct Setting {
    /// What was last set, or `None` if that is not known.
    current: Option<Offloads>,
    /// The number of the device that may change them: the last one that has begun its work. The
    /// thread of one whose VM has ended can still have a change to make.
    device: u64,
}

/// The interfaces that have a device in one VM.
#[derive(Debug, Default)]
pub(crate) struct Interfaces(Mutex<Vec<(Weak<DeviceFile>, OffloadLimit)>>);

impl Interfaces {
    /// Adds an interface. Fails if it is there already, because two devices would take the frames
    /// from each other, or if it does not have the same limit as the others, because then more
    /// interfaces would allow more changes of the offloads (D-28).
    pub(super) fn add(&self, nic: &Nic) -> io::Result<()> {
        let mut interfaces = lock(&self.0);
        // Those that were removed and are closed. Such a weak reference would keep a little memory.
        interfaces.retain(|(known, _)| known.strong_count() > 0);
        let (file, limit) = (Arc::downgrade(&nic.0.file), &nic.0.limit);
        if interfaces.iter().any(|(known, _)| known.ptr_eq(&file)) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "the VM already has a device for this network interface",
            ));
        }
        if interfaces.iter().any(|(_, known)| !known.is_same(limit)) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the network interfaces of a VM must have the same limit for offloads",
            ));
        }
        interfaces.push((file, limit.clone()));
        Ok(())
    }

    /// The limit of all of them. `None` if there is none yet.
    pub(crate) fn limit(&self) -> Option<OffloadLimit> {
        let interfaces = lock(&self.0);
        interfaces.first().map(|(_, limit)| limit.clone())
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        lock(&self.0).len()
    }

    /// Forgets an interface that [`Self::add`] has added, because it has no device.
    pub(super) fn remove(&self, nic: &Nic) {
        let file = Arc::downgrade(&nic.0.file);
        lock(&self.0).retain(|(known, _)| !known.ptr_eq(&file));
    }
}

/// A network interface whose device was removed. When nobody else has it any more, only the tap is
/// left.
struct OpenNic {
    nic: Reference<Inner>,
    file: Option<Arc<DeviceFile>>,
    /// As for a disk.
    watched: Option<WatchedFile>,
}

impl OpenFile for OpenNic {
    fn to_flush(&self) -> Option<BorrowedFd<'_>> {
        None
    }

    fn flush(&mut self) -> Result<(), FlushFailure> {
        Ok(())
    }

    fn close(&mut self) -> bool {
        match self.nic.take() {
            Ok(None) => {}
            // The rest of it has a reference to the tap too, and is gone after this.
            Ok(Some(inner)) => self.file = Some(inner.file),
            Err(IsShared) => return false,
        }
        blk::close(&mut self.file, self.watched.as_ref())
    }

    fn leave_to_others(&mut self) {
        if let Reference::Own(nic) = &self.nic {
            self.watched = Some(nic.file.watch());
        }
        self.nic.leave_to_others();
    }

    fn lost(&self) -> LostWrites {
        LostWrites::default()
    }
}

/// References that do not keep the VM.
#[derive(Default)]
struct Device {
    function: Weak<VirtioPci>,
    signal: Option<Signal>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl fmt::Debug for Nic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Nic")
            .field("options", &self.0.options)
            .field("has_link", &self.has_link())
            .finish_non_exhaustive()
    }
}

impl Nic {
    pub(super) const DEVICE_TYPE: u16 = 1;

    pub(crate) fn offload_limit(&self) -> &OffloadLimit {
        &self.0.limit
    }

    /// Checks and prepares a tap. It must be open for reading and writing with `O_NONBLOCK`,
    /// and an interface must have been chosen for it with the flags `IFF_TAP`, `IFF_NO_PI` and
    /// `IFF_VNET_HDR`. Without `IFF_NO_PI`, which is not checked here, the interface does not
    /// work. No permission for the network is needed here.
    ///
    /// This changes the length of the header and the offloads of the tap. Nobody else may use
    /// the descriptor or change its flags.
    ///
    /// The host has to keep the guest from using the addresses of others (S-N6).
    pub fn new(tap: OwnedFd, options: NicOptions, limit: OffloadLimit) -> Result<Self, NicError> {
        Self::from_file(tap.into(), options, limit, || Ok(()))
    }

    fn from_file<E: From<NicError>>(
        tap: DeviceFile,
        options: NicOptions,
        limit: OffloadLimit,
        before_change: impl FnOnce() -> Result<(), E>,
    ) -> Result<Self, E> {
        let file = Arc::new(tap);
        let tap = HostTap::new(Arc::clone(&file), before_change)?;
        let nic = Self::with_tap(file, Arc::new(tap), options, limit)?;
        lock(&nic.0.setting).current = Some(Offloads::ALL);
        Ok(nic)
    }

    /// As [`Self::new`], for a VM that is restored. Another VM can still use the same tap, for
    /// example with a copy of the descriptor, and it continues if the restore fails. So this only
    /// checks the tap. The length of the header and the offloads change when the device begins to
    /// work.
    ///
    /// The host cannot tell which offloads it supports. If it refuses those of the guest, the
    /// device fails after the restore.
    pub fn for_restore(
        tap: OwnedFd,
        options: NicOptions,
        limit: OffloadLimit,
    ) -> Result<Self, NicError> {
        let file = Arc::new(DeviceFile::from(tap));
        let tap = HostTap::without_changes(Arc::clone(&file))?;
        Self::with_tap(file, Arc::new(tap), options, limit)
    }

    /// As [`Self::new`], or for a VM that is restored as [`Self::for_restore`], for a tap that
    /// somebody else has opened. This adds `O_NONBLOCK` to the open file, which stays also after an
    /// error.
    ///
    /// The MTU of the options has to be the one of the tap. This cannot find out whether it is.
    pub fn receive(
        tap: OwnedFd,
        options: NicOptions,
        limit: OffloadLimit,
        is_restored: bool,
    ) -> Result<Self, NicError> {
        tap::prepare(tap.as_fd(), tap::check_received(tap.as_fd())?)?;
        match is_restored {
            true => Self::for_restore(tap, options, limit),
            false => Self::new(tap, options, limit),
        }
    }

    /// As [`Self::receive`] for a new VM, with the flags from [`Self::check_received`]. The tap can be
    /// registered already. `before_change` is called right before the file gets `O_NONBLOCK`, and right
    /// before the settings of the tap change. Its error ends this.
    pub(crate) fn receive_file<E: From<NicError>>(
        tap: DeviceFile,
        flags: libc::c_int,
        options: NicOptions,
        limit: OffloadLimit,
        mut before_change: impl FnMut() -> Result<(), E>,
    ) -> Result<Self, E> {
        before_change()?;
        tap::prepare(tap.as_fd(), flags)?;
        Self::from_file(tap, options, limit, before_change)
    }

    /// Checks a file that somebody else has opened. This changes nothing. Returns its flags.
    pub(crate) fn check_received(tap: BorrowedFd<'_>) -> Result<libc::c_int, NicError> {
        tap::check_received(tap)
    }

    /// Whether both have the same open tap: the descriptor of one is a duplicate of the other. The host
    /// can refuse to tell that.
    pub fn has_same_tap(&self, other: &Self) -> io::Result<bool> {
        received::are_same_open_file(&self.0.file, &other.0.file)
    }

    pub(super) fn with_tap(
        file: Arc<DeviceFile>,
        tap: Arc<dyn Tap>,
        options: NicOptions,
        limit: OffloadLimit,
    ) -> Result<Self, NicError> {
        if options.mac[0] & 1 != 0 || options.mac == [0; 6] {
            return Err(NicError::Option(
                "the MAC address must be the one of a single interface",
            ));
        }
        if options.mtu < 68 {
            return Err(NicError::Option("the MTU must be at least 68"));
        }
        Ok(Self(Arc::new(Inner {
            file,
            tap,
            options,
            limit,
            counters: Counters::default(),
            link_changes: AtomicU64::new(0),
            setting: Mutex::default(),
            changing: Mutex::default(),
            devices: AtomicU64::new(0),
            device: Mutex::default(),
            #[cfg(test)]
            before_change: Mutex::default(),
        })))
    }

    /// The frames until now.
    pub fn statistics(&self) -> NicStatistics {
        let counters = &self.0.counters;
        NicStatistics {
            received: counters.received.get(),
            dropped_received: counters.dropped_received.get(),
            sent: counters.sent.get(),
            dropped_sent: counters.dropped_sent.get(),
        }
    }

    /// Whether the link is up.
    pub fn has_link(&self) -> bool {
        is_up(self.0.link_changes.load(Ordering::SeqCst))
    }

    /// Connects or disconnects the interface, like the cable of a real one. It is connected at
    /// first. The guest learns about a change, but if the VM is stopped only when it continues.
    /// This also applies to later VMs. A VM that is restored brings the link of the saved one with
    /// it, so call this after [`Machine::restore`](crate::machine::Machine::restore).
    ///
    /// When this returns, the device no longer uses the old state. While the link is down,
    /// frames of the guest are dropped. So are those that arrive in the tap.
    pub fn set_link(&self, is_up: bool) {
        // Until the end, so that calls and new devices come one after another.
        let device = lock(&self.0.device);
        if self.has_link() == is_up {
            return;
        }
        #[cfg(test)]
        {
            let act = lock(&self.0.before_change).take();
            act.into_iter().for_each(|act| act());
        }
        let change = || self.0.link_changes.fetch_add(1, Ordering::SeqCst);
        if let Some(function) = device.function.upgrade() {
            // This waits for the device thread.
            function.change_config(|config| {
                // A restore could have changed it since the comparison, but not while this runs.
                if self.has_link() != is_up {
                    change();
                }
                let status = &mut config[CONFIG_STATUS..CONFIG_STATUS + 2];
                status.copy_from_slice(&link_status(is_up).to_le_bytes());
            });
        } else {
            change();
        }
        // The device may hold a frame of the guest, or has to read the tap again.
        if let Some(signal) = &device.signal {
            signal.send();
        }
    }

    /// Adds the device to a VM. `build` creates it.
    pub(super) fn connect(
        &self,
        build: impl FnOnce(&Description, blk::Create) -> io::Result<Arc<VirtioPci>>,
    ) -> io::Result<Arc<VirtioPci>> {
        // Until the end, so that no change of the link is missing in the device.
        let mut device = lock(&self.0.device);
        let mut own_signal = None;
        let nic = self.clone();
        let created = &mut own_signal;
        let function = build(
            &self.description(),
            Box::new(move |signal, tracker| {
                *created = Some(signal.clone());
                Ok(Box::new(Net::new(nic, signal, tracker)?))
            }),
        )?;
        function.set_source(Source::Nic(self.clone()));
        *device = Device {
            function: Arc::downgrade(&function),
            signal: own_signal,
        };
        Ok(function)
    }

    /// Whether anybody has the interface.
    #[cfg(test)]
    pub(crate) fn watch_for_test(&self) -> Weak<dyn std::any::Any + Send + Sync> {
        Arc::downgrade(&self.0) as _
    }

    /// What is left of the interface after its removal from a VM.
    pub(crate) fn left_open(&self) -> LeftOpen {
        LeftOpen::new(OpenNic {
            nic: Reference::Own(Arc::clone(&self.0)),
            file: None,
            watched: None,
        })
    }

    /// Calls `leave`, and if that returns something, the device in the VM does not use the interface any
    /// more, although the guest still sees it. No later change of the link reaches it.
    pub(super) fn leave_device<T>(&self, leave: impl FnOnce() -> Option<T>) -> Option<T> {
        // Until the end, so that no change comes between.
        let mut device = lock(&self.0.device);
        let left = leave()?;
        *device = Device::default();
        Some(left)
    }

    /// Takes the cable out in the configuration of a device.
    pub(super) fn disconnect(config: &mut [u8]) {
        config[CONFIG_STATUS..CONFIG_STATUS + 2].copy_from_slice(&link_status(false).to_le_bytes());
    }

    /// Calls `act` once in [`Self::set_link`], after it has found that the link has to change and
    /// before it waits for the device.
    #[cfg(test)]
    pub(super) fn before_next_change_of_link_for_test(&self, act: impl FnOnce() + Send + 'static) {
        *lock(&self.0.before_change) = Some(Box::new(act));
    }

    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "nobody can ask for a new device yet")
    )]
    pub(crate) fn file(&self) -> &Arc<DeviceFile> {
        &self.0.file
    }

    #[cfg(test)]
    pub(crate) fn file_for_test(&self) -> Weak<DeviceFile> {
        Arc::downgrade(&self.0.file)
    }

    fn description(&self) -> Description {
        let mut config = vec![0; CONFIG_LEN];
        config[..CONFIG_STATUS].copy_from_slice(&self.0.options.mac);
        let status = link_status(self.has_link());
        for (at, value) in [
            (CONFIG_STATUS, status),
            // Valid only with a feature for several pairs of queues.
            (CONFIG_PAIRS, 1),
            (CONFIG_MTU, self.0.options.mtu),
        ] {
            config[at..at + 2].copy_from_slice(&value.to_le_bytes());
        }
        Description {
            device_type: Self::DEVICE_TYPE,
            // An Ethernet controller.
            class: [2, 0, 0],
            features: feature::ALL,
            accepts_features,
            queue_sizes: vec![QUEUE_SIZE, QUEUE_SIZE, CONTROL_QUEUE_SIZE],
            config,
        }
    }
}

/// The link after this many changes.
fn is_up(link_changes: u64) -> bool {
    link_changes.is_multiple_of(2)
}

fn link_status(is_up: bool) -> u16 {
    if is_up { LINK_IS_UP } else { 0 }
}

impl Inner {
    /// Whether the tap has these offloads, so that nothing has to change. From now on, no other
    /// device changes them.
    fn has_offloads(&self, device: u64, offloads: Offloads) -> bool {
        let mut setting = lock(&self.setting);
        setting.device = device;
        setting.current == Some(offloads)
    }

    /// Sets the offloads of the tap for a device. This can take long.
    fn set_offloads(&self, device: u64, offloads: Offloads) -> io::Result<()> {
        // Waits for a change of an earlier VM.
        let _changing = lock(&self.changing);
        let mut setting = lock(&self.setting);
        if setting.device != device {
            return Err(io::Error::other("another VM uses the tap"));
        }
        setting.current = None;
        drop(setting);
        self.tap.set_offloads(offloads)?;
        lock(&self.setting).current = Some(offloads);
        Ok(())
    }
}

/// The device of an interface in one VM.
struct Net {
    nic: Nic,
    /// The budgets of the queues (S-Q6).
    budgets: [Arc<DataBudget>; 3],
    /// What the driver has chosen.
    features: u64,
    receiver: Receiver,
    sender: Sender,
    control: Control,
    /// [`Inner::link_changes`], as the last turn has seen it.
    link_changes: u64,
    /// The link of the saved VM. The interface gets it only when the state of all devices was
    /// good, so that wrong data leave nothing behind.
    restored_link: Option<RestoredLink>,
}

impl Net {
    fn new(nic: Nic, signal: Signal, tracker: IoTracker) -> io::Result<Self> {
        // The other queues have at most one request that waits, so nothing waits for them.
        let budgets = [RECEIVE_BUDGET, u64::MAX, u64::MAX].map(|limit| {
            let signal = signal.clone();
            DataBudget::new(limit, move || signal.send())
        });
        Ok(Self {
            control: Control::new(&nic, signal, tracker)?,
            nic,
            budgets,
            features: 0,
            receiver: Receiver::new(),
            sender: Sender::default(),
            // Any number will do, because each start drops the old frames too.
            link_changes: 0,
            restored_link: None,
        })
    }
}

impl Backend for Net {
    fn tap(&self) -> Option<Arc<DeviceFile>> {
        Some(Arc::clone(&self.nic.0.file))
    }

    fn queue_limits(&self, index: usize) -> QueueLimits {
        QueueLimits {
            max_request: match index {
                RECEIVE => u32::MAX.into(),
                TRANSMIT => (HEADER_LEN + MAX_FRAME) as u64,
                _ => 1 << 16,
            },
            budget: Arc::clone(&self.budgets[index]),
        }
    }

    fn connect(&mut self, failures: &FailureReporter) {
        self.control.connect(failures);
    }

    fn start(&mut self, features: u64, _: &mut SlowOperations) -> io::Result<()> {
        self.features = features;
        // The tap gets them in the first turn. It must not change here, because this can be a
        // restore while the old VM still uses it.
        self.control.start(guest_offloads(features));
        self.receiver.start(features & feature::MERGEABLE != 0);
        Ok(())
    }

    fn process(&mut self, queues: &mut Queues, batch: &mut Batch) -> Result<Turn, Fault> {
        let nic = Arc::clone(&self.nic.0);
        // Until the tap has what the driver has chosen, nothing begins. A signal comes then.
        let Some(offloads) = self.control.offloads(&self.nic)? else {
            return Ok(Turn::Finished);
        };
        let link_changes = nic.link_changes.load(Ordering::SeqCst);
        // The link can have been down for a moment since the last turn.
        if link_changes != self.link_changes {
            self.link_changes = link_changes;
            // What came in the meantime was not for this guest.
            self.receiver.skip_old_frames();
        }
        let tap = is_up(link_changes).then_some(&*nic.tap);
        let mut turn = Turn::Finished;
        for index in queues.order() {
            let Some(queue) = queues.get(index) else {
                continue;
            };
            let result = match (index, tap) {
                (RECEIVE, Some(tap)) => {
                    let limits = Limits {
                        offloads,
                        mtu: nic.options.mtu,
                    };
                    self.receiver
                        .process(queue, batch, tap, limits, &nic.counters)?
                }
                (TRANSMIT, tap) => {
                    let offloads = host_offloads(self.features);
                    self.sender
                        .process(queue, batch, tap, offloads, &nic.counters)?
                }
                (CONTROL, _) if self.features & feature::CONTROL_QUEUE != 0 => self
                    .control
                    .process(queue, batch, &self.nic, self.features)?,
                _ => Turn::Finished,
            };
            if result == Turn::Again {
                turn = result;
            }
        }
        Ok(turn)
    }

    fn stop(&mut self, queues: &mut Queues, _: bool) -> Result<(), Fault> {
        // A command that waits for its limit can wait in the queue too, so all of it goes back.
        if let Some(queue) = queues.get(RECEIVE) {
            self.receiver.stop(queue)?;
        }
        if let Some(queue) = queues.get(TRANSMIT) {
            self.sender.stop(queue)?;
        }
        if let Some(queue) = queues.get(CONTROL) {
            self.control.stop(queue)?;
        }
        Ok(())
    }

    fn reset(&mut self) {
        self.features = 0;
        self.receiver.reset();
        self.sender.reset();
        self.control.reset();
    }

    fn state(&self) -> Option<BackendState> {
        Some(BackendState::Nic(NicState::new(
            self.control.known_offloads(),
        )))
    }

    fn check_state(
        &self,
        registers: &RegistersState,
        state: &BackendState,
    ) -> Result<(), DeviceNotRestored> {
        match state {
            BackendState::Nic(state) => self.nic.check_state(registers, state),
            _ => Err(DeviceNotRestored::OtherKind),
        }
    }

    fn set_state(
        &mut self,
        registers: &RegistersState,
        state: &BackendState,
    ) -> Result<(), DeviceNotRestored> {
        if let BackendState::Nic(state) = state {
            self.control.restore(state.offloads());
            self.restored_link = Some(self.nic.restored_link(registers));
        }
        Ok(())
    }

    fn all_restored(&mut self) {
        if let Some(link) = self.restored_link.take() {
            self.nic.restore_link(link);
            // Another VM may have used the tap until now.
            lock(&self.nic.0.setting).current = None;
        }
    }
}
