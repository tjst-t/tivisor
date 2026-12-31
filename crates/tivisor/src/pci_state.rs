//! The state of all PCI functions, for saving and restoring a VM (S-E6, S-L1, S-L2).
//!
//! [`ControlHandle::pci_state`](crate::control::ControlHandle::pci_state) takes the state
//! while all vCPUs are paused. In the new VM, four steps follow each other, and the types leave
//! no other order:
//!
//! 1. [`PciRoot::restore`] checks the state and sets the registers of all functions. A virtio
//!    device that was running also prepares for its driver here (`Backend::start`), while the
//!    old VM can still use the same disk or network. So this must not change anything on the
//!    host. The guest could not reach any function.
//! 2. [`RestoredPci::attach`] updates the layout once, without a vCPU that asks for it. Only
//!    here do the BARs respond, and the functions learn that they are bus masters. They still
//!    do nothing.
//! 3. [`Control::restored`](crate::control::Control::restored) lets the functions report
//!    failures.
//! 4. [`RestoredDevices::resume`](crate::devices::RestoredDevices::resume) lets the devices
//!    work, right before the vCPUs run. It needs the [`Control`](crate::control::Control) of
//!    step 3, so nobody can forget who learns about the failures.
//!
//! An error in the first two steps ends the restore. The devices have not worked then, and
//! nothing is left from which a [`Control`](crate::control::Control) with them could be made.
//!
//! A state that comes from a file is not trusted.

use std::fmt;
use std::io;
use std::sync::{Mutex, PoisonError};

use crate::address_map::AddressMap;
use crate::bars::{BarId, BarState, Placement};
use crate::bus::{BusEditor, BusError};
use crate::config_space::{BAR_COUNT, ConfigSpace};
use crate::device_state::InvalidState;
use crate::msix::WrongVectorCount;
use crate::pci::{MAX_FUNCTIONS, PciRoot, PciSlot};
use crate::pci_layout::placement_after_restore;
use crate::pci_list::List;
use crate::range_map::AddressRange;
use crate::root_port::HotplugPortState;
use crate::saved::DeviceKind;
use crate::saved::format::{codes, record};
use crate::virtio::VirtioState;

/// A function whose whole state can be saved.
pub trait Saveable {
    /// The registers in the configuration space. Whoever restores them does not tell the
    /// function about it.
    fn config_space(&self) -> &Mutex<ConfigSpace>;

    /// What the saved configuration calls this device. `None` for those that belong to the type of
    /// machine, such as the host bridge. A VM with any other function that returns `None` cannot be
    /// saved.
    fn kind(&self) -> Option<DeviceKind> {
        None
    }

    /// The state that is not in the configuration space. The function must be stopped
    /// ([`PciFunction::stop`](crate::pci::PciFunction::stop)).
    fn state(&self) -> Result<DeviceState, DeviceNotSaved>;

    /// Continues with a state in a new VM. The configuration space is restored already, but the
    /// function may not act as a bus master before
    /// [`bus_master_enabled`](crate::pci::PciFunction::bus_master_enabled).
    ///
    /// Afterwards the function is stopped until
    /// [`resume`](crate::pci::PciFunction::resume). An error ends the restore.
    fn set_state(&self, state: &DeviceState) -> Result<(), DeviceNotRestored>;

    /// Called once after [`Self::set_state`] when the state of all functions was good. Only now may
    /// the function keep something of the state in an object that exists longer than the VM.
    /// Nothing on the host may change before [`resume`](crate::pci::PciFunction::resume).
    fn all_restored(&self) {}

    /// Whether what the device keeps outside the VM is still as it was at the save, for example the
    /// content of a disk. Called right before the VM continues, because somebody else could have
    /// used it before that. This only reads, and may wait for the host.
    ///
    /// Returns what was compared, if the device has anything like that.
    fn check_content(&self) -> Result<Option<RecordedContent>, DeviceNotRestored> {
        Ok(None)
    }
}

impl Saveable for Mutex<ConfigSpace> {
    fn config_space(&self) -> &Mutex<ConfigSpace> {
        self
    }

    fn state(&self) -> Result<DeviceState, DeviceNotSaved> {
        Ok(DeviceState::Empty)
    }

    fn set_state(&self, state: &DeviceState) -> Result<(), DeviceNotRestored> {
        match state {
            DeviceState::Empty => Ok(()),
            DeviceState::Virtio(_) | DeviceState::HotplugPort(_) => {
                Err(DeviceNotRestored::OtherKind)
            }
        }
    }
}

/// How much of the content of a disk was recorded for a save, to recognize the disk (S-J9).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordedContent {
    /// The blocks that a restore compares.
    pub recorded: usize,
    /// The blocks that were to be recorded. If these are more, the disk was too slow or could not be
    /// read. It is 0 if no block has a certain content, because the guest can have discarded it.
    pub chosen: usize,
}

impl RecordedContent {
    pub(crate) fn is_complete(self) -> bool {
        self.recorded == self.chosen && self.recorded > 0
    }
}

/// A disk of which not everything was recorded that should have been.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct PartlyRecorded {
    /// The PCI slot of the disk.
    pub slot: PciSlot,
    /// How much was recorded. Without a block, a restore cannot find another disk.
    pub content: RecordedContent,
}

/// What a function has to save besides its configuration space.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum DeviceState {
    /// Nothing.
    Empty,
    /// The state of a virtio device.
    Virtio(VirtioState),
    /// The state of a root port behind which devices can come and go.
    HotplugPort(HotplugPortState),
}

codes!(DeviceState: u16 as "the kind of the state of a PCI device" {
    Empty = 1,
    Virtio(state: VirtioState) = 2,
    HotplugPort(state: HotplugPortState) = 3,
});

/// Why a device has no state that can be saved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DeviceNotSaved {
    /// The device is not stopped.
    NotStopped,
    /// The guest has written a register, and the control thread has not handled it yet.
    Changing,
    /// The VMM has a bug: the device panicked, for example.
    Bug,
}

/// Why the state of a device cannot be restored.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum DeviceNotRestored {
    /// The state belongs to another kind of device.
    OtherKind,
    /// The device can never have this state.
    Invalid(InvalidState),
    /// The disk or network interface is not the one that the guest knows.
    Differs {
        /// What the new VM has at this place, for example a disk.
        device: &'static str,
        /// What differs.
        property: Property,
        /// What it was when the VM was saved.
        saved: String,
        /// What the device of the new VM has.
        new: String,
    },
    /// The network interface was offered with features that this version does not know.
    UnknownFeatures {
        /// All features that belong to the interface, when the VM was saved.
        saved: u64,
        /// The ones that this version knows.
        known: u64,
    },
    /// The disk does not have the content with which the VM was saved.
    OtherContent {
        /// How many blocks were compared.
        compared: usize,
        /// How many of them differ. It does not tell why.
        different: usize,
        /// Whether a flush of the disk had failed before the save. Then the host can have lost writes
        /// that the saved VM could still read.
        flush_had_failed: bool,
    },
    /// The host could not read the disk to compare its content. The text tells why.
    ContentNotRead(String),
    /// The number of MSI-X vectors differs.
    Vectors(WrongVectorCount),
    /// The host cannot provide what the device needs.
    Host(String),
}

/// What a guest knows about its disk or network interface, and does not read again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Property {
    /// How much the disk can hold.
    Size,
    /// The unit of all requests to the disk.
    LogicalBlock,
    /// The unit that the disk can write without reading first.
    PhysicalBlock,
    /// The optimal length of a request to the disk.
    OptimalIo,
    /// Whether the guest may write to the disk.
    Access,
    /// Whether the guest may discard blocks.
    Discard,
    /// The name of the disk for the guest.
    Identifier,
    /// The address of the network interface.
    MacAddress,
    /// The largest packet of the network interface.
    Mtu,
}

impl fmt::Display for Property {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Size => "the size",
            Self::LogicalBlock => "the logical block",
            Self::PhysicalBlock => "the physical block",
            Self::OptimalIo => "the optimal length of I/O",
            Self::Access => "the access",
            Self::Discard => "the option for DISCARD",
            Self::Identifier => "the identifier",
            Self::MacAddress => "the MAC address",
            Self::Mtu => "the MTU",
        })
    }
}

impl fmt::Display for DeviceNotRestored {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OtherKind => write!(f, "the state belongs to another kind of device"),
            Self::Invalid(e) => write!(f, "{e}"),
            Self::Differs {
                device,
                property,
                saved,
                new,
            } => write!(
                f,
                "{property} of the {device} differs: it was {saved} when the VM was saved, and is \
                 {new} now"
            ),
            Self::UnknownFeatures { saved, known } => write!(
                f,
                "the set of features of the network interface differs: it was {saved:#x} when the VM \
                 was saved, and this version only knows {known:#x}"
            ),
            Self::OtherContent {
                compared,
                different,
                flush_had_failed,
            } => {
                write!(
                    f,
                    "the content of the disk is not the one with which the VM was saved: {different} \
                     of {compared} compared blocks differ"
                )?;
                if *flush_had_failed {
                    write!(
                        f,
                        ". A flush of this disk had failed before the save, so the host can also have \
                         lost what the VM had written"
                    )?;
                }
                Ok(())
            }
            Self::ContentNotRead(e) => {
                write!(
                    f,
                    "cannot read the disk to compare it with the saved VM: {e}"
                )
            }
            Self::Vectors(e) => write!(f, "{e}"),
            Self::Host(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for DeviceNotRestored {}

impl DeviceNotRestored {
    /// Fails if a property that the guest knows is different now.
    pub(crate) fn check_same(
        device: &'static str,
        property: Property,
        saved: impl ToString,
        new: impl ToString,
    ) -> Result<(), Self> {
        let (saved, new) = (saved.to_string(), new.to_string());
        if saved == new {
            return Ok(());
        }
        Err(Self::Differs {
            device,
            property,
            saved,
            new,
        })
    }
}

impl From<InvalidState> for DeviceNotRestored {
    fn from(e: InvalidState) -> Self {
        Self::Invalid(e)
    }
}

impl From<WrongVectorCount> for DeviceNotRestored {
    fn from(e: WrongVectorCount) -> Self {
        Self::Vectors(e)
    }
}

/// The state of the bus and of all functions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PciState {
    /// The address that was written to port 0xCF8.
    pub config_address: u32,
    /// What port 0xCF9 reads as.
    pub reset_control: u8,
    /// The functions in the order of their slots, beginning with the host bridge.
    pub functions: Vec<PciFunctionState>,
}

/// The largest configuration space, that of PCI Express.
const MAX_CONFIG_SPACE: usize = 4096;

record!(PciState {
    config_address: u32,
    reset_control: u8,
    functions: Vec<PciFunctionState> [MAX_FUNCTIONS],
} check PciState::check);

impl PciState {
    fn check(&self) -> Result<(), &'static str> {
        let mut was_ready = None;
        for (slot, state) in self.hotplug_ports() {
            let behind = PciSlot::behind_port(slot.device(), 0);
            state.check(self.functions.iter().any(|f| f.slot == behind))?;
            // There is only one such event in a VM.
            if *was_ready.get_or_insert(state.guest_was_ready) != state.guest_was_ready {
                return Err("the ports for hotplug do not agree about the guest");
            }
        }
        Ok(())
    }

    /// What the ports for hotplug remember.
    pub(crate) fn hotplug_ports(&self) -> impl Iterator<Item = (PciSlot, &HotplugPortState)> {
        self.functions.iter().filter_map(|f| match &f.device {
            DeviceState::HotplugPort(state) => Some((f.slot, state)),
            _ => None,
        })
    }
}

/// The state of a function.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PciFunctionState {
    /// The place.
    pub slot: PciSlot,
    /// All bytes of the configuration space. Those that the guest cannot write identify the
    /// device.
    pub registers: Vec<u8>,
    /// Each BAR at the index of its first register.
    pub bars: [Option<PciBarState>; BAR_COUNT],
    /// The rest.
    pub device: DeviceState,
}

record!(PciFunctionState {
    slot: PciSlot,
    registers: Vec<u8> [MAX_CONFIG_SPACE],
    bars: [Option<PciBarState>; BAR_COUNT],
    device: DeviceState,
});

/// The state of a BAR. Its address is in the registers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PciBarState {
    /// Its size. The registers do not always show it.
    pub size: u64,
    /// Whether it responds.
    pub placement: BarPlacement,
}

record!(PciBarState {
    size: u64,
    placement: BarPlacement,
});

/// What became of a BAR (S-E4, S-E5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BarPlacement {
    /// The guest has not enabled it.
    Disabled,
    /// It responds.
    Visible,
    /// Its address is not possible, or another BAR was there first.
    Hidden,
    /// The host refused to register it at this address. It is not tried again there.
    Failed,
}

codes!(BarPlacement: u8 as "what became of a BAR" {
    Disabled = 1,
    Visible = 2,
    Hidden = 3,
    Failed = 4,
});

/// Why the state of the bus could not be taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PciNotSaved {
    /// The VM has ended.
    Ended,
    /// The VM has no PCI bus.
    NoBus,
    /// The device in this slot cannot be saved.
    NotSaveable {
        /// The slot.
        slot: PciSlot,
    },
    /// The device in this slot is not stopped ([`Devices::stop`](crate::devices::Devices::stop)).
    NotStopped {
        /// The slot.
        slot: PciSlot,
    },
    /// The layout or a device does not agree with the registers yet, or a vCPU waits for a
    /// change or for the end of I/O. So not all vCPUs are paused.
    Changing,
    /// The device in this slot gave no state because of a bug of the VMM, such as a panic.
    Bug {
        /// The slot.
        slot: PciSlot,
    },
}

impl fmt::Display for PciNotSaved {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ended => write!(f, "the VM has ended"),
            Self::NoBus => write!(f, "the VM has no PCI bus"),
            Self::NotSaveable { slot } => {
                write!(f, "the device in PCI slot {slot} cannot be saved")
            }
            Self::NotStopped { slot } => {
                write!(f, "the device in PCI slot {slot} has not stopped")
            }
            Self::Changing => write!(f, "the guest is still changing the PCI devices"),
            Self::Bug { slot } => write!(
                f,
                "the device in PCI slot {slot} gave no state, which is a bug of the VMM"
            ),
        }
    }
}

impl std::error::Error for PciNotSaved {}

/// Why a state cannot be restored. The new VM cannot be used then.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum PciNotRestored {
    /// Port 0xCF9 cannot have this value.
    ResetControl(u8),
    /// The slots are not in ascending order.
    Order,
    /// The state has a device in this slot, but the VM has none.
    MissingDevice {
        /// The slot.
        slot: PciSlot,
    },
    /// The VM has a device in this slot, but the state has none.
    ExtraDevice {
        /// The slot.
        slot: PciSlot,
    },
    /// The device in this slot cannot be restored.
    NotSaveable {
        /// The slot.
        slot: PciSlot,
    },
    /// The device in this slot is another one.
    OtherDevice {
        /// The slot.
        slot: PciSlot,
        /// What differs.
        item: DeviceItem,
        /// The value in the state.
        saved: u64,
        /// The value of the device.
        device: u64,
    },
    /// The device in this slot cannot continue with its state.
    Device {
        /// The slot.
        slot: PciSlot,
        /// Why.
        error: DeviceNotRestored,
    },
    /// The registers and the other BARs lead to another [`BarPlacement`].
    Placement(BarId),
    /// The host refused to register a BAR that responded before.
    BarRefused {
        /// The BAR.
        bar: BarId,
        /// What the host said.
        error: String,
    },
    /// The bus of the VM has no place for PCI.
    Bus(BusError),
}

/// What can differ between a saved device and that of the new VM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceItem {
    /// The vendor ID.
    Vendor,
    /// The device ID.
    Device,
    /// The size of the BAR with this index. It is 0 if the BAR does not exist.
    BarSize(u8),
    /// The size of the configuration space.
    ConfigSpaceSize,
    /// The bits of the byte at this offset of the configuration space that are read-only.
    ReadOnly(u16),
}

impl fmt::Display for DeviceItem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Vendor => write!(f, "the vendor ID"),
            Self::Device => write!(f, "the device ID"),
            Self::BarSize(bar) => write!(f, "the size of BAR {bar}"),
            Self::ConfigSpaceSize => write!(f, "the size of the configuration space"),
            Self::ReadOnly(offset) => {
                write!(
                    f,
                    "the read-only bits at {offset:#x} of the configuration space"
                )
            }
        }
    }
}

impl fmt::Display for PciNotRestored {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ResetControl(value) => {
                write!(f, "the saved reset control register cannot be {value:#x}")
            }
            Self::Order => write!(
                f,
                "the saved PCI devices are not in the order of their slots"
            ),
            Self::MissingDevice { slot } => {
                write!(
                    f,
                    "the VM has no device in PCI slot {slot}, but the saved one had"
                )
            }
            Self::ExtraDevice { slot } => {
                write!(f, "the saved VM had no device in PCI slot {slot}")
            }
            Self::NotSaveable { slot } => {
                write!(f, "the device in PCI slot {slot} cannot be restored")
            }
            Self::OtherDevice {
                slot,
                item,
                saved,
                device,
            } => write!(
                f,
                "the device in PCI slot {slot} is not the saved one: {item} was {saved:#x} and \
                 is {device:#x}"
            ),
            Self::Device { slot, error } => {
                write!(f, "cannot restore the device in PCI slot {slot}: {error}")
            }
            Self::Placement(bar) => {
                write!(f, "{bar} cannot be as it was saved")
            }
            Self::BarRefused { bar, error } => {
                write!(f, "the host refused to register {bar}: {error}")
            }
            Self::Bus(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for PciNotRestored {}

impl From<BusError> for PciNotRestored {
    fn from(e: BusError) -> Self {
        Self::Bus(e)
    }
}

impl PciFunctionState {
    /// The state of a function without the placement of its BARs, which is `Disabled` here.
    fn of(slot: PciSlot, space: &ConfigSpace, device: DeviceState) -> Self {
        let bar = |bar: Option<(crate::config_space::Bar, _)>| {
            bar.map(|(bar, _)| PciBarState {
                size: bar.size,
                placement: BarPlacement::Disabled,
            })
        };
        Self {
            slot,
            registers: space.values().to_vec(),
            bars: space.decoding().bars.map(bar),
            device,
        }
    }

    /// Fails with the first item in which the device in `space` is another one.
    ///
    /// This does not find another rule for writes, for example a bit that the guest could write
    /// only in the old VM. The version of the machine definition decides about these rules
    /// (S-E2, S-G5), so whoever restores a VM has to use the same version.
    fn check_device(&self, space: &ConfigSpace) -> Result<(), PciNotRestored> {
        let Self {
            slot,
            registers,
            bars,
            device: _,
        } = self;
        let check = |item, saved: u64, device: u64| {
            if saved == device {
                return Ok(());
            }
            Err(PciNotRestored::OtherDevice {
                slot: *slot,
                item,
                saved,
                device,
            })
        };
        let new = Self::of(*slot, space, DeviceState::Empty);
        check(
            DeviceItem::ConfigSpaceSize,
            registers.len() as u64,
            new.registers.len() as u64,
        )?;
        let id = |registers: &[u8], at: usize| {
            u16::from_le_bytes([registers[at], registers[at + 1]]).into()
        };
        for (item, at) in [(DeviceItem::Vendor, 0), (DeviceItem::Device, 2)] {
            check(item, id(registers, at), id(&new.registers, at))?;
        }
        let size = |bar: &Option<PciBarState>| bar.map_or(0, |bar| bar.size);
        for (index, (saved, device)) in (0..).zip(bars.iter().zip(&new.bars)) {
            let item = DeviceItem::BarSize(index);
            check(item, size(saved), size(device))?;
            if saved.is_some() != device.is_some() {
                return Err(PciNotRestored::Placement(BarId {
                    slot: *slot,
                    bar: index,
                }));
            }
        }
        let bytes = space.read_only().zip(registers).zip(&new.registers);
        for (offset, ((mask, saved), device)) in (0..).zip(bytes) {
            let item = DeviceItem::ReadOnly(offset);
            check(item, (saved & mask).into(), (device & mask).into())?;
        }
        Ok(())
    }
}

/// The functions with their slots, or the slot of the first that cannot be saved.
fn saveable(list: &List) -> Result<Vec<(PciSlot, &dyn Saveable)>, PciSlot> {
    list.functions()
        .map(|(slot, function)| Ok((slot, function.saveable().ok_or(slot)?)))
        .collect()
}

fn lock(function: &dyn Saveable) -> std::sync::MutexGuard<'_, ConfigSpace> {
    let space = function.config_space();
    space.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Takes the state. `placement` agrees with the registers.
pub(crate) fn state(
    root: &PciRoot,
    list: &List,
    placement: &Placement,
) -> Result<PciState, PciNotSaved> {
    let functions = saveable(list).map_err(|slot| PciNotSaved::NotSaveable { slot })?;
    let functions = functions.into_iter().map(|(slot, function)| {
        let device = function.state().map_err(|e| match e {
            DeviceNotSaved::NotStopped => PciNotSaved::NotStopped { slot },
            DeviceNotSaved::Changing => PciNotSaved::Changing,
            DeviceNotSaved::Bug => PciNotSaved::Bug { slot },
        })?;
        let mut state = PciFunctionState::of(slot, &lock(function), device);
        for (index, bar) in (0..).zip(&mut state.bars) {
            if let Some(bar) = bar {
                bar.placement = match placement.state(BarId { slot, bar: index }) {
                    None => BarPlacement::Disabled,
                    Some(BarState::Visible(_)) => BarPlacement::Visible,
                    Some(BarState::Hidden) => BarPlacement::Hidden,
                    Some(BarState::Failed(_)) => BarPlacement::Failed,
                };
            }
        }
        Ok(state)
    });
    let functions = functions.collect::<Result<_, _>>()?;
    let (config_address, reset_control) = root.port_registers();
    Ok(PciState {
        config_address,
        reset_control,
        functions,
    })
}

/// The functions of a new VM, which have the saved state. They do nothing yet, and the guest
/// reaches none of them.
#[must_use = "the guest reaches the devices only after `attach`"]
pub struct RestoredPci {
    root: PciRoot,
    placement: Placement,
}

impl fmt::Debug for RestoredPci {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RestoredPci")
            .field("placement", &self.placement)
            .finish_non_exhaustive()
    }
}

impl PciRoot {
    /// Continues with a saved state instead of [`Self::configure`]. All devices must have been
    /// added, in the same slots as before. `map` must be the saved layout of the VM.
    ///
    /// This checks the whole state. After an error, some registers may be changed, so the
    /// devices cannot be used for another VM.
    pub fn restore(
        self,
        map: &AddressMap,
        state: &PciState,
    ) -> Result<RestoredPci, PciNotRestored> {
        // Names all fields, so that none can be forgotten.
        let PciState {
            config_address,
            reset_control,
            functions: saved,
        } = state;
        if !self.set_port_registers(*config_address, *reset_control) {
            return Err(PciNotRestored::ResetControl(*reset_control));
        }
        if !saved.is_sorted_by(|a, b| a.slot < b.slot) {
            return Err(PciNotRestored::Order);
        }
        let list = self.list();
        let functions = saveable(&list).map_err(|slot| PciNotRestored::NotSaveable { slot })?;
        let has_saved = |slot| saved.iter().any(|f| f.slot == slot);
        if let Some(&(slot, _)) = functions.iter().find(|&&(slot, _)| !has_saved(slot)) {
            return Err(PciNotRestored::ExtraDevice { slot });
        }
        let mut placement = Placement::default();
        for state in saved {
            let slot = state.slot;
            let function = functions.iter().find(|(s, _)| *s == slot);
            let &(_, function) = function.ok_or(PciNotRestored::MissingDevice { slot })?;
            let mut space = lock(function);
            state.check_device(&space)?;
            space.set_values(&state.registers);
            for (index, (bar, saved)) in (0..).zip(space.decoding().bars.iter().zip(&state.bars)) {
                let (Some((bar, address)), Some(saved)) = (bar, saved) else {
                    continue;
                };
                let id = BarId { slot, bar: index };
                // A refused BAR stays `Failed`. As a hidden one, it would appear now.
                let state = match (saved.placement, *address) {
                    (BarPlacement::Disabled, None) => continue,
                    (BarPlacement::Visible, Some(address)) => AddressRange::new(address, bar.size)
                        .map(BarState::Visible)
                        .map_err(|_| PciNotRestored::Placement(id))?,
                    (BarPlacement::Hidden, Some(_)) => BarState::Hidden,
                    (BarPlacement::Failed, Some(address)) => BarState::Failed(address),
                    _ => return Err(PciNotRestored::Placement(id)),
                };
                placement.insert(id, bar.space(), state);
            }
        }
        for (&(slot, function), state) in functions.iter().zip(saved) {
            let result = function.set_state(&state.device);
            result.map_err(|error| PciNotRestored::Device { slot, error })?;
        }
        // The devices are stopped now.
        self.begin_stop();
        let same = placement_after_restore(&self, map, &placement);
        if let Some(bar) = placement.first_difference(&same) {
            return Err(PciNotRestored::Placement(bar));
        }
        for (_, function) in &functions {
            function.all_restored();
        }
        Ok(RestoredPci {
            root: self,
            placement,
        })
    }
}

impl RestoredPci {
    /// As [`Saveable::check_content`], for all functions. Returns those that were not compared
    /// completely.
    pub(crate) fn check_content(&self) -> Result<Vec<PartlyRecorded>, PciNotRestored> {
        let mut incomplete = Vec::new();
        for (slot, function) in self.root.list().functions() {
            if let Some(function) = function.saveable() {
                let result = function.check_content();
                let content = result.map_err(|error| PciNotRestored::Device { slot, error })?;
                if let Some(content) = content.filter(|content| !content.is_complete()) {
                    incomplete.push(PartlyRecorded { slot, content });
                }
            }
        }
        Ok(incomplete)
    }

    /// Makes the bus available to the guest as it was: BARs, MMCONFIG and everything that the
    /// host registers for them. Then the functions learn that they may access RAM, if they may.
    /// Therefore everything that they need for that must be restored before.
    ///
    /// The BARs that the host had refused are reported again, because this process does not
    /// know them. The devices do not work before
    /// [`RestoredDevices::resume`](crate::devices::RestoredDevices::resume).
    ///
    /// All other devices must have been added to `editor`. After an error it is gone, because it
    /// can have some of the functions already.
    pub fn attach(self, mut editor: BusEditor) -> Result<RestoredBus, PciNotRestored> {
        let Self { root, placement } = self;
        let mut layout = root.attach_restored(&mut editor, &placement)?;
        for bar in placement.failed() {
            let error = io::Error::other("the host refused it before the VM was saved");
            layout.add_failure(bar, error);
        }
        editor.pci = Some(layout);
        Ok(RestoredBus(editor))
    }
}

/// The bus of a new VM with all of its devices, which wait.
#[must_use = "the devices need a control thread and work only after `RestoredDevices::resume`"]
pub struct RestoredBus(BusEditor);

impl fmt::Debug for RestoredBus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("RestoredBus").field(&self.0.pci).finish()
    }
}

impl RestoredBus {
    /// The caller has to pass on the [`RestoredDevices`](crate::devices::RestoredDevices).
    pub(crate) fn into_editor(self) -> BusEditor {
        self.0
    }
}
