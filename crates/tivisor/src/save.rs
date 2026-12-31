//! The steps that save a stopped VM (S-L1).
//!
//! [`MachineHandle::save`](crate::machine::MachineHandle::save) does all of them. Each step is a
//! function of the result of the step before it, and takes that result away. So no step can be
//! forgotten, done twice or done too early:
//!
//! ```
//! use tivisor::save::{PausedVm, Progress, SaveError, SaveFiles, WrittenVm};
//!
//! fn save<'a>(vm: PausedVm<'a>, files: &SaveFiles<'_>) -> Result<WrittenVm<'a>, SaveError> {
//!     let vm = vm.read_clocks()?.stop_devices()?.read_vcpus()?.read_devices()?;
//!     vm.write(files, &Progress::default())
//! }
//! ```
//!
//! The devices can still change RAM and send interrupts while the clocks are read:
//!
//! ```compile_fail,E0599
//! # use tivisor::save::{PausedVm, SaveError, VmWithVcpus};
//! fn too_early(vm: PausedVm<'_>) -> Result<VmWithVcpus<'_>, SaveError> {
//!     vm.read_clocks()?.read_vcpus()
//! }
//! ```
//!
//! The timers of the vCPUs would not fit to clocks that are read after the devices have stopped,
//! or not at all:
//!
//! ```compile_fail,E0599
//! # use tivisor::save::{PausedVm, SaveError, StoppedVm};
//! fn without_clocks(vm: PausedVm<'_>) -> Result<StoppedVm<'_>, SaveError> {
//!     vm.stop_devices()
//! }
//! ```
//!
//! An interrupt that a device sends late has to be in the LAPICs that are saved, and the IOAPIC is
//! corrected with them. So the devices and the IOAPIC come after the vCPUs:
//!
//! ```compile_fail,E0599
//! # use tivisor::save::{SaveError, StoppedVm, VmWithState};
//! fn devices_first(vm: StoppedVm<'_>) -> Result<VmWithState<'_>, SaveError> {
//!     vm.read_devices()
//! }
//! ```
//!
//! Taking the state of a device can change RAM, so the files come last:
//!
//! ```compile_fail,E0599
//! # use tivisor::save::{Progress, SaveError, SaveFiles, VmWithVcpus, WrittenVm};
//! fn ram_too_early<'a>(
//!     vm: VmWithVcpus<'a>,
//!     files: &SaveFiles<'_>,
//! ) -> Result<WrittenVm<'a>, SaveError> {
//!     vm.write(files, &Progress::default())
//! }
//! ```
//!
//! Nothing can be done with a result twice:
//!
//! ```compile_fail,E0382
//! # use tivisor::save::{PausedVm, SaveError};
//! fn twice(vm: PausedVm<'_>) -> Result<(), SaveError> {
//!     vm.read_clocks()?;
//!     vm.read_clocks()?;
//!     Ok(())
//! }
//! ```

use std::error::Error;
use std::fmt;
use std::fs::File;
use std::io::{self, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use tivisor_common::open_file;

use crate::blockers::Blocker;
use crate::clock::{ClockError, ClockMoment, ClockState};
use crate::control::WeakControlHandle;
use crate::device_names::{DeviceId, DeviceNames};
use crate::devices::{Devices, NotFlushed, NotStopped, StoppedDevices};
use crate::firmware::{AttachedFirmware, VariablesNotSaved};
use crate::interrupts::StoppedInterrupts;
use crate::limit::Limit;
use crate::machine::{LateAnswer, OperationError};
use crate::pci::PciNotSaved;
use crate::pci::PciSlot;
use crate::pci_state::{DeviceState, PartlyRecorded, PciFunctionState, PciState};
use crate::power::PowerManagement;
use crate::rtc::Rtc;
use crate::saved::{
    Configuration, Contents, MachineVersion, RamFileError, SavedBy, SavedId, SavedState,
    SavedStateError, VcpuConfiguration, write_ram,
};
use crate::serial::{Serial, StoppedInput};
use crate::smbios::SystemIdentity;
use crate::topology::Topology;
use crate::vcpu::Vcpu;
use crate::vcpu_state::{StateAtClocks, StateError};
use crate::vcpu_threads::Paused;
use crate::virtio::{BackendState, DiskState, VirtioState};
use crate::vm::{Vm, VmError};

/// How often the clocks are read if the host is too busy for a precise result. There is a
/// millisecond between two attempts.
const CLOCK_ATTEMPTS: usize = 100;

/// How long the control thread can need for the state of the stopped devices.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(30);

/// Where a VM is saved to. Both files are replaced, so they have to be different ones. Two names or
/// descriptors of the same file are an error ([`SaveError::SameFile`]).
///
/// They contain secrets of the guest, so only the owner should have access to them. After a
/// failure, whoever has created them has to delete both. After a success, their names also have to
/// be written to the disk.
#[derive(Debug, Clone, Copy)]
pub struct SaveFiles<'a> {
    /// For everything except the RAM ([`SavedState`]).
    pub state: &'a File,
    /// For the RAM.
    pub ram: &'a File,
}

impl SaveFiles<'_> {
    /// Fails if writing the RAM would erase the state.
    pub(crate) fn check(&self) -> Result<(), SaveError> {
        let id = |file: &File| {
            let status = open_file::status(file).map_err(SaveError::File)?;
            Ok::<_, SaveError>(open_file::identity(&status))
        };
        if id(self.state)? == id(self.ram)? {
            return Err(SaveError::SameFile);
        }
        Ok(())
    }
}

/// How much of the RAM a save has already copied. Another thread can read it meanwhile.
///
/// The end is not the end of the save: it still has to wait for the disk.
///
/// Each save needs a new one, because it also has the decision whether that save has succeeded.
#[derive(Debug, Default)]
pub struct Progress {
    done: AtomicU64,
    /// `None` in it: the save must not succeed any more.
    decision: OnceLock<Option<Success>>,
    devices: DeviceNames,
    names: Mutex<Vec<(PciSlot, DeviceId)>>,
}

/// What is certain as soon as a save has succeeded, also if the VM ends before the result arrives.
#[derive(Debug, Clone)]
pub(crate) struct Success {
    pub(crate) moment: SavedMoment,
    pub(crate) id: SavedId,
    pub(crate) disks_not_flushed: Vec<PciSlot>,
    pub(crate) disks_partly_recorded: Vec<PartlyRecorded>,
}

impl Progress {
    /// `devices` are the names of the devices of the VM. Without them, the list of
    /// [`Self::names`] stays empty.
    pub fn new(devices: DeviceNames) -> Self {
        let progress = Self {
            devices,
            ..Self::default()
        };
        progress.read_names();
        progress
    }

    /// Looks which devices the VM has now. What was read last counts, so the save has to do it when no
    /// device can come or go any more.
    pub(crate) fn read_names(&self) {
        let names = self.devices.all();
        *self.names.lock().unwrap_or_else(PoisonError::into_inner) = names;
    }

    /// The names of the devices that the result of the save is about. They stay the same when the VM
    /// gets others later.
    pub fn names(&self) -> Vec<(PciSlot, DeviceId)> {
        let names = self.names.lock();
        names.unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Bytes of the RAM, also those that need no copy because the guest has never used them. This
    /// only grows, and is all of the RAM after a success.
    pub fn done(&self) -> u64 {
        self.done.load(Ordering::Relaxed)
    }

    pub(crate) fn set(&self, done: u64) {
        self.done.store(done, Ordering::Relaxed);
    }

    /// Decides that the save has succeeded, which returns true, unless [`Self::close`] was first.
    pub(crate) fn succeed(&self, success: Success) -> bool {
        self.decision.set(Some(success)).is_ok()
    }

    /// Decides that the save does not succeed any more. Returns the success if there was one before.
    pub(crate) fn close(&self) -> Option<Success> {
        self.decision.get_or_init(|| None).clone()
    }
}

/// Why a VM was not saved. It is as before then: it runs or is paused, unless it ends or is reset.
#[derive(Debug)]
#[non_exhaustive]
pub enum SaveError {
    /// The VM cannot be saved now. The list has all reasons. If they began after the save, the VM
    /// was paused for a moment.
    Blocked(Vec<Blocker>),
    /// Both of the [`SaveFiles`] are the same file. Nothing was changed.
    SameFile,
    /// The host does not tell which files the [`SaveFiles`] are. Nothing was changed.
    File(io::Error),
    /// The VM ends, or did not stop in time.
    Operation(OperationError),
    /// [`MachineHandle::reset`](crate::machine::MachineHandle::reset) has canceled this. The
    /// next VM can be saved.
    Reset,
    /// Whoever wanted the save has canceled it.
    Canceled,
    /// The devices did not stop in time, or a disk was not flushed in time.
    Devices(NotStopped),
    /// The host could not flush a disk, so writes that the guest believes to be done can be lost.
    /// From now on, all flushes of the guest fail
    /// ([`Disk::flush_error`](crate::virtio::Disk::flush_error)). The VM can be saved again, and
    /// the saved state then has this failure too.
    ///
    /// This is also the error if the thread that flushed has panicked, which is a defect of the
    /// VMM. Then all later flushes of the disk wait until the VM ends, and no later save succeeds.
    Flush {
        /// The PCI slot of the disk.
        slot: PciSlot,
        /// The error of the host.
        error: String,
    },
    /// The clocks could not be read.
    Clocks(ClockError),
    /// The state of a vCPU could not be read.
    Vcpu(StateError),
    /// The state of the IOAPIC could not be read.
    Interrupts(VmError),
    /// The state of a PCI device could not be read.
    Pci(PciNotSaved),
    /// The process that keeps the UEFI variables does not agree with the VMM about how far the start of
    /// the guest was. One of them has a defect.
    VariablesPhase,
    /// The host gave no random number for the ID.
    Id(io::Error),
    /// The file for the state could not be written, or the state has a mistake.
    State(SavedStateError),
    /// The file for the RAM could not be written.
    Ram(RamFileError),
}

impl fmt::Display for SaveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Blocked(blockers) => {
                write!(f, "the VM cannot be saved:")?;
                for (i, Blocker { code, slot, .. }) in blockers.iter().enumerate() {
                    let separator = if i == 0 { "" } else { ";" };
                    write!(f, "{separator} ")?;
                    if let Some(slot) = slot {
                        write!(f, "the device in PCI slot {slot}: ")?;
                    }
                    write!(f, "{} ({})", code.text(), code.name())?;
                }
                Ok(())
            }
            Self::SameFile => write!(f, "the state and the RAM need two different files"),
            Self::File(e) => write!(f, "cannot examine a file for the saved VM: {e}"),
            Self::Operation(e) => e.fmt(f),
            Self::Reset => write!(f, "the save was canceled because the VM was reset"),
            Self::Canceled => write!(f, "the save was canceled"),
            Self::Devices(e) => e.fmt(f),
            Self::Flush { slot, error } => write!(
                f,
                "cannot flush the disk in PCI slot {slot}, so data of the guest can be lost: \
                 {error}"
            ),
            Self::Clocks(e) => e.fmt(f),
            Self::Vcpu(e) => e.fmt(f),
            Self::Interrupts(e) => e.fmt(f),
            Self::Pci(e) => e.fmt(f),
            Self::VariablesPhase => write!(
                f,
                "TiVisor has a defect: the VM and its UEFI variables are not in the same phase of the \
                 start"
            ),
            Self::Id(e) => write!(f, "cannot create an ID for the saved state: {e}"),
            Self::State(e) => e.fmt(f),
            Self::Ram(e) => e.fmt(f),
        }
    }
}

impl Error for SaveError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Blocked(_)
            | Self::SameFile
            | Self::Reset
            | Self::Canceled
            | Self::VariablesPhase
            | Self::Flush { .. } => None,
            Self::File(e) => Some(e),
            Self::Operation(e) => Some(e),
            Self::Devices(e) => Some(e),
            Self::Clocks(e) => Some(e),
            Self::Vcpu(e) => Some(e),
            Self::Interrupts(e) => Some(e),
            Self::Pci(e) => Some(e),
            Self::Id(e) => Some(e),
            Self::State(e) => Some(e),
            Self::Ram(e) => Some(e),
        }
    }
}

impl From<NotFlushed> for SaveError {
    fn from(e: NotFlushed) -> Self {
        match e {
            NotFlushed::Failed { slot, error } => Self::Flush { slot, error },
            NotFlushed::NotStopped(NotStopped::Ended) => Self::Canceled,
            NotFlushed::NotStopped(e) => Self::Devices(e),
        }
    }
}

impl From<OperationError> for SaveError {
    fn from(e: OperationError) -> Self {
        Self::Operation(e)
    }
}

/// The moment of a save: which VM it was, and since when nothing of it has continued.
/// [`MachineHandle::is_unchanged_since`] compares it with the VM.
///
/// Saves with no resume in between have the same moment, because the VM did nothing between them.
///
/// [`MachineHandle::is_unchanged_since`]: crate::machine::MachineHandle::is_unchanged_since
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct SavedMoment {
    /// The number of the VM ([`MachineStatus::boot`](crate::machine::MachineStatus::boot)).
    pub boot: u64,
    /// Counts how often a save has stopped the devices. 0 is never one.
    pub(crate) stop: u64,
}

/// What a successful save tells, most of it for the log.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Saved {
    /// Connects both files.
    pub id: SavedId,
    /// Tells later whether these data are still the newest state of the VM.
    pub moment: SavedMoment,
    /// The vCPUs whose SMI was discarded, because no VM can be restored with it.
    pub discarded_smis: Vec<u32>,
    /// The vCPUs whose interrupt shadow was discarded for the same reason.
    pub discarded_shadows: Vec<u32>,
    /// How many inputs of the IOAPIC had an EOI that KVM has not reported yet.
    pub corrected_inputs: usize,
    /// Whether the vCPUs shared one clock.
    pub had_common_clock: bool,
    /// How far from the same moment the clocks can be.
    pub clock_error: Duration,
    /// The PCI slots of the disks whose last flush has failed, at any time before this save. Writes
    /// that the guest believes to be done can be missing on them, and nothing is flushed there any
    /// more ([`SaveError::Flush`]). The saved VM continues with this failure.
    pub disks_not_flushed: Vec<PciSlot>,
    /// The disks of which less was recorded than planned, because they were too slow or could not be
    /// read, or nothing at all. A restore then finds another or a changed disk less often, or not at all (S-J9).
    pub disks_partly_recorded: Vec<PartlyRecorded>,
    /// How long each part took.
    pub times: SaveTimes,
}

/// How long the parts of a save took. The guest did not run after [`Self::pause`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct SaveTimes {
    /// Until all vCPUs were paused. It is short if they were already.
    pub pause: Duration,
    /// Then until the state was on the disk, without the RAM.
    pub state: Duration,
    /// Then until the RAM was on the disk.
    pub ram: Duration,
}

/// The serial port of a VM.
pub(crate) type SerialPort = Serial<Box<dyn Write + Send>>;

/// What a save needs of a VM. This keeps the VM alive.
pub(crate) struct Source {
    pub(crate) vm: Arc<Vm>,
    pub(crate) machine: MachineVersion,
    pub(crate) topology: Topology,
    pub(crate) identity: SystemIdentity,
    pub(crate) vcpus: Vec<VcpuConfiguration>,
    pub(crate) clock: Arc<Rtc>,
    pub(crate) power: Arc<PowerManagement>,
    pub(crate) serial: Arc<SerialPort>,
    /// If the VM starts from firmware.
    pub(crate) firmware: Option<AttachedFirmware>,
    pub(crate) devices: Devices,
    pub(crate) control: WeakControlHandle,
}

/// The devices, the input of COM1 and the timer of the IOAPIC do nothing until the last reference is
/// dropped.
#[derive(Debug)]
pub(crate) struct Stopped {
    // This continues first, as the last that was stopped.
    interrupts: StoppedInterrupts,
    /// Bytes that arrive later would be missing in the saved state.
    serial: StoppedInput,
    devices: StoppedDevices,
}

impl Stopped {
    /// The VM ends, so the devices must not continue, and nothing may be sent to COM1.
    pub(crate) fn abandon(&self) {
        self.devices.abandon();
        self.serial.abandon();
    }
}

/// All vCPUs of a VM are paused. This is the start of a save.
///
/// Nobody else can create one, because the vCPUs have to stay paused during all steps.
#[must_use]
pub struct PausedVm<'a> {
    source: &'a Source,
    vcpus: Paused<'a>,
    /// For everything before the files are written.
    limit: Limit<'a>,
    /// If an earlier save has already stopped the devices.
    stopped: Option<Arc<Stopped>>,
    since: Instant,
}

/// The clocks were read.
#[must_use]
pub struct VmWithClocks<'a> {
    vm: PausedVm<'a>,
    clocks: Clocks,
}

/// The state of the clocks, and the moment to which the timers of the vCPUs have to fit.
struct Clocks {
    state: ClockState,
    moment: Arc<ClockMoment>,
}

/// Nothing changes RAM or sends interrupts any more.
#[must_use]
pub struct StoppedVm<'a> {
    vm: PausedVm<'a>,
    stopped: Arc<Stopped>,
    clocks: Clocks,
}

/// The states of the vCPUs were read, with all interrupts of the devices.
#[must_use]
pub struct VmWithVcpus<'a> {
    vm: StoppedVm<'a>,
    states: Vec<StateAtClocks>,
}

/// Everything was read except for the RAM.
#[must_use]
pub struct VmWithState<'a> {
    vm: PausedVm<'a>,
    stopped: Arc<Stopped>,
    state: SavedState,
    corrected_inputs: usize,
}

/// Both files are complete. The save has succeeded when the machine accepts this.
#[must_use]
pub struct WrittenVm<'a> {
    pub(crate) source: &'a Source,
    pub(crate) stopped: Arc<Stopped>,
    /// Without the moment and the time of the pause.
    pub(crate) saved: Saved,
}

macro_rules! hide_content {
    ($($name:ident),+) => {
        $(impl fmt::Debug for $name<'_> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                // The rest contains secrets of the guest.
                f.debug_struct(stringify!($name)).finish_non_exhaustive()
            }
        })+
    };
}

hide_content!(
    PausedVm,
    VmWithClocks,
    StoppedVm,
    VmWithVcpus,
    VmWithState,
    WrittenVm
);

impl<'a> PausedVm<'a> {
    /// `stopped` is from an earlier save of the same pause.
    pub(crate) fn new(
        source: &'a Source,
        vcpus: Paused<'a>,
        limit: Limit<'a>,
        stopped: Option<Arc<Stopped>>,
    ) -> Self {
        Self {
            source,
            vcpus,
            limit,
            stopped,
            since: Instant::now(),
        }
    }

    /// Calls `f` for every vCPU. Fails if one fails or if the VM ends.
    fn on_each<T: Send + 'static>(
        &self,
        f: impl Fn(&Vcpu) -> Result<T, StateError> + Send + Sync + 'static,
    ) -> Result<Vec<T>, SaveError> {
        let results = self.vcpus.on_each(f).ok_or(SaveError::Canceled)?;
        let results: Result<_, _> = results.into_iter().collect();
        results.map_err(SaveError::Vcpu)
    }

    /// Reads the timers of all vCPUs and then the clocks of the VM (step 3 of S-L1).
    pub fn read_clocks(self) -> Result<VmWithClocks<'a>, SaveError> {
        let mut attempts = 1;
        loop {
            let vcpus = self.on_each(Vcpu::clock)?;
            match self.source.vm.clocks(vcpus) {
                Ok((mut state, moment)) => {
                    // After the clocks were read, so that it is not too short.
                    state.set_stopped(self.vcpus.stopped());
                    let moment = Arc::new(moment);
                    let clocks = Clocks { state, moment };
                    return Ok(VmWithClocks { vm: self, clocks });
                }
                // The other work on this CPU needs some time.
                Err(ClockError::Imprecise { .. }) if attempts < CLOCK_ATTEMPTS => {
                    if self.limit.is_canceled() {
                        return Err(SaveError::Canceled);
                    }
                    attempts += 1;
                    thread::sleep(Duration::from_millis(1));
                }
                Err(e) => return Err(SaveError::Clocks(e)),
            }
        }
    }
}

impl<'a> VmWithClocks<'a> {
    /// Stops all devices and waits for the end of their I/O, flushes the disks, stops the input of
    /// COM1, and then stops the timer of the IOAPIC (steps 4 and 5 of S-L1). They continue when the
    /// result is dropped, unless an earlier save has stopped them. That save has also flushed
    /// the disks, and nothing was written since then.
    pub fn stop_devices(mut self) -> Result<StoppedVm<'a>, SaveError> {
        let stopped = match self.vm.stopped.take() {
            Some(stopped) => stopped,
            None => {
                let source = self.vm.source;
                let devices = source.devices.stop_within(&self.vm.limit);
                let devices = devices.map_err(NotFlushed::from)?;
                devices.flush(&self.vm.limit)?;
                let serial = source.serial.stop_input();
                // The last interrupt of a device can start this timer, so it has to stop after them.
                let interrupts = source.vm.interrupts().stop();
                Arc::new(Stopped {
                    interrupts,
                    serial,
                    devices,
                })
            }
        };
        Ok(StoppedVm {
            vm: self.vm,
            stopped,
            clocks: self.clocks,
        })
    }
}

impl<'a> StoppedVm<'a> {
    /// Reads the states of all vCPUs, with their timers as at the moment of the clocks (step 6 of
    /// S-L1).
    pub fn read_vcpus(self) -> Result<VmWithVcpus<'a>, SaveError> {
        let moment = Arc::clone(&self.clocks.moment);
        let states = self.vm.on_each(move |vcpu| vcpu.state_since(&moment))?;
        Ok(VmWithVcpus { vm: self, states })
    }
}

impl<'a> VmWithVcpus<'a> {
    /// Reads the states of the IOAPIC, which is corrected with those of the vCPUs, and of all
    /// devices (step 7 of S-L1).
    pub fn read_devices(self) -> Result<VmWithState<'a>, SaveError> {
        let Self {
            vm:
                StoppedVm {
                    vm,
                    stopped,
                    clocks,
                },
            states,
        } = self;
        let source = vm.source;
        let ioapic = stopped.interrupts.state(&clocks.moment, &states);
        let (ioapic, corrected_inputs) = ioapic.map_err(SaveError::Interrupts)?;
        let pci = source.control.ask_for_pci_state();
        // The limit of the caller is only for the stop. But if the control thread is blocked, this
        // may not wait forever.
        let pci = vm.limit.restart(ANSWER_TIMEOUT).wait(
            |look| match look {
                None => pci.recv().map_err(RecvTimeoutError::from),
                Some(look) => pci.recv_timeout(look.saturating_duration_since(Instant::now())),
            },
            |e| *e == RecvTimeoutError::Timeout,
        );
        let pci = match pci {
            Ok(Err(PciNotSaved::Ended)) | Err(RecvTimeoutError::Disconnected) => {
                return Err(SaveError::Canceled);
            }
            Ok(result) => result.map_err(SaveError::Pci)?,
            Err(RecvTimeoutError::Timeout) => {
                return Err(OperationError::TimedOut(LateAnswer::ControlThread).into());
            }
        };
        // The last question, so that the VM does not wait for the other process if something else fails.
        let variables = source.firmware.as_ref().map(|firmware| {
            let variables = firmware.variables_state(|| vm.limit.is_canceled());
            variables.map_err(|e| match e {
                VariablesNotSaved::Ended => SaveError::Canceled,
                VariablesNotSaved::OtherPhase => SaveError::VariablesPhase,
            })
        });
        let variables = variables.transpose()?.flatten();
        let contents = Contents {
            saved_by: SavedBy::this_program(),
            configuration: Configuration {
                topology: source.topology,
                vcpus: source.vcpus.clone(),
                addresses: source.vm.address_map().clone(),
                devices: pci.devices,
                identity: source.identity.clone(),
            },
            vcpus: states.into_iter().map(StateAtClocks::into_state).collect(),
            clocks: clocks.state,
            ioapic,
            rtc: source.clock.state(),
            power: source.power.state(),
            serial: source.serial.state(),
            pci: pci.state,
            firmware: source.firmware.as_ref().map(AttachedFirmware::state),
            variables,
        };
        let state = SavedState {
            id: SavedId::random().map_err(SaveError::Id)?,
            machine: source.machine,
            contents,
        };
        Ok(VmWithState {
            vm,
            stopped,
            state,
            corrected_inputs,
        })
    }
}

impl<'a> VmWithState<'a> {
    /// Writes the state and then the RAM, and waits until both are on the disk (step 8 of S-L1).
    ///
    /// There is no limit for the time. While the RAM is written, canceling this has an effect
    /// after 1 MiB, or as soon as the disk has answered.
    pub fn write(
        self,
        files: &SaveFiles<'_>,
        progress: &Progress,
    ) -> Result<WrittenVm<'a>, SaveError> {
        let Self {
            vm,
            stopped,
            state,
            corrected_inputs,
        } = self;
        let is_canceled = || vm.limit.is_canceled();
        if is_canceled() {
            return Err(SaveError::Canceled);
        }
        // First, because this can still find a mistake in the state, and the RAM can take minutes.
        state.write_to(files.state).map_err(SaveError::State)?;
        let begin = Instant::now();
        let ram = write_ram(
            &vm.source.vm.ram(),
            state.id,
            files.ram,
            &is_canceled,
            &|done| progress.set(done),
        );
        ram.map_err(|e| match e {
            RamFileError::Canceled => SaveError::Canceled,
            e => SaveError::Ram(e),
        })?;
        let Contents {
            vcpus, clocks, pci, ..
        } = &state.contents;
        let ids = |discarded: fn(&crate::vcpu_state::VcpuState) -> bool| {
            let vcpus = vcpus.iter().filter(|vcpu| discarded(vcpu));
            vcpus.map(|vcpu| vcpu.id).collect()
        };
        let saved = Saved {
            id: state.id,
            moment: SavedMoment::default(),
            discarded_smis: ids(|vcpu| vcpu.discarded_smi),
            discarded_shadows: ids(|vcpu| vcpu.discarded_shadow),
            corrected_inputs,
            had_common_clock: clocks.was_common,
            clock_error: Duration::from_nanos(clocks.error),
            disks_not_flushed: disks_not_flushed(pci),
            disks_partly_recorded: disks_partly_recorded(pci),
            times: SaveTimes {
                pause: Duration::ZERO,
                state: begin.duration_since(vm.since),
                ram: begin.elapsed(),
            },
        };
        Ok(WrittenVm {
            source: vm.source,
            stopped,
            saved,
        })
    }
}

/// The slots of the disks that had an error during a flush.
fn disks_not_flushed(pci: &PciState) -> Vec<PciSlot> {
    let has_error = |function: &&PciFunctionState| {
        matches!(
            &function.device,
            DeviceState::Virtio(VirtioState {
                backend: BackendState::Disk(DiskState {
                    flush_error: Some(_),
                    ..
                }),
                ..
            })
        )
    };
    let functions = pci.functions.iter().filter(has_error);
    functions.map(|function| function.slot).collect()
}

fn disks_partly_recorded(pci: &PciState) -> Vec<PartlyRecorded> {
    let content = |function: &PciFunctionState| match &function.device {
        DeviceState::Virtio(VirtioState {
            backend: BackendState::Disk(disk),
            ..
        }) => {
            let (slot, content) = (function.slot, disk.content.recorded());
            (!content.is_complete()).then_some(PartlyRecorded { slot, content })
        }
        _ => None,
    };
    pci.functions.iter().filter_map(content).collect()
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::MetadataExt;

    use super::*;

    /// The numbers come from the files. The roots of these file systems have the same inode number.
    #[test]
    fn files_of_two_devices_can_have_one_inode_number() {
        let [Ok(state), Ok(ram)] = ["/proc", "/sys"].map(File::open) else {
            println!("NOT TESTED, this environment lacks one of them");
            return;
        };
        let inode = |file: &File| file.metadata().unwrap().ino();
        if inode(&state) != inode(&ram) {
            println!("NOT TESTED, the inode numbers differ");
            return;
        }
        let files = SaveFiles {
            state: &state,
            ram: &ram,
        };
        files.check().unwrap();
    }
}
