//! Boots a real Linux kernel.
//!
//! The kernel is not in the repository. `scripts/fetch-test-kernel.sh` fetches it.
//! Without it, these tests fail rather than being skipped.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use tivisor::address_map::AddressMap;
use tivisor::bus::{Bus, ConfigChange, DeviceBus};
use tivisor::config_space::{ConfigSpace, Identity};
use tivisor::control::{Control, ControlEnd};
use tivisor::host::Host;
use tivisor::linux::{self, LinuxBoot};
use tivisor::pci::PciRoot;
use tivisor::power::PowerManagement;
use tivisor::serial::{self, Serial};
use tivisor::vcpu::Stop;
use tivisor::vm::{Vm, VmBuilder};

#[macro_use]
mod common;
use common::Kicker;

const MIB: u64 = 1 << 20;
const TIMEOUT: Duration = Duration::from_secs(60);

/// The fetched kernel, or the one that `TIVISOR_TEST_KERNEL` names. Other versions can
/// boot and still fail a test, because they word some messages differently.
fn kernel() -> Vec<u8> {
    let fetched = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.tmp/test-kernel/vmlinuz");
    let path = std::env::var_os("TIVISOR_TEST_KERNEL").map_or(fetched, PathBuf::from);
    std::fs::read(&path).unwrap_or_else(|e| {
        panic!(
            "cannot read the test kernel {}: {e}\nRun scripts/fetch-test-kernel.sh first.",
            path.display()
        )
    })
}

// The only program in the initramfs. A failed system call ends it with the error
// number, and the kernel panic that follows shows that number.
machine_code!(
    init,
    "lea rsi, [rip + 5f]",
    "mov edx, 23",
    "call 2f",
    // Write 100 lines and wait each time until the driver has sent everything.
    "mov ebx, 100",
    "10: lea rsi, [rip + 11f]",
    "mov edx, 22",
    "call 2f",
    "mov eax, 16", // ioctl
    "mov edi, 1",
    "mov esi, 0x5409", // TCSBRK, with an argument that means tcdrain
    "mov edx, 1",
    "call 4f",
    "dec ebx",
    "jnz 10b",
    // Print /proc/interrupts.
    "mov eax, 83", // mkdir
    "lea rdi, [rip + 12f]",
    "xor esi, esi",
    "call 4f",
    "mov eax, 165", // mount
    "lea rdi, [rip + 13f]",
    "lea rsi, [rip + 12f]",
    "mov rdx, rdi",
    "xor r10d, r10d",
    "xor r8d, r8d",
    "call 4f",
    "mov eax, 2", // open
    "lea rdi, [rip + 14f]",
    "xor esi, esi",
    "call 4f",
    "mov ebx, eax",
    "sub rsp, 4096",
    "15: xor eax, eax", // read
    "mov edi, ebx",
    "mov rsi, rsp",
    "mov edx, 4096",
    "call 4f",
    "mov edx, eax",
    "mov rsi, rsp",
    "test eax, eax",
    "jz 16f",
    "call 2f",
    "jmp 15b",
    "16:",
    // Sleep for 100 ms, which needs the timer interrupt.
    "mov eax, 35", // nanosleep
    "lea rdi, [rip + 7f]",
    "xor esi, esi",
    "call 4f",
    "lea rsi, [rip + 6f]",
    "mov edx, 22",
    "call 2f",
    "8: mov eax, 34", // pause
    "syscall",
    "jmp 8b",
    // Writes `edx` bytes at `rsi` to the console.
    "2: mov eax, 1",
    "xor edi, edi",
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
    "5: .ascii \"TiVisor: init started.\\n\"",
    "6: .ascii \"TiVisor: timer works.\\n\"",
    "11: .ascii \"TiVisor: serial test.\\n\"",
    "12: .asciz \"/proc\"",
    "13: .asciz \"proc\"",
    "14: .asciz \"/proc/interrupts\"",
    ".balign 8",
    "7: .quad 0, 100000000",
);

// Reports each press of the power button, and turns the power off after the second.
machine_code!(
    power_init,
    "mov eax, 165", // mount
    "lea rdi, [rip + 13f]",
    "lea rsi, [rip + 12f]",
    "mov rdx, rdi",
    "xor r10d, r10d",
    "xor r8d, r8d",
    "call 4f",
    "mov eax, 2", // open
    "lea rdi, [rip + 14f]",
    "xor esi, esi",
    "call 4f",
    "mov ebx, eax",
    "mov r12d, 2",
    "sub rsp, 4096",
    "lea rsi, [rip + 5f]",
    "mov edx, 16",
    "call 2f",
    "3: xor eax, eax", // read one event
    "mov edi, ebx",
    "mov rsi, rsp",
    "mov edx, 24",
    "call 4f",
    "cmp dword ptr [rsp + 16], 0x740001", // EV_KEY, KEY_POWER
    "jne 3b",
    "cmp dword ptr [rsp + 20], 1", // pressed
    "jne 3b",
    "lea rsi, [rip + 6f]",
    "mov edx, 18",
    "call 2f",
    "dec r12d",
    "jnz 3b",
    // Print /proc/interrupts.
    "mov eax, 83", // mkdir
    "lea rdi, [rip + 15f]",
    "xor esi, esi",
    "call 4f",
    "mov eax, 165", // mount
    "lea rdi, [rip + 16f]",
    "lea rsi, [rip + 15f]",
    "mov rdx, rdi",
    "xor r10d, r10d",
    "xor r8d, r8d",
    "call 4f",
    "mov eax, 2", // open
    "lea rdi, [rip + 17f]",
    "xor esi, esi",
    "call 4f",
    "mov ebx, eax",
    "7: xor eax, eax", // read
    "mov edi, ebx",
    "mov rsi, rsp",
    "mov edx, 4096",
    "call 4f",
    "mov edx, eax",
    "mov rsi, rsp",
    "test eax, eax",
    "jz 8f",
    "call 2f",
    "jmp 7b",
    "8: mov eax, 169", // reboot
    "mov edi, 0xfee1dead",
    "mov esi, 672274793",
    "mov edx, 0x4321fedc", // LINUX_REBOOT_CMD_POWER_OFF
    "call 4f",
    "ud2",
    // Writes `edx` bytes at `rsi` to the console.
    "2: mov eax, 1",
    "xor edi, edi",
    // Makes a system call and ends the program if it fails.
    "4: syscall",
    "test rax, rax",
    "js 9f",
    "ret",
    "9: neg eax",
    "mov edi, eax",
    "mov eax, 60", // exit
    "syscall",
    "5: .ascii \"TiVisor: ready.\\n\"",
    "6: .ascii \"TiVisor: pressed.\\n\"",
    "12: .asciz \"/dev\"",
    "13: .asciz \"devtmpfs\"",
    "14: .asciz \"/dev/input/event0\"",
    "15: .asciz \"/proc\"",
    "16: .asciz \"proc\"",
    "17: .asciz \"/proc/interrupts\"",
);

/// A static ELF executable that consists of `code`.
fn elf(code: &[u8]) -> Vec<u8> {
    const BASE: u64 = 0x40_0000;
    const HEADERS: u64 = 64 + 56;
    let mut file = Vec::new();
    let mut put = |bytes: &[u8]| file.extend_from_slice(bytes);
    // ELF header: 64-bit, little endian, version 1, EXEC, x86-64.
    put(b"\x7fELF\x02\x01\x01\0\0\0\0\0\0\0\0\0");
    put(&2u16.to_le_bytes());
    put(&62u16.to_le_bytes());
    put(&1u32.to_le_bytes());
    put(&(BASE + HEADERS).to_le_bytes()); // entry
    put(&64u64.to_le_bytes()); // offset of the program header
    put(&0u64.to_le_bytes()); // no section headers
    put(&0u32.to_le_bytes());
    for size in [64u16, 56, 1, 0, 0, 0] {
        put(&size.to_le_bytes());
    }
    // Program header: LOAD the whole file, readable and executable.
    put(&1u32.to_le_bytes());
    put(&5u32.to_le_bytes());
    let size = HEADERS + code.len() as u64;
    for value in [0, BASE, BASE, size, size, 0x1000] {
        put(&value.to_le_bytes());
    }
    put(code);
    file
}

/// A cpio archive in the `newc` format with one executable file.
fn cpio(name: &str, content: &[u8]) -> Vec<u8> {
    let mut archive = Vec::new();
    for (name, mode, content) in [(name, 0o100_755, content), ("TRAILER!!!", 0, &[])] {
        archive.extend(b"070701");
        let name_size = name.len() + 1;
        for value in [1, mode, 0, 0, 1, 0, content.len(), 0, 0, 0, 0, name_size, 0] {
            write!(archive, "{value:08X}").unwrap();
        }
        archive.extend(name.as_bytes());
        archive.push(0);
        archive.resize(archive.len().next_multiple_of(4), 0);
        archive.extend(content);
        archive.resize(archive.len().next_multiple_of(4), 0);
    }
    archive
}

struct Channel(mpsc::Sender<Vec<u8>>);

impl Write for Channel {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0.send(data.to_vec()).map_err(io::Error::other)?;
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Counts the accesses to PCI configuration space, and can hide one of the two ways.
#[derive(Default)]
struct PciAccess {
    hide_ports: bool,
    ports: AtomicU32,
    mmconfig: AtomicU32,
}

struct PciWatch<'a>(DeviceBus, &'a PciAccess);

impl PciWatch<'_> {
    /// Whether the access may reach the device.
    fn port(&self, port: u16) -> bool {
        let config = (0xcf8..0xd00).contains(&port);
        if config {
            self.1.ports.fetch_add(1, Ordering::Relaxed);
        }
        !(config && self.1.hide_ports)
    }

    fn mmio(&self, address: u64) {
        if (0xe000_0000..0xf000_0000).contains(&address) {
            self.1.mmconfig.fetch_add(1, Ordering::Relaxed);
        }
    }
}

impl Bus for PciWatch<'_> {
    fn port_read(&self, port: u16, data: &mut [u8]) -> Option<ConfigChange> {
        self.port(port).then(|| self.0.port_read(port, data))?
    }
    fn port_write(&self, port: u16, data: &[u8]) -> Option<ConfigChange> {
        self.port(port).then(|| self.0.port_write(port, data))?
    }
    fn mmio_read(&self, address: u64, data: &mut [u8]) -> Option<ConfigChange> {
        self.mmio(address);
        self.0.mmio_read(address, data)
    }
    fn mmio_write(&self, address: u64, data: &[u8]) -> Option<ConfigChange> {
        self.mmio(address);
        self.0.mmio_write(address, data)
    }
}

/// The host bridge and, in slot 5, a device that no driver uses.
fn pci_root() -> PciRoot {
    let device = ConfigSpace::new(&Identity {
        vendor: 0x1234,
        device: 0x5678,
        class: [0xff, 0, 0],
        ..Identity::default()
    });
    let mut root = PciRoot::new();
    root.add(5, Arc::new(Mutex::new(device))).unwrap();
    root
}

/// How a guest ended.
#[derive(Debug, PartialEq, Eq)]
struct End {
    vcpu: Stop,
    control: ControlEnd,
}

/// Boots until `end` appears in the output. Returns the output.
fn boot_until(
    ram: u64,
    initramfs: &[u8],
    command_line: &str,
    pci: &PciAccess,
    end: &str,
) -> String {
    let watch = |text: &[u8], _: &PowerManagement| text.ends_with(end.as_bytes());
    let (ended, text) = run(ram, initramfs, command_line, pci, watch);
    let stopped = End {
        vcpu: Stop::Requested,
        control: ControlEnd::Unused,
    };
    assert_eq!(ended, stopped, "{text}");
    assert!(text.contains(end), "{end:?} did not appear:\n{text}");
    text
}

/// Boots until the guest ends itself, the time is over, or `watch` returns true. That
/// function is called with all of the output each time there is more.
fn run(
    ram: u64,
    initramfs: &[u8],
    command_line: &str,
    pci: &PciAccess,
    mut watch: impl FnMut(&[u8], &PowerManagement) -> bool + Send,
) -> (End, String) {
    let host = Host::open().expect("these tests need a host that passes `tivisor check`");
    let map = AddressMap::direct_boot(ram).unwrap();
    let vm = VmBuilder::new(&host, &map).unwrap().build();
    let mut vcpu = vm.create_vcpu(0).unwrap();
    let kernel = kernel();
    let source = LinuxBoot {
        kernel: &kernel,
        initramfs,
        command_line: command_line.as_bytes(),
    };
    let load = Instant::now();
    linux::boot(&vm, &mut vcpu, &source).unwrap();
    println!("loaded in {:?}", load.elapsed());

    let (sender, output) = mpsc::channel();
    let (bus, mut editor) = DeviceBus::new(map);
    vm.interrupts().attach(&mut editor).unwrap();
    let power = &PowerManagement::attach(vm.interrupts(), &mut editor).unwrap();
    pci_root().attach(&mut editor).unwrap();
    let irq = vm.interrupts().line(serial::COM1_IRQ);
    let device = Arc::new(Serial::new(Channel(sender), irq));
    editor
        .add_ports(serial::COM1, serial::PORTS, device)
        .unwrap();
    let bus = PciWatch(bus, pci);
    let (handle, control) = Control::new(editor);
    let control = std::thread::spawn(move || control.run());

    let kicker = &Kicker::for_this_thread();
    let (stop, returned) = (&AtomicBool::new(false), &AtomicBool::new(false));
    let start = Instant::now();
    let (vcpu_end, text) = std::thread::scope(|s| {
        let watcher = s.spawn(move || {
            let mut text = Vec::new();
            let mut done = false;
            while !done && !returned.load(Ordering::SeqCst) && start.elapsed() < TIMEOUT {
                if let Ok(data) = output.recv_timeout(Duration::from_millis(100)) {
                    text.extend(data);
                    done = watch(&text, power);
                }
            }
            kicker.stop(stop, returned);
            text.extend(output.try_iter().flatten());
            String::from_utf8_lossy(&text).into_owned()
        });
        let result = vcpu.run(&bus, &handle, stop);
        returned.store(true, Ordering::SeqCst);
        let text = watcher.join().unwrap();
        match result {
            Ok(stop) => (stop, text),
            Err(e) => panic!("{e}\n{text}"),
        }
    });
    println!("{text}\nran for {:?}", start.elapsed());
    drop(handle);
    let end = End {
        vcpu: vcpu_end,
        control: control.join().unwrap(),
    };
    (end, text)
}

const COMMAND_LINE: &str = "console=ttyS0 panic=-1 reboot=t";
const LAST_LINE: &str = "TiVisor: timer works.\r\n";

#[test]
fn linux_runs_a_program_from_the_initramfs() {
    let initramfs = cpio("init", &elf(init()));
    let pci = PciAccess::default();
    let text = boot_until(256 * MIB, &initramfs, COMMAND_LINE, &pci, LAST_LINE);
    let has = |line: &str| assert!(text.contains(line), "no {line:?} in:\n{text}");

    has("TiVisor: init started.\r\n");
    // The driver waited for the end of 100 writes, and each needed an interrupt. If it
    // had fallen back to polling, the count would be lower.
    let counts = text.lines().find(|l| l.ends_with("ttyS0"));
    let counts: Vec<_> = counts
        .expect("ttyS0 has an interrupt")
        .split_whitespace()
        .collect();
    let ["4:", count, "IO-APIC", "4-edge", "ttyS0"] = counts[..] else {
        panic!("{counts:?}");
    };
    assert!(count.parse::<u32>().unwrap() >= 100, "{count}");
    has("IOAPIC[0]: apic_id 0, version 17, address 0xfec00000, GSI 0-23");
    has(&format!("Kernel command line: {COMMAND_LINE}\r\n"));
    has("Hypervisor detected: KVM");
    has("kvm-clock: Using msrs 4b564d01 and 4b564d00");
    has("TSC deadline timer available");
    has("x86/PAT: Configuration [0-7]: WB");
    // Linux 6.9 changed these lines.
    let has_either = |a: &str, b: &str| {
        let found = text.contains(a) || text.contains(b);
        assert!(found, "neither {a:?} nor {b:?} in:\n{text}");
    };
    has_either(
        "Allowing 1 CPUs, 0 hotplug CPUs",
        "Allowing 1 present CPUs plus 0 hotplug CPUs",
    );
    has_either(
        "Max logical packages: 1\r\n",
        "Max. logical packages:   1\r\n",
    );
    for range in [
        "0000000000000000-0x000000000009ffff] usable",
        "00000000000a0000-0x00000000000fffff] reserved",
        "0000000000100000-0x000000000fffffff] usable",
        "00000000e0000000-0x00000000efffffff] reserved",
    ] {
        has(&format!("BIOS-e820: [mem 0x{range}"));
    }
    has("PCI: Using configuration type 1 for base access");
    has("[mem 0xe0000000-0xefffffff] has been reserved");
    finds_the_pci_devices(&text);
    assert!(pci.ports.into_inner() > 0);
    // Linux uses MMCONFIG for the registers after 0xFF.
    assert!(pci.mmconfig.into_inner() > 0);
    for problem in [
        "WARNING:",
        "BUG:",
        "Call Trace",
        "Firmware Bug",
        "Firmware Warn",
        "FW_BUG",
        "MTRR: Disabled",
        "mtrr: your CPUs",
        "Disabled fast string",
        "Marking TSC unstable",
        "Marking clocksource",
        "APIC timer disabled",
        "MADT or MP tables are not detected",
        "nobody cared",
        "ACPI Error",
        "ACPI Warning",
        "ACPI BIOS",
        "ACPI Exception",
        "ACPI: Unable",
        "AcpiEnable",
        "PCI: Fatal",
        "PCI: not using",
        "PCI: Ignoring",
        "conflict",
        "can't claim",
    ] {
        assert!(!text.contains(problem), "{problem:?} in:\n{text}");
    }
}

fn finds_the_pci_devices(text: &str) {
    for line in [
        "for domain 0000 [bus 00-ff]",
        "PCI: Using host bridge windows from ACPI",
        "ACPI: PCI Root Bridge [PCI0] (domain 0000 [bus 00-ff])",
        "pci_bus 0000:00: root bus resource [io  0x1000-0xffff window]",
        "pci_bus 0000:00: root bus resource [mem 0xc0000000-0xdfffffff window]",
        "pci_bus 0000:00: root bus resource [bus 00-ff]",
        "pci 0000:00:00.0: [8086:29c0] type 00 class 0x060000",
        "pci 0000:00:05.0: [1234:5678] type 00 class 0xff0000",
    ] {
        assert!(text.contains(line), "no {line:?} in:\n{text}");
    }
    let count = text.lines().filter(|l| l.contains("] type 0")).count();
    assert_eq!(count, 2, "no other functions in:\n{text}");
}

#[test]
fn linux_finds_the_pci_devices_with_mmconfig_alone() {
    let initramfs = cpio("init", &elf(init()));
    let pci = PciAccess {
        hide_ports: true,
        ..PciAccess::default()
    };
    let text = boot_until(256 * MIB, &initramfs, COMMAND_LINE, &pci, LAST_LINE);
    assert!(!text.contains("PCI: Using configuration type 1"), "{text}");
    finds_the_pci_devices(&text);
}

#[test]
fn linux_receives_the_power_button_twice_and_turns_the_power_off() {
    let initramfs = cpio("init", &elf(power_init()));
    let pci = PciAccess::default();
    let (end, text) = run(256 * MIB, &initramfs, COMMAND_LINE, &pci, |text, power| {
        let count = |line: &[u8]| text.windows(line.len()).filter(|w| *w == line).count();
        let ready = text.ends_with(b"TiVisor: ready.\r\n");
        // The second press only comes after the program has seen the first.
        let first = text.ends_with(b"TiVisor: pressed.\r\n") && count(b"pressed.") == 1;
        if ready || first {
            power.press_power_button();
        }
        false
    });
    let powered_off = End {
        vcpu: Stop::Terminated,
        control: ControlEnd::PoweredOff,
    };
    assert_eq!(end, powered_off, "{text}");
    assert_eq!(text.matches("TiVisor: pressed.").count(), 2, "{text}");
    let sci = text.lines().find(|l| l.ends_with("acpi"));
    let sci: Vec<_> = sci.expect("the SCI").split_whitespace().collect();
    assert_eq!(sci, ["9:", "2", "IO-APIC", "9-fasteoi", "acpi"]);
    assert!(text.contains("ACPI: PM: (supports S0 S5)"), "{text}");
}

#[test]
fn linux_finds_a_large_initramfs_next_to_the_kernel_limit() {
    // RAM ends above the highest address that the kernel allows for an initramfs, and
    // continues above 4 GiB.
    let mut initramfs = cpio("init", &elf(init()));
    initramfs.resize(64 << 20, 0);
    let pci = PciAccess::default();
    let text = boot_until(4096 * MIB, &initramfs, COMMAND_LINE, &pci, LAST_LINE);
    for line in [
        "RAMDISK: [mem 0x7c000000-0x7fffffff]",
        "0000000100000000-0x000000013fffffff] usable",
    ] {
        assert!(text.contains(line), "no {line:?} in:\n{text}");
    }
}

// Stands for a kernel. It sits at the 64-bit entry point and stores the state in which
// it was started at 0x8000.
machine_code!(
    report_state,
    "mov edi, 0x8000",
    "mov [rdi], rsi",
    "mov eax, cs",
    "mov [rdi + 8], eax",
    "mov eax, ds",
    "mov [rdi + 12], eax",
    "mov eax, es",
    "mov [rdi + 16], eax",
    "mov eax, ss",
    "mov [rdi + 20], eax",
    "fnstcw [rdi + 24]",
    "mov rax, cr4",
    "or eax, 0x200", // OSFXSR, which SSE instructions need
    "mov cr4, rax",
    "stmxcsr [rdi + 28]",
    "mov ecx, 0x2ff", // MTRR default type
    "rdmsr",
    "mov [rdi + 32], eax",
    "mov ecx, 0x1a0", // IA32_MISC_ENABLE
    "rdmsr",
    "mov [rdi + 36], eax",
    "mov ebx, 0xfee00000", // LAPIC
    "mov eax, [rbx + 0x350]",
    "mov [rdi + 40], eax",
    "mov eax, [rbx + 0x360]",
    "mov [rdi + 44], eax",
    // Load the segments again, which reads the GDT.
    "mov eax, 0x18",
    "mov ds, eax",
    "mov ss, eax",
    "mov esp, 0x9000",
    "pushfq",
    "pop rax",
    "mov [rdi + 48], rax",
    "push 0x10",
    "lea rax, [rip + 2f]",
    "push rax",
    "retfq",
    "2: out 0xf4, al",
);

/// Ends the guest at its first port write.
struct EndBus;

impl Bus for EndBus {
    fn port_read(&self, _: u16, _: &mut [u8]) -> Option<ConfigChange> {
        None
    }
    fn port_write(&self, _: u16, _: &[u8]) -> Option<ConfigChange> {
        Some(ConfigChange::Reset)
    }
    fn mmio_read(&self, _: u64, _: &mut [u8]) -> Option<ConfigChange> {
        None
    }
    fn mmio_write(&self, _: u64, _: &[u8]) -> Option<ConfigChange> {
        None
    }
}

/// The real kernel with `code` at its 64-bit entry point.
fn kernel_with(code: &[u8]) -> Vec<u8> {
    let mut kernel = kernel();
    let entry = (usize::from(kernel[0x1f1]) + 1) * 512 + 0x200;
    kernel[entry..entry + code.len()].copy_from_slice(code);
    kernel
}

#[test]
fn kernel_starts_in_the_documented_state() {
    let host = Host::open().expect("these tests need a host that passes `tivisor check`");
    let map = AddressMap::direct_boot(256 * MIB).unwrap();
    let vm = VmBuilder::new(&host, &map).unwrap().build();
    let mut vcpu = vm.create_vcpu(0).unwrap();
    let source = LinuxBoot {
        kernel: &kernel_with(report_state()),
        initramfs: b"initramfs",
        command_line: b"some options",
    };
    linux::boot(&vm, &mut vcpu, &source).unwrap();
    // The control thread does not run, so the request of `EndBus` ends the guest.
    let (handle, _) = Control::new(DeviceBus::new(map).1);
    let stop = vcpu.run(&EndBus, &handle, &AtomicBool::new(false));
    assert_eq!(stop.unwrap_or_else(|e| panic!("{e}")), Stop::Terminated);

    let state = read::<56>(&vm, 0x8000);
    let at = |offset: usize| u32::from_le_bytes(state[offset..offset + 4].try_into().unwrap());
    assert_eq!([at(8), at(12), at(16), at(20)], [0x10, 0x18, 0x18, 0x18]);
    assert_eq!(at(24) & 0xffff, 0x37f, "x87 control word");
    assert_eq!(at(28), 0x1f80, "MXCSR");
    assert_eq!(at(32), 0x806, "MTRRs are enabled and write-back");
    assert_eq!(at(36) & 1, 1, "fast string operations");
    assert_eq!(at(40), 0x700, "LINT0 is ExtINT");
    assert_eq!(at(44), 0x400, "LINT1 is NMI");
    assert_eq!(at(48) & 0x200, 0, "interrupts are disabled");

    // RSI points to the zero page, which points to everything else.
    let zero_page = read::<4096>(&vm, at(0).into());
    let pointer = |offset: usize| {
        let bytes = zero_page[offset..offset + 4].try_into().unwrap();
        u64::from(u32::from_le_bytes(bytes))
    };
    assert_eq!(&read(&vm, pointer(0x218)), b"initramfs");
    assert_eq!(pointer(0x21c), 9);
    assert_eq!(&read(&vm, pointer(0x228)), b"some options\0");
    assert_eq!(&read(&vm, pointer(0x070)), b"RSD PTR ");
}

fn read<const N: usize>(vm: &Vm, address: u64) -> [u8; N] {
    let mut data = [0; N];
    vm.read_ram(address, &mut data).unwrap();
    data
}

// Accesses random places in and around configuration space in every width, 20000 times.
// Then stores the ID of the host bridge as both ways return it, and resets the VM.
machine_code!(
    random_accesses,
    "mov esp, 0x9000",
    "mov r8, 0x9e3779b97f4a7c15",
    "mov r9d, 20000",
    "2: mov rax, r8", // xorshift
    "shl rax, 13",
    "xor r8, rax",
    "mov rax, r8",
    "shr rax, 7",
    "xor r8, rax",
    "mov rax, r8",
    "shl rax, 17",
    "xor r8, rax",
    // MMCONFIG: anywhere, or near the host bridge. The offsets are not aligned, so
    // accesses cross registers, pages and the ends of the range.
    "mov ebx, r8d",
    "and ebx, 0xfffffff",
    "bt r8, 40",
    "jc 3f",
    "and ebx, 0x1fff",
    "3: mov eax, 0xdffffff8",
    "add rbx, rax",
    "mov al, [rbx]",
    "mov ax, [rbx]",
    "mov eax, [rbx]",
    "mov rax, [rbx]",
    "mov [rbx], r8b",
    "mov [rbx], r8w",
    "mov [rbx], r8d",
    "mov [rbx], r8",
    // Ports 0xCF0 to 0xD0F, except for the byte that resets the VM.
    "mov edx, r8d",
    "shr edx, 12",
    "and edx, 0x1f",
    "add edx, 0xcf0",
    "call 5f",
    // The data register with a valid address.
    "mov eax, r8d",
    "and eax, 0x1ffff",
    "or eax, 0x80000000",
    "mov edx, 0xcf8",
    "out dx, eax",
    "mov edx, r8d",
    "shr edx, 20",
    "and edx, 3",
    "add edx, 0xcfc",
    "call 5f",
    "dec r9d",
    "jnz 2b",
    "mov edi, 0x8000",
    "mov edx, 0xcf8",
    "mov eax, 0x80000000",
    "out dx, eax",
    "mov edx, 0xcfc",
    "in eax, dx",
    "mov [rdi], eax",
    "mov ebx, 0xe0000000",
    "mov eax, [rbx]",
    "mov [rdi + 4], eax",
    "mov edx, 0xcf9",
    "mov al, 6",
    "out dx, al",
    "mov dword ptr [rdi], 0", // must not run
    "ud2",
    // Reads and writes the port in `edx`.
    "5: in al, dx",
    "in ax, dx",
    "in eax, dx",
    "mov eax, r8d",
    "out dx, ax",
    "out dx, eax",
    "cmp edx, 0xcf9",
    "je 6f",
    "out dx, al",
    "6: ret",
);

#[test]
fn random_configuration_accesses_do_not_stop_the_vm() {
    let (sender, finished) = mpsc::channel();
    // A guest that hangs fails the test instead of blocking it.
    std::thread::spawn(move || {
        let host = Host::open().expect("these tests need a host that passes `tivisor check`");
        let map = AddressMap::direct_boot(256 * MIB).unwrap();
        let vm = VmBuilder::new(&host, &map).unwrap().build();
        let mut vcpu = vm.create_vcpu(0).unwrap();
        let source = LinuxBoot {
            kernel: &kernel_with(random_accesses()),
            initramfs: &[],
            command_line: b"",
        };
        linux::boot(&vm, &mut vcpu, &source).unwrap();
        let (bus, mut editor) = DeviceBus::new(map);
        pci_root().attach(&mut editor).unwrap();
        let (handle, control) = Control::new(editor);
        let control = std::thread::spawn(move || control.run());
        let stop = vcpu.run(&bus, &handle, &AtomicBool::new(false));
        let end = End {
            vcpu: stop.unwrap_or_else(|e| panic!("{e}")),
            control: control.join().unwrap(),
        };
        sender.send((end, read::<8>(&vm, 0x8000))).unwrap();
    });
    let (end, ids) = finished.recv_timeout(TIMEOUT).expect("the guest ends");
    let reset = End {
        vcpu: Stop::Terminated,
        control: ControlEnd::ResetRequested,
    };
    assert_eq!(end, reset);
    let id = [0x86, 0x80, 0xc0, 0x29];
    assert_eq!(ids, *[id, id].as_flattened());
}
