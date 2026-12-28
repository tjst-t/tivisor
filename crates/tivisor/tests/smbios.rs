//! What Linux finds in the SMBIOS tables, without and with firmware.

use std::arch::x86_64::__cpuid;
use std::collections::BTreeMap;
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

use tivisor::firmware::Firmware;
use tivisor::host::Host;
use tivisor::linux::Kernel;
use tivisor::machine::{BootSource, Config, Machine};
use tivisor::smbios::{SerialNumber, SystemIdentity, Uuid};
use tivisor::topology::Topology;
use tivisor::virtio::{DeviceThread, VirtioPci};

#[macro_use]
mod common;
#[path = "common/boot.rs"]
mod boot;
#[path = "common/directory.rs"]
mod directory;
#[path = "common/efi.rs"]
mod efi;
#[path = "common/stuck.rs"]
mod stuck;
#[path = "common/uefi.rs"]
mod uefi;
use boot::{READY, cpio, elf, kernel, program_output};
use directory::Directory;
use stuck::{Patience, Threads};
use uefi::{Running, disk, firmware};

/// Limit for everything that must finish.
const TIMEOUT: Duration = Duration::from_secs(300);
const COMMAND_LINE: &str = "console=ttyS0 panic=-1";
const UUID: &str = "00112233-4455-6677-8899-aabbccddeeff";
const TABLES: &str = "/sys/firmware/dmi/tables/DMI";
const ENTRY_POINT: &str = "/sys/firmware/dmi/tables/smbios_entry_point";

/// Only one test runs at a time, because each looks at the threads of all vCPUs in the process.
fn alone() -> MutexGuard<'static, ()> {
    static RUNNING: Mutex<()> = Mutex::new(());
    RUNNING.lock().unwrap_or_else(PoisonError::into_inner)
}

// Prints each file of the list at the end in one line: its name, a space and the content in
// hexadecimal digits, or nothing if there is no such file. Then it prints that it is ready and
// restarts the machine.
machine_code!(
    show_files,
    "sub rsp, 2048",
    "mov eax, 83", // mkdir
    "lea rdi, [rip + 20f]",
    "xor esi, esi",
    "syscall",
    "mov eax, 165", // mount
    "lea rdi, [rip + 21f]",
    "lea rsi, [rip + 20f]",
    "mov rdx, rdi",
    "xor r10d, r10d",
    "xor r8d, r8d",
    "syscall",
    "lea r12, [rip + 24f]",
    // The next file. R13 is the name after it.
    "2: cmp byte ptr [r12], 0",
    "je 8f",
    "mov rsi, r12",
    "xor edx, edx",
    "3: inc edx",
    "cmp byte ptr [rsi + rdx], 0",
    "jne 3b",
    "lea r13, [rsi + rdx + 1]",
    "call 9f",
    "lea rsi, [rip + 22f]",
    "mov edx, 1",
    "call 9f",
    "mov eax, 2", // open
    "mov rdi, r12",
    "xor esi, esi",
    "xor edx, edx",
    "syscall",
    "mov r14d, eax",
    "test eax, eax",
    "js 7f",
    "4: xor eax, eax", // read
    "mov edi, r14d",
    "mov rsi, rsp",
    "mov edx, 512",
    "syscall",
    "test eax, eax",
    "jle 7f",
    // The digits are after the bytes.
    "xor ebx, ebx",
    "lea rdi, [rsp + 512]",
    "lea r8, [rip + 23f]",
    "5: movzx ecx, byte ptr [rsp + rbx]",
    "mov edx, ecx",
    "shr ecx, 4",
    "and edx, 15",
    "mov cl, byte ptr [r8 + rcx]",
    "mov byte ptr [rdi], cl",
    "mov dl, byte ptr [r8 + rdx]",
    "mov byte ptr [rdi + 1], dl",
    "add rdi, 2",
    "inc ebx",
    "cmp ebx, eax",
    "jne 5b",
    "lea rsi, [rsp + 512]",
    "lea edx, [rax + rax]",
    "call 9f",
    "jmp 4b",
    "7: lea rsi, [rip + 25f]",
    "mov edx, 1",
    "call 9f",
    "mov r12, r13",
    "jmp 2b",
    "8: lea rsi, [rip + 25f]",
    "mov edx, 17",
    "call 9f",
    "mov eax, 16", // ioctl
    "mov edi, 1",
    "mov esi, 0x5409", // TCSBRK, with an argument that means tcdrain
    "mov edx, 1",
    "syscall",
    "mov eax, 169", // reboot
    "mov edi, 0xfee1dead",
    "mov esi, 672274793",
    "mov edx, 0x1234567", // LINUX_REBOOT_CMD_RESTART
    "syscall",
    "ud2",
    // Writes `edx` bytes at `rsi` to the console. It keeps RSI and RDX.
    "9: mov eax, 1",
    "mov edi, 1",
    "syscall",
    "ret",
    "20: .asciz \"/sys\"",
    "21: .asciz \"sysfs\"",
    "22: .ascii \" \"",
    "23: .ascii \"0123456789abcdef\"",
    "24: .asciz \"/sys/class/dmi/id/sys_vendor\"",
    ".asciz \"/sys/class/dmi/id/product_name\"",
    ".asciz \"/sys/class/dmi/id/product_uuid\"",
    ".asciz \"/sys/class/dmi/id/product_serial\"",
    ".asciz \"/sys/class/dmi/id/chassis_vendor\"",
    ".asciz \"/sys/class/dmi/id/bios_vendor\"",
    ".asciz \"/sys/class/dmi/id/bios_version\"",
    ".asciz \"/sys/class/dmi/id/bios_date\"",
    ".asciz \"/sys/firmware/dmi/tables/smbios_entry_point\"",
    ".asciz \"/sys/firmware/dmi/tables/DMI\"",
    ".byte 0",
    // The first byte also ends a line.
    "25: .ascii \"\\nTiVisor: ready.\\n\"",
);

/// The files that the guest has shown.
type Files = BTreeMap<String, Vec<u8>>;

fn read_files(boot: &str) -> Files {
    let output = program_output(boot);
    let lines = output.lines().filter(|line| line.starts_with("/sys/"));
    let files = lines.map(|line| {
        let (name, digits) = line.split_once(' ').unwrap();
        let bytes = digits.as_bytes().as_chunks::<2>().0.iter();
        let byte = |digits: &[u8; 2]| {
            u8::from_str_radix(std::str::from_utf8(digits).unwrap(), 16).unwrap()
        };
        (name.to_string(), bytes.map(byte).collect())
    });
    files.collect()
}

fn text(files: &Files, name: &str) -> String {
    let content = &files[&format!("/sys/class/dmi/id/{name}")];
    String::from_utf8(content.clone()).unwrap()
}

fn config(with_firmware: bool, vcpus: u32, ram: u64, identity: &SystemIdentity) -> Config {
    let initramfs = cpio("init", &elf(show_files()));
    let boot = if with_firmware {
        let mut firmware = Firmware::new(firmware());
        firmware.boot_order = vec![2.into()];
        BootSource::Firmware(firmware)
    } else {
        let mut kernel = Kernel::new(kernel());
        kernel.initramfs = initramfs.clone();
        kernel.command_line = COMMAND_LINE.into();
        BootSource::Kernel(kernel)
    };
    let mut config = Config::new(Topology::one_package(vcpus), ram, boot, Duration::ZERO);
    config.identity = identity.clone();
    if with_firmware {
        let linux = disk(|path| efi::create_linux_disk(path, &kernel(), &initramfs, COMMAND_LINE));
        config.add_devices = Box::new(move |vm, root, _| {
            let thread = DeviceThread::new()?;
            root.add(2, VirtioPci::disk(vm, &thread, &linux)?)?;
            Ok(())
        });
    }
    config
}

/// Boots, lets the guest restart itself, and starts the same VM again. All of them must show the
/// same.
fn boot(with_firmware: bool, vcpus: u32, ram: u64, identity: &SystemIdentity) -> Files {
    let mut all = Vec::new();
    for boots in [2, 1] {
        let config = config(with_firmware, vcpus, ram, identity);
        let guest = Running::new(config, |config| {
            Machine::new(Host::open().unwrap(), config).unwrap_or_else(|e| panic!("{e}"))
        });
        guest.wait_for(READY, boots);
        let output = guest.output.text();
        guest.end();
        for boot in output.split(READY).take(boots) {
            assert!(!boot.contains("DMI not present"), "{boot}");
            assert!(boot.contains("] DMI: TiVisor TiVisor VM"), "{boot}");
            all.push(read_files(boot));
        }
    }
    assert_eq!(all[0].len(), 10, "{all:?}");
    assert!(all.iter().all(|files| *files == all[0]), "{all:?}");
    all.remove(0)
}

/// What is the same in all VMs.
fn check_common_files(files: &Files) {
    for (name, expected) in [
        ("sys_vendor", "TiVisor\n"),
        ("product_name", "TiVisor VM\n"),
        ("chassis_vendor", "TiVisor\n"),
        ("bios_vendor", "TiVisor\n"),
        ("bios_version", "1\n"),
        ("bios_date", "12/26/2026\n"),
    ] {
        assert_eq!(text(files, name), expected, "{name}");
    }
}

/// The guest gets the same structures from the firmware as without it, except for what differs
/// between the two. The firmware also adds no structures.
fn check_tables(direct: &Files, from_firmware: &Files) {
    for files in [direct, from_firmware] {
        let entry = &files[ENTRY_POINT];
        assert_eq!(entry[..5], *b"_SM3_");
        let len = u32::from_le_bytes(entry[12..16].try_into().unwrap());
        assert_eq!(files[TABLES].len(), len as usize);
    }
    // The processor is that of the host. Its structure begins with its type, its length, and the
    // handle after those of the firmware, the system and the chassis.
    let table = &direct[TABLES];
    let start = table.windows(4).position(|bytes| *bytes == [4, 0x30, 3, 0]);
    let signature = start.unwrap() + 8;
    let host = __cpuid(1).eax.to_le_bytes();
    assert_eq!(table[signature..signature + 4], host);

    // Where direct boot puts the tables.
    let address = u64::from_le_bytes(direct[ENTRY_POINT][16..24].try_into().unwrap());
    assert_eq!(address, 0xf_0020);

    let mut expected = direct[TABLES].clone();
    // The size of the ROM: 64 KiB * (63 + 1).
    assert_eq!(expected[9], 0);
    expected[9] = 63;
    // It is UEFI firmware.
    expected[0x13] |= 1 << 3;
    // The last structure has only a header and two zeros. The firmware chooses its handle.
    let handle = expected.len() - 4;
    let found = &from_firmware[TABLES];
    assert_eq!(found[handle - 2], 127);
    expected[handle..handle + 2].copy_from_slice(&found[handle..handle + 2]);
    assert_eq!(*found, expected);
}

/// The longest serial number, and RAM above 4 GiB.
#[test]
fn linux_reads_the_same_identity_after_every_start() {
    let _alone = alone();
    let serial_number = "0123456789abcde".repeat(17);
    let identity = SystemIdentity {
        uuid: Uuid::parse(UUID),
        serial_number: SerialNumber::new(&serial_number),
    };
    let [direct, from_firmware] = [false, true].map(|with_firmware| {
        let files = boot(with_firmware, 2, 5 << 30, &identity);
        check_common_files(&files);
        assert_eq!(text(&files, "product_uuid"), format!("{UUID}\n"));
        assert_eq!(text(&files, "product_serial"), format!("{serial_number}\n"));
        files
    });
    check_tables(&direct, &from_firmware);
}

/// Linux does not show a UUID that is not there.
#[test]
fn linux_finds_no_identity_if_there_is_none() {
    let _alone = alone();
    let [direct, from_firmware] = [false, true].map(|with_firmware| {
        let files = boot(with_firmware, 1, 256 << 20, &SystemIdentity::default());
        check_common_files(&files);
        assert_eq!(text(&files, "product_uuid"), "");
        assert_eq!(text(&files, "product_serial").trim(), "");
        files
    });
    check_tables(&direct, &from_firmware);
}

/// The output of the command until the guest has shown the files. Then the process is killed. As in
/// the other tests, only a guest that has CPUs and does not get further fails the test.
fn output_until_ready(command: &mut Command) -> String {
    let mut process = command.spawn().unwrap();
    let mut stdout = process.stdout.take().unwrap();
    let (sender, result) = mpsc::channel();
    let reading = thread::spawn(move || {
        let (mut output, mut piece) = (Vec::new(), [0; 4096]);
        // The guest restarts itself, so there is always more output until the process ends.
        loop {
            let len = stdout.read(&mut piece).unwrap();
            output.extend(&piece[..len]);
            let text = String::from_utf8_lossy(&output);
            if len == 0 || text.contains(READY) {
                let _ = sender.send(());
                return text.into_owned();
            }
        }
    });
    let id = process.id();
    let mut threads = Threads::vcpus_of(id);
    let mut patience = Patience::new(&threads, TIMEOUT);
    let is_ready = loop {
        match result.recv_timeout(Duration::from_millis(100)) {
            Ok(()) => break true,
            Err(RecvTimeoutError::Disconnected) => break false,
            Err(RecvTimeoutError::Timeout) => {}
        }
        // The process creates its vCPUs after a while. The time before that counts in full.
        // `is_over` must come after `change`: it starts a new interval itself, and the threads
        // would never be looked for again.
        if patience.last.0.elapsed() >= Patience::INTERVAL {
            let now = Threads::vcpus_of(id);
            patience.change(&threads, &now);
            threads = now;
            if patience.is_over(&threads) {
                break false;
            }
        }
    };
    // If nothing comes, the end of the process ends the reading too.
    process.kill().unwrap();
    process.wait().unwrap();
    let output = reading.join().unwrap();
    assert!(is_ready, "the guest is not ready: {output}");
    output
}

/// The arguments of the command arrive in the guest, with the restrictions of the process.
#[test]
fn the_command_sets_the_identity() {
    let files = Directory::new_in(&std::env::temp_dir());
    let initramfs = cpio("init", &elf(show_files()));
    let write = |name: &str, content: &[u8]| {
        let path = files.0.join(name);
        std::fs::write(&path, content).unwrap();
        path
    };
    let kernel_file = write("kernel", &kernel());
    let initramfs_file = write("initramfs", &initramfs);
    let disk = files.0.join("disk");
    efi::create_linux_disk(&disk, &kernel(), &initramfs, COMMAND_LINE);
    let image = write("firmware", &firmware());
    for with_firmware in [false, true] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_tivisor"));
        command.args(["run", "--cpus=2", "--memory-mib=512"]);
        command.args(["--uuid", UUID, "--system-serial-number=ds=nocloud;h=vm"]);
        if with_firmware {
            command.arg("--firmware").arg(&image);
            command.arg("--read-only-disk").arg(&disk);
        } else {
            command.arg("--kernel").arg(&kernel_file);
            command.arg("--initramfs").arg(&initramfs_file);
            command.args(["--cmdline", COMMAND_LINE]);
        }
        command.stdin(Stdio::null()).stdout(Stdio::piped());
        let output = output_until_ready(&mut command);
        let found = read_files(output.split(READY).next().unwrap());
        assert_eq!(found.len(), 10, "{output}");
        check_common_files(&found);
        assert_eq!(text(&found, "product_uuid"), format!("{UUID}\n"));
        assert_eq!(text(&found, "product_serial"), "ds=nocloud;h=vm\n");
    }
}
