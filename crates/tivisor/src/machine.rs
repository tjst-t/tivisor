//! A VM that can be reset (S-L3, S-V6, D-8).
//!
//! A reset destroys the VM and builds another one with the code that built the first, so
//! no state can be left behind by mistake. What has to survive is in `Kept`. The end of
//! a VM returns it only after the whole VM is gone and its I/O is finished, and the next
//! one cannot be built without it. The RAM of each VM is new, so it is zero.

use std::error::Error;
use std::fmt;
use std::io::{self, Write};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, ThreadId};
use std::time::{Duration, Instant};

use kvm_bindings::KVM_MAX_CPUID_ENTRIES;
use tivisor_common::generation::Generation;
use tivisor_common::variables::{Fault, Reply, Request};

use crate::address_map::{AddressMap, LayoutError, PciWindows, ram_before_changes};
use crate::bars::{self, BarsDoNotFit, Requirements};
use crate::blockers::{Blocker, Facts};
use crate::bus::{BusEditor, BusError, DeviceBus};
use crate::clock::{ClockError, ClockStatus};
use crate::control::{
    Control, ControlEnd, DelayStatistics, Event, GoneDevices, LateEvents, Limits, NoteSlot,
    ResetReason, VcpuThread,
};
use crate::devices::{Devices, Health};
use crate::ending::{END_TIMEOUT, Ending};
use crate::firmware::info::{Info, Kind, Problem};
use crate::firmware::{AttachedFirmware, Firmware, OtherFirmware};
use crate::host::Host;
use crate::host_work::{LostWithRemoved, PausingDisks, UnfinishedIo};
use crate::hotplug::{self, Cleaner, NotMade};
use crate::limit::Limit;
use crate::linux::{self, BootError, Kernel};
use crate::pci::PciRoot;
use crate::pci::PciSlot;
use crate::power::PowerManagement;
use crate::restore::{VmNotRestored, WaitingDevices};
use crate::rtc::{Battery, Rtc};
use crate::save::{SavedMoment, SerialPort, Source, Stopped};
use crate::saved::{MachineVersion, SavedState, VcpuConfiguration};
use crate::serial::{self, Serial, SerialInput};
use crate::smbios::SystemIdentity;
use crate::stop::REPEAT;
use crate::topology::Topology;
use crate::uefi_variables::{CallError, Notice, Variables, VariablesFault};
use crate::vcpu::{ExitReason, Vcpu};
use crate::vcpu_state::{self, FirstRunsError, first_run};
use crate::vcpu_threads::{
    Failure, Failures, NotEnded, RepeatedEnd, ThreadsError, ThreadsHandle, VcpuThreads,
};
use crate::vm::{self, RamAllocation, RamStatus, Vm, VmBuilder, VmError, VmWatch, kvm_error};
use crate::vmgenid::{self, GenerationId};

mod activation;
mod device_changes;
mod devices;
mod disk_pause;
mod port_devices;
mod renewal;
mod restore;
mod save;
mod state;

use activation::Activation;
use device_changes::Withdrawn;
pub(crate) use devices::Cause;
pub use disk_pause::FailedWrites;
pub(crate) use port_devices::HotplugConfig;
use port_devices::{HotplugState, PortDevices, PortsOfVm};
use renewal::Recovery;
pub use renewal::{NotReopened, Reopen};
pub use restore::SavedVm;
pub use state::{Action, PauseReasons, VmState};

/// How long the rest of a VM may take to disappear before the next one starts: I/O that is
/// in flight, and threads that drop their references late (S-R1, D-37).
const LEAVE_TIMEOUT: Duration = Duration::from_secs(30);
/// How often the threads that are left of a failed VM are asked again to end.
const FAILED_INTERVAL: Duration = Duration::from_secs(1);

/// How long a resume waits for the disks that try their requests again, and how often it looks.
const DISK_ANSWER: Duration = Duration::from_secs(1);
const DISK_LOOK: Duration = Duration::from_millis(5);

/// Why a device could not be added.
pub type DeviceError = Box<dyn Error + Send + Sync>;

/// Adds the devices that not every VM has, on PCI bus 0 or at fixed addresses.
///
/// This is called for each new VM, and must add devices in their initial state to the
/// same places each time (S-E1). What such a device needs from outside, like an open
/// file, stays with the function. Nothing outside the VM may keep a device for long: the
/// next VM waits for up to 30 seconds until all of them are dropped, or longer if a save that was
/// canceled still has them.
///
/// The guest can give back what is behind a port for hotplug
/// ([`PciRoot::add_hotplug_port`]). As long as this function has the file of such a device, the file stays
/// open and the port in use, and the VM cannot be saved.
pub type AddDevices =
    Box<dyn FnMut(&Vm, &mut PciRoot, &mut BusEditor) -> Result<(), DeviceError> + Send>;

/// How a VM starts, at first and after each reset (D-17). One that was restored
/// ([`Machine::restore`]) only starts like this after a reset.
#[non_exhaustive]
pub enum BootSource {
    /// Boots Linux without firmware.
    Kernel(Kernel),
    /// Starts UEFI firmware, which then boots from a disk. PCI slot 31 belongs to a device of the
    /// firmware, so no other device can have it.
    Firmware(Firmware),
    /// Starts the firmware of the saved VM. This is only for [`Machine::restore`]: the saved data have
    /// the firmware, so nobody needs its image again.
    SavedFirmware {
        /// The connection to the process that keeps the UEFI variables, if the saved VM had one
        /// ([`MachineVersion::has_variables`]). That process must have got the saved variables already
        /// ([`VariablesState::to_load`](crate::saved::VariablesState::to_load)).
        variables: Option<Variables>,
    },
}

impl BootSource {
    /// The start of a new VM.
    fn of_new_vm(self) -> Result<Start, MachineError> {
        match self {
            Self::Kernel(kernel) => Ok(Start::Kernel(kernel)),
            Self::Firmware(firmware) => Ok(Start::Firmware(firmware)),
            Self::SavedFirmware { .. } => Err(MachineError::NoSavedFirmware),
        }
    }

    /// The start of a saved VM, for its resets.
    fn of_saved_vm(self, state: &SavedState) -> Result<Start, MachineError> {
        match (self, state.machine) {
            (Self::Kernel(kernel), MachineVersion::DirectBoot3) => Ok(Start::Kernel(kernel)),
            (
                Self::SavedFirmware { variables },
                MachineVersion::Uefi1 | MachineVersion::UefiVariables1,
            ) => match Firmware::of_saved(&state.contents, variables) {
                Ok(Some(firmware)) => Ok(Start::Firmware(firmware)),
                Ok(None) => Err(MachineError::OtherStart),
                Err(OtherFirmware) => Err(MachineError::OtherVariables),
            },
            _ => Err(MachineError::OtherStart),
        }
    }
}

/// A [`BootSource`] that has everything for the start.
enum Start {
    Kernel(Kernel),
    Firmware(Firmware),
}

impl Start {
    /// Finds the errors of [`Self::load`] that do not depend on the VM, before there is one.
    fn check(
        &self,
        map: &AddressMap,
        identity: &SystemIdentity,
        id: GenerationId,
    ) -> Result<(), MachineError> {
        match self {
            Self::Kernel(kernel) => linux::check(map, &kernel.source(identity, id, &[]))?,
            Self::Firmware(firmware) => {
                vm::check_firmware(map, &firmware.image)?;
                if !Firmware::is_possible_order(&firmware.boot_order) {
                    let slots = firmware.boot_order.clone();
                    return Err(MachineError::BootOrder { slots });
                }
                // With another image, the firmware would not use the device. Nobody looks at the list
                // of tested images here, so that an old one can still be restored.
                if firmware.variables.is_some() {
                    let info = Info::parse(&firmware.info);
                    let is_right = info.and_then(|i| i.check(&firmware.image, Kind::Variables));
                    is_right.map_err(MachineError::FirmwareInfo)?;
                }
            }
        }
        Ok(())
    }

    /// The layout of a VM with `ram` bytes of RAM.
    fn address_map(&self, host: &Host, ram: u64) -> Result<AddressMap, MachineError> {
        Ok(self.address_map_with(ram, self.address_bits(host)?)?)
    }

    /// The number of physical address bits that the guest gets on this host.
    fn address_bits(&self, host: &Host) -> Result<u32, VmError> {
        match self {
            Self::Kernel(_) => host.guest_address_bits(),
            Self::Firmware(_) => host.uefi_address_bits(),
        }
    }

    /// As [`Self::address_map`], for a guest with these bits.
    fn address_map_with(&self, ram: u64, bits: u32) -> Result<AddressMap, LayoutError> {
        match self {
            Self::Kernel(_) => AddressMap::direct_boot(ram, bits),
            Self::Firmware(firmware) if firmware.variables.is_some() => {
                AddressMap::uefi_with_variables(ram, bits)
            }
            Self::Firmware(_) => AddressMap::uefi(ram, bits),
        }
    }

    /// How a VM with this start is saved.
    fn saved_as(&self) -> MachineVersion {
        match self {
            Self::Kernel(_) => MachineVersion::DirectBoot3,
            Self::Firmware(firmware) if firmware.variables.is_some() => {
                MachineVersion::UefiVariables1
            }
            Self::Firmware(_) => MachineVersion::Uefi1,
        }
    }

    /// The connection to the process that keeps the UEFI variables.
    fn variables(&self) -> Option<&Variables> {
        match self {
            Self::Kernel(_) => None,
            Self::Firmware(firmware) => firmware.variables.as_ref(),
        }
    }

    /// The image that the guest finds below 4 GiB. Empty if there is none.
    fn firmware_image(&self) -> &[u8] {
        match self {
            Self::Kernel(_) => &[],
            Self::Firmware(firmware) => &firmware.image,
        }
    }

    /// The disks from which the firmware boots, if there is one.
    fn boot_order(&self) -> &[PciSlot] {
        match self {
            Self::Kernel(_) => &[],
            Self::Firmware(firmware) => &firmware.boot_order,
        }
    }

    /// From now on, the firmware does not boot from the other ones.
    fn restrict_boot_order(&mut self, is_possible: impl Fn(PciSlot) -> bool) {
        if let Self::Firmware(firmware) = self {
            firmware.boot_order.retain(|slot| is_possible(*slot));
        }
    }

    /// Adds the PCI devices that only this kind of start needs, before all others.
    fn add_devices(&self, root: &mut PciRoot) {
        match self {
            Self::Kernel(_) => {}
            Self::Firmware(_) => AttachedFirmware::add_bridge(root),
        }
    }

    /// Adds the other devices that only this kind of start needs. All PCI devices must be there, because
    /// the firmware gets a description of the ports for hotplug.
    fn attach(
        &self,
        identity: &SystemIdentity,
        vm: &Vm,
        vcpus: &[Vcpu],
        root: &PciRoot,
        editor: &mut BusEditor,
    ) -> Result<Option<AttachedFirmware>, MachineError> {
        match self {
            Self::Kernel(_) => Ok(None),
            Self::Firmware(firmware) => {
                let ports = root.hotplug_ports();
                let items = AttachedFirmware::items(firmware, identity, vm, vcpus, &ports)?;
                let firmware = firmware.clone();
                Ok(Some(AttachedFirmware::new(firmware, items, vm, editor)?))
            }
        }
    }

    /// Gives the BARs their addresses, unless the guest starts with that. Fails if they do not fit.
    /// All devices must be there.
    fn configure(&self, root: &PciRoot, map: &AddressMap) -> Result<(), BarsDoNotFit> {
        match self {
            Self::Kernel(_) => root.configure(map),
            // It chooses all addresses itself and expects the bus as after a reset (S-K3). Here is
            // only the check that it can (S-F4).
            Self::Firmware(_) => {
                bars::assign(&root.list().requirements(), &self.windows_for_bars(map)).map(drop)
            }
        }
    }

    /// Where the BARs have to fit at the start.
    fn windows_for_bars(&self, map: &AddressMap) -> PciWindows {
        match self {
            Self::Kernel(_) => map.pci_windows(),
            Self::Firmware(_) => Firmware::windows_for_bars(map),
        }
    }

    /// The most RAM, but less than in `map`, with which all of this fits on this host.
    fn most_ram(&self, host: &Host, map: &AddressMap, needs: &Requirements) -> Option<u64> {
        let bits = self.address_bits(host).ok()?;
        let mut last = self.windows_for_bars(map);
        ram_before_changes(map.ram_size()).find(|&ram| {
            let Ok(map) = self.address_map_with(ram, bits) else {
                return false;
            };
            let windows = self.windows_for_bars(&map);
            // Many sizes have the same ones.
            let is_new = windows != std::mem::replace(&mut last, windows);
            is_new && bars::assign(needs, &windows).is_ok()
        })
    }

    /// Prepares the RAM and all vCPUs of a new VM for the start. The devices must be complete.
    fn load(
        &self,
        identity: &SystemIdentity,
        id: GenerationId,
        vm: &Vm,
        vcpus: &mut [Vcpu],
        hotplug_ports: &[u8],
    ) -> Result<(), BootError> {
        match self {
            Self::Kernel(kernel) => {
                linux::boot(vm, vcpus, &kernel.source(identity, id, hotplug_ports))
            }
            // New vCPUs are at the reset vector already, and the RAM is empty, as after a reset
            // of a real machine. Only the value has a fixed place, which the firmware leaves alone.
            // Everything else is up to the firmware.
            Self::Firmware(_) => {
                vmgenid::set(vm, id)?;
                Ok(vcpus.iter().try_for_each(Vcpu::enable_fast_strings)?)
            }
        }
    }
}

/// What a VM consists of.
///
/// [`Self::new`] creates it, and the caller then changes what it wants. More fields can follow
/// in later versions.
#[non_exhaustive]
pub struct Config {
    /// The vCPUs.
    pub topology: Topology,
    /// Bytes of RAM.
    pub ram: u64,
    /// How the RAM is allocated, also after each reset.
    pub ram_allocation: RamAllocation,
    /// How the VM starts.
    pub boot: BootSource,
    /// What the guest reads about the system, also after each reset. To keep it for the whole life
    /// of the VM is up to the caller.
    pub identity: SystemIdentity,
    /// The VM Generation ID (S-A7), also after each reset. To keep it for the whole life of the VM
    /// is up to the caller: a VM that continues where it was turned off needs the same value again,
    /// and one whose disks were set back needs a new one. Without a value, which is right for a new
    /// VM, there is a random one, and [`Event::NewGenerationId`] tells it.
    pub generation_id: Option<GenerationId>,
    /// Receives what the guest sends to COM1, under the conditions of [`Serial`]. The
    /// output of all VMs follows each other here.
    pub serial: Box<dyn Write + Send>,
    /// Sends to COM1, from the moment when the vCPUs may start. A VM that never gets there takes
    /// nothing. After a reset, it sends to the next VM. [`Self::serial`] must not use it.
    pub serial_input: SerialInput,
    /// How many seconds the real-time clock is ahead of the host at first.
    pub clock_offset: i32,
    /// How long the VM stays in [`VmState::Failed`] after an error, before [`Machine::run`]
    /// returns it (D-9). Until then, the operator can reset or end the VM, and its RAM stays,
    /// if there is a VM. With 0, [`Machine::run`] returns at once, which suits an operator that
    /// starts the VM again elsewhere. [`Duration::MAX`] stands for no limit.
    ///
    /// If no guest was ever started ([`MachineHandle::has_started`]), it returns at once in any case.
    pub failure_timeout: Duration,
    /// Adds more devices.
    pub add_devices: AddDevices,
    /// The ports whose devices can come and go while the VM runs. They come after those of
    /// [`Self::add_devices`].
    pub(crate) hotplug: HotplugConfig,
    /// Called for every event, always during [`Machine::run`] and on the thread that calls it.
    /// The conditions are those of [`Control::on_event`]. It can use a [`MachineHandle`], except
    /// for [`MachineHandle::pause`], [`MachineHandle::resume`] and [`MachineHandle::save`], which
    /// would wait for this thread. The errors of the other functions cause no event.
    ///
    /// The number is that of the VM that the event is about, as in [`MachineStatus::boot`]. An
    /// event about a device of the last VM has the number of that one, also if it comes after
    /// [`Event::Reset`], which already has the number of the next one.
    ///
    /// [`MachineHandle::status`] already includes what an event tells when this is called.
    pub on_event: Box<dyn FnMut(u64, Event) + Send>,
}

impl Config {
    /// A VM with these vCPUs, bytes of RAM and start, and nothing that is optional: its RAM is
    /// allocated on demand, its clock is that of the host, the output and the events are
    /// dropped, and there are no other devices.
    ///
    /// `failure_timeout` has no default, because the right value depends on who can react to a
    /// failure ([`Self::failure_timeout`]).
    pub fn new(topology: Topology, ram: u64, boot: BootSource, failure_timeout: Duration) -> Self {
        Self {
            topology,
            ram,
            ram_allocation: RamAllocation::OnDemand,
            boot,
            identity: SystemIdentity::default(),
            generation_id: None,
            serial: Box::new(io::sink()),
            serial_input: SerialInput::new(),
            clock_offset: 0,
            failure_timeout,
            add_devices: Box::new(|_, _, _| Ok(())),
            hotplug: HotplugConfig::default(),
            on_event: Box::new(|_, _| {}),
        }
    }
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("topology", &self.topology)
            .field("ram", &self.ram)
            .field("ram_allocation", &self.ram_allocation)
            .finish_non_exhaustive()
    }
}

/// Why a VM could not be created or could not continue.
#[derive(Debug)]
#[non_exhaustive]
pub enum MachineError {
    /// The addresses cannot be laid out.
    Layout(LayoutError),
    /// The VM could not be created.
    Vm(VmError),
    /// The host has no random numbers for a VM Generation ID.
    Random(io::Error),
    /// The kernel cannot be booted.
    Boot(BootError),
    /// A device could not be placed.
    Bus(BusError),
    /// The BARs of the devices need too many addresses.
    Bars(BarsDoNotFit),
    /// [`Config::add_devices`] failed.
    Device(DeviceError),
    /// The clocks cannot be as in the saved data that the VM was restored from.
    Clocks(ClockError),
    /// The vCPUs of a VM that was restored could not be made ready for its guest after a reset.
    FirstRuns(FirstRunsError),
    /// The firmware cannot boot from disks in these PCI slots ([`Firmware::boot_order`]).
    BootOrder {
        /// The slots.
        slots: Vec<PciSlot>,
    },
    /// [`BootSource::SavedFirmware`] is not for a new VM.
    NoSavedFirmware,
    /// The saved VM was not started in the way of [`Config::boot`]. One with firmware needs
    /// [`BootSource::SavedFirmware`].
    OtherStart,
    /// The saved VM had a process that keeps its UEFI variables, and [`BootSource::SavedFirmware`] has
    /// none, or the other way round.
    OtherVariables,
    /// [`Firmware::info`] does not belong to an image that lets another process keep the UEFI variables
    /// ([`Firmware::variables`]).
    FirmwareInfo(Problem),
    /// The saved VM has not the vCPUs of [`Config::topology`].
    OtherTopology {
        /// Those of the saved VM.
        saved: Topology,
        /// Those of the configuration.
        expected: Topology,
    },
    /// The saved VM has not the RAM of [`Config::ram`].
    OtherRam {
        /// The bytes of the saved VM.
        saved: u64,
        /// The bytes in the configuration.
        expected: u64,
    },
    /// The saved VM cannot continue. Its guest has not executed anything and its devices have done
    /// nothing, so the saved data can be used again. After any other error of [`Machine::run`], the
    /// guest may have run and changed its disks, so another start from the data would damage them.
    NotRestored(VmNotRestored),
    /// The saved VM has ended before its guest could continue, so there is nothing to run. This
    /// does not say that the saved data can be used again: the devices can have continued already.
    /// Only [`Self::NotRestored`] says that.
    SavedVmIsGone,
    /// The vCPUs stopped because of errors.
    Failed(Vec<Failure>),
    /// The host kernel refused to remove a BAR. An event has told which one.
    BarNotRemoved,
    /// The UEFI variables cannot be used any more, so no VM may run ([`Firmware::variables`]).
    /// [`Machine::run`] returns this at once, whatever [`Config::failure_timeout`] is, because a reset
    /// would need them too. That is different only with [`Machine::renew_variables_with`].
    VariablesFailed(VariablesFault),
    /// The firmware does not use the device for the UEFI variables. Its image is not of the kind that
    /// [`Firmware::variables`] needs.
    FirmwareWithoutVariables,
    /// The vCPUs did not end in time. Some of their threads still exist. This is also the
    /// error if others or the UEFI variables have failed, which it tells, and if the guest asked for
    /// a reset or turned its power off.
    NotEnded(NotEnded),
    /// I/O of the last VM did not finish in time. It could still write to the RAM or to a
    /// disk, so there must not be another VM, and nobody else may use the disks (S-R1, D-37). This
    /// can also be a flush for a save, the change of a tap, or what is left of a device that the guest
    /// has given back.
    IoNotFinished {
        /// The PCI slots of the devices.
        slots: Vec<PciSlot>,
    },
    /// Something still uses the last VM, so the same is true.
    StillInUse,
}

impl fmt::Display for MachineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Layout(e) => e.fmt(f),
            Self::Vm(e) => e.fmt(f),
            Self::Random(e) => write!(f, "cannot create a VM Generation ID: {e}"),
            Self::Boot(e) => e.fmt(f),
            Self::Bus(e) => e.fmt(f),
            Self::Bars(e) => e.fmt(f),
            Self::Device(e) => write!(f, "cannot add a device: {e}"),
            Self::Clocks(e) => e.fmt(f),
            Self::FirstRuns(e) => write!(f, "cannot reset the vCPUs: {e}"),
            Self::BootOrder { slots } => {
                write!(f, "the firmware cannot boot from the PCI slots {slots:?}")
            }
            Self::NoSavedFirmware => write!(f, "a new VM has no saved firmware"),
            Self::OtherStart => write!(f, "the saved VM was started in another way"),
            Self::OtherVariables => VmNotRestored::OtherVariables.fmt(f),
            Self::FirmwareInfo(e) => e.fmt(f),
            Self::OtherTopology { saved, expected } => {
                let [saved, expected] = [saved.vcpus(), expected.vcpus()];
                write!(
                    f,
                    "the saved VM has {saved} vCPUs, but {expected} are configured"
                )?;
                if saved == expected {
                    write!(f, " with other packages, cores or threads")?;
                }
                Ok(())
            }
            Self::OtherRam { saved, expected } => write!(
                f,
                "the saved VM has {saved} bytes of RAM, but {expected} are configured"
            ),
            Self::NotRestored(e) => write!(f, "cannot restore the VM: {e}"),
            Self::SavedVmIsGone => write!(f, "the saved VM has ended before it could continue"),
            Self::Failed(failures) => {
                for (i, failure) in failures.iter().enumerate() {
                    let separator = if i == 0 { "" } else { "\n" };
                    write!(f, "{separator}{failure}")?;
                }
                Ok(())
            }
            Self::BarNotRemoved => write!(f, "the host refused to remove a BAR"),
            Self::VariablesFailed(e) => {
                write!(f, "the UEFI variables cannot be used any more: {e}")
            }
            Self::FirmwareWithoutVariables => write!(
                f,
                "the firmware does not use the device for the UEFI variables, so it would not keep them; \
                 this needs an image that was built for it"
            ),
            Self::NotEnded(e) => {
                // First, because it is the cause, and was told alone until now.
                if let Some(fault) = e.variables {
                    writeln!(f, "{}", Self::VariablesFailed(fault))?;
                }
                write!(f, "cannot end the VM: {e}")
            }
            Self::IoNotFinished { slots } => write!(
                f,
                "the devices in PCI slots {slots:?} still have unfinished I/O of the last VM"
            ),
            Self::StillInUse => write!(f, "something still uses the last VM"),
        }
    }
}

impl Error for MachineError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Layout(e) => Some(e),
            Self::Vm(e) => Some(e),
            Self::Random(e) => Some(e),
            Self::Boot(e) => Some(e),
            Self::Bus(e) => Some(e),
            Self::Bars(e) => Some(e),
            Self::Device(e) => Some(&**e),
            Self::Failed(failures) => failures.first().map(|e| e as _),
            Self::NotEnded(e) => Some(e),
            Self::VariablesFailed(e) => Some(e),
            Self::Clocks(e) => Some(e),
            Self::FirstRuns(e) => Some(e),
            Self::NotRestored(e) => Some(e),
            Self::FirmwareInfo(e) => Some(e),
            Self::BootOrder { .. }
            | Self::NoSavedFirmware
            | Self::OtherStart
            | Self::OtherVariables
            | Self::OtherTopology { .. }
            | Self::OtherRam { .. }
            | Self::SavedVmIsGone
            | Self::BarNotRemoved
            | Self::FirmwareWithoutVariables
            | Self::IoNotFinished { .. }
            | Self::StillInUse => None,
        }
    }
}

macro_rules! convert_errors {
    ($($variant:ident($error:ty)),+ $(,)?) => {
        $(impl From<$error> for MachineError {
            fn from(e: $error) -> Self {
                Self::$variant(e)
            }
        })+
    };
}

convert_errors! {
    Layout(LayoutError),
    Vm(VmError),
    Boot(BootError),
    Bus(BusError),
    Bars(BarsDoNotFit),
    Device(DeviceError),
    Clocks(ClockError),
    FirstRuns(FirstRunsError),
    NotRestored(VmNotRestored),
}

/// Why [`Machine::run`] returned without an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    /// The guest turned its power off.
    PoweredOff,
    /// [`MachineHandle::end`] was called.
    Requested,
}

/// How often the VM was reset, and why (S-L3).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResetStatistics {
    /// Number of resets. One counts as soon as it is decided that the next VM follows, so also if
    /// that is then not created.
    pub count: u64,
    /// Reason of the last one.
    pub last: Option<ResetReason>,
    /// The vCPU and its registers at the last triple fault.
    pub last_triple_fault: Option<String>,
}

/// What the operator, the guest or an error has begun, and that is not finished yet.
///
/// If several of these are true, [`MachineStatus`] has the first one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Activity {
    /// It is decided that no other VM follows, so [`MachineHandle::reset`] is refused, but
    /// [`Machine::run`] has not returned yet.
    Ending,
    /// The last VM has ended, and the next one has not started.
    Resetting,
    /// [`MachineHandle::pause`], or a pause because of a disk, is not finished.
    Pausing,
    /// [`MachineHandle::resume`] is not finished.
    Resuming,
    /// [`MachineHandle::save`] is not finished.
    Saving,
}

/// What [`MachineHandle::status`] returns.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct MachineStatus {
    /// As [`MachineHandle::state`] returns it.
    pub state: VmState,
    /// Why it is paused. Empty in every other state than [`VmState::Paused`].
    pub pause_reasons: PauseReasons,
    /// Whether a guest was ever started. Until then, [`Self::state`] can be
    /// [`VmState::Running`] although the first VM is not complete yet.
    pub has_started: bool,
    /// What is not finished yet.
    pub activity: Option<Activity>,
    /// The number of this VM, which is how often there was a reset before it. As soon as it is
    /// decided that another VM follows, this is the number of that one.
    pub boot: u64,
    /// The threads of the vCPUs, in the order of their IDs. Empty if there is no VM, for example
    /// during a reset.
    pub vcpus: Vec<VcpuThread>,
    /// Whether each device works, with its PCI slot. Empty if [`Self::vcpus`] is.
    pub devices: Vec<(PciSlot, Health)>,
    /// Whether the UEFI variables can be used, if another process keeps them
    /// ([`Firmware::variables`]). It is never [`Health::Waits`].
    pub variables: Option<Health>,
    /// Whether the operator can reset the VM after the UEFI variables have failed
    /// ([`Machine::renew_variables_with`]), as far as that is known now.
    pub variables_can_restart: bool,
    /// The resets until now.
    pub resets: ResetStatistics,
    /// Why the VM has failed, is about to, or has ended.
    pub error: Option<String>,
}

/// The VM Generation ID of all VMs of a machine. It is with the state and not in [`Kept`], because
/// the operator can change it while the VM runs.
#[derive(Debug, Clone, Copy)]
struct MachineId {
    value: GenerationId,
    /// [`Event::NewGenerationId`] may not have told it yet. After a change, this stays until the VM
    /// ends, and [`Limits::report_generation_id`] then knows whether the event is missing.
    is_unannounced: bool,
}

/// Everything that a reset keeps (S-L3), besides the configuration, the statistics and the
/// [`MachineId`].
struct Kept {
    battery: Battery,
    limits: Limits,
}

/// What a VM needs to run, besides the VM itself.
struct Parts {
    vcpus: Vec<Vcpu>,
    bus: DeviceBus,
    editor: BusEditor,
    power: Arc<PowerManagement>,
    clock: Arc<Rtc>,
    clock_status: ClockStatus,
    serial: Arc<SerialPort>,
    /// If the VM starts from firmware.
    firmware: Option<AttachedFirmware>,
    /// For saving the VM.
    configuration: Vec<VcpuConfiguration>,
}

/// What [`Machine::run_threads`] leaves.
struct Ran {
    result: Result<VmEnd, MachineError>,
    limits: Limits,
    io: Vec<UnfinishedIo>,
    /// Whether the vCPUs were ever allowed to run.
    has_run: bool,
}

/// A complete VM that has not run yet.
struct Built {
    /// Whoever saves the VM keeps it too.
    vm: Arc<Vm>,
    parts: Parts,
    kept: Box<Kept>,
}

/// A VM that has ended, but of which something can be left.
struct Leaving {
    /// If there is a `clock`, the battery in here is from before the VM.
    kept: Box<Kept>,
    /// The clock of a VM that has run. A vCPU that did not end in time can still write to it.
    clock: Option<Arc<Rtc>>,
    vm: VmWatch,
    /// The VM itself. It stays as long as the operator can examine it after a failure.
    remains: Option<Arc<Vm>>,
    /// For the vCPUs that did not end in time.
    vcpus: Option<RepeatedEnd>,
    io: Vec<UnfinishedIo>,
}

impl Leaving {
    /// Asks the vCPUs that did not end in time again, but not too often.
    fn repeat_end(&mut self) {
        if let Some(vcpus) = &mut self.vcpus {
            vcpus.repeat(Instant::now());
        }
    }

    /// Whether nothing can access the RAM, the disks or KVM for this VM any more.
    fn is_gone(&mut self) -> bool {
        self.repeat_end();
        self.io.retain(|io| !io.is_done());
        self.io.is_empty() && self.vm.is_gone()
    }

    /// What the next VM gets, when this one is gone.
    fn into_kept(self) -> Box<Kept> {
        let mut kept = self.kept;
        if let Some(clock) = self.clock {
            kept.battery = clock.battery_after_reset();
        }
        kept
    }

    /// What is left.
    fn error(&self) -> MachineError {
        let mut slots: Vec<_> = self.io.iter().map(|io| io.slot).collect();
        slots.sort_unstable();
        slots.dedup();
        if slots.is_empty() {
            return MachineError::StillInUse;
        }
        MachineError::IoNotFinished { slots }
    }
}

enum Stage {
    /// There is no VM.
    Empty(Box<Kept>),
    Built(Box<Built>),
    /// A VM from saved data, before it continues.
    Prepared(Box<restore::PreparedMachine>),
    Leaving(Box<Leaving>),
    /// A VM runs. This stays only if [`Machine::run`] panicked.
    InUse,
}

impl Stage {
    /// What a reset keeps, unless a VM has it.
    fn kept(&mut self) -> Option<&mut Kept> {
        match self {
            Self::Empty(kept) => Some(kept),
            Self::Leaving(last) => Some(&mut last.kept),
            Self::Built(_) | Self::Prepared(_) | Self::InUse => None,
        }
    }

    /// To send events while no VM runs.
    fn limits(&mut self) -> Option<&mut Limits> {
        match self {
            Self::Built(built) => Some(&mut built.kept.limits),
            Self::Prepared(prepared) => Some(prepared.limits()),
            other => other.kept().map(|kept| &mut kept.limits),
        }
    }

    /// Frees a VM that has not run. This can take long.
    fn drop_built(&mut self) {
        match std::mem::replace(self, Self::InUse) {
            Self::Built(built) => {
                let Built { vm, parts, kept } = *built;
                // Threads of the devices can end later.
                *self = Self::Leaving(Box::new(Leaving {
                    kept,
                    clock: None,
                    vm: vm.watch(),
                    remains: None,
                    vcpus: None,
                    io: Vec::new(),
                }));
                drop((parts, vm));
            }
            Self::Prepared(prepared) => {
                let (leaving, vm) = prepared.into_leaving();
                *self = Self::Leaving(Box::new(leaving));
                drop(vm);
            }
            other => *self = other,
        }
    }

    /// Frees the last VM. This can take long.
    fn drop_remains(&mut self) {
        if let Self::Leaving(last) = self {
            drop(last.remains.take());
        }
    }
}

/// Where the VM is, as other threads see it.
enum Phase {
    /// [`Machine::run`] was not called yet.
    Created,
    /// The VM is being built, or waits until it may start.
    Starting,
    /// The VM was restored, and its guest has not continued yet.
    Prepared {
        /// Whether it has to continue now. [`Machine::run`] can be busy with that already.
        continues: bool,
    },
    /// The guest has stopped for good. Whether another VM follows is not known yet.
    Ending,
    Running {
        vcpus: ThreadsHandle,
        source: Arc<Source>,
        stopped: KeptStop,
        threads: Vec<VcpuThread>,
        /// Whether [`Event::Started`] was sent. Until then, the vCPUs must not run, so nobody may
        /// use `vcpus` ([`State::announced_vcpus`]).
        is_announced: bool,
        /// Whether the guest comes from saved data, so it is not as after a reset.
        is_restored: bool,
    },
    /// [`Machine::run`] waits for the operator after an error.
    Failed {
        since: Instant,
    },
    Finished,
}

/// What a save has stopped. It stays so until the operator resumes the VM: somebody can continue
/// with the saved data, and nothing may change the disks until then.
///
/// The number is [`State::stops`] when it was stopped. Whatever lets the VM continue has to take this
/// away first, so as long as it is here, the VM has done nothing since the save
/// ([`State::unchanged_since`]). Whatever changes the VM without that gives it another number.
#[derive(Default)]
struct KeptStop(Option<(Arc<Stopped>, u64)>);

impl Drop for KeptStop {
    fn drop(&mut self) {
        // Only the end of the VM drops this with a content.
        if let Some((stopped, _)) = &self.0 {
            stopped.abandon();
        }
    }
}

/// Knows why the VM ends before it has ended. This keeps nothing of the VM.
struct Progress {
    ending: Arc<Ending>,
    failures: Arc<Failures>,
    disks: PausingDisks,
}

impl Progress {
    /// The result of [`Machine::run`] if it is known. `None` if the VM runs, or if another one
    /// can follow.
    fn result(&self) -> Option<Result<End, String>> {
        // Errors are more important than what the guest asked for (S-V6).
        if let Some(failures) = self.failures.text() {
            return Some(Err(failures));
        }
        match self.ending.control()? {
            ControlEnd::PoweredOff => Some(Ok(End::PoweredOff)),
            ControlEnd::BarNotRemoved => Some(Err(MachineError::BarNotRemoved.to_string())),
            ControlEnd::FirmwareWithoutVariables => {
                Some(Err(MachineError::FirmwareWithoutVariables.to_string()))
            }
            // For the variables, `State` knows it, and knew it before this.
            ControlEnd::ResetRequested
            | ControlEnd::VariablesFailed
            | ControlEnd::Unused
            | ControlEnd::NotEnded => None,
        }
    }

    /// Whether no other VM follows without the operator. The power can be off before the control
    /// thread knows that, and before the result is known.
    fn is_last(&self) -> bool {
        self.ending.power_is_off() || self.result().is_some()
    }
}

/// Whether the vCPUs may run. This belongs to the machine and not to one VM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hold {
    /// They may.
    No,
    /// They have to pause, and the next VM must not start its vCPUs. An [`Operation`] waits.
    Wanted,
    /// They are paused. If there is a reset, this is also true for the next VM.
    Complete,
}

/// What others need to know about an [`Operation`].
struct Operating {
    action: Action,
    since: Instant,
    /// Whether it keeps the VM, also after a reset. The next VM has to wait for that.
    has_vm: bool,
    /// Whether the guest runs after this, although the VM is paused now, and also if this is
    /// canceled: a save has paused the VM and has not succeeded, or a resume has let the devices
    /// continue.
    lets_guest_run: bool,
}

struct State {
    phase: Phase,
    end: bool,
    /// Whether [`Machine::run`] returns soon, whatever is asked for. It can still need long to
    /// free the RAM.
    over: bool,
    /// Whether it is decided that no VM follows the last one, because something of that is left. This
    /// is true only until `over` or the phase tells it: the receiver of the event about it can take
    /// long.
    next_vm_failed: bool,
    /// Whether another process keeps the UEFI variables.
    has_variables: bool,
    /// Whether that process uses the generation of this start. Before that, nothing of a VM may run.
    activation: Activation,
    /// What that process wants to tell the user. It is the one of [`Limits::variables_note`].
    variables_note: NoteSlot,
    /// Why nobody can use them any more. No vCPU may begin to run after that, and there is no other VM
    /// before they are back (`renewal`), if that is possible at all.
    variables_fault: Option<VariablesFault>,
    recovery: Recovery,
    /// Whether another process can be started for them, as far as that is known.
    variables_are_renewable: bool,
    /// Nobody was told that this is not possible any more.
    must_tell_not_renewable: bool,
    /// The last connection that has failed ([`Variables::connection`]).
    failed_connection: u64,
    /// Whether this is why the machine ends. False if that was decided before.
    ends_by_variables: bool,
    /// Whether [`Config::failure_timeout`] is 0, so nobody can reset a VM that has failed.
    failures_are_final: bool,
    reset: bool,
    /// How often the operator has asked for a reset. This cancels a save.
    resets: u64,
    hold: Hold,
    /// The same for a disk that keeps a failed write (`disk_pause`). It belongs to one VM.
    disk_hold: Hold,
    /// [`Self::failed_writes`] when it was decided that the VM ends, or when it had ended by itself.
    /// `None` before that.
    disks_at_end: Option<FailedWrites>,
    /// It is the one of [`Limits::lost_with_removed`].
    lost_with_removed: LostWithRemoved,
    /// It is the one of [`Limits::late_events`].
    late_events: LateEvents,
    /// It is the one of [`Limits::gone_devices`].
    gone_devices: GoneDevices,
    /// The [`Operation`], if there is one.
    operating: Option<Operating>,
    /// Of the devices behind root ports. This belongs to the machine, because a device that is removed
    /// can outlast its VM.
    changes: hotplug::Changes<device_changes::Waiting>,
    /// Whether the VM has ports for hotplug, and so a [`Cleaner`].
    has_hotplug: bool,
    /// What is behind them, in this VM and in the next one.
    hotplug: HotplugState,
    /// See [`MachineHandle::cancel_operations`].
    cancels_operations: bool,
    /// How often a save has stopped the devices, or something else has changed the VM.
    stops: u64,
    /// [`Self::unchanged_since`] when it was decided that the VM ends. It never continues after that.
    unchanged_at_end: Option<u64>,
    /// How often [`Machine::run`] was called.
    runs: u64,
    /// The thread that calls [`Machine::run`] now.
    runner: Option<ThreadId>,
    /// Whether a guest was ever started.
    started: bool,
    /// Whether the devices of a restored VM may have continued, or the vCPUs of any VM. Then the
    /// disks can have changed. The devices come before `started`.
    has_continued: bool,
    /// The same without the UEFI variables: `has_continued` also becomes true when the process that
    /// keeps them is asked to begin, and that alone changes no disk.
    has_run: bool,
    /// Of the VM that runs or ends.
    progress: Option<Progress>,
    /// What [`Machine::run`] returns, or has returned last.
    result: Option<Result<End, String>>,
    /// See [`MachineHandle::has_powered_off`].
    powered_off: bool,
    /// See [`MachineHandle::was_not_restored`].
    not_restored: bool,
    statistics: ResetStatistics,
    /// Of the newest VM.
    ram: RamStatus,
    /// Of all vCPUs.
    ids: Vec<u32>,
    /// The value is in the RAM of the VM too, and each reset writes it again (S-L3).
    id: MachineId,
}

impl State {
    /// The VM, if the operator can change something that belongs to it and that a save would have
    /// to notice.
    fn changeable_vm(&self) -> Result<&Source, PowerButtonError> {
        // Also if only the guest has asked for that.
        let has_to_end = self.progress.as_ref().is_some_and(|p| p.ending.has_begun());
        match &self.phase {
            Phase::Created | Phase::Prepared { .. } | Phase::Failed { .. } | Phase::Finished => {
                Err(PowerButtonError::NotRunning)
            }
            _ if self.end => Err(PowerButtonError::NotRunning),
            Phase::Running {
                is_announced: false,
                ..
            } => Err(PowerButtonError::Starting),
            Phase::Running { source, .. } if !self.reset && !has_to_end => {
                let operating = self.operating.as_ref();
                if operating.is_some_and(|o| o.action == Action::Save) {
                    return Err(PowerButtonError::Saving);
                }
                Ok(source)
            }
            // It ends, but another one can follow.
            Phase::Running { .. } | Phase::Ending => Err(PowerButtonError::Ending),
            Phase::Starting => Err(PowerButtonError::Starting),
        }
    }

    /// The vCPUs, if there is a VM that everybody knows about.
    fn announced_vcpus(&self) -> Option<&ThreadsHandle> {
        match &self.phase {
            Phase::Running {
                vcpus,
                is_announced: true,
                ..
            } => Some(vcpus),
            _ => None,
        }
    }

    /// Lets the vCPUs run. This is the only way, so that nobody forgets that the guest can have
    /// changed something.
    fn run_vcpus(&mut self, vcpus: &ThreadsHandle) {
        // They were asked to end, but possibly not told yet.
        if self.variables_fault.is_some() || !self.variables_are_active(vcpus) {
            return;
        }
        // First, so that it comes before the events that the guest causes. Nobody sees it if the
        // vCPUs were not paused, or their pause was not complete. After a reset, the last ones can
        // have been paused.
        vcpus.send_event(Event::Resumed);
        // They never run any more if they have to end.
        if !vcpus.is_ending() {
            self.has_continued = true;
            self.has_run = true;
            self.guest_runs();
        }
        vcpus.run();
    }

    /// It is decided that another VM follows. The number of resets changes together with the
    /// phase, so that nobody waits for a VM with the wrong number. The changes of the devices that wait
    /// go back to whoever wants them: this VM will not make them.
    fn begin_reset(&mut self, reason: ResetReason) -> Withdrawn {
        self.phase = Phase::Starting;
        // The requests are gone with the disks of the last VM.
        self.disk_hold = Hold::No;
        self.progress = None;
        self.statistics.count += 1;
        self.statistics.last = Some(reason);
        self.withdraw_changes()
    }

    /// The number of the VM that whoever asks for a reset now gets.
    fn boot_after_reset(&self) -> u64 {
        let is_new = match self.phase {
            Phase::Created | Phase::Starting | Phase::Finished => true,
            Phase::Running {
                is_announced,
                is_restored,
                ..
            } => !is_announced && !is_restored && self.variables_fault.is_none(),
            Phase::Prepared { .. } | Phase::Ending | Phase::Failed { .. } => false,
        };
        self.statistics.count + u64::from(!is_new)
    }

    /// Whether the VM that is complete now must not run its guest. A restored one is not what
    /// somebody wants who asks for a reset. Any other is as new as possible, so the reset is done,
    /// unless the UEFI variables have failed: then this VM never runs.
    fn ends_before_its_start(&mut self, is_restored: bool) -> bool {
        self.reset &= is_restored || self.variables_fault.is_some();
        self.must_not_start() || self.reset
    }

    /// Whether no VM may start, or not yet.
    fn must_not_start(&self) -> bool {
        self.end || self.variables_fault.is_some()
    }

    /// The error if the UEFI variables are why the machine ends.
    fn variables_error(&self) -> Option<MachineError> {
        let fault = self.variables_fault.filter(|_| self.ends_by_variables);
        fault.map(MachineError::VariablesFailed)
    }

    /// The stop of the last save, if nothing of the VM has continued since then: no vCPU, no device,
    /// and no other VM. If that is not certain, for example because the VM is about to be reset or has
    /// failed, this is `None`.
    fn unchanged_since(&self) -> Option<u64> {
        if self.end || self.ends_by_variables {
            return self.unchanged_at_end;
        }
        match &self.phase {
            Phase::Finished => self.unchanged_at_end,
            Phase::Running {
                vcpus,
                stopped: KeptStop(Some((_, stop))),
                ..
            } if !self.reset && !vcpus.is_ending() => Some(*stop),
            _ => None,
        }
    }

    fn activity(&self) -> Option<Activity> {
        if matches!(self.phase, Phase::Finished) {
            return None;
        }
        if self.is_too_late_for_reset() {
            return Some(Activity::Ending);
        }
        if matches!(self.phase, Phase::Starting) && self.statistics.count > 0 {
            return Some(Activity::Resetting);
        }
        let Some(operating) = &self.operating else {
            let is_pausing = self.disk_hold == Hold::Wanted && self.vm_state() == VmState::Running;
            return is_pausing.then_some(Activity::Pausing);
        };
        match operating.action {
            Action::Pause => Some(Activity::Pausing),
            Action::Resume => Some(Activity::Resuming),
            Action::Save => Some(Activity::Saving),
            // Nobody begins an operation for the others.
            _ => None,
        }
    }

    fn vm_state(&self) -> VmState {
        match &self.phase {
            Phase::Created => VmState::NotStarted,
            Phase::Finished => VmState::Ended,
            Phase::Failed { .. } => VmState::Failed,
            Phase::Prepared { .. } => VmState::Prepared,
            _ if self.pause_reasons().is_empty() => VmState::Running,
            _ => VmState::Paused,
        }
    }

    /// Why the vCPUs are paused. A pause that is not complete does not count.
    fn pause_reasons(&self) -> PauseReasons {
        PauseReasons {
            operator: self.hold == Hold::Complete,
            disk_error: self.disk_hold == Hold::Complete,
        }
    }

    /// Whether no other VM follows, as far as that is known already, unless the operator resets
    /// one that has failed.
    fn is_last(&self) -> bool {
        self.end
            || self.over
            || self.variables_fault.is_some() && !self.renews_variables()
            || matches!(self.vm_state(), VmState::Failed | VmState::Ended)
            || self.progress.as_ref().is_some_and(Progress::is_last)
    }

    /// What [`Machine::run`] returns, if that is known.
    fn known_result(&self) -> Option<Result<End, String>> {
        let variables = || self.variables_error().map(|e| Err(e.to_string()));
        let progress = || self.progress.as_ref()?.result();
        let result = self.result.clone();
        result.or_else(variables).or_else(progress)
    }

    /// Whether nobody can reset the machine after a failure, because [`Machine::run`] returns then.
    /// Nobody loses anything if the first VM could not start, and the caller has to know that soon.
    fn ends_with_failure(&self) -> bool {
        self.failures_are_final || !self.started || self.has_final_fault()
    }

    /// Whether it is known already that a reset would not be done. This is false if a VM has
    /// failed or is about to, and the operator can still reset it.
    fn is_too_late_for_reset(&self) -> bool {
        let has_failed = self.next_vm_failed || self.variables_fault.is_some();
        if self.end || self.over || has_failed && self.ends_with_failure() {
            return true;
        }
        // A vCPU that is left of the failed VM decides nothing any more.
        if let Phase::Failed { .. } = self.phase {
            return false;
        }
        self.progress.as_ref().is_some_and(|progress| {
            progress.ending.power_is_off()
                || self.ends_with_failure() && progress.result().is_some()
        })
    }
}

struct Shared {
    state: Mutex<State>,
    changed: Condvar,
    delays: Arc<Mutex<DelayStatistics>>,
    /// How long the control thread needs until it looks at a disk that has failed.
    #[cfg(test)]
    disk_pause_delay: Mutex<Duration>,
}

/// How [`Shared::wait_until_gone`] ended.
#[derive(Debug, PartialEq, Eq)]
enum Wait {
    Gone,
    /// The operator wants the machine to end.
    Ended,
    TimedOut,
}

impl Shared {
    fn new(phase: Phase, delays: Arc<Mutex<DelayStatistics>>, ram: RamStatus) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State {
                phase,
                end: false,
                over: false,
                next_vm_failed: false,
                // `Machine::with_stage` sets it.
                has_variables: false,
                activation: Activation::NotNeeded,
                variables_note: NoteSlot::default(),
                variables_fault: None,
                recovery: Recovery::None,
                variables_are_renewable: false,
                must_tell_not_renewable: false,
                failed_connection: 0,
                ends_by_variables: false,
                failures_are_final: false,
                reset: false,
                resets: 0,
                hold: Hold::No,
                disk_hold: Hold::No,
                disks_at_end: None,
                // `Machine::with_stage` sets it.
                lost_with_removed: LostWithRemoved::default(),
                late_events: LateEvents::default(),
                gone_devices: GoneDevices::default(),
                operating: None,
                changes: hotplug::Changes::default(),
                has_hotplug: false,
                // `Machine::with_stage` sets it.
                hotplug: HotplugState::default(),
                cancels_operations: false,
                stops: 0,
                unchanged_at_end: None,
                runs: 0,
                runner: None,
                started: false,
                has_continued: false,
                has_run: false,
                progress: None,
                result: None,
                powered_off: false,
                not_restored: false,
                statistics: ResetStatistics::default(),
                ram,
                ids: Vec::new(),
                // `Machine::with_stage` sets it.
                id: MachineId {
                    value: GenerationId::from_bytes([0; 16]),
                    is_unannounced: false,
                },
            }),
            changed: Condvar::new(),
            delays,
            #[cfg(test)]
            disk_pause_delay: Mutex::default(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        #[cfg(test)]
        port_devices::InListener::check();
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn set_phase(&self, phase: Phase) {
        let last = std::mem::replace(&mut self.lock().phase, phase);
        self.changed.notify_all();
        // Without the lock, because this can free the RAM.
        drop(last);
    }

    /// See [`MachineHandle::end`].
    fn end(&self, state: &mut State) -> bool {
        if let Phase::Finished = state.phase {
            return false;
        }
        if !state.end {
            // Before the vCPUs end, because this looks at them.
            state.unchanged_at_end = state.unchanged_since();
            if state.progress.is_some() {
                state.disks_at_end = Some(state.failed_writes());
            }
            state.end = true;
        }
        state.ports_end();
        if let Some(vcpus) = state.announced_vcpus() {
            vcpus.end();
        }
        self.changed.notify_all();
        true
    }

    /// The guest has turned its power off, so nobody has to wait for a VM any more. The vCPUs
    /// would learn it from the control thread, but a device can block that.
    fn power_is_off(&self) {
        let state = self.lock();
        if let Some(vcpus) = state.announced_vcpus() {
            vcpus.end();
        }
        drop(state);
        self.changed.notify_all();
    }

    /// Handles a notice of the thread `variables`. After a fault, no vCPU gets a reply before this has
    /// returned, so none of them can continue with a wrong one. This must not make system calls that
    /// this thread may not make.
    fn note_variables(&self, notice: Notice) {
        let mut state = self.lock();
        match notice {
            Notice::Delayed => {
                if let Some(vcpus) = state.announced_vcpus() {
                    vcpus.send_event(Event::VariablesDelayed);
                }
            }
            Notice::Note(note) => {
                *state.variables_note.lock() = Some(note);
                // Otherwise, or if that VM ends first, `Machine::run_threads`, `Machine::run` or
                // `Machine::report_variables_note` tells it.
                if let Some(vcpus) = state.announced_vcpus() {
                    vcpus.report_variables_note();
                }
            }
            Notice::Activated => state.variables_have_begun(),
            // One that was told before the variables were back says nothing about the new process.
            Notice::Failed { connection, .. } if connection <= state.failed_connection => {}
            Notice::Failed { fault, connection } => {
                state.failed_connection = connection;
                state.variables_have_failed(fault);
            }
            Notice::NotRenewable => {
                state.variables_are_renewable = false;
                // Nobody has to wait for a reset any more.
                if state.recovery == Recovery::Possible {
                    state.recovery = Recovery::None;
                }
                match state.announced_vcpus() {
                    Some(vcpus) => vcpus.send_event(Event::VariablesNotRenewable),
                    None => state.must_tell_not_renewable = true,
                }
            }
        }
        drop(state);
        self.changed.notify_all();
    }

    /// See [`MachineHandle::status`].
    fn status(&self) -> MachineStatus {
        /// A guest that resets itself all the time must not keep the caller here.
        const LOOKS: u32 = 3;
        let mut looks = 0;
        loop {
            looks += 1;
            let (mut status, devices) = self.status_without_devices();
            #[cfg(test)]
            tests::hook::reach(tests::hook::Point::StatusRead);
            let Some(devices) = devices else {
                return status;
            };
            match devices.health() {
                Ok(health) => {
                    status.devices = health;
                    return status;
                }
                // The VM has ended since the look at its state.
                Err(_) if looks < LOOKS => {}
                Err(_) => {
                    status.vcpus.clear();
                    return status;
                }
            }
        }
    }

    /// The devices are those to look at next. Dropping the last reference to one can take long, so
    /// nobody may have the lock then.
    fn status_without_devices(&self) -> (MachineStatus, Option<Devices>) {
        let state = self.lock();
        let (threads, devices) = match &state.phase {
            Phase::Running {
                threads, source, ..
            } => (threads.clone(), Some(source.devices.clone())),
            _ => (Vec::new(), None),
        };
        let vm_state = state.vm_state();
        let status = MachineStatus {
            state: vm_state,
            pause_reasons: match vm_state {
                VmState::Paused => state.pause_reasons(),
                _ => PauseReasons::default(),
            },
            has_started: state.started || matches!(state.phase, Phase::Running { .. }),
            activity: state.activity(),
            boot: state.statistics.count,
            vcpus: threads,
            devices: Vec::new(),
            variables: state.has_variables.then(|| match state.variables_fault {
                None => Health::Works,
                Some(fault) => Health::Failed(fault.to_string()),
            }),
            variables_can_restart: state.variables_can_restart(),
            resets: state.statistics.clone(),
            error: state.known_result().and_then(Result::err),
        };
        (status, devices)
    }

    /// What the VM and its devices tell about a save. All of it belongs to the same VM.
    fn facts(&self) -> Facts {
        let mut gone: Option<Devices> = None;
        loop {
            let state = self.lock();
            let mut facts = Facts {
                state: state.vm_state(),
                state_since: None,
                busy_since: state.operating.as_ref().map(|o| o.since),
                variables_fault: state.after_variables_fault(),
                tsc_is_unknown: false,
                devices: Vec::new(),
            };
            let exists = facts.state.exists();
            if exists && matches!(state.known_result(), Some(Err(_))) {
                // It only has to end first, which can take long.
                facts.state = VmState::Failed;
            }
            let mut devices = None;
            match &state.phase {
                Phase::Failed { since } => facts.state_since = Some(*since),
                Phase::Running { source, .. } => {
                    facts.tsc_is_unknown = source.vm.tsc_frequency().is_none();
                    devices = Some(source.devices.clone());
                }
                _ => {}
            }
            // Dropping the last reference to a device can take long.
            drop(state);
            #[cfg(test)]
            tests::hook::reach(tests::hook::Point::StateRead);
            let Some(devices) = devices else {
                return facts;
            };
            match devices.facts() {
                Ok(devices) => {
                    facts.devices = devices;
                    return facts;
                }
                // This was the second look, so it already tells what is known about the end.
                Err(_) if gone.is_some_and(|gone| gone.is_same(&devices)) => return facts,
                // The VM has ended since the look at its state.
                Err(_) => gone = Some(devices),
            }
        }
    }

    /// Whether a save keeps the VM, or what is left of it.
    fn is_held_by_save(&self) -> bool {
        self.lock().operating.as_ref().is_some_and(|o| o.has_vm)
    }

    /// Waits until `is_gone` returns true. Nothing tells when a reference is dropped, so
    /// this looks from time to time. It does so without the lock, because dropping the last
    /// reference can take long. If `can_be_ended`, a request of the operator to end stops this, and so does
    /// a failure of the UEFI variables.
    fn wait_until_gone(
        &self,
        mut is_gone: impl FnMut() -> bool,
        timeout: Duration,
        can_be_ended: bool,
    ) -> Wait {
        const LONGEST: Duration = Duration::from_millis(20);
        // Without one if it is too far in the future.
        let deadline = Instant::now().checked_add(timeout);
        let mut interval = Duration::from_micros(100);
        loop {
            // Before the other reasons, so that the last look is after the deadline.
            let left = deadline.map_or(Duration::MAX, |deadline| {
                deadline.saturating_duration_since(Instant::now())
            });
            if is_gone() {
                return Wait::Gone;
            }
            let state = self.lock();
            if can_be_ended && state.gives_up() {
                return Wait::Ended;
            }
            if left.is_zero() {
                return Wait::TimedOut;
            }
            // A request that comes now wakes this up, because the lock is held until then.
            let _ = self.changed.wait_timeout(state, left.min(interval));
            interval = (interval * 2).min(LONGEST);
        }
    }

    /// Waits until the next VM may start. Returns false if there must not be one.
    fn wait_for_start(&self, start: Option<Instant>) -> bool {
        let mut state = self.lock();
        loop {
            if state.gives_up() {
                return false;
            }
            let left = start.map(|s| s.saturating_duration_since(Instant::now()));
            match left {
                // The operator does not have to wait.
                Some(left) if !left.is_zero() && !state.reset => {
                    let result = self.changed.wait_timeout(state, left);
                    state = result.unwrap_or_else(PoisonError::into_inner).0;
                }
                _ => return true,
            }
        }
    }
}

/// What did not happen in time.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum LateAnswer {
    /// The vCPUs with these IDs did not answer, for example because a device blocks them, or
    /// because they wait for I/O.
    Vcpus(Vec<u32>),
    /// The vCPUs are paused, but the control thread did not finish its work, for example because
    /// a device blocks it.
    ControlThread,
    /// The VM is being reset, and the next one did not start. Or the VM was restored, and did not
    /// begin to continue.
    NextVm,
}

/// Why the VM was not paused or reset, or did not continue in time.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum OperationError {
    /// This is not possible in this state. Nothing was changed.
    NotAllowed(VmState),
    /// Another thread pauses, resumes or saves the VM at the moment. Nothing was changed.
    /// [`MachineHandle::change_generation_id`] also returns this while the VM starts or is reset.
    Busy,
    /// The VM ends or has failed, and no other one follows without the operator.
    Ended,
    /// Somebody has called [`MachineHandle::cancel_operations`]. The VM is as before.
    Canceled,
    /// The time was over, and the VM is as before: a pause is withdrawn, so the VM runs. After a
    /// resume, it is still paused.
    TimedOut(LateAnswer),
    /// The VM is not paused any more, but the time was over before the vCPUs with these IDs ran.
    /// They follow as soon as the host lets them. If the VM was reset meanwhile, the next one may
    /// not have started yet. Only [`MachineHandle::resume`] returns this.
    ResumedLate(Vec<u32>),
    /// The VM had begun to continue, and then it ended or failed. Its devices, or its guest, may
    /// have done something, so data that were saved before are not its newest state any more. Only
    /// [`MachineHandle::resume`] returns this.
    ResumeInterrupted,
    /// The thread that calls [`Machine::run`] cannot pause, resume or save the VM, for example in
    /// [`Config::on_event`], because this waits for that thread. Nothing was changed.
    WrongThread,
}

impl fmt::Display for OperationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAllowed(state) => write!(f, "the VM {state}"),
            Self::Busy => write!(f, "another operation is not finished yet"),
            Self::Ended => write!(f, "the VM is ending"),
            Self::Canceled => write!(f, "the operation was canceled"),
            Self::TimedOut(LateAnswer::Vcpus(ids)) => ThreadsError::NoAnswer(ids.clone()).fmt(f),
            Self::TimedOut(LateAnswer::ControlThread) => {
                write!(f, "the control thread did not answer in time")
            }
            Self::TimedOut(LateAnswer::NextVm) => {
                write!(f, "the VM did not start in time")
            }
            Self::ResumedLate(ids) => {
                write!(f, "the VM continues, but vCPUs {ids:?} did not run in time")
            }
            Self::ResumeInterrupted => {
                write!(
                    f,
                    "the VM had begun to continue, and then it ended or failed"
                )
            }
            Self::WrongThread => {
                write!(f, "the thread that runs the VM cannot wait for it")
            }
        }
    }
}

impl Error for OperationError {}

/// The right to pause, resume and save the VM, which only one thread has at a time.
///
/// Dropping this gives the right back. If this has not paused the VM completely then, whatever the
/// reason is, the vCPUs run again, unless a disk has paused them. This is decided under one lock, so
/// a pause that has failed leaves nothing behind for the next VM or the next operation.
struct Operation<'a> {
    shared: &'a Shared,
    /// [`State::runs`] when the operation began. Afterwards, the machine can end and start
    /// again, and the operation must not have an effect on that VM.
    runs: u64,
    /// [`State::resets`] when it began, if a later reset cancels it.
    resets: Option<u64>,
    /// Whether [`State::cancels_operations`] still counts. It does not when the guest may already
    /// run because of this.
    can_be_canceled: bool,
}

impl Drop for Operation<'_> {
    fn drop(&mut self) {
        let mut state = self.shared.lock();
        if state.hold != Hold::Complete {
            state.hold = Hold::No;
            if let Some(vcpus) = state.announced_vcpus().cloned() {
                state.continue_if_allowed(&vcpus);
            }
        }
        state.operating = None;
        state.look_at_changes();
    }
}

impl<'a> Operation<'a> {
    /// Fails if the VM does not allow this action now.
    fn begin(shared: &'a Shared, action: Action) -> Result<Self, OperationError> {
        let mut state = shared.lock();
        if state.runner == Some(thread::current().id()) {
            return Err(OperationError::WrongThread);
        }
        let now = state.vm_state();
        let exists = now.exists();
        if exists && state.is_last() {
            return Err(OperationError::Ended);
        }
        if exists && state.operating.is_some() {
            return Err(OperationError::Busy);
        }
        let is_paused_by_disk = now == VmState::Paused && !state.pause_reasons().operator;
        if !now.allows(action) && !(action == Action::Pause && is_paused_by_disk) {
            return Err(OperationError::NotAllowed(now));
        }
        state.operating = Some(Operating {
            action,
            since: Instant::now(),
            has_vm: false,
            lets_guest_run: false,
        });
        Ok(Self {
            shared,
            runs: state.runs,
            resets: (action == Action::Save).then_some(state.resets),
            can_be_canceled: true,
        })
    }

    /// Fails if the VM of this operation has ended, or no other one follows it. The machine can
    /// even have been started again. A reset also ends a save. Also fails if this was canceled.
    fn check(&self, state: &State) -> Result<(), OperationError> {
        if self.is_last(state) || self.is_reset(state) {
            return Err(OperationError::Ended);
        }
        if state.cancels_operations && self.can_be_canceled {
            return Err(OperationError::Canceled);
        }
        Ok(())
    }

    /// Why a wait has ended without its result.
    fn late(&self, answer: LateAnswer) -> OperationError {
        match self.check(&self.shared.lock()) {
            Err(OperationError::Canceled) => OperationError::Canceled,
            _ => OperationError::TimedOut(answer),
        }
    }

    /// See [`MachineHandle::cancel_operations`].
    fn is_canceled(&self) -> bool {
        self.shared.lock().cancels_operations
    }

    fn is_last(&self, state: &State) -> bool {
        state.is_last() || state.runs != self.runs
    }

    /// The error if a VM that was allowed to continue does not run in time. It is only late if another
    /// one can still come.
    fn resumed_late(&self, state: &State) -> OperationError {
        // The lock was free since the last look, so the machine can also have its result by now.
        match self.is_last(state) || state.next_vm_failed {
            true => OperationError::ResumeInterrupted,
            false => OperationError::ResumedLate(state.ids.clone()),
        }
    }

    /// Whether a reset of the operator has ended this.
    fn is_reset(&self, state: &State) -> bool {
        self.resets.is_some_and(|resets| resets != state.resets)
    }

    /// Waits until there is a VM that does not end already, and returns with the lock. The
    /// result keeps the VM alive, so it has to be dropped before the next wait.
    fn wait_for_vm(
        &self,
        limit: &Limit<'_>,
    ) -> Result<(MutexGuard<'a, State>, ThreadsHandle), OperationError> {
        loop {
            // Before the look at the state, so that the last one is after the end of the limit.
            let is_over = limit.is_over();
            let state = self.shared.lock();
            self.check(&state)?;
            if let Some(vcpus) = state.announced_vcpus()
                && !vcpus.is_ending()
            {
                let vcpus = vcpus.clone();
                return Ok((state, vcpus));
            }
            if is_over {
                return Err(OperationError::TimedOut(LateAnswer::NextVm));
            }
            let left = limit.next_look().map_or(REPEAT, |look| {
                look.saturating_duration_since(Instant::now())
            });
            // A vCPU that fails while the VM ends already does not wake this up.
            let _ = self.shared.changed.wait_timeout(state, left.min(REPEAT));
        }
    }

    /// Pauses the VM. If it is reset meanwhile, this pauses the next one before its first
    /// instruction. Otherwise a guest that resets itself all the time could never be paused.
    ///
    /// `limit` has to end soon after this was canceled ([`Self::is_canceled`]).
    fn pause(&self, limit: &Limit<'_>) -> Result<(), OperationError> {
        let mut state = self.shared.lock();
        self.check(&state)?;
        state.hold = Hold::Wanted;
        state.guest_stops();
        state.look_at_changes();
        drop(state);
        #[cfg(test)]
        tests::hook::reach(tests::hook::Point::PauseWanted);
        loop {
            let (state, vcpus) = self.wait_for_vm(limit)?;
            vcpus.pause();
            drop(state);
            let paused = limit.wait(
                |look| vcpus.wait_until_paused(look),
                |e| matches!(e, ThreadsError::NoAnswer(_)),
            );
            let is_ending = match paused {
                Err(ThreadsError::NoAnswer(ids)) => {
                    return Err(self.late(LateAnswer::Vcpus(ids)));
                }
                Err(ThreadsError::Ended) => true,
                Ok(()) => match limit.wait(
                    |look| vcpus.wait_for_control(look),
                    |e| *e == RecvTimeoutError::Timeout,
                ) {
                    Err(RecvTimeoutError::Timeout) => {
                        return Err(self.late(LateAnswer::ControlThread));
                    }
                    Err(RecvTimeoutError::Disconnected) => true,
                    Ok(()) => false,
                },
            };
            #[cfg(test)]
            tests::hook::reach(tests::hook::Point::Paused);
            if !is_ending {
                let mut state = self.shared.lock();
                // Somebody can have asked for the end or a reset just now, but not after this.
                if vcpus.is_paused() {
                    if state.cancels_operations {
                        return Err(OperationError::Canceled);
                    }
                    state.hold = Hold::Complete;
                    if let Some(operating) = &mut state.operating {
                        operating.lets_guest_run = operating.action == Action::Save;
                    }
                    vcpus.send_event(Event::PauseReasonsChanged(state.pause_reasons()));
                    drop(state);
                    #[cfg(test)]
                    tests::hook::reach(tests::hook::Point::PauseDone);
                    return Ok(());
                }
            }
            // Here, `vcpus` is dropped without the lock, because this can free the RAM.
        }
    }

    /// Lets the vCPUs run again. During a reset, this first waits for the next VM. Until then,
    /// nothing changes, so the VM stays paused if that fails. But if a save had stopped the devices
    /// and they continue already, the VM or the next one always runs: the saved data are not its
    /// newest state any more.
    ///
    /// Needs the operation alone, so nobody can still have a proof that the vCPUs are paused
    /// ([`Self::paused`]).
    ///
    /// This only removes these reasons for the pause. If there is another one, no vCPU runs, and
    /// this does not wait for them.
    fn resume(
        &mut self,
        mut reasons: PauseReasons,
        limit: &Limit<'_>,
    ) -> Result<(), OperationError> {
        let mut state = self.shared.lock();
        self.check(&state)?;
        let is_prepared = matches!(state.phase, Phase::Prepared { .. });
        if is_prepared {
            // It is not paused, so there is only one thing that this can mean.
            reasons = PauseReasons::OPERATOR;
        } else if !reasons.overlaps(state.pause_reasons()) {
            return Err(OperationError::NotAllowed(state.vm_state()));
        }
        if let Phase::Prepared { continues } = &mut state.phase {
            *continues = true;
            self.can_be_canceled = false;
            self.shared.changed.notify_all();
        }
        drop(state);
        #[cfg(test)]
        tests::hook::reach(tests::hook::Point::ResumeWanted);
        let (mut state, vcpus) = loop {
            let (mut state, vcpus) = match self.wait_for_vm(limit) {
                // [`Machine::run`] has the VM now, and nobody can stop that.
                Err(OperationError::TimedOut(_)) if is_prepared => {
                    let state = self.shared.lock();
                    return Err(match self.resumed_late(&state) {
                        OperationError::ResumeInterrupted if !state.has_continued => {
                            OperationError::Ended
                        }
                        error => error,
                    });
                }
                Err(OperationError::Ended) if is_prepared && self.shared.lock().has_continued => {
                    return Err(OperationError::ResumeInterrupted);
                }
                // The devices have continued, and then the VM was reset. Even if the next one could
                // not be created, the one after it does not stay paused.
                Err(error) if !is_prepared && !self.can_be_canceled => {
                    let mut state = self.shared.lock();
                    // Also right if the machine was started again: nobody else can have paused
                    // that VM, because this operation is not over.
                    state.hold = Hold::No;
                    return Err(match error {
                        OperationError::TimedOut(_) => self.resumed_late(&state),
                        _ => OperationError::ResumeInterrupted,
                    });
                }
                result => result?,
            };
            let stopped = match &mut state.phase {
                Phase::Running { stopped, .. } if reasons.operator => stopped.0.take(),
                _ => None,
            };
            if stopped.is_none() {
                break (state, vcpus);
            }
            // The devices continue first (S-L2). That can take some time, and the VM can be reset
            // meanwhile.
            self.can_be_canceled = false;
            if let Some(operating) = &mut state.operating {
                operating.lets_guest_run = true;
            }
            // If it was reset before it continued, nothing has said so yet.
            state.has_continued = true;
            // Today, this changes no result, but do not rely on that. Either a guest of this process has
            // run already, or this VM comes from a reset and its guest has never run. Its devices have no
            // requests then, and cannot change a disk before the vCPUs continue, which sets it too. That
            // would be different if, for example, a device could be added to a VM that waits.
            state.has_run = true;
            drop(state);
            drop(stopped);
        };
        if reasons.operator {
            state.hold = Hold::No;
        }
        let mut disks = None;
        if reasons.disk_error {
            state.disk_hold = Hold::No;
            if let Phase::Running { source, .. } = &state.phase {
                disks = source.devices.root().ok().flatten();
            }
        }
        state.continue_if_allowed(&vcpus);
        state.look_at_changes();
        // With the lock, so that a disk that fails again at once pauses the VM after this.
        let list = disks.as_ref().map(|root| root.list());
        for (_, function) in list.iter().flat_map(|list| list.functions()) {
            function.retry_failed_io();
        }
        let runs = state.may_run();
        drop(state);
        // Without the lock, because this can have to free the devices.
        drop((list, disks));
        #[cfg(test)]
        tests::hook::reach(tests::hook::Point::Resumed);
        if !runs {
            self.wait_for_disks(reasons.disk_error, limit);
            return Ok(());
        }
        self.wait_for_variables(limit)?;
        let running = limit.wait(
            |look| vcpus.wait_until_running(look),
            |e| matches!(e, ThreadsError::NoAnswer(_)),
        );
        match running {
            Ok(()) => {
                self.wait_for_disks(reasons.disk_error, limit);
                Ok(())
            }
            Err(ThreadsError::NoAnswer(ids)) => Err(OperationError::ResumedLate(ids)),
            Err(ThreadsError::Ended) => {
                // From the decision to end, also if it has no result yet. After the end, the phase
                // tells it until the machine is started again, and the number of the run after that:
                // the next run waits for `vcpus`, but it can have begun.
                let state = self.shared.lock();
                if self.is_last(&state) || state.next_vm_failed {
                    return Err(OperationError::ResumeInterrupted);
                }
                // A reset. The next VM is not paused.
                Ok(())
            }
        }
    }
}

impl Operation<'_> {
    /// If a disk pauses the VM again, waits until that is complete, so that whoever has resumed it
    /// finds the reason. For disks that try their failed requests again, this first waits for all the
    /// results, but not for longer than [`DISK_ANSWER`]. Nothing depends on any of this, so there is no
    /// error.
    fn wait_for_disks(&self, tried: bool, limit: &Limit<'_>) {
        #[cfg(test)]
        tests::hook::reach(tests::hook::Point::WaitsForDisks);
        let start = Instant::now();
        loop {
            let is_over = limit.is_over();
            let state = self.shared.lock();
            // First, because a disk that fails again is in one of the two at any time.
            // After a reset, these are the disks of the next VM, which have nothing to try.
            let disks = state.progress.as_ref().map(|p| &p.disks);
            let tries = tried
                && start.elapsed() < DISK_ANSWER
                && disks.is_some_and(PausingDisks::is_trying);
            // After a failure, the control thread needs a moment until it wants the pause, however
            // much of the time is over. A VM that ends or is reset is not paused any more.
            let has_failed = tried
                && state.disk_waits()
                && state.announced_vcpus().is_some_and(|v| !v.is_ending());
            let may_pause =
                state.disk_hold == Hold::No && !state.cancels_operations && (tries || has_failed);
            let waits = state.disk_hold == Hold::Wanted || may_pause;
            if !waits || is_over || self.is_last(&state) {
                return;
            }
            // Nobody tells that a disk works.
            let _ = self.shared.changed.wait_timeout(state, DISK_LOOK);
        }
    }
}

/// The VM may have continued or was reset after the save, so the saved data are not its newest state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChangedSinceSave;

impl fmt::Display for ChangedSinceSave {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the VM has continued, was reset or has failed after the save")
    }
}

impl Error for ChangedSinceSave {}

/// Why the power button was not pressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerButtonError {
    /// The VM does not run, for example because it was restored and waits, or was already asked to
    /// end.
    NotRunning,
    /// The VM is starting, for example during a reset. The caller can try again later.
    Starting,
    /// The VM is ending, or it ends soon because the guest or [`MachineHandle::reset`] has asked
    /// for that. It is not known yet whether another VM follows, because the guest can turn its
    /// power off at the same time. The caller can try again, and then learns more.
    Ending,
    /// The guest has not enabled the event of the button, for example early during its boot. The
    /// caller can try again later. Only [`MachineHandle::ask_to_turn_off`] returns this.
    NotEnabled,
    /// The VM is being saved. The button would change it. The caller can try again later.
    Saving,
}

impl fmt::Display for PowerButtonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotRunning => "the VM does not run",
            Self::Starting => "the VM is starting, so it cannot react to the power button yet",
            Self::Ending => "the VM is ending, so it cannot react to the power button",
            Self::NotEnabled => "the guest does not react to the power button yet",
            Self::Saving => "the VM is being saved, so it cannot react to the power button",
        })
    }
}

impl Error for PowerButtonError {}

/// Controls a [`Machine`] from other threads.
#[derive(Clone)]
pub struct MachineHandle(Arc<Shared>);

impl fmt::Debug for MachineHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MachineHandle").finish_non_exhaustive()
    }
}

impl MachineHandle {
    /// Ends the VM without asking the guest, also during a reset and while its RAM is
    /// prepared. This does not wait.
    ///
    /// [`Machine::run`] returns soon. If a device blocks a vCPU, or the vCPU does not end for
    /// another reason, it returns [`MachineError::NotEnded`] after about 30 seconds, and at
    /// most 32. That time begins with the first reason to end, which can also be a reset, a
    /// power off or a failure, and nothing extends it. There is no limit if a device blocks the
    /// thread that calls [`Machine::run`]: with a lock that it holds while it blocks a vCPU
    /// ([`Device`](crate::bus::Device)), or because it takes long to drop the device.
    ///
    /// Although this returned true, the result of [`Machine::run`] is not always
    /// [`End::Requested`]: it is [`End::PoweredOff`] if the guest turned its power off at the
    /// same time, and an error if something failed. A VM in [`VmState::Failed`] ends with its
    /// error.
    ///
    /// Before the first call of [`Machine::run`], that call will return at once. After
    /// [`Machine::run`] has returned, this does nothing and returns false: the request would
    /// otherwise end a VM that is started much later. Whoever starts the VM again at the
    /// same time has to repeat it.
    pub fn end(&self) -> bool {
        self.0.end(&mut self.0.lock())
    }

    /// Ends the VM like [`Self::end`], unless it has started ([`Self::has_started`]). Returns
    /// whether it had. This is decided at one moment, so a guest that starts at the same time is
    /// either not lost, or never starts.
    ///
    /// Here, a restored VM has started as soon as its devices may continue, because they can change
    /// its disks from then on. Its power button can need a moment longer. A VM that waits for the
    /// process that keeps its UEFI variables has not started.
    pub fn end_unless_started(&self) -> bool {
        let mut state = self.0.lock();
        if (state.started || state.has_continued) && !state.waits_for_variables() {
            return true;
        }
        self.0.end(&mut state);
        false
    }

    /// Whether anything of the VM may have continued: a device of a restored VM, which can change its
    /// disks, or a guest. As long as this is false, saved data can be restored again.
    pub fn has_continued(&self) -> bool {
        self.0.lock().has_continued
    }

    /// Whether [`Self::has_continued`] is only true because the process that keeps the UEFI variables was
    /// asked to begin. No device of the VM has continued and no guest has run, so the disks are as they
    /// were. The variables can have changed.
    pub fn has_only_begun_variables(&self) -> bool {
        let state = self.0.lock();
        state.has_continued && !state.has_run
    }

    /// Whether nothing of the VM has continued since this save, so the saved data are its newest
    /// state. This stays true if the VM then ends. It is false as soon as a resume lets a device or a
    /// vCPU continue, whether that then succeeds or not, and as soon as anybody asks for a reset. A
    /// resume that fails or is canceled before that changes nothing. Also false if it is not certain.
    pub fn is_unchanged_since(&self, moment: SavedMoment) -> bool {
        self.0.lock().unchanged_since() == Some(moment.stop)
    }

    /// Ends the VM like [`Self::end`], but only if [`Self::is_unchanged_since`] is true. This is
    /// decided at one moment, so a VM that somebody resumes at the same time is either not ended, or
    /// never continues.
    pub fn end_if_unchanged_since(&self, moment: SavedMoment) -> Result<bool, ChangedSinceSave> {
        let mut state = self.0.lock();
        match state.unchanged_since() == Some(moment.stop) {
            true => Ok(self.0.end(&mut state)),
            false => Err(ChangedSinceSave),
        }
    }

    /// Pauses the VM: when this returns, no vCPU executes an instruction until
    /// [`Self::resume`], and all changes that the guest has asked for are done. The clocks go
    /// on (D-7), and so do the devices.
    ///
    /// If the VM is reset before that, by the guest or the operator, this waits for the next
    /// one and pauses it before its first instruction. While the VM is paused, [`Self::end`] and
    /// [`Self::press_power_button`] work as usual. After [`Self::reset`], the next VM is paused
    /// before its first instruction, because the reason for the pause is still there. There is
    /// no other [`Event::Paused`] then.
    ///
    /// If this fails for any reason, the VM is not paused, and continues unless it ends. A pause
    /// waits for the I/O that a vCPU waits for (S-E7), so a slow disk can make it fail. If the
    /// guest turns its power off or the VM fails, this stops waiting at once
    /// ([`OperationError::Ended`]).
    ///
    /// Only one thread can pause, resume or save the VM at a time, and pauses are not counted. A
    /// pause of a VM that is paused is therefore an error: whoever has paused it could resume it at
    /// any time. If only a disk has paused it ([`PauseReasons::disk_error`]), this adds the other
    /// reason, and the VM then stays paused when the disk works again.
    pub fn pause(&self, timeout: Duration) -> Result<(), OperationError> {
        let limit = Limit::new(timeout);
        let operation = Operation::begin(&self.0, Action::Pause)?;
        operation.pause(&limit.unless(&|| operation.is_canceled()))
    }

    /// Lets a paused VM continue. Returns when all vCPUs can run. During a reset, this waits for
    /// the next VM.
    ///
    /// If that takes too long ([`OperationError::TimedOut`]), the VM is still paused. If the
    /// vCPUs do ([`OperationError::ResumedLate`]), it is not, because some of them can run
    /// already. That is also the error if the VM is reset after its devices have continued, and the
    /// next one does not start in time. If there is no next one, or the VM ends or fails, the error
    /// is [`OperationError::ResumeInterrupted`]. But if somebody has reset it, and the
    /// creation of the next VM has begun before this decides the result, this is a success. It does not
    /// wait for that VM when the vCPUs could run, so the creation can still fail after the success. If a
    /// VM has failed and its reset was accepted, but has not begun, this is
    /// [`OperationError::ResumeInterrupted`], although another VM follows.
    ///
    /// This only removes [`PauseReasons::operator`]. If a disk has paused the VM too, it stays paused,
    /// and if that is the only reason, this is an error. See [`Self::resume_from`].
    pub fn resume(&self, timeout: Duration) -> Result<(), OperationError> {
        self.resume_from(PauseReasons::OPERATOR, timeout)
    }

    /// Removes these reasons for the pause of the VM, and lets it continue like [`Self::resume`] if
    /// no other one is left. If the VM has none of them, the error is
    /// [`OperationError::NotAllowed`]. A VM that was restored and waits has no reasons, and always
    /// continues.
    ///
    /// With [`PauseReasons::disk_error`], the disks try their failed requests again, also if the VM
    /// stays paused. If one fails again, the VM is paused again, but this is a success nevertheless:
    /// [`Self::status`] tells it then. For that, this waits until all these requests have a
    /// result, but only for up to a second. If one needs longer to fail, or another one fails later,
    /// only the events tell it, and a later status. If it is known that one has failed again, this
    /// waits until the VM is paused, also after that second, but not for longer than `timeout`.
    pub fn resume_from(
        &self,
        reasons: PauseReasons,
        timeout: Duration,
    ) -> Result<(), OperationError> {
        let limit = Limit::new(timeout);
        Operation::begin(&self.0, Action::Resume)?.resume(reasons, &limit)
    }

    /// The writes that failed and have no result, of all disks with
    /// [`WriteErrors::Pause`](crate::virtio::WriteErrors::Pause). Before the end of the VM, those of now.
    /// Once [`Self::end`] has decided that nothing of the VM continues, those of that moment: what
    /// happens to a disk after that does not count. If the guest has turned its power off or the VM has
    /// failed, those of the moment when nothing of it runs any more, so what fails or has a result
    /// until then still counts.
    ///
    /// The writes of removed disks also count if their cleanup finds them after that moment, unless they
    /// are in another list already.
    pub fn failed_writes(&self) -> FailedWrites {
        let state = self.0.lock();
        let Some(mut decided) = state.disks_at_end.clone() else {
            return state.failed_writes();
        };
        let FailedWrites {
            waiting,
            unknown,
            dropped,
            removed,
        } = &mut decided;
        let mut later = state.lost_with_removed.slots();
        // A removal can still end after the VM, and it moves the writes of its disk to that list.
        later.retain(|slot| {
            let mut others = waiting.iter().chain(&*unknown).chain(&*dropped);
            removed.contains(slot) || !others.any(|other| other == slot)
        });
        *removed = later;
        decided
    }

    /// Cancels a pause, a resume or a save that is not finished, and refuses new ones, until
    /// [`Machine::run`] returns. They fail with [`OperationError::Canceled`]. This does not wait.
    /// It is for somebody who is about to end the VM, and must know whether its guest can still do
    /// something for that.
    ///
    /// Returns true if the guest does not run, and never will again. Otherwise it runs, or will
    /// soon: a pause is withdrawn, also the one of a save, and a resume that has let the first vCPU
    /// or the devices of a saved VM continue is not canceled any more. Such a resume, and one of a
    /// restored VM, can still take some time, and so can the end of a save.
    ///
    /// This is also true if the VM still waits for the process that keeps its UEFI variables, although
    /// [`Self::has_continued`] can be true then. A resume that waits for that ends with
    /// [`OperationError::ResumeInterrupted`].
    ///
    /// From now on, no disk pauses the VM ([`PauseReasons::disk_error`]), but one that has done so
    /// already keeps it paused.
    pub fn cancel_operations(&self) -> bool {
        let mut state = self.0.lock();
        state.cancels_operations = true;
        state.withdraw_disk_pause();
        self.0.changed.notify_all();
        // Nothing has run, and `State::run_vcpus` refuses it from now on.
        if state.waits_for_variables() {
            return true;
        }
        // The operations look at this under the same lock before they change it.
        if let Some(operating) = &state.operating
            && operating.lets_guest_run
        {
            // A save only takes its own pause back, but a resume goes on.
            if operating.action == Action::Save && state.disk_hold == Hold::Complete {
                return true;
            }
            state.disk_hold = Hold::No;
            return false;
        }
        match state.vm_state() {
            VmState::Prepared => !matches!(state.phase, Phase::Prepared { continues: true }),
            state => state == VmState::Paused,
        }
    }

    /// What the VM is doing now.
    pub fn state(&self) -> VmState {
        self.0.lock().vm_state()
    }

    /// Everything about the VM that an operator can want to see, as it is at one moment. Only the
    /// devices are looked at after that, so they can be newer. This changes nothing, and waits only
    /// as [`Self::blockers`] does.
    pub fn status(&self) -> MachineStatus {
        self.0.status()
    }

    /// Why the VM cannot be saved or migrated now, or an empty list. This changes nothing. It does
    /// not wait either, except that it can have to free the devices if the VM ends at the same
    /// time, and then waits for the end of their threads. I/O counts if it takes longer than
    /// `io_limit`, which is [`IO_LIMIT`](crate::blockers::IO_LIMIT) for a save.
    ///
    /// The list can be out of date when the caller gets it, so it promises nothing. While there is
    /// no VM, or its devices are gone already, the reasons that belong to them are missing. **An
    /// empty list therefore does not mean that the VM can be saved** during its first start and
    /// during a reset, and when it ends without an error. If it ends because of an error, the list
    /// has [`Code::VmFailed`](crate::blockers::Code::VmFailed) as soon as that is known.
    pub fn blockers(&self, io_limit: Duration) -> Vec<Blocker> {
        self.0.facts().blockers(io_limit, Instant::now())
    }

    /// Resets the VM without asking the guest. This does not wait. During a reset, the next
    /// VM starts without a delay. A paused VM stays paused ([`Self::pause`]), and one that has
    /// failed is replaced. A save that is not finished is canceled. The errors are
    /// [`OperationError::NotAllowed`], and [`OperationError::Ended`] if it is decided already that
    /// no other VM follows: the guest has turned its power off, [`Self::end`] was called, or
    /// [`Config::failure_timeout`] is over.
    ///
    /// Until the start of a VM is complete, that start is what was asked for. This then
    /// succeeds, but there is no [`Event::Reset`], and [`ResetStatistics::count`] stays the
    /// same. The start is complete when the vCPUs run, or when the VM is ready but stays paused.
    /// A reset of a paused VM is therefore a real one, also if its guest has not executed
    /// anything yet.
    ///
    /// In all other cases, there is a reset after a success, unless something that counts more
    /// happens before the VM has ended: the guest turns its power off, somebody calls
    /// [`Self::end`], or a vCPU fails and [`Config::failure_timeout`] is 0. A reset that begins
    /// but fails leads to [`VmState::Failed`], or to the error of [`Machine::run`] without that
    /// time.
    ///
    /// Returns the number of the VM to wait for ([`MachineStatus::boot`]). The reset is complete
    /// with the [`Event::Started`] of that VM or of a later one.
    pub fn reset(&self) -> Result<u64, OperationError> {
        let mut state = self.0.lock();
        let now = state.vm_state();
        if !now.allows(Action::Reset) {
            return Err(OperationError::NotAllowed(now));
        }
        if state.is_too_late_for_reset() {
            return Err(OperationError::Ended);
        }
        let boot = state.boot_after_reset();
        if let Some(vcpus) = state.announced_vcpus() {
            vcpus.end();
        }
        state.reset = true;
        state.resets += 1;
        self.0.changed.notify_all();
        Ok(boot)
    }

    /// Presses the power button ([`PowerManagement::press_power_button`]). This does not
    /// wait: during a reset, which can take long, it is an error.
    ///
    /// The button belongs to the VM that runs. If the guest or [`Self::reset`] resets it
    /// before the guest has handled the button, or at the same time, this was successful, but
    /// the next VM does not know about it. Whoever waits for the guest to turn its power off
    /// has to press the button again after a reset.
    pub fn press_power_button(&self) -> Result<(), PowerButtonError> {
        self.with_power(|power, _| power.press_power_button())
    }

    /// Presses the power button like [`Self::press_power_button`], but only if the guest has
    /// enabled its event. Otherwise the guest would forget it, which is an error here.
    ///
    /// Returns the number of resets before this VM ([`ResetStatistics::count`]). When there are
    /// more, the VM that knew about the button is gone. Whoever waits for the end then has to
    /// call this again, but not before: a guest can understand a second press as something else.
    /// That the event is enabled does not mean that a program in the guest already waits for it.
    /// A paused guest reacts only after [`Self::resume`], so the time to wait for it has to begin
    /// then.
    pub fn ask_to_turn_off(&self) -> Result<u64, PowerButtonError> {
        let pressed =
            |power: &PowerManagement, resets| power.press_enabled_power_button().then_some(resets);
        self.with_power(pressed)?
            .ok_or(PowerButtonError::NotEnabled)
    }

    /// Calls a function for the VM that runs, with the number of resets before it.
    fn with_power<T>(
        &self,
        f: impl FnOnce(&PowerManagement, u64) -> T,
    ) -> Result<T, PowerButtonError> {
        let state = self.0.lock();
        let source = state.changeable_vm()?;
        Ok(f(&source.power, state.statistics.count))
    }

    /// The VM Generation ID (S-A7), which only [`Self::change_generation_id`] changes.
    pub fn generation_id(&self) -> GenerationId {
        self.0.lock().id.value
    }

    /// Gives the VM another VM Generation ID and tells the guest. Later resets keep it.
    ///
    /// This is for a VM that exists already when something of it goes back to an earlier time, for
    /// example when the storage sets its disks back while it is paused. Restored VMs get their value
    /// from [`SavedVm::generation_id`]. The value must be new: a guest that knows it does nothing.
    /// The one that the VM has already is no error, so that whoever is not sure can call this again.
    ///
    /// This does not wait. A paused guest notices it after [`Self::resume`].
    ///
    /// The errors are [`OperationError::NotAllowed`] if there is no VM, [`OperationError::Ended`], and
    /// [`OperationError::Busy`] while the VM is saved, starts, or is reset. Nothing has changed then.
    ///
    /// After a success, there is an [`Event::NewGenerationId`], also if the VM is reset or ends at the
    /// same time. In that case, it can be missing if the value is the one of the last event, and after
    /// several changes, there can be only one for the last of them. The guest does not wait for the
    /// event, so whoever has to store the value first does that before this call.
    pub fn change_generation_id(&self, id: GenerationId) -> Result<(), OperationError> {
        let mut state = self.0.lock();
        let now = state.vm_state();
        if now.exists() && state.is_last() {
            return Err(OperationError::Ended);
        }
        let source = state.changeable_vm().map_err(|e| match e {
            PowerButtonError::NotRunning => OperationError::NotAllowed(now),
            _ => OperationError::Busy,
        })?;
        // With the lock, so that no save and no other change can begin before this is complete.
        let changed = vmgenid::change(&source.vm, &source.power, id);
        changed.expect("every VM has RAM there");
        // The data of the last save do not have this. The devices stay as they are.
        state.stops += 1;
        let number = state.stops;
        if let Phase::Running {
            stopped: KeptStop(Some((_, stop))),
            ..
        } = &mut state.phase
        {
            *stop = number;
        }
        state.id = MachineId {
            value: id,
            // The event can get lost if the guest asks for a reset now. `run_threads` looks at that.
            is_unannounced: true,
        };
        if let Some(vcpus) = state.announced_vcpus() {
            vcpus.send_event(Event::NewGenerationId(id));
        }
        Ok(())
    }

    /// See [`Machine::use_variables`].
    pub fn use_variables(&self, generation: Generation) {
        let mut state = self.0.lock();
        if let Activation::NotPrepared = state.activation {
            state.activation = Activation::Prepared(generation);
        }
    }

    /// Whether another process keeps the UEFI variables ([`Firmware::variables`]).
    pub fn keeps_variables(&self) -> bool {
        self.0.lock().has_variables
    }

    /// Whether nobody can use the UEFI variables any more. If [`Self::has_continued`] is false after
    /// the end, the other process was not even asked to begin.
    pub fn variables_have_failed(&self) -> bool {
        self.0.lock().variables_fault.is_some()
    }

    /// Whether a reset waits for another process that keeps the UEFI variables
    /// ([`Machine::renew_variables_with`]). [`Self::result`] is an error then, and only
    /// [`Machine::run`] can still change that.
    pub fn renews_variables(&self) -> bool {
        self.0.lock().renews_variables()
    }

    /// Whether a guest was ever started. If not, an error of [`Machine::run`] means that the
    /// VM could not start, for example because the host has no more threads.
    pub fn has_started(&self) -> bool {
        self.0.lock().started
    }

    /// How the machine ends, as soon as that is known. [`Machine::run`] can need much longer to
    /// return, because it waits for the threads and frees the RAM. Whoever does not want to
    /// wait can end the process with this result.
    ///
    /// An error is the text of the [`MachineError`]. Until [`Machine::run`] has returned,
    /// another vCPU can still add an error, and [`End::PoweredOff`] can still become one: if
    /// another vCPU fails, or does not end in time ([`Self::has_powered_off`]). The last result
    /// of [`Machine::run`] stays here until the next call.
    ///
    /// With a [`Config::failure_timeout`], the operator can still reset a VM that has failed, and
    /// this error is then gone.
    ///
    /// `None` means that the machine does not end, or that this is not known yet: after
    /// [`Self::end`], the guest can still turn its power off, for example.
    pub fn result(&self) -> Option<Result<End, String>> {
        self.0.lock().known_result()
    }

    /// Whether the guest turned its power off in the last call of [`Machine::run`], and no vCPU
    /// failed. False until that has returned.
    ///
    /// [`Machine::run`] can return [`MachineError::NotEnded`] although this is true, because
    /// something of the VM is left. Whoever ends the process anyway can ignore that error.
    pub fn has_powered_off(&self) -> bool {
        self.0.lock().powered_off
    }

    /// Whether the error in [`Self::result`] is [`MachineError::NotRestored`], or
    /// [`MachineError::VariablesFailed`] of a restored VM before anything had continued. Only then, the
    /// saved data can be used again. Otherwise the guest or its devices may have continued.
    pub fn was_not_restored(&self) -> bool {
        self.0.lock().not_restored
    }

    /// The resets until now.
    pub fn reset_statistics(&self) -> ResetStatistics {
        self.0.lock().statistics.clone()
    }

    /// Which 2 MiB pages the RAM of the newest VM had when it was allocated (D-11).
    ///
    /// This is the state at that moment and not the current one. With
    /// [`RamAllocation::OnDemand`], only the first 2 MiB were checked.
    pub fn ram_status(&self) -> RamStatus {
        self.0.lock().ram.clone()
    }

    /// How often and how long the limit of D-28 delayed the guest, over all resets.
    pub fn delay_statistics(&self) -> DelayStatistics {
        *self.0.delays.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Finishes the use of the handles, whatever the reason is.
struct Finish(Arc<Shared>);

impl Drop for Finish {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        (state.end, state.over, state.reset) = (false, false, false);
        if state.activation == Activation::DoneTooLate {
            state.activation = Activation::Done;
        }
        state.next_vm_failed = false;
        state.cancels_operations = false;
        state.runner = None;
        (state.hold, state.disk_hold) = (Hold::No, Hold::No);
        let last = std::mem::replace(&mut state.phase, Phase::Finished);
        let withdrawn = state.withdraw_changes();
        state.ports_end();
        drop(state);
        self.0.changed.notify_all();
        withdrawn.tell(NotMade::Ended);
        // There is still a VM here if `run` has panicked.
        drop(last);
    }
}

/// The output of COM1, which all VMs share.
#[derive(Clone)]
struct Output(Arc<Mutex<Box<dyn Write + Send>>>);

impl Output {
    fn new(output: Box<dyn Write + Send>) -> Self {
        Self(Arc::new(Mutex::new(output)))
    }
}

impl Write for Output {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let mut output = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        output.write(data)
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut output = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        output.flush()
    }
}

/// The parts of [`Config`] that each VM is built from.
struct Plan {
    host: Host,
    map: AddressMap,
    topology: Topology,
    ram_allocation: RamAllocation,
    boot: Start,
    identity: SystemIdentity,
    serial: Output,
    serial_input: SerialInput,
    add_devices: AddDevices,
    /// Cleans up what devices leave that were removed. It exists from the first VM with a port for
    /// hotplug, and stays, because this can take longer than a VM.
    cleaner: Option<Arc<Cleaner>>,
    /// What the saved data of a restored VM add to this.
    origin: Option<restore::Origin>,
}

impl Plan {
    /// Creates the thread that every VM with these ports needs, unless there is one.
    fn prepare_cleaner(&mut self, hotplug_ports: &[u8]) -> io::Result<()> {
        if !hotplug_ports.is_empty() && self.cleaner.is_none() {
            self.cleaner = Some(Arc::new(Cleaner::new()?));
        }
        Ok(())
    }

    /// Builds a VM up to the point where only its vCPUs have to start. If this fails, the
    /// next stage is returned too. It also fails if `canceled` returns true while the RAM is
    /// prepared. With `is_after_vm`, it waits for the RAM of the previous VM. It calls `choose` once, unless
    /// it fails before that.
    fn build(
        &mut self,
        mut kept: Box<Kept>,
        id: GenerationId,
        canceled: &dyn Fn() -> bool,
        is_after_vm: bool,
        choose: &mut dyn FnMut() -> PortsOfVm,
    ) -> Result<Built, (MachineError, Stage)> {
        let mut tell = || kept.limits.report_wait_for_memory();
        let after_vm = is_after_vm.then_some(&mut tell as &mut dyn FnMut());
        let builder = VmBuilder::with_firmware(
            &self.host,
            &self.map,
            self.topology,
            self.ram_allocation,
            canceled,
            self.boot.firmware_image(),
            after_vm,
        );
        let builder = builder.map_err(MachineError::from).and_then(|mut builder| {
            if let Some(origin) = &self.origin {
                builder.set_tsc_khz(origin.tsc_khz)?;
            }
            Ok(builder)
        });
        let vm = match builder {
            Ok(builder) => Arc::new(builder.build()),
            Err(e) => return Err((e, Stage::Empty(kept))),
        };
        match self.equip(&vm, &kept, id, choose) {
            Ok(parts) => Ok(Built { vm, parts, kept }),
            Err(e) => {
                let left = Leaving {
                    kept,
                    clock: None,
                    vm: vm.watch(),
                    remains: None,
                    vcpus: None,
                    io: Vec::new(),
                };
                Err((e, Stage::Leaving(Box::new(left))))
            }
        }
    }

    /// Adds everything to a new VM, in the order of S-K3.
    fn equip(
        &mut self,
        vm: &Vm,
        kept: &Kept,
        id: GenerationId,
        choose: &mut dyn FnMut() -> PortsOfVm,
    ) -> Result<Parts, MachineError> {
        let mut vcpus = match &self.origin {
            Some(origin) => {
                let mut vcpus = vm.create_vcpus_as_saved(&origin.vcpus)?;
                for (vcpu, features) in vcpus.iter().zip(&origin.features) {
                    vcpu_state::write_features(vcpu, features)?;
                }
                let is_common = vm.initial_clock_status(&vcpus)?.is_common();
                first_run::after_reset(&mut vcpus, is_common)?;
                vcpus
            }
            None => vm.create_vcpus()?,
        };
        let (bus, mut editor) = DeviceBus::new(self.map.clone());
        let interrupts = vm.interrupts();
        interrupts.attach(&mut editor)?;
        let power = PowerManagement::attach(interrupts, &mut editor)?;
        let clock = Rtc::attach_with(&mut editor, kept.battery.clone())?;
        let clock_status = vm.initial_clock_status(&vcpus)?;
        let output: Box<dyn Write + Send> = Box::new(self.serial.clone());
        let com1 = Arc::new(Serial::new(output, interrupts.line(serial::COM1_IRQ)));
        editor.add_ports(serial::COM1, serial::PORTS, Arc::<SerialPort>::clone(&com1))?;
        let mut root = PciRoot::new();
        self.boot.add_devices(&mut root);
        (self.add_devices)(vm, &mut root, &mut editor)?;
        let behind_ports = choose();
        behind_ports.add_to(vm, &mut root)?;
        self.boot
            .restrict_boot_order(|slot| behind_ports.may_boot_from(slot));
        let ports = root.hotplug_ports();
        self.prepare_cleaner(&ports).map_err(DeviceError::from)?;
        let firmware = self
            .boot
            .attach(&self.identity, vm, &vcpus, &root, &mut editor)?;
        self.boot.configure(&root, &self.map).map_err(|error| {
            // A restored VM keeps its RAM.
            let is_new = self.origin.is_none();
            let most_ram = is_new.then(|| {
                self.boot
                    .most_ram(&self.host, &self.map, &root.list().requirements())
            });
            BarsDoNotFit {
                most_ram: most_ram.flatten(),
                ..error
            }
        })?;
        root.attach(&mut editor)?;
        self.boot.load(&self.identity, id, vm, &mut vcpus, &ports)?;
        // It never changes, so nobody has to ask for it while the VM runs.
        let configuration = vcpus.iter().map(|vcpu| {
            let cpuid = vcpu.fd().get_cpuid2(KVM_MAX_CPUID_ENTRIES);
            cpuid.map(|cpuid| VcpuConfiguration::new(&cpuid))
        });
        let configuration = configuration
            .collect::<Result<_, _>>()
            .map_err(kvm_error("read the CPUID"))?;
        Ok(Parts {
            vcpus,
            bus,
            editor,
            power,
            clock,
            clock_status,
            serial: com1,
            firmware,
            configuration,
        })
    }
}

/// How one VM ended.
struct VmEnd {
    control: ControlEnd,
    failures: Vec<Failure>,
}

/// Why a VM is reset that does not end for another reason.
fn reset_reason(control: ControlEnd, triple_fault: bool, operator: bool) -> ResetReason {
    match control {
        // Also if the guest asked at the same time: the operator does not wait.
        _ if operator => ResetReason::Operator,
        ControlEnd::ResetRequested => ResetReason::Guest,
        _ if triple_fault => ResetReason::TripleFault,
        // Only the operator can end the vCPUs like this.
        _ => ResetReason::Operator,
    }
}

/// One VM over all of its resets.
pub struct Machine {
    plan: Plan,
    /// [`LEAVE_TIMEOUT`], except in tests.
    leave_timeout: Duration,
    /// [`Config::failure_timeout`].
    failure_timeout: Duration,
    stage: Stage,
    /// Whether a restored VM has ended before its vCPUs were allowed to run. Only a reset can
    /// replace it.
    saved_vm_is_gone: bool,
    /// Whether a VM may have told the process that keeps the UEFI variables something that the next
    /// VM does not know, like the phase of the start.
    variables_were_used: bool,
    /// See [`Machine::renew_variables_with`].
    reopen: Option<Reopen>,
    shared: Arc<Shared>,
    _port_devices: PortDevices,
}

impl fmt::Debug for Machine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Machine").finish_non_exhaustive()
    }
}

impl Machine {
    /// Creates the VM completely, but does not start it. All errors of the configuration
    /// are found here.
    ///
    /// With [`RamAllocation::Prepared`], this can take long. Use [`Self::new_cancelable`] to
    /// give up early.
    pub fn new(host: Host, config: Config) -> Result<Self, MachineError> {
        Self::new_cancelable(host, config, &|| false)
    }

    /// As `new`, but gives up with [`VmError::Canceled`] when `canceled` returns true. This
    /// asks it again and again while the RAM is prepared, because there is no
    /// [`MachineHandle`] yet.
    ///
    /// Before that, it finds the errors of the kernel, the initramfs, the command line, the
    /// firmware and the vCPUs. Errors of devices are found after it.
    pub fn new_cancelable(
        host: Host,
        config: Config,
        canceled: &dyn Fn() -> bool,
    ) -> Result<Self, MachineError> {
        let boot = config.boot.of_new_vm()?;
        let map = boot.address_map(&host, config.ram)?;
        let mut plan = Plan {
            host,
            map,
            topology: config.topology,
            ram_allocation: config.ram_allocation,
            boot,
            identity: config.identity,
            serial: Output::new(config.serial),
            serial_input: config.serial_input,
            add_devices: config.add_devices,
            cleaner: None,
            origin: None,
        };
        let id = MachineId {
            value: match config.generation_id {
                Some(id) => id,
                None => GenerationId::random().map_err(MachineError::Random)?,
            },
            is_unannounced: config.generation_id.is_none(),
        };
        plan.boot.check(&plan.map, &plan.identity, id.value)?;
        let kept = Kept {
            battery: Battery::new(config.clock_offset),
            limits: Limits::new(config.on_event),
        };
        let hotplug = HotplugState::new(config.hotplug);
        let mut hotplug = hotplug.map_err(|e| MachineError::Device(e.into()))?;
        let mut choose = || hotplug.choose_first();
        let built = plan.build(Box::new(kept), id.value, canceled, false, &mut choose);
        let built = built.map_err(|(e, _)| e)?;
        let ram = built.vm.ram_status().clone();
        let stage = Stage::Built(Box::new(built));
        Ok(Self::with_stage(
            plan,
            config.failure_timeout,
            stage,
            ram,
            id,
            hotplug,
        ))
    }

    /// `ram` is about the VM in `stage`.
    fn with_stage(
        plan: Plan,
        failure_timeout: Duration,
        stage: Stage,
        ram: RamStatus,
        id: MachineId,
        hotplug: HotplugState,
    ) -> Self {
        let kept = match &stage {
            Stage::Empty(kept) => kept,
            Stage::Built(built) => &built.kept,
            Stage::Prepared(prepared) => prepared.kept(),
            Stage::Leaving(last) => &last.kept,
            Stage::InUse => unreachable!("there is a VM"),
        };
        let shared = Shared::new(Phase::Created, kept.limits.delays(), ram);
        {
            let mut state = shared.lock();
            state.id = id;
            state.set_hotplug(hotplug, Arc::downgrade(&shared));
            state.lost_with_removed = kept.limits.lost_with_removed();
            state.late_events = kept.limits.late_events();
            state.gone_devices = kept.limits.gone_devices();
            let vcpus = 0..plan.topology.vcpus();
            state.ids = vcpus.map(|index| plan.topology.apic_id(index)).collect();
            if plan.boot.variables().is_some() {
                state.has_variables = true;
                state.activation = Activation::NotPrepared;
                state.variables_note = kept.limits.variables_note();
            }
        }
        if let Some(variables) = plan.boot.variables() {
            // The connection must not keep the machine, which has the connection.
            let shared = Arc::downgrade(&shared);
            variables.on_notice(move |notice| {
                if let Some(shared) = shared.upgrade() {
                    shared.note_variables(notice);
                }
            });
        }
        Self {
            plan,
            leave_timeout: LEAVE_TIMEOUT,
            failure_timeout,
            stage,
            saved_vm_is_gone: false,
            variables_were_used: false,
            reopen: None,
            _port_devices: PortDevices(Arc::clone(&shared)),
            shared,
        }
    }

    /// Tells which generation of the UEFI variables this start uses, for a machine with
    /// [`Firmware::variables`]. It has to be the one that the other process has prepared. Whoever keeps
    /// an ownership record writes it there first. Without this, [`Self::run`] fails.
    ///
    /// The machine lets that process use it ([`Request::Activate`]) once, just before the first device
    /// or guest runs, also after resets and pauses. Until that has succeeded, nothing of the VM runs.
    ///
    /// A restored VM can also get it in [`Self::before_continuing`], through
    /// [`MachineHandle::use_variables`].
    pub fn use_variables(&self, generation: Generation) {
        self.handle().use_variables(generation);
    }

    /// Sends [`Event::VariablesNote`] if the process that keeps the UEFI variables has said something that
    /// nobody was told. [`Self::run`] does this too, but the answer to [`Request::Activate`] can be
    /// later than its end. So this is for whoever has then got the reply to [`Request::Finish`].
    pub fn report_variables_note(&mut self) {
        if let Some(limits) = self.stage.limits() {
            limits.report_variables_note();
        }
    }

    /// Lets the next [`Self::run`] begin with a paused VM, whose guest has not executed anything yet.
    /// [`MachineHandle::resume`] lets it begin. For a VM that is not restored: that one has
    /// [`SavedVm::waits`].
    pub fn pause_at_start(&self) {
        let mut state = self.shared.lock();
        if matches!(state.phase, Phase::Created) && !matches!(self.stage, Stage::Prepared(_)) {
            state.hold = Hold::Complete;
        }
    }

    /// Lets other threads control the VM.
    pub fn handle(&self) -> MachineHandle {
        MachineHandle(Arc::clone(&self.shared))
    }

    /// Runs the VM until its power is off, [`MachineHandle::end`] was called, or it cannot
    /// continue and [`Config::failure_timeout`] is over. A reset by the guest or the operator
    /// does not end this.
    ///
    /// Another call turns the power on again, which is like a reset, but not limited like
    /// those of the guest: whoever does this automatically has to limit how often (D-28).
    /// After an error it is a new attempt.
    ///
    /// The next VM starts only when nothing of the last one is left, not even I/O. That can
    /// be the case after every return, and always is after [`MachineError::NotEnded`]. The
    /// next call waits for it, but for 30 seconds at most unless
    /// [`MachineHandle::save`] still has the VM, and asks the vCPUs that are left
    /// again to end. It then fails with [`MachineError::IoNotFinished`] or
    /// [`MachineError::StillInUse`], and can be tried again.
    ///
    /// Only this machine waits. The disks of the VM must therefore not be given to another VM
    /// before [`Self::wait_until_unused`] has succeeded or this process has ended (D-37).
    pub fn run(&mut self) -> Result<End, MachineError> {
        let _finish = Finish(Arc::clone(&self.shared));
        {
            let mut state = self.shared.lock();
            state.runs += 1;
            state.runner = Some(thread::current().id());
            state.failures_are_final = self.failure_timeout.is_zero();
            state.result = None;
            state.powered_off = false;
            state.not_restored = false;
            state.unchanged_at_end = None;
            state.disks_at_end = None;
            // Nobody prepares them for a VM that has to end before it runs. A restored one can still
            // get them when it continues.
            if let Activation::NotPrepared = state.activation
                && !matches!(self.stage, Stage::Prepared(_))
                && !state.end
                && state.variables_fault.is_none()
            {
                state.variables_fault = Some(VariablesFault::NotPrepared);
            }
            // Another call is another start, and not a reset.
            state.recovery = Recovery::None;
            // Also if that was after the end of the last call. If somebody has asked for the end before
            // that, this is the reason. `variables_have_failed` has seen it then.
            state.ends_by_variables |= state.variables_fault.is_some() && !state.end;
        }
        let result = self.run_vms();
        #[cfg(test)]
        tests::hook::reach(tests::hook::Point::Over);
        self.stage.drop_remains();
        let fault = {
            let mut state = self.shared.lock();
            // From now on, `progress` does not tell this any more.
            state.over = true;
            let known = state.progress.as_ref().and_then(Progress::result);
            state.powered_off = known == Some(Ok(End::PoweredOff)) && !state.ends_by_variables;
            // If the guest or an error has ended it, nobody has looked before.
            if state.disks_at_end.is_none() {
                state.disks_at_end = Some(state.failed_writes());
            }
            state.result = Some(match &result {
                Ok(end) => Ok(*end),
                Err(e) => Err(e.to_string()),
            });
            state.progress = None;
            state.variables_fault
        };
        #[cfg(test)]
        tests::hook::reach(tests::hook::Point::Forgotten);
        // Before the failure, because it can tell why.
        self.report_variables_note();
        if let (Some(fault), Some(limits)) = (fault, self.stage.limits()) {
            limits.report_variables(fault);
        }
        if let Some(kept) = self.stage.kept() {
            kept.limits.report_last_failures();
            kept.limits.end_pause();
        }
        result
    }

    /// Runs one VM after the other. After an error, the operator can continue with a reset.
    fn run_vms(&mut self) -> Result<End, MachineError> {
        if self.saved_vm_is_gone {
            return Err(MachineError::SavedVmIsGone);
        }
        // Not `Starting` first: then the state would allow what a prepared VM refuses.
        self.shared.set_phase(match &self.stage {
            Stage::Prepared(prepared) => prepared.phase(),
            _ => Phase::Starting,
        });
        #[cfg(test)]
        tests::hook::reach(tests::hook::Point::Begun);
        let mut reset = None;
        loop {
            let error = match self.run_until_error(reset) {
                Ok(end) => return Ok(end),
                Err(e) => e,
            };
            if !self.wait_after_error(&error) {
                return Err(error);
            }
            reset = Some(ResetReason::Operator);
        }
    }

    /// Reports the error, and waits until the operator decides what to do. Returns false if no
    /// other VM follows, and refuses resets from the moment when that is decided.
    fn wait_after_error(&mut self, error: &MachineError) -> bool {
        let shared = Arc::clone(&self.shared);
        let text = error.to_string();
        #[cfg(test)]
        tests::hook::reach(tests::hook::Point::HasFailed);
        let mut state = shared.lock();
        // Whatever comes next tells it, and this has the lock until then.
        state.next_vm_failed = false;
        let known = state.progress.as_ref().and_then(Progress::result);
        // Without its UEFI variables, a restored VM does not even begin to continue. Afterwards, the
        // other process was asked and can have changed something.
        let was_not_asked = self.plan.origin.is_some()
            && !state.has_continued
            && matches!(error, MachineError::VariablesFailed(_));
        // A reset would start another guest than the one that has to continue.
        if was_not_asked || matches!(error, MachineError::NotRestored(_)) {
            state.result = Some(Err(text));
            state.not_restored = true;
            state.over = true;
            return false;
        }
        // The guest wanted the end, although not all of the VM could end.
        let has_powered_off = known == Some(Ok(End::PoweredOff));
        if state.ends_with_failure() || state.end || has_powered_off {
            state.over = true;
            return false;
        }
        // A reset that somebody wants because the VM ran is still to do. If it was the reset that
        // failed, trying again at once could go on forever.
        if !matches!(
            error,
            MachineError::Failed(_)
                | MachineError::BarNotRemoved
                | MachineError::FirmwareWithoutVariables
                | MachineError::VariablesFailed(_)
        ) {
            state.reset = false;
        }
        state.phase = Phase::Failed {
            since: Instant::now(),
        };
        state.renewal_has_not_begun();
        state.result = Some(Err(text.clone()));
        let boot = state.statistics.count;
        // Nobody knows when the operator decides.
        let withdrawn = state.withdraw_changes();
        state.ports_have_failed();
        drop(state);
        // First, because the answers can take long: if nobody waits for one, its device ends here.
        shared.changed.notify_all();
        withdrawn.tell(NotMade::VmFailed);
        // Without a deadline if it is too far away for the clock.
        let deadline = Instant::now().checked_add(self.failure_timeout);
        if let Some(kept) = self.stage.kept() {
            kept.limits.report_error(text, boot);
        }
        loop {
            if let Stage::Leaving(last) = &mut self.stage {
                last.repeat_end();
            }
            if let Some(kept) = self.stage.kept() {
                kept.limits.report_late_failures();
                // The answer can come after the VM that has asked for it.
                kept.limits.report_variables_note();
                // No control thread does this if they have failed after the VM.
                let fault = shared.lock().variables_fault;
                if let Some(fault) = fault {
                    kept.limits.report_variables(fault);
                }
            }
            let mut state = shared.lock();
            if state.end || state.has_final_fault() {
                state.over = true;
                return false;
            }
            if state.reset {
                state.begin_renewal();
                let withdrawn = state.begin_reset(ResetReason::Operator);
                state.result = None;
                drop(state);
                withdrawn.tell(NotMade::Reset);
                return true;
            }
            let left = deadline.map_or(FAILED_INTERVAL, |deadline| {
                deadline.saturating_duration_since(Instant::now())
            });
            if left.is_zero() {
                state.over = true;
                return false;
            }
            let _ = shared
                .changed
                .wait_timeout(state, left.min(FAILED_INTERVAL));
        }
    }

    /// Runs one VM after the other. Begins with a reset if there is a reason for it, which is
    /// counted already ([`State::begin_reset`]).
    fn run_until_error(&mut self, mut reset: Option<ResetReason>) -> Result<End, MachineError> {
        let shared = Arc::clone(&self.shared);
        loop {
            // Whoever asks for a reset wants a new guest, and not the saved one.
            self.saved_vm_is_gone &= reset.is_none();
            if !self.wait_for_last_vm()? {
                return self.end_without_vm();
            }
            // The guest can cause many resets. This delays them (D-28). Nothing of a VM exists
            // during the delay.
            let mut start = None;
            if let Some(reason) = reset {
                let boot = shared.lock().statistics.count;
                let Stage::Empty(kept) = &mut self.stage else {
                    return Err(MachineError::StillInUse);
                };
                start = kept.limits.reset(reason, boot);
            }
            let end = if let Stage::Prepared(_) = self.stage {
                match self.run_prepared()? {
                    Some(end) => end,
                    None => return self.end_without_vm(),
                }
            } else {
                let since = Instant::now();
                let starts = shared.wait_for_start(start);
                if let (Some(_), Stage::Empty(kept)) = (start, &self.stage) {
                    kept.limits.count_delay(since);
                }
                if !starts || !self.reset_variables() {
                    return self.end_without_vm();
                }
                let mut built = match self.build(&|| shared.lock().must_not_start()) {
                    Err(MachineError::Vm(VmError::Canceled)) => return self.end_without_vm(),
                    result => result?,
                };
                let ram = built.vm.ram_status();
                shared.lock().ram = ram.clone();
                built.kept.limits.report_ram(ram);
                built.kept.limits.report_clock(built.parts.clock_status);
                self.run_vm(built)?
            };

            let triple_fault = |f: &Failure| match f {
                Failure::Abnormal(e) => e.reason == ExitReason::TripleFault,
                Failure::Panicked(_) => false,
            };
            if let Some(error) = shared.lock().variables_error() {
                return Err(error);
            }
            // Errors are more important than what the guest asked for (S-V6).
            if !end.failures.iter().all(triple_fault) {
                return Err(MachineError::Failed(end.failures));
            }
            let mut state = shared.lock();
            if let Some(fault) = end.failures.first() {
                state.statistics.last_triple_fault = Some(fault.to_string());
            }
            let reason = match (end.control, end.failures.first()) {
                (ControlEnd::BarNotRemoved, _) => return Err(MachineError::BarNotRemoved),
                (ControlEnd::FirmwareWithoutVariables, _) => {
                    return Err(MachineError::FirmwareWithoutVariables);
                }
                (ControlEnd::PoweredOff, _) => return Ok(End::PoweredOff),
                _ if state.end => return Ok(End::Requested),
                (_, fault) => reset_reason(end.control, fault.is_some(), state.reset),
            };
            let withdrawn = state.begin_reset(reason);
            drop(state);
            withdrawn.tell(NotMade::Reset);
            reset = Some(reason);
        }
    }

    /// The result if there is no other VM, because the operator wants that or because the UEFI variables
    /// have failed.
    fn end_without_vm(&self) -> Result<End, MachineError> {
        let error = self.shared.lock().variables_error();
        error.map_or(Ok(End::Requested), Err)
    }

    /// Tells the process that keeps the UEFI variables that another VM begins. The last one is gone, so
    /// nobody uses them now. Returns false if there must not be another VM.
    fn reset_variables(&mut self) -> bool {
        // The new process has nothing of the last VM, as after a reset.
        if self.shared.lock().renews_variables() {
            return self.renew_variables();
        }
        let Some(variables) = self.plan.boot.variables() else {
            return true;
        };
        if self.variables_were_used {
            let is_over = || self.shared.lock().must_not_start();
            let fault = match variables.call(Request::Reset, None, is_over) {
                Ok(Reply::Reset) => None,
                Err(CallError::Canceled) => return false,
                Err(CallError::Failed(fault)) => Some(fault),
                // Somebody has ended the connection.
                Err(CallError::Ended) => Some(VariablesFault::Connection(Fault::Closed)),
                Ok(_) => Some(VariablesFault::Defect),
            };
            if let Some(fault) = fault {
                let connection = variables.connection();
                let failed = Notice::Failed { fault, connection };
                self.shared.note_variables(failed);
                return false;
            }
        }
        true
    }

    /// After [`Self::run`] has returned, waits until nothing of the VM is left: no I/O is in
    /// flight, and nobody uses its RAM or its disks. If that takes longer than `timeout`,
    /// this fails like [`Self::run`], but without an event for that, and can be called again. What
    /// this finds out about removed devices is reported before it returns.
    /// [`Duration::MAX`] stands for no limit. [`MachineHandle::end`] does not shorten this.
    ///
    /// A VM that was built already, but has not run, is freed first. [`Self::run`] can still be
    /// called afterwards and builds another one. After [`Self::restore`], that is impossible, and
    /// [`Self::run`] then returns [`MachineError::SavedVmIsGone`].
    pub fn wait_until_unused(&mut self, timeout: Duration) -> Result<(), MachineError> {
        let result = self.wait_until_all_is_gone(timeout);
        // Nobody else sends them after the end of the VM.
        if let Some(kept) = self.stage.kept() {
            kept.limits.report_removed_devices();
        }
        result
    }

    fn wait_until_all_is_gone(&mut self, timeout: Duration) -> Result<(), MachineError> {
        self.saved_vm_is_gone |= matches!(self.stage, Stage::Prepared(_));
        self.stage.drop_built();
        let start = Instant::now();
        match &mut self.stage {
            Stage::Empty(_) => {}
            Stage::Built(_) | Stage::Prepared(_) | Stage::InUse => {
                return Err(MachineError::StillInUse);
            }
            Stage::Leaving(last) => {
                let wait = self
                    .shared
                    .wait_until_gone(|| last.is_gone(), timeout, false);
                match wait {
                    Wait::Gone => {}
                    Wait::Ended | Wait::TimedOut => return Err(last.error()),
                }
            }
        }
        // The files of removed devices can be open for longer, and those of devices that no VM has got.
        let left = timeout.saturating_sub(start.elapsed());
        let is_closed = || self.shared.lock().ports_with_files().is_empty();
        match self.shared.wait_until_gone(is_closed, left, false) {
            Wait::Gone => Ok(()),
            Wait::Ended | Wait::TimedOut => {
                let state = self.shared.lock();
                let ports = state.ports_with_files().into_iter();
                let slots = ports.map(|port| PciSlot::behind_port(port, 0)).collect();
                Err(MachineError::IoNotFinished { slots })
            }
        }
    }

    /// Waits until nothing of the last VM is left, so that the stage is empty. Returns
    /// false if the operator does not want to wait.
    fn wait_for_last_vm(&mut self) -> Result<bool, MachineError> {
        self.stage.drop_remains();
        let Stage::Leaving(last) = &mut self.stage else {
            return Ok(true);
        };
        let mut is_reported = false;
        loop {
            let is_gone = || {
                let is_gone = last.is_gone();
                #[cfg(test)]
                if !is_gone {
                    tests::hook::reach(tests::hook::Point::LastVmExists);
                }
                is_gone
            };
            let wait = self
                .shared
                .wait_until_gone(is_gone, self.leave_timeout, true);
            match wait {
                Wait::Gone => break,
                Wait::Ended => return Ok(false),
                // The disk can need long for the last data of a canceled save. That is no reason
                // to give up this VM, and whoever saves it lets it go then.
                Wait::TimedOut if self.shared.is_held_by_save() => {
                    if !is_reported {
                        last.kept.limits.report_unfinished_save();
                        is_reported = true;
                    }
                }
                // The save can have let it go between the two questions.
                Wait::TimedOut if last.is_gone() => break,
                Wait::TimedOut => {
                    // Before the event, whose receiver can take long.
                    self.shared.lock().next_vm_failed = true;
                    let error = last.error();
                    if let MachineError::IoNotFinished { slots } = &error {
                        last.kept.limits.report_unfinished_io(slots);
                    }
                    return Err(error);
                }
            }
        }
        if let Stage::Leaving(last) = std::mem::replace(&mut self.stage, Stage::InUse) {
            let mut kept = last.into_kept();
            // All I/O has ended, so there cannot be more of them.
            kept.limits.report_late_failures();
            self.stage = Stage::Empty(kept);
        }
        Ok(true)
    }

    /// The VM that was built already, or a new one.
    fn build(&mut self, canceled: &dyn Fn() -> bool) -> Result<Built, MachineError> {
        // Nobody can change it now, because there is no VM.
        let shared = &self.shared;
        let id = shared.lock().id.value;
        match std::mem::replace(&mut self.stage, Stage::InUse) {
            Stage::Built(built) => Ok(*built),
            Stage::Empty(kept) => self
                .plan
                .build(kept, id, canceled, true, &mut || shared.choose_devices())
                .map_err(|(e, stage)| {
                    self.stage = stage;
                    e
                }),
            stage @ (Stage::Prepared(_) | Stage::Leaving(_) | Stage::InUse) => {
                self.stage = stage;
                Err(MachineError::StillInUse)
            }
        }
    }

    /// Runs one VM. What this thread has of it is dropped, except the VM itself, which goes
    /// to the stage.
    fn run_vm(&mut self, built: Built) -> Result<VmEnd, MachineError> {
        self.variables_were_used = true;
        let Built { vm, parts, kept } = built;
        let Kept { battery, limits } = *kept;
        let Parts {
            vcpus,
            bus,
            editor,
            power,
            clock,
            clock_status: _,
            serial,
            firmware,
            configuration,
        } = parts;
        let watch = vm.watch();
        let (handle, control) = Control::with_limits(editor, limits);
        let source = Arc::new(Source {
            vm: Arc::clone(&vm),
            machine: self.plan.boot.saved_as(),
            topology: self.plan.topology,
            identity: self.plan.identity.clone(),
            vcpus: configuration,
            clock: Arc::clone(&clock),
            power,
            serial,
            firmware,
            devices: control.devices(),
            control: handle.downgrade(),
        });
        let mut repeated_end = None;
        let ran = match VcpuThreads::new(vcpus, Arc::new(bus), handle) {
            Ok(threads) => {
                repeated_end = Some(threads.handle().repeated());
                self.run_threads(threads, control, source, None)
            }
            Err(e) => Ran {
                result: Err(e.into()),
                limits: control.into_limits(),
                io: Vec::new(),
                has_run: false,
            },
        };
        // The other variables that keep the VM alive are dropped at the end of this function.
        let remains = Some(vm);
        self.stage = Stage::Leaving(Box::new(Leaving {
            kept: Box::new(Kept {
                battery,
                limits: ran.limits,
            }),
            clock: Some(clock),
            vm: watch,
            remains,
            vcpus: repeated_end,
            io: ran.io,
        }));
        ran.result
    }

    /// Runs the vCPUs until the VM ends for any reason, and ends their threads. `waiting` is what
    /// a restored VM still has to resume.
    fn run_threads(
        &self,
        mut threads: VcpuThreads,
        mut control: Control,
        source: Arc<Source>,
        waiting: Option<WaitingDevices>,
    ) -> Ran {
        let ending = control.ending();
        let is_restored = waiting.is_some();
        let shared = Arc::downgrade(&self.shared);
        ending.on_power_off(move || {
            if let Some(shared) = shared.upgrade() {
                shared.power_is_off();
            }
        });
        disk_pause::connect(Arc::downgrade(&self.shared), &mut control);
        let cleaner = self.plan.cleaner.clone();
        let has_hotplug = cleaner.is_some();
        device_changes::connect(Arc::downgrade(&self.shared), cleaner, &mut control);
        if let Ok(Some(root)) = control.devices().root() {
            self.note_ports(&source.vm, &root);
        }
        let disks = control.pausing_disks();
        // Nobody can end the vCPUs yet, and they have not run, so none of this can fail.
        let paused = threads.pause(END_TIMEOUT).ok();
        let ids = paused.and_then(|paused| {
            paused.on_each(|vcpu| VcpuThread {
                vcpu: vcpu.id(),
                // SAFETY: this call has no preconditions.
                thread: unsafe { libc::gettid() },
            })
        });
        // First the state, because whoever has got the event expects it there. But nobody can use
        // the vCPUs until the event was sent.
        let (is_paused, new_id) = {
            let mut state = self.shared.lock();
            state.phase = Phase::Running {
                vcpus: threads.handle(),
                source,
                stopped: KeptStop::default(),
                threads: ids.clone().unwrap_or_default(),
                is_announced: false,
                is_restored,
            };
            state.progress = Some(Progress {
                ending: Arc::clone(&ending),
                failures: threads.failures(),
                disks,
            });
            state.has_hotplug = has_hotplug;
            let is_new = std::mem::take(&mut state.id.is_unannounced);
            // Only a save that fails can still change this. The VM then runs below.
            (
                state.hold == Hold::Complete,
                is_new.then_some(state.id.value),
            )
        };
        #[cfg(test)]
        tests::hook::reach(tests::hook::Point::Starting);
        if let Some(id) = new_id {
            // Before the guest can use it, so that the receiver can store it first (S-A7).
            control.send_event(Event::NewGenerationId(id));
        }
        if let Some(threads) = ids {
            // Without the lock, because the receiver can use a [`MachineHandle`].
            control.send_event(Event::Started {
                threads,
                paused: is_paused,
            });
        }
        #[cfg(test)]
        tests::hook::reach(tests::hook::Point::Announced);
        // The devices come before the vCPUs (S-L2). Without the lock, because this can take long. A
        // VM that has to end or to be reset at once does not need them.
        if let Some(waiting) = waiting
            && self.shared.begin_devices(&threads.handle())
        {
            waiting.resume(&control);
        }
        #[cfg(test)]
        tests::hook::reach(tests::hook::Point::Restored);
        {
            let mut state = self.shared.lock();
            let ends = state.ends_before_its_start(is_restored);
            if let Phase::Running {
                is_announced,
                source,
                ..
            } = &mut state.phase
            {
                *is_announced = true;
                // Every VM gets its input here, also one that is paused. Earlier, it could still
                // fail or end without its guest, and the bytes that it took would be lost.
                if !ends {
                    source.serial.connect(&self.plan.serial_input);
                }
            }
            if !ends {
                state.vm_has_devices();
            }
            state.started = true;
            // The answer can have come before this VM was announced.
            threads.handle().report_variables_note();
            if std::mem::take(&mut state.must_tell_not_renewable) {
                threads.handle().send_event(Event::VariablesNotRenewable);
            }
            if ends {
                threads.handle().end();
            } else if state.may_run() {
                // Otherwise, the operator resumes them later. Nobody waits for the vCPUs here,
                // because they can need this thread, and another thread can pause them at once.
                state.run_vcpus(&threads.handle());
            }
            state.look_at_changes();
        }
        self.shared.changed.notify_all();
        let (control, mut limits, io) = control.run_and_keep_limits();
        self.shared.set_phase(Phase::Ending);
        // Nobody can change it any more until the next VM is there.
        let id = {
            let mut state = self.shared.lock();
            state.guest_has_ended();
            std::mem::take(&mut state.id.is_unannounced).then_some(state.id.value)
        };
        if let Some(id) = id {
            limits.report_generation_id(id);
        }
        let signals = threads.handle();
        let result = match threads.end(ending.time_left(Instant::now())) {
            Ok(ended) => Ok(VmEnd {
                // The guest can have asked for something after the control thread has ended.
                control: ending.control().unwrap_or(control),
                failures: ended.failures,
            }),
            Err(mut e) => {
                let mut state = self.shared.lock();
                // Before the event below, whose receiver can take long. It also decides the error, so
                // a later fault of the variables is not the reason.
                state.next_vm_failed = true;
                e.variables = state.variables_fault.filter(|_| state.ends_by_variables);
                Err(MachineError::NotEnded(e))
            }
        };
        if let Some(error) = signals.signal_error() {
            limits.report_signal(&error);
        }
        Ran {
            result,
            limits,
            io,
            // The operator can have resumed them at any time.
            has_run: signals.has_started(),
        }
    }
}

#[cfg(test)]
mod tests {
    #[cfg(not(miri))]
    mod code;
    mod disk_pause;
    mod end;
    mod failed;
    mod generation_id;
    pub(super) mod hook;
    mod long_stop;
    mod pause;
    mod restore;
    mod restore_disk;
    mod restore_nic;
    mod status;
    // Miri has no KVM and no shared memory files.
    #[cfg(not(miri))]
    mod device_changes;
    #[cfg(not(miri))]
    mod hotplug_linux;
    #[cfg(not(miri))]
    mod port_devices;
    #[cfg(not(miri))]
    mod save;
    #[cfg(not(miri))]
    mod variables;

    use std::sync::mpsc;

    use super::*;
    use crate::memory::MEMINFO;

    #[test]
    fn a_request_of_the_operator_counts_more_than_one_of_the_guest() {
        use ControlEnd::{ResetRequested, Unused};
        use ResetReason::{Guest, Operator, TripleFault};
        for (control, triple_fault, operator, reason) in [
            (ResetRequested, false, false, Guest),
            (ResetRequested, true, false, Guest),
            (Unused, true, false, TripleFault),
            (Unused, false, true, Operator),
            (ResetRequested, false, true, Operator),
            (Unused, true, true, Operator),
        ] {
            assert_eq!(reset_reason(control, triple_fault, operator), reason);
        }
    }

    /// Without a request, the wait would take an hour.
    #[test]
    fn the_operator_does_not_wait_for_the_limit() {
        for (act, starts) in [
            (
                (|handle| assert!(handle.end())) as fn(&MachineHandle),
                false,
            ),
            (|handle| assert_eq!(handle.reset(), Ok(0)), true),
        ] {
            let shared = Shared::new(Phase::Starting, Arc::default(), RamStatus::default());
            let handle = MachineHandle(Arc::clone(&shared));
            let start = Instant::now() + Duration::from_secs(3600);
            let (sender, waited) = mpsc::channel();
            thread::spawn(move || sender.send(shared.wait_for_start(Some(start))));
            assert!(waited.recv_timeout(Duration::from_millis(50)).is_err());
            act(&handle);
            assert_eq!(waited.recv_timeout(END_TIMEOUT), Ok(starts));
        }
    }

    /// A machine whose last VM is gone, and whose next one needs `ram` bytes at once.
    fn after_a_vm(ram: u64) -> Machine {
        let host = Host::open().unwrap();
        let kept = Kept {
            battery: Battery::new(0),
            limits: Limits::new(Box::new(|_, _| {})),
        };
        let shared = Shared::new(Phase::Created, kept.limits.delays(), RamStatus::default());
        Machine {
            leave_timeout: LEAVE_TIMEOUT,
            failure_timeout: Duration::ZERO,
            plan: Plan {
                map: AddressMap::direct_boot(ram, host.guest_address_bits().unwrap()).unwrap(),
                host,
                topology: Topology::one_package(1),
                ram_allocation: RamAllocation::Prepared,
                boot: Start::Kernel(Kernel::new(Vec::new())),
                identity: SystemIdentity::default(),
                serial: Output::new(Box::new(io::sink())),
                serial_input: SerialInput::new(),
                add_devices: Box::new(|_, _, _| Ok(())),
                cleaner: None,
                origin: None,
            },
            saved_vm_is_gone: false,
            variables_were_used: false,
            reopen: None,
            _port_devices: PortDevices(Arc::clone(&shared)),
            shared,
            stage: Stage::Empty(Box::new(kept)),
        }
    }

    /// A reset can take long, for example while the RAM is prepared.
    #[test]
    fn the_power_button_does_not_wait_for_a_start() {
        let shared = Shared::new(Phase::Starting, Arc::default(), RamStatus::default());
        let handle = MachineHandle(Arc::clone(&shared));
        assert_eq!(handle.press_power_button(), Err(PowerButtonError::Starting));
        handle.reset().unwrap();
        assert_eq!(handle.press_power_button(), Err(PowerButtonError::Starting));
        shared.set_phase(Phase::Ending);
        assert_eq!(handle.press_power_button(), Err(PowerButtonError::Ending));
        handle.reset().unwrap();
        // There will be no VM.
        assert!(handle.end());
        let not_running = Err(PowerButtonError::NotRunning);
        assert_eq!(handle.press_power_button(), not_running);
    }

    fn config(kernel: &[u8], command_line: &[u8]) -> Config {
        let topology = Topology::one_package(1);
        let boot = BootSource::Kernel(Kernel {
            command_line: command_line.to_vec(),
            ..Kernel::new(kernel.to_vec())
        });
        let mut config = Config::new(topology, 64 << 20, boot, Duration::ZERO);
        config.ram_allocation = RamAllocation::Prepared;
        config
    }

    #[test]
    fn errors_are_found_before_the_ram_is_prepared() {
        let kernel = linux::tests::image();
        let mut large = config(&kernel, b"");
        large.boot = BootSource::Kernel(Kernel {
            initramfs: vec![0; 64 << 20],
            ..Kernel::new(kernel.clone())
        });
        let mut cpus = config(&kernel, b"");
        cpus.topology = Topology::one_package(0);
        for (config, message) in [
            (config(b"no kernel", b""), "not a valid bzImage"),
            (config(&kernel, b"a\0b"), "zero byte"),
            (large, "the initramfs has"),
            (cpus, "vCPU"),
        ] {
            let never = || panic!("it began");
            let result = Machine::new_cancelable(Host::open().unwrap(), config, &never);
            let error = result.unwrap_err().to_string();
            assert!(error.contains(message), "{error}");
        }
    }

    #[test]
    fn the_creation_of_a_machine_can_be_canceled() {
        let asked = std::cell::Cell::new(0);
        let canceled = || {
            asked.set(asked.get() + 1);
            true
        };
        let config = config(&linux::tests::image(), b"");
        let result = Machine::new_cancelable(Host::open().unwrap(), config, &canceled);
        let error = result.unwrap_err();
        assert!(matches!(error, MachineError::Vm(VmError::Canceled)));
        assert_eq!(asked.get(), 1);
    }

    /// Nothing else is tried instead, but the operator can try again.
    ///
    /// The RAM is small, and only the host seems to have less. If the check were missing, this
    /// test would not use up the memory of the host.
    #[test]
    fn a_reset_without_enough_memory_is_an_error() {
        let small: fn() -> _ = || Ok("MemAvailable: 1 kB".into());
        let empty: fn() -> _ = || Ok(String::new());
        let forbidden: fn() -> _ = || Err(io::Error::from_raw_os_error(libc::EACCES));
        let mut machine = after_a_vm(64 << 20);
        for (meminfo, is_known) in [(small, true), (forbidden, false), (empty, false)] {
            MEMINFO.set(Some(meminfo));
            for _ in 0..2 {
                let result = machine.run();
                let is_expected = match &result {
                    Err(MachineError::Vm(VmError::AllocateRam(_))) => is_known,
                    Err(MachineError::Vm(VmError::AvailableMemoryUnknown(_))) => !is_known,
                    _ => false,
                };
                assert!(is_expected, "{result:?}");
                assert!(matches!(machine.stage, Stage::Empty(_)));
            }
        }
        MEMINFO.set(None);
        machine.plan.boot = Start::Kernel(Kernel::new(linux::tests::image()));
        let result = machine.build(&|| false).map(|_| ());
        assert!(result.is_ok(), "{result:?}");
    }

    /// Whoever starts the VM would otherwise wait for one that never runs.
    #[test]
    fn a_first_vm_that_cannot_start_does_not_wait_for_the_operator() {
        MEMINFO.set(Some(|| Ok("MemAvailable: 1 kB".into())));
        let mut machine = after_a_vm(64 << 20);
        machine.failure_timeout = Duration::from_secs(1);
        let run = |machine: &mut Machine| {
            let start = Instant::now();
            let result = machine.run();
            let is_expected = matches!(&result, Err(MachineError::Vm(VmError::AllocateRam(_))));
            assert!(is_expected, "{result:?}");
            start.elapsed() >= machine.failure_timeout
        };
        assert!(!run(&mut machine));
        // The same failure after a guest that has run.
        machine.shared.lock().started = true;
        assert!(run(&mut machine));
        MEMINFO.set(None);
    }

    /// The file is opened only once. The number in it must still be the current one after a reset,
    /// or the RAM could use up the memory of the host. Here it is small, and only the file claims
    /// something else.
    #[test]
    fn every_reset_checks_the_memory_that_is_available_then() {
        use std::os::unix::fs::FileExt;

        // SAFETY: the name is a valid string, and the result is a new descriptor.
        let file = unsafe {
            let fd = libc::memfd_create(c"meminfo".as_ptr(), libc::MFD_CLOEXEC);
            assert!(fd >= 0, "{}", io::Error::last_os_error());
            <std::fs::File as std::os::fd::FromRawFd>::from_raw_fd(fd)
        };
        let claim = |kib: u32| {
            let text = format!("MemTotal: 99 kB\nMemAvailable: {kib:8} kB\n");
            file.write_all_at(text.as_bytes(), 0).unwrap();
        };
        let mut machine = after_a_vm(64 << 20);
        machine.plan.boot = Start::Kernel(Kernel::new(linux::tests::image()));
        let mut files = crate::host_files::HostFiles::open();
        files.meminfo = file.try_clone().into();
        machine.plan.host.replace_files(files);
        for _ in 0..2 {
            claim(64 << 10);
            let Built { kept, .. } = machine.build(&|| false).unwrap();
            machine.stage = Stage::Empty(kept);
            claim((64 << 10) - 1);
            let result = machine.build(&|| false).map(|_| ());
            assert!(
                matches!(result, Err(MachineError::Vm(VmError::AllocateRam(_)))),
                "{result:?}"
            );
        }
    }

    /// Every VM after a reset is built like this.
    #[test]
    fn the_vcpus_share_one_clock_after_every_reset() {
        let mut machine = after_a_vm(64 << 20);
        machine.plan.boot = Start::Kernel(Kernel::new(linux::tests::image()));
        machine.plan.topology = Topology::one_package(4);
        for _ in 0..3 {
            let Built { vm, parts, kept } = machine.build(&|| false).unwrap();
            let clocks = parts.vcpus.iter().map(|v| v.clock().unwrap());
            let status = vm.clock_status(&clocks.collect::<Vec<_>>()).unwrap();
            let hint = "is the clocksource of this host the TSC?";
            assert!(status.is_common(), "{status:?}, {hint}");
            machine.stage = Stage::Empty(kept);
        }
    }

    #[test]
    fn a_canceled_vm_leaves_the_machine_usable() {
        let mut machine = after_a_vm(4 << 20);
        let handle = machine.handle();
        let result = machine.build(&|| {
            // As if it came from another thread at this moment.
            handle.end();
            handle.0.lock().end
        });
        let error = result.map(|_| ()).unwrap_err();
        assert!(matches!(error, MachineError::Vm(VmError::Canceled)));
        assert!(matches!(machine.stage, Stage::Empty(_)));
    }
}
