//! The state of a VM as data that can be stored.
//!
//! `docs/spec/01-vm-execution/04-saved-state.md` describes the format. RAM is in another file.
//!
//! The data contain secrets of the guest, and nothing in them shows whether somebody has
//! changed them. Encryption and authentication are up to whoever stores them.

use std::fmt;
use std::fs::File;
use std::io::{self, Read};

use tivisor_common::random;

mod configuration;
mod file;
mod firmware;
pub(crate) mod format;
mod kvm;
#[cfg(not(miri))]
mod ram;
#[cfg(miri)]
#[path = "no_ram.rs"]
mod ram;
mod saved_by;
#[cfg(test)]
mod tests;
mod variables;

pub use configuration::{Configuration, CpuidEntry, DeviceKind, DeviceSlot, VcpuConfiguration};
pub use firmware::{FirmwareImage, FirmwareState};
pub use format::{FormatError, ItemError};
pub use ram::RamFileError;
pub use saved_by::SavedBy;
pub use variables::VariablesState;

pub use crate::fw_cfg::{FwCfgState, ItemChecksum};
pub(crate) use ram::{read_ram, write_ram};

use crate::clock::ClockState;
use crate::cpuid::told_uefi_address_bits;
use crate::interrupts::IoapicState;
use crate::lpc;
use crate::pci::{PciSlot, PciState};
use crate::power::{GeneralEvent, PowerState};
use crate::rtc::RtcState;
use crate::serial::SerialState;
use crate::vcpu_state::VcpuState;
pub(crate) use configuration::MAX_VCPUS;
use file::{FromStart, Target};
use format::{HEADER_LEN, Header, Item, Layout, Reader, decode, encode, sections};

/// Connects a saved state with the file of its RAM. It is different each time a VM is saved.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct SavedId(pub(crate) [u8; 16]);

impl SavedId {
    /// Creates a random ID.
    pub fn random() -> io::Result<Self> {
        random::id().map(Self)
    }
}

impl Item<ItemError> for SavedId {
    const MIN_LEN: usize = 16;

    fn write(&self, out: &mut Vec<u8>) -> Result<(), ItemError> {
        self.0.write(out)
    }

    fn read(input: &mut Reader<'_>) -> Result<Self, ItemError> {
        <[u8; 16]>::read(input).map(Self)
    }

    fn layout(layout: &mut Layout) -> String {
        <[u8; 16] as Item<ItemError>>::layout(layout)
    }
}

impl fmt::Display for SavedId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}

impl fmt::Debug for SavedId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SavedId({self})")
    }
}

/// Which definition of a machine the VM has. It decides what the guest finds where, so it
/// never changes for a VM (S-G5, D-13).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum MachineVersion {
    /// The third version of the machine for direct boot of Linux. The first one had no tables for
    /// SMBIOS, and the second one no VM Generation ID. VMs with these cannot be restored.
    DirectBoot3,
    /// The first version of the machine that starts from UEFI firmware. The guest finds the image of
    /// the firmware, its configuration device and the LPC bridge.
    Uefi1,
    /// The first version of the machine that starts from UEFI firmware, and whose UEFI variables are
    /// kept by another process ([`Firmware::variables`]). The guest also finds the device for them.
    ///
    /// [`Firmware::variables`]: crate::firmware::Firmware::variables
    UefiVariables1,
}

/// Gives each machine its type and its version. It does not compile if one is missing.
macro_rules! machines {
    ($($machine:ident = $kind:literal, version $version:literal);+ $(;)?) => {
        impl MachineVersion {
            #[cfg(test)]
            const ALL: &[Self] = &[$(Self::$machine),+];

            /// The type and the version.
            fn numbers(self) -> (u16, u16) {
                match self {
                    $(Self::$machine => ($kind, $version)),+
                }
            }

            #[deny(unreachable_patterns)]
            fn from_numbers(kind: u16, version: u16) -> Option<Self> {
                match (kind, version) {
                    $(($kind, $version) => Some(Self::$machine),)+
                    _ => None,
                }
            }
        }
    };
}

// The document has the same list.
machines! {
    DirectBoot3 = 1, version 3;
    Uefi1 = 2, version 1;
    UefiVariables1 = 3, version 1;
}

impl MachineVersion {
    /// Finds what no VM with this machine can have. The text names what is wrong.
    fn check(self, configuration: &Configuration) -> Result<(), &'static str> {
        let addresses = &configuration.addresses;
        let possible = match self {
            Self::DirectBoot3 => addresses.is_direct_boot(),
            // The firmware calculates the same from what it finds in the CPUID.
            Self::Uefi1 | Self::UefiVariables1 => configuration.vcpus.iter().all(|vcpu| {
                let bits = vcpu
                    .cpuid()
                    .and_then(|cpuid| told_uefi_address_bits(&cpuid));
                bits.is_some_and(|bits| addresses.is_uefi(bits, self.has_variables()))
            }),
        };
        possible
            .then_some(())
            .ok_or("the address ranges for this type of machine")
    }

    /// Whether the VM has firmware, and the devices for it.
    fn has_firmware(self) -> bool {
        match self {
            Self::DirectBoot3 => false,
            Self::Uefi1 | Self::UefiVariables1 => true,
        }
    }

    /// Whether another process keeps the UEFI variables of the VM.
    pub fn has_variables(self) -> bool {
        match self {
            Self::DirectBoot3 | Self::Uefi1 => false,
            Self::UefiVariables1 => true,
        }
    }
}

/// Everything about a stopped VM except for its RAM.
#[derive(Debug, Clone, PartialEq)]
pub struct SavedState {
    /// The file with the RAM has the same.
    pub id: SavedId,
    /// The definition of the machine.
    pub machine: MachineVersion,
    /// The state itself.
    pub contents: Contents,
}

/// The parts of a [`SavedState`]. Each is one section in the data.
#[derive(Debug, Clone, PartialEq)]
pub struct Contents {
    /// The program that has saved the VM. Only for people.
    pub saved_by: SavedBy,
    /// What never changes while the VM exists.
    pub configuration: Configuration,
    /// Each vCPU, in the order of the APIC IDs.
    pub vcpus: Vec<VcpuState>,
    /// The clocks that all vCPUs share, and the power management timer.
    pub clocks: ClockState,
    /// The IOAPIC and its routes.
    pub ioapic: IoapicState,
    /// The real-time clock and its memory.
    pub rtc: RtcState,
    /// The registers of ACPI for the power management and for events.
    pub power: PowerState,
    /// The serial port.
    pub serial: SerialState,
    /// The PCI bus with its devices.
    pub pci: PciState,
    /// The firmware, if the VM starts from it.
    pub firmware: Option<FirmwareState>,
    /// The UEFI variables, if another process keeps them. Other machines do not have the section, so
    /// their data are the same as before there was one.
    pub variables: Option<VariablesState>,
}

// The document has the same list, and says what to do when it changes. Numbers of types are never
// used again for something else.
// The first one stays the first one, with this number and this version (`SavedBy`).
sections!(Contents {
    saved_by: SavedBy = 10, version 1;
    configuration: Configuration = 1, version 4;
    vcpus: Vec<VcpuState> [MAX_VCPUS] = 2, version 1;
    clocks: ClockState = 3, version 2;
    ioapic: IoapicState = 4, version 1;
    rtc: RtcState = 5, version 1;
    power: PowerState = 6, version 1;
    serial: SerialState = 7, version 2;
    pci: PciState = 8, version 4;
    firmware: Option<FirmwareState> = 9, version 1;
} optional {
    variables: VariablesState = 11, version 1;
});

/// Why a [`SavedState`] could not be read or written.
#[derive(Debug)]
pub enum SavedStateError {
    /// The file could not be read or written.
    Io(io::Error),
    /// The data are wrong.
    Format {
        /// What is wrong.
        error: FormatError,
        /// The program that has saved the VM, if the reason can be that it is another version. The
        /// data can be damaged, so this is not certain.
        saved_by: Option<SavedBy>,
    },
}

impl fmt::Display for SavedStateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "cannot access the saved state: {e}"),
            Self::Format {
                error,
                saved_by: Some(saved_by),
            } => write!(f, "{error}. The VM was saved by {saved_by}"),
            Self::Format { error, .. } => error.fmt(f),
        }
    }
}

impl std::error::Error for SavedStateError {}

impl From<io::Error> for SavedStateError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<FormatError> for SavedStateError {
    fn from(error: FormatError) -> Self {
        Self::Format {
            error,
            saved_by: None,
        }
    }
}

impl SavedStateError {
    /// The error for data that begin with `start`.
    fn with_program(error: FormatError, start: &[u8]) -> Self {
        let can_be_another_version = match error {
            FormatError::Version { .. }
            | FormatError::Machine { .. }
            | FormatError::UnknownSection(_)
            | FormatError::MissingSection(_)
            | FormatError::SectionVersion { .. }
            // For example a kind of device that this version does not know.
            | FormatError::Section { .. } => true,
            FormatError::NotSavedState
            | FormatError::Length(_)
            | FormatError::Truncated
            | FormatError::ExtraData
            | FormatError::Checksum
            | FormatError::DuplicateSection(_) => false,
        };
        let saved_by = can_be_another_version.then(|| SavedBy::find(start));
        Self::Format {
            error,
            saved_by: saved_by.flatten(),
        }
    }
}

impl SavedState {
    /// Returns the data. Fails if they would not be accepted by [`Self::from_bytes`].
    pub fn to_bytes(&self) -> Result<Vec<u8>, FormatError> {
        let Self {
            id,
            machine,
            contents,
        } = self;
        let header = Header {
            machine: *machine,
            id: *id,
        };
        let data = encode(&header, contents)?;
        self.check()?;
        Ok(data)
    }

    /// Checks data that may come from anywhere. They must not have anything before or after
    /// the state.
    pub fn from_bytes(data: &[u8]) -> Result<Self, FormatError> {
        let (Header { machine, id }, contents) = decode(data)?;
        let state = Self {
            id,
            machine,
            contents,
        };
        state.check()?;
        Ok(state)
    }

    /// Checks what needs more than one section, or the header.
    fn check(&self) -> Result<(), FormatError> {
        let wrong = |section| move |error| FormatError::Section { section, error };
        let check = |section, possible: bool, item| {
            let result = possible.then_some(()).ok_or(ItemError::Value(item));
            result.map_err(wrong(section))
        };
        let Contents {
            // Nothing depends on the version, on purpose.
            saved_by: _,
            configuration,
            vcpus,
            clocks,
            ioapic,
            // These depend on nothing else.
            rtc: _,
            power,
            serial: _,
            pci,
            firmware,
            variables,
        } = &self.contents;
        let checked = self.machine.check(configuration);
        checked.map_err(|item| wrong("configuration")(item.into()))?;
        let has_firmware = self.machine.has_firmware();
        let is_expected = firmware.is_some() == has_firmware;
        check("firmware", is_expected, "whether there is firmware")?;
        // Not only the wrong value: a program that knows no such machine has refused it already.
        let is_expected = variables.is_some() == self.machine.has_variables();
        check(
            "variables",
            is_expected,
            "whether another process keeps them",
        )?;
        if let (Some(firmware), Some(variables)) = (firmware, variables) {
            // Otherwise the VM would have ended before the save.
            let is_right = variables.device.was_used || !firmware.device.loader_selected;
            check("variables", is_right, "that the firmware has not used them")?;
        }

        let count = configuration.vcpus.len();
        let ids = vcpus.iter().map(|vcpu| vcpu.id);
        let expected =
            (0..configuration.topology.vcpus()).map(|i| configuration.topology.apic_id(i));
        check("vcpus", ids.eq(expected), "the IDs of the vCPUs")?;
        let is_complete = clocks.tsc.len() == count && clocks.tsc_offsets.len() == count;
        check("clocks", is_complete, "the number of TSCs")?;
        let unfinished = ioapic.check_eois(vcpus.iter().map(|vcpu| &vcpu.lapic));
        unfinished.map_err(|e| wrong("ioapic")(e.into()))?;
        // The host bridge comes first. The bridge for the firmware has the last slot.
        let slots = [PciSlot::on_bus_0(0)]
            .into_iter()
            .chain(configuration.devices.iter().map(|d| d.slot))
            .chain(has_firmware.then_some(lpc::SLOT.into()));
        let is_same = pci.functions.iter().map(|f| f.slot).eq(slots);
        check("pci", is_same, "the slots of the devices")?;
        // Only ports for hotplug have this event, and they remember that the guest has allowed it. A
        // file for a VM without them is as strict as before there were any.
        let has_event = |bits| bits & GeneralEvent::Hotplug.bit() != 0;
        let (happened, allowed) = (
            has_event(power.general.status),
            has_event(power.general.enable),
        );
        let mut ports = pci.hotplug_ports().map(|(_, port)| port.guest_was_ready);
        let is_possible = match ports.next() {
            None => !happened && !allowed,
            Some(was_ready) => was_ready || !allowed,
        };
        check("power", is_possible, "the event for hotplug")
    }

    /// Replaces the content of `file` by the data, and returns when they are on the disk.
    ///
    /// The data contain secrets of the guest, so only the owner should have access to the file.
    /// After creating it, the caller also has to wait until its name is on the disk. After a
    /// failure, the caller has to delete the file: it can contain a part of the secrets, or even
    /// a complete state that was not on the disk yet.
    pub fn write_to(&self, file: &File) -> Result<(), SavedStateError> {
        self.store_in(file)
    }

    fn store_in(&self, target: &impl Target) -> Result<(), SavedStateError> {
        let data = self.to_bytes()?;
        target.set_len(0)?;
        target.store(&data, 0)?;
        target.sync()?;
        Ok(())
    }

    /// Reads and checks a state that is a whole file. This does not use or change the position in
    /// the file. A process with the restrictions of `tivisor run` can do it (D-41).
    pub fn read_from_file(file: &File) -> Result<Self, SavedStateError> {
        Self::read_from(FromStart { file, position: 0 })
    }

    /// Whether `file` is the file with the RAM of this state: its header and its length. This does not
    /// read the RAM, so it does not find a change there.
    pub fn check_ram(&self, file: &File) -> Result<(), RamFileError> {
        ram::check_ram(&self.contents.configuration.addresses, self.id, file)
    }

    /// Reads and checks a state that is everything until the end of `input`.
    pub fn read_from(mut input: impl Read) -> Result<Self, SavedStateError> {
        /// The length in the header can be wrong, so memory is only allocated for this much
        /// more than was already there.
        const STEP: usize = 512 << 10;

        let mut data = vec![0; HEADER_LEN];
        input.read_exact(&mut data).map_err(|e| match e.kind() {
            io::ErrorKind::UnexpectedEof => FormatError::Truncated.into(),
            _ => SavedStateError::Io(e),
        })?;
        let start = data.first_chunk().ok_or(FormatError::Truncated)?;
        let (_, len) = match Header::read(start) {
            Ok(header) => header,
            Err(error) => {
                // This is only for the message, so a failure to read more does not matter.
                let more = (SavedBy::MAX_END - HEADER_LEN) as u64;
                let _ = input.take(more).read_to_end(&mut data);
                return Err(SavedStateError::with_program(error, &data));
            }
        };
        while data.len() < len {
            let step = STEP.min(len - data.len());
            data.reserve_exact(step);
            if input.by_ref().take(step as u64).read_to_end(&mut data)? < step {
                return Err(FormatError::Truncated.into());
            }
        }
        if input.take(1).read_to_end(&mut Vec::new())? != 0 {
            return Err(FormatError::ExtraData.into());
        }
        Self::from_bytes(&data).map_err(|error| SavedStateError::with_program(error, &data))
    }
}
