//! `tivisor run`: one VM without a daemon.

use std::ffi::OsString;
use std::fmt::Display;
use std::fs::File;
use std::io::{self, ErrorKind, IsTerminal, Read};
use std::iter;
use std::ops::RangeInclusive;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixListener;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::process::{self, ExitCode};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use tivisor::address_map::{AddressMap, LayoutError};
use tivisor::api::{self, Server, SocketFile, new_instance};
use tivisor::control::{Event, ResetReason};
use tivisor::firmware::Firmware;
use tivisor::host::{Host, HostError};
use tivisor::isolation::{Isolation, IsolationStatus, Uses};
use tivisor::linux::{BootError, Kernel};
use tivisor::machine::{BootSource, Config, End, Machine, MachineError, MachineHandle};
use tivisor::on_panic;
use tivisor::seccomp::{self, Allowed};
use tivisor::smbios::{SerialNumber, SystemIdentity, Uuid};
use tivisor::topology::Topology;
use tivisor::virtio::{DeviceThread, OffloadLimit, VirtioPci};
use tivisor::vm::{HiddenFeatures, RamAllocation, VmError};

use crate::disk_file::DiskArgument;
use crate::nic::NicArgument;
use crate::output::{Format, Line, Output};
use crate::panics::{self, Backtraces};
use crate::preparation::{self, ArgumentFile};
use crate::signals::{self, EndSignals};

mod status;
use status::{Sequence, Source};

#[cfg(test)]
pub(crate) mod defects;

/// Exit code when the VM could not start.
const EXIT_NOT_STARTED: u8 = 1;
/// Exit code when the VM started and could not continue, and when this program has a defect.
const EXIT_FAILED: u8 = 3;
/// Added to the number of the signal that ended the VM, as shells do.
const EXIT_SIGNAL: i32 = 128;

/// How long the process waits for the receiver of the output after the VM has ended.
const OUTPUT_TIMEOUT: Duration = Duration::from_secs(10);
/// The same for its own messages.
const MESSAGE_TIMEOUT: Duration = Duration::from_secs(2);
/// The same for the messages if the user does not want to wait.
const SIGNAL_TIMEOUT: Duration = Duration::from_secs(1);
/// After a signal, a receiver that takes nothing for this time is not waited for any longer.
const OUTPUT_PATIENCE: Duration = Duration::from_secs(1);
/// How long the guest may take to turn its power off after a signal.
const POWER_OFF_TIMEOUT: Duration = Duration::from_secs(30);
/// How often the power button is tried again, and how late the end of that time can be noticed.
const POWER_OFF_INTERVAL: Duration = Duration::from_millis(100);
/// The same signal within this time is not a second one. `timeout`, for example, sends each
/// signal to its child and then to the whole process group.
const REPEAT_INTERVAL: Duration = Duration::from_secs(1);
/// A guest can restart as often as it likes, so this is reported at most this often.
const RESET_INTERVAL: Duration = Duration::from_secs(60);

/// PCI slot of the device for random numbers.
const RNG_SLOT: u8 = 1;
/// PCI slot of the first disk. The others follow in the order of the command line. The network
/// interfaces have the last slots, from the end ([`Boot::assign_slots`]), so that another disk does not
/// change the slot of an interface.
const FIRST_DISK_SLOT: u8 = 2;

/// The kernel and the initramfs have to be in the RAM below this address.
const LOW_RAM: u64 = 3 << 30;

/// What the command line asks for.
#[derive(Debug, PartialEq, Eq)]
pub struct Arguments {
    boot: Boot,
    cpus: u32,
    /// Bytes.
    memory: u64,
    allocation: RamAllocation,
    identity: SystemIdentity,
    disks: Vec<DiskArgument>,
    nics: Vec<NicArgument>,
    /// The path of the socket for the management API.
    api: Option<PathBuf>,
    /// Whether the process restricts itself before it handles anything of the guest.
    isolation: bool,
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
    /// The image of UEFI firmware, which boots from the disks.
    Firmware(PathBuf),
}

impl Boot {
    /// Combines the values of the arguments. The error is a message for the user.
    fn new(
        kernel: Option<OsString>,
        initramfs: Option<OsString>,
        command_line: Option<OsString>,
        firmware: Option<OsString>,
        has_disks: bool,
    ) -> Result<Self, String> {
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
        for (name, value) in [("--initramfs", initramfs), ("--cmdline", command_line)] {
            if value.is_some() {
                return Err(format!(
                    "{name} needs --kernel; with --firmware, it comes from the boot loader on the \
                     disk"
                ));
            }
        }
        if !has_disks {
            return Err(
                "--firmware needs a disk to boot from; add --disk or --read-only-disk".into(),
            );
        }
        Ok(Self::Firmware(firmware.into()))
    }

    /// PCI slots that disks and network interfaces can have.
    fn slots(&self) -> RangeInclusive<u8> {
        let last = match self {
            Self::Kernel { .. } => 31,
            // The firmware needs its own device in slot 31.
            Self::Firmware(_) => 30,
        };
        FIRST_DISK_SLOT..=last
    }

    /// The slots of so many disks and network interfaces, in the order of the command line.
    fn assign_slots(&self, disks: usize, nics: usize) -> (Vec<u8>, Vec<u8>) {
        let slots = self.slots();
        (
            slots.clone().take(disks).collect(),
            slots.rev().take(nics).collect(),
        )
    }
}

impl Arguments {
    /// Reads the arguments after `run`. The error is a message for the user.
    pub fn parse(arguments: &[OsString]) -> Result<Self, String> {
        /// The last ones can be repeated.
        const DISK: usize = 11;
        const READ_ONLY_DISK: usize = 12;
        const NIC: usize = 13;
        const NAMES: [&str; 14] = [
            "--kernel",
            "--initramfs",
            "--cmdline",
            "--firmware",
            "--cpus",
            "--memory-mib",
            "--memory-allocation",
            "--uuid",
            "--system-serial-number",
            "--api",
            "--isolation",
            "--disk",
            "--read-only-disk",
            "--nic",
        ];
        let mut values = [const { None::<OsString> }; DISK];
        let (mut disks, mut nics) = (Vec::new(), Vec::new());
        let mut arguments = arguments.iter();
        while let Some(argument) = arguments.next() {
            let bytes = argument.as_bytes();
            let (name, value) = match bytes.iter().position(|&b| b == b'=') {
                Some(i) => (&bytes[..i], Some(&bytes[i + 1..])),
                None => (bytes, None),
            };
            let Some(i) = NAMES.iter().position(|n| n.as_bytes() == name) else {
                return Err(format!("unknown argument {argument:?}"));
            };
            let name = NAMES[i];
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
            if i >= DISK {
                if i == NIC {
                    let text = value.to_str().ok_or_else(|| {
                        format!("{name} {value:?}: this cannot be the name of a tap")
                    })?;
                    nics.push(NicArgument::parse(text)?);
                } else {
                    disks.push(DiskArgument {
                        path: value.into(),
                        read_only: i == READ_ONLY_DISK,
                    });
                }
                continue;
            }
            if values[i].replace(value).is_some() {
                return Err(format!("{name} is given twice"));
            }
        }
        let [
            kernel,
            initramfs,
            command_line,
            firmware,
            cpus,
            memory,
            allocation,
            uuid,
            serial_number,
            api,
            isolation,
        ] = values;
        let required = |value: Option<OsString>, name| value.ok_or(format!("{name} is missing"));
        let boot = Boot::new(kernel, initramfs, command_line, firmware, !disks.is_empty())?;
        let slots = boot.slots().len();
        if disks.len() + nics.len() > slots {
            return Err(format!("more than {slots} disks and network interfaces"));
        }
        let cpus = number(&required(cpus, "--cpus")?, "--cpus")?;
        let memory = number(&required(memory, "--memory-mib")?, "--memory-mib")?;
        let allocation = match allocation {
            None => RamAllocation::default(),
            Some(value) if value == "on-demand" => RamAllocation::OnDemand,
            Some(value) if value == "prepared" => RamAllocation::Prepared,
            Some(value) => {
                return Err(format!(
                    "--memory-allocation is on-demand or prepared, not {value:?}"
                ));
            }
        };
        let identity = SystemIdentity {
            uuid: uuid.map(parse_uuid).transpose()?,
            serial_number: serial_number.map(parse_serial_number).transpose()?,
        };
        let isolation = match isolation {
            None => true,
            Some(value) if value == "on" => true,
            Some(value) if value == "off" => false,
            Some(value) => return Err(format!("--isolation is on or off, not {value:?}")),
        };
        if let Some(path) = &api {
            // With an empty path, the kernel would choose an address that everybody can use.
            if path.is_empty() {
                return Err("--api needs the path of a file".into());
            }
            if path.len() > api::MAX_PATH {
                return Err(format!(
                    "--api {path:?} is too long; the path of a socket can have {} bytes",
                    api::MAX_PATH
                ));
            }
        }
        Ok(Self {
            boot,
            cpus: cpus
                .try_into()
                .map_err(|_| format!("--cpus {cpus} is too large"))?,
            memory: memory
                .checked_mul(1 << 20)
                .ok_or(format!("--memory-mib {memory} is too large"))?,
            allocation,
            identity,
            disks,
            nics,
            api: api.map(PathBuf::from),
            isolation,
        })
    }

    /// The files that are opened with their paths.
    fn files(&self) -> impl Iterator<Item = &Path> {
        let disks = self.disks.iter().map(|disk| disk.path.as_path());
        let (first, initramfs) = match &self.boot {
            Boot::Kernel {
                kernel, initramfs, ..
            } => (kernel, initramfs.as_deref()),
            Boot::Firmware(firmware) => (firmware, None),
        };
        iter::once(&**first).chain(initramfs).chain(disks)
    }

    /// Finds these files. The error is a message for the user.
    fn find_files(&self) -> Result<Files, String> {
        let find = |name, path: &PathBuf| {
            ArgumentFile::find(path).map_err(|e| cannot_read(name, path, &e))
        };
        let disks = self.disks.iter().map(DiskArgument::find);
        Ok(Files {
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
                Boot::Firmware(firmware) => BootFiles::Firmware(find("--firmware", firmware)?),
            },
            disks: disks.collect::<Result<_, _>>()?,
            inherited: Vec::new(),
        })
    }
}

impl BootFiles {
    /// Reads the files. The firmware tries the disks in these slots, in this order.
    fn read(
        &self,
        inherited: &[OwnedFd],
        memory: u64,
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
            Self::Firmware(file) => BootSource::Firmware(Firmware {
                image: read_firmware(file, inherited)?,
                boot_order: disk_slots,
            }),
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

/// The files of the arguments, before they are opened.
struct Files {
    boot: BootFiles,
    /// In the order of the arguments.
    disks: Vec<ArgumentFile>,
    /// Descriptors that the paths need.
    inherited: Vec<OwnedFd>,
}

/// [`Boot`] with the files of its paths.
#[expect(clippy::large_enum_variant, reason = "there is only one value")]
enum BootFiles {
    Kernel {
        kernel: ArgumentFile,
        initramfs: Option<ArgumentFile>,
        command_line: Vec<u8>,
    },
    Firmware(ArgumentFile),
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
///
/// That this process opens files itself is only for the time until there is a management
/// API. The VMM will then receive open descriptors instead.
fn read_into_ram(
    name: &str,
    file: &ArgumentFile,
    inherited: &[OwnedFd],
    memory: u64,
) -> Result<Vec<u8>, String> {
    let limit = memory.min(LOW_RAM);
    let advice = if memory < LOW_RAM {
        "check the file or increase --memory-mib"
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
    let file = file.open_input(inherited).map_err(failed)?;
    if file.metadata().map_err(failed)?.len() > limit {
        return Err(too_large(path));
    }
    // The size says nothing about a pipe or a device, and a file can grow.
    let mut data = Vec::new();
    loop {
        // Nobody may have opened an inherited named pipe for writing yet. A read takes that for the
        // end, but this waits.
        wait_for_data(&file).map_err(failed)?;
        let rest = limit + 1 - data.len() as u64;
        match (&file).take(rest).read_to_end(&mut data) {
            // Whoever has created an inherited pipe can have chosen that it does not wait.
            Err(e) if e.kind() == ErrorKind::WouldBlock => {}
            result => break result.map(drop).map_err(failed)?,
        }
    }
    if data.len() as u64 > limit {
        return Err(too_large(path));
    }
    if data.is_empty() {
        return Err(format!("{name} {path:?} is empty"));
    }
    Ok(data)
}

/// Where the image of the firmware comes from.
const FIRMWARE_ADVICE: &str = "use the image that scripts/build-firmware.sh makes";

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
            RamAllocation::OnDemand => "decrease --memory-mib",
            RamAllocation::Prepared => {
                "decrease --memory-mib, or use --memory-allocation on-demand, which only needs \
                 the memory that the guest uses"
            }
        },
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

fn describe(error: &MachineError, allocation: RamAllocation) -> String {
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

fn describe_host(error: &HostError) -> String {
    let advice = match error {
        HostError::OpenKvm(e) => match e.errno() {
            libc::EACCES | libc::EPERM => {
                "the user needs access to this file, usually as a member of the group kvm"
            }
            libc::ENOENT | libc::ENODEV | libc::ENXIO => {
                "enable virtualization in the firmware of the host and load the module \
                 kvm_intel or kvm_amd"
            }
            _ => return error.to_string(),
        },
        _ => return error.to_string(),
    };
    format!("{error}\nhint: {advice}")
}

/// What the thread for signals and the main thread share.
#[derive(Default)]
struct Interruption {
    machine: Option<MachineHandle>,
    /// Why there is no VM, and will not be one.
    failure: Option<String>,
    /// What applies to the process now.
    isolation: IsolationStatus,
    /// Counts the events of the VM.
    sequence: Sequence,
    /// The guest can write to a disk, so it gets time to do that before the end.
    asks_guest: bool,
    /// What the first signal has asked the guest for.
    request: Option<PowerOffRequest>,
    /// The signal that ended the VM without asking the guest, or after the guest has not
    /// reacted.
    signal: Option<libc::c_int>,
    /// The exit code, once it is known. The reason is then already among the messages.
    code: Option<u8>,
    /// The main thread has panicked, which is more important than everything else. It can hold
    /// the lock at that moment, so this does not need it.
    panicked: Arc<AtomicBool>,
}

/// The guest was asked to turn its power off.
struct PowerOffRequest {
    /// The reason, and when it came.
    signal: libc::c_int,
    since: Instant,
    /// Which VM knows about it, as its number of resets. After a reset, the guest has to be
    /// asked again.
    asked: Option<u64>,
    /// Nobody waits for the guest any more.
    is_over: bool,
}

impl PowerOffRequest {
    fn new(signal: libc::c_int, now: Instant) -> Self {
        Self {
            signal,
            since: now,
            asked: None,
            is_over: false,
        }
    }

    /// Whether this signal is only another one for the same request.
    fn is_repeated(&self, signal: libc::c_int, now: Instant) -> bool {
        signal == self.signal && now.saturating_duration_since(self.since) < REPEAT_INTERVAL
    }

    /// Asks the guest if necessary. `ask` returns which VM knows about it, if there is one.
    /// Returns true instead if the guest had enough time. A reset does not give it more.
    fn is_late(&mut self, now: Instant, resets: u64, ask: impl FnOnce() -> Option<u64>) -> bool {
        if now.saturating_duration_since(self.since) >= limit(POWER_OFF_TIMEOUT) {
            return true;
        }
        if self.asked != Some(resets) {
            self.asked = ask();
        }
        false
    }
}

/// One of the times above. Some tests need more, because the host can be busy.
fn limit(timeout: Duration) -> Duration {
    #[cfg(test)]
    if defects::is_patient() {
        return crate::test_process::TIMEOUT;
    }
    timeout
}

impl Interruption {
    /// Ends the VM, or asks the guest to do that. If there is no VM, it ends already, or the
    /// guest was asked before, the user does not want to wait any longer: returns the exit code
    /// with which the process has to end now.
    fn signal(&mut self, signal: libc::c_int, messages: &Output) -> Option<i32> {
        let now = Instant::now();
        let request = self.request.as_ref();
        if request.is_some_and(|request| request.is_repeated(signal, now)) {
            return None;
        }
        if self.panicked.load(Ordering::SeqCst) {
            // The message about the panic itself may come too late.
            messages.message("error: the main thread panicked");
            return Some(EXIT_FAILED.into());
        }
        if self.code.is_none()
            && let Some(machine) = &self.machine
            && let Some(result) = machine.result()
            && result != Ok(End::Requested)
        {
            // The threads of the VM may still end, which can take long.
            self.code = Some(report_end(machine, result, None, messages));
        }
        if let Some(code) = self.code {
            return Some(code.into());
        }
        if let Some(first) = self.signal {
            return Some(EXIT_SIGNAL + first);
        }
        if let Some(request) = &self.request {
            let name = signals::name(request.signal);
            messages.message(&format!(
                "{name} ended the VM, without waiting for the guest"
            ));
            return Some(EXIT_SIGNAL + request.signal);
        }
        let Some(machine) = &self.machine else {
            return Some(EXIT_SIGNAL + signal);
        };
        // A guest that has not run has nothing to lose.
        if self.asks_guest && machine.has_started() {
            messages.message(&format!(
                "{}: waiting up to {} seconds for the guest to turn its power off; a second \
                 signal ends the VM at once, but if it is the same one, only after {} second",
                signals::name(signal),
                limit(POWER_OFF_TIMEOUT).as_secs(),
                REPEAT_INTERVAL.as_secs()
            ));
            self.request = Some(PowerOffRequest::new(signal, now));
            self.ask_guest(messages);
            return None;
        }
        machine.end();
        self.signal = Some(signal);
        None
    }

    /// Whether the guest still has time to turn its power off.
    fn is_waiting(&self) -> bool {
        self.request.as_ref().is_some_and(|r| !r.is_over)
    }

    /// Continues with the request to the guest.
    fn ask_guest(&mut self, messages: &Output) {
        let (Some(machine), Some(request)) = (&self.machine, &mut self.request) else {
            return;
        };
        if request.is_over {
            return;
        }
        let has_panicked = self.panicked.load(Ordering::SeqCst);
        if has_panicked || self.code.is_some() || machine.result().is_some() {
            // The VM or the process ends already.
            request.is_over = true;
            return;
        }
        let resets = machine.reset_statistics().count;
        // An error means that this VM does not react yet, or that another one follows.
        let ask = || machine.ask_to_turn_off().ok();
        if request.is_late(Instant::now(), resets, ask) {
            messages.message(&format!(
                "warning: the guest did not turn its power off within {} seconds",
                limit(POWER_OFF_TIMEOUT).as_secs()
            ));
            machine.end();
            self.signal = Some(request.signal);
            request.is_over = true;
        }
    }
}

fn lock(interruption: &Mutex<Interruption>) -> MutexGuard<'_, Interruption> {
    interruption.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Tells the user how the VM has ended. Returns the exit code. `signal` is the one that asked
/// for the end, if there was one.
fn report_end(
    machine: &MachineHandle,
    result: Result<End, String>,
    signal: Option<libc::c_int>,
    messages: &Output,
) -> u8 {
    let (code, end) = match result {
        Ok(End::PoweredOff) => (0, None),
        // The process ends now, and with it what is left of the VM.
        Err(e) if machine.has_powered_off() => {
            let end =
                format!("warning: the power of the VM is off, but its end is not complete: {e}");
            (0, Some(end))
        }
        Ok(End::Requested) => {
            // Nothing else asks for this.
            let signal = signal.unwrap_or(libc::SIGTERM);
            let end = format!("{} ended the VM", signals::name(signal));
            // Both are smaller than 128.
            ((EXIT_SIGNAL + signal) as u8, Some(end))
        }
        Err(e) if !machine.has_started() => {
            let end = format!("error: cannot start the VM: {e}");
            (EXIT_NOT_STARTED, Some(end))
        }
        Err(e) => {
            let end = format!("error: the VM cannot continue: {e}");
            (EXIT_FAILED, Some(end))
        }
    };
    let resets = machine.reset_statistics();
    if resets.count > 0 {
        messages.message(&format!("the VM was restarted {} times", resets.count));
    }
    if let Some(fault) = resets.last_triple_fault {
        messages.message(&format!("the last triple fault: {fault}"));
    }
    if let Some(end) = end {
        messages.message(&end);
    }
    code
}

/// Passes the signals to [`Interruption::signal`]. Removes `socket` if that ends the process.
fn handle_signals(
    signals: EndSignals,
    messages: Output,
    socket: Option<SocketFile>,
) -> io::Result<Arc<Mutex<Interruption>>> {
    let interruption = Arc::<Mutex<Interruption>>::default();
    let shared = Arc::clone(&interruption);
    let mut allowed = Allowed::common();
    EndSignals::allow_wait(&mut allowed);
    allowed.add_machine_handle();
    allowed.add(libc::SYS_exit_group, []);
    if socket.is_some() {
        SocketFile::allow_remove(&mut allowed);
    }
    seccomp::spawn("signals", allowed, move || {
        let mut is_waiting = false;
        loop {
            let signal = if is_waiting {
                signals.wait_for(POWER_OFF_INTERVAL)
            } else {
                Some(signals.wait())
            };
            let mut shared = lock(&shared);
            let Some(signal) = signal else {
                shared.ask_guest(&messages);
                is_waiting = shared.is_waiting();
                continue;
            };
            if let Some(code) = shared.signal(signal, &messages) {
                // The lock is held, so the VM cannot start any more.
                if let Some(socket) = &socket {
                    socket.remove();
                }
                messages.finish(limit(SIGNAL_TIMEOUT));
                process::exit(code);
            }
            is_waiting = shared.is_waiting();
        }
    })?;
    Ok(interruption)
}

/// Tells the user about events of the VM.
fn report_events(messages: Output) -> impl FnMut(u64, Event) + Send {
    let mut last_reset: Option<Instant> = None;
    move |_, event| {
        let text = match event {
            // This command does not pause the VM, and does not wait after a failure.
            Event::Started { .. } | Event::Paused | Event::Resumed | Event::Failed { .. } => {
                return;
            }
            // This command restores no VM.
            Event::Restored(_) => return,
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
            Event::HugePagesMissing(status) | Event::HugePagesUnknown(status) => {
                format!("warning: {status}")
            }
            Event::ClockNotShared(_) => {
                "warning: the vCPUs do not share one clock, so the time of \
                                         the guest can go back; is the clocksource of the host \
                                         the TSC?"
                    .into()
            }
            Event::SaveNotFinished => "warning: the reset waits, because a canceled save has not \
                                       finished writing its files"
                .into(),
            Event::SleepIgnored { sleep_type } => {
                format!("warning: ignored a request of the guest for sleep type {sleep_type}")
            }
            Event::SignalNotSent { error } => format!(
                "warning: the host refused to send the signal that stops a vCPU: {error}; this \
                 is repeated while the vCPU does not stop, and can delay a restart or the end"
            ),
            Event::PauseNotAnnounced { error } => format!(
                "warning: the host refused to tell the guest about a pause: {error}; the VM \
                 continues, but its guest can report that a CPU was stuck"
            ),
            Event::BarHidden(bar) => {
                format!("warning: {bar} does not respond, because its address is not usable")
            }
            Event::BarFailed { bar, error } => {
                format!("warning: the host refused to register {bar}: {error}")
            }
            Event::BarNotRemoved { bar, error } => {
                format!("error: the host refused to remove {bar}: {error}")
            }
            Event::IoNotFinished { slot } => {
                format!("warning: I/O of the device in PCI slot {slot} is still not finished")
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
            // Every event needs a text above. If somebody forgets that, the user still learns it.
            event => format!("warning: {event:?}"),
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

/// Creates the VM. The error is a message for the user.
fn create(
    arguments: &Arguments,
    files: Result<Files, String>,
    serial: Output,
    messages: Output,
    backtraces: &Backtraces,
    interruption: &Mutex<Interruption>,
    isolation: &Isolation,
) -> Result<Machine, String> {
    let mut host = Host::open().map_err(|e| describe_host(&e))?;
    let unknown = describe_unknown(&host.hidden_features().map_err(|e| e.to_string())?);
    // Before the files are read, because their limit depends on it.
    let describe = |e: MachineError| describe(&e, arguments.allocation);
    let memory = arguments.memory;
    match &arguments.boot {
        Boot::Kernel { .. } => {
            let bits = host.guest_address_bits().map_err(|e| e.to_string())?;
            AddressMap::direct_boot(memory, bits).map_err(MachineError::from)
        }
        Boot::Firmware(_) => Firmware::address_map(&host, memory),
    }
    .map_err(describe)?;
    let files = files?;
    let (disk_slots, nic_slots) = arguments
        .boot
        .assign_slots(files.disks.len(), arguments.nics.len());
    let boot = files
        .boot
        .read(&files.inherited, memory, disk_slots.clone())?;
    let disks = arguments.disks.iter().zip(&files.disks);
    let disks = disks.map(|(disk, file)| disk.open(file));
    let disks = disks.collect::<Result<Vec<_>, _>>()?;
    let limit = OffloadLimit::new();
    let nics = arguments.nics.iter().map(|nic| nic.open(limit.clone()));
    let nics = nics.collect::<Result<Vec<_>, _>>()?;
    drop(files);
    backtraces.wait_until_ready().map_err(|e| e.to_string())?;
    // From here on, no thread can open a file, also not for the VMs after a reset (D-41, D-42).
    // Everything that comes from the guest, or could, is only used after this.
    isolation.restrict(&mut host).map_err(|e| e.to_string())?;
    lock(interruption).isolation = isolation.status();
    #[cfg(test)]
    defects::before_vm();
    // Whoever has started this command learns at once that the VM has failed.
    let failure_timeout = Duration::ZERO;
    let topology = Topology::one_package(arguments.cpus);
    let mut config = Config::new(topology, arguments.memory, boot, failure_timeout);
    config.ram_allocation = arguments.allocation;
    config.identity = arguments.identity.clone();
    config.serial = Box::new(serial);
    config.add_devices = Box::new(move |vm, root, _editor| {
        #[cfg(test)]
        defects::add_device(_editor)?;
        // Every VM has this device (S-W5).
        let thread = DeviceThread::with_nics(&nics)?;
        root.add(RNG_SLOT, VirtioPci::rng(vm, &thread)?)?;
        for (&slot, disk) in disk_slots.iter().zip(&disks) {
            root.add(slot, VirtioPci::disk(vm, &thread, disk)?)?;
        }
        for (&slot, nic) in nic_slots.iter().zip(&nics) {
            root.add(slot, VirtioPci::nic(vm, &thread, nic)?)?;
        }
        Ok(())
    });
    let sequence = lock(interruption).sequence.clone();
    config.on_event = Box::new(sequence.count(report_events(messages.clone())));
    let machine = Machine::new(host, config).map_err(describe)?;
    if let Some(unknown) = unknown {
        messages.message(&unknown);
    }
    Ok(machine)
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
    let inherited = match preparation::close_inherited(arguments.files()) {
        Ok(inherited) => inherited,
        Err(e) => {
            crate::print_error(&format!(
                "error: cannot start the VM: cannot close the files that this process has \
                 inherited: {e}"
            ));
            return ExitCode::from(EXIT_NOT_STARTED);
        }
    };
    let files = files.map(|mut files| {
        files.inherited = inherited;
        files
    });
    ExitCode::from(exit_code(arguments, files))
}

/// The socket for the management API and its file, if there is a path. The error is a message for
/// the user.
fn create_socket(path: Option<&Path>) -> Result<Option<(UnixListener, SocketFile)>, String> {
    let Some(path) = path else {
        return Ok(None);
    };
    let socket = api::create_socket(path).map_err(|e| {
        let advice = match e.raw_os_error() {
            Some(libc::EADDRINUSE) => {
                "\nhint: something is already there; remove it if it is a socket whose VMM has \
                 ended"
            }
            _ => "",
        };
        format!("cannot create the socket {path:?}: {e}{advice}")
    })?;
    Ok(Some(socket))
}

/// Lets all threads that are created from now on restrict themselves. The main thread does that later,
/// see [`create`].
fn begin_isolation(arguments: &Arguments, socket: Option<&SocketFile>) -> io::Result<Isolation> {
    if !arguments.isolation {
        return Ok(Isolation::off());
    }
    Isolation::begin(&Uses {
        socket,
        disks: !arguments.disks.is_empty(),
        nics: !arguments.nics.is_empty(),
        restore: false,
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
        if let Some(path) = &arguments.api {
            text.push_str(&format!(", and the socket {path:?} stays there at the end"));
        }
        warnings.push(text);
    }
    warnings
}

/// cloud-init looks at the beginning of the UUID to find out whether it runs on Amazon EC2.
fn uuid_warning(arguments: &Arguments) -> Option<String> {
    let uuid = arguments.identity.uuid?.to_string();
    uuid.starts_with("ec2").then(|| {
        format!(
            "warning: --uuid {uuid} begins with \"ec2\", so cloud-init in the guest can take the VM \
             for one of Amazon EC2"
        )
    })
}

/// Starts the management API.
fn serve(listener: UnixListener, source: Source, messages: Output) -> io::Result<Server> {
    Server::start(listener, source, move || {
        messages.message(
            "error: the management API has ended after a panic; the VM continues, and signals \
             can still end it",
        );
    })
}

/// `files` are those of the arguments. If one was not found, this reports it like other errors of
/// the start, so that a signal does not hide it.
fn exit_code(arguments: &Arguments, files: Result<Files, String>) -> u8 {
    let signals = EndSignals::block();
    let failed = |error: &dyn Display| {
        // The message can wait for a reader, and nothing has to be ended by a signal.
        signals.unblock();
        crate::print_error(&format!("error: cannot start the VM: {error}"));
        EXIT_NOT_STARTED
    };
    // Before there are threads. A signal waits until the file can be removed again.
    let (listener, socket) = match create_socket(arguments.api.as_deref()) {
        Ok(socket) => socket.unzip(),
        Err(e) => return failed(&e),
    };
    let remove_socket = || {
        if let Some(socket) = &socket {
            socket.remove();
        }
    };
    let isolation = match begin_isolation(arguments, socket.as_ref()) {
        Ok(isolation) => isolation,
        Err(e) => {
            remove_socket();
            return failed(&e);
        }
    };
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
        for warning in warnings.into_iter().chain(uuid_warning(arguments)) {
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
        lock(&interruption).isolation = isolation.status();
        let server = listener.map(|listener| {
            let source = Source::new(arguments, new_instance()?, Arc::clone(&interruption));
            serve(listener, source, messages.clone())
        });
        let server = server.transpose()?;
        io::Result::Ok((messages, backtraces, serial, interruption, server))
    };
    let (messages, backtraces, serial, interruption, _server) = match start() {
        Ok(parts) => parts,
        Err(e) => {
            remove_socket();
            return failed(&e);
        }
    };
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
    // A panic has already caused a message, and a signal uses the same exit code.
    let code = catch_unwind(AssertUnwindSafe(run)).unwrap_or(EXIT_FAILED);
    if isolation.main_can_remove_socket() {
        remove_socket();
    }
    backtraces.finish(limit(panics::BACKTRACE_TIMEOUT));
    messages.finish(limit(MESSAGE_TIMEOUT));
    code
}

/// Creates the VM and runs it until it ends. Returns the exit code. The reason and the warnings
/// are then among the messages.
fn run_vm(
    arguments: &Arguments,
    files: Result<Files, String>,
    messages: &Output,
    backtraces: &Backtraces,
    serial: Output,
    interruption: &Mutex<Interruption>,
    isolation: &Isolation,
) -> u8 {
    let mut machine = match create(
        arguments,
        files,
        serial.clone(),
        messages.clone(),
        backtraces,
        interruption,
        isolation,
    ) {
        Ok(machine) => machine,
        Err(e) => {
            // Together, so that a signal from now on does not change the result.
            let mut interruption = lock(interruption);
            messages.message(&format!("error: cannot start the VM: {e}"));
            interruption.code = Some(EXIT_NOT_STARTED);
            interruption.failure = Some(without_advice(&e).into());
            return EXIT_NOT_STARTED;
        }
    };
    let handle = machine.handle();
    {
        let mut interruption = lock(interruption);
        interruption.machine = Some(handle.clone());
        interruption.asks_guest = arguments.disks.iter().any(|disk| !disk.read_only);
    }
    #[cfg(test)]
    defects::before_start(interruption);
    let result = match machine.run() {
        Err(e) if handle.has_started() => Err(e.to_string()),
        Err(e) => Err(describe(&e, arguments.allocation)),
        Ok(end) => Ok(end),
    };
    #[cfg(test)]
    defects::before_report();
    let (code, patience) = {
        let mut interruption = lock(interruption);
        let signal = interruption.signal;
        // After a signal, whoever stops the process does not wait for long. But the last output
        // of a guest that turns its power off must not get lost if somebody reads it.
        let patience = if signal.is_some() || interruption.request.is_some() {
            OUTPUT_PATIENCE
        } else {
            OUTPUT_TIMEOUT
        };
        // All of this is known before the wait for the output, during which the user can end
        // the process.
        let code = report_end(&handle, result, signal, messages);
        interruption.code = Some(code);
        (code, patience)
    };

    let lost = serial.finish_unless_stuck(limit(patience), limit(OUTPUT_TIMEOUT));
    if lost > 0 {
        messages.message(&format!(
            "warning: {lost} bytes of the output of the guest were lost"
        ));
    }
    code
}

#[cfg(test)]
mod tests {
    use tivisor::vm::HiddenFeature;

    use super::*;

    fn parse(arguments: &[&str]) -> Result<Arguments, String> {
        let arguments: Vec<_> = arguments.iter().map(OsString::from).collect();
        Arguments::parse(&arguments)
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

    /// The product waits as long as the documentation says.
    #[test]
    fn a_restart_does_not_give_the_guest_more_time() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut request = PowerOffRequest::new(libc::SIGTERM, start);
        // Not enabled yet.
        assert!(!request.is_late(at(0), 0, || None));
        assert!(!request.is_late(at(100), 0, || Some(0)));
        let asked = || panic!("this VM knows it already");
        assert!(!request.is_late(at(20_000), 0, asked));
        // The restart is not complete, and then it is.
        assert!(!request.is_late(at(20_100), 1, || None));
        assert!(!request.is_late(at(20_200), 1, || Some(1)));
        assert!(!request.is_late(at(29_999), 1, asked));
        assert!(request.is_late(at(30_000), 1, asked));
        assert!(request.is_late(at(30_000), 2, asked));
    }

    #[test]
    fn the_same_signal_counts_again_after_a_second() {
        let start = Instant::now();
        let request = PowerOffRequest::new(libc::SIGTERM, start);
        for (signal, ms, expected) in [
            (libc::SIGTERM, 0, true),
            (libc::SIGTERM, 999, true),
            (libc::SIGTERM, 1000, false),
            (libc::SIGINT, 0, false),
            (libc::SIGINT, 999, false),
        ] {
            let now = start + Duration::from_millis(ms);
            assert_eq!(request.is_repeated(signal, now), expected, "{signal} {ms}");
        }
    }

    /// Less RAM would not help.
    #[test]
    fn on_demand_is_the_advice_if_the_available_memory_is_unknown() {
        let error = io::Error::from_raw_os_error(libc::EACCES);
        let error = MachineError::Vm(VmError::AvailableMemoryUnknown(error));
        let text = describe(&error, RamAllocation::Prepared);
        assert!(text.contains("/proc/meminfo"), "{text}");
        assert!(text.contains("Permission denied"), "{text}");
        let hint = "\nhint: use --memory-allocation on-demand";
        assert!(text.contains(hint), "{text}");
    }

    /// The advice is about the command line, which is not what the management API has.
    #[test]
    fn the_api_gets_the_error_without_the_advice() {
        let error = MachineError::Vm(VmError::AllocateRam(io::ErrorKind::OutOfMemory.into()));
        let text = describe(&error, RamAllocation::OnDemand);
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
            cpus: 2,
            memory: 512 << 20,
            allocation: RamAllocation::Prepared,
            identity: SystemIdentity {
                uuid: Uuid::parse("01234567-89ab-cdef-0123-456789abcdef"),
                serial_number: SerialNumber::new("a=b c"),
            },
            disks: [("d", false), ("r", true), ("e", false)]
                .map(|(path, read_only)| DiskArgument {
                    path: path.into(),
                    read_only,
                })
                .into(),
            nics: ["t,02:00:00:00:00:01", "a,02:00:00:00:00:02"]
                .map(|value| NicArgument::parse(value).unwrap())
                .into(),
            api: Some("s".into()),
            isolation: false,
        };
        let result = parse(&[
            "--nic=t,02:00:00:00:00:01",
            "--memory-mib=512",
            "--disk=d",
            "--read-only-disk",
            "r",
            "--disk",
            "e",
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
        assert_eq!(result.identity, SystemIdentity::default());
        assert_eq!(result.api, None);
        assert!(result.isolation);
        let result = parse(&[
            "--firmware=f",
            "--cpus=1",
            "--memory-mib=256",
            "--read-only-disk=d",
        ]);
        let result = result.unwrap();
        assert_eq!(result.boot, Boot::Firmware("f".into()));
        let files: Vec<_> = result.files().collect();
        assert_eq!(files, [Path::new("f"), Path::new("d")]);
    }

    #[test]
    fn only_uuids_like_those_of_ec2_cause_a_warning() {
        let warning = |uuid: &str| {
            let common = ["--kernel=k", "--cpus=1", "--memory-mib=64"];
            uuid_warning(&parse(&[&common[..], &[uuid]].concat()).unwrap())
        };
        let text = warning("--uuid=EC2e1916-9099-7caf-fd21-012345abcdef").unwrap();
        assert!(text.starts_with("warning: --uuid ec2e1916-"), "{text}");
        // The first bytes in the tables are EC 2E, but the number is another one.
        assert_eq!(warning("--uuid=16192eec-9099-7caf-fd21-012345abcdef"), None);
        assert_eq!(warning("--isolation=on"), None);
    }

    /// The guest names its devices after their slots, so these must stay (S-E1). Firmware has a
    /// device of its own in the last one.
    #[test]
    fn slots_depend_only_on_the_kind_of_start() {
        let kernel = Boot::new(Some("k".into()), None, None, None, false).unwrap();
        let firmware = Boot::new(None, None, None, Some("f".into()), true).unwrap();
        for (boot, last) in [(kernel, 31), (firmware, 30)] {
            assert_eq!(boot.slots(), 2..=last);
            let expected = (vec![2, 3, 4], vec![last, last - 1]);
            assert_eq!(boot.assign_slots(3, 2), expected);
        }
    }

    /// The firmware would find disks without a list too, so its output does not show a missing one.
    #[test]
    fn the_firmware_gets_the_slots_of_all_disks() {
        let name = format!("tivisor-slots-{}", std::process::id());
        let file = std::env::temp_dir().join(name);
        std::fs::write(&file, b"any content").unwrap();
        let files = BootFiles::Firmware(ArgumentFile::find(file.as_ref()).unwrap());
        let source = files.read(&[], 256 << 20, vec![2, 3, 4]);
        std::fs::remove_file(&file).unwrap();
        let Ok(BootSource::Firmware(firmware)) = source else {
            panic!("not a firmware");
        };
        assert_eq!(firmware.boot_order, [2, 3, 4]);
        assert_eq!(firmware.image, b"any content");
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
            (&["--nic=tap0"], "--nic \"tap0\": write the name of the tap"),
            (&["--cmdline"], "--cmdline needs a value"),
            (&["--api="], "--api needs the path of a file"),
            (&["--api=a", "--api=a"], "--api is given twice"),
            (
                &["--memory-allocation=all"],
                "--memory-allocation is on-demand or prepared",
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
