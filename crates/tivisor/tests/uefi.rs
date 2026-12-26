//! Starts VMs from UEFI firmware, and from images that act as if they were firmware.

use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use tivisor::firmware::Firmware;
use tivisor::host::Host;
use tivisor::isolation::{Isolation, Uses};
use tivisor::machine::{BootSource, Config, Machine};
use tivisor::topology::Topology;
use tivisor::virtio::{DeviceThread, VirtioPci};

#[macro_use]
mod common;
#[path = "common/stuck.rs"]
mod stuck;
#[path = "common/uefi.rs"]
mod uefi;
use uefi::{NO_BOOT_OPTION, Running, empty_disk, firmware};

const MIB: u64 = 1 << 20;
const DISK: u8 = 2;

/// Only one test runs at a time, because each looks at the threads of all vCPUs in the process, and
/// some have many of them.
fn alone() -> MutexGuard<'static, ()> {
    static RUNNING: Mutex<()> = Mutex::new(());
    RUNNING.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A machine with an empty disk.
fn config(image: Vec<u8>, vcpus: u32, ram: u64) -> Config {
    let boot = BootSource::Firmware(Firmware::new(image));
    let mut config = Config::new(Topology::one_package(vcpus), ram, boot, Duration::ZERO);
    let disk = empty_disk();
    config.add_devices = Box::new(move |vm, root, _| {
        root.add(DISK, VirtioPci::disk(vm, &DeviceThread::new()?, &disk)?)?;
        Ok(())
    });
    config
}

fn create(config: Config) -> Machine {
    Machine::new(Host::open().unwrap(), config).unwrap_or_else(|e| panic!("{e}"))
}

/// As `create`, with the restrictions that `tivisor run` has. They are for this thread and those
/// that it creates.
fn create_restricted(config: Config) -> Machine {
    let uses = Uses {
        disks: true,
        ..Uses::default()
    };
    let isolation = Isolation::begin(&uses).unwrap();
    let mut host = Host::open().unwrap();
    isolation.restrict(&mut host).unwrap();
    let error = std::fs::File::open("/dev/null").unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::EACCES));
    Machine::new(host, config).unwrap_or_else(|e| panic!("{e}"))
}

/// The firmware finds the disk and says that it contains nothing. After a reset, it does so again.
fn firmware_starts(vcpus: u32, ram: u64, create: fn(Config) -> Machine) {
    let _alone = alone();
    let begin = Instant::now();
    let guest = Running::new(config(firmware(), vcpus, ram), create);
    guest.wait_for(NO_BOOT_OPTION, 1);
    println!("{vcpus} vCPUs: {:?}", begin.elapsed());
    let first = guest.output.text();
    let place = format!("PciRoot(0x0)/Pci(0x{DISK:x},0x0)");
    assert!(first.contains(&place), "{first}");

    guest.handle.reset().unwrap();
    guest.wait_for(NO_BOOT_OPTION, 2);
    let output = guest.output.text();
    // The last line can still be incomplete.
    let end = |text: &str| text.rfind(NO_BOOT_OPTION).unwrap() + NO_BOOT_OPTION.len();
    let (first_end, second_end) = (end(&first), end(&output));
    let second = &output[second_end - first_end..second_end];
    assert_eq!(second, &output[..first_end]);
    guest.end();
}

#[test]
fn firmware_starts_with_1_vcpu() {
    // The least possible RAM.
    firmware_starts(1, 256 * MIB, create);
}

#[test]
fn firmware_starts_with_4_vcpus() {
    // There is RAM above 4 GiB.
    firmware_starts(4, 5 << 30, create);
}

#[test]
fn firmware_starts_with_64_vcpus() {
    firmware_starts(64, 1 << 30, create);
}

/// This is more than most hosts have CPUs.
#[test]
fn firmware_starts_with_255_vcpus() {
    firmware_starts(255, 1 << 30, create);
}

#[test]
fn firmware_starts_with_the_restrictions_of_the_process() {
    firmware_starts(4, 512 * MIB, create_restricted);
}

// An image that checks what it can and cannot do, and then resets the VM. It starts in real mode,
// like all firmware. If a check fails, it prints `!` and the letter of the check.
machine_code!(
    checks,
    ".code16",
    "cli",
    // From now on, DS and ES reach all addresses below 4 GiB, but the code stays where it is.
    "mov bx, 0xe000",
    ".byte 0x2e, 0x66, 0x0f, 0x01, 0x17", // lgdt cs:[bx], with 32 bits
    "mov eax, cr0",
    "or al, 1",
    "mov cr0, eax",
    "mov ax, 8",
    "mov ds, ax",
    "mov es, ax",
    // The configuration space is as after a power on: MMCONFIG is off (register 0x60 of the host
    // bridge), and the BARs of the disk have no addresses.
    "mov cl, 'c'",
    "mov edi, 0x80000060",
    "call 6f",
    "jnz 9f",
    "mov edi, 0x80000064",
    "call 6f",
    "jnz 9f",
    "mov cl, 'b'",
    "mov edi, 0x80001010",
    "7: call 6f",
    "and eax, 0xfffffff0", // without the kind of the BAR
    "jnz 9f",
    "add edi, 4",
    "cmp edi, 0x80001028",
    "jne 7b",
    // The next start must find the same, although this changes both.
    "mov edi, 0x80001010",
    "7: mov ebp, 0xc0000000",
    "call 4f",
    "add edi, 4",
    "cmp edi, 0x80001028",
    "jne 7b",
    "mov cl, 'm'",
    "mov ebx, 0xe0000000",
    "cmp dword ptr [ebx], -1",
    "jne 9f",
    "mov edi, 0x80000060",
    "mov ebp, 0xe0000001",
    "call 4f",
    "cmp dword ptr [ebx], 0x29c08086",
    "jne 9f",
    // Nothing responds at the port 0xcd8.
    "mov cl, 'p'",
    "mov dx, 0xcd8",
    "xor eax, eax",
    "in eax, dx",
    "cmp eax, -1",
    "jne 9f",
    "xor ax, ax",
    "in ax, dx",
    "cmp ax, -1",
    "jne 9f",
    "xor al, al",
    "in al, dx",
    "cmp al, -1",
    "jne 9f",
    // There is no TPM.
    "mov cl, 't'",
    "mov ebx, 0xfed40000",
    "cmp dword ptr [ebx], -1",
    "jne 9f",
    "cmp word ptr [ebx], -1",
    "jne 9f",
    "cmp byte ptr [ebx], -1",
    "jne 9f",
    // The image has its content, also after a reset. Writes have no effect. The second place is
    // the reset vector.
    "mov cl, 'i'",
    "mov ebx, 0xffc00000",
    "mov edi, 0xfffffff0",
    "cmp dword ptr [ebx], 0x12345678",
    "jne 9f",
    "cmp byte ptr [edi], 0xe9",
    "jne 9f",
    "mov dword ptr [ebx], 0xa5a5a5a5",
    "mov byte ptr [edi], 0xf4",
    "mov cl, 'w'",
    "cmp dword ptr [ebx], 0x12345678",
    "jne 9f",
    "cmp byte ptr [edi], 0xe9",
    "jne 9f",
    // The configuration device can write its signature to RAM.
    "mov cl, 'r'",
    "mov ebp, 0x3000",
    "mov dword ptr [ebp], 0",
    "mov dword ptr [0x200c], 0x00300000",
    "call 5f",
    "cmp eax, 0",
    "jne 9f",
    "cmp dword ptr [ebp], 0x554d4551",
    "jne 9f",
    // It cannot write it to the image, and says so.
    "mov cl, 'd'",
    "mov dword ptr [0x200c], 0x0000c0ff",
    "call 5f",
    "cmp eax, 0x01000000",
    "jne 9f",
    "cmp dword ptr [ebx], 0x12345678",
    "jne 9f",
    "mov dx, 0x3f8",
    "mov al, 'o'",
    "out dx, al",
    "mov al, 'k'",
    "out dx, al",
    "mov al, 10",
    "out dx, al",
    "mov dx, 0xcf9",
    "mov al, 6",
    "out dx, al",
    "8: hlt",
    "jmp 8b",
    "9: mov dx, 0x3f8",
    "mov al, '!'",
    "out dx, al",
    "mov al, cl",
    "out dx, al",
    "jmp 8b",
    // Writes EBP to the register EDI of the configuration space.
    "4: mov dx, 0xcf8",
    "mov eax, edi",
    "out dx, eax",
    "mov dx, 0xcfc",
    "mov eax, ebp",
    "out dx, eax",
    "ret",
    // Reads the register EDI, and compares it with 0.
    "6: mov dx, 0xcf8",
    "mov eax, edi",
    "out dx, eax",
    "mov dx, 0xcfc",
    "in eax, dx",
    "test eax, eax",
    "ret",
    // Asks for 4 bytes of item 0 with DMA. The numbers in the request are big-endian. Returns the
    // answer.
    "5: mov dword ptr [0x2000], 0x0a000000",
    "mov dword ptr [0x2004], 0x04000000",
    "mov dword ptr [0x2008], 0",
    "mov dx, 0x514",
    "xor eax, eax",
    "out dx, eax",
    "mov dx, 0x518",
    "mov eax, 0x00200000",
    "out dx, eax",
    "mov eax, dword ptr [0x2000]",
    "ret",
);

/// An image of 4 MiB with [`checks`].
fn image_with_checks() -> Vec<u8> {
    const LAST_64_KIB: usize = 0x3f_0000;
    let mut image = vec![0xf4; 0x40_0000];
    let mut put = |offset: usize, data: &[u8]| {
        image[offset..offset + data.len()].copy_from_slice(data);
    };
    put(0, &0x1234_5678u32.to_le_bytes());
    // The descriptor table: size, address, and after it the empty descriptor and the data segment.
    put(LAST_64_KIB + 0xe000, &[0x0f, 0, 0x10, 0xe0, 0xff, 0xff]);
    put(LAST_64_KIB + 0xe010, &[0; 8]);
    put(
        LAST_64_KIB + 0xe018,
        &0x00cf_9300_0000_ffffu64.to_le_bytes(),
    );
    put(LAST_64_KIB + 0xf000, checks());
    // The reset vector: a jump to 0xf000.
    put(LAST_64_KIB + 0xfff0, &[0xe9, 0x0d, 0xf0]);
    image
}

/// The image is untrusted, so whatever it does must not change what the next VM starts with. It is
/// also at the end of what the devices can reach, which is only RAM.
#[test]
fn images_cannot_be_changed_and_absent_devices_read_as_ones() {
    let _alone = alone();
    let guest = Running::new(config(image_with_checks(), 1, 256 * MIB), create_restricted);
    guest.wait_for("ok\n", 3);
    let statistics = guest.handle.reset_statistics();
    assert!(statistics.count >= 2, "{statistics:?}");
    // The last line can still be incomplete.
    let output = guest.output.text();
    let (lines, _) = output.rsplit_once('\n').unwrap();
    assert!(lines.lines().all(|line| line == "ok"), "{output}");
    guest.end();
}
