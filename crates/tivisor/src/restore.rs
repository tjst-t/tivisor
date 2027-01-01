//! The steps that create a VM from saved data (S-L2, D-6).
//!
//! There are three stages. [`PreparedVm::new`] does everything that can take long, and finds out
//! what is wrong with the data or missing on this host. [`PreparedVm::commit`] sets the clocks and
//! all that depends on them, so it belongs right before the start. [`CommittedVm::start`] lets the
//! devices and then the vCPUs run. The guest executes nothing before that, and nothing at all if a
//! step fails.
//!
//! ```
//! use tivisor::host::Host;
//! use tivisor::restore::{PreparedVm, RestoreConfig, RunningVm, VmNotRestored};
//! use tivisor::saved::SavedState;
//!
//! fn restore(
//!     host: &Host,
//!     state: SavedState,
//!     config: RestoreConfig<'_>,
//! ) -> Result<RunningVm, VmNotRestored> {
//!     PreparedVm::new(host, state, config, &|| false)?.commit()?.start()
//! }
//! ```
//!
//! [`PreparedVm::commit`] consists of steps that take away the result of the step before. So none
//! of them can be forgotten, done twice or done too early:
//!
//! ```
//! use tivisor::restore::{CommittedVm, PreparedVm, VmNotRestored};
//!
//! fn commit(vm: PreparedVm) -> Result<CommittedVm, VmNotRestored> {
//!     vm.set_clocks()?.restore_vcpus()?.restore_fixed_devices()?.restore_interrupts()?.attach_pci()
//! }
//! ```
//!
//! The timers of the LAPICs begin to count when they are written, and KVM calculates their ends
//! from the clocks:
//!
//! ```compile_fail,E0599
//! # use tivisor::restore::{PreparedVm, VmNotRestored, VmWithVcpus};
//! fn without_clocks(vm: PreparedVm) -> Result<VmWithVcpus, VmNotRestored> {
//!     vm.restore_vcpus()
//! }
//! ```
//!
//! The IOAPIC can send an interrupt at once. The LAPICs would lose it if they were written later:
//!
//! ```compile_fail,E0599
//! # use tivisor::restore::{TimedVm, VmNotRestored, VmWithInterrupts};
//! fn without_vcpus(vm: TimedVm) -> Result<VmWithInterrupts, VmNotRestored> {
//!     vm.restore_interrupts()
//! }
//! ```
//!
//! A line that becomes active after the IOAPIC has its state is a new interrupt for the guest,
//! which had it before:
//!
//! ```compile_fail,E0599
//! # use tivisor::restore::{VmNotRestored, VmWithInterrupts, VmWithVcpus};
//! fn without_lines(vm: VmWithVcpus) -> Result<VmWithInterrupts, VmNotRestored> {
//!     vm.restore_interrupts()
//! }
//! ```
//!
//! The host registers the PCI devices and their interrupts last:
//!
//! ```compile_fail,E0599
//! # use tivisor::restore::{CommittedVm, VmNotRestored, VmWithLines};
//! fn without_ioapic(vm: VmWithLines) -> Result<CommittedVm, VmNotRestored> {
//!     vm.attach_pci()
//! }
//! ```
//!
//! Only a complete VM can start:
//!
//! ```compile_fail,E0599
//! # use tivisor::restore::{PreparedVm, RunningVm, VmNotRestored};
//! fn too_early(vm: PreparedVm) -> Result<RunningVm, VmNotRestored> {
//!     vm.start()
//! }
//! ```
//!
//! ```compile_fail,E0599
//! # use tivisor::restore::{RunningVm, VmNotRestored, VmWithInterrupts};
//! fn without_pci(vm: VmWithInterrupts) -> Result<RunningVm, VmNotRestored> {
//!     vm.start()
//! }
//! ```
//!
//! Nothing can be done with a result twice:
//!
//! ```compile_fail,E0382
//! # use tivisor::restore::{PreparedVm, VmNotRestored};
//! fn twice(vm: PreparedVm) -> Result<(), VmNotRestored> {
//!     vm.commit()?;
//!     vm.commit()?;
//!     Ok(())
//! }
//! ```

use std::error::Error;
use std::fmt;
use std::fs::File;
use std::io::{self, Write};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use crate::bus::{BusEditor, BusError, DeviceBus};
use crate::clock::{Advance, ClockError, ClockState, ClockStatus, GuestTime, TscFrequency};
use crate::control::{Control, ControlHandle, Event, Limits};
use crate::device_state::InvalidState;
use crate::devices::{RestoredDevices, kinds};
use crate::firmware::{AttachedFirmware, Firmware, OtherFirmware};
use crate::host::Host;
use crate::interrupts::{IoapicState, IoapicStateError, StoppedInterrupts};
use crate::machine::DeviceError;
use crate::pci::PciSlot;
use crate::pci::{PciNotRestored, PciRoot, RestoredPci};
use crate::pci_state::PartlyRecorded;
use crate::power::{PowerManagement, PowerState};
use crate::rtc::{Rtc, RtcState};
use crate::save::{SerialPort, Source};
use crate::saved::{
    Configuration, Contents, DeviceSlot, MachineVersion, RamFileError, SavedBy, SavedId,
    SavedState, read_ram,
};
use crate::serial::{self, Serial, SerialState};
use crate::stop_time::StopTime;
use crate::uefi_variables::Variables;
use crate::vcpu::Vcpu;
use crate::vcpu_state::{
    PreparedVcpus, RestoreError as VcpusNotRestored, RestoredVcpus, StateAtClocks, TimedVcpus,
};
use crate::vcpu_threads::VcpuThreads;
use crate::vm::{RamAllocation, RamStatus, Vm, VmBuilder, VmError};
use crate::vmgenid::{self, GenerationId, OnRestore};

/// Adds the devices that not every VM has, as [`AddDevices`](crate::machine::AddDevices).
pub type AddSavedDevices<'a> =
    &'a mut dyn FnMut(&Vm, &mut PciRoot, &mut BusEditor) -> Result<(), DeviceError>;

/// What a restore needs besides the [`SavedState`].
///
/// **Only one VM may continue from the same saved data.** The data can be restored again after a
/// failure, or if the last VM has ended and nobody has seen what it did. But two VMs that have run
/// would use the same keys, IDs and addresses of the network, and both would write to the same
/// disks. TiVisor cannot find that out. The guest learns from [`Self::generation_id`] that there can
/// be copies of it, but Linux only replaces the seed of its random numbers then.
pub struct RestoreConfig<'a> {
    /// The file with the RAM, which was saved with the state.
    ///
    /// Nobody may change it until [`PreparedVm::new`] has returned. The content of the RAM is not
    /// checked, so the guest would continue with whatever is there. The file is not used later.
    pub ram: &'a File,
    /// How the RAM is allocated.
    pub ram_allocation: RamAllocation,
    /// The largest RAM that this VM may have, in bytes. The size is in the saved data, which nobody
    /// has to trust, and the host needs memory for its management even if the guest never uses it.
    pub max_ram: u64,
    /// Whether the guest learns that it continues from an earlier state (S-L6).
    pub generation_id: OnRestore,
    /// Whether the guest continues with the time of the save or with the real time.
    pub time: GuestTime,
    /// Receives what the guest sends to COM1, under the conditions of [`Serial`].
    pub serial: Box<dyn Write + Send>,
    /// The connection to the process that keeps the UEFI variables, if there was one when the VM was
    /// saved. That process must have got the saved ones already
    /// ([`VariablesState::to_load`](crate::saved::VariablesState::to_load)), and has to use them before
    /// the VM starts.
    pub variables: Option<Variables>,
    /// Adds the same devices to the same places as before. They get their state later, and must
    /// not write to RAM.
    pub add_devices: AddSavedDevices<'a>,
}

impl fmt::Debug for RestoreConfig<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RestoreConfig")
            .field("ram_allocation", &self.ram_allocation)
            .field("max_ram", &self.max_ram)
            .field("generation_id", &self.generation_id)
            .field("time", &self.time)
            .field("variables", &self.variables)
            .finish_non_exhaustive()
    }
}

/// Why a VM was not restored. Its guest has not executed anything, and nothing of it is left. The
/// saved data can be used again, for example on another host.
#[derive(Debug)]
#[non_exhaustive]
pub enum VmNotRestored {
    /// The VM has more RAM than [`RestoreConfig::max_ram`].
    TooMuchRam {
        /// The size in the saved data.
        saved: u64,
        /// The limit.
        max: u64,
    },
    /// KVM refused something, or this host cannot provide what the VM had.
    Vm(VmError),
    /// Whoever wanted the VM has canceled it.
    Canceled,
    /// [`Machine::before_continuing`](crate::machine::Machine::before_continuing) has refused it, for
    /// this reason.
    Refused(String),
    /// The host has no random numbers for a new VM Generation ID.
    Random(io::Error),
    /// [`OnRestore::Set`] has the value that the saved RAM has already, so the guest would not
    /// notice that it was restored.
    SameGenerationId(GenerationId),
    /// The RAM could not be read.
    Ram(RamFileError),
    /// The clocks could not be set, or the guest cannot have the frequency of its TSC here.
    Clocks(ClockError),
    /// The state of a vCPU could not be restored.
    Vcpus(VcpusNotRestored),
    /// A device could not be created.
    AddDevice(DeviceError),
    /// Two devices use the same addresses.
    Bus(BusError),
    /// The device in this PCI slot is not of the kind that was saved. One of them can be missing.
    OtherDevice {
        /// The slot.
        slot: PciSlot,
    },
    /// The firmware would read something else than the one of the saved VM. This happens if this
    /// version of TiVisor describes the VM in another way than the one that saved it.
    OtherFirmwareItem {
        /// The name of the first item that differs.
        item: String,
    },
    /// The UEFI variables of the saved VM were kept by another process and [`RestoreConfig::variables`]
    /// is missing, or the other way round.
    OtherVariables,
    /// The state of a device that every VM has is not possible.
    Device(InvalidState),
    /// The state of the IOAPIC could not be restored.
    Interrupts(IoapicStateError),
    /// The state of a PCI device could not be restored.
    Pci(PciNotRestored),
}

impl fmt::Display for VmNotRestored {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooMuchRam { saved, max } => {
                write!(
                    f,
                    "the saved VM has {saved} bytes of RAM, but only {max} are allowed"
                )
            }
            Self::Vm(e) => e.fmt(f),
            Self::Canceled => write!(f, "the restore was canceled"),
            Self::Refused(reason) => reason.fmt(f),
            Self::Random(e) => write!(f, "cannot create a VM Generation ID: {e}"),
            Self::SameGenerationId(id) => write!(
                f,
                "the saved VM already has the VM Generation ID {id}, so the guest would not notice \
                 that it was restored"
            ),
            Self::Ram(e) => e.fmt(f),
            Self::Clocks(e) => e.fmt(f),
            Self::Vcpus(e) => e.fmt(f),
            Self::AddDevice(e) => write!(f, "cannot add a device: {e}"),
            Self::Bus(e) => e.fmt(f),
            Self::OtherDevice { slot } => {
                write!(
                    f,
                    "the saved VM had another device in PCI slot {slot}, or none"
                )
            }
            Self::OtherFirmwareItem { item } => write!(
                f,
                "this version of TiVisor describes the VM to its firmware in another way than when \
                 it was saved ({item})"
            ),
            Self::OtherVariables => write!(
                f,
                "either the saved VM or this one has a process that keeps its UEFI variables, but not \
                 both"
            ),
            Self::Device(e) => e.fmt(f),
            Self::Interrupts(e) => e.fmt(f),
            Self::Pci(e) => e.fmt(f),
        }
    }
}

impl Error for VmNotRestored {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::TooMuchRam { .. }
            | Self::Canceled
            | Self::Refused(_)
            | Self::SameGenerationId(_)
            | Self::OtherDevice { .. }
            | Self::OtherFirmwareItem { .. }
            | Self::OtherVariables => None,
            Self::Vm(e) => Some(e),
            Self::Random(e) => Some(e),
            Self::Ram(e) => Some(e),
            Self::Clocks(e) => Some(e),
            Self::Vcpus(e) => Some(e),
            Self::AddDevice(e) => Some(&**e),
            Self::Bus(e) => Some(e),
            Self::Device(e) => Some(e),
            Self::Interrupts(e) => Some(e),
            Self::Pci(e) => Some(e),
        }
    }
}

impl From<VmError> for VmNotRestored {
    fn from(e: VmError) -> Self {
        Self::Vm(e)
    }
}

impl From<RamFileError> for VmNotRestored {
    fn from(e: RamFileError) -> Self {
        match e {
            RamFileError::Canceled => Self::Canceled,
            e => Self::Ram(e),
        }
    }
}

impl From<ClockError> for VmNotRestored {
    fn from(e: ClockError) -> Self {
        Self::Clocks(e)
    }
}

impl From<VcpusNotRestored> for VmNotRestored {
    fn from(e: VcpusNotRestored) -> Self {
        Self::Vcpus(e)
    }
}

impl From<BusError> for VmNotRestored {
    fn from(e: BusError) -> Self {
        Self::Bus(e)
    }
}

impl From<InvalidState> for VmNotRestored {
    fn from(e: InvalidState) -> Self {
        Self::Device(e)
    }
}

impl From<IoapicStateError> for VmNotRestored {
    fn from(e: IoapicStateError) -> Self {
        Self::Interrupts(e)
    }
}

impl From<PciNotRestored> for VmNotRestored {
    fn from(e: PciNotRestored) -> Self {
        Self::Pci(e)
    }
}

/// What a successful restore tells for the log.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Restored {
    /// The ID of the saved data.
    pub id: SavedId,
    /// The VM Generation ID, also if it is the one of the save.
    pub generation_id: GenerationId,
    /// Which 2 MiB pages the RAM had when it was allocated.
    pub ram: RamStatus,
    /// The frequency of the TSC here, and the one that the guest expects.
    pub tsc_frequency: TscFrequency,
    /// Whether the vCPUs share one clock. KVM can change its mind when they run
    /// ([`Event::ClockNotShared`]).
    pub clock: ClockStatus,
    /// How long the guest had been stopped before the save.
    pub stopped: Duration,
    /// By how much all clocks were advanced, in the real time. It is 0 without [`GuestTime::Real`].
    /// The guest itself can count a little more or less with kvmclock, as it does while it runs
    /// (S-T3).
    pub advanced: Duration,
    /// How long it took from the decision about [`Self::advanced`] until kvmclock was set, or a
    /// little more. All clocks and timers of the guest are behind the real time by this, unless the
    /// real time was before the save ([`Event::RealTimeWentBack`]). It is 0 without
    /// [`GuestTime::Real`].
    pub advance_delay: Duration,
    /// How far the kvmclock, the TSC and the PM timer can be from the same moment, because the
    /// restore cannot read the clocks of the host at once. If this is more than 10 us, for example
    /// on a busy host, the restore reads them again, and fails after many attempts. The error of
    /// the save ([`ClockState::error`](crate::clock::ClockState::error)) comes on top. Without a
    /// common clock ([`Event::ClockNotShared`]), the vCPUs can also differ from each other by more.
    pub clock_error: Duration,
    /// The disks that were not compared completely with the saved data, because these lack something
    /// ([`Saved::disks_partly_recorded`](crate::save::Saved::disks_partly_recorded)).
    pub disks_partly_compared: Vec<PartlyRecorded>,
    /// The vCPUs that get an interrupt of their timer at once, although it may not have been due.
    pub timer_interrupts_added: Vec<u32>,
    /// The MSRs that KVM has here and the saved data lack, each with the ID of its vCPU. They have
    /// their initial values. [`Event::MsrsNotSaved`] has them too.
    pub missing_msrs: Vec<(u32, u32)>,
    /// The MSRs that the saved data have and KVM lacks here, each with the ID of its vCPU. Their
    /// values were 0, and the guest does not notice. [`Event::MsrsLeftOut`] has them too.
    pub msrs_left_out: Vec<(u32, u32)>,
}

/// What all steps have in common.
struct Common {
    /// Until the vCPUs run, nothing may send interrupts again.
    interrupts: StoppedInterrupts,
    vm: Arc<Vm>,
    /// Both are for another save.
    machine: MachineVersion,
    configuration: Configuration,
    bus: DeviceBus,
    rtc: Arc<Rtc>,
    power: Arc<PowerManagement>,
    serial: Arc<SerialPort>,
    firmware: Option<AttachedFirmware>,
    generation_id: GenerationId,
    /// The guest has to look at it again.
    has_new_id: bool,
    ioapic_state: IoapicState,
    rtc_state: RtcState,
    power_state: PowerState,
    serial_state: SerialState,
}

/// A VM that has everything that does not depend on the time. It can wait as long as it wants,
/// because its clocks do not go yet.
#[must_use]
pub struct PreparedVm {
    common: Common,
    id: SavedId,
    tsc_frequency: TscFrequency,
    vcpus: PreparedVcpus,
    clocks: ClockState,
    time: GuestTime,
    pci: RestoredPci,
    editor: BusEditor,
}

/// The clocks go on from the moment of the save, or from now ([`GuestTime`]).
#[must_use]
pub struct TimedVm {
    common: Common,
    id: SavedId,
    tsc_frequency: TscFrequency,
    disks_partly_compared: Vec<PartlyRecorded>,
    advance: Advance,
    /// [`Restored::advance_delay`].
    advance_delay: Duration,
    /// [`Restored::stopped`].
    stopped: Duration,
    /// Since when the clocks go again, or a little earlier.
    since: Instant,
    vcpus: TimedVcpus,
    pci: RestoredPci,
    editor: BusEditor,
}

/// The vCPUs have their whole state.
#[must_use]
pub struct VmWithVcpus {
    common: Common,
    restored: Restored,
    /// [`Advance::behind`].
    behind: Option<Duration>,
    stop_time: StopTime,
    vcpus: RestoredVcpus,
    pci: RestoredPci,
    editor: BusEditor,
}

/// The devices with a line to the IOAPIC have set it.
#[must_use]
pub struct VmWithLines(VmWithVcpus);

/// The IOAPIC works.
#[must_use]
pub struct VmWithInterrupts(VmWithVcpus);

/// A VM that is as it was when it was saved. Its clocks go, so it should start soon.
#[must_use = "the VM does not run until `start` is called"]
pub struct CommittedVm {
    common: Common,
    restored: Restored,
    /// [`Advance::behind`].
    behind: Option<Duration>,
    stop_time: StopTime,
    vcpus: Vec<Vcpu>,
    handle: ControlHandle,
    control: Control,
    devices: RestoredDevices,
}

/// A restored VM whose vCPUs run.
#[non_exhaustive]
pub struct RunningVm {
    /// The threads of the vCPUs.
    pub vcpus: VcpuThreads,
    /// The caller has to call [`Control::run`] now, because a vCPU that asks for a change waits for
    /// it. [`Control::on_event`] comes before that.
    pub control: Control,
    /// The VM.
    pub vm: Arc<Vm>,
    /// The power button.
    pub power: Arc<PowerManagement>,
    /// For the log.
    pub restored: Restored,
}

macro_rules! hide_content {
    ($($name:ident),+) => {
        $(impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                // The rest contains secrets of the guest.
                f.debug_struct(stringify!($name)).finish_non_exhaustive()
            }
        })+
    };
}

hide_content!(
    PreparedVm,
    TimedVm,
    VmWithVcpus,
    VmWithLines,
    VmWithInterrupts,
    CommittedVm,
    RunningVm
);

/// The first slot whose device differs.
fn other_device(saved: &[DeviceSlot], vm: &[DeviceSlot]) -> Option<PciSlot> {
    let lacks = |list: &[DeviceSlot], device: &&DeviceSlot| !list.contains(device);
    let mut different = saved.iter().filter(|d| lacks(vm, d));
    let mut added = vm.iter().filter(|d| lacks(saved, d));
    let slots = [different.next(), added.next()];
    slots.into_iter().flatten().map(|device| device.slot).min()
}

impl PreparedVm {
    /// Creates the VM and restores what does not depend on its clocks: the RAM, the registers of
    /// the vCPUs, and the PCI devices, which do nothing yet (steps 1 to 4 of S-L2). `state` can
    /// come from anywhere: this checks whatever [`SavedState::read_from`] could not.
    ///
    /// Reading the RAM can take long. This gives up with [`VmNotRestored::Canceled`] when `canceled`
    /// returns true, which it asks again and again until the RAM is complete.
    ///
    /// The VM that was saved may still run, for example if a migration has not finished. Nothing
    /// here changes what both could share, such as a disk.
    pub fn new(
        host: &Host,
        state: SavedState,
        config: RestoreConfig<'_>,
        canceled: &dyn Fn() -> bool,
    ) -> Result<Self, VmNotRestored> {
        // Names all fields, so that none can be forgotten.
        // If the state contradicts itself, the layout has no place for the image, or the image is
        // missing there.
        let firmware = Firmware::of_saved(&state.contents, config.variables);
        let firmware = firmware.map_err(|OtherFirmware| VmNotRestored::OtherVariables)?;
        let SavedState {
            id,
            machine,
            contents:
                Contents {
                    // Only for people.
                    saved_by: _,
                    configuration,
                    vcpus,
                    clocks,
                    ioapic: ioapic_state,
                    rtc: rtc_state,
                    power: power_state,
                    serial: serial_state,
                    pci,
                    firmware: firmware_state,
                    variables: variables_state,
                },
        } = state;
        // Another machine may need other devices below.
        match machine {
            MachineVersion::DirectBoot3
            | MachineVersion::Uefi1
            | MachineVersion::UefiVariables1 => {}
        }
        let image = firmware
            .as_ref()
            .map_or(&[][..], |firmware| &firmware.image);
        let map = &configuration.addresses;
        let ram = configuration.ram();
        if ram > config.max_ram {
            return Err(VmNotRestored::TooMuchRam {
                saved: ram,
                max: config.max_ram,
            });
        }

        // `set_clocks` decides again, because the VM can wait. This finds out before the RAM is read.
        clocks.advance(config.time)?;

        let mut builder = VmBuilder::to_restore(
            host,
            &configuration,
            config.ram_allocation,
            image,
            |ram, allocation| -> Result<_, VmNotRestored> {
                Ok(read_ram(ram, allocation, id, config.ram, canceled)?)
            },
        )?;
        let tsc_frequency = builder.set_tsc_khz(clocks.tsc_khz)?;
        let vm = Arc::new(builder.build());
        // The RAM has the old one. Nobody can use the new one again after a failure, because
        // another attempt comes here too.
        let new_id = match config.generation_id {
            OnRestore::New => Some(GenerationId::random().map_err(VmNotRestored::Random)?),
            OnRestore::Set(id) if vmgenid::get(&vm)? == id => {
                return Err(VmNotRestored::SameGenerationId(id));
            }
            OnRestore::Set(id) => Some(id),
            OnRestore::Keep => None,
        };
        if let Some(id) = new_id {
            vmgenid::set(&vm, id)?;
        }
        let generation_id = vmgenid::get(&vm)?;
        let new = vm.create_saved_vcpus(&configuration.vcpus)?;
        // Before the vCPUs get their states. The tables contain parts of the CPUID, and those can
        // depend on the state.
        let items = firmware.as_ref().map(|firmware| {
            let ports = configuration.hotplug_ports();
            AttachedFirmware::items(firmware, &configuration.identity, &vm, new.vcpus(), &ports)
        });
        let items = items.transpose()?;
        let vcpus = new.prepare(vcpus)?;

        let interrupts = vm.interrupts().stop();
        let (bus, mut editor) = DeviceBus::new(map.clone());
        vm.interrupts().attach(&mut editor)?;
        let power = PowerManagement::attach(vm.interrupts(), &mut editor)?;
        // The state has the difference to the clock of the host.
        let rtc = Rtc::attach(&mut editor, 0)?;
        let line = vm.interrupts().line(serial::COM1_IRQ);
        let serial = Arc::new(Serial::new(config.serial, line));
        editor.add_ports(
            serial::COM1,
            serial::PORTS,
            Arc::<SerialPort>::clone(&serial),
        )?;
        let mut root = PciRoot::new();
        let firmware = firmware.zip(items).map(|(firmware, items)| {
            AttachedFirmware::add_bridge(&mut root);
            AttachedFirmware::new(firmware, items, &vm, &mut editor)
        });
        let firmware = firmware.transpose()?;
        if let (Some(firmware), Some(state)) = (&firmware, &firmware_state) {
            firmware.set_state(state, variables_state.as_ref())?;
        }
        (config.add_devices)(&vm, &mut root, &mut editor).map_err(VmNotRestored::AddDevice)?;
        if let Some(slot) = other_device(&configuration.devices, &kinds(&root.list())) {
            return Err(VmNotRestored::OtherDevice { slot });
        }
        // Before the power management gets its state, which has the event of these ports.
        root.connect_events(&editor);
        let pci = root.restore(map, &pci)?;
        Ok(Self {
            common: Common {
                interrupts,
                vm,
                machine,
                configuration,
                bus,
                rtc,
                power,
                serial,
                firmware,
                generation_id,
                has_new_id: new_id.is_some(),
                ioapic_state,
                rtc_state,
                power_state,
                serial_state,
            },
            id,
            tsc_frequency,
            vcpus,
            clocks,
            time: config.time,
            pci,
            editor,
        })
    }

    /// The VM.
    pub(crate) fn vm(&self) -> &Vm {
        &self.common.vm
    }

    /// The VM Generation ID, and whether it is another one than at the save.
    pub(crate) fn generation_id(&self) -> (GenerationId, bool) {
        (self.common.generation_id, self.common.has_new_id)
    }

    /// Restores everything else (steps 5 to 11 of S-L2). The clocks go on from here, so the VM
    /// should start soon.
    pub fn commit(self) -> Result<CommittedVm, VmNotRestored> {
        self.set_clocks()?
            .restore_vcpus()?
            .restore_fixed_devices()?
            .restore_interrupts()?
            .attach_pci()
    }

    /// Compares the disks with the saved data (S-J9), and then sets the clocks as
    /// [`RestoreConfig::time`] says (step 5 of S-L2, D-7).
    ///
    /// With [`GuestTime::Real`], the time since the save ends here. If it is too long now, this
    /// fails before anything has changed.
    pub fn set_clocks(self) -> Result<TimedVm, VmNotRestored> {
        let Self {
            common,
            id,
            tsc_frequency,
            vcpus,
            clocks,
            time,
            pci,
            editor,
        } = self;
        // First, because it can take long. The guest would be behind the real time by that.
        let disks_partly_compared = pci.check_content()?;
        // Only once, and as late as possible.
        let decided = Instant::now();
        let advance = clocks.advance(time)?;
        let vcpus = vcpus.set_clocks(&clocks, advance.time)?;
        let advance_delay = match time {
            GuestTime::Saved => Duration::ZERO,
            GuestTime::Real { .. } => vcpus.clocks_set_at().duration_since(decided),
        };
        Ok(TimedVm {
            common,
            id,
            tsc_frequency,
            disks_partly_compared,
            advance,
            advance_delay,
            stopped: clocks.stopped(),
            since: decided,
            vcpus,
            pci,
            editor,
        })
    }
}

impl TimedVm {
    /// Restores the rest of the vCPUs, and compares all of their state (steps 6 to 9 of S-L2).
    pub fn restore_vcpus(self) -> Result<VmWithVcpus, VmNotRestored> {
        let Self {
            common,
            id,
            tsc_frequency,
            disks_partly_compared,
            advance: Advance { time, behind },
            advance_delay,
            stopped,
            since,
            vcpus,
            pci,
            editor,
        } = self;
        let (clock, clock_error) = (vcpus.clock_status(), vcpus.clock_error());
        let vcpus = vcpus.finish()?;
        Ok(VmWithVcpus {
            restored: Restored {
                id,
                generation_id: common.generation_id,
                ram: common.vm.ram_status().clone(),
                tsc_frequency,
                clock,
                stopped,
                advanced: time,
                advance_delay,
                clock_error,
                disks_partly_compared,
                timer_interrupts_added: vcpus.timer_interrupts_added.clone(),
                missing_msrs: vcpus.missing_msrs.clone(),
                msrs_left_out: vcpus.msrs_left_out.clone(),
            },
            behind,
            stop_time: StopTime::restored(stopped.saturating_add(time), since),
            common,
            vcpus,
            pci,
            editor,
        })
    }
}

impl VmWithVcpus {
    /// Restores the devices at fixed addresses, which sets their lines (the first part of step 10
    /// of S-L2). All inputs of the new IOAPIC are masked, so the guest gets no interrupt.
    pub fn restore_fixed_devices(self) -> Result<VmWithLines, VmNotRestored> {
        let Common {
            rtc,
            power,
            serial,
            rtc_state,
            power_state,
            serial_state,
            ..
        } = &self.common;
        rtc.set_state(rtc_state)?;
        power.set_state(power_state)?;
        serial.set_state(serial_state)?;
        Ok(VmWithLines(self))
    }
}

impl VmWithLines {
    /// Restores the IOAPIC with its routes (steps 10 and 11 of S-L2). This can send interrupts
    /// that were due.
    pub fn restore_interrupts(self) -> Result<VmWithInterrupts, VmNotRestored> {
        let Self(vm) = self;
        let Common {
            interrupts,
            ioapic_state,
            ..
        } = &vm.common;
        interrupts.restore(ioapic_state, &vm.vcpus)?;
        Ok(VmWithInterrupts(vm))
    }
}

impl VmWithInterrupts {
    /// Connects the PCI devices to the guest and to the host (the last part of step 11 of S-L2).
    /// They have their state since [`PreparedVm::new`], and do nothing yet.
    pub fn attach_pci(self) -> Result<CommittedVm, VmNotRestored> {
        self.attach_pci_with(|| Limits::new(Box::new(|_, _| {})))
    }

    /// As [`Self::attach_pci`], for a VM whose resets keep the limits. They are only taken if
    /// nothing else can fail.
    pub(crate) fn attach_pci_with(
        self,
        limits: impl FnOnce() -> Limits,
    ) -> Result<CommittedVm, VmNotRestored> {
        let Self(VmWithVcpus {
            common,
            restored,
            behind,
            stop_time,
            vcpus,
            pci,
            editor,
        }) = self;
        let bus = pci.attach(editor)?;
        let (handle, control, devices) = Control::restored_with_limits(bus, limits());
        Ok(CommittedVm {
            common,
            restored,
            behind,
            stop_time,
            vcpus: vcpus.vcpus,
            handle,
            control,
            devices,
        })
    }
}

/// What still waits when the threads of the vCPUs exist.
pub(crate) struct WaitingDevices {
    /// If the VM has a new VM Generation ID.
    power: Option<Arc<PowerManagement>>,
    devices: RestoredDevices,
    interrupts: StoppedInterrupts,
}

impl WaitingDevices {
    /// Tells the guest about its new VM Generation ID, and lets the devices run (step 12 of S-L2).
    /// The vCPUs come next. `control` has to be the one of the same VM.
    pub(crate) fn resume(self, control: &Control) {
        // Not earlier: the state of the power management and the IOAPIC would replace it.
        if let Some(power) = &self.power {
            vmgenid::notify(power);
        }
        let resumed = self.devices.resume(control);
        resumed.expect("both belong to this VM");
        // Not earlier, so that nothing but the devices sends interrupts until now. Without a vCPU
        // that runs, it would do no harm.
        drop(self.interrupts);
    }
}

/// A restored VM whose vCPUs have threads, but do not run yet. Nothing can fail any more.
pub(crate) struct ReadyVm {
    pub(crate) vcpus: VcpuThreads,
    pub(crate) control: Control,
    pub(crate) waiting: WaitingDevices,
    /// For another save.
    pub(crate) source: Source,
    pub(crate) restored: Restored,
}

impl CommittedVm {
    /// For the log.
    pub fn restored(&self) -> &Restored {
        &self.restored
    }

    /// Lets the devices and then the vCPUs run (steps 12 and 13 of S-L2). Each vCPU first learns
    /// that it was paused.
    ///
    /// The devices look at their queues and send interrupts, because some can have been lost with
    /// the old VM. If this fails, nothing of that has happened.
    pub fn start(self) -> Result<RunningVm, VmNotRestored> {
        let ready = self.create_threads().map_err(|(e, _)| e)?;
        ready.waiting.resume(&ready.control);
        ready.vcpus.handle().run();
        Ok(RunningVm {
            vcpus: ready.vcpus,
            control: ready.control,
            vm: ready.source.vm,
            power: ready.source.power,
            restored: ready.restored,
        })
    }

    /// Everything of [`Self::start`] that can fail, without an effect on the guest or on anything
    /// outside the VM. An error comes with the limits, which belong to the machine.
    pub(crate) fn create_threads(self) -> Result<ReadyVm, (VmNotRestored, Box<Limits>)> {
        let Self {
            common,
            restored,
            behind,
            stop_time,
            mut vcpus,
            handle,
            mut control,
            devices,
        } = self;
        let Common {
            interrupts,
            vm,
            machine,
            configuration,
            bus,
            rtc,
            power,
            serial,
            firmware,
            has_new_id,
            ..
        } = common;
        let waiting_power = has_new_id.then(|| Arc::clone(&power));
        let source = Source {
            vm: Arc::clone(&vm),
            machine,
            topology: configuration.topology,
            identity: configuration.identity,
            vcpus: configuration.vcpus,
            clock: rtc,
            power,
            serial,
            firmware,
            devices: control.devices(),
            control: handle.downgrade(),
        };
        // The next run reports an error. It does not end the VM (S-T4).
        vcpus.iter_mut().for_each(Vcpu::announce_pause);
        let vcpus = match VcpuThreads::continued(vcpus, Arc::new(bus), handle.clone(), stop_time) {
            Ok(vcpus) => vcpus,
            Err(e) => return Err((e.into(), Box::new(control.into_limits()))),
        };
        if let Some(by) = behind {
            handle.send_event(Event::RealTimeWentBack { by });
        }
        if !restored.missing_msrs.is_empty() {
            handle.send_event(Event::MsrsNotSaved {
                msrs: restored.missing_msrs.clone(),
            });
        }
        if !restored.msrs_left_out.is_empty() {
            handle.send_event(Event::MsrsLeftOut {
                msrs: restored.msrs_left_out.clone(),
            });
        }
        let (keep_alive, clock) = (vm.keep_alive(), restored.clock);
        // If KVM does not answer, its last answer counts.
        control.check_clock_later(move || clock.again(&keep_alive).unwrap_or(clock));
        Ok(ReadyVm {
            vcpus,
            control,
            waiting: WaitingDevices {
                power: waiting_power,
                devices,
                interrupts,
            },
            source,
            restored,
        })
    }

    /// The VM.
    #[doc(hidden)]
    pub fn vm(&self) -> &Vm {
        &self.common.vm
    }

    /// Reads everything again, as a save would. Only for tests.
    #[doc(hidden)]
    pub fn contents(&self) -> Result<Contents, Box<dyn Error>> {
        let Self {
            common,
            stop_time,
            vcpus,
            control,
            ..
        } = self;
        let mut attempts = 0;
        let (mut clocks, moment) = loop {
            let timers = vcpus.iter().map(Vcpu::clock).collect::<Result<_, _>>()?;
            match common.vm.clocks(timers) {
                // The host is busy.
                Err(ClockError::Imprecise { .. }) if attempts < 1000 => {
                    attempts += 1;
                    thread::sleep(Duration::from_millis(1));
                }
                result => break result?,
            }
        };
        clocks.set_stopped(stop_time.at(Instant::now()));
        let states = vcpus.iter().map(|vcpu| vcpu.state_since(&moment));
        let states = states.collect::<Result<Vec<_>, _>>()?;
        let (ioapic, _) = common.interrupts.state(&moment, &states)?;
        let firmware = common.firmware.as_ref();
        let variables = firmware.map(|firmware| firmware.variables_state(|| false));
        let variables = variables.transpose();
        Ok(Contents {
            saved_by: SavedBy::this_program(),
            configuration: common.configuration.clone(),
            vcpus: states.into_iter().map(StateAtClocks::into_state).collect(),
            clocks,
            ioapic,
            rtc: common.rtc.state(),
            power: common.power.state(),
            serial: common.serial.state(),
            pci: control.pci_state()?,
            firmware: firmware.map(AttachedFirmware::state),
            variables: variables.map_err(|e| format!("{e:?}"))?.flatten(),
        })
    }
}

#[cfg(test)]
#[path = "../tests/common/ram_file.rs"]
pub(crate) mod ram_file;

#[cfg(test)]
mod tests {
    use std::io;
    use std::os::fd::FromRawFd;
    use std::os::unix::fs::FileExt;
    use std::sync::mpsc::channel;
    use std::time::{Instant, SystemTime, UNIX_EPOCH};

    use super::*;
    use crate::control::CLOCK_CHECK_DELAY;
    use crate::linux::{self, Kernel};
    use crate::machine::{BootSource, Config, Machine, OperationError, VmState};
    use crate::memory::MEMINFO;
    use crate::save::{SaveError, SaveFiles};
    use crate::topology::Topology;

    const TIMEOUT: Duration = Duration::from_secs(120);
    const RAM: u64 = 64 << 20;

    fn memory_file() -> File {
        // SAFETY: the name is a string, and the new descriptor belongs to nobody else.
        unsafe {
            let fd = libc::memfd_create(c"saved".as_ptr(), libc::MFD_CLOEXEC);
            assert!(fd >= 0, "{}", io::Error::last_os_error());
            File::from_raw_fd(fd)
        }
    }

    fn saved_vm(vcpus: u32) -> (SavedState, File) {
        let [state, ram] = [(); 2].map(|()| memory_file());
        let topology = Topology::one_package(vcpus);
        let mut image = linux::tests::image();
        // The guest jumps to itself, wherever it starts after the setup sectors.
        image[3 * 512..].as_chunks_mut().0.fill([0xeb, 0xfe]);
        let boot = BootSource::Kernel(Kernel::new(image));
        let config = Config::new(topology, RAM, boot, Duration::ZERO);
        let mut machine = Machine::new(Host::open().unwrap(), config).unwrap();
        let handle = machine.handle();
        thread::scope(|scope| {
            scope.spawn(|| machine.run());
            let files = SaveFiles {
                state: &state,
                ram: &ram,
            };
            let saved = loop {
                match handle.save(&files, TIMEOUT, &|| false) {
                    Err(SaveError::Operation(OperationError::NotAllowed(VmState::NotStarted))) => {
                        thread::yield_now();
                    }
                    result => break result,
                }
            };
            handle.end();
            saved.unwrap();
        });
        let mut data = vec![0; state.metadata().unwrap().len() as usize];
        state.read_exact_at(&mut data, 0).unwrap();
        (SavedState::from_bytes(&data).unwrap(), ram)
    }

    fn prepare(state: SavedState, ram: &File) -> PreparedVm {
        let config = RestoreConfig {
            variables: None,
            ram,
            ram_allocation: RamAllocation::OnDemand,
            max_ram: RAM,
            generation_id: OnRestore::New,
            time: GuestTime::Saved,
            serial: Box::new(io::sink()),
            add_devices: &mut |_, _, _| Ok(()),
        };
        PreparedVm::new(&Host::open().unwrap(), state, config, &|| false).unwrap()
    }

    fn commit(state: SavedState, ram: &File) -> CommittedVm {
        prepare(state, ram).commit().unwrap()
    }

    /// The clocks move from the moment on when they are set.
    #[test]
    fn the_time_after_the_clocks_are_set_belongs_to_the_stop() {
        const BEFORE: Duration = Duration::from_secs(300);
        const STEP: Duration = Duration::from_millis(50);
        let (mut state, ram) = saved_vm(1);
        state.contents.clocks.set_stopped(BEFORE);
        let prepared = prepare(state, &ram);
        // This does not, because the clocks do not move yet.
        thread::sleep(STEP);
        let begin = Instant::now();
        let vm = prepared.set_clocks().unwrap();
        assert!(vm.since >= begin && vm.since <= vm.vcpus.clocks_set_at());
        thread::sleep(STEP);
        let vm = vm.restore_vcpus().unwrap();
        thread::sleep(STEP);
        let vm = vm.restore_fixed_devices().unwrap();
        thread::sleep(STEP);
        let vm = vm.restore_interrupts().unwrap();
        thread::sleep(STEP);
        let vm = vm.attach_pci().unwrap();
        let ready = vm.create_threads().unwrap_or_else(|(e, _)| panic!("{e}"));
        let ReadyVm {
            mut vcpus, control, ..
        } = ready;
        let stopped = vcpus.pause(TIMEOUT).unwrap().stopped();
        let range = BEFORE + STEP * 4..=BEFORE + begin.elapsed();
        assert!(range.contains(&stopped), "{stopped:?} {range:?}");
        thread::scope(|scope| {
            scope.spawn(|| control.run());
            vcpus.end(TIMEOUT).unwrap();
        });
    }

    /// A guest can write anything to its kvmclock page. What the VMM decides from the clocks may not
    /// depend on it, and only kvmclock continues from another time.
    #[test]
    fn the_kvmclock_page_of_a_guest_changes_no_decision() {
        const PAGE: u64 = 0x20_0000;
        const KHZ: u32 = 2_900_000;
        const DAY: u64 = 24 * 3600 * 1_000_000_000;
        const AHEAD: u64 = DAY / 2_899_999;
        const STOPPED: Duration = Duration::from_secs(100);
        let (mut state, ram) = saved_vm(1);
        let clocks = &mut state.contents.clocks;
        let host = clocks.host_khz;
        if host.abs_diff(KHZ) < host / 1000 {
            eprintln!("NOT TESTED, this host has nearly {KHZ} kHz");
            return;
        }
        (clocks.tsc_khz, clocks.tsc_was_scaled) = (KHZ, true);
        clocks.kvmclock += DAY;
        clocks.tsc[0] += DAY / 1_000_000 * u64::from(KHZ);
        clocks.set_stopped(STOPPED);
        let (kvmclock, tsc) = (clocks.kvmclock, clocks.tsc[0]);
        if !clocks.was_common {
            eprintln!("NOT TESTED, the vCPUs have no common clock on this host");
            return;
        }
        let msrs = &mut state.contents.vcpus[0].msrs;
        let msr = msrs.iter_mut().find(|msr| msr.index == 0x4b56_4d01);
        msr.expect("KVM has kvmclock").value = PAGE | 1;

        let real = |missed: Duration, max: Duration, time: u64| {
            let mut page = [0; 32];
            page[0] = 2;
            page[8..16].copy_from_slice(&tsc.to_le_bytes());
            page[16..24].copy_from_slice(&time.to_le_bytes());
            // KVM writes these for 2,899,999 kHz.
            page[24..28].copy_from_slice(&2_962_047_432u32.to_le_bytes());
            page[28..30].copy_from_slice(&[0xff, 1]);
            ram_file::write(&ram, PAGE, &page);
            let mut state = state.clone();
            let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
            state.contents.clocks.real_time = (now - missed).as_nanos() as u64;
            let config = RestoreConfig {
                variables: None,
                ram: &ram,
                ram_allocation: RamAllocation::OnDemand,
                max_ram: RAM,
                generation_id: OnRestore::New,
                time: GuestTime::Real { max },
                serial: Box::new(io::sink()),
                add_devices: &mut |_, _, _| Ok(()),
            };
            PreparedVm::new(&Host::open().unwrap(), state, config, &|| false)
                .and_then(PreparedVm::commit)
        };
        let missed = Duration::from_secs(300);
        // Much more than the restore needs, and much less than the time itself.
        let spare = Duration::from_secs(100);
        let max = STOPPED + missed + spare;
        for (time, ahead) in [(0, 0), (kvmclock + AHEAD, AHEAD), (u64::MAX, 0)] {
            let vm = match real(missed, max, time) {
                Err(VmNotRestored::Clocks(ClockError::NoScaling { .. })) => {
                    eprintln!("NOT TESTED, this host cannot scale the TSC");
                    return;
                }
                vm => vm.unwrap(),
            };
            assert_eq!(vm.restored.stopped, STOPPED);
            let advanced = vm.restored.advanced;
            assert!((missed..missed + spare).contains(&advanced), "{advanced:?}");
            let now = vm.contents().unwrap();
            assert_eq!(now.rtc.offset, state.contents.rtc.offset);
            let passed = now.clocks.pm_timer - state.contents.clocks.pm_timer;
            let on_page = passed / 2_899_999;
            let by_tsc = u128::from(now.clocks.tsc[0] - tsc) * 1_000_000 / u128::from(KHZ);
            assert!(passed.abs_diff(by_tsc as u64) < 10_000, "{passed} {by_tsc}");
            let more = now.clocks.kvmclock - kvmclock - passed;
            assert!(more.abs_diff(ahead + on_page) < 10_000, "{time}: {more}");
            // The limit counts the real time, which the guest cannot move.
            let error = real(missed, STOPPED + missed, time).err().unwrap();
            assert!(
                matches!(error, VmNotRestored::Clocks(ClockError::TooLong { stopped, .. }) if stopped == STOPPED),
                "{error}"
            );
        }
    }

    /// The RAM is small, and only the host seems to have less. If the check were missing, this
    /// test would not use up the memory of the host.
    #[test]
    fn a_restore_checks_the_available_memory_before_it_allocates_all_of_the_ram() {
        let (state, ram) = saved_vm(1);
        let restore = || {
            let config = RestoreConfig {
                variables: None,
                ram: &ram,
                ram_allocation: RamAllocation::Prepared,
                max_ram: RAM,
                generation_id: OnRestore::New,
                time: GuestTime::Saved,
                serial: Box::new(io::sink()),
                add_devices: &mut |_, _, _| Ok(()),
            };
            PreparedVm::new(&Host::open().unwrap(), state.clone(), config, &|| false)
        };
        MEMINFO.set(Some(|| Ok("MemAvailable: 1 kB".into())));
        let too_little = restore();
        MEMINFO.set(Some(|| Err(io::ErrorKind::PermissionDenied.into())));
        let unknown = restore();
        MEMINFO.set(None);
        assert!(matches!(
            too_little,
            Err(VmNotRestored::Vm(VmError::AllocateRam(_)))
        ));
        assert!(matches!(
            unknown,
            Err(VmNotRestored::Vm(VmError::AvailableMemoryUnknown(_)))
        ));
        let vm = restore().unwrap().commit().unwrap();
        assert_eq!(vm.restored.ram.allocation, RamAllocation::Prepared);
    }

    /// KVM can change its mind when the vCPUs run. This VM pretends that KVM had said yes before.
    #[test]
    fn kvm_is_asked_about_the_clock_again_after_the_start() {
        let (mut state, ram) = saved_vm(2);
        state.contents.clocks.tsc[1] += 1_000_000_000;
        let mut vm = commit(state, &ram);
        let shared = ClockStatus {
            same_tsc_offset: true,
            kvm_has_one_clock: true,
        };
        assert_ne!(vm.restored.clock, shared);
        vm.restored.clock = shared;
        let RunningVm {
            vcpus, mut control, ..
        } = vm.start().unwrap();
        let (sender, events) = channel();
        control.on_event(move |event| drop(sender.send(event)));
        thread::scope(|scope| {
            scope.spawn(|| control.run());
            let event = events.recv_timeout(TIMEOUT);
            vcpus.end(TIMEOUT).unwrap();
            let expected = ClockStatus {
                kvm_has_one_clock: false,
                ..shared
            };
            assert_eq!(event, Ok(Event::ClockNotShared(expected)));
        });
    }

    /// The start of a VM can take long, and the operator can pause it then. KVM changes its mind
    /// only when the vCPUs run.
    #[test]
    fn the_clock_is_checked_only_when_the_vcpus_have_run() {
        let (state, ram) = saved_vm(2);
        let vm = commit(state, &ram);
        let created = Instant::now();
        let ReadyVm {
            mut vcpus,
            mut control,
            waiting,
            source,
            restored: _,
        } = vm.create_threads().unwrap_or_else(|(e, _)| panic!("{e}"));
        drop(source);
        // Like the machine, which reads the IDs of the threads.
        vcpus.pause(TIMEOUT).unwrap();
        waiting.resume(&control);
        // KVM can need longer than a second on a slow host, so this has the answer already.
        let answer = ClockStatus {
            same_tsc_offset: true,
            kvm_has_one_clock: false,
        };
        control.check_clock_later(move || answer);
        let (sender, events) = channel();
        control.on_event(move |event| drop(sender.send((event, Instant::now()))));
        thread::scope(|scope| {
            scope.spawn(|| control.run());
            // Nothing is expected here, so a slow host cannot make this fail.
            let long = CLOCK_CHECK_DELAY + Duration::from_millis(200);
            thread::sleep((created + long).saturating_duration_since(Instant::now()));
            let started = Instant::now();
            vcpus.handle().run();
            let result = events.recv_timeout(TIMEOUT);
            vcpus.end(TIMEOUT).unwrap();
            let (event, time) = result.unwrap();
            assert_eq!(event, Event::ClockNotShared(answer));
            assert!(time >= started + CLOCK_CHECK_DELAY);
        });
    }

    /// Without this, a level-triggered interrupt that had no receiver would never come again.
    #[test]
    fn interrupts_are_tried_again_only_after_the_start() {
        let (state, ram) = saved_vm(1);
        let vm = commit(state, &ram);
        assert!(vm.vm().interrupts().is_stopped());
        let RunningVm {
            vcpus, control, vm, ..
        } = vm.start().unwrap();
        assert!(!vm.interrupts().is_stopped());
        thread::scope(|scope| {
            scope.spawn(|| control.run());
            vcpus.end(TIMEOUT).unwrap();
        });
    }
}
