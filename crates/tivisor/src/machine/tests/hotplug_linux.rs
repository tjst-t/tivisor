//! Linux finds devices that come while it runs, and gives them back (S-H1, S-H3). It runs the ACPI code
//! for the ports, with the restrictions of the commands. These are for the whole process, so each test runs
//! in one of its own ([`alone`]).
//!
//! The initramfs has the static BusyBox of the host, `busybox-static` on Debian and Ubuntu. For a kernel
//! that `TIVISOR_TEST_KERNEL` names, `TIVISOR_TEST_MODULES` can name a directory with the drivers that
//! are not in it: those of virtio-blk and virtio-net, and ext4. They are loaded in the order of their names.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::net::TcpListener;
use std::os::fd::OwnedFd;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::Path;
use std::sync::Weak;
use std::sync::atomic::{AtomicU32, Ordering::SeqCst};

use super::pause::wait_until;
use super::port_devices::{LONG, Steps};
use super::restore::memory_file;
use super::*;
use crate::clock::GuestTime;
use crate::device_files::DeviceFile;
use crate::directory::Directory;
use crate::firmware::Firmware;
use crate::hotplug::ready_tests::is_locked;
use crate::hotplug::{
    End as ChangeEnd, Flushed, NewDevice, PortDevice, ReadyDevice, Removed, Wanted,
};
use crate::isolation::{Isolation, Uses};
use crate::linux::Kernel;
use crate::machine::HotplugConfig;
use crate::machine::devices::{Phase as JobPhase, Step};
use crate::pci::PciFunction;
use crate::root_port::HotplugPortState;
use crate::save::SaveFiles;
use crate::saved::SavedState;
use crate::serial::SerialInput;
use crate::uefi::{Running, firmware};
use crate::virtio::tests::disk::{DIRECT, FakeHost};
use crate::virtio::tests::net::{MAC, host_tap, unused_nic};
use crate::virtio::{Disk, DiskOptions, Nic, NicOptions, OffloadLimit, VirtioPci, WriteErrors};
use crate::vmgenid::OnRestore;
use crate::{boot, efi};

const TIMEOUT: Duration = Duration::from_secs(120);
/// The slots of the ports, and the buses behind them. The last bit of the registers is not among them.
const PORTS: [(u8, u8); 2] = [(29, 1), (30, 2)];
/// Where the disk with the kernel is, for firmware.
const BOOT_DISK: u8 = 4;
const SECTOR: u64 = 512;
const READY: &str = "Run /init as init process";

/// The first program. It runs the commands from the serial port.
const INIT: &str = r#"#!/busybox sh
/busybox mkdir -p /bin /dev /proc /sys
/busybox --install -s /bin
mount -t devtmpfs dev /dev
mount -t proc proc /proc
mount -t sysfs sys /sys
for module in /modules-*; do [ ! -e "$module" ] || insmod "$module"; done

# Whatever the driver has made of the device on this bus.
wait_for() {
    while :; do
        for found in /sys/bus/pci/devices/0000:0$1:00.0/virtio*/$2/*; do
            [ ! -e "$found" ] || return 0
        done
        usleep 5000
    done
}
wait_for_disk() {
    wait_for "$1" block
    disk=/dev/${found##*/}
    # The file can be there before Linux can open the disk.
    until head -c 1 "$disk" >/dev/null 2>&1; do usleep 5000; done
}
# Prints the first line of the disk on this bus, and writes the text in its second sector.
use_disk() {
    wait_for_disk "$1"
    head -n 1 "$disk"
    echo "$2" | dd of="$disk" bs=512 seek=1 conv=sync,fsync 2>/dev/null
}
wait_until_gone() {
    while [ -e "/sys/bus/pci/devices/0000:0$1:00.0" ]; do usleep 5000; done
}
stty -echo </dev/ttyS0
# Messages of the kernel would be between the results.
dmesg -n 1
while read -r line <&3; do
    eval "$line"
done 3</dev/ttyS0 >/dev/ttyS0 2>&1
"#;

fn initramfs() -> Option<Vec<u8>> {
    let paths = ["/usr/bin/busybox", "/bin/busybox"];
    let Some(busybox) = paths.iter().find_map(|path| fs::read(path).ok()) else {
        println!("NOT TESTED: this host has no busybox");
        return None;
    };
    let mut files = vec![
        (String::from("init"), INIT.as_bytes().to_vec()),
        (String::from("busybox"), busybox),
    ];
    if let Some(modules) = std::env::var_os("TIVISOR_TEST_MODULES") {
        let paths = fs::read_dir(modules).unwrap().map(|e| e.unwrap().path());
        let mut paths: Vec<_> = paths.collect();
        paths.sort();
        for path in paths {
            let name = path.file_name().unwrap().to_str().unwrap();
            files.push((format!("modules-{name}"), fs::read(&path).unwrap()));
        }
    }
    let files: Vec<_> = files.iter().map(|(n, c)| (n.as_str(), &c[..])).collect();
    Some(boot::cpio_files(&files))
}

fn with_37_bits(cpuid: &mut kvm_bindings::CpuId) {
    for leaf in cpuid.as_mut_slice() {
        if leaf.function == 0x8000_0008 {
            // Both widths.
            leaf.eax = leaf.eax & 0xff00_ff00 | 37;
        }
    }
}

/// Runs a test of this module in a process of its own.
#[track_caller]
fn alone(test: &str, run: impl FnOnce()) {
    crate::isolation::tests::alone(module_path!(), test, run);
}

/// The host as the commands use it, on the thread that will run the machine.
fn host(has_37_bits: bool, restore: bool, new_disks: bool) -> Host {
    let uses = Uses {
        disks: true,
        nics: true,
        restore,
        new_disks,
        ..Uses::default()
    };
    host_with(&uses, has_37_bits)
}

fn host_with(uses: &Uses<'_>, has_37_bits: bool) -> Host {
    let isolation = Isolation::begin(uses).unwrap();
    let mut host = Host::open().unwrap();
    if has_37_bits {
        host.change_cpuid(with_37_bits);
    }
    isolation.restrict(&mut host).unwrap();
    host
}

enum FirstDevice {
    Disk(Disk),
    Nic(Nic),
}

impl FirstDevice {
    fn connect(&self, vm: &Vm) -> io::Result<Arc<VirtioPci>> {
        match self {
            Self::Disk(disk) => VirtioPci::disk_behind_port(vm, disk),
            Self::Nic(nic) => VirtioPci::nic_behind_port(vm, nic),
        }
    }
}

/// What the devices behind the ports are at the start of each VM.
type AtStart = Vec<(u8, FirstDevice)>;
/// As long as a removed disk is there, its file is open and its port in use.
type SharedAtStart = Arc<Mutex<AtStart>>;

struct Linux {
    running: Running,
    input: SerialInput,
    at_start: SharedAtStart,
    commands: AtomicU32,
    is_uefi: bool,
    has_37_bits: bool,
    files: Directory,
    initramfs: Vec<u8>,
}

struct Saved {
    state: SavedState,
    ram: File,
}

impl Linux {
    fn new(is_uefi: bool, has_37_bits: bool, at_start: AtStart) -> Option<Self> {
        let linux = Self::begin(is_uefi, has_37_bits, at_start, None)?;
        linux.wait_until_ready(1);
        Some(linux)
    }

    /// The table of the machine has the ports and their devices.
    fn with_table(is_uefi: bool, hotplug: HotplugConfig) -> Option<Self> {
        let linux = Self::begin(is_uefi, false, Vec::new(), Some(hotplug))?;
        linux.wait_until_ready(1);
        Some(linux)
    }

    /// Linux may not be ready yet.
    fn begin(
        is_uefi: bool,
        has_37_bits: bool,
        at_start: AtStart,
        hotplug: Option<HotplugConfig>,
    ) -> Option<Self> {
        const COMMAND_LINE: &str = "console=ttyS0 panic=-1";
        let initramfs = initramfs()?;
        // The directory for temporary files can be on a file system without direct I/O.
        let files = Directory::new_in(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../.tmp")
                .as_path(),
        );
        let source = if is_uefi {
            let path = files.0.join("boot");
            efi::create_linux_disk(&path, &boot::kernel(), &initramfs, COMMAND_LINE);
            let mut firmware = Firmware::new(firmware());
            firmware.boot_order = vec![BOOT_DISK.into()];
            BootSource::Firmware(firmware)
        } else {
            BootSource::Kernel(Kernel {
                image: boot::kernel(),
                initramfs: initramfs.clone(),
                command_line: COMMAND_LINE.into(),
            })
        };
        let at_start = Arc::new(Mutex::new(at_start));
        let has_table = hotplug.is_some();
        let (config, input) = Self::config(source, is_uefi, &files, &at_start, hotplug);
        let running = Running::new(config, move |config| {
            Machine::new(host(has_37_bits, false, has_table), config)
                .unwrap_or_else(|e| panic!("{e}"))
        });
        Some(Self {
            running,
            input,
            at_start,
            commands: AtomicU32::new(0),
            is_uefi,
            has_37_bits,
            files,
            initramfs,
        })
    }

    fn config(
        boot: BootSource,
        is_uefi: bool,
        files: &Directory,
        at_start: &SharedAtStart,
        hotplug: Option<HotplugConfig>,
    ) -> (Config, SerialInput) {
        let mut config = Config::new(Topology::one_package(2), 256 << 20, boot, Duration::ZERO);
        config.ram_allocation = RamAllocation::OnDemand;
        let input = SerialInput::new();
        config.serial_input = input.clone();
        let boot = is_uefi.then(|| open(&files.0.join("boot")));
        let at_start = Arc::clone(at_start);
        let has_table = hotplug.is_some();
        config.hotplug = hotplug.unwrap_or_default();
        config.add_devices = Box::new(move |vm, root, _| {
            if let Some(disk) = &boot {
                root.add(BOOT_DISK, VirtioPci::disk(vm, disk)?)?;
            }
            if has_table {
                return Ok(());
            }
            let at_start = at_start.lock().unwrap();
            for (port, _) in PORTS {
                let first = at_start.iter().filter(|(p, _)| *p == port);
                let devices = first.map(|(_, device)| {
                    let device = device.connect(vm)?;
                    Ok::<_, io::Error>(device as Arc<dyn PciFunction>)
                });
                root.add_hotplug_port(port, devices.collect::<Result<_, _>>()?)?;
            }
            Ok(())
        });
        (config, input)
    }

    /// Ends this VM and continues from the state in another one, which has these devices.
    fn restore(self, saved: Saved, at_start: AtStart) -> Self {
        self.running.end();
        let source = match self.is_uefi {
            true => BootSource::SavedFirmware { variables: None },
            false => BootSource::Kernel(Kernel {
                image: boot::kernel(),
                initramfs: self.initramfs.clone(),
                command_line: b"console=ttyS0 panic=-1".to_vec(),
            }),
        };
        let at_start = Arc::new(Mutex::new(at_start));
        let (config, input) = Self::config(source, self.is_uefi, &self.files, &at_start, None);
        let has_37_bits = self.has_37_bits;
        let running = Running::new(config, move |config| {
            let saved = SavedVm {
                state: saved.state,
                ram: &saved.ram,
                generation_id: OnRestore::New,
                waits: false,
                time: GuestTime::Saved,
            };
            Machine::restore(host(has_37_bits, true, false), config, saved, &|| false)
                .unwrap_or_else(|e| panic!("{e}"))
        });
        Self {
            running,
            input,
            at_start,
            commands: self.commands,
            is_uefi: self.is_uefi,
            has_37_bits: self.has_37_bits,
            files: self.files,
            initramfs: self.initramfs,
        }
    }

    fn save(&self) -> Saved {
        let [state, ram] = [(); 2].map(|()| memory_file());
        let files = SaveFiles {
            state: &state,
            ram: &ram,
        };
        let handle = &self.running.handle;
        handle.save(&files, TIMEOUT, &|| false).unwrap();
        let state = SavedState::read_from_file(&state).unwrap();
        Saved { state, ram }
    }

    /// Waits until the output says so many times that the program runs.
    #[track_caller]
    fn wait_until_ready(&self, count: usize) {
        self.running.wait_for(READY, count);
        self.run("true");
    }

    #[track_caller]
    fn reset(&self) {
        // This repeats all messages of the last start.
        self.check();
        let count = self.running.output.text().matches(READY).count();
        self.running.handle.reset().unwrap();
        self.wait_until_ready(count + 1);
    }

    /// Runs a command and returns its output.
    #[track_caller]
    fn run(&self, command: &str) -> String {
        let number = self.commands.fetch_add(1, SeqCst);
        // The quotes make the line itself another text, if the terminal shows it.
        let line = format!("echo BEGIN''{number}; {command}; echo END''{number}\n");
        let mut left = line.as_bytes();
        wait_until("the guest has the command", || {
            left = &left[self.input.send(left)..];
            left.is_empty()
        });
        let (begin, end) = (format!("BEGIN{number}"), format!("END{number}"));
        self.running.wait_for(&end, 1);
        let text = self.running.output.text();
        let (_, text) = text.split_once(&begin).expect(&text);
        let (text, _) = text.split_once(&end).unwrap();
        text.replace('\r', "")
    }

    /// Looks at the VM of now.
    fn with_vm<T>(&self, look: impl FnOnce(&Vm, &PciRoot) -> T) -> T {
        let handle = &self.running.handle;
        wait_until("there is a VM", || handle.has_started());
        let source = match &handle.0.lock().phase {
            Phase::Running { source, .. } => Arc::clone(source),
            _ => panic!("there is no VM"),
        };
        let root = source.devices.root().unwrap().unwrap();
        look(&source.vm, &root)
    }

    /// What is behind the port now.
    #[track_caller]
    fn device(&self, port: u8) -> Weak<dyn PciFunction> {
        let slot = PciSlot::behind_port(port, 0);
        self.with_vm(|_, root| {
            let list = root.list();
            let mut functions = list.functions();
            let (_, device) = functions.find(|(s, _)| *s == slot).expect("it is there");
            Arc::downgrade(device)
        })
    }

    fn state(&self, port: u8) -> HotplugPortState {
        self.with_vm(|_, root| root.hotplug().port_state(port))
    }

    fn add(&self, port: u8, create: impl FnOnce(&Vm) -> Arc<VirtioPci>) -> Weak<VirtioPci> {
        let device = self.with_vm(|vm, _| create(vm));
        let weak = Arc::downgrade(&device);
        let handle = &self.running.handle;
        let boot = handle.status().boot;
        let result = handle.change_device(port, Wanted::Add(vec![device]), boot);
        let result = result.unwrap().recv_timeout(TIMEOUT).unwrap();
        assert!(matches!(result, ChangeEnd::Added), "{result:?}");
        weak
    }

    fn add_disk(&self, port: u8, disk: &TestDisk) -> Weak<VirtioPci> {
        self.add(port, |vm| {
            VirtioPci::disk_behind_port(vm, &disk.open()).unwrap()
        })
    }

    /// The host takes the file of the device back, whatever Linux does with the device. When this returns,
    /// nobody has the file any more, and Linux is asked for the device.
    #[track_caller]
    fn detach(&self, port: u8) {
        self.at_start.lock().unwrap().retain(|(p, _)| *p != port);
        let handle = &self.running.handle;
        let boot = handle.status().boot;
        let result = handle.change_device(port, Wanted::Detach(TIMEOUT), boot);
        let result = result.unwrap().recv_timeout(TIMEOUT).unwrap();
        assert!(matches!(result, ChangeEnd::Detached(_)), "{result:?}");
    }

    /// A new disk with this name.
    fn disk(&self, name: &str) -> TestDisk {
        let path = self.files.0.join(name);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        file.set_len(1 << 20).unwrap();
        file.write_all_at(format!("{name}\n").as_bytes(), 0)
            .unwrap();
        TestDisk {
            name: name.into(),
            file,
            path,
            opened: Mutex::default(),
        }
    }

    /// Linux finds this disk on the bus, reads and writes it.
    #[track_caller]
    fn use_disk(&self, bus: u8, disk: &TestDisk) {
        let text = format!("from the guest to {}", disk.name);
        let found = self.run(&format!("use_disk {bus} \"{text}\""));
        assert_eq!(found.trim(), disk.name);
        let mut content = vec![0; text.len()];
        disk.file.read_exact_at(&mut content, SECTOR).unwrap();
        assert_eq!(String::from_utf8_lossy(&content), text);
        // Linux has turned the notification off, and nothing else is left.
        assert!(!self.state(slot(bus)).check_pending);
    }

    /// Asks Linux to give the device back, and waits until the VMM has nothing of it any more.
    #[track_caller]
    fn ask_for_device(&self, port: u8) {
        assert!(self.with_vm(|_, root| root.hotplug().ask_for_device(port)));
    }

    /// The next VM does not get what was behind the port, and its file is closed.
    #[track_caller]
    fn wait_until_closed(&self, port: u8) {
        self.at_start.lock().unwrap().retain(|(p, _)| *p != port);
        wait_until("the file of the device is closed", || {
            let state = self.running.handle.0.lock();
            state.changes.running().all(|(p, _)| p != port)
        });
    }

    #[track_caller]
    fn wait_until_gone<T: ?Sized>(&self, port: u8, device: &Weak<T>) {
        wait_until("the guest has given the device back", || {
            device.strong_count() == 0
        });
        self.wait_until_closed(port);
        self.run(&format!("wait_until_gone {}", bus(port)));
        let expected = HotplugPortState {
            guest_was_ready: true,
            ..HotplugPortState::default()
        };
        assert_eq!(self.state(port), expected);
    }

    /// Linux has found no problem until now.
    #[track_caller]
    fn check(&self) {
        let text = self.running.output.text() + &self.run("dmesg");
        if self.is_uefi {
            boot::has_no_problems_with_firmware(&text);
        } else {
            boot::has_no_problems(&text);
        }
    }

    /// When this returns, nothing of the devices is left.
    ///
    /// The end of a VM does not wait for the threads that do the I/O of its disks (D-37). They keep the
    /// file of their disk until they end, which can be a moment later. Whoever wants to use the disk for
    /// something else waits with [`Machine::wait_until_unused`], so this does too. It fails if one of them
    /// does not end.
    #[track_caller]
    fn end(self) {
        self.check();
        let mut machine = self.running.end();
        machine.wait_until_unused(TIMEOUT).unwrap();
    }
}

fn bus(port: u8) -> u8 {
    PORTS.iter().find(|(p, _)| *p == port).unwrap().1
}

fn slot(bus: u8) -> u8 {
    PORTS.iter().find(|(_, b)| *b == bus).unwrap().0
}

struct TestDisk {
    name: String,
    file: File,
    path: std::path::PathBuf,
    /// What was opened last.
    opened: Mutex<Weak<DeviceFile>>,
}

impl TestDisk {
    fn open(&self) -> Disk {
        let disk = open(&self.path);
        *self.opened.lock().unwrap() = disk.file_for_test();
        disk
    }

    fn first(&self) -> FirstDevice {
        FirstDevice::Disk(self.open())
    }
}

fn open(path: &Path) -> Disk {
    let mut options = OpenOptions::new();
    let file = options
        .read(true)
        .write(true)
        .custom_flags(libc::O_DIRECT)
        .open(path);
    Disk::new(file.unwrap().into(), DiskOptions::default()).unwrap()
}

/// Devices come and go behind both ports, because the operator asks and because a user of the guest does
/// it. Each new one works.
fn devices_come_and_go(is_uefi: bool, has_37_bits: bool) {
    let Some(linux) = Linux::new(is_uefi, has_37_bits, Vec::new()) else {
        return;
    };
    let mut number = 0;
    let mut new_disk = || {
        number += 1;
        linux.disk(&format!("disk-{number}"))
    };
    for (port, bus) in [PORTS[1], PORTS[0], PORTS[1]] {
        let disk = new_disk();
        let device = linux.add_disk(port, &disk);
        linux.use_disk(bus, &disk);
        linux.ask_for_device(port);
        linux.wait_until_gone(port, &device);
    }
    // Both at the same time.
    let disks = [new_disk(), new_disk()];
    let devices = [0, 1].map(|i| linux.add_disk(PORTS[i].0, &disks[i]));
    for i in [0, 1] {
        linux.use_disk(PORTS[i].1, &disks[i]);
    }
    for (port, _) in PORTS {
        linux.ask_for_device(port);
    }
    for i in [0, 1] {
        linux.wait_until_gone(PORTS[i].0, &devices[i]);
    }

    // Nobody has asked for this.
    let (port, bus) = PORTS[1];
    let disk = new_disk();
    let device = linux.add_disk(port, &disk);
    linux.use_disk(bus, &disk);
    linux.run(&format!("echo 0 >/sys/bus/pci/slots/{port}/power"));
    linux.wait_until_gone(port, &device);

    let nic = unused_nic();
    let device = linux.add(port, |vm| VirtioPci::nic_behind_port(vm, &nic).unwrap());
    let found = linux.run(&format!("wait_for {bus} net; cat $found/address"));
    let mac = MAC.map(|byte| format!("{byte:02x}")).join(":");
    assert_eq!(found.trim(), mac);
    linux.run("ip link set ${found##*/} up");
    drop(nic);
    linux.ask_for_device(port);
    linux.wait_until_gone(port, &device);
    linux.end();
}

#[test]
fn devices_come_and_go_with_direct_boot() {
    alone("devices_come_and_go_with_direct_boot", || {
        devices_come_and_go(false, false);
    });
}

#[test]
fn devices_come_and_go_with_firmware() {
    alone("devices_come_and_go_with_firmware", || {
        devices_come_and_go(true, false);
    });
}

/// S-W2: with so few bits, the ports have no addresses above 4 GiB, where the BAR of a virtio device
/// would be.
#[test]
fn devices_come_and_go_with_37_address_bits() {
    alone("devices_come_and_go_with_37_address_bits", || {
        devices_come_and_go(false, true);
        devices_come_and_go(true, true);
    });
}

/// The operator does not wait until Linux has stopped to use a device. Linux gets errors, gives the device
/// back, and uses the next one behind the same port. The first VM, the next one after a reset, and one that
/// was restored are made in different ways, but this is the same in all of them. The last two have the
/// devices from their beginning.
fn devices_are_detached_while_linux_uses_them(is_uefi: bool) {
    let Some(linux) = Linux::new(is_uefi, false, Vec::new()) else {
        return;
    };
    let [(nic_port, _), (disk_port, _)] = PORTS;
    let nic = || {
        let nic = unused_nic();
        let tap = nic.file_for_test();
        (nic, tap)
    };
    let add = |linux: &Linux, disk: &TestDisk, nic: Nic| {
        linux.add_disk(disk_port, disk);
        linux.add(nic_port, |vm| VirtioPci::nic_behind_port(vm, &nic).unwrap());
    };
    let first = |disk: &TestDisk, nic: Nic| {
        vec![(nic_port, FirstDevice::Nic(nic)), (disk_port, disk.first())]
    };
    println!("a new VM");
    let disk = linux.disk("new");
    let (new, tap) = nic();
    add(&linux, &disk, new);
    detach_used_devices(&linux, &disk, &tap);

    println!("after a reset");
    let disk = linux.disk("reset");
    let (new, tap) = nic();
    *linux.at_start.lock().unwrap() = first(&disk, new);
    linux.reset();
    detach_used_devices(&linux, &disk, &tap);

    println!("after a restore");
    let disk = linux.disk("restored");
    add(&linux, &disk, nic().0);
    let (_, bus) = PORTS[1];
    linux.use_disk(bus, &disk);
    linux.run(&format!("wait_for {} net", PORTS[0].1));
    let saved = linux.save();
    let (new, tap) = nic();
    let linux = linux.restore(saved, first(&disk, new));
    detach_used_devices(&linux, &disk, &tap);
    linux.end();
}

/// Behind the ports are an interface and this disk.
fn detach_used_devices(linux: &Linux, disk: &TestDisk, tap: &Weak<DeviceFile>) {
    linux.run("rm -f /ended /result");
    let (port, bus) = PORTS[1];
    // A program writes to a file system all the time.
    let device = linux.device(port);
    linux.use_disk(bus, disk);
    let mounted = linux.run(
        "mke2fs $disk >/dev/null; mkdir -p /mnt; if mount $disk /mnt; then \
         { while echo text >/mnt/file && sync -d /mnt/file; do :; done 2>/dev/null; echo ENDED >/ended; } & \
         until [ -s /mnt/file ]; do usleep 5000; done; echo yes; fi",
    );
    assert_eq!(mounted.trim(), "yes");
    linux.detach(port);
    let file = disk.opened.lock().unwrap().clone();
    assert_eq!(file.strong_count(), 0, "the file is open");
    linux.wait_until_gone(port, &device);
    let ended = linux.run("until [ -e /ended ]; do usleep 5000; done; cat /ended");
    assert_eq!(ended.trim(), "ENDED");
    linux.run("umount -l /mnt");
    let next = linux.disk(&format!("{}-next", disk.name));
    let device = linux.add_disk(port, &next);
    linux.use_disk(bus, &next);
    linux.ask_for_device(port);
    linux.wait_until_gone(port, &device);

    // An interface that is up.
    let (nic_port, nic_bus) = PORTS[0];
    let device = linux.device(nic_port);
    linux.run(&format!(
        "wait_for {nic_bus} net; ip link set ${{found##*/}} up; ip addr add 192.0.2.1/24 dev ${{found##*/}}"
    ));
    linux.run("{ while ping -c 1 -W 1 192.0.2.2; do :; done >/dev/null 2>&1; } & true");
    linux.detach(nic_port);
    assert_eq!(tap.strong_count(), 0, "the tap is open");
    linux.wait_until_gone(nic_port, &device);

    // The disk pauses the VM, because its writes fail. Nobody has to repair it before.
    let host = FakeHost::new(DIRECT);
    let broken = host.disk(DiskOptions {
        write_errors: WriteErrors::Pause,
        ..DiskOptions::default()
    });
    let file = broken.file_for_test();
    let device = linux.add(port, |vm| VirtioPci::disk_behind_port(vm, &broken).unwrap());
    drop(broken);
    linux.run(&format!("wait_for {bus} block"));
    host.lock().full = true;
    // The VM does not pause before this command ends.
    linux.run(
        "{ usleep 300000; dd if=/dev/zero of=/dev/${found##*/} bs=512 count=1 conv=fsync 2>/dev/null; \
         echo $? >/result; } & true",
    );
    let handle = &linux.running.handle;
    wait_until("the disk pauses the VM", || {
        handle.status().pause_reasons == PauseReasons::DISK_ERROR
    });
    linux.detach(port);
    assert_eq!(file.strong_count(), 0, "the file is open");
    // The VM runs again by itself.
    linux.wait_until_gone(port, &device);
    let result = linux.run("until [ -s /result ]; do usleep 5000; done; cat /result");
    assert_eq!(result.trim(), "1", "the guest does not know that it failed");
    assert!(handle.status().pause_reasons.is_empty());
    assert_eq!(
        handle.failed_writes().removed,
        [PciSlot::behind_port(port, 0)]
    );
    let last = linux.disk(&format!("{}-last", disk.name));
    let device = linux.add_disk(port, &last);
    linux.use_disk(bus, &last);
    linux.ask_for_device(port);
    linux.wait_until_gone(port, &device);
}

#[test]
fn devices_are_detached_while_linux_uses_them_with_direct_boot() {
    alone(
        "devices_are_detached_while_linux_uses_them_with_direct_boot",
        || devices_are_detached_while_linux_uses_them(false),
    );
}

#[test]
fn devices_are_detached_while_linux_uses_them_with_firmware() {
    alone(
        "devices_are_detached_while_linux_uses_them_with_firmware",
        || devices_are_detached_while_linux_uses_them(true),
    );
}

/// A save and a restore between the event and the answer of Linux lose nothing (S-W6). A reset begins
/// anew.
fn a_request_survives_a_move(is_uefi: bool) {
    const EVENT: &str = "/sys/firmware/acpi/interrupts/gpe01";
    let Some(linux) = Linux::new(is_uefi, false, Vec::new()) else {
        return;
    };
    let [(first, first_bus), (second, second_bus)] = PORTS;
    let disks = [linux.disk("first"), linux.disk("second")];
    linux.add_disk(first, &disks[0]);
    linux.use_disk(first_bus, &disks[0]);
    // Linux does not see the event for now.
    linux.run(&format!("echo disable >{EVENT}"));
    linux.ask_for_device(first);
    linux.add_disk(second, &disks[1]);
    let expected = [
        HotplugPortState {
            eject_pending: true,
            is_removing: true,
            guest_was_ready: true,
            ..HotplugPortState::default()
        },
        HotplugPortState {
            check_pending: true,
            guest_was_ready: true,
            ..HotplugPortState::default()
        },
    ];
    let states = |linux: &Linux| [first, second].map(|port| linux.state(port));
    assert_eq!(states(&linux), expected);
    let saved = linux.save();
    let general = saved.state.contents.power.general;
    assert_eq!((general.status, general.enable & 2), (2, 0));

    let at_start = || vec![(first, disks[0].first()), (second, disks[1].first())];
    let mut linux = linux.restore(saved, at_start());
    assert_eq!(states(&linux), expected);
    linux.run(&format!("echo enable >{EVENT}"));
    linux.use_disk(second_bus, &disks[1]);
    linux.run(&format!("wait_until_gone {first_bus}"));
    wait_until("the guest has given the device back", || {
        linux.with_vm(|_, root| root.hotplug().port_state(first) == linux.state(second))
    });
    linux.wait_until_closed(first);

    // The device is still away after another move, and both are back after a reset.
    let saved = linux.save();
    linux = linux.restore(saved, vec![(second, disks[1].first())]);
    linux.use_disk(second_bus, &disks[1]);
    let disk = linux.disk("third");
    linux.add_disk(first, &disk);
    linux.use_disk(first_bus, &disk);
    linux.reset();
    linux.use_disk(second_bus, &disks[1]);
    let none = linux.run(&format!(
        "ls /sys/bus/pci/devices | grep -c 0000:0{first_bus}"
    ));
    assert_eq!(none.trim(), "0");
    linux.add_disk(first, &disk);
    linux.use_disk(first_bus, &disk);
    linux.end();
}

#[test]
fn a_request_survives_a_move_with_direct_boot() {
    alone("a_request_survives_a_move_with_direct_boot", || {
        a_request_survives_a_move(false);
    });
}

#[test]
fn a_request_survives_a_move_with_firmware() {
    alone("a_request_survives_a_move_with_firmware", || {
        a_request_survives_a_move(true);
    });
}

/// A device that comes at any time while Linux starts is found at the latest when Linux allows the event.
#[test]
#[ignore = "takes minutes"]
fn a_device_can_come_while_linux_starts() {
    alone("a_device_can_come_while_linux_starts", || {
        for (is_uefi, has_37_bits) in [(false, false), (true, false), (false, true)] {
            for step in 0..30 {
                let time = Duration::from_millis(step * 10);
                println!("UEFI {is_uefi}, 37 bits {has_37_bits}, after {time:?}");
                let Some(linux) = Linux::begin(is_uefi, has_37_bits, Vec::new(), None) else {
                    return;
                };
                // Firmware takes longer until the kernel begins.
                linux.running.wait_for("Command line:", 1);
                thread::sleep(time);
                let disk = linux.disk("early");
                let (port, bus) = PORTS[1];
                let device = linux.add_disk(port, &disk);
                linux.wait_until_ready(1);
                linux.use_disk(bus, &disk);
                linux.ask_for_device(port);
                linux.wait_until_gone(port, &device);
                linux.end();
            }
        }
    });
}

/// The disk that Linux was started from goes for good: the next start does not use its place for another one,
/// even with a system on it, and has the other devices (3.3). This is how the commands will change devices.
#[test]
fn a_new_disk_does_not_become_the_one_to_start_from() {
    alone("a_new_disk_does_not_become_the_one_to_start_from", || {
        let Some(initramfs) = initramfs() else {
            return;
        };
        let files = Directory::new_in(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../.tmp")
                .as_path(),
        );
        let create = |name: &str| {
            let path = files.0.join(name);
            let line = format!("console=ttyS0 panic=-1 from={name}");
            efi::create_linux_disk(&path, &boot::kernel(), &initramfs, &line);
            path
        };
        let [(first, first_bus), (second, _)] = PORTS;
        let paths = ["first", "fixed", "new"].map(create);
        let hotplug = HotplugConfig::default();
        let names = hotplug.names.clone();
        let registered = hotplug.files.clone();
        let device = PortDevice {
            ready: ReadyDevice::from_disk(open(&paths[0]), &registered).unwrap(),
            name: names.add(PciSlot::behind_port(first, 0), "first"),
        };
        let mut firmware = Firmware::new(firmware());
        firmware.boot_order = vec![PciSlot::behind_port(first, 0), BOOT_DISK.into()];
        let boot = BootSource::Firmware(firmware);
        let mut config = Config::new(Topology::one_package(2), 256 << 20, boot, Duration::ZERO);
        config.ram_allocation = RamAllocation::OnDemand;
        let input = SerialInput::new();
        config.serial_input = input.clone();
        config.hotplug = HotplugConfig {
            ports: vec![(first, Some(device)), (second, None)],
            ..hotplug
        };
        let fixed = open(&paths[1]);
        config.add_devices = Box::new(move |vm, root, _| {
            root.add(BOOT_DISK, VirtioPci::disk(vm, &fixed)?)?;
            Ok(())
        });
        let running = Running::new(config, move |config| {
            Machine::new(host(false, false, true), config).unwrap_or_else(|e| panic!("{e}"))
        });
        let linux = Linux {
            running,
            input,
            at_start: Arc::default(),
            commands: AtomicU32::new(0),
            is_uefi: true,
            has_37_bits: false,
            files,
            initramfs,
        };
        linux.wait_until_ready(1);
        let origin = |linux: &Linux| {
            let line = linux.run("cat /proc/cmdline");
            let (_, from) = line.split_once("from=").expect(&line);
            from.split_whitespace().next().unwrap().to_owned()
        };
        assert_eq!(origin(&linux), "first");
        // The place in the order does not go with a reset.
        linux.reset();
        assert_eq!(origin(&linux), "first");
        assert_eq!(registered.len(), 1);

        let handle = linux.running.handle.clone();
        let (listener, steps) = Steps::new();
        handle.remove_device(first, LONG, listener).unwrap();
        steps.expect_phases(&[JobPhase::WaitingForGuest, JobPhase::Destroying]);
        steps.expect_removed();
        linux.run(&format!("wait_until_gone {first_bus}"));
        // The saved data of this VM say why its firmware has one place more than the next one (3.3).
        let leaves_boot_order = |linux: &Linux| {
            let source = match &linux.running.handle.0.lock().phase {
                Phase::Running { source, .. } => Arc::clone(source),
                _ => panic!("there is no VM"),
            };
            let root = source.devices.root().unwrap().unwrap();
            root.hotplug().port_state(first).leaves_boot_order
        };
        assert!(leaves_boot_order(&linux));

        let add = |path: &Path, name: &str| {
            let file = OpenOptions::new().read(true).write(true).open(path);
            let device = NewDevice::Disk {
                file: file.unwrap().into(),
                options: DiskOptions::default(),
            };
            let (listener, steps) = Steps::new();
            let result = handle.add_device(first, device, names.reserve(name), LONG, listener);
            result.map_err(|(e, _)| e).unwrap();
            steps.expect_phases(&[JobPhase::Checking, JobPhase::WaitingForGuest]);
            steps.expect_end(Step::Added);
        };
        add(&paths[2], "new");
        linux.run(&format!("wait_for {first_bus} block"));
        for _ in 0..2 {
            linux.reset();
            assert_eq!(origin(&linux), "fixed");
            assert!(!leaves_boot_order(&linux));
            linux.run(&format!("wait_for {first_bus} block"));
        }
        linux.end();
        assert_eq!(registered.len(), 0);
    });
}

/// As [`devices_are_detached_while_linux_uses_them`], with the devices of the machine and the jobs that an
/// operator has: the file is free when the job says so, Linux gives the rest back, and the next disk works.
fn jobs_take_devices_that_linux_uses(is_uefi: bool) {
    use JobPhase::*;
    let directory = Directory::new_in(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp")
            .as_path(),
    );
    let create = |name: &str| {
        let path = directory.0.join(name);
        let file = File::create_new(&path).unwrap();
        file.set_len(1 << 20).unwrap();
        path
    };
    let [(nic_port, nic_bus), (port, bus)] = PORTS;
    let hotplug = HotplugConfig::default();
    let (names, files) = (hotplug.names.clone(), hotplug.files.clone());
    let first = create("first");
    let nic = unused_nic();
    let tap = nic.file_for_test();
    let device = |port, ready, name: &str| {
        let name = names.add(PciSlot::behind_port(port, 0), name);
        (port, Some(PortDevice { ready, name }))
    };
    let ports = vec![
        device(
            nic_port,
            ReadyDevice::from_nic(nic, false, &files).unwrap(),
            "nic",
        ),
        device(
            port,
            ReadyDevice::from_disk(open(&first), &files).unwrap(),
            "first",
        ),
    ];
    let Some(linux) = Linux::with_table(is_uefi, HotplugConfig { ports, ..hotplug }) else {
        return;
    };
    let handle = linux.running.handle.clone();
    let take = |port: u8, flushed: Flushed| {
        let (listener, steps) = Steps::new();
        handle.detach_device(port, LONG, listener).unwrap();
        steps.expect_phases(&[WaitingForIo, Destroying]);
        steps.expect_end(Step::Removed(Removed {
            flushed,
            lost: Default::default(),
        }));
    };
    let is_free = |port: u8| {
        let slot = PciSlot::behind_port(port, 0);
        names.all().iter().all(|(other, _)| *other != slot)
    };
    let add = |path: &Path, name: &str| {
        let file = File::options().read(true).write(true).open(path);
        let device = NewDevice::Disk {
            file: file.unwrap().into(),
            options: DiskOptions::default(),
        };
        let (listener, steps) = Steps::new();
        let result = handle.add_device(port, device, names.reserve(name), LONG, listener);
        result.map_err(|(e, _)| e).unwrap();
        steps.expect_phases(&[Checking, WaitingForGuest]);
        steps.expect_end(Step::Added);
    };
    let mut path = first;
    // In the first VM, and in one after a reset, with a disk that was added.
    for round in 0..2 {
        println!("round {round}");
        linux.run("rm -f /ended");
        let mounted = linux.run(&format!(
            "wait_for_disk {bus}; mke2fs $disk >/dev/null; mkdir -p /mnt; \
             if mount $disk /mnt; then \
             {{ while echo text >/mnt/file && sync -d /mnt/file; do :; done 2>/dev/null; echo ENDED >/ended; }} & \
             until [ -s /mnt/file ]; do usleep 5000; done; echo yes; fi"
        ));
        assert_eq!(mounted.trim(), "yes");
        take(port, Flushed::Done);
        assert!(!is_locked(File::open(&path).unwrap()));
        let ended = linux.run("until [ -e /ended ]; do usleep 5000; done; cat /ended");
        assert_eq!(ended.trim(), "ENDED");
        linux.run(&format!("wait_until_gone {bus}; umount -l /mnt"));
        wait_until("the port is free", || is_free(port));
        path = create(&format!("next{round}"));
        add(&path, "next");
        let text = linux.run(&format!(
            "wait_for_disk {bus}; echo {round}-works | dd of=$disk conv=fsync 2>/dev/null; head -n 1 $disk"
        ));
        assert_eq!(text.trim(), format!("{round}-works"));
        if round == 0 {
            linux.run(&format!(
                "wait_for {nic_bus} net; ip link set ${{found##*/}} up; \
                 ip addr add 192.0.2.1/24 dev ${{found##*/}}"
            ));
            linux.run("{ while ping -c 1 -W 1 192.0.2.2; do :; done >/dev/null 2>&1; } & true");
            take(nic_port, Flushed::NotNeeded);
            assert_eq!(tap.strong_count(), 0, "the tap is open");
            linux.run(&format!("wait_until_gone {nic_bus}"));
            wait_until("the port is free", || is_free(nic_port));
            linux.reset();
        }
    }
    linux.end();
    assert_eq!(files.len(), 0);
}

#[test]
fn jobs_take_devices_that_linux_uses_with_direct_boot() {
    alone("jobs_take_devices_that_linux_uses_with_direct_boot", || {
        jobs_take_devices_that_linux_uses(false);
    });
}

#[test]
fn jobs_take_devices_that_linux_uses_with_firmware() {
    alone("jobs_take_devices_that_linux_uses_with_firmware", || {
        jobs_take_devices_that_linux_uses(true);
    });
}

/// How much goes to the host and back each time.
const TRAFFIC: u64 = 4 << 20;

/// Sends back what comes, for this many connections.
fn echo(connections: usize) -> thread::JoinHandle<()> {
    let listener = TcpListener::bind("10.0.0.1:5000").expect("use scripts/tap-tests.sh");
    thread::spawn(move || {
        for _ in 0..connections {
            let (stream, _) = listener.accept().unwrap();
            let count = io::copy(&mut io::Read::take(&stream, TRAFFIC), &mut &stream).unwrap();
            assert_eq!(count, TRAFFIC);
            (&stream).flush().unwrap();
        }
    })
}

/// A NIC comes while Linux runs, talks to the host, goes, and the next one has the same tap. It also stays
/// after a reset.
///
/// With the restrictions, nobody in this process can open the tap again. So the test keeps it open, as
/// another process could do that. Without them, it opens the tap after each removal, and the kernel refuses
/// that as long as anybody has it.
fn a_nic_comes_and_goes(test: &str, is_restricted: bool) {
    const CONNECTIONS: usize = 4;
    // This is in the other process, which has no restrictions.
    let is_outside = std::env::var_os("TIVISOR_TEST_ALONE").is_none();
    let server = is_outside.then(|| echo(CONNECTIONS));
    alone(test, || {
        let initramfs = initramfs().expect("this host has no busybox");
        let (port, bus) = PORTS[0];
        let hotplug = HotplugConfig {
            ports: vec![(port, None)],
            ..HotplugConfig::default()
        };
        let (names, files) = (hotplug.names.clone(), hotplug.files.clone());
        let boot = BootSource::Kernel(Kernel {
            image: boot::kernel(),
            initramfs: initramfs.clone(),
            command_line: "console=ttyS0 panic=-1".into(),
        });
        let mut config = Config::new(Topology::one_package(2), 256 << 20, boot, Duration::ZERO);
        config.ram_allocation = RamAllocation::OnDemand;
        let input = SerialInput::new();
        config.serial_input = input.clone();
        config.hotplug = hotplug;
        let kept = is_restricted.then(|| host_tap::open_tap("tap0"));
        let running = Running::new(config, move |config| {
            let host = match is_restricted {
                true => {
                    let uses = Uses {
                        new_nics: true,
                        ..Uses::default()
                    };
                    host_with(&uses, false)
                }
                false => Host::open().unwrap(),
            };
            Machine::new(host, config).unwrap_or_else(|e| panic!("{e}"))
        });
        let linux = Linux {
            running,
            input,
            at_start: Arc::default(),
            commands: AtomicU32::new(0),
            is_uefi: false,
            has_37_bits: false,
            files: Directory::new_in(std::env::current_exe().unwrap().parent().unwrap()),
            initramfs,
        };
        linux.wait_until_ready(1);
        let handle = linux.running.handle.clone();
        let limit = OffloadLimit::new();
        // The next one of the same interface is another one for Linux.
        let add = |last: u8| {
            let tap: OwnedFd = match &kept {
                Some(tap) => tap.try_clone().unwrap(),
                None => host_tap::open_now("tap0").expect("nobody has the tap"),
            };
            let mut mac = MAC;
            mac[5] = last;
            let device = NewDevice::Nic {
                tap,
                options: NicOptions { mac, mtu: 1500 },
                limit: limit.clone(),
            };
            let (listener, steps) = Steps::new();
            let name = names.reserve(format!("nic{last}"));
            let result = handle.add_device(port, device, name, LONG, listener);
            result.map_err(|(e, _)| e).unwrap();
            steps.expect_phases(&[JobPhase::Checking, JobPhase::WaitingForGuest]);
            steps.expect_end(Step::Added);
            let address = linux.run(&format!("wait_for {bus} net; cat $found/address"));
            assert!(
                address.trim().ends_with(&format!(":{last:02x}")),
                "{address}"
            );
        };
        let remove = || {
            let (listener, steps) = Steps::new();
            handle.remove_device(port, LONG, listener).unwrap();
            steps.expect_phases(&[JobPhase::WaitingForGuest, JobPhase::Destroying]);
            steps.expect_end(Step::Removed(Removed {
                flushed: Flushed::NotNeeded,
                lost: Default::default(),
            }));
            assert_eq!(files.len(), 0);
            linux.run(&format!("wait_until_gone {bus}"));
        };
        let exchange = || {
            let output = linux.run(&format!(
                "wait_for {bus} net; ip link set ${{found##*/}} up; \
                 ip addr add 10.0.0.2/24 dev ${{found##*/}}; \
                 head -c {TRAFFIC} /dev/urandom >/sent; nc 10.0.0.1 5000 </sent >/received; \
                 cmp /sent /received && wc -c </received"
            ));
            assert_eq!(output.trim(), TRAFFIC.to_string());
        };
        add(0x21);
        exchange();
        remove();
        add(0x22);
        exchange();
        linux.reset();
        exchange();
        // The host takes the tap while Linux uses it.
        let (listener, steps) = Steps::new();
        handle.detach_device(port, LONG, listener).unwrap();
        steps.expect_phases(&[JobPhase::WaitingForIo, JobPhase::Destroying]);
        steps.expect_end(Step::Removed(Removed {
            flushed: Flushed::NotNeeded,
            lost: Default::default(),
        }));
        assert_eq!(files.len(), 0);
        if !is_restricted {
            drop(host_tap::open_now("tap0").expect("nobody has the tap"));
        }
        linux.run(&format!("wait_until_gone {bus}"));
        wait_until("the port is free", || names.all().is_empty());
        add(0x23);
        exchange();
        remove();
        linux.end();
    });
    if let Some(server) = server {
        server.join().unwrap();
    }
}

#[test]
#[ignore = "run by scripts/tap-tests.sh"]
fn a_nic_with_a_host_tap_comes_and_goes() {
    a_nic_comes_and_goes("a_nic_with_a_host_tap_comes_and_goes", false);
}

#[test]
#[ignore = "run by scripts/tap-tests.sh"]
fn a_nic_with_a_host_tap_comes_and_goes_with_restrictions() {
    a_nic_comes_and_goes(
        "a_nic_with_a_host_tap_comes_and_goes_with_restrictions",
        true,
    );
}
