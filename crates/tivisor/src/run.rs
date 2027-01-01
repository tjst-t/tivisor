//! `tivisor run` and `tivisor restore`: one VM without a daemon.

use std::ffi::OsString;
use std::fmt::Display;
use std::fs::File;
use std::io::{self, ErrorKind, IsTerminal, Read, Write};
use std::mem::ManuallyDrop;
use std::ops::RangeInclusive;
use std::os::fd::{AsFd, AsRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixListener;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use tivisor::address_map::{AddressMap, LayoutError};
use tivisor::api::{Console, Server, SocketFile, new_instance, warning_text};
use tivisor::control::{Event, ResetReason};
use tivisor::firmware::Firmware;
use tivisor::host::Host;
use tivisor::isolation::{Isolation, Uses};
use tivisor::linux::{BootError, Kernel};
use tivisor::machine::{BootSource, Config, Machine, MachineError, SavedVm};
use tivisor::on_panic;
use tivisor::ownership::RestoredFrom;
use tivisor::pci::PciSlot;
use tivisor::serial::SerialInput;
use tivisor::smbios::{SerialNumber, SystemIdentity, Uuid};
use tivisor::stop::{self, SignalCheckError};
use tivisor::topology::Topology;
use tivisor::virtio::{MOST_IO_THREADS, OffloadLimit, VirtioPci, WriteErrors};
use tivisor::vm::{
    HiddenFeatures, HugePageError, HugePageSize, RamAllocation, VmError, multiples_around,
};

use crate::disk_file::{self, DiskArgument};
use crate::nic::{self, NicArgument};
use crate::output::{Format, Line, Output};
use crate::panics::{self, Backtraces};
use crate::preparation::{self, ArgumentFile, Input};
use crate::saved_files::{self, SavedSource};
use crate::signals::EndSignals;

mod end;
mod image_info;
mod ownership;
mod saved;
mod socket;
mod status;
mod variables;
use end::{Interruption, Outcome, handle_signals, lock, not_started};
use image_info::{InfoFile, InfoSource};
use saved::SavedArguments;
use status::{Source, device_names};

#[cfg(test)]
pub(crate) mod defects;

/// Exit code when the VM could not start. A restored VM has not continued then, so its saved data can
/// be used again.
const EXIT_NOT_STARTED: u8 = 1;
/// Exit code when the VM started and could not continue, and when this program has a defect.
const EXIT_FAILED: u8 = 3;
/// The VM was ended through the API, and data can be lost.
const EXIT_DATA_LOST: u8 = 5;

/// A guest can restart as often as it likes, so this is reported at most this often.
const RESET_INTERVAL: Duration = Duration::from_secs(60);

/// The longest value of `--failure-timeout`. Whoever needs longer has forgotten the VM.
pub const MAX_FAILURE_TIMEOUT: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// How long the guest may take to turn its power off after a signal, without `--shutdown-timeout`.
pub const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(30);
/// The longest value of `--shutdown-timeout`. It finds a value in milliseconds only if that is more
/// than this: 60000 is accepted, and means almost 17 hours.
pub const MAX_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);

/// PCI slot of the device for random numbers.
const RNG_SLOT: u8 = 1;
/// PCI slot of the first disk. The others follow in the order of the command line. The network
/// interfaces have the last slots, from the end ([`Boot::assign_slots`]), so that another disk does not
/// change the slot of an interface.
const FIRST_DISK_SLOT: u8 = 2;
/// PCI slot of the device that a VM with firmware always has ([`BootSource::Firmware`]).
///
/// [`BootSource::Firmware`]: tivisor::machine::BootSource::Firmware
const FIRMWARE_SLOT: u8 = 31;

/// The kernel and the initramfs have to be in the RAM below this address.
const LOW_RAM: u64 = 3 << 30;

/// What the command line asks for.
#[derive(Debug, PartialEq, Eq)]
pub struct Arguments {
    source: VmSource,
    /// For a restored VM, this is only used from its next reset on.
    boot: Boot,
    allocation: RamAllocation,
    disks: Vec<DiskArgument>,
    nics: Vec<NicArgument>,
    /// The management API.
    api: Option<socket::Arguments>,
    /// Whether the guest waits until somebody resumes the VM.
    paused: bool,
    /// Whether the process restricts itself before it handles anything of the guest.
    isolation: bool,
    /// Which record says whether the VM may start.
    ownership: Option<ownership::Arguments>,
    /// The connection to the process that keeps the UEFI variables. Only with firmware and a record.
    variables: Option<variables::Arguments>,
    /// How long the VM waits for the operator after a failure.
    failure_timeout: Duration,
    /// How long the guest may take to turn its power off after a signal.
    shutdown_timeout: Duration,
    /// What a disk does if the host cannot write.
    write_errors: WriteErrors,
}

/// Where the VM comes from.
#[derive(Debug, PartialEq, Eq)]
enum VmSource {
    /// It is new.
    New(NewVm),
    /// It continues. The saved data have everything that [`NewVm`] has.
    Saved(SavedArguments),
}

/// What only a new VM needs.
#[derive(Debug, PartialEq, Eq)]
struct NewVm {
    cpus: u32,
    /// Bytes.
    memory: u64,
    identity: SystemIdentity,
}

/// The two commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Run,
    Restore,
}

/// How the VM starts.
#[derive(Debug, PartialEq, Eq)]
enum Boot {
    /// Linux without firmware.
    Kernel {
        kernel: PathBuf,
        initramfs: Option<PathBuf>,
        command_line: OsString,
    },
    /// UEFI firmware, which boots from the disks.
    Firmware { image: PathBuf, info: InfoSource },
    /// The firmware that the saved data have.
    SavedFirmware,
}

impl Boot {
    /// Combines the values of the arguments. The error is a message for the user.
    fn new(
        kernel: Option<OsString>,
        initramfs: Option<OsString>,
        command_line: Option<OsString>,
        firmware: Option<OsString>,
        firmware_info: Option<OsString>,
        has_disks: bool,
    ) -> Result<Self, String> {
        if firmware.is_none() && firmware_info.is_some() {
            return Err("--firmware-info needs --firmware".into());
        }
        let firmware = match (kernel, firmware) {
            (Some(kernel), None) => {
                return Ok(Self::Kernel {
                    kernel: kernel.into(),
                    initramfs: initramfs.map(PathBuf::from),
                    command_line: command_line.unwrap_or_default(),
                });
            }
            (None, Some(firmware)) => firmware,
            (Some(_), Some(_)) => {
                return Err(
                    "--kernel and --firmware cannot be used together: the VM starts \
                            either a kernel or firmware"
                        .into(),
                );
            }
            (None, None) => {
                return Err("--kernel or --firmware is missing".into());
            }
        };
        Self::check_without_kernel(initramfs, command_line, "with --firmware")?;
        if !has_disks {
            return Err(
                "--firmware needs a disk to boot from; add one, for example with --disk".into(),
            );
        }
        let image = PathBuf::from(firmware);
        let info = InfoSource::new(&image, firmware_info);
        Ok(Self::Firmware { image, info })
    }

    /// As [`Self::new`], for a saved VM. Without a kernel, it must have firmware, which is only known
    /// when its data are read.
    fn of_saved_vm(
        kernel: Option<OsString>,
        initramfs: Option<OsString>,
        command_line: Option<OsString>,
    ) -> Result<Self, String> {
        if kernel.is_some() {
            return Self::new(kernel, initramfs, command_line, None, None, false);
        }
        Self::check_without_kernel(initramfs, command_line, "for a VM with firmware")?;
        Ok(Self::SavedFirmware)
    }

    fn check_without_kernel(
        initramfs: Option<OsString>,
        command_line: Option<OsString>,
        otherwise: &str,
    ) -> Result<(), String> {
        for (name, value) in [("--initramfs", initramfs), ("--cmdline", command_line)] {
            if value.is_some() {
                return Err(format!(
                    "{name} needs --kernel; {otherwise}, it comes from the boot loader on the disk"
                ));
            }
        }
        Ok(())
    }

    /// PCI slots that disks and network interfaces can have.
    fn slots(&self) -> RangeInclusive<u8> {
        let last = match self {
            Self::Kernel { .. } => 31,
            Self::Firmware { .. } | Self::SavedFirmware => FIRMWARE_SLOT - 1,
        };
        FIRST_DISK_SLOT..=last
    }

    /// How many disks and network interfaces the arguments can have together.
    fn most_devices(&self) -> usize {
        let slots = self.slots().len();
        match self {
            Self::Kernel { .. } | Self::Firmware { .. } => slots,
            // If the kernel is missing by mistake, the saved VM can have one more. This is found when
            // the saved data are read, with a better message.
            Self::SavedFirmware => slots + 1,
        }
    }

    /// The slots of so many disks and network interfaces, in the order of the command line.
    fn assign_slots(&self, disks: usize, nics: usize) -> (Vec<u8>, Vec<u8>) {
        let mut slots = self.slots();
        // Only possible with [`Self::SavedFirmware`]. No VM with firmware has so many, so it is
        // refused. Until then, every device needs a slot, or it would be ignored.
        if disks + nics > slots.len() {
            slots = FIRST_DISK_SLOT..=slots.end() + 1;
        }
        (
            slots.clone().take(disks).collect(),
            slots.rev().take(nics).collect(),
        )
    }

    /// The slots of the ports for hotplug: the largest that are free behind the disks and network
    /// interfaces. `None` if there are not enough. Port 0 is the first, so that another port changes
    /// neither the earlier ones nor any device (S-E1).
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "the argument for such ports comes later")
    )]
    fn hotplug_slots(&self, disks: usize, nics: usize, ports: usize) -> Option<Vec<u8>> {
        let free = self.slots().rev().skip(nics);
        let free = free.take(self.slots().len().checked_sub(disks + nics)?);
        let slots: Vec<_> = free.take(ports).collect();
        (slots.len() == ports).then_some(slots)
    }
}

impl Arguments {
    /// Reads the arguments after the command. The error is a message for the user.
    pub fn parse(command: Command, arguments: &[OsString]) -> Result<Self, String> {
        /// Each of these is there at most once. The order is that of the values below, and the compiler
        /// compares the numbers.
        const ONCE: [&str; 25] = [
            "--kernel",
            "--initramfs",
            "--cmdline",
            "--firmware",
            "--firmware-info",
            "--cpus",
            "--memory-mib",
            "--memory-allocation",
            "--uuid",
            "--system-serial-number",
            "--api",
            "--api-fd",
            "--api-user",
            "--isolation",
            "--ownership",
            "--ownership-claim",
            "--max-memory-mib",
            "--time",
            "--max-stopped-seconds",
            "--generation-id",
            SavedSource::NAME,
            "--failure-timeout",
            "--shutdown-timeout",
            "--write-errors",
            variables::NAME,
        ];
        const NICS: [&str; 2] = ["--nic", "--nic-with"];
        let mut values = [const { None::<OsString> }; ONCE.len()];
        let (mut disks, mut nics) = (Vec::new(), Vec::new());
        let mut directory = None;
        let mut paused = false;
        let is_restore = command == Command::Restore;
        let mut arguments = arguments.iter();
        while let Some(argument) = arguments.next() {
            let bytes = argument.as_bytes();
            if is_restore && !bytes.starts_with(b"-") {
                if directory.replace(argument.clone()).is_some() {
                    return Err(format!("{argument:?} is a second directory"));
                }
                continue;
            }
            let (name, value) = match bytes.iter().position(|&b| b == b'=') {
                Some(i) => (&bytes[..i], Some(&bytes[i + 1..])),
                None => (bytes, None),
            };
            // The only one without a value.
            if name == b"--paused" {
                if value.is_some() {
                    return Err("--paused has no value".into());
                }
                if std::mem::replace(&mut paused, true) {
                    return Err("--paused is given twice".into());
                }
                continue;
            }
            let mut names = ONCE.iter().chain(&DiskArgument::NAMES).chain(&NICS);
            let Some(&name) = names.find(|n| n.as_bytes() == name) else {
                return Err(match is_restore {
                    true => saved_files::unknown_argument(argument),
                    false => format!("unknown argument {argument:?}"),
                });
            };
            match (is_restore, name) {
                (true, "--cpus" | "--memory-mib" | "--uuid" | "--system-serial-number") => {
                    let mut text = format!("restore has no {name}, because the VM keeps its own");
                    if name == "--memory-mib" {
                        text.push_str("; --max-memory-mib sets a limit for it");
                    }
                    return Err(text);
                }
                (true, "--firmware" | "--firmware-info") => {
                    return Err(format!(
                        "restore has no {name}, because the saved VM has its firmware; give neither \
                         --firmware nor --kernel for such a VM"
                    ));
                }
                (
                    false,
                    "--max-memory-mib"
                    | "--time"
                    | "--max-stopped-seconds"
                    | "--generation-id"
                    | SavedSource::NAME,
                ) => return Err(format!("{name} is only for the command restore")),
                _ => {}
            }
            let value = match value {
                Some(value) => OsString::from_vec(value.to_vec()),
                None => match arguments.next() {
                    Some(value) if !value.as_bytes().starts_with(b"--") => value.clone(),
                    Some(value) => {
                        return Err(format!(
                            "{name} needs a value, but {value:?} follows; write {name}=VALUE if \
                             the value begins with \"--\""
                        ));
                    }
                    None => return Err(format!("{name} needs a value")),
                },
            };
            let Some(i) = ONCE.iter().position(|n| *n == name) else {
                if name == "--nic" {
                    let text = value.to_str().ok_or_else(|| {
                        format!("{name} {value:?}: this cannot be the name of a tap")
                    })?;
                    nics.push(NicArgument::parse(text)?);
                } else if name == "--nic-with" {
                    let text = value.to_str().ok_or_else(|| {
                        format!("{name} {value:?}: the options have only ASCII characters")
                    })?;
                    nics.push(NicArgument::parse_with_options(text)?);
                } else {
                    disks.push(DiskArgument::parse(name, value)?);
                }
                continue;
            };
            if values[i].replace(value).is_some() {
                return Err(format!("{name} is given twice"));
            }
        }
        let [
            kernel,
            initramfs,
            command_line,
            firmware,
            firmware_info,
            cpus,
            memory,
            allocation,
            uuid,
            serial_number,
            api,
            api_fd,
            api_user,
            isolation,
            ownership,
            claim,
            max_memory,
            time,
            max_stopped,
            generation_id,
            saved_descriptors,
            failure_timeout,
            shutdown_timeout,
            write_errors,
            variables,
        ] = values;
        let required = |value: Option<OsString>, name| value.ok_or(format!("{name} is missing"));
        let boot = match command {
            Command::Restore => Boot::of_saved_vm(kernel, initramfs, command_line)?,
            Command::Run => Boot::new(
                kernel,
                initramfs,
                command_line,
                firmware,
                firmware_info,
                !disks.is_empty(),
            )?,
        };
        let most = boot.most_devices();
        if disks.len() + nics.len() > most {
            return Err(format!("more than {most} disks and network interfaces"));
        }
        let io_threads: usize = disks.iter().map(|disk| disk.io_threads).sum();
        if io_threads > MOST_IO_THREADS {
            return Err(format!(
                "the disks have {io_threads} threads for I/O together, but {MOST_IO_THREADS} is the \
                 limit; use smaller numbers for io-threads"
            ));
        }
        let source = match command {
            Command::Restore => VmSource::Saved(SavedArguments::new(saved::Values {
                directory,
                descriptors: saved_descriptors,
                max_memory,
                time,
                max_stopped,
                generation_id,
            })?),
            Command::Run => {
                let cpus = number(&required(cpus, "--cpus")?, "--cpus")?;
                let memory = number(&required(memory, "--memory-mib")?, "--memory-mib")?;
                VmSource::New(NewVm {
                    cpus: cpus
                        .try_into()
                        .map_err(|_| format!("--cpus {cpus} is too large"))?,
                    memory: memory
                        .checked_mul(1 << 20)
                        .ok_or(format!("--memory-mib {memory} is too large"))?,
                    identity: SystemIdentity {
                        uuid: uuid.map(parse_uuid).transpose()?,
                        serial_number: serial_number.map(parse_serial_number).transpose()?,
                    },
                })
            }
        };
        let keeps_generation_id =
            matches!(&source, VmSource::Saved(saved) if saved.keeps_generation_id);
        let variables = variables.map(|value| variables::Arguments::parse(&value));
        let variables = variables.transpose()?;
        if variables.is_some() {
            variables::check_other_arguments(&boot, ownership.is_some())?;
        }
        let ownership = ownership::Arguments::new(
            ownership,
            claim,
            is_restore,
            keeps_generation_id,
            variables.is_some(),
        )?;
        let allocation = match allocation {
            None => RamAllocation::default(),
            Some(value) if value == "on-demand" => RamAllocation::OnDemand,
            Some(value) if value == "prepared" => RamAllocation::Prepared,
            Some(value) if value == "hugetlb-2m" => RamAllocation::Reserved(HugePageSize::TwoMib),
            Some(value) if value == "hugetlb-1g" => RamAllocation::Reserved(HugePageSize::OneGib),
            Some(value) => {
                return Err(format!(
                    "--memory-allocation is on-demand, prepared, hugetlb-2m or hugetlb-1g, not \
                     {value:?}"
                ));
            }
        };
        if let (VmSource::New(NewVm { memory, .. }), Some(page)) =
            (&source, allocation.reserved_page())
        {
            check_pages(*memory, page)?;
        }
        let isolation = match isolation {
            None => true,
            Some(value) if value == "on" => true,
            Some(value) if value == "off" => false,
            Some(value) => return Err(format!("--isolation is on or off, not {value:?}")),
        };
        let api = socket::Arguments::new(api, api_fd, api_user)?;
        if paused && api.is_none() {
            return Err(
                "--paused needs --api or --api-fd, because only that can let the VM continue"
                    .into(),
            );
        }
        let failure_timeout = failure_timeout.map(|value| number(&value, "--failure-timeout"));
        let failure_timeout = Duration::from_secs(failure_timeout.transpose()?.unwrap_or(0));
        if failure_timeout > MAX_FAILURE_TIMEOUT {
            return Err(format!(
                "--failure-timeout can be at most {} (7 days)",
                MAX_FAILURE_TIMEOUT.as_secs()
            ));
        }
        if !failure_timeout.is_zero() && api.is_none() {
            return Err(
                "--failure-timeout needs --api or --api-fd, because only that can reset a VM that has \
                 failed"
                    .into(),
            );
        }
        let shutdown_timeout = match shutdown_timeout {
            None => SHUTDOWN_TIMEOUT,
            Some(value) => Duration::from_secs(number(&value, "--shutdown-timeout")?),
        };
        if shutdown_timeout.is_zero() {
            return Err(
                "--shutdown-timeout must be at least 1; to end a VM without waiting for its guest, use \
                 the command terminate or a second signal"
                    .into(),
            );
        }
        if shutdown_timeout > MAX_SHUTDOWN_TIMEOUT {
            return Err(format!(
                "--shutdown-timeout can be at most {} (1 day)",
                MAX_SHUTDOWN_TIMEOUT.as_secs()
            ));
        }
        let write_errors = match write_errors {
            None => WriteErrors::Report,
            Some(value) if value == "report" => WriteErrors::Report,
            Some(value) if value == "pause" => WriteErrors::Pause,
            Some(value) => {
                return Err(format!("--write-errors is report or pause, not {value:?}"));
            }
        };
        if write_errors == WriteErrors::Pause && api.is_none() {
            return Err(
                "--write-errors pause needs --api or --api-fd, because only that can let the VM \
                 continue"
                    .into(),
            );
        }
        let arguments = Self {
            source,
            boot,
            allocation,
            disks,
            nics,
            api,
            paused,
            isolation,
            ownership,
            variables,
            failure_timeout,
            shutdown_timeout,
            write_errors,
        };
        arguments.check_descriptors()?;
        Ok(arguments)
    }

    /// The numbers of the inherited descriptors that are used themselves.
    fn descriptors(&self) -> impl Iterator<Item = RawFd> {
        let socket = self.api.as_ref().and_then(socket::Arguments::descriptor);
        let disks = self.disks.iter().filter_map(DiskArgument::descriptor);
        let nics = self.nics.iter().filter_map(NicArgument::descriptor);
        let variables = self.variables.as_ref();
        let variables = variables.into_iter().flat_map(|v| v.descriptors());
        let sockets = socket.into_iter().chain(variables);
        let saved = self.saved().into_iter();
        let saved = saved.flat_map(|saved| saved.files.descriptors());
        sockets.chain(disks).chain(nics).chain(saved)
    }

    /// Whether a reset can get another process for the UEFI variables after a failure.
    fn renews_variables(&self) -> bool {
        let renewal = self
            .variables
            .as_ref()
            .and_then(variables::Arguments::renewal);
        renewal.is_some() && !self.failure_timeout.is_zero()
    }

    /// Refuses a descriptor that is used for two things. Two paths can mean the same one. The error is a
    /// message for the user.
    fn check_descriptors(&self) -> Result<(), String> {
        let mut used: Vec<_> = self
            .files()
            .filter_map(preparation::descriptor_of)
            .collect();
        for number in self.descriptors() {
            if used.contains(&number) {
                return Err(format!(
                    "the descriptor {number} is given twice, but every disk, network interface, \
                     socket and file needs its own"
                ));
            }
            used.push(number);
        }
        Ok(())
    }

    /// The saved data that the VM comes from, if it is not new.
    fn saved(&self) -> Option<&SavedArguments> {
        match &self.source {
            VmSource::New(_) => None,
            VmSource::Saved(saved) => Some(saved),
        }
    }

    /// The files that are opened with their paths.
    fn files(&self) -> impl Iterator<Item = &Path> {
        let disks = self.disks.iter().filter_map(DiskArgument::path);
        let (first, second) = match &self.boot {
            Boot::Kernel {
                kernel, initramfs, ..
            } => (Some(kernel), initramfs.as_deref()),
            Boot::Firmware { image, info } => (Some(image), info.given()),
            Boot::SavedFirmware => (None, None),
        };
        let saved = self.saved().and_then(|saved| saved.files.path());
        let ownership = self.ownership.as_ref();
        let ownership = ownership.map(|ownership| ownership.directory.as_path());
        let first = first.map(PathBuf::as_path);
        let first = first.into_iter().chain(second);
        first.chain(disks).chain(saved).chain(ownership)
    }

    /// Finds these files. The error is a message for the user.
    fn find_files(&self) -> Result<Files, String> {
        let find = |name, path: &PathBuf| {
            ArgumentFile::find(path).map_err(|e| cannot_read(name, path, &e))
        };
        // First, so that nobody looks for another mistake while this is the wrong directory.
        let saved = self.saved().map(|saved| saved.files.find());
        let saved = saved.transpose()?.flatten();
        let disks = self.disks.iter().map(DiskArgument::find);
        Ok(Files {
            saved,
            boot: match &self.boot {
                Boot::Kernel {
                    kernel,
                    initramfs,
                    command_line,
                } => BootFiles::Kernel {
                    command_line: command_line.as_bytes().to_vec(),
                    kernel: find("--kernel", kernel)?,
                    initramfs: initramfs
                        .as_ref()
                        .map(|path| find("--initramfs", path))
                        .transpose()?,
                },
                Boot::Firmware { image, info } => {
                    let image = find("--firmware", image)?;
                    let info = info.find(&image)?;
                    BootFiles::Firmware { image, info }
                }
                Boot::SavedFirmware => BootFiles::SavedFirmware,
            },
            disks: disks.collect::<Result<_, _>>()?,
            inherited: Vec::new(),
            ownership: None,
        })
    }
}

impl BootFiles {
    /// Reads the files. The firmware tries the disks in these slots, in this order.
    fn read(
        &self,
        inherited: &[OwnedFd],
        memory: Memory,
        disk_slots: Vec<u8>,
    ) -> Result<BootSource, String> {
        Ok(match self {
            Self::Kernel {
                kernel,
                initramfs,
                command_line,
            } => BootSource::Kernel(Kernel {
                image: read_into_ram("--kernel", kernel, inherited, memory)?,
                initramfs: match initramfs {
                    Some(file) => read_into_ram("--initramfs", file, inherited, memory)?,
                    None => Vec::new(),
                },
                command_line: command_line.clone(),
            }),
            Self::Firmware { image, .. } => BootSource::Firmware(Firmware {
                image: read_firmware(image, inherited)?.into(),
                boot_order: disk_slots.into_iter().map(PciSlot::from).collect(),
                // The connection only exists after the process is restricted. The information is only
                // looked at then.
                variables: None,
                info: Arc::default(),
            }),
            Self::SavedFirmware => BootSource::SavedFirmware { variables: None },
        })
    }
}

fn parse_uuid(value: OsString) -> Result<Uuid, String> {
    value.to_str().and_then(Uuid::parse).ok_or_else(|| {
        format!(
            "--uuid {value:?}: write it like 01234567-89ab-cdef-0123-456789abcdef; all digits 0 \
             and all digits f are not possible"
        )
    })
}

fn parse_serial_number(value: OsString) -> Result<SerialNumber, String> {
    value.to_str().and_then(SerialNumber::new).ok_or_else(|| {
        format!(
            "--system-serial-number {value:?}: it must have 1 to {} printable ASCII characters, \
             and no space at the beginning or the end",
            SerialNumber::MAX_LEN
        )
    })
}

/// The most RAM that a file for the start can fill.
#[derive(Debug, Clone, Copy)]
struct Memory {
    bytes: u64,
    /// What to do if this is not enough for a file.
    advice: &'static str,
}

/// The files of the arguments, before they are opened.
struct Files {
    /// The directory with the saved VM, unless its files are open already.
    saved: Option<ArgumentFile>,
    boot: BootFiles,
    /// In the order of the arguments. Nothing for one that is open already.
    disks: Vec<Option<ArgumentFile>>,
    /// Descriptors that the arguments need.
    inherited: Vec<OwnedFd>,
    /// The record of the VM, which was opened earlier.
    ownership: Option<ownership::Opened>,
}

/// [`Boot`] with the files of its paths.
enum BootFiles {
    Kernel {
        kernel: ArgumentFile,
        initramfs: Option<ArgumentFile>,
        command_line: Vec<u8>,
    },
    Firmware {
        image: ArgumentFile,
        info: InfoFile,
    },
    SavedFirmware,
}

fn cannot_read(name: &str, path: &Path, error: &io::Error) -> String {
    // The name can contain anything, so it is printed with quotes and without control
    // characters.
    format!("cannot read {name} {path:?}: {error}")
}

fn number(value: &OsString, name: &str) -> Result<u64, String> {
    // `parse` alone would accept a plus sign.
    let digits = value
        .to_str()
        .filter(|v| v.bytes().all(|b| b.is_ascii_digit()));
    digits.and_then(|v| v.parse().ok()).ok_or(format!(
        "{name} needs a whole number without a unit, not {value:?}"
    ))
}

/// Waits until a read returns data, the end or an error.
fn wait_for_data(file: &File) -> io::Result<()> {
    let mut poll = libc::pollfd {
        fd: file.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: the pointer is valid for one element.
    match unsafe { libc::poll(&raw mut poll, 1, -1) } {
        0.. => Ok(()),
        _ => match io::Error::last_os_error() {
            e if e.kind() == ErrorKind::Interrupted => Ok(()),
            e => Err(e),
        },
    }
}

/// Reads a file that has to fit into the RAM.
fn read_into_ram(
    name: &str,
    file: &ArgumentFile,
    inherited: &[OwnedFd],
    memory: Memory,
) -> Result<Vec<u8>, String> {
    let limit = memory.bytes.min(LOW_RAM);
    let advice = if memory.bytes < LOW_RAM {
        memory.advice
    } else {
        "check the file"
    };
    read(name, file, inherited, limit, |path| {
        format!(
            "{name} {path:?} does not fit into the {} MiB of RAM that are possible for it; \
             {advice}",
            limit >> 20
        )
    })
}

/// Reads the image of the firmware. Whether it has the right size is not known after this, only
/// that it is not too large.
fn read_firmware(file: &ArgumentFile, inherited: &[OwnedFd]) -> Result<Vec<u8>, String> {
    let limit = Firmware::IMAGE_SIZE;
    read("--firmware", file, inherited, limit, |path| {
        format!(
            "--firmware {path:?} is larger than {} MiB, so it is no image that TiVisor can use; \
             {FIRMWARE_ADVICE}",
            limit >> 20
        )
    })
}

/// Reads a file of at most `limit` bytes. `too_large` is the message for a larger one.
fn read(
    name: &str,
    file: &ArgumentFile,
    inherited: &[OwnedFd],
    limit: u64,
    too_large: impl Fn(&Path) -> String,
) -> Result<Vec<u8>, String> {
    let path = file.path();
    let failed = |e: io::Error| cannot_read(name, path, &e);
    let mut file = file.open_input(inherited).map_err(failed)?;
    if file.file().metadata().map_err(failed)?.len() > limit {
        return Err(too_large(path));
    }
    // The size says nothing about a pipe or a device, and a file can grow.
    let data = read_up_to(&mut file, limit).map_err(failed)?;
    if data.len() as u64 > limit {
        return Err(too_large(path));
    }
    if data.is_empty() {
        return Err(format!("{name} {path:?} is empty"));
    }
    Ok(data)
}

/// Reads all of a file, or `limit` bytes and one more if it is longer.
fn read_up_to(file: &mut Input, limit: u64) -> io::Result<Vec<u8>> {
    let mut data = Vec::new();
    loop {
        // Nobody may have opened an inherited named pipe for writing yet. A read takes that for the
        // end, but this waits.
        wait_for_data(file.file())?;
        let rest = limit + 1 - data.len() as u64;
        match file.take(rest).read_to_end(&mut data) {
            // Whoever has created an inherited pipe can have chosen that it does not wait.
            Err(e) if e.kind() == ErrorKind::WouldBlock => {}
            result => return result.map(|_| data),
        }
    }
}

/// Checks that RAM consists of whole pages, and tells what is possible otherwise.
fn check_pages(memory: u64, page: HugePageSize) -> Result<(), String> {
    if memory.is_multiple_of(page.bytes()) && memory > 0 {
        return Ok(());
    }
    let near = match multiples_around(memory, page) {
        (below @ 1.., Some(above)) => format!("{} or {}", below >> 20, above >> 20),
        (0, Some(above)) => (above >> 20).to_string(),
        (below, None) => (below >> 20).to_string(),
    };
    let name = match page {
        HugePageSize::TwoMib => "hugetlb-2m",
        HugePageSize::OneGib => "hugetlb-1g",
    };
    Err(format!(
        "with --memory-allocation {name}, --memory-mib has to be a multiple of {}, not {}; use {near}",
        page.bytes() >> 20,
        memory >> 20
    ))
}

/// Where the image of the firmware comes from.
const FIRMWARE_ADVICE: &str = "use the image that scripts/build-firmware.sh makes";

/// If the host cannot provide its reserved pages.
const HUGE_PAGES_ADVICE: &str = "use --memory-allocation with another value";

/// What the user can change, if the error does not say it.
fn advice(error: &MachineError, allocation: RamAllocation) -> Option<&'static str> {
    use BootError::{
        CommandLineHasZero, CommandLineTooLong, InitramfsTooLarge, InvalidKernel, KernelDoesNotFit,
        UnsupportedKernel,
    };
    Some(match error {
        MachineError::Layout(LayoutError::RamSize(_) | LayoutError::UefiRamSize(_))
        | MachineError::Boot(KernelDoesNotFit { .. } | InitramfsTooLarge { .. }) => {
            "increase --memory-mib"
        }
        MachineError::Vm(VmError::FirmwareSize { .. }) => FIRMWARE_ADVICE,
        MachineError::Vm(VmError::Topology(_)) => "change --cpus",
        MachineError::Vm(VmError::AllocateRam(e)) if e.raw_os_error() == Some(libc::EFBIG) => {
            "the limit for the size of files (ulimit -f) has to be at least as large as the RAM"
        }
        MachineError::Vm(VmError::AllocateRam(_)) => match allocation {
            RamAllocation::OnDemand | RamAllocation::Reserved(_) => "decrease --memory-mib",
            RamAllocation::Prepared => {
                "decrease --memory-mib, or use --memory-allocation on-demand, which only needs \
                 the memory that the guest uses"
            }
        },
        MachineError::Vm(VmError::HugePages(
            HugePageError::NotReserved { .. }
            | HugePageError::TooFewPages { .. }
            | HugePageError::TooLittleMemory { .. },
        )) => {
            "the administrator of the host can reserve more pages. Otherwise, decrease --memory-mib, \
             or use --memory-allocation with another value"
        }
        MachineError::Vm(VmError::HugePages(_)) => HUGE_PAGES_ADVICE,
        MachineError::Vm(VmError::AvailableMemoryUnknown(_)) => {
            "use --memory-allocation on-demand, which does not need to know that"
        }
        MachineError::Boot(InvalidKernel(_) | UnsupportedKernel(_)) => {
            "--kernel needs a bzImage for x86-64 with boot protocol 2.12 or newer, like the \
             vmlinuz files of distributions"
        }
        MachineError::Boot(CommandLineTooLong { .. } | CommandLineHasZero) => "change --cmdline",
        _ => return None,
    })
}

fn describe(error: &MachineError, arguments: &Arguments) -> String {
    match arguments.saved() {
        Some(_) => {
            let (disks, nics) = (&arguments.disks, &arguments.nics);
            let (_, slots) = arguments.boot.assign_slots(disks.len(), nics.len());
            let nics = slots.into_iter().zip(nics);
            let received = nics.filter(|(_, nic)| nic.descriptor().is_some());
            let received: Vec<_> = received.map(|(slot, _)| slot).collect();
            saved::describe(error, arguments.allocation, &arguments.boot, &received)
        }
        None => describe_new(error, arguments.allocation),
    }
}

/// As [`describe`], for a new VM.
fn describe_new(error: &MachineError, allocation: RamAllocation) -> String {
    match advice(error, allocation) {
        Some(advice) => format!("{error}\nhint: {advice}"),
        None => error.to_string(),
    }
}

/// The message without what the user of the command line can change. A name in it cannot contain the
/// end of a line, because names are printed with quotes.
fn without_advice(message: &str) -> &str {
    let (error, _) = message.split_once("\nhint: ").unwrap_or((message, ""));
    error
}

/// How a VM continues after a disk has paused it.
const RETRY_DISKS: &str = "Correct the reason on the host, for example free some space, and then use tivisor \
                           resume --retry-disks";

/// Tells the user about events of the VM.
fn report_events(messages: Output, failure_timeout: Duration) -> impl FnMut(u64, Event) + Send {
    let mut last_reset: Option<Instant> = None;
    move |_, event| {
        let text = match event {
            // Whoever has asked for these knows it already.
            Event::Started { .. } | Event::Paused | Event::Resumed => return,
            // The message about the disk came before, with the reason.
            Event::PausedForDisk => {
                format!("warning: the VM is paused, and its guest notices nothing. {RETRY_DISKS}")
            }
            Event::PauseReasonsChanged(reasons) if reasons.disk_error => {
                format!("warning: a disk keeps the VM paused too. {RETRY_DISKS}")
            }
            Event::PauseReasonsChanged(_) => return,
            // The message at the end has another beginning, and can come much later.
            Event::Failed { error } => {
                format!(
                    "warning: the VM has failed, and waits up to {} seconds for tivisor reset or \
                     tivisor terminate: {error}",
                    failure_timeout.as_secs()
                )
            }
            Event::Restored(restored) => saved::describe_restored(&restored),
            // The one of a restored VM is in the message above. No argument takes the others yet, so
            // the user has no use for them.
            Event::NewGenerationId(_) => return,
            Event::Reset(reason) => {
                if last_reset.is_some_and(|last| last.elapsed() < RESET_INTERVAL) {
                    return;
                }
                last_reset = Some(Instant::now());
                match reason {
                    ResetReason::Guest => "the guest restarts the VM".into(),
                    ResetReason::TripleFault => "the VM restarts after a triple fault".into(),
                    ResetReason::Operator => "the VM restarts".into(),
                }
            }
            Event::ResetWaitsForMemory => {
                "the restart waits until the host has the memory of the last VM back".into()
            }
            Event::IoNotFinished { slot } => {
                format!(
                    "warning: the host has still not finished an operation for the device in PCI \
                     slot {slot}"
                )
            }
            Event::DeviceFailed { slot, error } => {
                format!(
                    "warning: the device in PCI slot {slot} has stopped until the next reset: \
                     {error}"
                )
            }
            Event::DiskError { slot, error } => {
                format!("warning: the disk in PCI slot {slot} has an error: {error}")
            }
            Event::DiskWaits { slot, error, .. } => {
                format!("warning: the disk in PCI slot {slot} has stopped: {error}")
            }
            // This one ends the VM.
            Event::BarNotRemoved { .. } => {
                format!("error: {}", warning_text(&event).unwrap_or_default())
            }
            Event::VariablesFailed { error } => {
                // What follows is in the next message: the VM ends, or waits for a reset.
                format!("error: the UEFI variables have failed: {error}")
            }
            // Every other event needs a text. If somebody forgets that, the user still learns it.
            event => {
                let text = warning_text(&event).unwrap_or_else(|| format!("{event:?}"));
                format!("warning: {text}")
            }
        };
        messages.message(&text);
    }
}

/// What to tell the user if the host has something that TiVisor does not know. What it hides
/// on purpose is no news.
fn describe_unknown(hidden: &HiddenFeatures) -> Option<String> {
    let unknown: Vec<_> = hidden.unknown().map(ToString::to_string).collect();
    (!unknown.is_empty()).then(|| {
        format!(
            "warning: the guest does not see some CPU features, because this version of \
             TiVisor does not know them: {}. The VM works, but the guest cannot use them. \
             `tivisor check` tells more",
            unknown.join(", ")
        )
    })
}

/// How long the process waits for the receiver of the output after the VM has ended.
const OUTPUT_TIMEOUT: Duration = Duration::from_secs(10);
/// The same for its own messages.
const MESSAGE_TIMEOUT: Duration = Duration::from_secs(2);
/// If somebody has asked for the end, a receiver that takes nothing for this time is not waited for
/// any longer.
const OUTPUT_PATIENCE: Duration = Duration::from_secs(1);

/// One of the times for the end. Some tests need more, because the host can be busy.
fn limit(timeout: Duration) -> Duration {
    #[cfg(test)]
    if defects::is_patient() {
        return crate::test_process::TIMEOUT;
    }
    timeout
}

/// What the guest writes to its serial port. No receiver can delay it or the other one.
struct GuestOutput {
    stdout: Output,
    /// Those that use the API.
    console: Option<Console>,
}

impl Write for GuestOutput {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let length = self.stdout.write(data)?;
        if let Some(console) = &self.console {
            console.add_output(&data[..length]);
        }
        Ok(length)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stdout.flush()
    }
}

/// Whether vCPUs can be stopped. The error is a message for the user.
fn check_signal() -> Result<(), String> {
    #[cfg(test)]
    defects::before_signal_check();
    stop::check_signal().map_err(|e| match e {
        // It says which limit can be the reason.
        SignalCheckError::Thread(e) => {
            format!("cannot check whether signals reach the vCPUs: {e}")
        }
        SignalCheckError::Signal(e) => format!(
            "cannot send signals to the vCPUs, so the VM could not be paused and might not end in time: \
             {e}; in a container, check its security settings"
        ),
    })
}

fn describe_unchecked_pages(page: HugePageSize, error: &io::Error) -> String {
    format!(
        "warning: cannot find out how many reserved pages of {page} the host has ({error}). If it has \
         too few and the kernel may add more, it can kill this process or others, for example \
         another VM, to find the memory"
    )
}

/// What [`create`] returns.
struct Created {
    machine: Machine,
    /// Only for a VM with a record.
    ready: Option<ownership::Ready>,
    /// Only for a VM that keeps its UEFI variables.
    variables: Option<variables::Service>,
}

/// Creates the VM, and decides with its record whether it may start. The error is a message for the
/// user.
fn create(
    arguments: &Arguments,
    files: Result<Files, String>,
    serial: Output,
    messages: Output,
    backtraces: &Backtraces,
    interruption: &Arc<Mutex<Interruption>>,
    isolation: &Isolation,
) -> Result<Created, String> {
    let mut host = Host::open().map_err(|e| e.to_string())?;
    let page = arguments.allocation.reserved_page();
    let unknown_pages =
        page.and_then(|page| Some((page, host.open_huge_page_counters(page).err()?)));
    let describe = |e: MachineError| describe(&e, arguments);
    // What this version does not know, for a new VM. A restored one has the features that it had.
    let mut unknown = None;
    let mut ram_limit = None;
    // Before the files are read, because their limit depends on it.
    let memory = match &arguments.source {
        VmSource::New(NewVm { memory, .. }) => {
            unknown = describe_unknown(&host.hidden_features().map_err(|e| e.to_string())?);
            match &arguments.boot {
                Boot::Kernel { .. } => {
                    let bits = host.guest_address_bits().map_err(|e| e.to_string())?;
                    AddressMap::direct_boot(*memory, bits).map_err(MachineError::from)
                }
                Boot::Firmware { .. } => Firmware::address_map(&host, *memory),
                Boot::SavedFirmware => unreachable!("a new VM has no saved firmware"),
            }
            .map_err(describe)?;
            Memory {
                bytes: *memory,
                advice: "check the file or increase --memory-mib",
            }
        }
        VmSource::Saved(saved) => {
            let limit = saved.ram_limit(&host, arguments.allocation)?;
            ram_limit = Some(limit);
            Memory {
                bytes: limit.bytes,
                // This is only reported if the RAM of the VM is not larger than the limit.
                advice: saved::KERNEL_ADVICE,
            }
        }
    };
    let mut files = files?;
    let ownership = files.ownership.take();
    let saved_files = arguments.saved().map(|saved| {
        let directory = files.saved.as_ref();
        saved.files.open(directory, &files.inherited)
    });
    let saved_files = saved_files.transpose()?;
    let (disk_slots, nic_slots) = arguments
        .boot
        .assign_slots(files.disks.len(), arguments.nics.len());
    let mut boot = files
        .boot
        .read(&files.inherited, memory, disk_slots.clone());
    if arguments.saved().is_none() {
        boot = Ok(boot?);
    }
    // The content is only looked at later, as that of the image.
    let image_info = match &files.boot {
        BootFiles::Firmware { info, .. } => Some(info.read(&files.inherited)?),
        BootFiles::Kernel { .. } | BootFiles::SavedFirmware => None,
    };
    let disks = arguments.disks.iter().zip(&files.disks);
    let inherited = &files.inherited;
    let disks =
        disks.map(|(disk, file)| disk.open(file.as_ref(), inherited, arguments.write_errors));
    let disks = disks.collect::<Result<Vec<_>, _>>()?;
    disk_file::check_different(&arguments.disks, &disks)?;
    let limit = OffloadLimit::new();
    let nics = arguments.nics.iter();
    let nics = nics.map(|nic| nic.open(inherited, limit.clone(), arguments.saved().is_some()));
    let nics = nics.collect::<Result<Vec<_>, _>>()?;
    if let Err(e) = nic::check_different(&arguments.nics, &nics)? {
        messages.message(&format!(
            "warning: cannot find out whether two network interfaces have the same tap ({e}); if they \
             do, each frame reaches only one of them"
        ));
    }
    if let Some((page, error)) = unknown_pages {
        messages.message(&describe_unchecked_pages(page, &error));
    }
    // Whether nobody wants the VM any more.
    let is_over = || lock(interruption).is_over();
    let connection = arguments.variables.as_ref();
    let connection = connection.map(|variables| variables.connect(inherited, is_over, &messages));
    let connection = connection.transpose()?;
    let renewal = arguments.variables.as_ref();
    let renewal = renewal.map(|variables| variables.connect_renewal(inherited));
    let (mut restarts, keep) = renewal.transpose()?.flatten().unzip();
    lock(interruption).keep = keep;
    if !arguments.renews_variables() {
        // Nobody could ask for it.
        restarts = None;
    }
    // The disks, the taps and the connection have descriptors of their own.
    drop(files);
    backtraces.wait_until_ready().map_err(|e| e.to_string())?;
    // From here on, no thread can open a file, also not for the VMs after a reset (D-41, D-42).
    // Everything that comes from the guest, or could, is only used after this.
    isolation.restrict(&mut host).map_err(|e| e.to_string())?;
    lock(interruption).isolation = isolation.status();
    // With the restrictions, because they can change the answer. Before anything is changed that a saved
    // VM needs: its disks, its taps and the record.
    check_signal()?;
    #[cfg(test)]
    defects::before_vm();
    // Without one, whoever has started this command learns at once that the VM has failed.
    let failure_timeout = arguments.failure_timeout;
    // Decides whether the VM may start, before anything takes long.
    let check = |restored, service: Option<&variables::Service>, saved| {
        let Some(ownership) = ownership else {
            return Ok(None);
        };
        let reading = ownership.read()?;
        let found = match (service, reading.recorded()) {
            (None, _) => None,
            (Some(service), Some(recorded)) => {
                let found = service.open(recorded, saved, is_over);
                Some(found.map_err(|e| reading.refused_by_store(&e, service.source()))?)
            }
            // Without a record, the VM is refused whatever the other process has.
            (Some(service), None) => Some(variables::nothing_found(service)),
        };
        let ready = reading.prepare(restored, found)?;
        let mut interruption = lock(interruption);
        // Together, or a signal could end the process with a warning that is not true any more.
        if !interruption.is_over() {
            interruption.if_not_run = ready.warn(&messages);
        }
        Ok::<_, String>(Some(ready))
    };
    // Every error after the check has to go through this.
    let not_begun = |ready: &Option<ownership::Ready>, error| match ready {
        Some(ready) => ready.not_begun(error),
        None => error,
    };
    let mut service = None;
    let (mut config, ready, saved) = match &arguments.source {
        VmSource::New(vm) => {
            let mut boot = boot?;
            if let (BootSource::Firmware(firmware), Some(info)) = (&mut boot, &image_info) {
                if let Some((connection, from)) = connection.zip(arguments.variables.as_ref()) {
                    info.check_with_variables(&firmware.image)?;
                    let messages = messages.clone();
                    let started = variables::Service::start(connection, restarts, from, messages)?;
                    started.greet(is_over)?;
                    firmware.variables = Some(started.variables());
                    firmware.info = info.data().into();
                    service = Some(started);
                } else if let Some(warning) = info.check_without_variables(&firmware.image)? {
                    messages.message(&format!("warning: {warning}"));
                }
            }
            let topology = Topology::one_package(vm.cpus);
            let mut config = Config::new(topology, vm.memory, boot, failure_timeout);
            config.identity = vm.identity.clone();
            let ready = check(None, service.as_ref(), None)?;
            config.generation_id = ready.as_ref().map(ownership::Ready::generation_id);
            (config, ready, None)
        }
        VmSource::Saved(saved) => {
            let (Some(files), Some(limit)) = (&saved_files, ram_limit) else {
                unreachable!("a saved VM has files and a limit");
            };
            let state = saved::read_state(
                files,
                limit,
                &arguments.boot,
                connection.is_some(),
                &disk_slots,
                &nic_slots,
            )?;
            // Before the record can refuse them. So the user can compare the ID with another message.
            let (source, id) = (&saved.files, state.id);
            // The version helps if anything after this refuses the VM.
            let saved_by = &state.contents.saved_by;
            messages.message(&format!(
                "the saved VM {source} has the ID {id}, and was saved by {saved_by}"
            ));
            let restored = RestoredFrom {
                id: state.id,
                keeps_generation_id: saved.keeps_generation_id,
            };
            lock(interruption).given = Some(state.id);
            if let Some((connection, from)) = connection.zip(arguments.variables.as_ref()) {
                let messages = messages.clone();
                let started = variables::Service::start(connection, restarts, from, messages)?;
                started.greet(is_over)?;
                service = Some(started);
            }
            let saved_variables = state.contents.variables.as_ref();
            let generation = saved_variables.map(|saved| saved.generation.clone());
            let ready = check(Some(restored), service.as_ref(), generation)?;
            // Only now, because a file that does not fit can mean that the limit is too small for the
            // VM. The state tells that better, but nothing may look at it before the restrictions.
            let mut boot = boot.map_err(|e| not_begun(&ready, e))?;
            if let (Some(service), Some(saved)) = (&service, saved_variables) {
                // Before the RAM, which can take long.
                let loaded = service.load(saved.to_load(), is_over);
                loaded.map_err(|e| not_begun(&ready, e))?;
                boot = BootSource::SavedFirmware {
                    variables: Some(service.variables()),
                };
            }
            // Before the restore, because its errors only have the slots.
            for disk in saved::describe_disks(&disk_slots, &arguments.disks) {
                messages.message(&disk);
            }
            let configuration = &state.contents.configuration;
            let (topology, ram) = (configuration.topology, configuration.ram());
            lock(interruption).ram = ram;
            let config = Config::new(topology, ram, boot, failure_timeout);
            (config, ready, Some((saved, state, &files.ram)))
        }
    };
    config.ram_allocation = arguments.allocation;
    let console = lock(interruption).console.clone();
    if let Some(console) = &console {
        config.serial_input = console.input().clone();
    }
    config.serial = Box::new(GuestOutput {
        stdout: serial,
        console,
    });
    config.add_devices = Box::new(move |vm, root, _editor| {
        #[cfg(test)]
        defects::add_device(_editor)?;
        // Every VM has this device (S-W5).
        let rng = VirtioPci::rng(vm)?;
        #[cfg(test)]
        let rng = defects::watch(rng);
        root.add(RNG_SLOT, rng)?;
        for (&slot, disk) in disk_slots.iter().zip(&disks) {
            root.add(slot, VirtioPci::disk(vm, disk)?)?;
        }
        for (&slot, nic) in nic_slots.iter().zip(&nics) {
            root.add(slot, VirtioPci::nic(vm, nic)?)?;
        }
        Ok(())
    });
    let events = lock(interruption).events.clone();
    let names = lock(interruption).names.clone();
    let mut report = report_events(messages.clone(), failure_timeout);
    let waiting = arguments.paused && arguments.saved().is_none();
    let mut waiting = waiting.then(|| (Arc::clone(interruption), messages.clone()));
    config.on_event = Box::new(move |boot, event| {
        #[cfg(test)]
        defects::on_event(&event);
        events.add(boot, &event, &names.all());
        // Not earlier: the commands of the operator are refused until then. A restored VM has
        // `Machine::when_waiting` for this.
        if let Event::Started { .. } = event
            && let Some((interruption, messages)) = waiting.take()
        {
            lock(&interruption).tell_that_it_waits(&messages);
        }
        report(boot, event);
    });
    let machine = match saved {
        None => Machine::new(host, config).inspect(|machine| {
            if arguments.paused {
                machine.pause_at_start();
            }
        }),
        Some((saved, state, ram)) => {
            let saved = SavedVm {
                state,
                ram,
                generation_id: match &ready {
                    Some(ready) => ready.on_restore(),
                    None => saved.generation_id(),
                },
                waits: arguments.paused,
                time: saved.time,
            };
            Machine::restore(host, config, saved, &is_over)
        }
    }
    .map_err(|e| not_begun(&ready, describe(e)))?;
    if let Some(unknown) = unknown {
        messages.message(&unknown);
    }
    Ok(Created {
        machine,
        ready,
        variables: service,
    })
}

/// Duplicates a standard stream. A write to the result has no buffer in this process.
fn duplicate(stream: impl AsFd) -> io::Result<File> {
    Ok(stream.as_fd().try_clone_to_owned()?.into())
}

/// Whether both are the same terminal, pipe or file.
fn is_same(one: &File, other: &File) -> bool {
    let id = |file: &File| file.metadata().map(|m| (m.dev(), m.ino())).ok();
    id(one).is_some_and(|one| Some(one) == id(other))
}

/// Runs a VM until it ends.
///
/// This must be called before the process opens anything or starts any thread.
pub fn run(arguments: &Arguments) -> ExitCode {
    preparation::limit_arenas();
    let files = arguments.find_files();
    let inherited = match preparation::close_inherited(arguments.files(), arguments.descriptors()) {
        Ok(inherited) => inherited,
        Err(e) => {
            let error = format!("cannot close the files that this process has inherited: {e}");
            crate::print_error(&not_started(arguments.saved().is_some(), &error));
            return ExitCode::from(EXIT_NOT_STARTED);
        }
    };
    ExitCode::from(exit_code(arguments, files, inherited))
}

/// Lets all threads that are created from now on restrict themselves. The main thread does that later,
/// see [`create`].
fn begin_isolation(
    arguments: &Arguments,
    socket: Option<&SocketFile>,
    ownership: Option<&ownership::Opened>,
) -> io::Result<Isolation> {
    if !arguments.isolation {
        return Ok(Isolation::off());
    }
    Isolation::begin(&Uses {
        api: arguments.api.is_some(),
        socket,
        disks: !arguments.disks.is_empty(),
        nics: !arguments.nics.is_empty(),
        // There are no arguments for it yet.
        new_disks: false,
        new_nics: false,
        restore: arguments.saved().is_some(),
        variables: arguments.variables.is_some(),
        renews_variables: arguments.renews_variables(),
        ownership: ownership.map(ownership::Opened::store),
    })
}

/// What the user should know about the protection of the host from the guest. Nothing if all of it
/// is there.
fn isolation_warnings(isolation: &Isolation, arguments: &Arguments) -> Vec<String> {
    let mut warnings = Vec::new();
    // SAFETY: the call has no memory operand and cannot fail.
    if unsafe { libc::geteuid() } == 0 {
        warnings.push(
            "warning: TiVisor runs as root and does not need that; if a guest takes over this \
             process, it can do more damage than with a normal user"
                .into(),
        );
    }
    if !arguments.isolation {
        warnings.push(
            "warning: --isolation off: if a guest takes over this process, it can do everything \
             that this user can do on the host; use this only to find the reason of a problem"
                .into(),
        );
    }
    if let Some(e) = isolation.landlock_error() {
        let mut text = format!(
            "warning: this host does not support Landlock ({e}); the files of the host are only \
             protected by the list of system calls"
        );
        if let Some(path) = arguments.api.as_ref().and_then(socket::Arguments::path) {
            text.push_str(&format!(", and the socket {path:?} stays there at the end"));
        }
        warnings.push(text);
    }
    warnings
}

/// cloud-init looks at the beginning of the UUID to find out whether it runs on Amazon EC2. It can
/// also see the first three fields with their bytes in the other order, as the documentation of EC2
/// says, so it accepts both.
fn uuid_warning(arguments: &Arguments) -> Option<String> {
    // A restored VM keeps the one that it was started with.
    let VmSource::New(vm) = &arguments.source else {
        return None;
    };
    let uuid = vm.identity.uuid?.to_string();
    // The digits of the first byte and of the next one, if the first field is read from its end.
    let is_reversed = uuid[6..8] == *"ec" && uuid[4..5] == *"2";
    let reason = if uuid.starts_with("ec2") {
        "begins with \"ec2\""
    } else if is_reversed {
        "begins with \"ec2\" if its bytes are read in the other order"
    } else {
        return None;
    };
    Some(format!(
        "warning: --uuid {uuid} {reason}, so cloud-init in the guest can take the VM for one of \
         Amazon EC2"
    ))
}

/// Starts the management API.
fn serve(
    listener: UnixListener,
    source: Source,
    user: Option<libc::uid_t>,
    messages: Output,
) -> io::Result<Server> {
    Server::start(listener, source, user, move || {
        messages.message(
            "error: the management API has ended after a panic; the VM continues, and signals \
             can still end it",
        );
    })
}

/// `files` are those of the arguments. If one was not found, this reports it like other errors of
/// the start, so that a signal does not hide it.
fn exit_code(arguments: &Arguments, files: Result<Files, String>, inherited: Vec<OwnedFd>) -> u8 {
    let is_restored = arguments.saved().is_some();
    let signals = EndSignals::block(arguments.api.is_some());
    let failed = |error: &dyn Display| {
        // The message can wait for a reader, and nothing has to be ended by a signal.
        signals.unblock();
        crate::print_error(&not_started(is_restored, &error.to_string()));
        EXIT_NOT_STARTED
    };
    // Before anything that another process with the same VM could notice.
    let ownership = arguments.ownership.as_ref();
    let opened = match ownership.map(ownership::Arguments::open).transpose() {
        Ok(opened) => opened,
        Err(e) => return failed(&e),
    };
    // Before there are threads. A signal waits until the file can be removed again.
    let api = arguments.api.as_ref();
    let (listener, socket) = match api.map(|api| api.open(&inherited)).transpose() {
        Ok(Some((listener, file))) => (Some(listener), file),
        Ok(None) => (None, None),
        Err(e) => return failed(&e),
    };
    let remove_socket = || {
        if let Some(socket) = &socket {
            socket.remove();
        }
    };
    let isolation = match begin_isolation(arguments, socket.as_ref(), opened.as_ref()) {
        Ok(isolation) => isolation,
        Err(e) => {
            remove_socket();
            return failed(&e);
        }
    };
    if arguments.variables.is_some() && !arguments.isolation {
        remove_socket();
        return failed(&variables::NEEDS_ISOLATION);
    }
    if let (Some(ownership), Some(e)) = (ownership, isolation.landlock_error()) {
        remove_socket();
        return failed(&ownership::needs_landlock(&ownership.directory, e));
    }
    let files = files.map(|mut files| {
        files.ownership = opened;
        files.inherited = inherited;
        files
    });
    let start = || {
        let (stdout, stderr) = (duplicate(io::stdout())?, duplicate(io::stderr())?);
        // Otherwise each of them has lines of its own.
        let line = Line::default();
        let serial_line = if is_same(&stdout, &stderr) {
            line.clone()
        } else {
            Line::default()
        };
        let messages = Output::new(stderr, Format::Raw, line, None)?;
        let warnings = isolation_warnings(&isolation, arguments);
        let is_experimental = arguments
            .variables
            .as_ref()
            .map(|_| variables::IS_EXPERIMENTAL);
        let renewal = arguments
            .variables
            .as_ref()
            .and_then(variables::Arguments::renewal);
        let is_unused = renewal.is_some() && !arguments.renews_variables();
        let is_unused = is_unused.then_some(variables::RENEWAL_IS_UNUSED);
        let warnings = warnings.into_iter().chain(uuid_warning(arguments));
        let of_variables = is_experimental.into_iter().chain(is_unused);
        for warning in warnings.chain(of_variables.map(String::from)) {
            messages.message(&warning);
        }
        let backtraces = panics::report_to(messages.clone())?;
        let format = if io::stdout().is_terminal() {
            Format::Escaped
        } else {
            Format::Raw
        };
        let serial = Output::new(stdout, format, serial_line, Some(messages.clone()))?;
        let removable = socket.clone().filter(|_| isolation.can_remove_socket());
        let interruption = handle_signals(signals, messages.clone(), removable)?;
        // It serves until the process ends.
        {
            let mut shared = lock(&interruption);
            shared.isolation = isolation.status();
            shared.is_restored = is_restored;
            shared.names = device_names(arguments);
            if let VmSource::New(vm) = &arguments.source {
                shared.ram = vm.memory;
            }
        }
        let server = match listener {
            Some(listener) => {
                let shared = Arc::clone(&interruption);
                let user = arguments.api.as_ref().and_then(|api| api.user);
                let console = Console::new(SerialInput::new());
                let source = Source::new(
                    arguments,
                    new_instance()?,
                    console.clone(),
                    shared,
                    messages.clone(),
                );
                // Together, so that the first request can already end the process.
                let mut shared = lock(&interruption);
                let server = serve(listener, source, user, messages.clone())?;
                shared.replies = Some(server.replies());
                shared.console = Some(console);
                Some(server)
            }
            None => None,
        };
        io::Result::Ok((messages, backtraces, serial, interruption, server))
    };
    let (messages, backtraces, serial, interruption, _server) = match start() {
        Ok(parts) => parts,
        Err(e) => {
            remove_socket();
            return failed(&e);
        }
    };
    #[cfg(test)]
    defects::after_start(&interruption);
    let panicked = Arc::clone(&lock(&interruption).panicked);
    on_panic::set(move || panicked.store(true, Ordering::SeqCst));
    let run = || {
        run_vm(
            arguments,
            files,
            &messages,
            &backtraces,
            serial,
            &interruption,
            &isolation,
        )
    };
    let has_panicked = catch_unwind(AssertUnwindSafe(run)).is_err();
    if has_panicked {
        // There is already a message.
        let mut interruption = lock(&interruption);
        interruption.ownership.give_up();
        interruption.decide_panicked(&messages);
    }
    backtraces.finish(limit(panics::BACKTRACE_TIMEOUT));
    let socket = socket.filter(|_| isolation.main_can_remove_socket());
    #[cfg(test)]
    defects::before_finish();
    match end::finish(&interruption, socket.as_ref(), &messages, MESSAGE_TIMEOUT) {
        Some(code) => code,
        // The thread for signals already does that, and then ends the process.
        None => loop {
            thread::park();
        },
    }
}

/// Creates the VM and runs it until it ends. It is then decided how the process ends, and the reason
/// and the warnings are among the messages.
fn run_vm(
    arguments: &Arguments,
    files: Result<Files, String>,
    messages: &Output,
    backtraces: &Backtraces,
    serial: Output,
    interruption: &Arc<Mutex<Interruption>>,
    isolation: &Isolation,
) {
    let Created {
        machine,
        ready,
        variables,
    } = match create(
        arguments,
        files,
        serial.clone(),
        messages.clone(),
        backtraces,
        interruption,
        isolation,
    ) {
        Ok(created) => created,
        Err(e) => {
            // Together, so that a signal from now on does not change the result.
            let mut interruption = lock(interruption);
            if !interruption.is_over() {
                messages.message(&not_started(interruption.is_restored, &e));
                interruption.decide(Outcome::not_created(without_advice(&e)));
            }
            return;
        }
    };
    // This has the disks, which must stay locked until the process ends if anything can still use them,
    // also after a panic.
    let mut machine = ManuallyDrop::new(machine);
    let handle = machine.handle();
    let ownership = {
        let mut interruption = lock(interruption);
        if interruption.is_over() {
            // Somebody did not want to wait for the VM.
            return;
        }
        interruption.machine = Some(handle.clone());
        interruption.asks_guest = arguments.disks.iter().any(|disk| !disk.is_read_only());
        interruption.shutdown_timeout = arguments.shutdown_timeout;
        interruption.ownership.clone()
    };
    // As the machine, this keeps its lock until the process ends if anything can be left.
    let waiting = ManuallyDrop::new(Arc::new(Mutex::new(ready)));
    // The generation of this start, if the VM keeps its UEFI variables.
    let generation = Arc::new(Mutex::new(None));
    // Everything else that can fail before the VM runs is done.
    let begin = {
        let (service, handle) = (variables.clone(), handle.clone());
        let interruption = Arc::clone(interruption);
        let waiting = Arc::clone(&*waiting);
        let generation = Arc::clone(&generation);
        let messages = messages.clone();
        move || {
            if let Some(service) = &service {
                let prepared = end::prepare_variables(&interruption, &waiting, service)?;
                if let Some(prepared) = prepared {
                    handle.use_variables(prepared.clone());
                    *lock(&generation) = Some(prepared);
                }
            }
            end::begin_record(&interruption, &waiting, &messages)
        }
    };
    if arguments.saved().is_some() {
        // It can wait for long before it continues, and ends as if it had never been there if it does
        // not. The record and the store with the UEFI variables must be as before then.
        machine.before_continuing(begin);
        // Without `--paused`, nobody calls this.
        let (interruption, messages) = (Arc::clone(interruption), messages.clone());
        machine.when_waiting(move || lock(&interruption).tell_that_it_waits(&messages));
    } else if let Err(e) = begin() {
        let mut interruption = lock(interruption);
        if !interruption.is_over() {
            messages.message(&not_started(interruption.is_restored, &e));
            interruption.decide(Outcome::not_created(without_advice(&e)));
        }
        return;
    }
    if let Some(service) = &variables {
        let (service, messages) = (service.clone(), messages.clone());
        let interruption = Arc::clone(interruption);
        let generation = Arc::clone(&generation);
        machine.renew_variables_with(Box::new(move |_, gives_up| {
            let reopened = end::reopen_variables(&interruption, &service, &messages, gives_up)?;
            *lock(&generation) = Some(reopened.clone());
            Ok(reopened)
        }));
    }
    #[cfg(test)]
    defects::before_start(interruption);
    let result = match machine.run() {
        Err(e) if handle.has_started() => Err(e.to_string()),
        Err(e) => Err(describe(&e, arguments)),
        Ok(end) => Ok(end),
    };
    // It has never come to the record, and keeps the lock as long as the VM is there.
    let has_waited = lock(&waiting).is_some();
    if has_waited {
        lock(interruption).tell_if_not_run(messages);
    }
    #[cfg(test)]
    defects::before_report();
    let jobs = lock(interruption).jobs.clone();
    end::wait_for_save(&jobs);
    // Before anybody can learn that the VM has ended, and start it again.
    let how = || {
        let interruption = lock(interruption);
        match &result {
            Ok(_) => interruption.how_without_error(&handle),
            Err(_) if handle.has_powered_off() => ownership::End::Incomplete,
            Err(_) => interruption.how_with_error(&handle),
        }
    };
    let wait = |end, deadline: Instant| {
        let timeout = deadline.saturating_duration_since(Instant::now());
        let result = machine.wait_until_unused(timeout);
        result.map_err(|e| format!("something of the VM is left: {e}"))?;
        let generation = lock(&generation).clone();
        let (Some(service), Some(generation)) = (&variables, &generation) else {
            return Ok(None);
        };
        let last = service.finish(generation, deadline);
        // The answer to the start can have come after the end of the VM.
        machine.report_variables_note();
        match end {
            // The record gets its old content, so nothing depends on the last generation.
            ownership::End::NotRun | ownership::End::FailedAfterSave(_) => Ok(None),
            _ => last.map(Some),
        }
    };
    let has_begun = ownership.is_in_use();
    ownership.end(wait, how, messages);
    // Whoever learns that the VM has ended can use its disks, unless something of it is left. With a
    // record, the process has waited for that. Without one, it does not: the end would take longer.
    // One that has never come to the record has not waited yet.
    let timeout = match arguments.ownership.is_some() && !has_begun {
        true => ownership::patience(),
        false => Duration::ZERO,
    };
    if machine.wait_until_unused(timeout).is_ok() {
        drop(ManuallyDrop::into_inner(machine));
        // The lock too, if the VM has never come to the record.
        drop(ManuallyDrop::into_inner(waiting));
    }
    let patience = {
        let mut interruption = lock(interruption);
        // All of this is known before the wait for the output, during which the user can end
        // the process.
        interruption.report_end(&handle, result, messages);
        // The last output of a guest that turns its power off must not get lost if somebody reads it.
        let patience = match interruption.is_hurried(&handle) {
            true => OUTPUT_PATIENCE,
            false => OUTPUT_TIMEOUT,
        };
        #[cfg(test)]
        defects::waits_for_output(patience, messages);
        patience
    };
    #[cfg(test)]
    defects::after_ended();

    let lost = serial.finish_unless_stuck(limit(patience), limit(OUTPUT_TIMEOUT));
    if lost > 0 {
        messages.message(&format!(
            "warning: {lost} bytes of the output of the guest were lost"
        ));
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use tivisor::bars::BarId;
    use tivisor::clock::GuestTime;
    use tivisor::device_state::InvalidState;
    use tivisor::msix::WrongVectorCount;
    use tivisor::pci::{DeviceItem, DeviceNotRestored, PciNotRestored, Property};
    use tivisor::restore::VmNotRestored;
    use tivisor::vm::HiddenFeature;

    use super::*;
    use crate::disk_file::DiskKind;

    #[test]
    fn the_lists_of_the_thread_for_signals_are_known() {
        crate::lists::check("signals", &end::allowed(false), &[]);
        crate::lists::check("signals with a socket", &end::allowed(true), &[]);
    }

    fn parse(arguments: &[&str]) -> Result<Arguments, String> {
        let arguments: Vec<_> = arguments.iter().map(OsString::from).collect();
        Arguments::parse(Command::Run, &arguments)
    }

    /// The library decides when a stop is long. Whoever resumes the VM may be somebody else, so this
    /// command has to tell its own user.
    #[test]
    fn a_guest_that_continues_after_a_long_stop_is_a_warning() {
        let (mut reader, writer) = io::pipe().unwrap();
        let messages = Output::new(writer, Format::Raw, Line::default(), None).unwrap();
        let mut report = report_events(messages.clone(), Duration::ZERO);
        report(0, Event::Paused);
        report(0, Event::Resumed);
        report(
            0,
            Event::LongStop {
                stopped: Duration::from_secs(1300),
            },
        );
        messages.message("end");
        assert_eq!(messages.finish(crate::test_process::TIMEOUT), 0);
        // Everything is in the pipe already. A thread keeps it open, so it has no end.
        let mut text = [0; 1000];
        let len = reader.read(&mut text).unwrap();
        assert_eq!(
            str::from_utf8(&text[..len]).unwrap(),
            "tivisor: warning: the guest was stopped for 1300 s, so programs in it can read wrong \
             times for a moment now\ntivisor: end\n"
        );
    }

    /// It is no warning, because the VM is as usual after it.
    #[test]
    fn a_restart_that_waits_for_memory_says_so() {
        let (mut reader, writer) = io::pipe().unwrap();
        let messages = Output::new(writer, Format::Raw, Line::default(), None).unwrap();
        report_events(messages.clone(), Duration::ZERO)(1, Event::ResetWaitsForMemory);
        assert_eq!(messages.finish(crate::test_process::TIMEOUT), 0);
        let mut text = [0; 1000];
        let len = reader.read(&mut text).unwrap();
        assert_eq!(
            str::from_utf8(&text[..len]).unwrap(),
            "tivisor: the restart waits until the host has the memory of the last VM back\n"
        );
    }

    #[test]
    fn only_unknown_cpu_features_are_news() {
        let feature = |bits, name| HiddenFeature {
            leaf: (1, 0),
            register: "ECX",
            bits,
            name,
        };
        let vmx = feature(1 << 5, Some("VMX"));
        assert_eq!(describe_unknown(&HiddenFeatures(vec![vmx])), None);
        let new = feature(1 << 16, None);
        let text = describe_unknown(&HiddenFeatures(vec![vmx, new])).unwrap();
        assert!(
            text.contains("not know them: CPUID 0x1.0x0 ECX: 0x00010000. The VM works"),
            "{text}"
        );
    }

    /// Less RAM would not help.
    #[test]
    fn on_demand_is_the_advice_if_the_available_memory_is_unknown() {
        let error = io::Error::from_raw_os_error(libc::EACCES);
        let error = MachineError::Vm(VmError::AvailableMemoryUnknown(error));
        let text = describe_new(&error, RamAllocation::Prepared);
        assert!(text.contains("/proc/meminfo"), "{text}");
        assert!(text.contains("Permission denied"), "{text}");
        let hint = "\nhint: use --memory-allocation on-demand";
        assert!(text.contains(hint), "{text}");
    }

    /// The kernel would only say that the argument is invalid.
    #[test]
    fn reserved_pages_need_a_multiple_of_their_size() {
        let parse = |allocation: &str, memory: &str| {
            let memory = format!("--memory-mib={memory}");
            let start = ["--kernel=k", "--cpus=1", &memory, "--memory-allocation"];
            parse(&[&start[..], &[allocation]].concat()).map(|a| a.allocation)
        };
        for (allocation, memory, page) in [
            ("hugetlb-2m", "2", HugePageSize::TwoMib),
            ("hugetlb-2m", "1022", HugePageSize::TwoMib),
            ("hugetlb-1g", "3072", HugePageSize::OneGib),
        ] {
            let expected = RamAllocation::Reserved(page);
            assert_eq!(parse(allocation, memory), Ok(expected));
        }
        for (allocation, memory, text) in [
            ("hugetlb-2m", "65", "a multiple of 2, not 65; use 64 or 66"),
            ("hugetlb-2m", "1", "a multiple of 2, not 1; use 2"),
            (
                "hugetlb-1g",
                "3000",
                "a multiple of 1024, not 3000; use 2048 or 3072",
            ),
            ("hugetlb-1g", "512", "a multiple of 1024, not 512; use 1024"),
        ] {
            let error = parse(allocation, memory).unwrap_err();
            let start = format!("with --memory-allocation {allocation}, --memory-mib has to be ");
            assert_eq!(error, start + text);
        }
        // The usual pages do not need that.
        assert_eq!(parse("prepared", "65"), Ok(RamAllocation::Prepared));
    }

    /// `prepared` and more RAM would not help, and the numbers of the host are not a limit of this
    /// program.
    #[test]
    fn an_error_about_reserved_pages_tells_what_to_change() {
        let page = HugePageSize::TwoMib;
        let error = || io::Error::from_raw_os_error(libc::ENOMEM);
        let not_reserved = || {
            VmError::HugePages(HugePageError::NotReserved {
                page,
                needed: 8,
                waited: Duration::ZERO,
                pool: None,
                error: error(),
            })
        };
        let not_allocated = || {
            VmError::HugePages(HugePageError::NotAllocated {
                page,
                error: error(),
            })
        };
        let allocation = RamAllocation::Reserved(page);
        let other = "\nhint: use --memory-allocation with another value";
        let more = "\nhint: the administrator of the host can reserve more pages. Otherwise, ";
        let text = describe_new(&MachineError::Vm(not_reserved()), allocation);
        assert!(
            text.contains(&format!("{more}decrease --memory-mib, or ")),
            "{text}"
        );
        let text = describe_new(&MachineError::Vm(not_allocated()), allocation);
        assert!(text.contains(other), "{text}");
        let restore = |error| {
            let error = MachineError::NotRestored(error);
            saved::describe(&error, allocation, &Boot::SavedFirmware, &[])
        };
        let text = restore(VmNotRestored::Vm(not_reserved()));
        // A restore cannot change the size.
        assert!(
            text.contains(&format!("{more}use --memory-allocation")),
            "{text}"
        );
        let text = restore(VmNotRestored::Ram(tivisor::saved::RamFileError::Prepare(
            not_allocated(),
        )));
        assert!(text.contains(other), "{text}");
    }

    /// The advice is about the command line, which is not what the management API has.
    #[test]
    fn the_api_gets_the_error_without_the_advice() {
        let error = MachineError::Vm(VmError::AllocateRam(io::ErrorKind::OutOfMemory.into()));
        let text = describe_new(&error, RamAllocation::OnDemand);
        assert!(text.contains("hint: "), "{text}");
        assert_eq!(without_advice(&text), error.to_string());
        assert_eq!(without_advice("a\nb"), "a\nb");
    }

    #[test]
    fn both_forms_of_arguments_work_in_any_order() {
        let expected = Arguments {
            boot: Boot::Kernel {
                kernel: "a=b".into(),
                initramfs: Some("i".into()),
                command_line: "--x console=ttyS0".into(),
            },
            source: VmSource::New(NewVm {
                cpus: 2,
                memory: 512 << 20,
                identity: SystemIdentity {
                    uuid: Uuid::parse("01234567-89ab-cdef-0123-456789abcdef"),
                    serial_number: SerialNumber::new("a=b c"),
                },
            }),
            allocation: RamAllocation::Prepared,
            disks: [
                ("d", DiskKind::Writable, 8),
                ("r", DiskKind::ReadOnly, 8),
                ("f", DiskKind::WithDiscard, 8),
                ("e", DiskKind::Writable, 8),
                ("--g", DiskKind::ReadOnly, 32),
            ]
            .map(|(path, kind, io_threads)| DiskArgument {
                source: path.into(),
                kind,
                io_threads,
            })
            .into(),
            nics: ["t,02:00:00:00:00:01", "a,02:00:00:00:00:02"]
                .map(|value| NicArgument::parse(value).unwrap())
                .into(),
            api: Some(socket::Arguments::at("s")),
            paused: true,
            ownership: ownership::Arguments::new(
                Some("o".into()),
                Some("unknown".into()),
                false,
                false,
                false,
            )
            .unwrap(),
            variables: None,
            isolation: false,
            failure_timeout: Duration::from_secs(3600),
            shutdown_timeout: Duration::from_secs(300),
            write_errors: WriteErrors::Pause,
        };
        let result = parse(&[
            "--nic=t,02:00:00:00:00:01",
            "--memory-mib=512",
            "--disk=d",
            "--read-only-disk",
            "r",
            "--disk-with=discard,file=f",
            "--disk",
            "e",
            "--disk-with",
            "read-only,io-threads=32,file=--g",
            "--memory-allocation=prepared",
            "--cmdline=--x console=ttyS0",
            "--kernel",
            "a=b",
            "--cpus",
            "2",
            "--initramfs",
            "i",
            "--nic",
            "a,02:00:00:00:00:02",
            "--api=s",
            "--isolation=off",
            "--failure-timeout=3600",
            "--shutdown-timeout=300",
            "--write-errors=pause",
            "--paused",
            "--ownership-claim=unknown",
            "--ownership=o",
            "--system-serial-number=a=b c",
            "--uuid",
            "01234567-89AB-CDEF-0123-456789ABCDEF",
        ]);
        assert_eq!(result, Ok(expected));
        let result = parse(&["--kernel", "k", "--cpus", "1", "--memory-mib", "64"]).unwrap();
        let kernel = Boot::Kernel {
            kernel: "k".into(),
            initramfs: None,
            command_line: "".into(),
        };
        assert_eq!(result.boot, kernel);
        assert_eq!(result.allocation, RamAllocation::OnDemand);
        let VmSource::New(vm) = &result.source else {
            panic!("this VM is new");
        };
        assert_eq!(vm.identity, SystemIdentity::default());
        assert_eq!(result.api, None);
        assert!(!result.paused);
        assert_eq!(result.ownership, None);
        assert_eq!(result.failure_timeout, Duration::ZERO);
        assert_eq!(result.shutdown_timeout, Duration::from_secs(30));
        assert_eq!(result.write_errors, WriteErrors::Report);
        assert!(result.isolation);
        let result = parse(&[
            "--firmware=f",
            "--cpus=1",
            "--memory-mib=256",
            "--read-only-disk=d",
        ]);
        let result = result.unwrap();
        let boot = |info| Boot::Firmware {
            image: "f".into(),
            info,
        };
        // If it is there. So it is none of the files that have to be.
        assert_eq!(result.boot, boot(InfoSource::NextToImage("f.info".into())));
        let files: Vec<_> = result.files().collect();
        assert_eq!(files, [Path::new("f"), Path::new("d")]);
        let result = parse(&[
            "--firmware=f",
            "--firmware-info=i",
            "--cpus=1",
            "--memory-mib=256",
            "--disk=d",
        ]);
        let result = result.unwrap();
        assert_eq!(result.boot, boot(InfoSource::Given("i".into())));
        let files: Vec<_> = result.files().collect();
        assert_eq!(files, [Path::new("f"), Path::new("i"), Path::new("d")]);
    }

    #[test]
    fn a_saved_vm_needs_only_its_directory_and_at_most_its_kernel() {
        let parse = |arguments: &[&str]| {
            let arguments: Vec<_> = arguments.iter().map(OsString::from).collect();
            Arguments::parse(Command::Restore, &arguments)
        };
        let saved = |result: Arguments| match result.source {
            VmSource::Saved(saved) => saved,
            VmSource::New(_) => panic!("this VM is not new"),
        };
        let result = parse(&["d", "--kernel=k"]).unwrap();
        let files: Vec<_> = result.files().collect();
        assert_eq!(files, [Path::new("k"), Path::new("d")]);
        let expected = SavedArguments {
            files: SavedSource::Directory("d".into()),
            max_ram: None,
            time: GuestTime::Saved,
            keeps_generation_id: false,
        };
        assert_eq!(saved(result), expected);
        let record = ["--ownership=o", "--ownership-claim=continues"];
        let result = parse(&[&["d"], &record[..]].concat()).unwrap();
        // So it cannot be a file that only this process has.
        assert!(result.files().any(|file| file == Path::new("o")));
        // The saved data have the firmware.
        let result = parse(&["d"]).unwrap();
        let files: Vec<_> = result.files().collect();
        assert_eq!(files, [Path::new("d")]);
        assert_eq!(result.boot, Boot::SavedFirmware);
        assert_eq!(saved(result), expected);
        let all = [
            "--kernel=k",
            "--initramfs=i",
            "--cmdline=c",
            "--disk=e",
            "--read-only-disk=r",
            "--nic=t,02:00:00:00:00:01",
            "--memory-allocation=prepared",
            "--api=s",
            "--isolation=off",
            "--max-memory-mib=64",
            "d",
            "--time=real",
            "--max-stopped-seconds=700",
            "--generation-id=keep",
        ];
        let result = parse(&all).unwrap();
        assert_eq!(result.allocation, RamAllocation::Prepared);
        assert_eq!((result.disks.len(), result.nics.len()), (2, 1));
        assert!(!result.isolation && result.api.is_some());
        let expected = SavedArguments {
            files: SavedSource::Directory("d".into()),
            max_ram: Some(64 << 20),
            time: GuestTime::Real {
                max: Duration::from_secs(700),
            },
            keeps_generation_id: true,
        };
        assert_eq!(saved(result), expected);
        let result = parse(&["--kernel=k", "d", "--time=real"]).unwrap();
        assert_eq!(saved(result).time, GuestTime::REAL);

        for (arguments, message) in [
            (&[][..], "the directory with the saved VM is missing"),
            (
                &["--kernel=k"],
                "the directory with the saved VM is missing",
            ),
            (&["d", "--initramfs=i"], "--initramfs needs --kernel; for a"),
            (&["d", "--cmdline=c"], "--cmdline needs --kernel; for a"),
            (
                &["", "--kernel=k"],
                "the directory with the saved VM is missing",
            ),
            (&["d", "--kernel=k", "e"], "\"e\" is a second directory"),
            (
                &["d", "--saved-with=ram-fd=3,state-fd=4"],
                "--saved-with and the directory \"d\" are both a saved VM",
            ),
            (
                &["--saved-with=ram-fd=3,state-fd=3"],
                "the descriptor 3 is given twice",
            ),
            (
                &["--saved-with=ram-fd=3,state-fd=4", "--disk-with=fd=4"],
                "the descriptor 4 is given twice",
            ),
            (
                &["--saved-with=ram-fd=3,state-fd=4", "--kernel=/dev/fd/3"],
                "the descriptor 3 is given twice",
            ),
            (&["d", "--cpus=1"], "restore has no --cpus"),
            (&["d", "--memory-mib=1"], "restore has no --memory-mib"),
            (&["d", "--uuid=1"], "restore has no --uuid"),
            (
                &["d", "--system-serial-number=1"],
                "restore has no --system-serial-number",
            ),
            (&["d", "--firmware=f"], "restore has no --firmware"),
            (
                &["d", "--kernel=k", "--time=now"],
                "--time is saved or real, not \"now\"",
            ),
            (
                &["d", "--kernel=k", "--generation-id=1"],
                "--generation-id is new or keep",
            ),
            (
                &["d", "--ownership=o", "--ownership-claim=unknown"],
                "restore has no --ownership-claim unknown",
            ),
            (
                &[
                    "d",
                    "--ownership=o",
                    "--ownership-claim=rolled-back",
                    "--generation-id=keep",
                ],
                "--generation-id keep is only possible with --ownership-claim continues",
            ),
            (
                &["d", "--kernel=k", "--max-stopped-seconds=1"],
                "--max-stopped-seconds needs --time real",
            ),
            (
                &["d", "--kernel=k", "--time=saved", "--max-stopped-seconds=1"],
                "--max-stopped-seconds needs --time real",
            ),
            (
                &["d", "--kernel=k", "--max-memory-mib=17592186044416"],
                "--max-memory-mib 17592186044416 is too large",
            ),
        ] {
            let error = parse(arguments).unwrap_err();
            assert!(error.starts_with(message), "{arguments:?}: {error}");
        }
        for argument in [
            "--max-memory-mib=1",
            "--time=real",
            "--generation-id=new",
            "--saved-with=ram-fd=3,state-fd=4",
        ] {
            let error = super::Arguments::parse(Command::Run, &[argument.into()]).unwrap_err();
            assert!(
                error.ends_with("is only for the command restore"),
                "{error}"
            );
        }
    }

    #[test]
    fn the_api_can_have_an_inherited_socket_and_another_user() {
        let common = ["--kernel=k", "--cpus=1", "--memory-mib=64"];
        let api = |more: &[&str]| {
            let result = parse(&[&common[..], more].concat()).unwrap();
            result.api.unwrap()
        };
        let inherited = api(&["--api-fd", "3", "--api-user", "0"]);
        assert_eq!(inherited.socket, socket::Socket::Inherited(3));
        assert_eq!(inherited.user, Some(0));
        assert!(inherited.is_reused());
        let path = api(&["--api-user=4294967294", "--api=s"]);
        assert_eq!(path.socket, socket::Socket::Path("s".into()));
        assert_eq!(path.user, Some(u32::MAX - 1));
        assert!(!path.is_reused());
        // Both can fail, and can be paused.
        let result = parse(&[&common[..], &["--api-fd=3", "--paused", "--cpus=1"][..2]].concat());
        assert!(result.unwrap().paused);
        let arguments = ["d", "--paused", "--api-fd=3", "--failure-timeout=1"];
        let result = super::Arguments::parse(Command::Restore, &arguments.map(OsString::from));
        let result = result.unwrap();
        assert!(result.paused && result.failure_timeout == Duration::from_secs(1));
        assert_eq!(result.shutdown_timeout, Duration::from_secs(30));
        // Without the API, and with the smallest and the largest value.
        for (value, seconds) in [("1", 1), ("86400", 86_400)] {
            for (command, more) in [
                (Command::Restore, &["d"][..]),
                (Command::Run, &["--kernel=k", "--cpus=1", "--memory-mib=64"]),
            ] {
                let arguments = [more, &["--shutdown-timeout", value]].concat();
                let arguments: Vec<_> = arguments.into_iter().map(OsString::from).collect();
                let result = super::Arguments::parse(command, &arguments).unwrap();
                assert_eq!(result.shutdown_timeout, Duration::from_secs(seconds));
            }
        }
    }

    #[test]
    fn a_descriptor_is_only_for_one_thing() {
        const NIC: &str = "--nic-with=mac=52:54:00:12:34:56,mtu=1500,fd";
        let parse_with = |more: &[&str]| {
            let mut arguments = vec!["--cpus=1", "--memory-mib=64"];
            if !more.iter().any(|argument| argument.starts_with("--kernel")) {
                arguments.push("--kernel=k");
            }
            arguments.extend(more);
            parse(&arguments)
        };
        let nic = |number: i32| format!("{NIC}={number}");
        for arguments in [
            &["--disk-with=fd=5", "--disk-with=read-only,fd=5"][..],
            &["--disk-with=fd=5", &nic(5)],
            &[&nic(5), &nic(5)],
            &["--api-fd=5", "--disk-with=fd=5"],
            &["--api-fd=5", &nic(5)],
            &["--kernel=/dev/fd/5", "--disk-with=fd=5"],
            &["--kernel=/dev/fd/5", "--api-fd=5"],
            &["--initramfs=/proc/self/fd/5", "--disk-with=fd=05"],
            &["--disk=/dev/fd/5", &nic(5)],
        ] {
            let error = parse_with(arguments).unwrap_err();
            let expected = "the descriptor 5 is given twice";
            assert!(error.starts_with(expected), "{arguments:?}: {error}");
        }
        let arguments = parse_with(&[
            "--kernel=/dev/fd/5",
            "--initramfs=/dev/fd/5",
            "--disk=/dev/fd/5",
            "--disk-with=fd=6",
            &nic(7),
            "--api-fd=8",
            "--nic=fd=6,52:54:00:12:34:56",
        ]);
        let mut numbers: Vec<_> = arguments.unwrap().descriptors().collect();
        numbers.sort_unstable();
        assert_eq!(numbers, [6, 7, 8]);
    }

    #[test]
    fn only_uuids_like_those_of_ec2_cause_a_warning() {
        let warning = |uuid: &str| {
            let common = ["--kernel=k", "--cpus=1", "--memory-mib=64"];
            uuid_warning(&parse(&[&common[..], &[uuid]].concat()).unwrap())
        };
        let text = warning("--uuid=EC2e1916-9099-7caf-fd21-012345abcdef").unwrap();
        assert!(text.starts_with("warning: --uuid ec2e1916-"), "{text}");
        assert!(text.contains("begins with \"ec2\", so"), "{text}");
        // The example of the documentation of EC2, and the shortest reason.
        for uuid in [
            "45E12AEC-DCD1-B213-94ED-012345ABCDEF",
            "000020ec-0000-0000-0000-000000000000",
        ] {
            let text = warning(&format!("--uuid={uuid}")).unwrap();
            assert!(text.contains("in the other order, so"), "{text}");
        }
        for uuid in [
            // Neither the digits nor the bytes, but the digits from the end.
            "000002ce-0000-0000-0000-000000000000",
            "000012ec-0000-0000-0000-000000000000",
            "0ec20000-ec20-20ec-ec20-ec2000000000",
            "e1450000-0000-0000-0000-0000000020ec",
        ] {
            assert_eq!(warning(&format!("--uuid={uuid}")), None, "{uuid}");
        }
        assert_eq!(warning("--isolation=on"), None);
    }

    /// The guest names its devices after their slots, so these must stay (S-E1). Firmware has a
    /// device of its own in the last one.
    #[test]
    fn slots_depend_only_on_the_kind_of_start() {
        let kernel = Boot::new(Some("k".into()), None, None, None, None, false).unwrap();
        let firmware = Boot::new(None, None, None, Some("f".into()), None, true).unwrap();
        // The restored VM has its devices in the same slots.
        let saved_kernel = Boot::of_saved_vm(Some("k".into()), None, None).unwrap();
        let saved_firmware = Boot::of_saved_vm(None, None, None).unwrap();
        for (boot, last) in [
            (kernel, 31),
            (firmware, 30),
            (saved_kernel, 31),
            (saved_firmware, 30),
        ] {
            assert_eq!(boot.slots(), 2..=last);
            let expected = (vec![2, 3, 4], vec![last, last - 1]);
            assert_eq!(boot.assign_slots(3, 2), expected);
        }
    }

    /// Another port takes the next smaller slot, and nothing else moves.
    #[test]
    fn ports_for_hotplug_have_the_largest_free_slots() {
        let kernel = Boot::of_saved_vm(Some("k".into()), None, None).unwrap();
        let firmware = Boot::of_saved_vm(None, None, None).unwrap();
        for boot in [kernel, firmware] {
            let last = *boot.slots().end();
            assert_eq!(boot.hotplug_slots(1, 2, 2), Some(vec![last - 2, last - 3]));
            let all = boot.slots().len();
            for (disks, nics) in [(0, 0), (1, 0), (0, 1), (3, 2), (all, 0), (all - 1, 1)] {
                let (of_disks, of_nics) = boot.assign_slots(disks, nics);
                let free = all - disks - nics;
                let most = boot.hotplug_slots(disks, nics, free).unwrap();
                assert!(most.is_sorted_by(|a, b| a > b), "{most:?}");
                for ports in 0..=free {
                    let slots = boot.hotplug_slots(disks, nics, ports).unwrap();
                    assert_eq!(slots, most[..ports]);
                }
                assert_eq!(boot.hotplug_slots(disks, nics, free + 1), None);
                let mut slots = [of_disks, of_nics, most].concat();
                slots.sort_unstable();
                assert!(slots.into_iter().eq(boot.slots()));
            }
            assert_eq!(boot.hotplug_slots(all, 1, 0), None);
        }
    }

    /// If the host cannot continue a device that every VM has, neither the arguments nor another version
    /// help.
    #[test]
    fn a_failure_of_the_host_gets_no_wrong_advice() {
        let advice_with = |error, boot: &Boot| {
            let error = MachineError::NotRestored(VmNotRestored::Pci(error));
            let text = saved::describe(&error, RamAllocation::OnDemand, boot, &[]);
            text.split_once("\nhint: ").map(|(_, hint)| hint.to_owned())
        };
        let advice = |error| advice_with(error, &Boot::SavedFirmware);
        let host = |slot| PciNotRestored::Device {
            slot,
            error: DeviceNotRestored::Host("text".into()),
        };
        // Also for a disk or a network interface, whose arguments can be right.
        assert_eq!(advice(host(FIRST_DISK_SLOT.into())), None);
        assert_eq!(advice(PciNotRestored::ResetControl(0xff)), None);
        for slot in [RNG_SLOT, FIRMWARE_SLOT] {
            assert_eq!(advice(host(slot.into())), None);
            let bar = BarId {
                slot: slot.into(),
                bar: 0,
            };
            let error = "text".into();
            assert_eq!(advice(PciNotRestored::BarRefused { bar, error }), None);
            let other = PciNotRestored::MissingDevice { slot: slot.into() };
            assert!(advice(other).unwrap().starts_with("use the version"));
        }
        let other = PciNotRestored::MissingDevice { slot: 2.into() };
        assert!(advice(other).unwrap().starts_with("give the same"));
        // Without firmware, the last slot is for a network interface.
        let kernel = || Boot::of_saved_vm(Some("k".into()), None, None).unwrap();
        for (boot, start) in [
            (kernel(), "give the same"),
            (Boot::SavedFirmware, "use the version"),
        ] {
            let slot = FIRMWARE_SLOT.into();
            let hint = advice_with(PciNotRestored::MissingDevice { slot }, &boot);
            assert!(hint.unwrap().starts_with(start), "{boot:?}");
        }
        for slot in [0, RNG_SLOT] {
            let slot = slot.into();
            let hint = advice_with(PciNotRestored::MissingDevice { slot }, &kernel());
            assert!(hint.unwrap().starts_with("use the version"), "{slot}");
        }
        // After a failed flush, the right disks can be refused too.
        for (flush_had_failed, start) in [
            (false, "the disks can be in another order"),
            (true, "first check the order of the disks"),
        ] {
            let hint = advice(PciNotRestored::Device {
                slot: FIRST_DISK_SLOT.into(),
                error: DeviceNotRestored::OtherContent {
                    compared: 2,
                    different: 1,
                    flush_had_failed,
                },
            });
            assert!(hint.unwrap().starts_with(start));
        }
        // Only what the arguments can change is about them.
        for slot in [RNG_SLOT, FIRST_DISK_SLOT] {
            let device = |error| {
                advice(PciNotRestored::Device {
                    slot: slot.into(),
                    error,
                })
            };
            let (saved, known) = (3, 1);
            let state = InvalidState {
                device: "disk",
                item: "text",
            };
            assert_eq!(device(DeviceNotRestored::Invalid(state)), None);
            let bar = BarId {
                slot: slot.into(),
                bar: 0,
            };
            assert_eq!(advice(PciNotRestored::Placement(bar)), None);
            let vectors = WrongVectorCount {
                saved: 2,
                device: 3,
            };
            let other = PciNotRestored::OtherDevice {
                slot: slot.into(),
                item: DeviceItem::Device,
                saved: 1,
                device: 2,
            };
            for hint in [
                device(DeviceNotRestored::OtherKind),
                device(DeviceNotRestored::Vectors(vectors)),
                device(DeviceNotRestored::UnknownFeatures { saved, known }),
                advice(PciNotRestored::NotSaveable { slot: slot.into() }),
                advice(other),
            ] {
                assert!(hint.unwrap().starts_with("use the version"));
            }
        }
        for (property, start) in [
            (Property::Size, "give the same"),
            (Property::Access, "give the same"),
            (Property::MacAddress, "give the same"),
            (Property::Mtu, "first check that this is the right tap"),
            (Property::LogicalBlock, "use the version"),
            (Property::PhysicalBlock, "use the version"),
            (Property::OptimalIo, "use the version"),
            (Property::Discard, "if the order of the disks is right"),
            (Property::Identifier, "use the version"),
        ] {
            let differs = PciNotRestored::Device {
                slot: FIRST_DISK_SLOT.into(),
                error: DeviceNotRestored::Differs {
                    device: "disk",
                    property,
                    saved: "1".into(),
                    new: "2".into(),
                },
            };
            let hint = advice(differs).unwrap();
            assert!(hint.starts_with(start), "{property}: {hint}");
        }
    }

    /// The MTU of a tap that was open already is only in the arguments.
    #[test]
    fn the_advice_about_the_mtu_depends_on_who_has_opened_the_tap() {
        const MAC: &str = "02:00:00:00:00:01";
        let received = format!("--nic-with=mac={MAC},mtu=1400,fd=5");
        let arguments = [
            "d",
            "--disk=d",
            &format!("--nic=t,{MAC}"),
            &received,
            &format!("--nic=u,{MAC}"),
        ];
        let arguments = arguments.map(OsString::from);
        let arguments = Arguments::parse(Command::Restore, &arguments).unwrap();
        let (_, slots) = arguments.boot.assign_slots(1, 3);
        for (slot, is_received) in slots.into_iter().zip([false, true, false]) {
            let error = PciNotRestored::Device {
                slot: slot.into(),
                error: DeviceNotRestored::Differs {
                    device: "network interface",
                    property: Property::Mtu,
                    saved: "1500".into(),
                    new: "1400".into(),
                },
            };
            let error = MachineError::NotRestored(VmNotRestored::Pci(error));
            let text = describe(&error, &arguments);
            assert_eq!(
                text.contains("set mtu= in --nic-with"),
                is_received,
                "{text}"
            );
            assert_eq!(text.contains("ip link set TAP mtu"), !is_received, "{text}");
        }
    }

    /// Without --kernel, a VM with a kernel is only recognized later, and can have 30 devices. None of
    /// them may be ignored until then.
    #[test]
    fn a_saved_vm_can_have_as_many_devices_as_one_with_a_kernel() {
        let nic = "--nic=t,02:00:00:00:00:01";
        let parse = |arguments: &[&str]| {
            let arguments: Vec<_> = arguments.iter().map(OsString::from).collect();
            Arguments::parse(Command::Restore, &arguments)
        };
        for (disks, nics) in [(30, 0), (0, 30), (11, 19)] {
            let mut arguments = [vec!["d"], vec!["--disk=d"; disks], vec![nic; nics]].concat();
            let result = parse(&arguments);
            let boot = result.unwrap().boot;
            assert_eq!(boot, Boot::SavedFirmware);
            let (of_disks, of_nics) = boot.assign_slots(disks, nics);
            assert_eq!((of_disks.len(), of_nics.len()), (disks, nics));
            let mut slots = [of_disks, of_nics].concat();
            slots.sort_unstable();
            assert_eq!(slots, (2..=31).collect::<Vec<_>>());
            arguments.push(nic);
            let result = parse(&arguments);
            let error = result.unwrap_err();
            assert_eq!(error, "more than 30 disks and network interfaces");
        }
    }

    /// More than that would need larger limits outside, for example `TasksMax=` for systemd.
    #[test]
    fn all_disks_together_have_a_limit_for_their_threads() {
        for command in [Command::Run, Command::Restore] {
            let parse = |disks: &[&str]| {
                let common: &[_] = match command {
                    Command::Run => &["--kernel=k", "--cpus=1", "--memory-mib=64"],
                    Command::Restore => &["d", "--kernel=k"],
                };
                let arguments = common.iter().chain(disks);
                let arguments: Vec<_> = arguments.map(OsString::from).collect();
                Arguments::parse(command, &arguments)
            };
            let most = "--disk-with=io-threads=64,file=d";
            assert!(parse(&[most; 4]).is_ok());
            // Every VM without the option is possible, and then there is something left for one disk.
            assert!(parse(&["--disk=d"; 30]).is_ok());
            let with_last = |last| [&["--disk=d"; 29][..], &[last]].concat();
            assert!(parse(&with_last("--disk-with=io-threads=24,file=d")).is_ok());
            for (disks, total) in [
                (with_last("--disk-with=io-threads=25,file=d"), 257),
                (vec![most, most, "--read-only-disk=r", most, most], 264),
            ] {
                let error = parse(&disks).unwrap_err();
                let expected = format!(
                    "the disks have {total} threads for I/O together, but 256 is the limit; "
                );
                assert!(error.starts_with(&expected), "{error}");
            }
        }
    }

    /// The firmware would find disks without a list too, so its output does not show a missing one.
    #[test]
    fn the_firmware_gets_the_slots_of_all_disks() {
        let name = format!("tivisor-slots-{}", std::process::id());
        let file = std::env::temp_dir().join(name);
        std::fs::write(&file, b"any content").unwrap();
        let files = BootFiles::Firmware {
            image: ArgumentFile::find(file.as_ref()).unwrap(),
            info: InfoFile::Missing,
        };
        let memory = Memory {
            bytes: 256 << 20,
            advice: "increase --memory-mib",
        };
        let source = files.read(&[], memory, vec![2, 3, 4]);
        std::fs::remove_file(&file).unwrap();
        let Ok(BootSource::Firmware(firmware)) = source else {
            panic!("not a firmware");
        };
        assert_eq!(firmware.boot_order, [2, 3, 4].map(PciSlot::from));
        assert_eq!(*firmware.image, *b"any content");
    }

    #[test]
    fn only_complete_ways_to_start_are_possible() {
        let common = ["--cpus=1", "--memory-mib=256"];
        for (arguments, message) in [
            (&["--disk=d"][..], "--kernel or --firmware is missing"),
            (&["--initramfs=i"], "--kernel or --firmware is missing"),
            (
                &["--kernel=k", "--firmware=f", "--disk=d"],
                "--kernel and --firmware cannot be used together",
            ),
            (
                &["--kernel=k", "--firmware-info=i"],
                "--firmware-info needs --firmware",
            ),
            (
                &["--firmware=f", "--disk=d", "--cmdline=c"],
                "--cmdline needs --kernel",
            ),
            (
                &["--firmware=f", "--disk=d", "--initramfs=i"],
                "--initramfs needs --kernel",
            ),
            (&["--firmware=f"], "--firmware needs a disk"),
            (
                &["--firmware=f", "--nic=t,02:00:00:00:00:01"],
                "--firmware needs a disk",
            ),
        ] {
            let error = parse(&[&common, arguments].concat()).unwrap_err();
            assert!(error.starts_with(message), "{arguments:?}: {error}");
        }
    }

    #[test]
    fn wrong_arguments_are_errors() {
        let complete = ["--kernel=k", "--cpus=1", "--memory-mib=64"];
        for (extra, message) in [
            (&["--cpu=1"][..], "unknown argument \"--cpu=1\""),
            (&["disk"], "unknown argument \"disk\""),
            (&["--cpus=1"], "--cpus is given twice"),
            (
                &["--disk-with=file="],
                "--disk-with \"file=\": file= needs the path of a file",
            ),
            (&["--nic=tap0"], "--nic \"tap0\": write the name of the tap"),
            (&["--cmdline"], "--cmdline needs a value"),
            (&["--api="], "--api needs the path of a file"),
            (&["--api=a", "--api=a"], "--api is given twice"),
            (
                &["--memory-allocation=all"],
                "--memory-allocation is on-demand, prepared, hugetlb-2m or hugetlb-1g, not \"all\"",
            ),
            (&["--cmdline", "--cpus"], "--cmdline needs a value, but"),
            (
                &["--uuid=00000000-0000-0000-0000-000000000000"],
                "--uuid \"00000000-0000-0000-0000-000000000000\": write it like",
            ),
            (&["--uuid=1"], "--uuid \"1\": write it like"),
            (
                &["--system-serial-number="],
                "--system-serial-number \"\": it must have 1 to 255 printable",
            ),
            (&["--ownership=o"], "--ownership needs --ownership-claim: "),
            (
                &["--ownership-claim=continues"],
                "--ownership-claim needs --ownership",
            ),
            (
                &["--ownership=", "--ownership-claim=continues"],
                "--ownership needs the path of a directory",
            ),
            (
                &["--ownership=o", "--ownership-claim=new"],
                "--ownership-claim is continues, rolled-back or unknown, not \"new\"",
            ),
            (
                &["--ownership=o", "--ownership=o"],
                "--ownership is given twice",
            ),
            (
                &["--failure-timeout=1"],
                "--failure-timeout needs --api or --api-fd, because",
            ),
            (
                &["--api=s", "--failure-timeout=604801"],
                "--failure-timeout can be at most 604800 (7 days)",
            ),
            (
                &["--api=s", "--failure-timeout=18446744073709551615"],
                "--failure-timeout can be at most 604800 (7 days)",
            ),
            (
                &["--api=s", "--failure-timeout=1s"],
                "--failure-timeout needs a whole number",
            ),
            (
                &["--shutdown-timeout=0"],
                "--shutdown-timeout must be at least 1; to end a VM without",
            ),
            (
                &["--shutdown-timeout=86401"],
                "--shutdown-timeout can be at most 86400 (1 day)",
            ),
            (
                &["--shutdown-timeout=18446744073709551615"],
                "--shutdown-timeout can be at most 86400 (1 day)",
            ),
            (
                &["--shutdown-timeout=5min"],
                "--shutdown-timeout needs a whole number",
            ),
            (
                &["--shutdown-timeout=60", "--shutdown-timeout=60"],
                "--shutdown-timeout is given twice",
            ),
            (&["--paused"], "--paused needs --api or --api-fd, because"),
            (
                &["--write-errors=pause"],
                "--write-errors pause needs --api or --api-fd, because",
            ),
            (
                &["--api=s", "--write-errors=wait"],
                "--write-errors is report or pause, not \"wait\"",
            ),
            (&["--api=s", "--paused=on"], "--paused has no value"),
            (
                &["--api=s", "--paused", "--paused"],
                "--paused is given twice",
            ),
            (
                &["--api=s", "--api-fd=3"],
                "--api and --api-fd cannot be used together",
            ),
            (&["--api-user=1000"], "--api-user needs --api or --api-fd"),
            (&["--api-fd=2"], "--api-fd 2: this must be the number"),
            (&["--api-fd=2147483648"], "--api-fd 2147483648: this must"),
            (&["--api-fd=-1"], "--api-fd needs a whole number"),
            (
                &["--api=s", "--api-user=root"],
                "--api-user needs a whole number",
            ),
            (
                &["--api=s", "--api-user=4294967295"],
                "--api-user 4294967295 is no user ID",
            ),
            (
                &["--api=s", "--api-user=4294967296"],
                "--api-user 4294967296 is no user ID",
            ),
            (
                &["--api=s", "--api-user=65534"],
                "--api-user 65534: this is also",
            ),
            (&["--isolation=no"], "--isolation is on or off, not \"no\""),
        ] {
            let error = parse(&[&complete, extra].concat()).unwrap_err();
            assert!(error.starts_with(message), "{error}");
        }
        for (length, is_possible) in [(107, true), (108, false)] {
            let api = format!("--api={}", "s".repeat(length));
            let result = parse(&[&complete[..], &[&api]].concat());
            assert_eq!(result.is_ok(), is_possible, "{length}");
        }
        let nic = "--nic=t,02:00:00:00:00:01";
        for (boot, disks, nics, most) in [
            ("--kernel=k", 31, 0, 30),
            ("--kernel=k", 0, 31, 30),
            ("--kernel=k", 30, 1, 30),
            ("--kernel=k", 11, 20, 30),
            ("--firmware=f", 30, 0, 29),
            ("--firmware=f", 1, 29, 29),
        ] {
            let mut arguments = [&complete[1..], &vec!["--disk=d"; disks]].concat();
            arguments.extend(vec![nic; nics]);
            // The number does not depend on the order.
            arguments.insert(arguments.len() - 1, boot);
            let error = parse(&arguments).unwrap_err();
            let expected = format!("more than {most} disks and network interfaces");
            assert_eq!(error, expected);
            arguments.pop();
            let result = parse(&arguments).unwrap();
            assert_eq!(result.disks.len() + result.nics.len(), most);
        }
        for missing in 1..3 {
            let mut arguments = complete.to_vec();
            let name = arguments.remove(missing).split('=').next().unwrap();
            assert_eq!(parse(&arguments), Err(format!("{name} is missing")));
        }
        for value in ["", "-1", "+1", "1.5", "0x10", "1G", "99999999999999999999"] {
            for i in [1, 2] {
                let name = complete[i].split('=').next().unwrap();
                let argument = format!("{name}={value}");
                let mut arguments = complete;
                arguments[i] = &argument;
                let error = parse(&arguments).unwrap_err();
                assert!(error.contains("whole number"), "{error}");
            }
        }
        for argument in ["--cpus=4294967296", "--memory-mib=17592186044416"] {
            let i = if argument.starts_with("--cpus") { 1 } else { 2 };
            let mut arguments = complete;
            arguments[i] = argument;
            let error = parse(&arguments).unwrap_err();
            assert!(error.ends_with("is too large"), "{error}");
        }
    }
}
