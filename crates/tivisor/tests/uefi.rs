//! Starts VMs from UEFI firmware, and from images that act as if they were firmware.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use tivisor::address_map::RegionKind;
use tivisor::bars::BarId;
use tivisor::config_space::{Bar, BarKind};
use tivisor::control::Event;
use tivisor::firmware::Firmware;
use tivisor::host::Host;
use tivisor::isolation::{Isolation, Uses};
use tivisor::machine::{BootSource, Config, Machine, MachineError, VmState};
use tivisor::pci::{PciFunction, PciSlot};
use tivisor::topology::Topology;
use tivisor::virtio::{DeviceThread, Disk, VirtioPci};
use tivisor::vmgenid::GenerationId;

#[macro_use]
mod common;
#[path = "common/boot.rs"]
mod boot;
#[path = "common/efi.rs"]
mod efi;
#[path = "common/generation.rs"]
mod generation;
#[path = "common/stuck.rs"]
mod stuck;
#[path = "common/pci.rs"]
#[expect(dead_code, reason = "another test uses the rest")]
mod test_device;
#[path = "common/uefi.rs"]
mod uefi;
use boot::{
    BAR_VALUES, BARS_WORK, READY, bar_initramfs, has_no_problems_with_firmware, kernel,
    program_output, reboot_initramfs,
};
use generation::{RESEEDED, generation_initramfs, the_id};
use test_device::TestDevice;
use uefi::{NO_BOOT_OPTION, Running, disk, empty_disk, firmware, image_with};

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
    config_with(Firmware::new(image), vcpus, ram, vec![(DISK, empty_disk())])
}

/// A machine with these disks and their slots.
fn config_with(firmware: Firmware, vcpus: u32, ram: u64, disks: Vec<(u8, Disk)>) -> Config {
    let boot = BootSource::Firmware(firmware);
    let mut config = Config::new(Topology::one_package(vcpus), ram, boot, Duration::ZERO);
    config.add_devices = Box::new(move |vm, root, _| {
        let thread = DeviceThread::new()?;
        for (slot, disk) in &disks {
            root.add(*slot, VirtioPci::disk(vm, &thread, disk)?)?;
        }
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

/// The image is untrusted, so whatever it does must not change what the next VM starts with. It is
/// also at the end of what the devices can reach, which is only RAM.
#[test]
fn images_cannot_be_changed_and_absent_devices_read_as_ones() {
    let _alone = alone();
    let guest = Running::new(
        config(image_with(checks()), 1, 256 * MIB),
        create_restricted,
    );
    guest.wait_until("result", |output| {
        output.contains('!') || output.matches("ok\n").count() >= 3
    });
    let output = guest.output.text();
    assert!(!output.contains('!'), "a check has failed: {output}");
    let statistics = guest.handle.reset_statistics();
    assert!(statistics.count >= 2, "{statistics:?}");
    // The last line can still be incomplete.
    let output = guest.output.text();
    let (lines, _) = output.rsplit_once('\n').unwrap();
    assert!(lines.lines().all(|line| line == "ok"), "{output}");
    guest.end();
}

/// The real firmware, which tries the disks in these slots.
fn firmware_with_order(slots: &[u8]) -> Firmware {
    let mut firmware = Firmware::new(self::firmware());
    firmware.boot_order = slots.iter().map(|&slot| slot.into()).collect();
    firmware
}

/// The order is the one of the list and not that of the slots, whose numbers are hexadecimal for the
/// firmware. A disk without a boot loader does not stop it, and a disk that is not in the list does
/// not come before them.
#[test]
fn firmware_tries_the_disks_in_the_given_order() {
    let _alone = alone();
    let mut disks: Vec<_> = [2, 9, 10, 16, 26, 30]
        .map(|slot| {
            let program = efi::boot_loader_that_fails(&format!("\nslot {slot}\n"));
            (slot, disk(|path| efi::create_disk(path, &program, &[])))
        })
        .into();
    disks.push((3, empty_disk()));
    let firmware = firmware_with_order(&[3, 26, 2, 30, 16, 10]);
    let config = config_with(firmware, 2, 256 * MIB, disks);
    let guest = Running::new(config, create_restricted);
    for count in 1..=2 {
        guest.wait_for(NO_BOOT_OPTION, count);
        let output = guest.output.text();
        let start = output.split(NO_BOOT_OPTION).nth(count - 1).unwrap();
        let used: Vec<_> = start
            .lines()
            .filter_map(|line| line.strip_prefix("slot "))
            .collect();
        // When all of them have failed, the firmware tries everything that it can find.
        assert_eq!(used[..5], ["26", "2", "30", "16", "10"], "{output}");
        guest.handle.reset().unwrap();
    }
    guest.end();
}

/// The firmware says that it has stored a variable, but nothing outside of the RAM keeps it.
#[test]
fn a_reset_removes_the_variables() {
    let _alone = alone();
    let writer = disk(|path| efi::create_disk(path, &efi::variable_writer(), &[]));
    let config = config_with(firmware_with_order(&[2]), 1, 256 * MIB, vec![(2, writer)]);
    let guest = Running::new(config, create_restricted);
    guest.wait_for(efi::WRITTEN, 3);
    assert!(guest.handle.reset_statistics().count >= 2);
    guest.end();
}

/// What the firmware says is not enough: it does not mention tables that it cannot use. Linux tells
/// what it has found.
fn linux_boots(vcpus: u32, ram: u64) {
    let _alone = alone();
    let linux = disk(|path| {
        let line = "console=ttyS0 panic=-1";
        efi::create_linux_disk(path, &kernel(), &reboot_initramfs(), line);
    });
    let config = config_with(
        firmware_with_order(&[2, 3]),
        vcpus,
        ram,
        vec![(2, empty_disk()), (3, linux)],
    );
    let guest = Running::new(config, create_restricted);
    // It restarts itself.
    guest.wait_for(READY, 2);
    let output = guest.output.text();
    guest.end();
    for boot in output.split(READY).take(2) {
        linux_sees_the_machine(boot, vcpus, ram);
    }
}

/// The first and the last address of each range that Linux has printed between these texts.
fn ranges(boot: &str, before: &str, after: &str) -> Vec<(u64, u64)> {
    let texts = boot.split(before).skip(1);
    let texts = texts.filter_map(|text| text.lines().next()?.split_once(after));
    let number = |text: &str| u64::from_str_radix(text.trim_start().strip_prefix("0x")?, 16).ok();
    let range = |text: &str| {
        let (first, last) = text.split_once('-')?;
        Some((number(first)?, number(last)?))
    };
    texts.filter_map(|(text, _)| range(text)).collect()
}

fn linux_sees_the_machine(boot: &str, vcpus: u32, ram: u64) {
    has_no_problems_with_firmware(boot);

    let has = |text: &str| assert!(boot.contains(text), "no {text:?} in:\n{boot}");
    has("] efi: EFI v2.");
    for table in ["RSDP", "XSDT", "FACP", "DSDT", "APIC", "MCFG"] {
        has(&format!("] ACPI: {table} 0x"));
    }
    // One dot for each CPU on which a program has run.
    let program = program_output(boot);
    let dots = program.lines().next_back().unwrap();
    assert_eq!(dots, ".".repeat(vcpus as usize), "{boot}");
    has(&format!("smpboot: Allowing {vcpus} CPUs, 0 hotplug CPUs"));

    // The firmware reserves MMCONFIG in the memory map, so Linux uses it.
    has("BIOS-e820: [mem 0x00000000e0000000-0x00000000efffffff] reserved");
    has("PCI: ECAM [mem 0xe0000000-0xefffffff] (base 0xe0000000) for domain 0000 [bus 00-ff]");
    has("PCI: ECAM [mem 0xe0000000-0xefffffff] reserved");
    let above = ram.saturating_sub(3 << 30);
    if above > 0 {
        let last = (4 << 30) + above - 1;
        has(&format!(
            "BIOS-e820: [mem 0x0000000100000000-{last:#018x}] usable"
        ));
    }

    // The windows are those of this kind of start. The BARs are in the high one.
    has("PCI host bridge to bus 0000:00");
    has("root bus resource [io  0x1000-0xffff window]");
    let low = if ram > 2 << 30 {
        "0xc0000000"
    } else {
        "0x80000000"
    };
    has(&format!("root bus resource [mem {low}-0xdfffffff window]"));
    let windows = ranges(boot, "root bus resource [mem ", " window]");
    assert_eq!(windows.len(), 2, "{boot}");
    let bars = ranges(boot, "BAR 0 [mem ", " 64bit pref]");
    assert_eq!(bars.len(), 2, "{boot}");
    for (first, last) in bars {
        assert!(windows[1].0 <= first && last <= windows[1].1, "{boot}");
    }
    // Linux has left them where the firmware had put them.
    assert!(!boot.contains("]: assigned"), "{boot}");
}

#[test]
fn linux_boots_with_2_vcpus() {
    linux_boots(2, 1 << 30);
}

#[test]
fn linux_boots_with_4_vcpus_and_ram_above_4_gib() {
    linux_boots(4, 5 << 30);
}

/// The firmware, the tables for the operating system and the VMM each decide where BARs can be. If
/// they do not agree, a device does not work, and nobody says why.
fn linux_uses_the_bars(ram: u64) {
    let _alone = alone();
    let linux = disk(|path| {
        let line = "console=ttyS0 panic=-1";
        efi::create_linux_disk(path, &kernel(), &bar_initramfs(), line);
    });
    let mut config = config_with(firmware_with_order(&[DISK]), 2, ram, vec![(DISK, linux)]);
    let device = Arc::new(TestDevice::new(5));
    let function = Arc::clone(&device);
    let mut add_disk = config.add_devices;
    config.add_devices = Box::new(move |vm, root, interrupts| {
        root.add(5, Arc::<TestDevice>::clone(&function))?;
        add_disk(vm, root, interrupts)
    });
    let guest = Running::new(config, create_restricted);
    guest.wait_for(BARS_WORK, 1);
    let boot = guest.output.text();
    guest.end();
    assert_eq!([0, 1, 2].map(|bar| device.content(bar, 8)), BAR_VALUES);

    let map = Firmware::address_map(&Host::open().unwrap(), ram).unwrap();
    let windows: Vec<_> = map
        .regions()
        .filter(|region| region.kind == RegionKind::PciWindow)
        .map(|region| (region.range.start(), region.range.end() - 1))
        .collect();
    let [low, high] = windows[..] else {
        panic!("{windows:x?}");
    };
    let in_tables = ranges(&boot, "root bus resource [mem ", " window]");
    assert_eq!(in_tables, windows, "{boot}");

    let text = |bar: &str, after: &str| {
        let bars = ranges(&boot, &format!("pci 0000:00:05.0: BAR {bar} "), after);
        let [range] = bars[..] else {
            panic!("BAR {bar}: {bars:x?} in:\n{boot}");
        };
        range
    };
    let (bar_32, bar_64) = (text("0 [mem", "]"), text("2 [mem", " 64bit pref]"));
    println!("RAM {ram:#x}: {bar_32:x?} in {low:x?}, {bar_64:x?} in {high:x?}");
    // The largest BAR is at the start of what the firmware uses.
    assert_eq!(bar_32, (low.0, low.0 + 0xfff));
    assert!(high.0 <= bar_64.0 && bar_64.1 <= high.1, "{boot}");
    let ports = text("1 [io", "]");
    assert!(0x1000 <= ports.0 && ports.1 <= 0xffff, "{boot}");
    // Linux has left them where the firmware had put them.
    assert!(!boot.contains("]: assigned"), "{boot}");
    has_no_problems_with_firmware(&boot);
}

#[test]
fn bars_work_with_2_gib() {
    linux_uses_the_bars(2 << 30);
}

#[test]
fn bars_work_with_a_page_more_than_2_gib() {
    linux_uses_the_bars((2 << 30) + 0x1000);
}

/// The RAM ends exactly where the window begins.
#[test]
fn bars_work_with_3_gib() {
    linux_uses_the_bars(3 << 30);
}

#[test]
fn bars_work_with_a_page_more_than_3_gib() {
    linux_uses_the_bars((3 << 30) + 0x1000);
}

#[test]
fn bars_work_with_5_gib() {
    linux_uses_the_bars(5 << 30);
}

/// The firmware makes the place of the value uncacheable (S-A7), so it is not enough that Linux is
/// told. For each change, its driver must find another value than before, and a program must find the
/// new one. A change of one byte cannot look like two changes.
#[test]
fn linux_finds_every_new_generation_id() {
    const CHANGES: usize = 20;
    let _alone = alone();
    let linux = disk(|path| {
        let line = "console=ttyS0 panic=-1";
        efi::create_linux_disk(path, &kernel(), &generation_initramfs(), line);
    });
    let first = [1; 16];
    let mut config = config_with(
        firmware_with_order(&[DISK]),
        2,
        256 * MIB,
        vec![(DISK, linux)],
    );
    config.generation_id = Some(GenerationId::from_bytes(first));
    let guest = Running::new(config, create_restricted);
    // The kernel can print a message in the middle of a line of the program.
    let wait_for_program = |line: &str, count| {
        guest.wait_until(&format!("{line:?} number {count}"), |output| {
            program_output(output).matches(line).count() >= count
        });
    };
    let (mut presses, mut reseeded) = (0, 0);
    // If the driver takes something for a change that is none, one of the next steps finds that.
    let mut check = |id, changes| {
        guest.wait_for(RESEEDED, changes);
        assert!(guest.handle.press_power_button().is_ok());
        presses += 1;
        wait_for_program("TiVisor: pressed.\r\n", presses);
        let all = guest.output.text();
        let output = program_output(&all);
        let last = output.rfind("TiVisor: id = ").unwrap();
        let id = the_id(GenerationId::from_bytes(id));
        assert!(output[last..].starts_with(&id), "no {id:?} in:\n{all}");
        assert_eq!(all.matches(RESEEDED).count(), changes, "{all}");
    };
    let mut id = first;
    for boot in 1..=2 {
        wait_for_program("TiVisor: ready.\r\n", boot);
        // A reset does not change the value.
        check(id, reseeded);
        for change in 0..CHANGES {
            id[change % id.len()] += 1;
            let new = GenerationId::from_bytes(id);
            guest.handle.change_generation_id(new).unwrap();
            reseeded += 1;
            check(id, reseeded);
            // It is told, but finds the same value.
            guest.handle.change_generation_id(new).unwrap();
            check(id, reseeded);
        }
        if boot == 1 {
            guest.handle.reset().unwrap();
        }
    }
    guest.end();
}

/// A device with one BAR in slot 5, in a machine with a disk.
fn config_with_bar(image: Vec<u8>, bar: Bar) -> Config {
    config_with_device(image, &Arc::new(TestDevice::with_bars(&[(0, bar)])))
}

fn config_with_device(image: Vec<u8>, device: &Arc<TestDevice>) -> Config {
    let mut config = config(image, 2, 256 * MIB);
    let mut add_disk = config.add_devices;
    let device = Arc::clone(device);
    config.add_devices = Box::new(move |vm, root, interrupts| {
        root.add(5, Arc::<TestDevice>::clone(&device))?;
        add_disk(vm, root, interrupts)
    });
    config
}

/// Starts a machine that would be refused because of the BARs of these devices: the VMM hears of them
/// only later. Checks that it is refused otherwise.
#[track_caller]
fn start_although_bars_do_not_fit(
    config: impl Fn() -> Config,
    devices: Vec<Arc<TestDevice>>,
) -> Running {
    let error = Machine::new(Host::open().unwrap(), config()).unwrap_err();
    assert!(matches!(error, MachineError::Bars(_)), "{error}");
    for device in &devices {
        device.hide_bars(true);
    }
    Running::new(config(), move |config| {
        let machine = create_restricted(config);
        for device in devices {
            device.hide_bars(false);
        }
        machine
    })
}

/// The BARs of the only event about BARs.
#[track_caller]
fn bars_not_assigned(guest: &Running) -> Vec<(BarId, Bar)> {
    let events = guest.bar_events();
    let [Event::BarsNotAssigned { bars }] = &events[..] else {
        panic!("{events:?}");
    };
    bars.clone()
}

/// If such a VM started, the firmware would give up all BARs, find no disk and print nothing, so
/// only the event would tell what is wrong.
#[test]
fn bars_that_do_not_fit_are_reported_once() {
    let _alone = alone();
    let map = Firmware::address_map(&Host::open().unwrap(), 256 * MIB).unwrap();
    let mut windows = map.regions().filter(|r| r.kind == RegionKind::PciWindow);
    let high = windows.nth(1).unwrap().range;
    for (kind, size) in [
        (BarKind::Memory32, 1 << 31),
        (
            BarKind::Memory64 { prefetchable: true },
            high.len().next_power_of_two(),
        ),
    ] {
        let bar = Bar { kind, size };
        let device = Arc::new(TestDevice::with_bars(&[(0, bar)]));
        let config = || config_with_device(firmware(), &device);
        let guest = start_although_bars_do_not_fit(config, vec![Arc::clone(&device)]);
        guest.wait_until("event about BARs", |_| !guest.bar_events().is_empty());
        // Longer than a hidden BAR needs for its own event.
        thread::sleep(Duration::from_secs(2));
        let bars = bars_not_assigned(&guest);
        assert_eq!(
            bars[0],
            (
                BarId {
                    slot: 5.into(),
                    bar: 0
                },
                bar
            )
        );
        // The disk has only one BAR, and it could have an address.
        assert_eq!(bars.len(), 2, "{bars:?}");
        assert_eq!(bars[1].0.slot, DISK.into());
        assert_eq!(guest.handle.state(), VmState::Running);
        guest.end_with_bar_events();
    }
}

/// The same behind a root port. The firmware only gives up the BAR that is too large.
#[test]
fn bars_behind_a_root_port_that_do_not_fit_are_reported() {
    let _alone = alone();
    let kind = BarKind::Memory32;
    let large = Bar {
        kind,
        size: 1 << 31,
    };
    let small = Bar { kind, size: 0x1000 };
    let functions = [large, small].map(|bar| Arc::new(TestDevice::behind_port(&[(0, bar)])));
    let config = || {
        let functions = functions.clone();
        let mut config = config(firmware(), 2, 256 * MIB);
        config.add_devices = Box::new(move |_, root, _| {
            root.add_behind_port(5, functions.clone().map(|f| f as _).into())?;
            Ok(())
        });
        config
    };
    let guest = start_although_bars_do_not_fit(config, functions.to_vec());
    guest.wait_until("event about BARs", |_| !guest.bar_events().is_empty());
    thread::sleep(Duration::from_secs(2));
    let slot = PciSlot::behind_port(5, 0);
    assert_eq!(bars_not_assigned(&guest), [(BarId { slot, bar: 0 }, large)]);
    assert_eq!(guest.handle.state(), VmState::Running);
    guest.end_with_bar_events();
}

/// The boot order names disks behind root ports, also those that are not function 0.
#[test]
fn the_firmware_boots_from_the_chosen_function() {
    let _alone = alone();
    for (chosen, path) in [
        (PciSlot::behind_port(4, 0), "Pci(0x4,0x0)/Pci(0x0,0x0)"),
        (PciSlot::behind_port(4, 1), "Pci(0x4,0x0)/Pci(0x0,0x1)"),
        (PciSlot::behind_port(9, 0), "Pci(0x9,0x0)/Pci(0x0,0x0)"),
        (DISK.into(), "Pci(0x2,0x0)"),
    ] {
        let mut config = config(firmware(), 2, 256 * MIB);
        let BootSource::Firmware(firmware) = &mut config.boot else {
            unreachable!("it has firmware");
        };
        // An empty disk comes first, and the firmware goes on to the next.
        let empty = PciSlot::on_bus_0(3);
        firmware.boot_order = vec![empty, chosen];
        // Every disk but that one can start a program.
        let disks: [_; 4] = std::array::from_fn(|_| {
            disk(|path| efi::create_disk(path, &efi::variable_keeper(), &[]))
        });
        let empty_disk = empty_disk();
        config.add_devices = Box::new(move |vm, root, _| {
            let thread = DeviceThread::new()?;
            let [bus_0, first, second, other] = &disks;
            let behind_port = |disk| -> Result<Arc<dyn PciFunction>, std::io::Error> {
                Ok(VirtioPci::disk_behind_port(vm, &thread, disk)?)
            };
            root.add(DISK, VirtioPci::disk(vm, &thread, bus_0)?)?;
            root.add(empty.device(), VirtioPci::disk(vm, &thread, &empty_disk)?)?;
            root.add_behind_port(4, vec![behind_port(first)?, behind_port(second)?])?;
            root.add_behind_port(9, vec![behind_port(other)?])?;
            Ok(())
        });
        let guest = Running::new(config, create_restricted);
        guest.wait_for(efi::WRITTEN, 1);
        let output = guest.output.text();
        let started: Vec<_> = output
            .lines()
            .filter(|line| line.contains("BdsDxe: starting"))
            .collect();
        let [line] = &started[..] else {
            panic!("{output}");
        };
        let path = format!("from PciRoot(0x0)/{path}");
        assert!(line.trim_end().ends_with(&path), "{output}");
        guest.end();
    }
}

// Selects the file with the commands for the tables, prints a line, and waits. No BAR has an address
// then.
machine_code!(
    select_commands,
    ".code16",
    "cli",
    "mov dx, 0x510",
    "mov ax, 0x22",
    "out dx, ax",
    "mov dx, 0x3f8",
    "mov al, 'k'",
    "out dx, al",
    "mov al, 10",
    "out dx, al",
    "2: hlt",
    "jmp 2b",
);

/// The guest continues after the event, and the next VMs of the process do not repeat it. The vCPU
/// waits while the event is sent, and a pause, a reset and the end do not have to wait for more.
#[test]
fn the_check_of_the_bars_delays_nothing_else() {
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum During {
        Nothing,
        Pause,
        Reset,
        End,
    }
    let _alone = alone();
    let kind = BarKind::Memory32;
    let bar = Bar { kind, size: 0x1000 };
    for during in [During::Nothing, During::Pause, During::Reset, During::End] {
        let mut config = config_with_bar(image_with(select_commands()), bar);
        let (entered, is_checking) = mpsc::channel();
        let (release, released) = mpsc::channel::<()>();
        config.on_event = Box::new(move |boot, event| {
            let is_second_start =
                during == During::Reset && boot == 1 && matches!(event, Event::Started { .. });
            if is_second_start || matches!(event, Event::BarsNotAssigned { .. }) {
                entered.send(()).unwrap();
                released.recv().unwrap();
            }
        });
        let guest = Running::new(config, create_restricted);
        is_checking.recv_timeout(Duration::from_secs(120)).unwrap();
        assert_eq!(guest.output.text(), "", "the vCPU does not wait");
        let handle = guest.handle.clone();
        let other = thread::spawn(move || match during {
            During::Nothing => {}
            During::Pause => handle.pause(Duration::MAX).unwrap(),
            During::Reset => assert_eq!(handle.reset().unwrap(), 1),
            During::End => assert!(handle.end()),
        });
        // Time for the other thread. The result is the same without it.
        thread::sleep(Duration::from_millis(200));
        assert_eq!(guest.output.text(), "", "the vCPU does not wait");
        release.send(()).unwrap();
        if during == During::Reset {
            // The first VM has ended, whether it could still print or not, and the second one
            // waits for the event.
            is_checking.recv_timeout(Duration::from_secs(120)).unwrap();
            let count = guest.output.text().matches("k\n").count();
            release.send(()).unwrap();
            guest.wait_for("k\n", count + 1);
        }
        other.join().unwrap();
        match during {
            During::Nothing => guest.wait_for("k\n", 1),
            During::Pause => {
                assert_eq!(guest.handle.state(), VmState::Paused);
                guest.handle.resume(Duration::MAX).unwrap();
                guest.wait_for("k\n", 1);
            }
            During::Reset | During::End => {}
        }
        if during == During::Nothing {
            for count in 2..=3 {
                guest.handle.reset().unwrap();
                guest.wait_for("k\n", count);
            }
        }
        assert_eq!(bars_not_assigned(&guest).len(), 2, "{during:?}");
        guest.end_with_bar_events();
    }
}

/// The firmware moves the BARs several times, and nothing that is only for a moment may be reported.
/// Each start is a new process for the limits of the events.
#[test]
#[ignore = "takes minutes"]
fn fifty_starts_report_no_bar() {
    let _alone = alone();
    for (i, (vcpus, ram)) in [(1, 256 * MIB), (2, 1 << 30), (4, 5 << 30), (16, 3 << 30)]
        .into_iter()
        .cycle()
        .take(50)
        .enumerate()
    {
        let linux = disk(|path| {
            let line = "console=ttyS0 panic=-1";
            efi::create_linux_disk(path, &kernel(), &reboot_initramfs(), line);
        });
        let disks = vec![(DISK, linux), (3, empty_disk())];
        let config = config_with(firmware_with_order(&[DISK, 3]), vcpus, ram, disks);
        let guest = Running::new(config, create_restricted);
        guest.wait_for(READY, 1);
        println!("start {i}: {vcpus} vCPUs, {} MiB", ram / MIB);
        guest.end();
    }
}

/// The image for a VM with a store for UEFI variables. The information that the script writes fits,
/// and it matters: without the device for the variables, this firmware stands still and says nothing.
#[test]
#[ignore = "needs another image"]
fn firmware_with_variables_does_not_start_without_their_device() {
    use tivisor::firmware::info::{self, Kind, Problem};

    let _alone = alone();
    let directory = concat!(env!("CARGO_MANIFEST_DIR"), "/../../.tmp/firmware");
    let read = |name: &str| {
        let hint = "run `scripts/build-firmware.sh variables` and `scripts/build-firmware.sh`";
        std::fs::read(format!("{directory}/{name}"))
            .unwrap_or_else(|e| panic!("{name}: {e}; {hint}"))
    };
    let image = read("OVMF-variables.fd");
    let about_it = read("OVMF-variables.fd.info");
    let other = firmware();
    let about_other = read("OVMF.fd.info");

    let result = info::check_with_variables(&image, Some(&about_it));
    assert_eq!(result.unwrap().kind(), Kind::Variables);
    let result = info::check_without_variables(&image, Some(&about_it));
    assert_eq!(result, Err(Problem::WrongKind(Kind::Variables)));
    let result = info::check_without_variables(&other, Some(&about_other));
    assert_eq!(result, Ok(None));
    let result = info::check_with_variables(&other, Some(&about_other));
    assert_eq!(result, Err(Problem::WrongKind(Kind::Plain)));
    let result = info::check_with_variables(&other, Some(&about_it));
    assert_eq!(result, Err(Problem::OtherImage));

    // The other image needs about a second until it has tried the disk.
    let guest = Running::new(config(other, 1, 256 * MIB), create);
    guest.wait_for(NO_BOOT_OPTION, 1);
    guest.end();
    let guest = Running::new(config(image, 1, 256 * MIB), create);
    guest.run_for(Duration::from_secs(20));
    assert_eq!(guest.output.text(), "");
    assert!(guest.handle.result().is_none());
    guest.end();
}
