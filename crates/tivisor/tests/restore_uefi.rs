//! VMs that were started with UEFI firmware continue from saved data, whatever the firmware or Linux
//! is doing. The data also have the firmware for the next reset.

use std::fs::{File, OpenOptions};
use std::os::fd::FromRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use tivisor::address_map::AddressMap;
use tivisor::clock::GuestTime;
use tivisor::firmware::Firmware;
use tivisor::host::Host;
use tivisor::isolation::{Isolation, Uses};
use tivisor::machine::{BootSource, Config, Machine, SavedVm, VmState};
use tivisor::save::SaveFiles;
use tivisor::saved::SavedState;
use tivisor::serial::SerialInput;
use tivisor::topology::Topology;
use tivisor::virtio::{Disk, DiskOptions, VirtioPci};
use tivisor::vm::VmBuilder;
use tivisor::vmgenid::OnRestore;

#[macro_use]
mod common;
#[path = "common/boot.rs"]
mod boot;
#[path = "common/directory.rs"]
mod directory;
#[path = "common/efi.rs"]
mod efi;
#[path = "common/generation.rs"]
mod generation;
#[path = "common/stuck.rs"]
mod stuck;
#[path = "common/uefi.rs"]
mod uefi;
use boot::{READY, has_no_problems_with_firmware, kernel, program_output, reboot_initramfs};
use directory::Directory;
use generation::{RESEEDED, generation_initramfs};
use uefi::{NO_BOOT_OPTION, Running, firmware};

const MIB: u64 = 1 << 20;
const DISK: u8 = 2;
/// Only for something that has gone wrong, also on a busy host.
const TIMEOUT: Duration = Duration::from_secs(600);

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

/// A VM with one disk, which is always the same file.
struct Vm {
    disk: PathBuf,
    vcpus: u32,
    ram: u64,
    _directory: Directory,
}

struct Guest {
    running: Running,
    input: SerialInput,
}

/// The saved VM.
struct Saved {
    state: SavedState,
    ram: File,
}

impl Vm {
    fn new(vcpus: u32, ram: u64, create_disk: impl FnOnce(&Path)) -> Self {
        // The directory for temporary files can be on a file system without direct I/O.
        let directory = Directory::new_in(Path::new(env!("CARGO_TARGET_TMPDIR")));
        let disk = directory.0.join("disk");
        create_disk(&disk);
        Self {
            disk,
            vcpus,
            ram,
            _directory: directory,
        }
    }

    fn with_linux(vcpus: u32, ram: u64, initramfs: &[u8]) -> Self {
        Self::new(vcpus, ram, |path| {
            efi::create_linux_disk(path, &kernel(), initramfs, "console=ttyS0 panic=-1");
        })
    }

    fn config(&self, boot: BootSource) -> (Config, SerialInput) {
        let mut options = OpenOptions::new();
        let options = options.read(true).write(true);
        let file = options.custom_flags(libc::O_DIRECT).open(&self.disk);
        let disk = Disk::new(file.unwrap().into(), DiskOptions::default()).unwrap();
        let topology = Topology::one_package(self.vcpus);
        let mut config = Config::new(topology, self.ram, boot, Duration::ZERO);
        config.add_devices = Box::new(move |vm, root, _| {
            root.add(DISK, VirtioPci::disk(vm, &disk)?)?;
            Ok(())
        });
        let input = SerialInput::new();
        config.serial_input = input.clone();
        (config, input)
    }

    fn start(&self) -> Guest {
        let mut firmware = Firmware::new(firmware());
        firmware.boot_order = vec![DISK.into()];
        let (config, input) = self.config(BootSource::Firmware(firmware));
        let running = Running::new(config, |config| {
            Machine::new(restricted_host(false), config).unwrap_or_else(|e| panic!("{e}"))
        });
        Guest::running(running, input)
    }

    /// Nothing here has the image of the firmware but the saved data.
    fn restore(&self, saved: &Saved) -> Guest {
        let (config, input) = self.config(BootSource::SavedFirmware { variables: None });
        let (state, ram) = (saved.state.clone(), saved.ram.try_clone().unwrap());
        let running = Running::new(config, move |config| {
            let saved = SavedVm {
                state,
                ram: &ram,
                generation_id: OnRestore::New,
                waits: false,
                time: GuestTime::Saved,
            };
            Machine::restore(restricted_host(true), config, saved, &|| false)
                .unwrap_or_else(|e| panic!("{e}"))
        });
        Guest::running(running, input)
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

impl Guest {
    /// Returns when the vCPUs run, because the VM cannot be saved before.
    #[track_caller]
    fn running(running: Running, input: SerialInput) -> Self {
        let start = Instant::now();
        while running.handle.state() != VmState::Running {
            let result = running.handle.result();
            assert!(result.is_none(), "{result:?}");
            assert!(start.elapsed() < TIMEOUT, "the VM does not run");
            thread::sleep(Duration::from_micros(100));
        }
        Self { running, input }
    }

    /// Saves the VM and ends it. Returns the data and all that this guest has printed.
    #[track_caller]
    fn save(self) -> (Saved, String) {
        let (state, ram) = (memory_file(), memory_file());
        let files = SaveFiles {
            state: &state,
            ram: &ram,
        };
        let result = self.running.handle.save(&files, TIMEOUT, &|| false);
        let output = self.running.output.text();
        assert!(result.is_ok(), "{result:?}:\n{output}");
        self.end();
        let state = SavedState::read_from_file(&state).unwrap();
        (Saved { state, ram }, output)
    }

    /// The BARs were assigned once, so no event may be about them.
    #[track_caller]
    fn end(self) {
        let mut machine = self.running.end();
        // The next VM needs the disk.
        machine.wait_until_unused(TIMEOUT).unwrap();
    }

    fn send(&self, byte: u8) {
        let start = Instant::now();
        while self.input.send(&[byte]) == 0 {
            assert!(start.elapsed() < TIMEOUT, "the guest takes nothing");
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[track_caller]
    fn wait_for_program(&self, line: &str, count: usize) {
        self.running
            .wait_until(&format!("{line:?} number {count}"), |output| {
                program_output(output).matches(line).count() >= count
            });
    }
}

/// The variables are only in the RAM. So they are there after a restore, and not after a reset.
#[test]
fn variables_survive_a_save_but_no_reset() {
    let _alone = alone();
    let vm = Vm::new(1, 256 * MIB, |path| {
        efi::create_disk(path, &efi::variable_keeper(), &[]);
    });
    let guest = vm.start();
    guest.running.wait_for(efi::WRITTEN, 1);
    let (mut saved, _) = guest.save();
    for _ in 0..2 {
        let guest = vm.restore(&saved);
        guest.send(b'a');
        guest.running.wait_for(efi::KEPT, 1);
        guest.send(b'a');
        guest.running.wait_for(efi::KEPT, 2);
        // The program fails if the variable exists when it starts.
        guest.running.handle.reset().unwrap();
        guest.running.wait_for(efi::WRITTEN, 1);
        guest.send(b'a');
        guest.running.wait_for(efi::KEPT, 3);
        let output;
        (saved, output) = guest.save();
        assert!(!output.contains('!'), "{output}");
    }
}

/// The firmware waits for a key then, and its timer goes on.
#[test]
fn the_firmware_continues_and_starts_again() {
    let _alone = alone();
    let vm = Vm::new(4, 5 << 30, |path| {
        File::create_new(path).unwrap().set_len(MIB).unwrap();
    });
    let guest = vm.start();
    guest.running.wait_for(NO_BOOT_OPTION, 1);
    let (saved, before) = guest.save();
    let guest = vm.restore(&saved);
    // It shows a menu after a key.
    guest.send(b'\r');
    guest.running.wait_for("Please select boot device", 1);
    guest.running.handle.reset().unwrap();
    guest.running.wait_for(NO_BOOT_OPTION, 1);
    let (_, after) = guest.save();
    // A reset starts as the first one did.
    let end = |text: &str| text.rfind(NO_BOOT_OPTION).unwrap() + NO_BOOT_OPTION.len();
    let (first, second) = (&before[..end(&before)], &after[..end(&after)]);
    assert!(second.ends_with(first), "{after}");
}

/// Linux prints this just before it resets the VM.
const RESTARTS: &str = "reboot: machine restart";

/// Saves and restores the VM again and again while the firmware and the loader work and Linux starts,
/// restarts and starts again. Most of the VMs only run for a moment.
fn move_during_the_start(vcpus: u32, ram: u64, step: Duration) -> usize {
    let vm = Vm::with_linux(vcpus, ram, &reboot_initramfs());
    let mut guest = vm.start();
    let mut output = String::new();
    let mut moves = 0;
    let (mut pause, mut silent) = (Duration::from_secs(1), 0);
    let start = Instant::now();
    // The last line can be divided between two VMs.
    while program_output(&output).matches(READY).count() < 2 {
        // Not a multiple of anything that the guest does. The firmware reads the initramfs with one
        // request, and a restored VM starts with it again. So one VM must be able to finish that.
        let part = match moves % 8 {
            7 => pause,
            i => step * [100, 37, 61, 83, 19, 71, 47][i] / 100,
        };
        thread::sleep(part);
        let (saved, new) = guest.save();
        silent = if new.is_empty() { silent + 1 } else { 0 };
        if silent == 16 {
            // The host is slow.
            (pause, silent) = (pause * 2, 0);
        }
        output.push_str(&new);
        moves += 1;
        guest = vm.restore(&saved);
        assert!(start.elapsed() < 2 * TIMEOUT, "{moves} moves:\n{output}");
    }
    guest.end();
    has_no_problems_with_firmware(&output);
    // The guest restarts again and again, and can have come further than to its second start. Each
    // start must be one that it asked for.
    let restarts = output.matches(RESTARTS).count();
    let starts = output.matches("Linux version").count();
    let expected = restarts.max(2)..=restarts + 1;
    assert!(
        expected.contains(&starts),
        "{starts} starts, {restarts} restarts:\n{output}"
    );
    println!("{vcpus} vCPUs, {} MiB, {step:?}: {moves} moves", ram >> 20);
    moves
}

#[test]
fn a_vm_can_be_moved_at_any_time_during_its_start() {
    let _alone = alone();
    assert!(move_during_the_start(2, 256 * MIB, Duration::from_millis(200)) > 10);
}

#[test]
#[ignore = "takes minutes"]
fn a_vm_can_be_moved_often_during_its_start() {
    let _alone = alone();
    for (vcpus, ram) in [(1, 256 * MIB), (2, 1 << 30), (4, 5 << 30), (16, 3 << 30)] {
        for step in [5, 20, 60] {
            move_during_the_start(vcpus, ram, Duration::from_millis(step));
        }
    }
}

/// Restores Linux and resets it so many times. Each VM comes from the one before.
fn restore_and_reset(vcpus: u32, ram: u64, count: usize) {
    let vm = Vm::with_linux(vcpus, ram, &generation_initramfs());
    let guest = vm.start();
    guest.wait_for_program("TiVisor: ready.\r\n", 1);
    let (mut saved, _) = guest.save();
    for i in 0..count {
        let guest = vm.restore(&saved);
        // The guest continues: it learns that it is a copy, and its program reacts.
        guest.running.wait_for(RESEEDED, 1);
        assert!(guest.running.handle.press_power_button().is_ok());
        guest.wait_for_program("TiVisor: pressed.\r\n", 1);
        let output = guest.running.output.text();
        assert!(!output.contains("Linux version"), "{i}: {output}");
        guest.running.handle.reset().unwrap();
        guest.wait_for_program("TiVisor: ready.\r\n", 1);
        let output;
        (saved, output) = guest.save();
        has_no_problems_with_firmware(&output);
        assert_eq!(output.matches("Linux version").count(), 1, "{i}: {output}");
        assert_eq!(output.matches(RESEEDED).count(), 1, "{i}: {output}");
    }
}

#[test]
fn linux_continues_and_starts_again() {
    let _alone = alone();
    restore_and_reset(2, 256 * MIB, 2);
}

/// After the reset of such a VM, each vCPU runs once before the firmware starts (S-T3). Neither the
/// firmware nor Linux may notice that.
#[test]
fn linux_starts_again_with_another_tsc_frequency() {
    const KHZ: u32 = 2_900_000;
    let _alone = alone();
    let vm = Vm::with_linux(4, 256 * MIB, &generation_initramfs());
    let guest = vm.start();
    guest.wait_for_program("TiVisor: ready.\r\n", 1);
    let (mut saved, _) = guest.save();
    let mut builder = VmBuilder::new(
        &Host::open().unwrap(),
        &AddressMap::direct_boot(2 * MIB, 40).unwrap(),
        Topology::one_package(1),
    )
    .unwrap();
    if let Err(e) = builder.set_tsc_khz(KHZ) {
        eprintln!("NOT TESTED, this host cannot scale the TSC: {e}");
        return;
    }
    let clocks = &mut saved.state.contents.clocks;
    (clocks.tsc_khz, clocks.tsc_was_scaled) = (KHZ, true);
    // The Linux that continues measured another frequency, so what it prints does not matter.
    let guest = vm.restore(&saved);
    for boot in 1..=2 {
        let before = guest.running.output.text().len();
        guest.running.handle.reset().unwrap();
        let ready = "TiVisor: ready.\r\n";
        let new = |output: &str| output.get(before..).unwrap_or_default().to_owned();
        guest
            .running
            .wait_until("the next Linux is ready", |output| {
                program_output(&new(output)).contains(ready)
            });
        let output = new(&guest.running.output.text());
        has_no_problems_with_firmware(&output);
        assert_eq!(
            output.matches("Linux version").count(),
            1,
            "{boot}: {output}"
        );
    }
    guest.end();
}

#[test]
#[ignore = "takes minutes"]
fn linux_continues_and_starts_again_50_times() {
    let _alone = alone();
    for (vcpus, ram, count) in [
        (1, 256 * MIB, 13),
        (2, 1 << 30, 13),
        (4, 5 << 30, 12),
        (16, 3 << 30, 12),
    ] {
        restore_and_reset(vcpus, ram, count);
    }
}

/// A process that is killed if the test fails.
struct Process {
    child: Child,
    output: PathBuf,
    errors: PathBuf,
}

impl Process {
    fn start(mut command: Command, directory: &Path, name: &str) -> Self {
        let [output, errors] =
            ["output", "errors"].map(|kind| directory.join(format!("{name}-{kind}")));
        command.stdin(Stdio::null());
        command.stdout(File::create(&output).unwrap());
        command.stderr(File::create(&errors).unwrap());
        Self {
            child: command.spawn().unwrap(),
            output,
            errors,
        }
    }

    fn texts(&self) -> [String; 2] {
        [&self.output, &self.errors].map(|path| {
            let text = std::fs::read(path).unwrap();
            String::from_utf8_lossy(&text).into_owned()
        })
    }

    #[track_caller]
    fn wait_for(&mut self, line: &str, count: usize) {
        let start = Instant::now();
        loop {
            let [output, errors] = self.texts();
            if program_output(&output).matches(line).count() >= count {
                return;
            }
            let ended = self.child.try_wait().unwrap();
            assert!(ended.is_none(), "{ended:?}: {errors}\n{output}");
            assert!(start.elapsed() < TIMEOUT, "no {line:?}: {errors}\n{output}");
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[track_caller]
    fn wait(mut self) {
        let status = self.child.wait().unwrap();
        let [output, errors] = self.texts();
        assert!(status.success(), "{status}: {errors}\n{output}");
        has_no_problems_with_firmware(&output);
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Only with the commands. The image of the firmware does not exist any more when the VM continues.
#[test]
fn the_commands_need_no_image_after_the_save() {
    let _alone = alone();
    let directory = Directory::new_in(Path::new(env!("CARGO_TARGET_TMPDIR")));
    let sockets = Directory::for_sockets();
    let path = |name: &str| directory.0.join(name);
    let (image, disk, saved) = (path("firmware"), path("disk"), path("saved"));
    std::fs::write(&image, firmware()).unwrap();
    let line = "console=ttyS0 panic=-1";
    efi::create_linux_disk(&disk, &kernel(), &generation_initramfs(), line);
    let tivisor = |arguments: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_tivisor"));
        command.args(arguments);
        command
    };
    let (first, second) = (sockets.0.join("first"), sockets.0.join("second"));
    let ask = |command: &str, socket: &Path, others: &[&str]| {
        let mut command = tivisor(&[command]);
        command.args(others).arg("--api").arg(socket);
        let output = command.output().unwrap();
        assert!(output.status.success(), "{output:?}");
    };

    let mut run = tivisor(&["run", "--cpus=2", "--memory-mib=256", "--firmware"]);
    run.arg(&image).arg("--disk").arg(&disk);
    run.arg("--api").arg(&first);
    let mut run = Process::start(run, &directory.0, "run");
    run.wait_for("TiVisor: ready.\r\n", 1);
    ask("save", &first, &[saved.to_str().unwrap(), "--terminate"]);
    run.wait();
    std::fs::remove_file(&image).unwrap();

    let mut restore = tivisor(&["restore"]);
    restore.arg(&saved).arg("--disk").arg(&disk);
    restore.arg("--api").arg(&second);
    let mut restore = Process::start(restore, &directory.0, "restore");
    restore.wait_for("", 0);
    let start = Instant::now();
    while !restore.texts()[1].contains("restored the saved VM") {
        assert!(start.elapsed() < TIMEOUT, "{:?}", restore.texts());
        restore.wait_for("", 0);
        thread::sleep(Duration::from_millis(10));
    }
    // The message comes shortly before the VM continues. Until then, it is refused or does nothing.
    loop {
        let mut command = tivisor(&["power-button", "--api"]);
        let output = command.arg(&second).output().unwrap();
        if output.status.success() {
            break;
        }
        let errors = String::from_utf8(output.stderr).unwrap();
        let early = [
            "GuestNotReady",
            "NotAllowed: this is not possible while the VM is prepared",
        ];
        let is_early = early.iter().any(|error| errors.contains(error));
        assert!(is_early && start.elapsed() < TIMEOUT, "{errors}");
        thread::sleep(Duration::from_millis(10));
    }
    restore.wait_for("TiVisor: pressed.\r\n", 1);
    assert!(!restore.texts()[0].contains("Linux version"));
    ask("reset", &second, &[]);
    restore.wait_for("TiVisor: ready.\r\n", 1);
    ask("power-button", &second, &[]);
    restore.wait_for("TiVisor: pressed.\r\n", 2);
    ask("terminate", &second, &[]);
    restore.wait();
}
