//! The control thread, which is the only one that changes the VM (D-5).
//!
//! A vCPU sends the change that a device asked for and waits for the answer. It is
//! then outside `KVM_RUN`, holds no lock of a device and uses no version of the bus
//! table, so the control thread never has to wait for it.
//!
//! A change is made at once. If the VM causes too much work in the host kernel, only
//! the answer is delayed (D-28). The answer also waits for I/O that has to finish before
//! the guest continues (S-E7). The control thread itself never waits for either.
//!
//! It does wait for accesses to devices that are in progress: before a range can be used
//! for something else, and for the locks of the devices. Devices must therefore return
//! soon. The first of these waits ends when the vCPUs did not end in time (`ending`).

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io;
use std::sync::atomic::{AtomicU32, Ordering::SeqCst};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak, mpsc};
use std::time::{Duration, Instant};

use tivisor_common::generation::Generation;
use tivisor_common::variables::Note;

use crate::bars::BarId;
use crate::bus::{BusEditor, ConfigChange};
use crate::clock::ClockStatus;
use crate::config_space::Bar;
use crate::devices::{Devices, RestoredDevices, kinds};
use crate::ending::Ending;
pub use crate::host_work::WaitCause;
use crate::host_work::{
    FailureKind, HostWork, LostWithRemoved, PausingDisks, ReportedFailures, TakenFailure,
    UnfinishedIo, Wake,
};
use crate::hotplug::{
    self, Change, NotChanged, NotMade, PortDevice, PortInUse, RemovedDevice, Wanted,
};
use crate::hotplug_registers;
use crate::machine::PauseReasons;
use crate::pci::{
    NotDetachable, PciFunction, PciNotSaved, PciSlot, PciState, RestoredBus, SlowOperations,
};
use crate::pci_layout::{PciLayout, UpdateError};
use crate::pci_list::OldList;
use crate::restore::Restored;
use crate::saved::DeviceSlot;
use crate::stop::REPEAT;
use crate::uefi_variables::{VariableDevice, VariablesFault, Waited};
use crate::vm::RamStatus;
use crate::vmgenid::GenerationId;

/// How long a BAR has to be hidden before that is reported. It is normal for a moment
/// while the guest moves several BARs (D-27).
const HIDDEN_BAR_DELAY: Duration = Duration::from_secs(1);

/// The guest can cause the events about a BAR as often as it likes, so each kind is
/// reported at most this often for each BAR.
const EVENT_INTERVAL: Duration = Duration::from_secs(60);

/// When a restored VM has run for this long, KVM has decided whether its vCPUs share one clock.
pub(crate) const CLOCK_CHECK_DELAY: Duration = Duration::from_secs(1);

/// How long the I/O of a device may take until that is reported (D-37).
pub(crate) const IO_TIMEOUT: Duration = Duration::from_secs(30);

/// A longer limit for a device that has to stop counts as this, about ten years. Nobody waits so long, and the
/// clock can still add it.
const LONGEST_DETACH: Duration = Duration::from_secs(10 * 365 * 24 * 60 * 60);

/// How a request ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The change is complete.
    Done,
    /// The VM is ending. The vCPU must not run any more.
    Terminated,
}

/// Dropped without an answer when the VM ends.
type Reply = mpsc::Sender<()>;

enum Request {
    Change(ConfigChange, Reply),
    AllowDelays(bool),
    Event(Event),
    /// Report that the guest was not told about a pause. This is what the host said.
    PauseError(String),
    /// Answer with the devices of the VM and their state.
    PciState(mpsc::Sender<Result<SavedPci, PciNotSaved>>),
    /// There can be changes of the devices to begin ([`DeviceChanges::begin`]).
    DeviceChanges,
    /// All vCPUs are paused, and what they have asked for is done.
    VcpusPaused,
    /// Answer, without anything to do. All requests before this one are then handled.
    Answer(Reply),
    /// Look again at what is waited for, and whether the VM ends.
    Wake,
    /// The UEFI variables have failed, so the VM has to end.
    VariablesFailed,
    /// Report the note of the process that keeps them.
    VariablesNote,
}

impl Wake for mpsc::Sender<Request> {
    fn wake(&self) {
        // Without a control thread nobody waits.
        let _ = self.send(Request::Wake);
    }
}

/// How often and how long vCPUs and resets had to wait because of the limit for slow
/// operations.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DelayStatistics {
    /// Number of delayed answers and resets.
    pub count: u64,
    /// Sum of the delays.
    pub total: Duration,
}

/// A note of the process that keeps the UEFI variables, until whoever reports it takes it. So it is
/// neither lost with a VM that ends nor reported twice.
#[derive(Debug, Clone, Default)]
pub(crate) struct NoteSlot(Arc<Mutex<Option<Note>>>);

impl NoteSlot {
    pub(crate) fn lock(&self) -> MutexGuard<'_, Option<Note>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The events about removed devices, until a control thread sends them, or whoever comes after it. So
/// none is lost with a VM that ends. There are at most two for each removal.
#[derive(Debug, Clone, Default)]
pub(crate) struct LateEvents(Arc<Mutex<Vec<Event>>>);

impl LateEvents {
    fn lock(&self) -> MutexGuard<'_, Vec<Event>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn add(&self, event: Event) {
        self.lock().push(event);
    }

    fn take(&self) -> Vec<Event> {
        std::mem::take(&mut *self.lock())
    }
}

/// The root ports whose device has gone, until whoever reports the events of the next one takes them. So its
/// first event is not delayed by one of the last device, whether it comes with the next VM or into this one.
#[derive(Debug, Clone, Default)]
pub(crate) struct GoneDevices(Arc<AtomicU32>);

impl GoneDevices {
    pub(crate) fn add(&self, port: u8) {
        self.0.fetch_or(1 << port, SeqCst);
    }

    fn take(&self) -> u32 {
        self.0.swap(0, SeqCst)
    }

    #[cfg(test)]
    pub(crate) fn ports_for_test(&self) -> u32 {
        self.0.load(SeqCst)
    }
}

/// Sends changes to the control thread.
#[derive(Debug, Clone)]
pub struct ControlHandle {
    /// The strong references belong to the handles, so that the control thread notices
    /// when the last handle is gone.
    requests: Arc<mpsc::Sender<Request>>,
    delays: Arc<Mutex<DelayStatistics>>,
    ending: Arc<Ending>,
    /// If the VM has this device.
    variables: Option<Arc<VariableDevice>>,
}

impl ControlHandle {
    /// Requests a change and waits until it is done, or until the VM is ending.
    ///
    /// Never call this from a [`Device`](crate::bus::Device), which must return the
    /// change instead.
    pub fn request(&self, change: ConfigChange) -> Outcome {
        if change == ConfigChange::WaitForVariables {
            return self.wait_for_variables();
        }
        // Also if the control thread cannot handle this, because it waits for a device.
        match change {
            ConfigChange::Reset => self.ending.begin_for_guest(ControlEnd::ResetRequested),
            ConfigChange::PowerOff => self.ending.begin_for_guest(ControlEnd::PoweredOff),
            ConfigChange::UpdatePci(_)
            | ConfigChange::Eject { .. }
            | ConfigChange::IgnoredSleep(_)
            | ConfigChange::CheckBars
            | ConfigChange::WaitForVariables => {}
        }
        let (reply, answer) = mpsc::channel();
        if self.requests.send(Request::Change(change, reply)).is_err() {
            return Outcome::Terminated;
        }
        loop {
            match answer.recv_timeout(REPEAT) {
                Ok(()) => return Outcome::Done,
                Err(RecvTimeoutError::Disconnected) => return Outcome::Terminated,
                // The control thread may wait for a vCPU that never ends. This one can end
                // without it.
                Err(RecvTimeoutError::Timeout) if self.ending.has_begun() => {
                    return Outcome::Terminated;
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
    }

    /// The guest asks for this. When this returns, the control thread has the request, but it need not have
    /// begun with it.
    #[cfg(test)]
    pub(crate) fn send_for_test(&self, change: ConfigChange) {
        if change == ConfigChange::Reset {
            self.ending.begin_for_guest(ControlEnd::ResetRequested);
        }
        let (reply, _) = mpsc::channel();
        let request = Request::Change(change, reply);
        self.requests.send(request).expect("the VM runs");
    }

    /// Waits until the guest has the reply from the process that keeps the UEFI variables. If there will
    /// be none, the guest must never continue.
    fn wait_for_variables(&self) -> Outcome {
        let is_over = || self.ending.has_begun();
        match self.variables.as_ref().map(|device| device.wait(is_over)) {
            Some(Waited::Done) => Outcome::Done,
            Some(Waited::Ended | Waited::Failed) | None => Outcome::Terminated,
        }
    }

    /// Lets the control thread report the note that is in [`Limits::variables_note`]. If it ends before
    /// that, the note stays there.
    pub(crate) fn report_variables_note(&self) {
        let _ = self.requests.send(Request::VariablesNote);
    }

    /// See [`Variables::activate`](crate::uefi_variables::Variables::activate).
    pub(crate) fn activate_variables(&self, generation: Generation) -> Result<(), VariablesFault> {
        match &self.variables {
            Some(device) => device.activate(generation),
            None => Err(VariablesFault::Defect),
        }
    }

    /// The UEFI variables have failed. All vCPUs have to end, and not only the one that waits for a
    /// reply. This sends no signals, so the thread of the variables can call it.
    pub(crate) fn variables_have_failed(&self, fault: VariablesFault) {
        // First, because the control thread can wait for a vCPU that waits for a reply.
        self.ending.begin();
        let error = fault.to_string();
        self.send_event(Event::VariablesFailed { error });
        let _ = self.requests.send(Request::VariablesFailed);
    }

    /// Sets whether the limit for slow operations may delay answers. It may at first.
    ///
    /// Without delays, a vCPU can stop soon ([`VcpuThreads`](crate::vcpu_threads::VcpuThreads)).
    /// Waiting vCPUs continue at once, because their changes are already made. The
    /// operations still count for the limit. This has no effect on a vCPU that waits for
    /// I/O.
    pub fn allow_delays(&self, allowed: bool) {
        // Without a control thread nobody waits.
        let _ = self.requests.send(Request::AllowDelays(allowed));
    }

    /// Lets the control thread send an event, in the order of the requests.
    pub(crate) fn send_event(&self, event: Event) {
        let _ = self.requests.send(Request::Event(event));
    }

    /// Lets the control thread call the function of [`Control::on_disk_pause`], after it has done
    /// everything that the vCPUs have asked for.
    pub(crate) fn vcpus_are_paused(&self) {
        let _ = self.requests.send(Request::VcpusPaused);
    }

    /// Lets the control thread send [`Event::PauseNotAnnounced`], unless it has already.
    pub(crate) fn report_pause_error(&self, error: &kvm_ioctls::Error) {
        let _ = self.requests.send(Request::PauseError(error.to_string()));
    }

    /// The result gets an answer when the control thread has handled all requests until now. It
    /// is disconnected if the VM ends first.
    pub(crate) fn ask_for_answer(&self) -> mpsc::Receiver<()> {
        let (reply, answer) = mpsc::channel();
        let _ = self.requests.send(Request::Answer(reply));
        answer
    }

    /// The state of the PCI bus and its devices, for saving the VM.
    ///
    /// The caller has to pause all vCPUs before and until it has saved everything. This finds
    /// only vCPUs that wait for a change, and returns [`PciNotSaved::Changing`] then.
    ///
    /// As with [`Self::request`], never call this from a device.
    pub fn pci_state(&self) -> Result<PciState, PciNotSaved> {
        let (reply, answer) = mpsc::channel();
        let _ = self.requests.send(Request::PciState(reply));
        loop {
            match answer.recv_timeout(REPEAT) {
                Ok(saved) => return saved.map(|saved| saved.state),
                Err(RecvTimeoutError::Timeout) if !self.ending.has_begun() => {}
                Err(_) => return Err(PciNotSaved::Ended),
            }
        }
    }

    /// Lets the control thread look for changes of the devices to begin.
    pub(crate) fn look_at_device_changes(&self) {
        let _ = self.requests.send(Request::DeviceChanges);
    }

    /// Asks for the same without keeping the control thread waiting for other requests.
    pub(crate) fn downgrade(&self) -> WeakControlHandle {
        WeakControlHandle(Arc::downgrade(&self.requests))
    }

    /// From now on, a request that would have to wait ends with [`Outcome::Terminated`]
    /// at once, and so do those that wait already. Without this, I/O that never ends
    /// would keep the vCPUs from ending.
    ///
    /// The vCPUs were asked to end. The control thread calls `repeat` from time to time
    /// as long as it runs, because its owner may wait for its end and nothing else.
    pub(crate) fn begin_end(&self, repeat: impl Fn() + Send + Sync + 'static) {
        // First, because the control thread looks for it when it is woken up.
        self.ending.begin_with(repeat);
        let _ = self.requests.send(Request::Wake);
    }

    /// The delays until now.
    pub fn delay_statistics(&self) -> DelayStatistics {
        *self.delays.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A [`ControlHandle`] that does not count: the control thread ends although it exists.
#[derive(Debug)]
pub(crate) struct WeakControlHandle(Weak<mpsc::Sender<Request>>);

impl WeakControlHandle {
    /// Asks for [`ControlHandle::pci_state`], with the list of the devices at the same moment. The
    /// result is disconnected if the VM ends first.
    pub(crate) fn ask_for_pci_state(&self) -> mpsc::Receiver<Result<SavedPci, PciNotSaved>> {
        let (reply, answer) = mpsc::channel();
        if let Some(requests) = self.0.upgrade() {
            let _ = requests.send(Request::PciState(reply));
        }
        answer
    }
}

/// What a save needs of the devices. Both parts are from the same moment, so they always fit together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SavedPci {
    pub(crate) state: PciState,
    /// The devices for the saved configuration ([`kinds`]).
    pub(crate) devices: Vec<DeviceSlot>,
}

/// Why [`Control::run`] returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlEnd {
    /// The guest asked for a reset.
    ResetRequested,
    /// The guest turned its power off (S-V6).
    PoweredOff,
    /// The host kernel refused to remove a BAR. The VM must not continue, because its
    /// addresses are not what they should be (S-E5).
    ///
    /// All vCPUs have to end at once, and not only the one that asked for the change: the
    /// others can still run and access the wrong addresses.
    /// [`VcpuThreads`](crate::vcpu_threads::VcpuThreads) does that by itself, because the
    /// request ends with [`Outcome::Terminated`]. Any other owner of vCPUs has to do it
    /// when [`Control::run`] returns this.
    BarNotRemoved,
    /// The UEFI variables have failed. No vCPU may run any more, because nobody protects them.
    VariablesFailed,
    /// The firmware does not use the device for the UEFI variables. It is another one than the VM
    /// needs, and would keep them where the guest can change them.
    FirmwareWithoutVariables,
    /// Every [`ControlHandle`] was dropped.
    Unused,
    /// The vCPUs were asked to end 30 seconds ago, and at least one still has its
    /// [`ControlHandle`], for example because a device blocks it. If the control thread was
    /// moving a BAR then, it has given that up.
    ///
    /// If the guest has asked for a reset or turned its power off in the meantime, that is the
    /// result instead.
    NotEnded,
}

/// Why a VM was reset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResetReason {
    /// The guest asked for it through a port (S-A4).
    Guest,
    /// The guest caused a triple fault (S-V5).
    TripleFault,
    /// The operator asked for it.
    Operator,
}

/// A vCPU and its thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VcpuThread {
    /// The ID of the vCPU.
    pub vcpu: u32,
    /// The ID of the thread, as `gettid` returns it.
    pub thread: i32,
}

/// Something that the operator of the VM should know.
///
/// I/O of a VM that has ended can still fail. [`Self::DeviceFailed`], [`Self::DiskError`] and
/// [`Self::DiskWaits`] then come before the [`Self::Started`] of the next VM: before
/// [`Self::Reset`], while the VM waits after [`Self::Failed`], or when
/// [`Machine::run`](crate::machine::Machine::run) is called again. So each of them that comes
/// before a [`Self::Started`] is about the last VM.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Event {
    /// The threads of all vCPUs exist. The guest starts after the function that receives
    /// this event has returned, unless the VM is paused. Each reset creates new threads, so
    /// whoever pins them to CPUs has to do that again (S-L3).
    Started {
        /// The vCPUs, in the order of their IDs.
        threads: Vec<VcpuThread>,
        /// Whether this VM is paused because the last one was. Its guest then starts only after
        /// [`Self::Resumed`]. That can follow at once, if the reset has canceled a save that had
        /// paused the last one. If this is false, [`Self::Paused`] can still come before the first
        /// instruction of the guest. It is always false for a VM that was restored, however long
        /// that has waited to continue.
        paused: bool,
    },
    /// A saved VM is about to continue, and this is what is known about it. It comes once, right
    /// before [`Self::Started`], or before [`Self::NewGenerationId`] if that is sent.
    Restored(Box<Restored>),
    /// The VM has another VM Generation ID (S-A7) than before: it is a new VM and
    /// [`Config::generation_id`](crate::machine::Config::generation_id) had none, it was restored
    /// ([`SavedVm::generation_id`](crate::machine::SavedVm::generation_id)), or somebody has called
    /// [`MachineHandle::change_generation_id`].
    ///
    /// Whoever starts the VM again later has to keep this, and to give it to the VM then. For a new
    /// or restored VM, this is right before the first [`Self::Started`]. The guest executes nothing
    /// before the function that receives this event has returned, so the value can be stored
    /// first. After [`MachineHandle::change_generation_id`], the guest does not wait for this.
    ///
    /// The clocks of a restored guest already go then, so the guest misses the time that the
    /// function takes. To store the value slowly, set [`SavedVm::waits`], store
    /// [`MachineHandle::generation_id`] as soon as the state is
    /// [`VmState::Prepared`](crate::machine::VmState::Prepared), and then call
    /// [`MachineHandle::resume`]. This event still comes after that, with the same value. The
    /// function should then return at once.
    ///
    /// [`SavedVm::waits`]: crate::machine::SavedVm::waits
    /// [`MachineHandle::generation_id`]: crate::machine::MachineHandle::generation_id
    /// [`MachineHandle::resume`]: crate::machine::MachineHandle::resume
    /// [`MachineHandle::change_generation_id`]: crate::machine::MachineHandle::change_generation_id
    NewGenerationId(GenerationId),
    /// The firmware has given no possible address to these BARs, so they cannot respond, and the
    /// guest cannot use their devices (S-F4). The VM continues, but if one BAR does not fit, the
    /// firmware can give up all of them. Then it finds no disk and prints nothing.
    ///
    /// This is about all BARs of the VM, the largest first, because it is probably the reason. It
    /// comes when the firmware is done with them, whether they are enabled or not, and before the
    /// guest starts an operating system, which could still find addresses for them. It is sent
    /// once, and not again after a reset. Without firmware it does not exist.
    BarsNotAssigned {
        /// The BARs with their kinds and sizes. There is at least one.
        bars: Vec<(BarId, Bar)>,
    },
    /// The guest enabled a BAR that has not responded for a second, because its address
    /// is not possible or another BAR is there. This is not sent for a BAR of
    /// [`Self::BarsNotAssigned`] until it has responded once, also after a reset.
    BarHidden(BarId),
    /// The host refused to register a BAR. It does not respond, and the device is broken.
    BarFailed {
        /// The BAR.
        bar: BarId,
        /// What the host said.
        error: String,
    },
    /// The guest reset the device in this slot, or turned off its bus master bit, 30 seconds
    /// ago, and I/O of the device is still not finished. The vCPU that did this waits until
    /// it is finished or the VM ends (S-Q4, D-37). This is sent at most once a minute for
    /// each device.
    ///
    /// Or the next VM should have started 30 seconds ago, and cannot because of this I/O of the
    /// last one, or because the host has not finished a flush for a save or the change of a tap.
    /// This is sent each time that [`Machine::run`](crate::machine::Machine::run)
    /// fails for this reason. If
    /// [`Machine::wait_until_unused`](crate::machine::Machine::wait_until_unused) fails, this
    /// is not sent.
    ///
    /// Or the driver of a network interface has started the device or changed its offloads, and the
    /// host has not finished the change of its tap for that after 30 seconds. After a start, the
    /// interface does not work until the host has finished. During another change, it works, but
    /// executes no commands. No vCPU waits for the change, except if the driver resets the device
    /// or turns its bus master off during a command. That causes no second event for the same
    /// change. This is also sent if the driver has reset the device since a start. The limit of
    /// once a minute applies.
    IoNotFinished {
        /// The slot.
        slot: PciSlot,
    },
    /// The next VM should have started 30 seconds ago, and cannot, because a save that the reset
    /// has canceled still uses the RAM of the last one. The disk probably does not answer. The
    /// next VM starts as soon as that is over. This is sent once for each such reset.
    SaveNotFinished,
    /// The device in this slot stopped, because its driver broke a rule, the host returned an
    /// error, or the VMM has a bug. It works again after the guest has reset it (S-Q5). If the
    /// bug is in that reset, which the error then says, it works again only in the next VM.
    ///
    /// If the device fails again within a minute, this is sent after that minute, unless the
    /// device works again or another VM has started by then. It is sent earlier if no other VM
    /// follows the last one, and before [`Self::Failed`]. Both can be after [`Self::Reset`], if
    /// the next VM could not be created.
    DeviceFailed {
        /// The slot.
        slot: PciSlot,
        /// What happened.
        error: String,
    },
    /// The host returned an error for a request to the disk in this slot, and the guest got an
    /// error too, unless the disk was removed before (S-J3, S-J5). After a failed flush, data can be lost that the guest wrote
    /// earlier, also if the next flush succeeds. This is sent at most once a minute for each
    /// disk, with the last error, but possibly once more when no other VM follows, and before
    /// [`Self::Failed`].
    DiskError {
        /// The slot.
        slot: PciSlot,
        /// What the host said.
        error: String,
    },
    /// The host could not write to the disk in this slot. The disk keeps the requests of the
    /// guest until [`Disk::retry`](crate::virtio::Disk::retry) is called, and takes no others
    /// (S-J5). The same limit applies, unless the disk still waits after that time.
    ///
    /// If the VM of these requests has ended, they are gone, and there is nothing to try again.
    /// Until its last I/O is finished, [`Disk::is_waiting`](crate::virtio::Disk::is_waiting) and
    /// [`Disk::retry`](crate::virtio::Disk::retry) can still return true.
    DiskWaits {
        /// The slot.
        slot: PciSlot,
        /// Why the disk waits.
        cause: WaitCause,
        /// What the host said.
        error: String,
    },
    /// The host refused to remove a BAR, which ends the VM.
    BarNotRemoved {
        /// The BAR.
        bar: BarId,
        /// What the host said.
        error: String,
    },
    /// The process that keeps the UEFI variables, or the connection to it, has failed. This ends the
    /// VM, and no other one follows, because nobody would protect the variables. Only if another process can
    /// keep them, the operator can still reset the VM. It is sent once for each connection.
    VariablesFailed {
        /// What happened.
        error: String,
    },
    /// If the process that keeps the UEFI variables fails from now on, the operator cannot reset the VM: no
    /// other process can be started. The VM goes on until then. It is sent once.
    VariablesNotRenewable,
    /// The guest changes its UEFI variables so often that the process that keeps them has delayed it.
    /// This is sent at most once a minute, also after a reset.
    VariablesDelayed,
    /// The process that keeps the UEFI variables wants to tell the user something, when it begins to use
    /// them or refuses that. TiVisor has not checked it.
    VariablesNote(Note),
    /// The host did not give all the 2 MiB pages that were checked when the RAM was
    /// allocated (D-11). The VM runs, but probably slower. This is sent once, and not again
    /// after a reset.
    HugePagesMissing(RamStatus),
    /// Nobody knows whether the host gave all the 2 MiB pages, because their state could not
    /// be read (D-11). None are known to be missing. This is also sent only once.
    HugePagesUnknown(RamStatus),
    /// The guest asked for a sleep type that is not offered (S-A5). It continues to run. This
    /// is sent once, and not again after a reset.
    SleepIgnored {
        /// The number of the sleep type.
        sleep_type: u8,
    },
    /// The host refused at least once to send the signal that stops a vCPU. It is sent again
    /// while the vCPU does not stop (S-V4). This is sent once, when the vCPUs of a VM have ended.
    SignalNotSent {
        /// What the host said.
        error: String,
    },
    /// The host refused to tell a vCPU that it was paused (S-T4). The VM continues, but its guest
    /// can take the pause for a CPU that hangs, and report that. This is sent once, and not again
    /// after a reset.
    PauseNotAnnounced {
        /// What the host said.
        error: String,
    },
    /// The vCPUs do not share one clock, so the time of the guest can go back (S-T1). This is
    /// sent once, before the VM starts, and not again after a reset. For a VM that was restored, it
    /// can also come a second after the start, because KVM decides then whether they do (D-6).
    ClockNotShared(ClockStatus),
    /// The state of a restored VM has no values for some MSRs that KVM has here, probably because
    /// an older kernel has saved it. They have their initial values. This is sent once.
    MsrsNotSaved {
        /// Each with the ID of its vCPU.
        msrs: Vec<(u32, u32)>,
    },
    /// The state of a restored VM has values for some MSRs that KVM does not have here,
    /// probably because another version of the kernel has saved it. The values were 0 and the guest
    /// cannot use these MSRs, so it does not notice (S-L2). This is sent once.
    MsrsLeftOut {
        /// Each with the ID of its vCPU.
        msrs: Vec<(u32, u32)>,
    },
    /// A VM was to continue with the real time ([`GuestTime::Real`](crate::clock::GuestTime::Real)),
    /// but the clock of this host is behind the one of the save. The VM continues with the time of
    /// the save (D-7). One of the two clocks is wrong. This is sent once.
    RealTimeWentBack {
        /// How far it is behind.
        by: Duration,
    },
    /// The guest continues after it was stopped for longer than
    /// [`LONG_STOP`](crate::clock::LONG_STOP). Its clocks have moved by all of that at once, and
    /// Linux can then read wrong times for a moment (S-T3). This comes with each such pause, save or
    /// restore. It is sent before the vCPUs run, but they may already do so when it arrives.
    LongStop {
        /// How long the guest was stopped. This has the time before a save, and the time by which a
        /// restore has advanced the clocks ([`GuestTime::Real`](crate::clock::GuestTime::Real)). If
        /// a vCPU has executed the guest for less than a second in total since another stop, this
        /// has that one too, and all of the time since then. The time in which a device handles an
        /// access of a vCPU is not a part of that second. If a device has not answered yet when the
        /// guest is stopped, the stop begins with that access.
        stopped: Duration,
    },
    /// All vCPUs are paused ([`MachineHandle::pause`](crate::machine::MachineHandle::pause) or
    /// [`MachineHandle::save`](crate::machine::MachineHandle::save)). This can come after that
    /// function has returned. It is missing if the pause failed, and if [`Self::Started`] has told
    /// already that the VM is paused.
    ///
    /// The pause lasts until [`Self::Resumed`] or until
    /// [`Machine::run`](crate::machine::Machine::run) returns. A reset does not end it, and
    /// neither does [`Self::Failed`]. This event is not repeated then, but [`Self::Started`]
    /// tells that the next VM is paused too.
    Paused,
    /// The vCPUs continue after a pause, or after a save that has failed. This is sent before
    /// anything that the guest does then.
    Resumed,
    /// As [`Self::Paused`], but because a disk keeps a write that has failed
    /// ([`PauseReasons::disk_error`](crate::machine::PauseReasons::disk_error)). A reset ends this,
    /// and there is no other event for that than [`Self::Started`]. Another write can still fail
    /// after this.
    PausedForDisk,
    /// The VM stays paused, but the reasons are not those of the last event any more.
    PauseReasonsChanged(PauseReasons),
    /// The VM cannot continue, or the next one could not be created. It waits for the operator
    /// ([`Config::failure_timeout`](crate::machine::Config::failure_timeout)). Without that time,
    /// this is not sent, because [`Machine::run`](crate::machine::Machine::run) returns the error.
    Failed {
        /// What happened, with the registers of the vCPU if one has failed.
        error: String,
    },
    /// The next VM cannot start yet: the host does not have enough memory for its RAM, because that of
    /// the last one has not come back. This is sent after a second, and at most once a minute. There is
    /// no event at the end of the wait.
    ResetWaitsForMemory,
    /// The VM was reset. A new one starts next, after a delay if there were many resets.
    ///
    /// If the new one cannot be created, [`Self::DeviceFailed`], [`Self::DiskError`] and
    /// [`Self::DiskWaits`] of the old one can still follow.
    Reset(ResetReason),
}

/// Limits the slow operations that a guest can cause in the host kernel (D-28).
///
/// The numbers are provisional.
#[derive(Debug)]
struct Limit {
    /// When all operations until now are paid for. This is in the past while the guest
    /// causes less than the limit.
    paid: Instant,
}

impl Limit {
    /// One operation costs this much time: 100 per second.
    const COST: Duration = Duration::from_millis(10);
    /// Operations that a guest can cause at once: 1000.
    const BURST: Duration = Duration::from_secs(10);

    /// What a reset costs, as a number of operations. After 10 resets at once, this
    /// allows one per second, so a guest that needs longer to boot never has to wait.
    const RESET: u32 = 100;

    /// Counts operations. Returns when the guest may continue, unless that is now.
    fn charge(&mut self, operations: u32, now: Instant) -> Option<Instant> {
        if operations == 0 {
            return None;
        }
        self.paid = self.paid.max(now) + Self::COST * operations;
        let end = self.paid.checked_sub(Self::BURST)?;
        (end > now).then_some(end)
    }
}

/// Gets every event, with the number of resets before the VM that it is about.
pub(crate) type OnEvent = Box<dyn FnMut(u64, Event) + Send>;

/// The limits for what a guest can cause. They belong to the process and not to the VM,
/// so that a guest cannot avoid them with a reset.
pub(crate) struct Limits {
    on_event: OnEvent,
    /// The VM that the events are about, unless it is [`Self::last_boot`].
    boot: u64,
    /// The last VM that ran.
    last_boot: u64,
    slow_operations: Limit,
    delays: Arc<Mutex<DelayStatistics>>,
    /// When [`Event::BarHidden`] was last sent.
    hidden_event: BTreeMap<BarId, Instant>,
    /// When [`Event::BarFailed`] was last sent.
    failed_event: BTreeMap<BarId, Instant>,
    /// When [`Event::IoNotFinished`] was last sent for each slot.
    io_event: BTreeMap<PciSlot, Instant>,
    /// When [`Event::DeviceFailed`], [`Event::DiskError`] and [`Event::DiskWaits`] were last
    /// sent for each slot.
    device_event: BTreeMap<(PciSlot, FailureKind), Instant>,
    /// Whether [`Event::BarsNotAssigned`] was sent.
    bars_event: bool,
    /// The BARs of that event that have not responded since then.
    not_assigned: BTreeSet<BarId>,
    /// Whether [`Event::HugePagesMissing`] was sent.
    missing_event: bool,
    /// Whether [`Event::HugePagesUnknown`] was sent.
    unknown_event: bool,
    /// Whether [`Event::ClockNotShared`] was sent.
    clock_event: bool,
    /// Whether [`Event::SleepIgnored`] was sent.
    sleep_event: bool,
    /// Whether [`Event::SignalNotSent`] was sent.
    signal_event: bool,
    /// Whether [`Event::PauseNotAnnounced`] was sent.
    pause_event: bool,
    lost_with_removed: LostWithRemoved,
    late_events: LateEvents,
    gone_devices: GoneDevices,
    /// The failures of the devices of the last VM that ran.
    last_failures: Option<ReportedFailures>,
    /// Whether [`Event::VariablesFailed`] was sent.
    variables_event: bool,
    /// From the process that keeps the UEFI variables, until it is reported.
    variables_note: NoteSlot,
    /// When [`Event::VariablesDelayed`] was last sent.
    delay_event: Option<Instant>,
    /// When [`Event::ResetWaitsForMemory`] was last sent.
    memory_event: Option<Instant>,
    /// Why the VM is paused, as far as the events say it.
    pause_reasons: PauseReasons,
    /// The value of the last [`Event::NewGenerationId`].
    generation_id: Option<GenerationId>,
}

impl Limits {
    /// Nothing was counted yet.
    pub(crate) fn new(on_event: OnEvent) -> Self {
        Self {
            on_event,
            boot: 0,
            last_boot: 0,
            slow_operations: Limit {
                paid: Instant::now(),
            },
            delays: Arc::default(),
            hidden_event: BTreeMap::new(),
            failed_event: BTreeMap::new(),
            io_event: BTreeMap::new(),
            device_event: BTreeMap::new(),
            bars_event: false,
            not_assigned: BTreeSet::new(),
            missing_event: false,
            unknown_event: false,
            clock_event: false,
            sleep_event: false,
            signal_event: false,
            pause_event: false,
            lost_with_removed: LostWithRemoved::default(),
            late_events: LateEvents::default(),
            gone_devices: GoneDevices::default(),
            last_failures: None,
            variables_event: false,
            variables_note: NoteSlot::default(),
            delay_event: None,
            memory_event: None,
            pause_reasons: PauseReasons::default(),
            generation_id: None,
        }
    }

    /// Sends an event about the current VM.
    fn send(&mut self, event: Event) {
        (self.on_event)(self.boot, event);
    }

    /// Reports 2 MiB pages that are missing or unknown, but each only the first time.
    pub(crate) fn report_ram(&mut self, status: &RamStatus) {
        let (sent, event): (_, fn(_) -> _) = if status.pages_missing() {
            (&mut self.missing_event, Event::HugePagesMissing)
        } else if !status.check_passed() {
            (&mut self.unknown_event, Event::HugePagesUnknown)
        } else {
            return;
        };
        if !std::mem::replace(sent, true) {
            self.send(event(status.clone()));
        }
    }

    /// Reports that a reset waits for the memory of the last VM.
    pub(crate) fn report_wait_for_memory(&mut self) {
        let now = Instant::now();
        let last = self.memory_event;
        if last.is_none_or(|last| now >= last + EVENT_INTERVAL) {
            self.memory_event = Some(now);
            self.send(Event::ResetWaitsForMemory);
        }
    }

    /// Reports that the vCPUs do not share one clock, but only the first time.
    pub(crate) fn report_clock(&mut self, status: ClockStatus) {
        if !status.is_common() && !std::mem::replace(&mut self.clock_event, true) {
            self.send(Event::ClockNotShared(status));
        }
    }

    /// Reports BARs without a possible address, but only the first time.
    fn report_unusable_bars(&mut self, mut bars: Vec<(BarId, Bar)>) {
        if !bars.is_empty() && !std::mem::replace(&mut self.bars_event, true) {
            bars.sort_by_key(|&(id, bar)| (Reverse(bar.size), id));
            self.not_assigned = bars.iter().map(|&(id, _)| id).collect();
            self.send(Event::BarsNotAssigned { bars });
        }
    }

    /// Reports that a request of the guest was ignored, but only the first time.
    fn report_sleep(&mut self, sleep_type: u8) {
        if !std::mem::replace(&mut self.sleep_event, true) {
            self.send(Event::SleepIgnored { sleep_type });
        }
    }

    /// Reports that a signal was not sent, but only the first time.
    pub(crate) fn report_signal(&mut self, error: &io::Error) {
        if !std::mem::replace(&mut self.signal_event, true) {
            let error = error.to_string();
            self.send(Event::SignalNotSent { error });
        }
    }

    /// Reports that the guest was not told about a pause, but only the first time.
    fn report_pause_error(&mut self, error: String) {
        if !std::mem::replace(&mut self.pause_event, true) {
            self.send(Event::PauseNotAnnounced { error });
        }
    }

    /// Reports that the UEFI variables have failed, unless that was reported already: the control
    /// thread can have ended before it has got the event.
    pub(crate) fn report_variables(&mut self, fault: VariablesFault) {
        let error = fault.to_string();
        self.report_state(Event::VariablesFailed { error });
    }

    /// Another process keeps the variables now, and its failure would be another event.
    pub(crate) fn variables_are_back(&mut self) {
        self.variables_event = false;
    }

    /// Reports the note of the process that keeps the UEFI variables, if nobody has done that.
    pub(crate) fn report_variables_note(&mut self) {
        let note = self.variables_note.lock().take();
        if let Some(note) = note {
            self.report_state(Event::VariablesNote(note));
        }
    }

    /// Reports a reset. If the guest caused it, counts it and returns when the next VM may
    /// start, unless that is now.
    ///
    /// Failures that the limit still delays are not reported before, or a guest could avoid the
    /// limit. They stay until the next VM ends, because it may never be created. If it is, they
    /// are never reported.
    ///
    /// `boot` is the number of the next VM, and what follows is about that one.
    pub(crate) fn reset(&mut self, reason: ResetReason, boot: u64) -> Option<Instant> {
        self.boot = boot;
        self.send(Event::Reset(reason));
        match reason {
            ResetReason::Operator => None,
            ResetReason::Guest | ResetReason::TripleFault => {
                self.slow_operations.charge(Limit::RESET, Instant::now())
            }
        }
    }

    /// Reports why the VM cannot continue. The failures that the limit has delayed come first,
    /// because they can be the reason, and a reset would forget them. `boot` is the number of the
    /// VM that cannot continue. It can be the next one, without any other event about it.
    pub(crate) fn report_error(&mut self, error: String, boot: u64) {
        self.report_last_failures();
        self.boot = boot;
        self.send(Event::Failed { error });
    }

    /// Reports I/O that keeps the next VM from starting, however often that happens.
    pub(crate) fn report_unfinished_io(&mut self, slots: &[PciSlot]) {
        let now = Instant::now();
        for &slot in slots {
            self.io_event.insert(slot, now);
            (self.on_event)(self.last_boot, Event::IoNotFinished { slot });
        }
    }

    /// Reports that a VM has started, or that it is paused or resumed. Whoever only sees the events
    /// has to know at any time whether the VM is paused, also if one of them got lost because a VM
    /// ended just then. So this leaves out what says nothing new.
    fn report_state(&mut self, event: Event) {
        let last = self.pause_reasons;
        let event = match event {
            Event::Started { threads, paused } => {
                let paused = paused || last.operator;
                // The disks of the last VM are gone.
                self.pause_reasons = PauseReasons {
                    operator: paused,
                    disk_error: false,
                };
                Event::Started { threads, paused }
            }
            Event::Paused => {
                return self.report_pause(PauseReasons {
                    operator: true,
                    ..last
                });
            }
            Event::PausedForDisk => {
                return self.report_pause(PauseReasons {
                    disk_error: true,
                    ..last
                });
            }
            Event::Resumed => return self.report_pause(PauseReasons::default()),
            Event::PauseReasonsChanged(reasons) => return self.report_pause(reasons),
            Event::NewGenerationId(id) => {
                self.generation_id = Some(id);
                event
            }
            Event::VariablesFailed { .. } => {
                if std::mem::replace(&mut self.variables_event, true) {
                    return;
                }
                event
            }
            Event::VariablesDelayed => {
                let now = Instant::now();
                let last = self.delay_event;
                if last.is_some_and(|last| now < last + EVENT_INTERVAL) {
                    return;
                }
                self.delay_event = Some(now);
                event
            }
            event => event,
        };
        self.send(event);
    }

    /// Reports the reasons for a pause, unless they are as before.
    fn report_pause(&mut self, reasons: PauseReasons) {
        let last = std::mem::replace(&mut self.pause_reasons, reasons);
        if last == reasons {
            return;
        }
        if reasons.is_empty() {
            return self.send(Event::Resumed);
        }
        if !last.is_empty() {
            return self.send(Event::PauseReasonsChanged(reasons));
        }
        // One event for the pause, whatever the reason is.
        match reasons {
            PauseReasons::DISK_ERROR => self.send(Event::PausedForDisk),
            PauseReasons::OPERATOR => self.send(Event::Paused),
            _ => {
                self.send(Event::Paused);
                self.send(Event::PauseReasonsChanged(reasons));
            }
        }
    }

    /// Reports the VM Generation ID after the VM has ended, unless [`Event::NewGenerationId`] had
    /// it already. The control thread ignores what waits for it when it ends, but the next VM has
    /// this value, and whoever stores it would keep an old one.
    pub(crate) fn report_generation_id(&mut self, id: GenerationId) {
        if self.generation_id != Some(id) {
            self.report_state(Event::NewGenerationId(id));
        }
    }

    /// Forgets the events of the devices that have gone ([`GoneDevices`]). Call this before another one can
    /// have any: when a VM gets its devices, and when one comes into it.
    fn forget_devices(&mut self) {
        let gone = self.gone_devices.take();
        if gone == 0 {
            return;
        }
        // The ports themselves are on the bus and stay.
        let is_other = |slot: PciSlot| slot.function().is_none() || gone & 1 << slot.device() == 0;
        self.device_event.retain(|(slot, _), _| is_other(*slot));
        self.io_event.retain(|slot, _| is_other(*slot));
        self.failed_event.retain(|bar, _| is_other(bar.slot));
        self.hidden_event.retain(|bar, _| is_other(bar.slot));
        self.not_assigned.retain(|bar| is_other(bar.slot));
    }

    /// No VM runs any more until the operator starts one, so none is paused.
    pub(crate) fn end_pause(&mut self) {
        self.pause_reasons = PauseReasons::default();
    }

    /// Reports a canceled save that keeps the next VM from starting.
    pub(crate) fn report_unfinished_save(&mut self) {
        (self.on_event)(self.last_boot, Event::SaveNotFinished);
    }

    /// Reports the failures of these devices. If `limited`, that is done at most once a minute
    /// for each device, except for those that were removed, and the others stay for a later call.
    /// `boot` is the number of their VM.
    fn report_failures(&mut self, failures: &ReportedFailures, limited: bool, boot: u64) {
        let now = Instant::now();
        let may_report = |key| !limited || self.device_event_time(key).is_none_or(|t| now >= t);
        self.report_taken(failures.take(may_report), now, boot);
    }

    fn report_taken(&mut self, failures: Vec<TakenFailure>, now: Instant, boot: u64) {
        for failure in failures {
            let TakenFailure {
                key,
                error,
                cause,
                is_of_removed,
            } = failure;
            if !is_of_removed {
                self.device_event.insert(key, now);
            }
            let (slot, kind) = key;
            let event = match (kind, cause) {
                (FailureKind::DiskWaits, Some(cause)) => Event::DiskWaits { slot, cause, error },
                (FailureKind::Device, _) => Event::DeviceFailed { slot, error },
                (FailureKind::DiskError | FailureKind::DiskWaits, _) => {
                    Event::DiskError { slot, error }
                }
            };
            (self.on_event)(boot, event);
        }
    }

    /// Reports the failures that the limit has delayed, because the last VM has ended and no
    /// later time will come. Each failure is reported once, however often this is called.
    pub(crate) fn report_last_failures(&mut self) {
        self.report_failures_of_last_vm(false);
    }

    /// Reports the failures that the devices of the last VM have had since its end, because the
    /// next VM forgets them. I/O can still be in flight then. The limit applies, because the
    /// guest can cause a reset too. Each failure is reported once, however often this is called.
    pub(crate) fn report_late_failures(&mut self) {
        self.report_failures_of_last_vm(true);
    }

    /// Reports what was found out about removed devices since the end of the last VM, and nothing about
    /// the others: whoever waits for the files is the last one who can do it.
    pub(crate) fn report_removed_devices(&mut self) {
        self.report_late_events(self.last_boot);
        if let Some(failures) = &self.last_failures {
            let removed = failures.take_of_removed();
            self.report_taken(removed, Instant::now(), self.last_boot);
        }
    }

    fn report_failures_of_last_vm(&mut self, limited: bool) {
        self.report_late_events(self.last_boot);
        // I/O that is still in flight can fail later, so this is not removed here.
        if let Some(failures) = self.last_failures.clone() {
            self.report_failures(&failures, limited, self.last_boot);
        }
    }

    /// When the next event of this kind is allowed for this slot, unless there was none.
    fn device_event_time(&self, key: (PciSlot, FailureKind)) -> Option<Instant> {
        let last = self.device_event.get(&key);
        last.map(|&last| last + EVENT_INTERVAL)
    }

    /// Counts a delay that ends now.
    pub(crate) fn count_delay(&self, since: Instant) {
        let mut delays = self.delays.lock().unwrap_or_else(PoisonError::into_inner);
        delays.count += 1;
        delays.total += since.elapsed();
    }

    /// The statistics, which stay the same object over all resets.
    pub(crate) fn delays(&self) -> Arc<Mutex<DelayStatistics>> {
        Arc::clone(&self.delays)
    }

    /// See [`LostWithRemoved`].
    pub(crate) fn lost_with_removed(&self) -> LostWithRemoved {
        self.lost_with_removed.clone()
    }

    /// Where events have to be for [`Self::report_late_events`]. It stays the same object, too.
    pub(crate) fn late_events(&self) -> LateEvents {
        self.late_events.clone()
    }

    /// Where the ports have to be whose device has gone. It stays the same object, too.
    pub(crate) fn gone_devices(&self) -> GoneDevices {
        self.gone_devices.clone()
    }

    /// Reports what was found out about removed devices. `boot` is the number of the VM.
    fn report_late_events(&mut self, boot: u64) {
        for event in self.late_events.take() {
            (self.on_event)(boot, event);
        }
    }

    /// Where a note has to be for [`Self::report_variables_note`]. It stays the same object, too.
    pub(crate) fn variables_note(&self) -> NoteSlot {
        self.variables_note.clone()
    }
}

/// A request whose change is made, but that has no answer yet.
struct Waiting {
    since: Instant,
    /// When the limit for slow operations allows the answer. `None` if it already does.
    until: Option<Instant>,
    /// The answer has to wait for the I/O of the function in this slot, whichever request
    /// began that. Registers are read when any request arrives, so it can have been the
    /// request of another vCPU.
    slot: Option<PciSlot>,
    /// It waits only for I/O with a lower number. Later I/O has nothing to do with the request, and
    /// behind a root port there could always be more of it: a function begins no new I/O while a
    /// vCPU waits for it, but another function does.
    end: u64,
    reply: Reply,
}

/// I/O that has to finish before a vCPU can continue.
struct Io {
    /// In the order in which the waits for it began.
    number: u64,
    unfinished: UnfinishedIo,
    since: Instant,
    reported: bool,
}

/// Handles the requests, one at a time.
pub struct Control {
    editor: BusEditor,
    requests: mpsc::Receiver<Request>,
    /// Sends to `requests`. Weak, because `run` ends when every handle was dropped.
    wake: Weak<mpsc::Sender<Request>>,
    limits: Limits,
    delays_allowed: bool,
    /// Once the VM is ending, no request may wait.
    ending: Arc<Ending>,
    /// At most one for each vCPU.
    waiting: Vec<Waiting>,
    io: Vec<Io>,
    /// The number of the next [`Io`].
    next_io: u64,
    /// [`IO_TIMEOUT`], except in tests.
    io_timeout: Duration,
    /// Since when each hidden BAR is hidden. `None` after it was reported.
    hidden: BTreeMap<BarId, Option<Instant>>,
    /// Asks whether the vCPUs share one clock, once at this time. There is no time while the
    /// vCPUs must not run.
    clock_check: Option<(Option<Instant>, ClockCheck)>,
    /// `None` if nobody pauses the VM because of a disk.
    on_disk_pause: Option<OnDiskPause>,
    /// `None` if nobody changes the devices.
    device_changes: Option<Box<dyn DeviceChanges>>,
    removals: Vec<Removal>,
    detaching: Vec<Detaching>,
    /// Whether a device was removed since [`DiskPauseStep::DiskRemoved`].
    has_removed: bool,
    /// Whether it is known that the guest was ready for devices that come and go.
    guest_was_ready: bool,
    /// The ports for hotplug whose device the guest has used, one bit for each slot.
    used: u32,
}

impl From<UpdateError> for ControlEnd {
    fn from(error: UpdateError) -> Self {
        match error {
            UpdateError::NotDetached { .. } => Self::BarNotRemoved,
            UpdateError::StillInUse => Self::NotEnded,
        }
    }
}

/// Decides which changes of the devices begin. The control thread calls this.
pub(crate) trait DeviceChanges: Send {
    /// The changes that begin now. As long as they last, nobody may stop the devices.
    fn begin(&mut self) -> Vec<Change>;

    /// The guest gives the device behind this port back. Returns `None` if the device has to stay,
    /// because something else happens to it or to the VM.
    fn begin_removal_by_guest(&mut self, port: u8) -> Option<Change>;

    /// The guest can find the new device behind this port. This and the next three are only for who keeps
    /// the devices for the next VM, and does not wait for the answers of the changes.
    fn added(&mut self, _port: u8) {}

    /// The device that [`Self::begin`] has returned did not get there. Returns it if whoever asked for it
    /// wants it back.
    fn not_added(
        &mut self,
        _port: u8,
        functions: Vec<Arc<dyn PciFunction>>,
        _reason: NotMade,
    ) -> Option<Vec<Arc<dyn PciFunction>>> {
        Some(functions)
    }

    /// The guest was once ready to learn of devices, and it uses the one behind this port.
    fn is_used(&mut self, _port: u8) {}

    /// The guest cannot find the device behind this port any more. Returns what the next VM would have got.
    fn removed(&mut self, _port: u8) -> Option<Arc<PortDevice>> {
        None
    }

    /// The I/O of a device that has to stop ([`Wanted::Detach`]) has ended if `has_stopped`, or has taken too
    /// long. After [`MayDetach::Yes`] and a stop, nobody can take the change back, and [`Self::detached`] or
    /// [`Self::not_stopped`] follows. This and the next three are only for who keeps the devices for the next
    /// VM.
    fn may_detach(&mut self, _port: u8, _has_stopped: bool) -> MayDetach {
        MayDetach::Yes
    }

    /// The device needs more time after all.
    fn not_stopped(&mut self, _port: u8) {}

    /// The device works as before.
    fn not_detached(&mut self, _port: u8, _reason: NotMade) {}

    /// The VM ends before [`Self::may_detach`] has decided about this device. This decides instead, so nobody can
    /// take the change back any more.
    fn take_from_ended_vm(&mut self, port: u8) -> FromEndedVm {
        FromEndedVm::Gone(self.removed(port))
    }

    /// Whether the guest can still give a device back. Otherwise the end of the VM decides.
    fn may_lose_devices(&mut self) -> bool {
        true
    }

    /// The changes that have begun and that somebody wants to take back, since the last call.
    fn canceled(&mut self) -> BTreeSet<u8>;

    /// The host has taken back what the device behind this port uses. The guest can still give the device
    /// back. Returns what the next VM would have got.
    fn detached(&mut self, port: u8) -> Option<Arc<PortDevice>>;

    /// Cleans up what is left of a removed device on another thread, and then sends the result.
    fn clean_up(&mut self, device: RemovedDevice, reply: mpsc::Sender<hotplug::End>);

    /// Drops a device for this port on another thread. It did not get there, and nobody wants it back.
    fn discard(&mut self, port: u8, functions: Vec<Arc<dyn PciFunction>>);
}

/// What happens to a device that has to stop for [`Wanted::Detach`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MayDetach {
    Yes,
    /// Somebody has taken the change back. The device has to continue.
    Canceled,
    /// The VM is about to end, and that decides ([`Control::remove_detaching`]).
    VmEnds,
}

/// What happens to a device that had to stop when its VM ends.
#[derive(Debug)]
pub(crate) enum FromEndedVm {
    /// Somebody has taken the change back before, so the next VM has the device.
    Stays,
    /// The next VM does not have it. This is what it would have got.
    Gone(Option<Arc<PortDevice>>),
}

/// A device that is not in the list any more, but that somebody can still use.
struct Removal {
    device: RemovedDevice,
    port: u8,
    /// The lists that had it, or could have had it.
    users: Vec<OldList>,
    reply: mpsc::Sender<hotplug::End>,
}

/// A device that has to stop, so that the host can take back what it uses ([`Wanted::Detach`]). It is still
/// in the list. Until the decision, the control thread can let it continue as if nothing had happened.
///
/// Only one of the ways out gets it: it is detached or continues ([`Control::finish_detaching`]), or the
/// guest gives it back or the VM ends, and then it goes as any other device.
struct Detaching {
    port: u8,
    io: UnfinishedIo,
    timeout: Duration,
    /// From the moment when the device was told to stop.
    until: Instant,
    reply: mpsc::Sender<hotplug::End>,
    in_use: PortInUse,
}

type ClockCheck = Box<dyn FnOnce() -> ClockStatus + Send>;

/// What a VM needs to pause because of a disk (S-J5). The control thread must not wait for the vCPUs,
/// so there are two steps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DiskPauseStep {
    /// A disk keeps a write that has failed, or did a moment ago. The vCPUs have to pause.
    Begin,
    /// All vCPUs are paused.
    VcpusPaused,
    /// A device was removed. It can have been the last disk that waits.
    DiskRemoved,
}

type OnDiskPause = Box<dyn FnMut(DiskPauseStep) + Send>;

impl fmt::Debug for Control {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Control")
            .field("pci", &self.editor.pci)
            .field("limit", &self.limits.slow_operations)
            .finish_non_exhaustive()
    }
}

impl Control {
    /// Takes over the bus after the initial devices were added.
    pub fn new(editor: BusEditor) -> (ControlHandle, Self) {
        Self::with_limits(editor, Limits::new(Box::new(|_, _| {})))
    }

    /// As `new`, for a VM that continues from a saved state. The devices can report failures
    /// now, so they may work from now on, but only [`RestoredDevices::resume`] lets them, which
    /// needs this value. So call [`Self::run`] after that.
    pub fn restored(bus: RestoredBus) -> (ControlHandle, Self, RestoredDevices) {
        Self::restored_with_limits(bus, Limits::new(Box::new(|_, _| {})))
    }

    /// As `restored`, for a VM whose resets keep the limits.
    pub(crate) fn restored_with_limits(
        bus: RestoredBus,
        limits: Limits,
    ) -> (ControlHandle, Self, RestoredDevices) {
        let (handle, control) = Self::with_limits(bus.into_editor(), limits);
        let pci = control.editor.pci.as_ref();
        let devices = RestoredDevices::new(pci.expect("a restored bus has it").root());
        (handle, control, devices)
    }

    /// As `new`, but continues with the limits of an earlier VM.
    pub(crate) fn with_limits(editor: BusEditor, mut limits: Limits) -> (ControlHandle, Self) {
        limits.forget_devices();
        let (sender, requests) = mpsc::channel();
        let sender = Arc::new(sender);
        let wake = Arc::downgrade(&sender);
        if let Some(pci) = &editor.pci {
            let disks = pci.device_failures().pausing_disks();
            disks.share_lost(&limits.lost_with_removed);
            pci.connect(&(Weak::clone(&wake) as _));
        }
        let handle = ControlHandle {
            requests: sender,
            delays: Arc::clone(&limits.delays),
            ending: Arc::clone(&editor.ending),
            variables: editor.variables.clone(),
        };
        let control = Self {
            ending: Arc::clone(&editor.ending),
            editor,
            requests,
            wake,
            limits,
            delays_allowed: true,
            waiting: Vec::new(),
            io: Vec::new(),
            next_io: 0,
            io_timeout: IO_TIMEOUT,
            hidden: BTreeMap::new(),
            clock_check: None,
            on_disk_pause: None,
            device_changes: None,
            removals: Vec::new(),
            detaching: Vec::new(),
            has_removed: false,
            guest_was_ready: false,
            used: 0,
        };
        (handle, control)
    }

    /// Calls `f` for every event, on the control thread.
    ///
    /// `f` must not block: until it returns, no request is handled, not even a power
    /// off. The guest can cause [`Event::BarHidden`] and [`Event::BarFailed`], but each
    /// at most once a minute for each BAR, and [`Event::IoNotFinished`],
    /// [`Event::DeviceFailed`], [`Event::DiskError`] and [`Event::DiskWaits`], each at most once
    /// a minute for each slot. When no other VM follows, and before [`Event::Failed`], one more
    /// of the last three can come earlier for each slot.
    pub fn on_event(&mut self, mut f: impl FnMut(Event) + Send + 'static) {
        self.limits.on_event = Box::new(move |_, event| f(event));
    }

    /// Reports whether the vCPUs share one clock, when they were allowed to run for a second
    /// without a pause. They must not run yet.
    pub(crate) fn check_clock_later(
        &mut self,
        check: impl FnOnce() -> ClockStatus + Send + 'static,
    ) {
        self.clock_check = Some((None, Box::new(check)));
    }

    /// Calls `f` on the control thread for each step of a pause because of a disk.
    pub(crate) fn on_disk_pause(&mut self, f: impl FnMut(DiskPauseStep) + Send + 'static) {
        self.on_disk_pause = Some(Box::new(f));
    }

    /// Asks `changes` for what begins, after each [`ControlHandle::look_at_device_changes`]. Without
    /// this, only the guest can take devices away.
    pub(crate) fn change_devices_for(&mut self, changes: impl DeviceChanges + 'static) {
        self.device_changes = Some(Box::new(changes));
    }

    /// The disks whose failed writes pause the VM.
    pub(crate) fn pausing_disks(&self) -> PausingDisks {
        let pci = self.editor.pci.as_ref();
        pci.map_or_else(PausingDisks::default, |pci| {
            pci.device_failures().pausing_disks().clone()
        })
    }

    fn pause_for_disk(&mut self, step: DiskPauseStep) {
        if let Some(on_disk_pause) = &mut self.on_disk_pause {
            on_disk_pause(step);
        }
    }

    /// Delays are allowed exactly while the vCPUs may run.
    fn allow_delays(&mut self, allowed: bool) {
        self.delays_allowed = allowed;
        if let Some((time, _)) = &mut self.clock_check {
            // A pause can come before a vCPU has executed anything, so the time begins again.
            *time = allowed.then(|| time.unwrap_or_else(|| Instant::now() + CLOCK_CHECK_DELAY));
        }
    }

    /// See [`Limits::report_ram`].
    pub(crate) fn report_ram(&mut self, status: &RamStatus) {
        self.limits.report_ram(status);
    }

    /// See [`Limits::report_clock`].
    pub(crate) fn report_clock(&mut self, status: ClockStatus) {
        self.limits.report_clock(status);
    }

    /// Knows whether the VM has to end, also if this thread has not noticed yet.
    pub(crate) fn ending(&self) -> Arc<Ending> {
        Arc::clone(&self.ending)
    }

    /// The devices of the VM, to stop them.
    pub fn devices(&self) -> Devices {
        Devices::new(self.editor.pci.as_ref().map(|pci| pci.root()))
    }

    /// The state of the PCI bus and its devices, before the VM runs. Later,
    /// [`ControlHandle::pci_state`] returns it.
    pub fn pci_state(&self) -> Result<PciState, PciNotSaved> {
        self.saved_pci().map(|saved| saved.state)
    }

    fn saved_pci(&self) -> Result<SavedPci, PciNotSaved> {
        let pci = self.editor.pci.as_ref().ok_or(PciNotSaved::NoBus)?;
        // A vCPU is in the middle of an instruction, whose end is not part of the state.
        if !self.waiting.is_empty() || !self.io.is_empty() {
            return Err(PciNotSaved::Changing);
        }
        let list = pci.root().list();
        Ok(SavedPci {
            state: pci.state(&list, self.editor.map())?,
            devices: kinds(&list),
        })
    }

    /// Handles requests until the VM has to end.
    ///
    /// This consumes `self`, so that when it returns, waiting and later requests end
    /// with [`Outcome::Terminated`] instead of waiting forever.
    pub fn run(self) -> ControlEnd {
        let (end, mut limits, _) = self.run_and_keep_limits();
        limits.report_last_failures();
        end
    }

    /// As `run`, and returns the limits for the next VM and the I/O that has to finish
    /// before there can be one. If there is no other VM, the caller has to call
    /// [`Limits::report_last_failures`].
    pub(crate) fn run_and_keep_limits(mut self) -> (ControlEnd, Limits, Vec<UnfinishedIo>) {
        let end = self.handle_requests();
        self.ending.set_control(end);
        let end = self.ending.control().unwrap_or(end);
        let io = std::mem::take(&mut self.io);
        let mut io: Vec<_> = io.into_iter().map(|io| io.unfinished).collect();
        // Also I/O that no vCPU waits for.
        if let Some(pci) = &self.editor.pci {
            let mut work = HostWork::without_control();
            pci.stop_functions(&mut work);
            io.append(&mut work.io);
        }
        io.retain(|io| !io.is_done());
        self.remove_detaching();
        // A device can have failed after the last request was handled.
        self.report_devices();
        for mut removal in std::mem::take(&mut self.removals) {
            let own = io.iter().filter(|io| io.slot.device() == removal.port);
            removal.device.io = own.cloned().collect();
            self.clean_up(removal);
        }
        self.limits.last_boot = self.limits.boot;
        self.limits.last_failures = self
            .editor
            .pci
            .as_ref()
            .map(|pci| pci.device_failures().clone());
        (end, self.into_limits(), io)
    }

    /// Ends the use of the VM, whose vCPUs have never run.
    pub(crate) fn into_limits(self) -> Limits {
        self.limits
    }

    /// Sends an event about the state of the VM.
    pub(crate) fn send_event(&mut self, event: Event) {
        self.limits.report_state(event);
    }

    fn handle_requests(&mut self) -> ControlEnd {
        self.report_pci();
        // Nobody could wake this thread for those that came before the VM was announced.
        self.limits.report_late_events(self.limits.boot);
        loop {
            let request = match self.next_deadline() {
                None => self.requests.recv().map_err(RecvTimeoutError::from),
                Some(deadline) => {
                    let wait = deadline.saturating_duration_since(Instant::now());
                    self.requests.recv_timeout(wait)
                }
            };
            match request {
                Ok(Request::Change(ConfigChange::UpdatePci(slot), reply)) => {
                    let since = Instant::now();
                    let until = match self.update_pci() {
                        Ok(until) => until,
                        Err(e) => return e.into(),
                    };
                    self.waiting.push(Waiting {
                        since,
                        until: until.filter(|_| self.delays_allowed),
                        slot,
                        end: self.next_io,
                        reply,
                    });
                }
                Ok(Request::Change(ConfigChange::Eject { slots, seen }, reply)) => {
                    if let Err(e) = self.remove_for_guest(slots, seen) {
                        return e.into();
                    }
                    // Not after the I/O: a disk that does not answer would keep the vCPU (S-H3).
                    // Nobody waits for the answer if the VM is ending.
                    let _ = reply.send(());
                }
                Ok(Request::Change(ConfigChange::IgnoredSleep(sleep_type), reply)) => {
                    self.limits.report_sleep(sleep_type);
                    // Nobody waits for the answer if the VM is ending.
                    let _ = reply.send(());
                }
                Ok(Request::Change(ConfigChange::CheckBars, reply)) => {
                    // The right firmware has used the variables long before this.
                    let device = self.editor.variables.as_ref();
                    if device.is_some_and(|device| !device.was_used()) {
                        return ControlEnd::FirmwareWithoutVariables;
                    }
                    self.check_bars();
                    // Nobody waits for the answer if the VM is ending.
                    let _ = reply.send(());
                }
                Ok(Request::Change(ConfigChange::Reset, _)) => return ControlEnd::ResetRequested,
                Ok(Request::Change(ConfigChange::PowerOff, _)) => return ControlEnd::PoweredOff,
                Ok(Request::AllowDelays(allowed)) => self.allow_delays(allowed),
                Ok(Request::Event(event)) => self.send_event(event),
                Ok(Request::PauseError(error)) => self.limits.report_pause_error(error),
                Ok(Request::PciState(reply)) => {
                    // Nobody waits for the answer if the VM is ending.
                    let _ = reply.send(self.saved_pci());
                }
                Ok(Request::Answer(reply)) => {
                    // Nobody waits for the answer if the time is over.
                    let _ = reply.send(());
                }
                Ok(Request::DeviceChanges) => {
                    if let Err(e) = self.change_devices() {
                        return e.into();
                    }
                }
                Ok(Request::VcpusPaused) => self.pause_for_disk(DiskPauseStep::VcpusPaused),
                Ok(Request::Wake) => {}
                Ok(Request::VariablesNote) => self.limits.report_variables_note(),
                Ok(Request::VariablesFailed) => return ControlEnd::VariablesFailed,
                // The vCPU waits itself.
                Ok(Request::Change(ConfigChange::WaitForVariables, _)) => {}
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return ControlEnd::Unused,
            }
            if let Err(e) = self.look_at_guest() {
                return e.into();
            }
            let now = Instant::now();
            self.answer_requests(now);
            self.report_hidden(now);
            self.report_io(now);
            // Before the next, so that nobody gets the result of a removal before the events of the device.
            self.report_devices();
            self.finish_detaching(now);
            self.finish_removals();
            let pci = self.editor.pci.as_ref();
            // After the event about the disk, which tells the reason (S-J5).
            if pci.is_some_and(|pci| pci.device_failures().pausing_disks().take_new()) {
                self.pause_for_disk(DiskPauseStep::Begin);
            }
            // After the event about its error, too.
            if std::mem::take(&mut self.has_removed) {
                self.pause_for_disk(DiskPauseStep::DiskRemoved);
            }
            if let Some((_, check)) = self
                .clock_check
                .take_if(|(time, _)| time.is_some_and(|time| time <= now))
            {
                self.limits.report_clock(check());
            }
            if self.ending.repeat(now) {
                return ControlEnd::NotEnded;
            }
        }
    }

    /// Looks whether the guest has done what somebody can wait for: it was ready for devices that come and
    /// go, and it uses one of them (3.1 and 3.2 in `07-hotplug.md`). It can be the firmware that does the
    /// second.
    fn look_at_guest(&mut self) -> Result<(), UpdateError> {
        let Some(pci) = &self.editor.pci else {
            return Ok(());
        };
        let root = Arc::clone(pci.root());
        if self.device_changes.is_none() || !root.hotplug().guest_was_ready() {
            return Ok(());
        }
        if !std::mem::replace(&mut self.guest_was_ready, true) {
            self.change_devices()?;
        }
        let list = root.list();
        for (slot, function) in list.functions() {
            let port = slot.device();
            let is_new = self.used & 1 << port == 0;
            if slot.function().is_none() || !is_new || !root.hotplug().has_port(port) {
                continue;
            }
            let bars = function.decoding().bars;
            if bars.iter().flatten().any(|(_, address)| address.is_some()) {
                self.used |= 1 << port;
                if let Some(changes) = &mut self.device_changes {
                    changes.is_used(port);
                }
            }
        }
        Ok(())
    }

    /// Returns when the limit allows the answer, unless that is now.
    fn update_pci(&mut self) -> Result<Option<Instant>, UpdateError> {
        let result = self.change_pci(|pci, editor, work| pci.update(editor, work))?;
        Ok(result.and_then(|((), until)| until))
    }

    /// Makes the changes that may begin.
    fn change_devices(&mut self) -> Result<(), UpdateError> {
        // First, because one that begins now was not meant.
        let canceled = self
            .device_changes
            .as_mut()
            .map(|changes| changes.canceled());
        for port in canceled.into_iter().flatten() {
            if let Some(index) = self.detaching.iter().position(|d| d.port == port) {
                self.continue_device(index, NotMade::Canceled);
            }
        }
        let changes = self.device_changes.as_mut().map(|changes| changes.begin());
        let mut result = Ok(());
        for change in changes.into_iter().flatten() {
            if result.is_ok() {
                result = self.change_device(change);
            } else {
                self.refuse(change, NotMade::VmFailed);
            }
        }
        result
    }

    /// Takes the devices behind these ports away, which the guest gives back. When this returns, it cannot
    /// find them any more. Only those are meant that were there when it asked ([`ConfigChange::Eject`]).
    fn remove_for_guest(&mut self, slots: u32, seen: u64) -> Result<(), UpdateError> {
        let Some(pci) = &self.editor.pci else {
            return Ok(());
        };
        // Another vCPU can have done the same.
        let there = pci.root().hotplug().still_there(slots, seen);
        for port in hotplug_registers::slots(there) {
            // The guest was faster than the I/O. Then the device goes as usual.
            if let Some(index) = self.detaching.iter().position(|d| d.port == port) {
                let changes = self.device_changes.as_mut();
                if changes.is_some_and(|changes| !changes.may_lose_devices()) {
                    // `remove_detaching` comes soon.
                    continue;
                }
                let Detaching { reply, in_use, .. } = self.detaching.remove(index);
                self.remove_device(port, reply, in_use)?;
                continue;
            }
            let change = match &mut self.device_changes {
                Some(changes) => changes.begin_removal_by_guest(port),
                None => Some(Change::removal_by_guest(port)),
            };
            if let Some(change) = change {
                self.change_device(change)?;
            }
        }
        Ok(())
    }

    fn change_device(&mut self, change: Change) -> Result<(), UpdateError> {
        if self.editor.pci.is_none() {
            self.refuse(change, NotMade::Refused(NotChanged::NoPort));
            return Ok(());
        }
        let Change {
            port,
            wanted,
            reply,
            in_use,
        } = change;
        match wanted {
            Wanted::Add(functions) => self.add_device(port, functions, reply, in_use),
            Wanted::Remove => self.remove_device(port, reply, in_use),
            Wanted::Detach(timeout) => {
                self.begin_detach(port, timeout, reply, in_use);
                Ok(())
            }
        }
    }

    /// The function of the device behind this port, if a device can come and go there.
    fn function_behind(&self, port: u8) -> Result<(PciSlot, Arc<dyn PciFunction>), NotChanged> {
        let pci = self.editor.pci.as_ref().ok_or(NotChanged::NoPort)?;
        let root = pci.root();
        if !root.hotplug_ports().contains(&port) {
            return Err(NotChanged::NoPort);
        }
        let list = root.list();
        let is_there = |slot: PciSlot| slot != port.into() && slot.device() == port;
        let mut functions = list.functions().filter(|(slot, _)| is_there(*slot));
        let (slot, function) = functions.next().ok_or(NotChanged::Empty)?;
        Ok((slot, Arc::clone(function)))
    }

    /// Stops the device behind this port. The rest is [`Self::finish_detaching`].
    fn begin_detach(
        &mut self,
        port: u8,
        timeout: Duration,
        reply: mpsc::Sender<hotplug::End>,
        in_use: PortInUse,
    ) {
        let mut work = HostWork::new(Weak::<mpsc::Sender<_>>::clone(&self.wake));
        let result = self.function_behind(port).map_err(NotMade::Refused);
        let result = result.and_then(|(slot, function)| {
            let stopped = work.wait_for_io(slot);
            function.begin_detach(stopped).map_err(|e| match e {
                NotDetachable::NoFile => NotMade::Refused(NotChanged::NoFile),
                NotDetachable::Host(e) => NotMade::NoThread(e.raw_os_error()),
            })
        });
        match result {
            Ok(()) => self.detaching.push(Detaching {
                port,
                io: work.io.remove(0),
                timeout,
                until: Instant::now() + timeout.min(LONGEST_DETACH),
                reply,
                in_use,
            }),
            Err(reason) => {
                let wanted = Wanted::Detach(timeout);
                let change = Change {
                    port,
                    wanted,
                    reply,
                    in_use,
                };
                self.refuse(change, reason);
            }
        }
    }

    /// Takes back what the devices use that have stopped, and lets those continue that needed too long.
    ///
    /// Whether that is still right is decided with the lock of whoever accepts what could be against it. So
    /// what came first there counts.
    fn finish_detaching(&mut self, now: Instant) {
        for index in (0..self.detaching.len()).rev() {
            let Detaching {
                port, io, until, ..
            } = &self.detaching[index];
            let (port, has_stopped, is_late) = (*port, io.is_done(), now >= *until);
            if !has_stopped && !is_late {
                continue;
            }
            let decision = match &mut self.device_changes {
                Some(changes) => changes.may_detach(port, has_stopped),
                None => MayDetach::Yes,
            };
            match decision {
                MayDetach::Yes => {
                    if has_stopped && self.detach(index) {
                        continue;
                    }
                    if is_late {
                        self.continue_device(index, NotMade::TimedOut);
                    }
                }
                MayDetach::Canceled => self.continue_device(index, NotMade::Canceled),
                // The end wakes this thread. Until then, this must not come again and again.
                MayDetach::VmEnds => self.detaching[index].until = now + self.io_timeout,
            }
        }
    }

    /// The device has stopped, and nobody can take the change back. Returns false if it needs more time.
    fn detach(&mut self, index: usize) -> bool {
        let port = self.detaching[index].port;
        let detached = self.function_behind(port).ok().and_then(|(slot, f)| {
            let left = f.detach(&mut SlowOperations::default())?;
            Some((slot, left))
        });
        let Some((slot, left)) = detached else {
            if let Some(changes) = &mut self.device_changes {
                changes.not_stopped(port);
            }
            return false;
        };
        let Detaching { reply, in_use, .. } = self.detaching.remove(index);
        if let Some(pci) = &self.editor.pci {
            // As after a removal: its writes without a result are lost, and it waits for nobody.
            pci.device_failures().remove_device(slot);
            pci.root().hotplug().ask_for_device(port);
        }
        self.has_removed = true;
        // Before the result. The limit has delayed an error that has just become that of a removed device.
        self.report_devices();
        let device = RemovedDevice::detached(left, Instant::now() + self.io_timeout, in_use);
        if let Some(changes) = &mut self.device_changes {
            let ready = changes.detached(port);
            changes.clean_up(device.with_ready(ready), reply);
        }
        true
    }

    /// The device works as before.
    fn continue_device(&mut self, index: usize, reason: NotMade) {
        let Detaching {
            port,
            timeout,
            reply,
            in_use,
            ..
        } = self.detaching.remove(index);
        if let Ok((_, function)) = self.function_behind(port) {
            function.cancel_detach(&mut SlowOperations::default());
        }
        let change = Change {
            port,
            wanted: Wanted::Detach(timeout),
            reply,
            in_use,
        };
        self.refuse(change, reason);
    }

    /// The VM ends, and the next one does not have these devices, so they go like the others that the VM
    /// has lost. Nobody uses them any more. But if somebody has taken the change back before that, the next VM
    /// has the device. The table decides both at once.
    fn remove_detaching(&mut self) {
        for detaching in std::mem::take(&mut self.detaching) {
            let Detaching {
                port,
                reply,
                in_use,
                ..
            } = detaching;
            let Ok((slot, function)) = self.function_behind(port) else {
                continue;
            };
            let changes = self.device_changes.as_mut();
            let taken = changes.map(|changes| changes.take_from_ended_vm(port));
            let ready = match taken {
                Some(FromEndedVm::Stays) => {
                    // Nothing of it has to continue.
                    let wanted = Wanted::Detach(Duration::ZERO);
                    let change = Change {
                        port,
                        wanted,
                        reply,
                        in_use,
                    };
                    self.refuse(change, NotMade::Canceled);
                    continue;
                }
                Some(FromEndedVm::Gone(ready)) => ready,
                None => None,
            };
            if let Some(pci) = &self.editor.pci {
                // The caller reports the errors, and only those of removed devices have no limit.
                pci.device_failures().remove_device(slot);
            }
            let report_at = Instant::now() + self.io_timeout;
            self.removals.push(Removal {
                device: RemovedDevice::new(vec![function], report_at, in_use).with_ready(ready),
                port,
                users: Vec::new(),
                reply,
            });
        }
    }

    /// Gives a change back that was not made.
    fn refuse(&mut self, change: Change, reason: NotMade) {
        let Change {
            port,
            mut wanted,
            reply,
            in_use,
        } = change;
        if let (Wanted::Add(functions), Some(changes)) = (&mut wanted, &mut self.device_changes) {
            match changes.not_added(port, std::mem::take(functions), reason) {
                Some(back) => *functions = back,
                None => return,
            }
        }
        if let (Wanted::Detach(_), Some(changes)) = (&wanted, &mut self.device_changes) {
            changes.not_detached(port, reason);
        }
        drop(in_use);
        self.answer(port, &reply, hotplug::End::NotMade(reason, wanted));
    }

    /// Sends the result. If nobody waits for it any more, a device that it contains goes to another
    /// thread, because its drop can take long.
    fn answer(&mut self, port: u8, reply: &mpsc::Sender<hotplug::End>, end: hotplug::End) {
        if let Err(mpsc::SendError(hotplug::End::NotMade(_, Wanted::Add(functions)))) =
            reply.send(end)
            && let Some(changes) = &mut self.device_changes
        {
            changes.discard(port, functions);
        }
    }

    fn add_device(
        &mut self,
        port: u8,
        functions: Vec<Arc<dyn PciFunction>>,
        reply: mpsc::Sender<hotplug::End>,
        in_use: PortInUse,
    ) -> Result<(), UpdateError> {
        let control = Weak::<mpsc::Sender<_>>::clone(&self.wake) as Weak<dyn Wake>;
        let mut refused = None;
        let result = self.change_pci(|pci, editor, work| {
            if let Err(e) = pci.add(port, functions, &control) {
                refused = Some(e);
                return Ok(());
            }
            pci.update(editor, work)
        });
        if let Some((e, functions)) = refused {
            let change = Change {
                port,
                wanted: Wanted::Add(functions),
                reply,
                in_use,
            };
            self.refuse(change, NotMade::Refused(e));
            return result.map(drop);
        }
        // Nothing of an earlier device there is left, or this change could not have begun. The new one has no
        // events yet: its BARs are off.
        self.limits.gone_devices.add(port);
        self.limits.forget_devices();
        self.used &= !(1 << port);
        if let Some(changes) = &mut self.device_changes {
            changes.added(port);
        }
        // First, so that whoever gets the result can ask for the next change.
        drop(in_use);
        self.answer(port, &reply, hotplug::End::Added);
        result.map(drop)
    }

    fn remove_device(
        &mut self,
        port: u8,
        reply: mpsc::Sender<hotplug::End>,
        in_use: PortInUse,
    ) -> Result<(), UpdateError> {
        let mut users = Vec::new();
        let result = self.change_pci(|pci, editor, work| {
            let removed = pci.remove(port, editor, work)?;
            users = pci.old_lists();
            Ok(removed)
        });
        let (reason, result) = match result {
            Ok(Some((Ok(functions), _))) => {
                self.has_removed = true;
                let ready = self.device_changes.as_mut().and_then(|c| c.removed(port));
                let report_at = Instant::now() + self.io_timeout;
                self.removals.push(Removal {
                    device: RemovedDevice::new(functions, report_at, in_use).with_ready(ready),
                    port,
                    users,
                    reply,
                });
                return Ok(());
            }
            Ok(Some((Err(e), _))) => (NotMade::Refused(e), Ok(())),
            Ok(None) => (NotMade::Refused(NotChanged::NoPort), Ok(())),
            Err(e) => (NotMade::VmFailed, Err(e)),
        };
        self.refuse(
            Change {
                port,
                wanted: Wanted::Remove,
                reply,
                in_use,
            },
            reason,
        );
        result
    }

    /// Passes on the devices whose I/O has ended and that nobody uses any more. The end of the I/O and
    /// the drop of a list wake this thread.
    fn finish_removals(&mut self) {
        let io = &self.io;
        let has_io = |port| io.iter().any(|io| io.unfinished.slot.device() == port);
        let is_unused = |removal: &mut Removal| {
            !has_io(removal.port) && removal.users.iter().all(OldList::is_gone)
        };
        let unused: Vec<_> = self.removals.extract_if(.., is_unused).collect();
        for removal in unused {
            debug_assert!(self.editor.pci.as_ref().is_none_or(|pci| {
                !pci.device_failures().has_failed_writes_behind(removal.port)
            }));
            self.clean_up(removal);
        }
    }

    fn clean_up(&mut self, removal: Removal) {
        if let Some(changes) = &mut self.device_changes {
            changes.clean_up(removal.device, removal.reply);
        }
        // Otherwise only the guest removes devices, and nobody but this thread is there to drop them.
    }

    /// Changes the bus, and notes what that needed. Without a bus, this does nothing. Returns when the
    /// limit for slow operations allows the next one, unless that is now.
    fn change_pci<T>(
        &mut self,
        f: impl FnOnce(&mut PciLayout, &mut BusEditor, &mut HostWork) -> Result<T, UpdateError>,
    ) -> Result<Option<(T, Option<Instant>)>, UpdateError> {
        let Some(mut pci) = self.editor.pci.take() else {
            return Ok(None);
        };
        let mut work = HostWork::new(Weak::<mpsc::Sender<_>>::clone(&self.wake));
        let result = f(&mut pci, &mut self.editor, &mut work);
        if let Err(UpdateError::NotDetached { .. }) = &result {
            // Before any event, whose receiver can take long: nobody may think that a reset is possible.
            self.ending.set_control(ControlEnd::BarNotRemoved);
        }
        self.editor.pci = Some(pci);
        self.report_pci();
        let now = Instant::now();
        for unfinished in work.io {
            self.io.push(Io {
                number: self.next_io,
                unfinished,
                since: now,
                reported: false,
            });
            self.next_io += 1;
        }
        let until = self
            .limits
            .slow_operations
            .charge(work.operations.count(), now);
        if let Err(UpdateError::NotDetached { bar, error }) = &result {
            self.limits.send(Event::BarNotRemoved {
                bar: *bar,
                error: error.to_string(),
            });
        }
        result.map(|result| Some((result, until)))
    }

    /// Reports refused BARs, and notes which BARs are hidden now.
    fn report_pci(&mut self) {
        let Some(pci) = &mut self.editor.pci else {
            return;
        };
        let now = Instant::now();
        for (bar, error) in pci.take_failures() {
            let last = self.limits.failed_event.get(&bar);
            if last.is_none_or(|&last| now >= last + EVENT_INTERVAL) {
                self.limits.failed_event.insert(bar, now);
                let error = error.to_string();
                self.limits.send(Event::BarFailed { bar, error });
            }
        }
        let known = std::mem::take(&mut self.hidden);
        let not_assigned = &mut self.limits.not_assigned;
        not_assigned.retain(|&bar| !pci.is_visible(bar));
        let since = |bar| {
            let is_new = !not_assigned.contains(&bar);
            known.get(&bar).copied().unwrap_or(is_new.then_some(now))
        };
        self.hidden = pci.hidden().map(|bar| (bar, since(bar))).collect();
    }

    /// Reports the BARs that the firmware has left without a possible address, except for those
    /// that are known to be hidden. If this BAR was reported for an earlier VM and has one now, a
    /// new problem is another one.
    fn check_bars(&mut self) {
        let Some(pci) = &self.editor.pci else {
            return;
        };
        let mut bars = pci.unusable(self.editor.map());
        let not_assigned = &mut self.limits.not_assigned;
        not_assigned.retain(|id| bars.iter().any(|(bar, _)| bar == id));
        bars.retain(|(id, _)| self.hidden.get(id) != Some(&None));
        self.limits.report_unusable_bars(bars);
        for id in &self.limits.not_assigned {
            if let Some(since) = self.hidden.get_mut(id) {
                *since = None;
            }
        }
    }

    fn next_deadline(&self) -> Option<Instant> {
        let delays = self.waiting.iter().filter_map(|w| w.until);
        let hidden = self.hidden.iter();
        let io = self.io.iter().filter(|io| !io.reported);
        let pci = self.editor.pci.iter();
        let changes = pci
            .clone()
            .flat_map(|pci| pci.device_failures().unreported_changes());
        let failures = pci.flat_map(|pci| pci.device_failures().delayed());
        let removals = self.removals.iter().filter(|r| !self.has_io_behind(r.port));
        let removals = removals.filter_map(|removal| removal.device.report_at);
        delays
            .chain(hidden.filter_map(|(bar, &since)| Some(self.hidden_event_time(bar, since?))))
            .chain(io.map(|io| self.io_event_time(io.unfinished.slot, io.since)))
            .chain(removals)
            .chain(changes.map(|change| self.io_event_time(change.slot, change.since)))
            .chain(failures.filter_map(|key| self.limits.device_event_time(key)))
            .chain(self.ending.next_time())
            .chain(self.detaching.iter().map(|d| d.until))
            .chain(self.clock_check.as_ref().and_then(|(time, _)| *time))
            .min()
    }

    /// When to report a BAR that is hidden since `since`.
    fn hidden_event_time(&self, bar: &BarId, since: Instant) -> Instant {
        let time = since + HIDDEN_BAR_DELAY;
        let last = self.limits.hidden_event.get(bar);
        last.map_or(time, |&last| time.max(last + EVENT_INTERVAL))
    }

    /// Answers the requests that have nothing left to wait for.
    fn answer_requests(&mut self, now: Instant) {
        self.io.retain(|io| !io.unfinished.is_done());
        if let Some(pci) = &self.editor.pci {
            pci.finish_stops(|slot| self.io.iter().any(|io| io.unfinished.slot == slot));
        }
        for waiting in &mut self.waiting {
            if waiting
                .until
                .is_some_and(|until| until <= now || !self.delays_allowed)
            {
                self.limits.count_delay(waiting.since);
                waiting.until = None;
            }
        }
        let io = &self.io;
        let blocks = |io: &Io, w: &Waiting| {
            io.number < w.end && w.slot.is_none_or(|slot| slot.includes(io.unfinished.slot))
        };
        let ready = |w: &mut Waiting| w.until.is_none() && !io.iter().any(|io| blocks(io, w));
        for waiting in self.waiting.extract_if(.., ready) {
            // Nobody waits for the answer if the VM is ending.
            let _ = waiting.reply.send(());
        }
        if self.ending.has_begun() {
            // Without an answer, a request ends with `Outcome::Terminated`.
            self.waiting.clear();
        }
    }

    /// When to report that this I/O, or another change on the host, takes too long.
    fn io_event_time(&self, slot: PciSlot, since: Instant) -> Instant {
        let time = since + self.io_timeout;
        let last = self.limits.io_event.get(&slot);
        last.map_or(time, |&last| time.max(last + EVENT_INTERVAL))
    }

    fn report_io(&mut self, now: Instant) {
        let failures = self.editor.pci.as_ref().map(|pci| pci.device_failures());
        // First, because a vCPU can wait for the end of one of them.
        for change in failures.iter().flat_map(|f| f.unreported_changes()) {
            let slot = change.slot;
            let is_late = now >= self.io_event_time(slot, change.since);
            if is_late && failures.is_some_and(|f| f.set_reported(change)) {
                self.limits.io_event.insert(slot, now);
                self.limits.send(Event::IoNotFinished { slot });
            }
        }
        for i in 0..self.io.len() {
            let io = &self.io[i];
            let slot = io.unfinished.slot;
            if !io.reported && now >= self.io_event_time(slot, io.since) {
                self.io[i].reported = true;
                // The rest of a removed device does not need a second event.
                for removal in &mut self.removals {
                    if removal.port == slot.device() {
                        removal.device.report_at = None;
                    }
                }
                // The operator knows it already. If the change ends just before the wait for it,
                // there can be a second event. That is better than none if the wait goes on for
                // another reason.
                if failures.is_some_and(|f| f.has_reported_change(slot)) {
                    continue;
                }
                self.limits.io_event.insert(slot, now);
                self.limits.send(Event::IoNotFinished { slot });
            }
        }
        // The I/O of these has ended, but somebody still uses an old list with the device.
        for i in 0..self.removals.len() {
            let port = self.removals[i].port;
            let is_waiting = !self.has_io_behind(port);
            let report_at = &mut self.removals[i].device.report_at;
            if is_waiting && report_at.take_if(|time| *time <= now).is_some() {
                let slot = PciSlot::behind_port(port, 0);
                self.limits.io_event.insert(slot, now);
                self.limits.send(Event::IoNotFinished { slot });
            }
        }
    }

    /// Whether somebody waits for I/O of a device behind this port. Its delay is reported with the I/O.
    fn has_io_behind(&self, port: u8) -> bool {
        let mut io = self.io.iter();
        io.any(|io| io.unfinished.slot.device() == port)
    }

    fn report_devices(&mut self) {
        self.limits.report_late_events(self.limits.boot);
        if let Some(pci) = &self.editor.pci {
            let boot = self.limits.boot;
            self.limits
                .report_failures(pci.device_failures(), true, boot);
        }
    }

    fn report_hidden(&mut self, now: Instant) {
        let due: Vec<_> = self
            .hidden
            .iter()
            .filter(|(bar, since)| since.is_some_and(|s| now >= self.hidden_event_time(bar, s)))
            .map(|(&bar, _)| bar)
            .collect();
        for bar in due {
            self.hidden.insert(bar, None);
            self.limits.hidden_event.insert(bar, now);
            self.limits.send(Event::BarHidden(bar));
        }
    }
}

#[cfg(test)]
mod tests {
    mod bus_master;
    mod device_changes;

    use std::io;
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::thread;

    use super::*;
    use crate::address_map::AddressMap;
    use crate::bus::{Bus, Device, DeviceBus};
    use crate::config_space::{Bar, BarKind, ConfigSpace, Decoding, ExpressKind, Identity};
    use crate::pci::{
        FailureReporter, IoCompletion, PciFunction, PciRoot, Saveable, SlowOperations,
        StopCompletion,
    };
    use crate::range_map::AddressRange;

    /// Limit for everything that must finish.
    const TIMEOUT: Duration = Duration::from_secs(20);
    /// How long to watch something that must not finish.
    const WATCH: Duration = Duration::from_millis(200);

    // Places in the window for 32-bit BARs.
    const A: u32 = 0xc000_0000;
    const B: u32 = 0xc100_0000;
    const C: u32 = 0xc200_0000;
    const SIZE: u32 = 0x1000;

    const COMMAND: usize = 0x04;
    const BAR: usize = 0x10;
    const ENABLED: [u8; 1] = [0b010];
    const BUS_MASTER: [u8; 1] = [0b100];

    /// A function with one 32-bit BAR, whose content is another device.
    struct Function<D> {
        space: Mutex<ConfigSpace>,
        device: D,
        /// Slow operations that attaching the BAR needs, or that are made before the host
        /// refuses it. Detaching needs none, and is refused in the same case.
        operations: Mutex<Result<u32, u32>>,
        /// Whether I/O is always in flight when the bus master bit is turned off.
        busy: AtomicBool,
        in_flight: Mutex<Vec<IoCompletion>>,
        failures: OnceLock<FailureReporter>,
    }

    impl<D> Function<D> {
        fn new(device: D) -> Arc<Self> {
            let mut space = ConfigSpace::new(&Identity::default());
            space.add_bar(
                0,
                Bar {
                    kind: BarKind::Memory32,
                    size: SIZE.into(),
                },
            );
            Arc::new(Self {
                space: Mutex::new(space),
                device,
                operations: Mutex::new(Ok(0)),
                busy: AtomicBool::new(false),
                in_flight: Mutex::default(),
                failures: OnceLock::new(),
            })
        }

        fn write(&self, offset: usize, data: &[u8]) -> Option<ConfigChange> {
            self.space.lock().unwrap().write(offset, data)
        }

        /// Writes the address of the BAR.
        fn set_address(&self, address: u32) -> Option<ConfigChange> {
            self.write(BAR, &address.to_le_bytes())
        }

        fn host_result(&self) -> io::Result<()> {
            let result = *self.operations.lock().unwrap();
            result.map_err(|_| io::Error::from_raw_os_error(libc::ENOSPC))?;
            Ok(())
        }

        fn finish_io(&self) {
            let in_flight = std::mem::take(&mut *self.in_flight.lock().unwrap());
            assert!(!in_flight.is_empty());
            in_flight.into_iter().for_each(IoCompletion::complete);
        }
    }

    impl<D: Device> PciFunction for Function<D> {
        fn config_read(&self, offset: usize, data: &mut [u8]) {
            self.space.lock().unwrap().read(offset, data);
        }
        fn config_write(&self, offset: usize, data: &[u8]) -> Option<ConfigChange> {
            self.write(offset, data)
        }
        fn decoding(&self) -> Decoding {
            self.space.lock().unwrap().decoding()
        }
        fn bar_read(&self, _: u8, offset: u64, data: &mut [u8]) -> Option<ConfigChange> {
            self.device.read(offset, data)
        }
        fn bar_write(&self, _: u8, offset: u64, data: &[u8]) -> Option<ConfigChange> {
            self.device.write(offset, data)
        }
        fn attach_bar(
            &self,
            _: u8,
            _: AddressRange,
            operations: &mut SlowOperations,
        ) -> io::Result<()> {
            let (Ok(count) | Err(count)) = *self.operations.lock().unwrap();
            operations.add(count);
            self.host_result()
        }
        fn detach_bar(&self, _: u8, _: AddressRange, _: &mut SlowOperations) -> io::Result<()> {
            self.host_result()
        }
        fn connect(&self, failures: FailureReporter) {
            assert!(self.failures.set(failures).is_ok());
        }
        fn bus_master_disabled(&self, operations: &mut SlowOperations, io: IoCompletion) {
            let (Ok(count) | Err(count)) = *self.operations.lock().unwrap();
            operations.add(count);
            if self.busy.load(Ordering::SeqCst) {
                self.in_flight.lock().unwrap().push(io);
            } else {
                io.complete();
            }
        }

        fn stop(&self, stopped: StopCompletion) {
            stopped.complete();
        }

        fn resume(&self, _: &mut SlowOperations) {}

        fn oldest_io(&self) -> Option<Instant> {
            None
        }

        fn saveable(&self) -> Option<&dyn Saveable> {
            Some(&self.space)
        }
    }

    /// A VM with these functions, in the slots from 1.
    fn control(
        functions: impl IntoIterator<Item = Arc<dyn PciFunction>>,
    ) -> (DeviceBus, ControlHandle, Control) {
        let mut root = PciRoot::new();
        for (slot, function) in (1..).zip(functions) {
            root.add(slot, function).unwrap();
        }
        let (bus, mut editor) = DeviceBus::new(AddressMap::direct_boot(2 << 20, 46).unwrap());
        root.attach(&mut editor).unwrap();
        let (handle, control) = Control::new(editor);
        (bus, handle, control)
    }

    /// Enables the BAR of a function at this address.
    fn enable<D>(function: &Function<D>, address: u32, handle: &ControlHandle) {
        assert_eq!(function.set_address(address), None);
        let change = function.write(COMMAND, &ENABLED).unwrap();
        assert_eq!(handle.request(change), Outcome::Done);
    }

    /// Runs `f` on another thread. The result arrives through the channel, so a
    /// deadlock fails the test instead of blocking it.
    fn spawn<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> mpsc::Receiver<T> {
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || sender.send(f()));
        receiver
    }

    /// The control thread can wait for a device then.
    #[test]
    fn nobody_waits_for_the_pci_state_after_the_end() {
        let (_bus, handle, control) = control([]);
        handle.begin_end(|| {});
        // Nobody handles the request, but the control still exists.
        let state = spawn(move || handle.pci_state());
        assert_eq!(state.recv_timeout(TIMEOUT), Ok(Err(PciNotSaved::Ended)));
        drop(control);
    }

    /// Reads one byte. Ones mean that no device is there.
    fn read(bus: &DeviceBus, address: u32) -> u8 {
        let mut data = [0xff];
        assert_eq!(bus.mmio_read(address.into(), &mut data), None);
        data[0]
    }

    /// A device whose reads do not return until the test allows it.
    struct Slow {
        entered: Mutex<mpsc::Sender<()>>,
        leave: Mutex<mpsc::Receiver<()>>,
    }

    impl Device for Slow {
        fn read(&self, _: u64, data: &mut [u8]) -> Option<ConfigChange> {
            self.entered.lock().unwrap().send(()).unwrap();
            self.leave.lock().unwrap().recv().unwrap();
            data.fill(1);
            None
        }
        fn write(&self, _: u64, _: &[u8]) -> Option<ConfigChange> {
            None
        }
    }

    /// Always reads as the same value.
    struct Constant(u8);

    impl Device for Constant {
        fn read(&self, _: u64, data: &mut [u8]) -> Option<ConfigChange> {
            data.fill(self.0);
            None
        }
        fn write(&self, _: u64, _: &[u8]) -> Option<ConfigChange> {
            None
        }
    }

    #[test]
    fn a_change_ends_only_after_the_old_table_is_unused() {
        let (entered_sender, entered) = mpsc::channel();
        let (leave, leave_receiver) = mpsc::channel();
        let slow = Function::new(Slow {
            entered: Mutex::new(entered_sender),
            leave: Mutex::new(leave_receiver),
        });
        let other = Function::new(Constant(2));
        let (bus, handle, control) = control([Arc::clone(&slow) as _, Arc::clone(&other) as _]);
        spawn(move || control.run());
        enable(&slow, A, &handle);
        enable(&other, B, &handle);

        let reader = bus.clone();
        let read_result = spawn(move || read(&reader, A));
        entered.recv_timeout(TIMEOUT).unwrap();

        // The access to A still uses the old table, so moving any device must wait. New
        // accesses are not blocked: the device leaves its old place.
        let change = other.set_address(C).unwrap();
        let moved = spawn(move || handle.request(change));
        let reader = bus.clone();
        let has_left = spawn(move || {
            while read(&reader, B) != 0xff {
                thread::sleep(Duration::from_millis(1));
            }
        });
        has_left.recv_timeout(TIMEOUT).unwrap();
        assert_eq!(
            moved.recv_timeout(WATCH),
            Err(mpsc::RecvTimeoutError::Timeout)
        );
        // It does not appear at the new one before the old place is unused.
        let reader = bus.clone();
        let values = spawn(move || (read(&reader, B), read(&reader, C)));
        assert_eq!(values.recv_timeout(TIMEOUT), Ok((0xff, 0xff)));

        leave.send(()).unwrap();
        assert_eq!(read_result.recv_timeout(TIMEOUT), Ok(1));
        assert_eq!(moved.recv_timeout(TIMEOUT), Ok(Outcome::Done));
        assert_eq!((read(&bus, B), read(&bus, C)), (0xff, 2));
    }

    /// A device never returns from an access while a BAR moves. The control thread gives up,
    /// and nothing appears where the access could be confused with it.
    #[test]
    fn a_device_that_blocks_a_change_does_not_keep_the_vm() {
        // On another thread, because the accesses block if the device is still there.
        let test = spawn(blocks_a_change);
        test.recv_timeout(TIMEOUT * 2).expect("the test ends");
    }

    fn blocks_a_change() {
        let (entered_sender, entered) = mpsc::channel();
        let (leave, leave_receiver) = mpsc::channel();
        let slow = Function::new(Slow {
            entered: Mutex::new(entered_sender),
            leave: Mutex::new(leave_receiver),
        });
        let other = Function::new(Constant(2));
        let (bus, handle, control) = control([Arc::clone(&slow) as _, Arc::clone(&other) as _]);
        control.ending.set_timeout_for_test(REPEAT * 5 / 2);
        let ended = spawn(move || control.run());
        enable(&slow, A, &handle);
        enable(&other, B, &handle);
        let reader = bus.clone();
        let read_result = spawn(move || read(&reader, A));
        entered.recv_timeout(TIMEOUT).unwrap();

        // The other device takes the place of the slow one, which moves away.
        slow.set_address(C).unwrap();
        let change = other.set_address(A).unwrap();
        let moved = send(&handle, change);
        wait_until(|| read(&bus, B) == 0xff);
        let repeats = Arc::new(AtomicU64::new(0));
        let for_repeat = Arc::clone(&repeats);
        let begin = Instant::now();
        handle.begin_end(move || {
            for_repeat.fetch_add(1, Ordering::SeqCst);
        });
        // The vCPU that asked for the change can end earlier.
        assert_eq!(moved.recv_timeout(TIMEOUT), Ok(Outcome::Terminated));
        assert_eq!(ended.recv_timeout(TIMEOUT), Ok(ControlEnd::NotEnded));
        assert!(begin.elapsed() >= REPEAT * 5 / 2);
        assert!(repeats.load(Ordering::SeqCst) > 0);
        assert_eq!([A, B, C].map(|address| read(&bus, address)), [0xff; 3]);
        let late = send(&handle, ConfigChange::UpdatePci(None));
        assert_eq!(late.recv_timeout(TIMEOUT), Ok(Outcome::Terminated));

        // The access still uses the device that it began with.
        let references = Arc::strong_count(&slow);
        leave.send(()).unwrap();
        assert_eq!(read_result.recv_timeout(TIMEOUT), Ok(1));
        wait_until(|| Arc::strong_count(&slow) == references - 1);
    }

    /// The device can return just after the control thread has given up. The vCPUs then end, and
    /// the VM must not be reset if its power is off. The request can also come after that.
    #[test]
    fn a_request_of_the_guest_is_not_lost_when_the_control_thread_gives_up() {
        let (reset, off) = (ControlEnd::ResetRequested, ControlEnd::PoweredOff);
        for (change, end, is_late) in [
            (ConfigChange::Reset, reset, false),
            (ConfigChange::PowerOff, off, false),
            (ConfigChange::Reset, reset, true),
            (ConfigChange::PowerOff, off, true),
        ] {
            let (entered_sender, entered) = mpsc::channel();
            let (_leave, leave_receiver) = mpsc::channel();
            let slow = Function::new(Slow {
                entered: Mutex::new(entered_sender),
                leave: Mutex::new(leave_receiver),
            });
            let (bus, handle, control) = control([Arc::clone(&slow) as _]);
            control.ending.set_timeout_for_test(WATCH);
            let ended = spawn(move || control.run());
            enable(&slow, A, &handle);
            spawn(move || read(&bus, A));
            entered.recv_timeout(TIMEOUT).unwrap();
            let moved = send(&handle, slow.set_address(B).unwrap());
            assert!(is_waiting(&moved));
            let ending = Arc::clone(&handle.ending);
            if is_late {
                ending.begin();
                assert_eq!(ended.recv_timeout(TIMEOUT), Ok(ControlEnd::NotEnded));
                assert_eq!(handle.request(change), Outcome::Terminated);
            } else {
                assert_eq!(handle.request(change), Outcome::Terminated);
                assert_eq!(ended.recv_timeout(TIMEOUT), Ok(end));
            }
            assert_eq!(ending.control(), Some(end));
            // Only the first request counts.
            handle.request(ConfigChange::Reset);
            assert_eq!(ending.control(), Some(end));
            assert_eq!(moved.recv_timeout(TIMEOUT), Ok(Outcome::Terminated));
        }
    }

    /// Without a limit, the VM would never end, although nobody protects its variables any more.
    #[test]
    fn a_fault_of_the_uefi_variables_also_ends_a_control_thread_that_waits_for_a_device() {
        let (entered_sender, entered) = mpsc::channel();
        let (_leave, leave_receiver) = mpsc::channel();
        let slow = Function::new(Slow {
            entered: Mutex::new(entered_sender),
            leave: Mutex::new(leave_receiver),
        });
        let (bus, handle, control) = control([Arc::clone(&slow) as _]);
        control.ending.set_timeout_for_test(WATCH);
        let ended = spawn(move || control.run());
        enable(&slow, A, &handle);
        spawn(move || read(&bus, A));
        entered.recv_timeout(TIMEOUT).unwrap();
        let moved = send(&handle, slow.set_address(B).unwrap());
        assert!(is_waiting(&moved));
        handle.variables_have_failed(VariablesFault::Defect);
        // It could not read the request. The machine knows the fault itself.
        assert_eq!(ended.recv_timeout(TIMEOUT), Ok(ControlEnd::NotEnded));
        assert_eq!(moved.recv_timeout(TIMEOUT), Ok(Outcome::Terminated));
    }

    #[test]
    fn many_threads_can_move_bars_at_the_same_time() {
        const THREADS: u32 = 4;
        const MOVES: u32 = 500;
        let functions: Vec<_> = (0..THREADS)
            .map(|i| Function::new(Constant(i as u8 + 1)))
            .collect();
        let (bus, handle, control) = control(functions.iter().map(|f| Arc::clone(f) as _));
        let ended = spawn(move || control.run());
        for (function, i) in functions.iter().zip(0..) {
            enable(function, A + i * SIZE, &handle);
        }

        let finished: Vec<_> = functions
            .into_iter()
            .zip(0..)
            .map(|(function, i)| {
                let (bus, handle) = (bus.clone(), handle.clone());
                let places = [A + i * SIZE, B + i * SIZE];
                spawn(move || {
                    for n in 0..MOVES as usize {
                        let (here, there) = (places[n % 2], places[(n + 1) % 2]);
                        let change = function.set_address(there).unwrap();
                        assert_eq!(handle.request(change), Outcome::Done);
                        assert_eq!(read(&bus, here), 0xff);
                        assert_eq!(read(&bus, there), i as u8 + 1);
                        // Use the devices of the other threads too.
                        for other in 0..THREADS {
                            read(&bus, A + other * SIZE);
                        }
                    }
                })
            })
            .collect();
        for thread in finished {
            thread.recv_timeout(TIMEOUT).expect("no deadlock or panic");
        }
        assert_eq!(handle.delay_statistics(), DelayStatistics::default());
        drop(handle);
        assert_eq!(ended.recv_timeout(TIMEOUT), Ok(ControlEnd::Unused));
    }

    /// Without that, a device that fails twice in a minute would stay broken and nobody would
    /// know.
    #[test]
    fn a_failure_within_a_minute_is_reported_later_if_the_device_is_still_broken() {
        let functions = [1, 2].map(|n| Function::new(Constant(n)));
        let (_bus, handle, mut control) = control(functions.each_ref().map(|f| Arc::clone(f) as _));
        let (sender, events) = mpsc::channel();
        control.on_event(move |event| {
            let Event::DeviceFailed { slot, error } = event else {
                panic!("{event:?}");
            };
            sender.send((slot, error, Instant::now())).unwrap();
        });
        // As if both devices had failed almost a minute ago.
        let next = Instant::now() + Duration::from_secs(1);
        for slot in [1, 2] {
            let last = next.checked_sub(EVENT_INTERVAL).unwrap();
            control
                .limits
                .device_event
                .insert((slot.into(), FailureKind::Device), last);
        }
        spawn(move || control.run());
        let [first, second] = functions.each_ref().map(|f| f.failures.get().unwrap());
        first.report("one".into());
        second.report("two".into());
        // The control thread sees both failures before the device recovers.
        let update = || handle.request(ConfigChange::UpdatePci(None));
        assert_eq!(update(), Outcome::Done);
        assert_eq!(update(), Outcome::Done);
        let in_time = Instant::now() < next;
        first.recovered();
        second.report("three".into());
        let (slot, error, time) = events.recv_timeout(TIMEOUT).unwrap();
        assert!(time >= next);
        if in_time {
            assert_eq!((slot, &*error), (2.into(), "three"));
            assert_eq!(update(), Outcome::Done);
            assert_eq!(events.try_recv(), Err(mpsc::TryRecvError::Empty));
        }
    }

    /// After the end of the VM no other event follows, so nobody would ever know.
    #[test]
    fn failures_at_the_end_are_reported() {
        let functions = [1, 2, 3].map(|n| Function::new(Constant(n)));
        let (_bus, handle, mut control) = control(functions.each_ref().map(|f| Arc::clone(f) as _));
        let (sender, events) = mpsc::channel();
        control.on_event(move |event| sender.send(event).unwrap());
        let [first, second, third] = functions.each_ref().map(|f| f.failures.get().unwrap());
        // The limit does not allow these yet. One device recovers in the meantime.
        for (slot, failures) in [(2.into(), second), (3.into(), third)] {
            let key = (slot, FailureKind::Device);
            control.limits.device_event.insert(key, Instant::now());
            failures.report(slot.to_string());
        }
        control.report_devices();
        third.recovered();
        // The control thread sees the end of the VM before the last failure.
        while control.requests.try_recv().is_ok() {}
        let (reply, _answer) = mpsc::channel();
        let power_off = Request::Change(ConfigChange::PowerOff, reply);
        handle.requests.send(power_off).unwrap();
        first.report("1".into());
        assert_eq!(control.run(), ControlEnd::PoweredOff);
        let events: Vec<_> = events.try_iter().collect();
        let failed = |slot: PciSlot| Event::DeviceFailed {
            slot,
            error: slot.to_string(),
        };
        assert_eq!(events, [failed(1.into()), failed(2.into())]);
    }

    /// Something can go wrong with a removed device before this thread can be woken.
    #[test]
    fn an_earlier_event_does_not_wait_for_a_request() {
        let (_bus, handle, mut control) = control([]);
        let (sender, events) = mpsc::channel();
        control.on_event(move |event| sender.send(event).unwrap());
        let event = Event::DiskError {
            slot: PciSlot::behind_port(6, 0),
            error: "from the last VM".into(),
        };
        control.limits.late_events().add(event.clone());
        let end = spawn(move || control.run());
        assert_eq!(events.recv_timeout(TIMEOUT), Ok(event));
        drop(handle);
        assert_eq!(end.recv_timeout(TIMEOUT), Ok(ControlEnd::Unused));
    }

    /// The control thread handles the reset before it knows about the failure.
    #[test]
    fn a_failure_before_a_reset_is_reported_before_the_reset() {
        let function = Function::new(Constant(1));
        let (_bus, handle, mut control) = control([Arc::clone(&function) as _]);
        let (sender, events) = mpsc::channel();
        control.on_event(move |event| sender.send(event).unwrap());
        let (reply, _answer) = mpsc::channel();
        let reset = Request::Change(ConfigChange::Reset, reply);
        handle.requests.send(reset).unwrap();
        function.failures.get().unwrap().report("broken".into());
        let (end, mut limits, _) = control.run_and_keep_limits();
        assert_eq!(end, ControlEnd::ResetRequested);
        limits.reset(ResetReason::Guest, 1);
        let failed = Event::DeviceFailed {
            slot: 1.into(),
            error: "broken".into(),
        };
        let events: Vec<_> = events.try_iter().collect();
        assert_eq!(events, [failed, Event::Reset(ResetReason::Guest)]);
    }

    #[test]
    fn the_limit_allows_a_burst_and_then_a_steady_rate() {
        let start = Instant::now();
        let ms = Duration::from_millis;
        let mut limit = Limit { paid: start };
        assert_eq!(limit.charge(999, start), None);
        assert_eq!(limit.charge(1, start), None);
        assert_eq!(limit.charge(1, start), Some(start + ms(10)));
        // Work of other vCPUs adds up, but changes without cost never wait.
        assert_eq!(limit.charge(5, start), Some(start + ms(60)));
        assert_eq!(limit.charge(0, start), None);
        assert_eq!(limit.charge(1, start + ms(60)), Some(start + ms(70)));
        assert_eq!(limit.charge(1, start + ms(100)), None);
        // Time without work does not add up to more than one burst.
        let later = start + Duration::from_secs(1000);
        assert_eq!(limit.charge(1000, later), None);
        assert_eq!(limit.charge(2, later), Some(later + ms(20)));
        // The largest number does not overflow.
        assert!(limit.charge(u32::MAX, later).is_some());
    }

    fn wait_until(condition: impl Fn() -> bool) {
        let start = Instant::now();
        while !condition() {
            assert!(start.elapsed() < TIMEOUT);
            thread::yield_now();
        }
    }

    #[test]
    fn a_busy_guest_waits_but_its_changes_are_made() {
        let function = Function::new(Constant(7));
        let (bus, handle, control) = control([Arc::clone(&function) as _]);
        spawn(move || control.run());
        *function.operations.lock().unwrap() = Ok(1005);
        let start = Instant::now();
        enable(&function, A, &handle);
        assert!(start.elapsed() >= Duration::from_millis(40));
        let statistics = handle.delay_statistics();
        assert_eq!(statistics.count, 1);
        assert!(statistics.total >= Duration::from_millis(40));

        // This would take more than two hours. The change is already visible, and other
        // changes are made in the meantime.
        *function.operations.lock().unwrap() = Ok(1_000_000);
        let change = function.set_address(B).unwrap();
        let waiting = {
            let handle = handle.clone();
            spawn(move || handle.request(change))
        };
        wait_until(|| read(&bus, B) == 7);
        assert_eq!(
            waiting.recv_timeout(WATCH),
            Err(mpsc::RecvTimeoutError::Timeout)
        );
        *function.operations.lock().unwrap() = Ok(0);
        let change = function.write(COMMAND, &[0]).unwrap();
        let other = handle.clone();
        let disabled = spawn(move || other.request(change));
        assert_eq!(disabled.recv_timeout(TIMEOUT), Ok(Outcome::Done));
        assert_eq!(read(&bus, B), 0xff);

        handle.allow_delays(false);
        assert_eq!(waiting.recv_timeout(TIMEOUT), Ok(Outcome::Done));
        assert_eq!(handle.delay_statistics().count, 2);

        // Requests that arrive later are not delayed either.
        *function.operations.lock().unwrap() = Ok(1);
        let change = function.write(COMMAND, &ENABLED).unwrap();
        let other = handle.clone();
        let not_delayed = spawn(move || other.request(change));
        assert_eq!(not_delayed.recv_timeout(TIMEOUT), Ok(Outcome::Done));
        *function.operations.lock().unwrap() = Ok(0);
        assert_eq!(
            handle.request(function.write(COMMAND, &[0]).unwrap()),
            Outcome::Done
        );

        // The operations are still not paid for.
        handle.allow_delays(true);
        *function.operations.lock().unwrap() = Ok(1);
        let change = function.write(COMMAND, &ENABLED).unwrap();
        let other = handle.clone();
        let waiting = spawn(move || other.request(change));
        wait_until(|| read(&bus, B) == 7);
        assert_eq!(
            waiting.recv_timeout(WATCH),
            Err(mpsc::RecvTimeoutError::Timeout)
        );
        handle.allow_delays(false);
        assert_eq!(waiting.recv_timeout(TIMEOUT), Ok(Outcome::Done));
    }

    fn is_waiting(request: &mpsc::Receiver<Outcome>) -> bool {
        request.recv_timeout(WATCH) == Err(RecvTimeoutError::Timeout)
    }

    /// Sends a request on another thread.
    fn send(handle: &ControlHandle, change: ConfigChange) -> mpsc::Receiver<Outcome> {
        let handle = handle.clone();
        spawn(move || handle.request(change))
    }

    /// The guest can cause many resets.
    #[test]
    fn a_reset_that_waits_for_memory_is_reported_once_a_minute() {
        let (sender, events) = mpsc::channel();
        let mut limits = Limits::new(Box::new(move |_, event| sender.send(event).unwrap()));
        limits.report_wait_for_memory();
        limits.report_wait_for_memory();
        assert_eq!(
            events.try_iter().collect::<Vec<_>>(),
            [Event::ResetWaitsForMemory]
        );
        limits.memory_event = Instant::now().checked_sub(EVENT_INTERVAL);
        limits.report_wait_for_memory();
        assert_eq!(events.try_iter().count(), 1);
    }

    /// The host can refuse a BAR after many operations, and the device then reverts them.
    #[test]
    fn a_refused_bar_counts_for_the_limit() {
        let function = Function::new(Constant(7));
        let (bus, handle, control) = control([Arc::clone(&function) as _]);
        spawn(move || control.run());
        *function.operations.lock().unwrap() = Err(1_000_000);
        assert_eq!(function.set_address(A), None);
        let change = function.write(COMMAND, &ENABLED).unwrap();
        let waiting = send(&handle, change);
        assert!(is_waiting(&waiting));
        assert_eq!(read(&bus, A), 0xff);
        handle.allow_delays(false);
        assert_eq!(waiting.recv_timeout(TIMEOUT), Ok(Outcome::Done));
        assert_eq!(handle.delay_statistics().count, 1);
    }

    #[test]
    fn work_for_the_bus_master_bit_counts_for_the_limit() {
        let function = Function::new(Constant(7));
        let (_bus, handle, control) = control([Arc::clone(&function) as _]);
        spawn(move || control.run());
        *function.operations.lock().unwrap() = Ok(1_000_000);
        let change = function.write(COMMAND, &BUS_MASTER).unwrap();
        assert_eq!(handle.request(change), Outcome::Done);
        let change = function.write(COMMAND, &[0]).unwrap();
        let waiting = send(&handle, change);
        assert!(is_waiting(&waiting));
        handle.allow_delays(false);
        assert_eq!(waiting.recv_timeout(TIMEOUT), Ok(Outcome::Done));
    }

    /// Two devices in the slots 1 and 2, of which the first is a bus master with I/O in
    /// flight. The third value turns that off, and the last is the end of the thread.
    fn busy_bus_master() -> (
        [Arc<Function<Constant>>; 2],
        ControlHandle,
        ConfigChange,
        mpsc::Receiver<ControlEnd>,
    ) {
        let functions = [1, 2].map(|n| Function::new(Constant(n)));
        let (_bus, handle, control) = control(functions.each_ref().map(|f| Arc::clone(f) as _));
        let ended = spawn(move || control.run());
        let one = &functions[0];
        one.busy.store(true, Ordering::SeqCst);
        let change = one.write(COMMAND, &BUS_MASTER).unwrap().asked_by(1.into());
        assert_eq!(handle.request(change), Outcome::Done);
        let change = one.write(COMMAND, &[0]).unwrap().asked_by(1.into());
        (functions, handle, change, ended)
    }

    #[test]
    fn a_bus_master_is_off_only_after_its_io() {
        let ([one, two], handle, off, _) = busy_bus_master();
        let waiting = send(&handle, off);
        wait_until(|| !one.in_flight.lock().unwrap().is_empty());
        // Other devices can change in the meantime, and only this one is waited for.
        assert_eq!(two.set_address(A), None);
        let change = two.write(COMMAND, &ENABLED).unwrap().asked_by(2.into());
        let other = send(&handle, change);
        assert_eq!(other.recv_timeout(TIMEOUT), Ok(Outcome::Done));
        // A pause does not end the wait, because the I/O can still write to RAM.
        handle.allow_delays(false);
        assert!(is_waiting(&waiting));
        one.finish_io();
        assert_eq!(waiting.recv_timeout(TIMEOUT), Ok(Outcome::Done));
        assert_eq!(handle.delay_statistics().count, 0, "that is for the limit");

        // The wait is over for good.
        one.busy.store(false, Ordering::SeqCst);
        for command in [BUS_MASTER, [0]] {
            let change = one.write(COMMAND, &command).unwrap().asked_by(1.into());
            let request = send(&handle, change);
            assert_eq!(request.recv_timeout(TIMEOUT), Ok(Outcome::Done));
        }
    }

    /// The request of another vCPU arrives between the write to the register and the
    /// request that belongs to it.
    #[test]
    fn the_right_request_waits_for_io_whoever_began_the_wait() {
        let ([one, two], handle, off, _) = busy_bus_master();
        let change = two.write(COMMAND, &BUS_MASTER).unwrap().asked_by(2.into());
        let other = send(&handle, change);
        assert_eq!(other.recv_timeout(TIMEOUT), Ok(Outcome::Done));
        assert_eq!(
            one.in_flight.lock().unwrap().len(),
            1,
            "it was told already"
        );
        let waiting = send(&handle, off);
        assert!(is_waiting(&waiting));
        // Without a slot, a request waits for everything.
        let unknown = send(&handle, ConfigChange::UpdatePci(None));
        assert!(is_waiting(&unknown));
        one.finish_io();
        for request in [waiting, unknown] {
            assert_eq!(request.recv_timeout(TIMEOUT), Ok(Outcome::Done));
        }
    }

    #[test]
    fn io_that_never_ends_does_not_keep_the_vm() {
        let ([one, _two], handle, off, ended) = busy_bus_master();
        let waiting = send(&handle, off);
        assert!(is_waiting(&waiting));
        handle.begin_end(|| {});
        assert_eq!(waiting.recv_timeout(TIMEOUT), Ok(Outcome::Terminated));
        // Later requests do not wait either.
        let late = send(&handle, off);
        assert_eq!(late.recv_timeout(TIMEOUT), Ok(Outcome::Terminated));
        drop(handle);
        assert_eq!(ended.recv_timeout(TIMEOUT), Ok(ControlEnd::Unused));
        // Nobody listens any more.
        one.finish_io();
    }

    #[test]
    fn io_that_takes_too_long_is_reported() {
        let function = Function::new(Constant(1));
        let (_bus, handle, mut control) = control([Arc::clone(&function) as _]);
        let (sender, events) = mpsc::channel();
        control.on_event(move |event| sender.send(event).unwrap());
        function.busy.store(true, Ordering::SeqCst);
        let stop = |control: &mut Control| {
            function.write(COMMAND, &BUS_MASTER);
            control.update_pci().unwrap();
            function.write(COMMAND, &[0]);
            control.update_pci().unwrap();
            control.io.last().unwrap().since
        };
        let start = stop(&mut control);
        let event = Event::IoNotFinished { slot: 1.into() };
        let ms = Duration::from_millis(1);
        assert_eq!(control.next_deadline(), Some(start + IO_TIMEOUT));
        control.report_io(start + IO_TIMEOUT - ms);
        assert!(events.try_recv().is_err());
        control.report_io(start + IO_TIMEOUT);
        assert_eq!(events.try_recv().as_ref(), Ok(&event));
        // Once is enough, and the wait goes on.
        assert_eq!(control.next_deadline(), None);
        control.answer_requests(start + IO_TIMEOUT * 100);
        assert_eq!(control.io.len(), 1);

        // The next event of this device comes later.
        function.finish_io();
        control.answer_requests(Instant::now());
        assert!(control.io.is_empty());
        stop(&mut control);
        let next = start + IO_TIMEOUT + EVENT_INTERVAL;
        assert_eq!(control.next_deadline(), Some(next));
        control.report_io(next - ms);
        assert!(events.try_recv().is_err());
        control.report_io(next);
        assert_eq!(events.try_recv(), Ok(event));
        drop(handle);
    }

    /// Whoever cleans the device up later also watches the time, but one event is enough.
    #[test]
    fn io_of_a_removed_device_that_takes_too_long_is_reported_once() {
        struct NoPorts;
        impl hotplug::Ports for NoPorts {
            fn change_ended(&self, _: u8, _: Option<hotplug::Gone>) {}
            fn discard_ended(&self, _: u8, _: Option<u64>) {}
            fn has_lost_writes(&self, _: PciSlot) {}
            fn report(&self, _: Event) {}
        }
        let (_bus, _handle, mut control) = control([]);
        let (sender, events) = mpsc::channel();
        control.on_event(move |event| sender.send(event).unwrap());
        let since = Instant::now();
        let slots = [1, 2].map(|port| PciSlot::behind_port(port, 0));
        for (slot, since) in slots.into_iter().zip([since, since + IO_TIMEOUT]) {
            let ports = std::sync::Weak::<NoPorts>::new();
            let in_use = hotplug::PortInUse::new(slot.device(), ports);
            control.removals.push(Removal {
                device: RemovedDevice::new(vec![], since + IO_TIMEOUT, in_use),
                port: slot.device(),
                users: vec![],
                reply: mpsc::channel().0,
            });
            control.io.push(Io {
                number: 0,
                unfinished: UnfinishedIo::begin(slot).1,
                since,
                reported: false,
            });
        }
        control.report_io(since + IO_TIMEOUT);
        let slot = slots[0];
        assert_eq!(events.try_recv(), Ok(Event::IoNotFinished { slot }));
        assert!(events.try_recv().is_err());
        let times: Vec<_> = control
            .removals
            .iter()
            .map(|r| r.device.report_at)
            .collect();
        assert_eq!(times, [None, Some(since + IO_TIMEOUT * 2)]);

        // The I/O of the second one ends, but not the use of an old list.
        let end = since + IO_TIMEOUT * 2;
        assert_eq!(control.next_deadline(), Some(end));
        control.io.clear();
        assert_eq!(control.next_deadline(), Some(end));
        control.report_io(end - Duration::from_millis(1));
        assert!(events.try_recv().is_err());
        for _ in 0..2 {
            control.report_io(end);
        }
        let slot = slots[1];
        assert_eq!(
            events.try_iter().collect::<Vec<_>>(),
            [Event::IoNotFinished { slot }]
        );
        assert_eq!(control.next_deadline(), None);

        // As long as there is I/O, its own time counts, which the limit for the events can delay.
        let port = slot.device();
        control.removals[1].device.report_at = Some(end);
        control.io.push(Io {
            number: 0,
            unfinished: UnfinishedIo::begin(slot).1,
            since,
            reported: false,
        });
        assert_eq!(control.next_deadline(), Some(end + EVENT_INTERVAL));
        control.report_io(end);
        assert!(events.try_recv().is_err());
        assert!(control.has_io_behind(port) && !control.has_io_behind(port + 1));
    }

    /// The control thread can learn about the last error of a device after the next one has come.
    #[test]
    fn the_last_error_of_a_removed_disk_does_not_delay_those_of_the_next_one() {
        struct Nobody;
        impl Wake for Nobody {
            fn wake(&self) {}
        }
        let (_bus, _handle, mut control) = control([]);
        let (sender, events) = mpsc::channel();
        control.on_event(move |event| sender.send(event).unwrap());
        let slot = PciSlot::behind_port(1, 0);
        let failures = ReportedFailures::default();
        let reporter = || failures.reporter(slot, std::sync::Weak::<Nobody>::new());
        let old = reporter();
        failures.remove_device(slot);
        let new = reporter();
        control.limits.gone_devices.add(1);
        control.limits.forget_devices();
        for (disk, error, is_told) in [(&old, "1", true), (&new, "2", true), (&new, "3", false)] {
            disk.report_disk_error(error.into());
            control.limits.report_failures(&failures, true, 0);
            let error = error.to_string();
            let expected = is_told.then_some(Event::DiskError { slot, error });
            assert_eq!(events.try_recv().ok(), expected);
        }
    }

    /// A VM gets its devices together with the limits of the last one. Only the events of a device that has
    /// gone are forgotten, not those of its port and of the others.
    #[test]
    fn the_next_vm_forgets_the_events_of_devices_that_have_gone() {
        let mut limits = Limits::new(Box::new(|_, _| {}));
        let slots = [
            1.into(),
            PciSlot::behind_port(1, 0),
            PciSlot::behind_port(2, 0),
        ];
        for slot in slots {
            let bar = BarId { slot, bar: 0 };
            let now = Instant::now();
            limits
                .device_event
                .insert((slot, FailureKind::DiskError), now);
            limits.io_event.insert(slot, now);
            limits.failed_event.insert(bar, now);
            limits.hidden_event.insert(bar, now);
            limits.not_assigned.insert(bar);
        }
        limits.gone_devices().add(1);
        let map = AddressMap::direct_boot(2 << 20, 46).unwrap();
        let (_bus, editor) = DeviceBus::new(map);
        let (_, control) = Control::with_limits(editor, limits);
        let limits = control.into_limits();
        let kept = [slots[0], slots[2]];
        assert!(limits.device_event.keys().map(|(slot, _)| *slot).eq(kept));
        assert!(limits.io_event.keys().copied().eq(kept));
        assert!(limits.failed_event.keys().map(|bar| bar.slot).eq(kept));
        assert!(limits.hidden_event.keys().map(|bar| bar.slot).eq(kept));
        assert!(limits.not_assigned.iter().map(|bar| bar.slot).eq(kept));
    }

    /// As with I/O, but no vCPU waits, and the device tells when it begins and ends.
    #[test]
    fn a_change_on_the_host_that_takes_too_long_is_reported() {
        let function = Function::new(Constant(1));
        let (_bus, handle, mut control) = control([Arc::clone(&function) as _]);
        let (sender, events) = mpsc::channel();
        control.on_event(move |event| sender.send(event).unwrap());
        let reporter = function.failures.get().unwrap();
        let event = Event::IoNotFinished { slot: 1.into() };
        let ms = Duration::from_millis(1);

        // One that ends in time is no event.
        drop(reporter.begin_change());
        assert_eq!(control.next_deadline(), None);

        let change = reporter.begin_change();
        // The control thread has to know when to look.
        assert!(matches!(control.requests.try_recv(), Ok(Request::Wake)));
        let since = control.next_deadline().unwrap() - IO_TIMEOUT;
        assert!(since <= Instant::now());
        control.report_io(since + IO_TIMEOUT - ms);
        assert!(events.try_recv().is_err());
        control.report_io(since + IO_TIMEOUT);
        assert_eq!(events.try_recv().as_ref(), Ok(&event));
        // Once is enough.
        assert_eq!(control.next_deadline(), None);
        control.report_io(since + IO_TIMEOUT * 100);
        assert!(events.try_recv().is_err());

        // The next event of this device comes later.
        drop(change);
        let _change = reporter.begin_change();
        let next = since + IO_TIMEOUT + EVENT_INTERVAL;
        assert_eq!(control.next_deadline(), Some(next));
        control.report_io(next - ms);
        assert!(events.try_recv().is_err());
        control.report_io(next);
        assert_eq!(events.try_recv(), Ok(event));
        drop(handle);
    }

    /// A vCPU waits for the change of a tap, because the guest resets the device during a command.
    /// Both take too long for the same reason.
    #[test]
    fn a_change_that_a_reset_waits_for_is_reported_once() {
        let ms = Duration::from_millis(1);
        for late in [false, true] {
            let function = Function::new(Constant(1));
            let (_bus, handle, mut control) = control([Arc::clone(&function) as _]);
            let (sender, events) = mpsc::channel();
            control.on_event(move |event| sender.send(event).unwrap());
            let event = Event::IoNotFinished { slot: 1.into() };
            let change = function.failures.get().unwrap().begin_change();
            let since = control.next_deadline().unwrap() - IO_TIMEOUT;
            if !late {
                control.report_io(since + IO_TIMEOUT);
                assert_eq!(events.try_recv().as_ref(), Ok(&event));
            }
            let reset = Instant::now();
            let wait = |control: &mut Control, slot| {
                let mut work = HostWork::without_control();
                let io = work.wait_for_io(slot);
                control.io.push(Io {
                    number: 0,
                    unfinished: work.io.remove(0),
                    since: reset,
                    reported: false,
                });
                io
            };
            let io = wait(&mut control, 1.into());
            // If `late`, the control thread sees both at the same time.
            let end = reset + IO_TIMEOUT + EVENT_INTERVAL;
            control.report_io(end);
            assert_eq!(events.try_iter().count(), usize::from(late));
            control.report_io(end + EVENT_INTERVAL);
            assert!(events.try_recv().is_err());
            assert_eq!(control.next_deadline(), None);
            // The other devices have nothing to do with it.
            let other = wait(&mut control, 2.into());
            control.report_io(end + EVENT_INTERVAL);
            assert_eq!(
                events.try_recv(),
                Ok(Event::IoNotFinished { slot: 2.into() })
            );
            other.complete();

            // After the reset, the next change is another one.
            drop(change);
            io.complete();
            control.answer_requests(end);
            assert!(control.io.is_empty());
            let change = function.failures.get().unwrap().begin_change();
            let io = wait(&mut control, 1.into());
            let next = control.next_deadline().unwrap();
            control.report_io(next - ms);
            assert!(events.try_recv().is_err());
            control.report_io(next);
            assert_eq!(events.try_recv().as_ref(), Ok(&event));
            control.report_io(next + IO_TIMEOUT + EVENT_INTERVAL);
            assert!(events.try_recv().is_err());

            // The same is true for a wait for something else.
            drop(change);
            io.complete();
            control.answer_requests(end);
            assert!(control.io.is_empty());
            let _io = wait(&mut control, 1.into());
            let next = control.next_deadline().unwrap();
            control.report_io(next - ms);
            assert!(events.try_recv().is_err());
            control.report_io(next);
            assert_eq!(events.try_recv(), Ok(event));
            drop(handle);
        }
    }

    /// The guest may have written the registers before the control thread exists, for
    /// example after a restore.
    #[test]
    fn a_bar_that_is_hidden_at_the_start_is_reported() {
        let function = Function::new(Constant(1));
        function.set_address(0x1000);
        function.write(COMMAND, &ENABLED);
        let (_bus, _handle, mut control) = control([function as _]);
        let (sender, events) = mpsc::channel();
        control.on_event(move |event| sender.send(event).unwrap());
        spawn(move || control.run());
        let hidden = Event::BarHidden(BarId {
            slot: 1.into(),
            bar: 0,
        });
        assert_eq!(events.recv_timeout(TIMEOUT), Ok(hidden));
    }

    /// KVM changes its mind only when the vCPUs run. A pause can come before that.
    #[test]
    fn the_time_until_the_clock_is_checked_begins_again_after_a_pause() {
        let (_bus, _handle, mut control) = control([]);
        let status = ClockStatus {
            same_tsc_offset: true,
            kvm_has_one_clock: true,
        };
        control.check_clock_later(move || status);
        assert_eq!(control.next_deadline(), None);
        control.allow_delays(false);
        assert_eq!(control.next_deadline(), None);
        let mut last = Instant::now();
        for _ in 0..2 {
            control.allow_delays(true);
            let time = control.next_deadline().unwrap();
            assert!(time >= last + CLOCK_CHECK_DELAY);
            assert!(time <= Instant::now() + CLOCK_CHECK_DELAY);
            // Whoever resumes a VM that runs does not delay it.
            control.allow_delays(true);
            assert_eq!(control.next_deadline(), Some(time));
            control.allow_delays(false);
            assert_eq!(control.next_deadline(), None);
            last = Instant::now();
        }
    }

    /// Otherwise a guest could avoid the limit whenever the VM is paused often.
    #[test]
    fn changes_without_delays_count_for_the_limit() {
        let function = Function::new(Constant(7));
        let (_bus, handle, control) = control([Arc::clone(&function) as _]);
        spawn(move || control.run());
        handle.allow_delays(false);
        *function.operations.lock().unwrap() = Ok(1000);
        for _ in 0..100 {
            enable(&function, A, &handle);
            handle.request(function.write(COMMAND, &[0]).unwrap());
        }
        assert_eq!(handle.delay_statistics().count, 0);

        handle.allow_delays(true);
        *function.operations.lock().unwrap() = Ok(1);
        let change = function.write(COMMAND, &ENABLED).unwrap();
        let waiting = spawn(move || handle.request(change));
        assert_eq!(
            waiting.recv_timeout(WATCH),
            Err(mpsc::RecvTimeoutError::Timeout)
        );
    }

    #[test]
    fn all_vcpus_share_one_limit() {
        const THREADS: u32 = 4;
        const MOVES: u32 = 5;
        let functions: Vec<_> = (0..THREADS).map(|_| Function::new(Constant(1))).collect();
        let start = Instant::now();
        let (_bus, handle, control) = control(functions.iter().map(|f| Arc::clone(f) as _));
        spawn(move || control.run());
        *functions[0].operations.lock().unwrap() = Ok(1000);
        for (function, i) in functions.iter().zip(0..) {
            enable(function, A + i * SIZE, &handle);
            *function.operations.lock().unwrap() = Ok(1);
        }
        let finished: Vec<_> = functions
            .into_iter()
            .zip(0..)
            .map(|(function, i)| {
                let handle = handle.clone();
                spawn(move || {
                    for n in 1..=MOVES {
                        let change = function.set_address(A + (n * THREADS + i) * SIZE);
                        assert_eq!(handle.request(change.unwrap()), Outcome::Done);
                    }
                })
            })
            .collect();
        for thread in finished {
            thread.recv_timeout(TIMEOUT).unwrap();
        }
        // With a limit for each thread this would take a quarter of the time or less.
        assert!(start.elapsed() >= Limit::COST * (THREADS * MOVES));
    }

    #[test]
    fn a_reset_and_a_power_off_end_a_delay() {
        for change in [ConfigChange::Reset, ConfigChange::PowerOff] {
            ends_a_delay(move |handle| handle.request(change));
        }
    }

    #[test]
    fn a_fault_of_the_uefi_variables_ends_a_delay() {
        ends_a_delay(|handle| {
            handle.variables_have_failed(VariablesFault::Defect);
            Outcome::Terminated
        });
    }

    fn ends_a_delay(end: impl FnOnce(ControlHandle) -> Outcome + Send + 'static) {
        let function = Function::new(Constant(7));
        let (_bus, handle, control) = control([Arc::clone(&function) as _]);
        spawn(move || control.run());
        *function.operations.lock().unwrap() = Ok(1_000_000);
        assert_eq!(function.set_address(A), None);
        let change = function.write(COMMAND, &ENABLED).unwrap();
        let other = handle.clone();
        let waiting = spawn(move || other.request(change));
        assert!(waiting.recv_timeout(WATCH).is_err());
        let end = spawn(move || end(handle));
        for request in [waiting, end] {
            assert_eq!(request.recv_timeout(TIMEOUT), Ok(Outcome::Terminated));
        }
    }

    #[test]
    fn events_tell_about_hidden_and_refused_bars() {
        // One BAR has to be hidden for less than the delay, which a busy host can prevent.
        let mut attempts = (0..20).map(|_| hide_and_refuse_bars());
        assert!(attempts.any(|done| done), "the host was always too slow");
    }

    /// Returns whether the host was fast enough.
    fn hide_and_refuse_bars() -> bool {
        let functions = [1, 2].map(|n| Function::new(Constant(n)));
        let [one, two] = &functions;
        let (bus, handle, mut control) = control(functions.each_ref().map(|f| Arc::clone(f) as _));
        let (sender, events) = mpsc::channel();
        control.on_event(move |event| sender.send((event, Instant::now())).unwrap());
        let ended = spawn(move || control.run());
        let id = |slot| BarId { slot, bar: 0 };

        // Hidden for a moment only.
        enable(one, A, &handle);
        let start = Instant::now();
        enable(two, A, &handle);
        let change = two.set_address(B).unwrap();
        handle.request(change);
        if start.elapsed() >= HIDDEN_BAR_DELAY {
            handle.request(ConfigChange::PowerOff);
            return false;
        }
        // The first time must not count for the second one, which would then be reported too
        // early by at least this.
        thread::sleep(Duration::from_millis(200));
        // The event comes once, although other changes happen in between. They do not postpone
        // it, which `a_guest_cannot_cause_many_events` checks.
        let hidden_at = Instant::now();
        let change = two.set_address(A).unwrap();
        handle.request(change);
        thread::sleep(Duration::from_millis(300));
        let change = one.write(COMMAND, &[0b110]).unwrap();
        handle.request(change);
        let (event, time) = events.recv_timeout(TIMEOUT).unwrap();
        assert_eq!(event, Event::BarHidden(id(2.into())));
        let after = time - hidden_at;
        assert!(after >= HIDDEN_BAR_DELAY, "{after:?}");
        assert!(events.recv_timeout(HIDDEN_BAR_DELAY + WATCH).is_err());

        *one.operations.lock().unwrap() = Err(0);
        let change = one.set_address(C);
        // The host refuses to remove the BAR, so the VM ends.
        assert_eq!(handle.request(change.unwrap()), Outcome::Terminated);
        assert_eq!(ended.recv_timeout(TIMEOUT), Ok(ControlEnd::BarNotRemoved));
        let (event, _) = events.recv_timeout(TIMEOUT).unwrap();
        assert!(matches!(event, Event::BarNotRemoved { bar, .. } if bar == id(1.into())));
        assert_eq!(read(&bus, C), 0xff);
        true
    }

    #[test]
    fn a_guest_cannot_cause_many_events() {
        let functions = [1, 2].map(|n| Function::new(Constant(n)));
        let two = &functions[1];
        let (_bus, _handle, mut control) =
            control(functions.each_ref().map(|f| Arc::clone(f) as _));
        let (sender, events) = mpsc::channel();
        control.on_event(move |event| sender.send(event).unwrap());
        for function in &functions {
            function.set_address(A);
            function.write(COMMAND, &ENABLED);
        }
        control.update_pci().unwrap();
        let hidden = Event::BarHidden(BarId {
            slot: 2.into(),
            bar: 0,
        });
        let deadline = control.next_deadline();
        assert!(deadline.is_some());
        control.update_pci().unwrap();
        assert_eq!(control.next_deadline(), deadline, "the time goes on");

        let first = Instant::now() + HIDDEN_BAR_DELAY;
        control.report_hidden(first);
        assert_eq!(events.try_recv().as_ref(), Ok(&hidden));
        control.update_pci().unwrap();
        assert_eq!(control.next_deadline(), None);

        // Hidden again, and it stays so. That is reported too, but later.
        for address in [B, A] {
            two.set_address(address);
            control.update_pci().unwrap();
        }
        let next = first + EVENT_INTERVAL;
        assert_eq!(control.next_deadline(), Some(next));
        control.report_hidden(next - Duration::from_millis(1));
        assert!(events.try_recv().is_err());
        control.report_hidden(next);
        assert_eq!(events.try_recv(), Ok(hidden));

        // The host refuses every new address.
        two.set_address(B);
        control.update_pci().unwrap();
        two.write(COMMAND, &[0]);
        control.update_pci().unwrap();
        *two.operations.lock().unwrap() = Err(0);
        two.write(COMMAND, &ENABLED);
        for n in 0..10 {
            two.set_address(C + n * SIZE);
            control.update_pci().unwrap();
        }
        assert!(matches!(events.try_recv(), Ok(Event::BarFailed { .. })));
        assert!(events.try_recv().is_err());
    }

    fn bars_of(event: Event) -> Vec<(BarId, u64)> {
        let Event::BarsNotAssigned { bars } = event else {
            panic!("{event:?}");
        };
        bars.into_iter().map(|(id, bar)| (id, bar.size)).collect()
    }

    /// One BAR of each kind, all at possible addresses except for one, and all disabled.
    #[test]
    fn bars_without_a_possible_address_are_found_while_they_are_disabled() {
        const MIB: u64 = 1 << 20;
        let map = AddressMap::direct_boot(2 << 20, 46).unwrap();
        let high = map.pci_windows().memory_64.unwrap();
        let (last_of_64, end_of_64) = (high.end() - MIB, high.end());
        for (kind, size, good, bad) in [
            (
                BarKind::Memory32,
                MIB,
                vec![0xc000_0000, 0xdff0_0000],
                vec![0, 0xbff0_0000, 0xe000_0000, 0xfff0_0000],
            ),
            // All ones are the answer to a question about the size. Firmware can leave them there.
            (BarKind::Memory32, 1 << 31, vec![], vec![0, 0x8000_0000]),
            (
                BarKind::Memory64 { prefetchable: true },
                MIB,
                vec![high.start(), last_of_64 & !(MIB - 1), 0xc000_0000],
                vec![
                    0,
                    // The upper half alone is right, or the lower one.
                    high.start() + (1 << 45),
                    high.start() - MIB,
                    end_of_64.next_multiple_of(MIB) - MIB,
                    end_of_64.next_multiple_of(MIB),
                    !(MIB - 1),
                ],
            ),
            (BarKind::Ports, 0x20, vec![0x1000, 0xffe0], vec![0, 0xfe0]),
        ] {
            for (address, is_good) in good
                .into_iter()
                .map(|a| (a, true))
                .chain(bad.into_iter().map(|a| (a, false)))
            {
                let mut space = ConfigSpace::new(&Identity::default());
                space.add_bar(3, Bar { kind, size });
                let register = BAR + 3 * 4;
                if !matches!(kind, BarKind::Memory64 { .. }) {
                    // Its register is not the upper half of the other address.
                    let (kind, size) = (BarKind::Ports, 0x20);
                    space.add_bar(4, Bar { kind, size });
                    let _ = space.write(register + 4, &0x2000_u32.to_le_bytes());
                }
                let _ = space.write(register, &(address as u32).to_le_bytes());
                if matches!(kind, BarKind::Memory64 { .. }) {
                    let _ = space.write(register + 4, &((address >> 32) as u32).to_le_bytes());
                }
                let (_bus, _handle, mut control) = control([Arc::new(Mutex::new(space)) as _]);
                let (sender, events) = mpsc::channel();
                control.on_event(move |event| sender.send(event).unwrap());
                control.check_bars();
                let found = events.try_iter().map(bars_of).collect::<Vec<_>>();
                let expected = vec![(
                    BarId {
                        slot: 1.into(),
                        bar: 3,
                    },
                    size,
                )];
                let expected = if is_good { vec![] } else { vec![expected] };
                assert_eq!(found, expected, "{kind:?} at {address:#x}");
            }
        }
    }

    /// The largest BAR comes first. Nothing changes, and the next check says nothing.
    #[test]
    fn a_check_reports_all_bars_together_and_changes_nothing() {
        let small = Function::new(Constant(1));
        let mut space = ConfigSpace::new(&Identity::default());
        let kind = BarKind::Memory64 {
            prefetchable: false,
        };
        let size = 1 << 45;
        space.add_bar(2, Bar { kind, size });
        let large = Arc::new(Mutex::new(space));
        // The BAR of slot 4 responds, so that of slot 3 cannot. The host has refused that of slot 5,
        // which has an event of its own.
        let [same_place, visible, refused] = [3, 4, 5].map(|n| Function::new(Constant(n)));
        same_place.set_address(A);
        visible.set_address(A);
        refused.set_address(B);
        *refused.operations.lock().unwrap() = Err(0);
        let (bus, _handle, mut control) = control([
            small as _,
            large as _,
            same_place as _,
            Arc::clone(&visible) as _,
            Arc::clone(&refused) as _,
        ]);
        visible.write(COMMAND, &ENABLED);
        refused.write(COMMAND, &ENABLED);
        control.update_pci().unwrap();
        let (sender, events) = mpsc::channel();
        control.on_event(move |event| sender.send(event).unwrap());
        let before = control.pci_state().unwrap();
        control.check_bars();
        let expected = [(2, 2, size), (1, 0, SIZE.into()), (3, 0, SIZE.into())];
        let expected = expected.map(|(slot, bar, size)| {
            (
                BarId {
                    slot: slot.into(),
                    bar,
                },
                size,
            )
        });
        assert_eq!(bars_of(events.try_recv().unwrap()), expected);
        assert_eq!(control.pci_state().unwrap(), before);
        assert_eq!(read(&bus, A), 4);
        control.check_bars();
        assert!(events.try_recv().is_err());
        // The next VM of the process says nothing either.
        control.limits.reset(ResetReason::Operator, 1);
        assert_eq!(events.try_recv(), Ok(Event::Reset(ResetReason::Operator)));
        control.check_bars();
        assert!(events.try_recv().is_err());
    }

    /// Behind a root port, the addresses must be in its windows. Here only the registers count, not
    /// whether the memory of the port or of the function is on, unlike for what responds.
    #[test]
    fn a_check_reads_the_windows_of_the_root_ports() {
        const MIB: u32 = 1 << 20;
        const WINDOW: usize = 0x20;
        let low = |first: u32, last: u32| (last & 0xfff0_0000) | first >> 16;
        for (window, port_enabled, missing) in [
            (low(A, A + MIB - 1), false, 0),
            (low(A, A + MIB - 1), true, 0),
            // It is closed, elsewhere, or only at the BAR of one function.
            (low(A + MIB, A), true, 2),
            (low(A + 4 * MIB, A + 5 * MIB), true, 2),
            (low(A + 4 * MIB, A + 5 * MIB), false, 2),
        ] {
            let functions = [1, 2].map(|n| Function::new(Constant(n)));
            for (n, function) in (0..).zip(&functions) {
                function.set_address(A + n * SIZE);
                let mut space = function.space.lock().unwrap();
                space.make_express(ExpressKind::Endpoint);
            }
            let mut root = PciRoot::new();
            let behind = functions.each_ref().map(|f| Arc::clone(f) as _);
            root.add_behind_port(3, behind.into()).unwrap();
            let list = root.list();
            let (_, port) = list
                .functions()
                .find(|(slot, _)| *slot == 3.into())
                .unwrap();
            let _ = port.config_write(WINDOW, &window.to_le_bytes());
            if port_enabled {
                let _ = port.config_write(COMMAND, &ENABLED);
            }
            let (_bus, mut editor) = DeviceBus::new(AddressMap::direct_boot(2 << 20, 46).unwrap());
            root.attach(&mut editor).unwrap();
            let (_handle, mut control) = Control::new(editor);
            let (sender, events) = mpsc::channel();
            control.on_event(move |event| sender.send(event).unwrap());
            control.check_bars();
            let found: Vec<_> = events.try_iter().flat_map(bars_of).collect();
            let all = [0, 1].map(|function| {
                let slot = PciSlot::behind_port(3, function);
                (BarId { slot, bar: 0 }, SIZE.into())
            });
            assert_eq!(found, all[..missing], "{window:#x} {port_enabled}");
        }
    }

    /// The same BAR is not reported twice, whichever event comes first.
    #[test]
    fn a_bar_without_an_address_is_not_reported_as_hidden_too() {
        const BAD: u32 = 0x1000;
        let functions = [1, 2, 3].map(|n| Function::new(Constant(n)));
        let [disabled, pending, known] = &functions;
        let (_bus, _handle, mut control) =
            control(functions.each_ref().map(|f| Arc::clone(f) as _));
        let (sender, events) = mpsc::channel();
        control.on_event(move |event| sender.send(event).unwrap());
        let id = |slot| BarId { slot, bar: 0 };
        let late = |control: &mut Control| {
            control.update_pci().unwrap();
            control.report_hidden(Instant::now() + EVENT_INTERVAL * 2);
        };
        for function in &functions {
            function.set_address(BAD);
        }
        known.write(COMMAND, &ENABLED);
        late(&mut control);
        assert_eq!(events.try_recv(), Ok(Event::BarHidden(id(3.into()))));

        pending.write(COMMAND, &ENABLED);
        control.update_pci().unwrap();
        assert!(control.next_deadline().is_some());
        control.check_bars();
        let bars = bars_of(events.try_recv().unwrap());
        assert_eq!(bars, [1, 2].map(|slot| (id(slot.into()), SIZE.into())));
        assert_eq!(control.next_deadline(), None);
        // The guest enables it, or turns it off and on.
        disabled.write(COMMAND, &ENABLED);
        pending.write(COMMAND, &[0]);
        late(&mut control);
        pending.write(COMMAND, &ENABLED);
        late(&mut control);
        assert!(events.try_recv().is_err());
        // After the guest has found a place for it, a new problem is another one.
        disabled.set_address(A);
        late(&mut control);
        assert!(events.try_recv().is_err());
        disabled.set_address(BAD);
        late(&mut control);
        assert_eq!(events.try_recv(), Ok(Event::BarHidden(id(1.into()))));
    }

    /// Two devices in a VM of a process with these limits.
    fn next_vm(limits: Limits) -> ([Arc<Function<Constant>>; 2], Control) {
        let functions = [1, 2].map(|n| Function::new(Constant(n)));
        let mut root = PciRoot::new();
        for (slot, function) in (1..).zip(&functions) {
            root.add(slot, Arc::clone(function) as _).unwrap();
        }
        let map = AddressMap::direct_boot(2 << 20, 46).unwrap();
        let (_bus, mut editor) = DeviceBus::new(map);
        root.attach(&mut editor).unwrap();
        (functions, Control::with_limits(editor, limits).1)
    }

    /// The event is sent once for the process, so a later VM can only report the others as hidden.
    #[test]
    fn after_a_reset_only_reported_bars_are_not_reported_as_hidden() {
        const BAD: u32 = 0x1000;
        let (sender, events) = mpsc::channel();
        let mut limits = Limits::new(Box::new(move |_, event| sender.send(event).unwrap()));
        let id = |slot| BarId { slot, bar: 0 };
        for boot in 0..3 {
            if boot > 0 {
                limits.reset(ResetReason::Operator, boot);
                assert_eq!(events.try_recv(), Ok(Event::Reset(ResetReason::Operator)));
            }
            let ([reported, other], mut control) = next_vm(limits);
            reported.set_address(BAD);
            other.set_address(if boot == 1 { BAD } else { A });
            if boot == 1 {
                // This one is hidden before the check, and the other one after it.
                other.write(COMMAND, &ENABLED);
            }
            if boot == 2 {
                // It is hidden as it is known to be, and still has no address.
                reported.write(COMMAND, &ENABLED);
            }
            control.update_pci().unwrap();
            control.check_bars();
            if boot == 0 {
                let bars = bars_of(events.try_recv().unwrap());
                assert_eq!(bars, [(id(1.into()), SIZE.into())]);
            }
            for command in [[0], ENABLED] {
                reported.write(COMMAND, &command);
                control.update_pci().unwrap();
            }
            control.report_hidden(Instant::now() + EVENT_INTERVAL * 2);
            if boot == 1 {
                assert_eq!(events.try_recv(), Ok(Event::BarHidden(id(2.into()))));
            }
            assert!(events.try_recv().is_err());
            limits = control.into_limits();
        }
    }

    /// The firmware of a later VM can find a place for it. If the guest then moves the BAR away
    /// before it has ever responded, that is a new problem.
    #[test]
    fn a_reported_bar_that_later_has_an_address_can_be_reported_as_hidden() {
        const BAD: u32 = 0x1000;
        let (sender, events) = mpsc::channel();
        let limits = Limits::new(Box::new(move |_, event| sender.send(event).unwrap()));
        let ([first, second], mut control) = next_vm(limits);
        first.set_address(BAD);
        second.set_address(BAD);
        control.check_bars();
        assert_eq!(bars_of(events.try_recv().unwrap()).len(), 2);

        let ([first, second], mut control) = next_vm(control.into_limits());
        first.set_address(A);
        second.set_address(BAD);
        control.check_bars();
        first.set_address(BAD);
        for function in [first, second] {
            function.write(COMMAND, &ENABLED);
        }
        control.update_pci().unwrap();
        control.report_hidden(Instant::now() + EVENT_INTERVAL * 2);
        let hidden = Event::BarHidden(BarId {
            slot: 1.into(),
            bar: 0,
        });
        assert_eq!(events.try_recv(), Ok(hidden));
        assert!(events.try_recv().is_err());
    }

    /// Whoever wants to save, reset or end the VM during a check waits only for the check.
    #[test]
    fn nothing_blocks_during_a_check() {
        for end in [ConfigChange::Reset, ConfigChange::PowerOff] {
            let (_bus, handle, mut control) = control([Function::new(Constant(1)) as _]);
            let before = control.pci_state().unwrap();
            let (sender, events) = mpsc::channel();
            let (release, released) = mpsc::channel();
            control.on_event(move |event| {
                sender.send(event).unwrap();
                released.recv().unwrap();
            });
            let ended = spawn(move || control.run());
            let check = send(&handle, ConfigChange::CheckBars);
            assert!(matches!(
                events.recv_timeout(TIMEOUT),
                Ok(Event::BarsNotAssigned { .. })
            ));
            let state = {
                let handle = handle.clone();
                spawn(move || handle.pci_state())
            };
            assert!(state.recv_timeout(WATCH).is_err());
            assert!(is_waiting(&check));
            release.send(()).unwrap();
            assert_eq!(check.recv_timeout(TIMEOUT), Ok(Outcome::Done));
            assert_eq!(state.recv_timeout(TIMEOUT), Ok(Ok(before)));
            let end = spawn(move || handle.request(end));
            assert_eq!(end.recv_timeout(TIMEOUT), Ok(Outcome::Terminated));
            assert!(ended.recv_timeout(TIMEOUT).is_ok());
        }
    }

    #[test]
    fn each_problem_of_the_ram_is_reported_once() {
        let (sender, events) = mpsc::channel();
        let mut limits = Limits::new(Box::new(move |_, event| sender.send(event).unwrap()));
        let passed = RamStatus {
            checked: 4 << 20,
            checked_huge: 4 << 20,
            ..RamStatus::default()
        };
        let unknown = RamStatus {
            unknown: 2 << 20,
            check_error: Some("unknown".into()),
            ..passed.clone()
        };
        let missing = RamStatus {
            checked_huge: 2 << 20,
            ..passed.clone()
        };
        for (status, event) in [
            (&unknown, Some(Event::HugePagesUnknown(unknown.clone()))),
            (&unknown, None),
            (&missing, Some(Event::HugePagesMissing(missing.clone()))),
            (&missing, None),
            (&unknown, None),
            (&passed, None),
        ] {
            limits.report_ram(status);
            assert_eq!(events.try_recv().ok(), event);
            assert!(events.try_recv().is_err());
        }
    }

    #[test]
    fn a_reset_does_not_avoid_the_limits() {
        const SECOND: Duration = Duration::from_secs(1);
        let (sender, events) = mpsc::channel();
        let mut limits = Limits::new(Box::new(move |_, event| sender.send(event).unwrap()));
        let start = Instant::now();
        let delays = Arc::clone(&limits.delays);
        for _ in 0..3 {
            let function = Function::new(Constant(1));
            let mut root = PciRoot::new();
            root.add(1, Arc::<Function<_>>::clone(&function)).unwrap();
            let map = AddressMap::direct_boot(2 << 20, 46).unwrap();
            let (_bus, mut editor) = DeviceBus::new(map);
            root.attach(&mut editor).unwrap();
            let (handle, control) = Control::with_limits(editor, limits);
            assert!(Arc::ptr_eq(&handle.delays, &delays));
            let ended = spawn(move || control.run_and_keep_limits());
            // The host refuses the BAR at first. Later it needs 300 operations.
            *function.operations.lock().unwrap() = Err(0);
            enable(&function, A, &handle);
            *function.operations.lock().unwrap() = Ok(300);
            handle.request(function.set_address(B).unwrap());
            assert_eq!(handle.request(ConfigChange::Reset), Outcome::Terminated);
            limits = ended.recv_timeout(TIMEOUT).unwrap().1;
        }
        let bar = matches!(events.try_recv(), Ok(Event::BarFailed { .. }));
        assert!(bar && events.try_recv().is_err(), "one event for all VMs");
        // Whatever the load is, nothing is paid earlier than this.
        let paid = limits.slow_operations.paid;
        assert!(paid >= start + SECOND * 9);

        // Resets use the same limit, except for those of the operator.
        for (reason, cost) in [
            (ResetReason::Guest, 1),
            (ResetReason::TripleFault, 2),
            (ResetReason::Operator, 2),
        ] {
            limits.reset(reason, 1);
            assert_eq!(events.try_recv(), Ok(Event::Reset(reason)));
            assert!(limits.slow_operations.paid >= paid + SECOND * cost);
        }
        let paid = limits.slow_operations.paid;
        assert_eq!(limits.reset(ResetReason::Operator, 1), None);
        assert_eq!(limits.slow_operations.paid, paid);
    }

    #[test]
    fn a_refused_bar_is_reported_at_once() {
        let function = Function::new(Constant(7));
        let (bus, handle, mut control) = control([Arc::clone(&function) as _]);
        let (sender, events) = mpsc::channel();
        control.on_event(move |event| sender.send(event).unwrap());
        spawn(move || control.run());
        *function.operations.lock().unwrap() = Err(0);
        enable(&function, A, &handle);
        let event = events.try_recv().unwrap();
        assert!(matches!(event, Event::BarFailed { bar, .. } if bar.slot == 1.into()));
        assert_eq!(read(&bus, A), 0xff);
        // The guest and the VM go on.
        *function.operations.lock().unwrap() = Ok(0);
        let change = function.set_address(B).unwrap();
        assert_eq!(handle.request(change), Outcome::Done);
        assert_eq!(read(&bus, B), 7);
    }

    #[test]
    fn a_reset_and_a_power_off_end_every_request() {
        for (change, end) in [
            (ConfigChange::Reset, ControlEnd::ResetRequested),
            (ConfigChange::PowerOff, ControlEnd::PoweredOff),
        ] {
            ends_every_request(change, end);
        }
    }

    /// What the last VM leaves behind is reported after the reset, but it is not about the next
    /// VM.
    #[test]
    fn what_keeps_the_next_vm_from_starting_is_about_the_last_vm() {
        let (sender, events) = std::sync::mpsc::channel();
        let on_event = move |boot, event| sender.send((boot, event)).unwrap();
        let mut limits = Limits::new(Box::new(on_event));
        limits.reset(ResetReason::Operator, 1);
        limits.report_unfinished_io(&[5.into()]);
        limits.report_unfinished_save();
        let expected = [
            (1, Event::Reset(ResetReason::Operator)),
            (0, Event::IoNotFinished { slot: 5.into() }),
            (0, Event::SaveNotFinished),
        ];
        assert_eq!(events.try_iter().collect::<Vec<_>>(), expected);
    }

    fn ends_every_request(change: ConfigChange, end: ControlEnd) {
        const THREADS: u64 = 8;
        let (_bus, handle, control) = control([]);
        let sent = Arc::new(AtomicU64::new(0));
        let outcomes: Vec<_> = (0..THREADS)
            .map(|_| {
                let (handle, sent) = (handle.clone(), Arc::clone(&sent));
                spawn(move || {
                    sent.fetch_add(1, Ordering::SeqCst);
                    handle.request(change)
                })
            })
            .collect();
        while sent.load(Ordering::SeqCst) < THREADS {
            thread::yield_now();
        }
        let ended = spawn(move || control.run());
        assert_eq!(ended.recv_timeout(TIMEOUT), Ok(end));
        for outcome in outcomes {
            assert_eq!(outcome.recv_timeout(TIMEOUT), Ok(Outcome::Terminated));
        }
        // Requests after the end do not wait either.
        let late = spawn(move || handle.request(change));
        assert_eq!(late.recv_timeout(TIMEOUT), Ok(Outcome::Terminated));
    }
}
