//! Linux boots from disks behind root ports, with and without firmware. It continues after resets and
//! after a save (S-E1, S-E4).

use std::fs::{File, OpenOptions};
use std::os::fd::FromRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use tivisor::clock::GuestTime;
use tivisor::config_space::{Bar, BarKind, ConfigSpace, Identity};
use tivisor::firmware::Firmware;
use tivisor::host::Host;
use tivisor::isolation::{Isolation, Uses};
use tivisor::linux::Kernel;
use tivisor::machine::{BootSource, Config, Machine, MachineError, SavedVm, VmState};
use tivisor::pci::{PciFunction, PciSlot};
use tivisor::save::SaveFiles;
use tivisor::saved::{DeviceKind, SavedState};
use tivisor::topology::Topology;
use tivisor::virtio::{Disk, DiskOptions, VirtioPci};
use tivisor::vmgenid::OnRestore;

#[macro_use]
mod common;
#[path = "common/boot.rs"]
mod boot;
#[path = "common/directory.rs"]
mod directory;
#[path = "common/efi.rs"]
mod efi;
#[path = "common/root_disk.rs"]
mod root_disk;
#[path = "common/stuck.rs"]
mod stuck;
#[path = "common/uefi.rs"]
mod uefi;
use boot::{cpio, has_no_problems, has_no_problems_with_firmware, kernel, program_output};
use directory::Directory;
use uefi::{Running, firmware};

const MIB: u64 = 1 << 20;
/// Only for something that has gone wrong, also on a busy host.
const TIMEOUT: Duration = Duration::from_secs(600);

/// The slots of the ports. Behind the first are the disk with the kernel and another one, as two
/// functions of one device. Behind the second is the disk with the root file system.
const PORTS: [u8; 2] = [4, 9];
/// If the VM has ports for hotplug, the disk with the root file system is behind the first of these
/// instead, and nothing is behind the second.
const HOTPLUG_PORTS: [u8; 2] = [29, 30];

// Counts in a file on the root disk, and prints each number after it is on the disk. It begins with the
// number that it finds.
machine_code!(
    count_init,
    "mov eax, 2", // open
    "lea rdi, [rip + 11f]",
    "mov esi, 0x42", // O_RDWR | O_CREAT
    "mov edx, 0x180",
    "call 4f",
    "mov ebx, eax",
    "sub rsp, 16",
    "movups xmm0, [rip + 14f]",
    "movups [rsp], xmm0",
    "mov eax, 17", // pread64
    "mov edi, ebx",
    "mov rsi, rsp",
    "mov edx, 16",
    "xor r10d, r10d",
    "call 4f",
    "lea rsi, [rip + 12f]",
    "mov edx, 6",
    "call 2f",
    "5: mov rsi, rsp",
    "mov edx, 16",
    "call 2f",
    // Count with decimal digits.
    "lea rdi, [rsp + 14]",
    "8: inc byte ptr [rdi]",
    "cmp byte ptr [rdi], 0x3a",
    "jne 6f",
    "mov byte ptr [rdi], 0x30",
    "dec rdi",
    "jmp 8b",
    "6: mov eax, 18", // pwrite64
    "mov edi, ebx",
    "mov rsi, rsp",
    "mov edx, 16",
    "xor r10d, r10d",
    "call 4f",
    "mov eax, 74", // fsync
    "mov edi, ebx",
    "call 4f",
    "jmp 5b",
    // Writes `edx` bytes at `rsi` to the console.
    "2: mov eax, 1",
    "mov edi, 1",
    "jmp 4f",
    // Makes a system call and ends the program if it fails.
    "4: syscall",
    "test rax, rax",
    "js 9f",
    "ret",
    "9: neg eax",
    "mov edi, eax",
    "mov eax, 60", // exit
    "syscall",
    "11: .asciz \"/count\"",
    "12: .ascii \"found \"",
    "14: .ascii \"n=0000000000000\\n\"",
);

/// Only one test runs at a time, as in `uefi.rs`.
fn alone() -> MutexGuard<'static, ()> {
    static RUNNING: Mutex<()> = Mutex::new(());
    RUNNING.lock().unwrap_or_else(PoisonError::into_inner)
}

fn memory_file() -> File {
    // SAFETY: the name is a valid string, and nothing else owns the new descriptor.
    unsafe {
        let fd = libc::memfd_create(c"saved".as_ptr(), libc::MFD_CLOEXEC);
        assert!(fd >= 0, "{}", std::io::Error::last_os_error());
        File::from_raw_fd(fd)
    }
}

/// Gives this thread, and those that it creates, the restrictions of the commands.
fn restricted_host(restore: bool) -> Host {
    let uses = Uses {
        disks: true,
        restore,
        ..Uses::default()
    };
    let isolation = Isolation::begin(&uses).unwrap();
    let mut host = Host::open().unwrap();
    isolation.restrict(&mut host).unwrap();
    host
}

/// The parameters of a VM, and its disks.
struct Vm {
    has_firmware: bool,
    has_hotplug: bool,
    vcpus: u32,
    ram: u64,
    disks: Directory,
}

struct Saved {
    state: SavedState,
    ram: File,
}

const COMMAND_LINE: &str = "console=ttyS0 panic=-1 root=/dev/vdc rw init=/init";

impl Vm {
    fn new(has_firmware: bool, vcpus: u32, ram: u64) -> Self {
        // The directory for temporary files can be on a file system without direct I/O.
        let disks = Directory::new_in(Path::new(env!("CARGO_TARGET_TMPDIR")));
        // Nothing here is the first program, so Linux uses the root disk.
        let initramfs = cpio("nothing", b"");
        let boot = disks.0.join("boot");
        efi::create_linux_disk(&boot, &kernel(), &initramfs, COMMAND_LINE);
        let other = File::create_new(disks.0.join("other")).unwrap();
        other.set_len(MIB).unwrap();
        root_disk::create(&disks, count_init(), &disks.0.join("root"), &[], "16M");
        Self {
            has_firmware,
            has_hotplug: false,
            vcpus,
            ram,
            disks,
        }
    }

    fn with_hotplug(self) -> Self {
        Self {
            has_hotplug: true,
            ..self
        }
    }

    /// Whether each port for hotplug also has addresses above 4 GiB. A CPU with 37 bits has too few for
    /// that (S-W2).
    fn has_large_windows(&self) -> bool {
        Host::open().unwrap().guest_address_bits().unwrap() > 37
    }

    fn config(&self, boot: BootSource) -> Config {
        let disks = ["boot", "other", "root"].map(|name| {
            let mut options = OpenOptions::new();
            let options = options.read(true).write(true);
            let file = options
                .custom_flags(libc::O_DIRECT)
                .open(self.disks.0.join(name));
            Disk::new(file.unwrap().into(), DiskOptions::default()).unwrap()
        });
        let topology = Topology::one_package(self.vcpus);
        let mut config = Config::new(topology, self.ram, boot, Duration::ZERO);
        let has_hotplug = self.has_hotplug;
        config.add_devices = Box::new(move |vm, root, _| {
            let [boot, other, last] = disks.each_ref().map(|disk| {
                VirtioPci::disk_behind_port(vm, disk)
                    .map(|function| function as std::sync::Arc<dyn PciFunction>)
            });
            root.add_behind_port(PORTS[0], vec![boot?, other?])?;
            if has_hotplug {
                root.add_hotplug_port(HOTPLUG_PORTS[0], vec![last?])?;
                root.add_hotplug_port(HOTPLUG_PORTS[1], vec![])?;
            } else {
                root.add_behind_port(PORTS[1], vec![last?])?;
            }
            Ok(())
        });
        config
    }

    fn start(&self) -> Guest {
        let boot = if self.has_firmware {
            let mut firmware = Firmware::new(firmware());
            firmware.boot_order = vec![PciSlot::behind_port(PORTS[0], 0)];
            BootSource::Firmware(firmware)
        } else {
            self.kernel()
        };
        Guest::running(Running::new(self.config(boot), |config| {
            Machine::new(restricted_host(false), config).unwrap_or_else(|e| panic!("{e}"))
        }))
    }

    fn kernel(&self) -> BootSource {
        BootSource::Kernel(Kernel {
            image: kernel(),
            initramfs: Vec::new(),
            command_line: COMMAND_LINE.into(),
        })
    }

    fn restore(&self, saved: &Saved) -> Guest {
        let boot = match self.has_firmware {
            true => BootSource::SavedFirmware { variables: None },
            false => self.kernel(),
        };
        let (state, ram) = (saved.state.clone(), saved.ram.try_clone().unwrap());
        Guest::running(Running::new(self.config(boot), move |config| {
            let saved = SavedVm {
                state,
                ram: &ram,
                generation_id: OnRestore::New,
                waits: false,
                time: GuestTime::Saved,
            };
            Machine::restore(restricted_host(true), config, saved, &|| false)
                .unwrap_or_else(|e| panic!("{e}"))
        }))
    }

    /// Fails if Linux has found a problem, or something is not where it should be.
    #[track_caller]
    fn check_boot(&self, text: &str) {
        if self.has_firmware {
            has_no_problems_with_firmware(text);
        } else {
            has_no_problems(text);
        }
        let has = |part: &str| assert!(text.contains(part), "no {part:?} in:\n{text}");
        let ports: &[_] = match self.has_hotplug {
            false => &[["0000:00:04.0", "01"], ["0000:00:09.0", "02"]],
            true => &[
                ["0000:00:04.0", "01"],
                ["0000:00:1d.0", "02"],
                ["0000:00:1e.0", "03"],
            ],
        };
        for [bridge, bus] in ports {
            has(&format!(
                "pci {bridge}: [8086:29c1] type 01 class 0x060400 PCIe Root Port"
            ));
            has(&format!("pci {bridge}: PCI bridge to [bus {bus}]"));
        }
        for function in ["0000:01:00.0", "0000:01:00.1", "0000:02:00.0"] {
            has(&format!(
                "pci {function}: [1af4:1042] type 00 class 0x010000 PCIe Endpoint"
            ));
        }
        if self.has_hotplug {
            // The empty port has the addresses for a device that comes later.
            let window = "pci 0000:00:1e.0:   bridge window [mem 0x";
            let mut lines = text.lines().filter_map(|line| line.split_once(window));
            let sizes = lines.by_ref().map(|(_, range)| {
                let (range, _) = range.split_once([' ', ']']).unwrap();
                let (first, last) = range.split_once("-0x").unwrap();
                let [first, last] = [first, last].map(|a| u64::from_str_radix(a, 16).unwrap());
                last + 1 - first
            });
            let mut sizes: Vec<_> = sizes.collect();
            sizes.sort();
            sizes.dedup();
            assert_eq!(sizes.first(), Some(&(2 * MIB)), "{text}");
            // This depends on the CPU of the host.
            assert_eq!(
                sizes.len(),
                1 + usize::from(self.has_large_windows()),
                "{text}"
            );
        }
        for problem in [
            "can't claim",
            "no space for",
            "failed to assign",
            "no compatible",
        ] {
            let count = text
                .lines()
                .filter(|line| line.contains(problem) && !line.contains("0000:00:1f.0"))
                .count();
            assert_eq!(count, 0, "{problem} in:\n{text}");
        }
        // Linux has left the BARs and the windows where they were. It adds windows to an empty port that
        // has none above 4 GiB.
        if !self.has_hotplug || self.has_large_windows() {
            assert!(!text.contains("]: assigned"), "{text}");
        }
    }
}

/// The first line of every start.
const LINUX: &str = "Linux version";

/// The numbers that the program has printed in complete lines, without the one it has found.
fn counted(text: &str) -> Vec<u32> {
    let text = program_output(text);
    let complete = text.rfind('\n').map_or("", |end| &text[..end]);
    complete.lines().filter_map(number).collect()
}

fn number(line: &str) -> Option<u32> {
    line.trim_end().strip_prefix("n=")?.parse().ok()
}

/// The number that the program has found on its disk.
fn found(text: &str) -> Option<u32> {
    let text = program_output(text);
    let (_, rest) = text.split_once("found ")?;
    let (line, _) = rest.split_once('\n')?;
    number(line)
}

struct Guest(Running);

impl Guest {
    /// Returns when the vCPUs run, because the VM cannot be saved before.
    #[track_caller]
    fn running(running: Running) -> Self {
        let start = Instant::now();
        while running.handle.state() != VmState::Running {
            let result = running.handle.result();
            assert!(result.is_none(), "{result:?}");
            assert!(start.elapsed() < TIMEOUT, "the VM does not run");
            thread::sleep(Duration::from_micros(100));
        }
        Self(running)
    }

    /// Waits until the program has counted after so many starts of Linux. Returns all output.
    #[track_caller]
    fn wait_until_it_counts(&self, starts: usize) -> String {
        self.0
            .wait_until(&format!("work in start {starts}"), |output| {
                output.matches(LINUX).count() >= starts
                    && counted(output.rsplit(LINUX).next().unwrap()).len() >= 3
            });
        self.0.output.text()
    }

    /// Saves the VM and ends it. Returns the data and all that this guest has printed.
    #[track_caller]
    fn save(self) -> (Saved, String) {
        let (state, ram) = (memory_file(), memory_file());
        let files = SaveFiles {
            state: &state,
            ram: &ram,
        };
        let result = self.0.handle.save(&files, TIMEOUT, &|| false);
        let output = self.0.output.text();
        assert!(result.is_ok(), "{result:?}:\n{output}");
        self.end();
        let state = SavedState::read_from_file(&state).unwrap();
        (Saved { state, ram }, output)
    }

    /// The BARs were assigned once, so no event may be about them.
    #[track_caller]
    fn end(self) {
        let mut machine = self.0.end();
        // The next VM needs the disks.
        machine.wait_until_unused(TIMEOUT).unwrap();
    }
}

/// Resets the VM while it writes to a disk. Everything that Linux has flushed is there at the next
/// start.
fn reset_often(has_firmware: bool, vcpus: u32, ram: u64, count: usize) {
    reset_vm_often(&Vm::new(has_firmware, vcpus, ram), count);
}

fn reset_vm_often(vm: &Vm, count: usize) {
    let guest = vm.start();
    let mut last = guest.wait_until_it_counts(1);
    vm.check_boot(&last);
    let begin = Instant::now();
    for i in 1..=count {
        guest.0.handle.reset().unwrap();
        // From here on, this is the output of the last VM and then that of the next.
        let text = guest.wait_until_it_counts(2);
        let next = text.rfind(LINUX).unwrap();
        last.clear();
        last.push_str(&text[..next]);
        let done = *counted(&last).last().unwrap();
        let there = found(&text[next..]).unwrap();
        // Linux can have more numbers in its buffer for the console.
        assert!(there >= done, "{i}: {done} {there}");
        vm.check_boot(&text[next..]);
        guest.0.output.forget_before_last(LINUX);
    }
    println!("{count} resets in {:?}", begin.elapsed());
    assert_eq!(guest.0.handle.reset_statistics().count, count as u64);
    guest.end();
}

#[test]
fn linux_boots_and_restarts_without_firmware() {
    let _alone = alone();
    reset_often(false, 2, 256 * MIB, 3);
}

#[test]
fn linux_boots_and_restarts_with_firmware() {
    let _alone = alone();
    reset_often(true, 2, 256 * MIB, 3);
}

/// There is RAM above 4 GiB, and the windows are elsewhere.
#[test]
fn linux_boots_and_restarts_with_more_ram() {
    let _alone = alone();
    reset_often(false, 4, 5 << 30, 1);
    reset_often(true, 4, 5 << 30, 1);
}

#[test]
#[ignore = "takes half an hour"]
fn linux_restarts_1000_times_without_firmware() {
    let _alone = alone();
    reset_often(false, 2, 256 * MIB, 1000);
}

#[test]
#[ignore = "takes half an hour"]
fn linux_restarts_1000_times_with_firmware() {
    let _alone = alone();
    reset_often(true, 2, 256 * MIB, 1000);
}

/// Saves and restores the VM so many times while it writes to a disk, and resets it each time. The
/// program goes on after the last number.
fn restore_and_reset(has_firmware: bool, vcpus: u32, ram: u64, count: usize) {
    restore_and_reset_vm(&Vm::new(has_firmware, vcpus, ram), count);
}

fn restore_and_reset_vm(vm: &Vm, count: usize) {
    let guest = vm.start();
    guest.wait_until_it_counts(1);
    let (mut saved, mut before) = guest.save();
    let configuration = &saved.state.contents.configuration;
    let devices: Vec<_> = configuration
        .devices
        .iter()
        .map(|d| (d.slot, d.kind))
        .collect();
    let behind = |port, function| (PciSlot::behind_port(port, function), DeviceKind::VirtioDisk);
    let mut expected = vec![
        (PORTS[0].into(), DeviceKind::RootPort),
        behind(PORTS[0], 0),
        behind(PORTS[0], 1),
    ];
    if vm.has_hotplug {
        let [with_device, empty] = HOTPLUG_PORTS;
        expected.extend([
            (with_device.into(), DeviceKind::HotplugPort),
            behind(with_device, 0),
            (empty.into(), DeviceKind::HotplugPort),
        ]);
    } else {
        expected.extend([(PORTS[1].into(), DeviceKind::RootPort), behind(PORTS[1], 0)]);
    }
    assert_eq!(devices, expected);
    for i in 0..count {
        let guest = vm.restore(&saved);
        guest
            .0
            .wait_until("more numbers", |output| counted(output).len() >= 3);
        // A line can be divided between two VMs.
        let whole = before.clone() + &guest.0.output.text();
        let start = whole.rfind(LINUX).unwrap();
        let numbers = counted(&whole[start..]);
        let first = found(&whole[start..]).unwrap();
        let expected: Vec<_> = (first + 1..).take(numbers.len()).collect();
        assert_eq!(numbers, expected, "{i}: {whole}");
        guest.0.handle.reset().unwrap();
        let text = guest.wait_until_it_counts(1);
        vm.check_boot(&text[text.rfind(LINUX).unwrap()..]);
        (saved, before) = guest.save();
    }
}

#[test]
fn linux_continues_without_firmware() {
    let _alone = alone();
    restore_and_reset(false, 2, 256 * MIB, 2);
}

#[test]
fn linux_continues_with_firmware() {
    let _alone = alone();
    restore_and_reset(true, 2, 256 * MIB, 2);
}

#[test]
#[ignore = "takes minutes"]
fn linux_continues_50_times() {
    let _alone = alone();
    for has_firmware in [false, true] {
        for (vcpus, ram, count) in [(1, 256 * MIB, 9), (4, 5 << 30, 8), (16, 3 << 30, 8)] {
            restore_and_reset(has_firmware, vcpus, ram, count);
        }
    }
}

/// Saves and restores the VM again and again while the firmware and Linux look for the devices, give
/// them addresses and start to use them.
fn move_during_the_start(vm: &Vm, step: Duration) -> usize {
    let has_firmware = vm.has_firmware;
    let mut guest = vm.start();
    let mut output = String::new();
    let mut moves = 0;
    let start = Instant::now();
    while counted(&output).len() < 3 {
        // Not a multiple of anything that the guest does. The firmware reads the kernel with a few
        // requests, and one VM must be able to finish each.
        let part = [100, 37, 61, 83, 19, 71, 400][moves % 7];
        thread::sleep(step * part / 100 * (1 + moves as u32 / 200));
        let (saved, new) = guest.save();
        output.push_str(&new);
        moves += 1;
        guest = vm.restore(&saved);
        assert!(start.elapsed() < 2 * TIMEOUT, "{moves} moves:\n{output}");
    }
    guest.end();
    assert_eq!(output.matches(LINUX).count(), 1, "{output}");
    vm.check_boot(&output[output.rfind(LINUX).unwrap()..]);
    println!("firmware {has_firmware}, {step:?}: {moves} moves");
    moves
}

#[test]
fn a_vm_can_be_moved_during_its_start() {
    let _alone = alone();
    let vm = |has_firmware| Vm::new(has_firmware, 2, 256 * MIB);
    assert!(move_during_the_start(&vm(false), Duration::from_millis(100)) > 5);
    assert!(move_during_the_start(&vm(true), Duration::from_millis(200)) > 5);
}

#[test]
#[ignore = "takes minutes"]
fn a_vm_can_be_moved_often_during_its_start() {
    let _alone = alone();
    for step in [5, 11, 20, 37] {
        for has_firmware in [false, true] {
            let vm = || Vm::new(has_firmware, 2, 256 * MIB);
            move_during_the_start(&vm(), Duration::from_millis(step));
            move_during_the_start(&vm().with_hotplug(), Duration::from_millis(step));
        }
    }
}

/// Linux finds the ports for hotplug, with and without a device behind them, after each reset and each
/// restore. Nothing comes or goes here.
#[test]
fn linux_finds_ports_for_hotplug() {
    let _alone = alone();
    for (has_firmware, ram) in [
        (false, 256 * MIB),
        (true, 256 * MIB),
        (false, 5 << 30),
        (true, 5 << 30),
    ] {
        let vm = || Vm::new(has_firmware, 2, ram).with_hotplug();
        reset_vm_often(&vm(), 1);
        restore_and_reset_vm(&vm(), 1);
    }
}

/// The addresses for devices that come later are refused before the VM starts, if there are too few. The
/// tests in `src/firmware/tests/bars.rs` do the same with firmware.
#[test]
fn ports_for_hotplug_need_room() {
    let start = |ports: u8| {
        let kernel = Kernel {
            image: kernel(),
            initramfs: Vec::new(),
            command_line: COMMAND_LINE.into(),
        };
        let boot = BootSource::Kernel(kernel);
        let topology = Topology::one_package(1);
        let mut config = Config::new(topology, 256 * MIB, boot, Duration::ZERO);
        config.add_devices = Box::new(move |_, root, _| {
            // All but 4 MiB of the 512 MiB below 4 GiB.
            for (slot, size) in (1..).zip([256, 128, 64, 32, 16, 8, 4]) {
                let kind = BarKind::Memory32;
                let mut space = ConfigSpace::new(&Identity::default());
                let size = size * MIB;
                space.add_bar(0, Bar { kind, size });
                root.add(slot, std::sync::Arc::new(Mutex::new(space)))?;
            }
            for port in 0..ports {
                root.add_hotplug_port(30 - port, vec![])?;
            }
            Ok(())
        });
        Machine::new(Host::open().unwrap(), config).map(|_| ())
    };
    start(2).unwrap();
    let error = start(3).unwrap_err();
    let MachineError::Bars(error) = &error else {
        panic!("{error}");
    };
    assert!(error.is_for_hotplug, "{error}");
    assert_eq!(error.missing, (2 * MIB).into());
}
