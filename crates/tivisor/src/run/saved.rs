//! What `tivisor restore` does differently from `tivisor run`: the VM comes from saved data.

use std::ffi::OsString;
use std::fmt::Write;
use std::io;
use std::time::Duration;

use tivisor::clock::{ClockError, GuestTime};
use tivisor::host::Host;
use tivisor::linux::BootError;
use tivisor::machine::MachineError;
use tivisor::pci::{
    DeviceNotRestored, PartlyRecorded, PciNotRestored, PciSlot, Property, RecordedContent,
};
use tivisor::restore::{Restored, VmNotRestored};
use tivisor::saved::{Configuration, DeviceKind, RamFileError, SavedState};
use tivisor::vm::{HugePageError, HugePageSize, RamAllocation, VmError};
use tivisor::vmgenid::OnRestore;

use super::variables::NAME;
use super::{Boot, DiskArgument, FIRMWARE_SLOT, RNG_SLOT, number};
use crate::saved_files::{STATE, SavedFiles, SavedSource};

/// PCI slot of the host bridge.
const HOST_BRIDGE_SLOT: u8 = 0;

/// How [`MachineError::NotRestored`] begins. The messages here have the same beginning, so it is
/// removed.
const NOT_RESTORED: &str = "cannot restore the VM: ";

/// Follows an error that has left the saved data as useful as before. That does not mean that another
/// attempt succeeds. It is only about this process, because an earlier one can have used the data.
pub(super) const NOTHING_CHANGED: &str = "this attempt has not run the guest, and has changed \
                                          nothing in the saved data and on the disks";
/// Follows every other error.
pub(super) const DO_NOT_REPEAT: &str = "do not restore the same saved data again: the guest or its \
                                        devices may have changed the disks since then";

/// The arguments that only `restore` has.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct SavedArguments {
    pub(super) files: SavedSource,
    /// Bytes. Without it, the limit is the memory that the host has available.
    pub(super) max_ram: Option<u64>,
    pub(super) time: GuestTime,
    pub(super) keeps_generation_id: bool,
}

/// The values of these arguments, as they are on the command line.
pub(super) struct Values {
    pub(super) directory: Option<OsString>,
    pub(super) descriptors: Option<OsString>,
    pub(super) max_memory: Option<OsString>,
    pub(super) time: Option<OsString>,
    pub(super) max_stopped: Option<OsString>,
    pub(super) generation_id: Option<OsString>,
}

impl SavedArguments {
    /// The error is a message for the user.
    pub(super) fn new(values: Values) -> Result<Self, String> {
        let Values {
            directory,
            descriptors,
            max_memory,
            time,
            max_stopped,
            generation_id,
        } = values;
        let max_ram = max_memory
            .map(|value| {
                let name = "--max-memory-mib";
                let mib = number(&value, name)?;
                mib.checked_mul(1 << 20)
                    .ok_or(format!("{name} {mib} is too large"))
            })
            .transpose()?;
        let is_real = match time {
            None => false,
            Some(value) if value == "saved" => false,
            Some(value) if value == "real" => true,
            Some(value) => return Err(format!("--time is saved or real, not {value:?}")),
        };
        let max_stopped = max_stopped
            .map(|value| number(&value, "--max-stopped-seconds"))
            .transpose()?;
        let time = match (is_real, max_stopped) {
            (false, None) => GuestTime::Saved,
            (false, Some(_)) => {
                return Err(
                    "--max-stopped-seconds needs --time real; otherwise the time of the \
                            guest does not go on"
                        .into(),
                );
            }
            (true, None) => GuestTime::REAL,
            (true, Some(seconds)) => GuestTime::Real {
                max: Duration::from_secs(seconds),
            },
        };
        let keeps_generation_id = match generation_id {
            None => false,
            Some(value) if value == "new" => false,
            Some(value) if value == "keep" => true,
            Some(value) => return Err(format!("--generation-id is new or keep, not {value:?}")),
        };
        Ok(Self {
            files: SavedSource::new(directory, descriptors)?,
            max_ram,
            time,
            keeps_generation_id,
        })
    }

    pub(super) fn generation_id(&self) -> OnRestore {
        match self.keeps_generation_id {
            true => OnRestore::Keep,
            false => OnRestore::New,
        }
    }

    /// The limit for the RAM of the VM. The error is a message for the user.
    ///
    /// This only finds damaged data and mistakes early. It does not promise that the memory is
    /// enough.
    pub(super) fn ram_limit(
        &self,
        host: &Host,
        allocation: RamAllocation,
    ) -> Result<RamLimit, String> {
        let page = allocation.reserved_page();
        Ok(match (self.max_ram, page) {
            (Some(bytes), _) => RamLimit {
                bytes,
                is_chosen: true,
                page,
            },
            // Also those that the kernel may add. Only the attempt shows whether it can.
            (None, Some(page_size)) => RamLimit {
                bytes: host
                    .available_huge_pages(page_size)
                    .map_err(|e| describe_unknown_pages(page_size, &e))?,
                is_chosen: false,
                page,
            },
            (None, None) => RamLimit {
                bytes: host.available_memory().map_err(|e| {
                    format!(
                        "cannot find out from /proc/meminfo how much memory the host has \
                         available: {e}\nhint: set the largest RAM for the VM with \
                         --max-memory-mib"
                    )
                })?,
                is_chosen: false,
                page,
            },
        })
    }
}

/// Why there is no limit for RAM in these pages.
fn describe_unknown_pages(page: HugePageSize, error: &io::Error) -> String {
    if error.kind() == io::ErrorKind::NotFound {
        return format!(
            "the host has no pages of {page}, or their number is not visible here: {error}\n\
             hint: {}. If the host has such pages and only /sys is missing, for example in a \
             container, set the largest RAM for the VM with --max-memory-mib",
            super::HUGE_PAGES_ADVICE
        );
    }
    format!(
        "cannot find out how many reserved pages of {page} the host has: {error}\n\
         hint: set the largest RAM for the VM with --max-memory-mib"
    )
}

/// The largest RAM that the saved VM may have.
#[derive(Debug, Clone, Copy)]
pub(super) struct RamLimit {
    pub(super) bytes: u64,
    /// The user has set it.
    is_chosen: bool,
    /// The size of the pages for the RAM, if the host has to reserve them.
    page: Option<HugePageSize>,
}

impl RamLimit {
    fn check(self, ram: u64) -> Result<(), String> {
        if ram <= self.bytes {
            return Ok(());
        }
        let (limit, hint) = if self.is_chosen {
            (
                "--max-memory-mib allows".to_string(),
                "increase --max-memory-mib",
            )
        } else if let Some(page) = self.page {
            (
                format!("the host has available in reserved pages of {page}"),
                "if the saved data are from a VM of this size, the administrator of the host can \
                 reserve more pages. Otherwise, use --memory-allocation with another value",
            )
        } else {
            (
                "the host has available".into(),
                "if the saved data are from a VM of this size, stop something else, or allow it \
                 with --max-memory-mib",
            )
        };
        Err(format!(
            "the saved VM has {} of RAM, but {limit} only {}\nhint: {hint}",
            size(ram),
            size(self.bytes)
        ))
    }
}

/// The RAM always consists of whole pages, and the kernel also counts in KiB.
fn size(bytes: u64) -> String {
    match bytes % (1 << 20) {
        0 => format!("{} MiB", bytes >> 20),
        _ => format!("{} KiB", bytes >> 10),
    }
}

/// Reads the state, and compares it with what this process has for the VM. The error is a message
/// for the user. A restricted process can do this.
pub(super) fn read_state(
    files: &SavedFiles,
    limit: RamLimit,
    boot: &Boot,
    has_connection: bool,
    disk_slots: &[u8],
    nic_slots: &[u8],
) -> Result<SavedState, String> {
    let state = files
        .read_state()
        .map_err(|e| format!("the file {STATE:?} of the saved VM is not usable: {e}"))?;
    // First, because the devices of both kinds have other places.
    check_start(state.contents.firmware.is_some(), boot)?;
    check_variables(state.contents.variables.is_some(), has_connection)?;
    let configuration = &state.contents.configuration;
    limit.check(configuration.ram())?;
    check_devices(configuration, disk_slots, nic_slots)?;
    Ok(state)
}

/// Whether there is a kernel is the only thing in the arguments that tells how the VM was started.
fn check_start(has_firmware: bool, boot: &Boot) -> Result<(), String> {
    let has_kernel = match boot {
        Boot::Kernel { .. } => true,
        Boot::Firmware { .. } | Boot::SavedFirmware => false,
    };
    match (has_firmware, has_kernel) {
        (true, true) => Err(
            "the saved VM was started with firmware, but the arguments have --kernel\nhint: leave \
             out --kernel, --initramfs and --cmdline; the VM continues with the firmware that was \
             saved with it"
                .into(),
        ),
        (false, false) => Err(
            "the saved VM was started with a kernel, but the arguments have none\nhint: give the \
             same --kernel, --initramfs and --cmdline as for the saved VM, which its next restart \
             needs"
                .into(),
        ),
        _ => Ok(()),
    }
}

/// The VM would continue without its variables, or get those of another one.
fn check_variables(are_saved: bool, has_connection: bool) -> Result<(), String> {
    match (are_saved, has_connection) {
        (true, false) => Err(format!(
            "the saved VM keeps its UEFI variables, but the arguments have no {NAME}\nhint: start \
             tivisor-variables serve with --for-restore and the store of the VM, and give {NAME} with \
             the connection to it"
        )),
        (false, true) => Err(format!(
            "the saved VM does not keep its UEFI variables, but the arguments have {NAME}\nhint: check \
             whether this is the right directory. If it is, leave {NAME} out"
        )),
        _ => Ok(()),
    }
}

/// The library would find the same, but only one device after the other.
fn check_devices(
    configuration: &Configuration,
    disk_slots: &[u8],
    nic_slots: &[u8],
) -> Result<(), String> {
    let saved = configuration.devices.iter();
    let mut saved: Vec<_> = saved.map(|device| (device.slot, device.kind)).collect();
    let of_kind = |slots: &[u8], kind| slots.iter().map(move |&slot| (slot.into(), kind)).collect();
    let [disks, nics]: [Vec<_>; 2] = [
        of_kind(disk_slots, DeviceKind::VirtioDisk),
        of_kind(nic_slots, DeviceKind::VirtioNic),
    ];
    let mut given = vec![(RNG_SLOT.into(), DeviceKind::VirtioRng)];
    given.extend(disks.into_iter().chain(nics));
    for devices in [&mut saved, &mut given] {
        devices.sort_by_key(|&(slot, _)| slot);
    }
    if saved == given {
        return Ok(());
    }
    // Every VM has this one, so the arguments cannot change it.
    if !saved.contains(&(RNG_SLOT.into(), DeviceKind::VirtioRng)) {
        return Err(format!(
            "the saved VM has no device for random numbers in PCI slot {RNG_SLOT}\nhint: {VERSION_ADVICE}"
        ));
    }
    let count = |devices: &[(PciSlot, DeviceKind)]| {
        let of = |kind| devices.iter().filter(|&&(_, k)| k == kind).count();
        (of(DeviceKind::VirtioDisk), of(DeviceKind::VirtioNic))
    };
    let plural = |count, name: &str| match count {
        1 => format!("1 {name}"),
        _ => format!("{count} {name}s"),
    };
    let text = |(disks, nics)| {
        let nics = plural(nics, "network interface");
        format!("{} and {nics}", plural(disks, "disk"))
    };
    let [saved, given] = [&saved, &given].map(|devices| count(devices));
    if saved == given {
        return Err(format!(
            "the saved VM has its devices in other PCI slots than the VMs of this command\n\
             hint: {VERSION_ADVICE}"
        ));
    }
    Err(format!(
        "the saved VM has {}, but the arguments have {}\nhint: {DEVICES_ADVICE}",
        text(saved),
        text(given)
    ))
}

/// Which file each disk of the guest gets. The errors about a disk only have its slot.
pub(super) fn describe_disks<'a>(
    slots: &'a [u8],
    disks: &'a [DiskArgument],
) -> impl Iterator<Item = String> + 'a {
    slots
        .iter()
        .zip(disks)
        .map(|(slot, disk)| format!("PCI slot {slot} of the guest has {}", disk.describe()))
}

/// If the kernel needs more RAM than the saved VM has.
pub(super) const KERNEL_ADVICE: &str = "use the kernel and the initramfs of the saved VM";
const DEVICES_ADVICE: &str = "give the same --disk, --read-only-disk, --disk-with and --nic, in \
                              the same order, as for the saved VM";
/// Damage can also be the reason, but the user cannot see that.
const VERSION_ADVICE: &str = "use the version of TiVisor that has saved the VM";

/// The error, with what the user can change if it does not say that.
///
/// `received_nics` are the slots of the network interfaces whose taps were open already.
pub(super) fn describe(
    error: &MachineError,
    allocation: RamAllocation,
    boot: &Boot,
    received_nics: &[u8],
) -> String {
    let text = error.to_string();
    let text = without_beginning(&text);
    match advice(error, allocation, boot, received_nics) {
        Some(advice) => format!("{text}\nhint: {advice}"),
        None => text.into(),
    }
}

pub(super) fn without_beginning(error: &str) -> &str {
    error.strip_prefix(NOT_RESTORED).unwrap_or(error)
}

/// Whether every VM with this start has the same device in this PCI slot, whatever the arguments are.
fn is_fixed_slot(slot: PciSlot, boot: &Boot) -> bool {
    slot == HOST_BRIDGE_SLOT.into()
        || slot == RNG_SLOT.into()
        || slot == FIRMWARE_SLOT.into()
            && matches!(boot, Boot::Firmware { .. } | Boot::SavedFirmware)
}

/// The slot of the device that does not fit to the saved one.
fn slot_of(error: &VmNotRestored) -> Option<PciSlot> {
    match error {
        VmNotRestored::OtherDevice { slot } => Some(*slot),
        VmNotRestored::Pci(
            PciNotRestored::MissingDevice { slot }
            | PciNotRestored::ExtraDevice { slot }
            | PciNotRestored::NotSaveable { slot }
            | PciNotRestored::OtherDevice { slot, .. }
            | PciNotRestored::Device { slot, .. },
        ) => Some(*slot),
        _ => None,
    }
}

fn advice(
    error: &MachineError,
    allocation: RamAllocation,
    boot: &Boot,
    received_nics: &[u8],
) -> Option<&'static str> {
    let error = match error {
        MachineError::Boot(
            BootError::KernelDoesNotFit { .. } | BootError::InitramfsTooLarge { .. },
        ) => return Some(KERNEL_ADVICE),
        MachineError::NotRestored(error) => error,
        // The rest is about the kernel, and does not depend on where the VM comes from.
        _ => return super::advice(error, allocation),
    };
    Some(match error {
        VmNotRestored::Clocks(ClockError::TooLong { .. }) => {
            "check that the clocks of both hosts are right. --time saved continues with the time \
             of the save. --max-stopped-seconds allows more, but then programs in the guest can \
             read wrong times for a moment"
        }
        VmNotRestored::Ram(RamFileError::OtherState { .. }) => {
            "both files have to be from the same save"
        }
        VmNotRestored::Pci(PciNotRestored::Device {
            error:
                DeviceNotRestored::OtherContent {
                    flush_had_failed: true,
                    ..
                },
            ..
        }) => {
            "first check the order of the disks, and whether somebody has used this one after the \
             save. If neither is the reason, the host has probably lost writes after the failed flush. \
             Then only a copy of the disk that was made after the save, while the VM was paused, can \
             still have them. Start the VM from its disks with tivisor run only if there is no such copy"
        }
        VmNotRestored::Pci(PciNotRestored::Device {
            error: DeviceNotRestored::OtherContent { .. },
            ..
        }) => {
            "the disks can be in another order than for the saved VM, or somebody has used this one \
             after the save. The saved VM can only continue with its disks as they were at the save, \
             or with copies from that time"
        }
        // The new value is the one of the argument here, and a change of the tap does not help.
        VmNotRestored::Pci(PciNotRestored::Device {
            slot,
            error:
                DeviceNotRestored::Differs {
                    property: Property::Mtu,
                    ..
                },
        }) if received_nics.iter().any(|&nic| *slot == nic.into()) => {
            "first check that this is the right tap, because another one can be in another network. \
             If it is, set mtu= in --nic-with to the value of the saved VM, and check that the tap \
             has this MTU too, because TiVisor does not compare it"
        }
        VmNotRestored::Pci(PciNotRestored::Device {
            error:
                DeviceNotRestored::Differs {
                    property: Property::Mtu,
                    ..
                },
            ..
        }) => {
            "first check that this is the right tap, because another one can be in another network. \
             The MTU is the one of the tap: if the tap is right, set it to the value of the saved VM, \
             for example with ip link set TAP mtu NUMBER"
        }
        VmNotRestored::Pci(PciNotRestored::Device {
            error:
                DeviceNotRestored::Differs {
                    property: Property::Discard,
                    ..
                },
            ..
        }) => {
            "if the order of the disks is right, give this one with --disk-with discard,file=FILE if \
             DISCARD was enabled when the VM was saved, and without discard if it was disabled"
        }
        // The host or damaged data are the reason, not the arguments or the version.
        VmNotRestored::Pci(
            PciNotRestored::BarRefused { .. }
            | PciNotRestored::ResetControl(_)
            | PciNotRestored::Order
            | PciNotRestored::Bus(_)
            | PciNotRestored::Placement(_)
            | PciNotRestored::Device {
                error:
                    DeviceNotRestored::ContentNotRead(_)
                    | DeviceNotRestored::Host(_)
                    | DeviceNotRestored::Invalid(_),
                ..
            },
        ) => return None,
        // The arguments cannot change these devices.
        error if slot_of(error).is_some_and(|slot| is_fixed_slot(slot, boot)) => VERSION_ADVICE,
        // Nor can they change these properties, which every device of the same kind has.
        // For a disk they only choose the file and the access.
        VmNotRestored::Pci(
            PciNotRestored::OtherDevice { .. }
            | PciNotRestored::NotSaveable { .. }
            | PciNotRestored::Device {
                error:
                    DeviceNotRestored::Differs {
                        property:
                            Property::LogicalBlock
                            | Property::PhysicalBlock
                            | Property::OptimalIo
                            | Property::Identifier,
                        ..
                    }
                    | DeviceNotRestored::OtherKind
                    | DeviceNotRestored::Vectors(_)
                    | DeviceNotRestored::UnknownFeatures { .. },
                ..
            },
        ) => VERSION_ADVICE,
        VmNotRestored::OtherDevice { .. } | VmNotRestored::Pci(_) => DEVICES_ADVICE,
        VmNotRestored::OtherFirmwareItem { .. } => VERSION_ADVICE,
        VmNotRestored::Vm(VmError::AllocateRam(e)) if e.raw_os_error() == Some(libc::EFBIG) => {
            "the limit for the size of files (ulimit -f) has to be at least as large as the RAM"
        }
        // The first is about the reservation, and the second about the pages themselves, which only
        // belong to the RAM when its content is read.
        VmNotRestored::Vm(VmError::HugePages(
            HugePageError::NotReserved { .. }
            | HugePageError::TooFewPages { .. }
            | HugePageError::TooLittleMemory { .. },
        )) => {
            "the administrator of the host can reserve more pages. Otherwise, use \
             --memory-allocation with another value"
        }
        VmNotRestored::Vm(VmError::HugePages(_))
        | VmNotRestored::Ram(RamFileError::Prepare(VmError::HugePages(_))) => {
            super::HUGE_PAGES_ADVICE
        }
        VmNotRestored::Vm(VmError::AllocateRam(_) | VmError::AvailableMemoryUnknown(_))
            if allocation != RamAllocation::OnDemand =>
        {
            "use --memory-allocation on-demand, which only needs the memory that the guest uses"
        }
        _ => return None,
    })
}

/// What the log says about a successful restore. Events tell the rest, for example MSRs that are
/// missing.
pub(super) fn describe_restored(restored: &Restored) -> String {
    let Restored {
        id,
        generation_id,
        tsc_frequency,
        stopped,
        advanced,
        advance_delay,
        disks_partly_compared,
        timer_interrupts_added,
        ..
    } = restored;
    let mut text = format!(
        "restored the saved VM {id}; its VM Generation ID is {generation_id}\n\
         the guest had been stopped for {:.3} s before the save, and its clocks were advanced by \
         {:.3} s",
        stopped.as_secs_f64(),
        advanced.as_secs_f64()
    );
    // Writing to a string cannot fail.
    if !advance_delay.is_zero() {
        let ms = advance_delay.as_secs_f64() * 1e3;
        let _ = write!(text, ", which leaves them {ms:.3} ms behind");
    }
    let (guest, host) = (tsc_frequency.guest_khz(), tsc_frequency.host_khz());
    let _ = write!(text, "; its TSC has {guest} kHz");
    if guest != host {
        let _ = write!(text, ", and the one of the host {host} kHz");
        if !tsc_frequency.is_exact() {
            let ppm = tsc_frequency.error_ppm();
            let _ = write!(text, ", which is not corrected ({ppm:+.1} ppm)");
        }
    }
    if !timer_interrupts_added.is_empty() {
        let _ = write!(
            text,
            "; the timers of the vCPUs {timer_interrupts_added:?} have sent an interrupt at once"
        );
    }
    for PartlyRecorded { slot, content, .. } in disks_partly_compared {
        text += &describe_partly_compared(*slot, *content);
    }
    text
}

fn describe_partly_compared(slot: PciSlot, content: RecordedContent) -> String {
    let RecordedContent { recorded, chosen } = content;
    if recorded == 0 {
        return format!(
            "\nwarning: the save has recorded no block of the disk in PCI slot {slot}, so its content \
             was not compared. This can be a wrong disk of the same size, or a changed one"
        );
    }
    format!(
        "\nwarning: the save has recorded only {recorded} of {chosen} blocks of the disk in PCI slot \
         {slot}, so another or a changed disk can be unnoticed"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_host_without_pages_of_this_size_has_two_possible_reasons() {
        let describe = |code| {
            let error = io::Error::from_raw_os_error(code);
            describe_unknown_pages(HugePageSize::OneGib, &error)
        };
        let missing = describe(libc::ENOENT);
        assert!(missing.contains("no pages of 1 GiB"), "{missing}");
        assert!(
            missing.contains("hint: use --memory-allocation"),
            "{missing}"
        );
        assert!(
            missing
                .contains("only /sys is missing, for example in a container, set the largest RAM"),
            "{missing}"
        );
        let unreadable = describe(libc::EACCES);
        assert!(unreadable.contains("--max-memory-mib"), "{unreadable}");
        assert!(!unreadable.contains("--memory-allocation"), "{unreadable}");
    }

    #[test]
    fn a_disk_that_was_not_compared_gives_a_clearer_warning() {
        let text = |recorded| {
            let chosen = 210;
            describe_partly_compared(3.into(), RecordedContent { recorded, chosen })
        };
        let none = text(0);
        assert!(
            none.contains("no block of the disk in PCI slot 3"),
            "{none}"
        );
        assert!(none.contains("was not compared"), "{none}");
        let some = text(1);
        assert!(some.contains("only 1 of 210 blocks"), "{some}");
        assert!(!some.contains("not compared"), "{some}");
    }
}
