//! Runs small guests on the real KVM.
//!
//! These tests fail, rather than being skipped, when `/dev/kvm` is unavailable.
//! `cargo test --lib` runs only the tests that do not need KVM.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use kvm_bindings::{
    KVM_EXIT_DEBUG, KVM_GUESTDBG_ENABLE, KVM_GUESTDBG_USE_SW_BP, KVM_MP_STATE_RUNNABLE,
    kvm_guest_debug, kvm_mp_state,
};
use tivisor::address_map::{AddressMap, Region, RegionKind};
use tivisor::bus::{Bus, ConfigChange, DeviceBus};
use tivisor::config_space::{Bar, BarKind, ConfigSpace, Decoding, Identity};
use tivisor::control::{Control, ControlEnd, ControlHandle};
use tivisor::host::Host;
use tivisor::pci::{IoCompletion, PciFunction, PciRoot, SlowOperations, StopCompletion};
use tivisor::range_map::AddressRange;
use tivisor::stop::StopHandle;
use tivisor::topology::Topology;
use tivisor::vcpu::{ExitReason, Registers, Stop, Vcpu};
use tivisor::vm::{Vm, VmBuilder, VmError};

#[macro_use]
mod common;
#[path = "common/measure.rs"]
mod measure;
#[path = "common/stuck.rs"]
mod stuck;
#[path = "common/wait.rs"]
mod wait;

const RAM_SIZE: u64 = 0x1_0000;
const CODE: u64 = 0x1000;
const DATA: u64 = 0x2000;
/// Segment and address of a range without RAM.
const MMIO_SEGMENT: u16 = 0xd000;
const MMIO: u64 = 0xd_0000;
const PORT: u16 = 0x3f8;
/// A write to this port ends the test guests. HLT cannot, because KVM handles it.
const END_PORT: u16 = 0xf4;

/// Defines a function that returns position-independent 16-bit guest code.
macro_rules! guest_code {
    ($name:ident, $($line:literal),+ $(,)?) => {
        machine_code!($name, ".code16", $($line),+);
    };
}

fn vm_with(map: &AddressMap) -> Vm {
    vm_with_vcpus(map, 1)
}

fn vm_with_vcpus(map: &AddressMap, vcpus: u32) -> Vm {
    let host = Host::open().expect("these tests need a host that passes `tivisor check`");
    VmBuilder::new(&host, map, Topology::one_package(vcpus))
        .unwrap()
        .build()
}

/// A VM with nothing but `RAM_SIZE` bytes of RAM at address 0.
fn vm() -> Vm {
    small_vm(1)
}

fn small_vm(vcpus: u32) -> Vm {
    let ram = Region {
        range: AddressRange::new(0, RAM_SIZE).unwrap(),
        kind: RegionKind::Ram,
    };
    vm_with_vcpus(&AddressMap::new([ram]).unwrap(), vcpus)
}

/// A handle for guests whose devices never ask for a change. Any request ends with
/// [`Stop::Terminated`].
fn no_control() -> ControlHandle {
    let map = AddressMap::new([]).unwrap();
    Control::new(DeviceBus::new(map).1).0
}

/// The last vCPU of `vm`, prepared by [`start_at`].
fn vcpu(vm: &Vm, code: &[u8], change: impl FnOnce(&mut Registers)) -> Vcpu {
    let mut vcpu = vm.create_vcpus().unwrap().pop().unwrap();
    start_at(vm, &mut vcpu, code, change);
    vcpu
}

/// Puts a vCPU into real mode at `code`, with DS=0, ES=`MMIO_SEGMENT` and DX=`PORT`.
fn start_at(vm: &Vm, vcpu: &mut Vcpu, code: &[u8], change: impl FnOnce(&mut Registers)) {
    vm.write_ram(CODE, code).unwrap();
    let mut r = vcpu.registers().unwrap();
    r.special.cs.selector = 0;
    r.special.cs.base = 0;
    r.special.es.selector = MMIO_SEGMENT;
    r.special.es.base = MMIO;
    r.general.rip = CODE;
    r.general.rflags = 2;
    r.general.rsp = RAM_SIZE - 0x10;
    r.general.rsi = DATA;
    r.general.rdx = PORT.into();
    change(&mut r);
    vcpu.set_registers(&r).unwrap();
}

/// Runs the guest until it writes to `END_PORT`.
fn run_to_end(vcpu: &mut Vcpu, bus: &dyn Bus) {
    let bus = EndPort(bus, AtomicBool::new(false));
    let stop = vcpu
        .run(&bus, &no_control())
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(stop, Stop::Terminated);
    assert!(bus.1.into_inner(), "something else ended the guest");
}

/// Handles `END_PORT` and passes everything else on. The flag is set at the end.
struct EndPort<'a>(&'a dyn Bus, AtomicBool);

impl Bus for EndPort<'_> {
    fn port_read(&self, port: u16, data: &mut [u8]) -> Option<ConfigChange> {
        self.0.port_read(port, data)
    }
    fn port_write(&self, port: u16, data: &[u8]) -> Option<ConfigChange> {
        if port == END_PORT {
            self.1.store(true, Ordering::Relaxed);
            // `no_control` answers any request by ending the run.
            return Some(ConfigChange::Reset);
        }
        self.0.port_write(port, data)
    }
    fn mmio_read(&self, address: u64, data: &mut [u8]) -> Option<ConfigChange> {
        self.0.mmio_read(address, data)
    }
    fn mmio_write(&self, address: u64, data: &[u8]) -> Option<ConfigChange> {
        self.0.mmio_write(address, data)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Access {
    PortRead(u16, usize),
    PortWrite(u16, Vec<u8>),
    MmioRead(u64, usize),
    MmioWrite(u64, Vec<u8>),
}
use Access::*;

/// Records accesses. Ports return a counter, MMIO behaves like memory.
struct TestBus {
    log: RefCell<Vec<Access>>,
    next_port_byte: RefCell<u8>,
    mmio: RefCell<Vec<u8>>,
}

impl TestBus {
    fn new() -> Self {
        Self {
            log: RefCell::default(),
            next_port_byte: RefCell::new(0x11),
            mmio: RefCell::new((0..0x2000u32).map(|i| (i * 7 + 3) as u8).collect()),
        }
    }

    fn log(&self) -> Vec<Access> {
        self.log.borrow().clone()
    }

    fn port_output(&self) -> Vec<u8> {
        let mut output = Vec::new();
        for access in self.log.borrow().iter() {
            if let PortWrite(PORT, data) = access {
                output.extend(data);
            }
        }
        output
    }
}

impl Bus for TestBus {
    fn port_read(&self, port: u16, data: &mut [u8]) -> Option<ConfigChange> {
        for byte in data.iter_mut() {
            *byte = self.next_port_byte.replace_with(|b| b.wrapping_add(0x11));
        }
        self.log.borrow_mut().push(PortRead(port, data.len()));
        None
    }

    fn port_write(&self, port: u16, data: &[u8]) -> Option<ConfigChange> {
        self.log.borrow_mut().push(PortWrite(port, data.to_vec()));
        None
    }

    fn mmio_read(&self, address: u64, data: &mut [u8]) -> Option<ConfigChange> {
        let start = (address - MMIO) as usize;
        data.copy_from_slice(&self.mmio.borrow()[start..start + data.len()]);
        self.log.borrow_mut().push(MmioRead(address, data.len()));
        None
    }

    fn mmio_write(&self, address: u64, data: &[u8]) -> Option<ConfigChange> {
        let start = (address - MMIO) as usize;
        self.mmio.borrow_mut()[start..start + data.len()].copy_from_slice(data);
        self.log
            .borrow_mut()
            .push(MmioWrite(address, data.to_vec()));
        None
    }
}

/// No device at any address.
struct EmptyBus;

impl Bus for EmptyBus {
    fn port_read(&self, _: u16, _: &mut [u8]) -> Option<ConfigChange> {
        None
    }
    fn port_write(&self, _: u16, _: &[u8]) -> Option<ConfigChange> {
        None
    }
    fn mmio_read(&self, _: u64, _: &mut [u8]) -> Option<ConfigChange> {
        None
    }
    fn mmio_write(&self, _: u64, _: &[u8]) -> Option<ConfigChange> {
        None
    }
}

guest_code!(
    print_string,
    "2: lodsb",
    "test al, al",
    "jz 3f",
    "out dx, al",
    "jmp 2b",
    "3: out 0xf4, al",
);

#[test]
fn guest_prints_a_string() {
    let vm = vm();
    vm.write_ram(DATA, b"Hello from TiVisor\n\0").unwrap();
    let mut vcpu = vcpu(&vm, print_string(), |_| {});
    let bus = TestBus::new();

    run_to_end(&mut vcpu, &bus);
    assert_eq!(bus.port_output(), b"Hello from TiVisor\n");
}

guest_code!(
    port_round_trip,
    "in al, dx",
    "out dx, al",
    "in ax, dx",
    "out dx, ax",
    "in eax, dx",
    "out dx, eax",
    "mov [si], eax",
    "out 0xf4, al",
);

#[test]
fn port_values_match_in_both_directions() {
    let vm = vm();
    let mut vcpu = vcpu(&vm, port_round_trip(), |_| {});
    let bus = TestBus::new();

    run_to_end(&mut vcpu, &bus);
    assert_eq!(
        bus.log(),
        [
            PortRead(PORT, 1),
            PortWrite(PORT, vec![0x11]),
            PortRead(PORT, 2),
            PortWrite(PORT, vec![0x22, 0x33]),
            PortRead(PORT, 4),
            PortWrite(PORT, vec![0x44, 0x55, 0x66, 0x77]),
        ]
    );
    let mut in_ram = [0; 4];
    vm.read_ram(DATA, &mut in_ram).unwrap();
    assert_eq!(in_ram, [0x44, 0x55, 0x66, 0x77]);
}

guest_code!(
    port_strings,
    "mov cx, 3",
    "rep outsw",
    "push ds",
    "pop es",
    "mov di, 0x3000",
    "mov cx, 5",
    "rep insb",
    "out 0xf4, al",
);

#[test]
fn string_port_access_is_split_into_elements() {
    let vm = vm();
    vm.write_ram(DATA, &[1, 2, 3, 4, 5, 6]).unwrap();
    let mut vcpu = vcpu(&vm, port_strings(), |_| {});
    let bus = TestBus::new();

    run_to_end(&mut vcpu, &bus);
    let mut expected = vec![
        PortWrite(PORT, vec![1, 2]),
        PortWrite(PORT, vec![3, 4]),
        PortWrite(PORT, vec![5, 6]),
    ];
    expected.extend([const { PortRead(PORT, 1) }; 5]);
    assert_eq!(bus.log(), expected);
    let mut in_ram = [0; 5];
    vm.read_ram(0x3000, &mut in_ram).unwrap();
    assert_eq!(in_ram, [0x11, 0x22, 0x33, 0x44, 0x55]);
}

guest_code!(
    mmio_copy,
    "mov al, es:[0x10]",
    "mov es:[0x20], al",
    "mov ax, es:[0x12]",
    "mov es:[0x22], ax",
    "mov eax, es:[0x14]",
    "mov es:[0x24], eax",
    "out 0xf4, al",
);

#[test]
fn mmio_values_match_in_both_directions() {
    let vm = vm();
    let mut vcpu = vcpu(&vm, mmio_copy(), |_| {});
    let bus = TestBus::new();
    let source = bus.mmio.borrow()[0x10..0x18].to_vec();

    run_to_end(&mut vcpu, &bus);
    assert_eq!(
        bus.log(),
        [
            MmioRead(MMIO + 0x10, 1),
            MmioWrite(MMIO + 0x20, source[..1].to_vec()),
            MmioRead(MMIO + 0x12, 2),
            MmioWrite(MMIO + 0x22, source[2..4].to_vec()),
            MmioRead(MMIO + 0x14, 4),
            MmioWrite(MMIO + 0x24, source[4..].to_vec()),
        ]
    );
}

guest_code!(
    mmio_across_pages,
    "mov eax, es:[0xffe]",
    "mov es:[0xffd], eax",
    "out 0xf4, al",
);

#[test]
fn mmio_across_a_page_boundary_needs_several_exits() {
    let vm = vm();
    let mut vcpu = vcpu(&vm, mmio_across_pages(), |_| {});
    let bus = TestBus::new();
    let source = bus.mmio.borrow()[0xffe..0x1002].to_vec();

    run_to_end(&mut vcpu, &bus);
    assert_eq!(bus.mmio.borrow()[0xffd..0x1001], source);
    assert!(bus.log().len() > 2, "{:?}", bus.log());
}

guest_code!(
    read_nothing,
    "out dx, eax",
    "in eax, dx",
    "mov [si], eax",
    "mov es:[0], ebx",
    "mov eax, es:[0]",
    "mov [si + 4], eax",
    "out 0xf4, al",
);

#[test]
fn reads_without_a_device_return_ones() {
    let vm = vm();
    let mut vcpu = vcpu(&vm, read_nothing(), |r| {
        r.general.rax = 0x1234_5678;
        r.general.rbx = 0x1234_5678;
    });

    run_to_end(&mut vcpu, &EmptyBus);
    let mut in_ram = [0; 8];
    vm.read_ram(DATA, &mut in_ram).unwrap();
    assert_eq!(in_ram, [0xff; 8]);
}

// Sends INIT and then SIPI for `CODE` + 0x1000 to APIC ID 3, through the x2APIC.
guest_code!(
    start_ap,
    "mov ecx, 0x1b",
    "rdmsr",
    "or eax, 0x400",
    "wrmsr",
    "mov ecx, 0x830",
    "mov edx, 3",
    "mov eax, 0x4500",
    "wrmsr",
    "mov eax, 0x4602",
    "wrmsr",
    "out 0xf4, al",
);

guest_code!(
    read_cpuid,
    "mov si, 0x3000",
    "mov eax, 1",
    "cpuid",
    "mov [si], ebx",
    "mov [si + 4], ecx",
    "mov eax, 0xb",
    "mov ecx, 1",
    "cpuid",
    "mov [si + 8], ebx",
    "mov [si + 12], edx",
    "out 0xf4, al",
);

#[test]
fn started_ap_sees_its_id_and_topology() {
    let vm = small_vm(4);
    let mut vcpus = vm.create_vcpus().unwrap();
    let mut ap = vcpus.pop().unwrap();
    let mut bsp = vcpus.swap_remove(0);
    start_at(&vm, &mut bsp, start_ap(), |_| {});
    vm.write_ram(CODE + 0x1000, read_cpuid()).unwrap();

    // The AP waits in KVM until the other vCPU starts it.
    let (sender, finished) = mpsc::channel();
    std::thread::spawn(move || {
        run_to_end(&mut ap, &EmptyBus);
        sender.send(()).unwrap();
    });
    run_to_end(&mut bsp, &EmptyBus);
    finished.recv_timeout(TIMEOUT).expect("the AP must run");

    let mut in_ram = [0; 16];
    vm.read_ram(0x3000, &mut in_ram).unwrap();
    assert_eq!(in_ram[3], 3, "initial APIC ID");
    assert_eq!(in_ram[7] & 0x81, 0x81, "hypervisor and TSC deadline timer");
    assert_eq!(in_ram[8..12], [4, 0, 0, 0], "threads in the package");
    assert_eq!(in_ram[12..], [3, 0, 0, 0], "x2APIC ID");
}

// Tries to set the bits in EBX of CR4, and those in EDI of an MSR. Counts exceptions, and
// stores the counts after each of the two. The handler skips an instruction of 3 bytes for
// CR4 and of 2 bytes for the MSR.
guest_code!(
    enable_feature,
    "xor bp, bp",
    "mov eax, cr4",
    "or eax, ebx",
    "mov cr4, eax",
    "mov [si], bp",
    "mov word ptr [si + 4], 2",
    "rdmsr",
    "or eax, edi",
    "wrmsr",
    "mov [si + 2], bp",
    "out 0xf4, al",
);

// The handler of the general protection fault. In real mode it gets no error code.
guest_code!(
    skip_instruction,
    "inc bp",
    "push bp",
    "mov bp, sp",
    "push ax",
    "mov ax, [si + 4]",
    "add [bp + 2], ax",
    "pop ax",
    "pop bp",
    "iret",
);

/// The guest cannot enable what its CPUID does not show.
///
/// If the CPU of the host lacks a feature, this succeeds without the CPUID too. The Xeon
/// that the tests ran on has VMX, but no SVM and no CET, so only VMX shows the effect there.
#[test]
fn hidden_features_cannot_be_enabled() {
    const PCE: u64 = 1 << 8;
    const VMXE: u64 = 1 << 13;
    const CET: u64 = 1 << 23;
    const EFER: u64 = 0xc000_0080;
    const SVME: u64 = 1 << 12;
    const LBR_SELECT: u64 = 0x1c8;
    // What the guest sets, and the number of exceptions for CR4 and for the MSR, which the
    // guest reads first.
    for (cr4, msr, bits, expected) in [
        (PCE, EFER, 1, [0, 0]), // SCE. Both are available.
        (VMXE, EFER, SVME, [1, 1]),
        (CET, LBR_SELECT, 1, [1, 2]),
    ] {
        let vm = vm();
        let mut vcpu = vcpu(&vm, enable_feature(), |r| {
            r.general.rbx = cr4;
            r.general.rcx = msr;
            r.general.rdi = bits;
        });
        // The entry of the vector table: offset, segment.
        let handler = 0x3000u32;
        vm.write_ram(13 * 4, &handler.to_le_bytes()).unwrap();
        vm.write_ram(handler.into(), skip_instruction()).unwrap();
        vm.write_ram(DATA + 4, &3u16.to_le_bytes()).unwrap();
        run_to_end(&mut vcpu, &EmptyBus);
        let mut faults = [0; 4];
        vm.read_ram(DATA, &mut faults).unwrap();
        let faults = [[faults[0], faults[1]], [faults[2], faults[3]]].map(u16::from_le_bytes);
        assert_eq!(
            faults,
            [expected[0], expected[0] + expected[1]],
            "CR4 {cr4:#x}, MSR {msr:#x}"
        );
    }
}

guest_code!(halt, "hlt");

/// If the request does not end the run, nothing else would, so this runs on another thread.
#[test]
fn halted_guest_can_be_stopped() {
    stuck::run_or_fail(stop_halted_guest);
}

fn stop_halted_guest() {
    let vm = vm();
    let mut vcpu = vcpu(&vm, halt(), |_| {});
    let stop = &vcpu.stop_handle();
    let mut wait = Duration::from_millis(50);
    loop {
        let returned = &AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(move || {
                std::thread::sleep(wait);
                let returned_early = returned.load(Ordering::SeqCst);
                stop.request();
                assert!(!returned_early, "HLT alone ended the run");
            });
            let result = vcpu.run(&EmptyBus, &no_control());
            returned.store(true, Ordering::SeqCst);
            assert_eq!(result.unwrap(), Stop::Requested);
        });
        let rip = vcpu.registers().unwrap().general.rip;
        if rip == CODE + 1 {
            break;
        }
        // On a busy host, the request can come before the guest has executed anything.
        assert_eq!(rip, CODE);
        stop.withdraw();
        wait *= 2;
        assert!(wait < TIMEOUT, "the guest does not reach HLT");
    }
}

guest_code!(invalid_instruction, "ud2");

#[test]
fn triple_fault_is_an_error_with_registers() {
    let vm = vm();
    let mut vcpu = vcpu(&vm, invalid_instruction(), |r| {
        r.general.rbx = 0xabcd;
        // Without a usable IDT, the exception becomes a triple fault.
        r.special.idt.limit = 0;
    });

    let error = vcpu
        .run(&EmptyBus, &no_control())
        .expect_err("a triple fault is not a normal end");
    assert_eq!(error.reason, ExitReason::TripleFault);
    assert_eq!(error.registers.as_ref().unwrap().general.rip, CODE);
    let text = error.to_string();
    assert!(text.contains("vCPU 0 stopped: triple fault"), "{text}");
    assert!(text.contains("rbx  000000000000abcd"), "{text}");
}

// The last byte is a far return with 16-bit operands. The assembler picks 32 bits
// for `retf`.
guest_code!(jump_to_mmio, "push es", "push 0", ".byte 0xcb");

#[test]
fn internal_error_is_an_error_with_registers() {
    let vm = vm();
    let mut vcpu = vcpu(&vm, jump_to_mmio(), |_| {});

    // KVM cannot fetch instructions from an address without RAM.
    let error = vcpu
        .run(&EmptyBus, &no_control())
        .expect_err("the guest cannot continue");
    assert!(
        matches!(error.reason, ExitReason::InternalError { .. }),
        "{error}"
    );
    let registers = error.registers.as_ref().unwrap();
    assert_eq!(registers.special.cs.base, MMIO);
    assert!(error.to_string().contains("KVM internal error"));
}

guest_code!(end, "out 0xf4, al");

guest_code!(
    send_smi,
    "mov ecx, 0x1b",
    "rdmsr",
    "or eax, 0x400", // x2APIC mode
    "wrmsr",
    "mov ecx, 0x830",
    "xor edx, edx",
    "mov eax, 0x4200", // SMI, to itself
    "wrmsr",
    "out 0xf4, al",
);

#[test]
fn an_smi_is_an_error_with_its_reason() {
    let (vm, other) = (vm(), vm());
    let mut other = vcpu(&other, end(), |_| {});
    let mut vcpu = vcpu(&vm, send_smi(), |_| {});
    for _ in 0..2 {
        let error = vcpu
            .run(&EndPort(&EmptyBus, AtomicBool::new(false)), &no_control())
            .expect_err("the guest cannot continue");
        assert_eq!(error.reason, ExitReason::SmiWithoutSmm);
        let text = error.to_string();
        assert!(
            text.contains("vCPU 0 stopped: the guest caused an SMI"),
            "{text}"
        );
        assert!(text.contains("registers are unavailable"), "{text}");
    }
    run_to_end(&mut other, &EmptyBus);
    run_to_end(&mut self::vcpu(&self::vm(), end(), |_| {}), &EmptyBus);
}

/// Switches to 64-bit mode with the first 2 MiB mapped to the same addresses.
fn enter_long_mode(vm: &Vm, r: &mut Registers) {
    const PRESENT_WRITABLE: u64 = 0b11;
    const LARGE_PAGE: u64 = 1 << 7;
    for (table, entry) in [
        (0x4000, 0x5000 | PRESENT_WRITABLE),
        (0x5000, 0x6000 | PRESENT_WRITABLE),
        (0x6000, LARGE_PAGE | PRESENT_WRITABLE),
    ] {
        vm.write_ram(table, &u64::to_le_bytes(entry)).unwrap();
    }
    r.special.cr3 = 0x4000;
    r.special.cr4 = 1 << 5; // PAE
    r.special.cr0 = 1 << 31 | 1; // PG, PE
    r.special.efer = 1 << 10 | 1 << 8; // LMA, LME
    r.special.cs.l = 1;
}

/// Makes breakpoints of the vCPU exit to the VMM, and lets it run without INIT/SIPI.
///
/// TiVisor enables nothing that causes an exit which it does not handle, and offers no
/// way to do so. The test therefore finds the descriptor of the vCPU by its name.
fn exit_on_breakpoints(id: u32) {
    let name = format!("anon_inode:kvm-vcpu:{id}");
    let mut descriptors = std::fs::read_dir("/proc/self/fd").unwrap().flatten();
    let entry = descriptors
        .find(|e| std::fs::read_link(e.path()).is_ok_and(|l| l.as_os_str() == name.as_str()))
        .expect("the vCPU has a descriptor");
    let fd: i32 = entry.file_name().to_str().unwrap().parse().unwrap();
    let debug = kvm_guest_debug {
        control: KVM_GUESTDBG_ENABLE | KVM_GUESTDBG_USE_SW_BP,
        ..Default::default()
    };
    let state = kvm_mp_state {
        mp_state: KVM_MP_STATE_RUNNABLE,
    };
    const KVM_SET_GUEST_DEBUG: libc::c_ulong = 0x4048_ae9b;
    const KVM_SET_MP_STATE: libc::c_ulong = 0x4004_ae99;
    // SAFETY: `fd` belongs to a vCPU that the caller keeps, and each argument has the
    // type that its request reads.
    unsafe {
        assert_eq!(libc::ioctl(fd, KVM_SET_GUEST_DEBUG, &debug), 0);
        assert_eq!(libc::ioctl(fd, KVM_SET_MP_STATE, &state), 0);
    }
}

guest_code!(breakpoint, "int3");

#[test]
fn unexpected_exit_is_an_error_with_registers() {
    // No other test in this process uses this ID.
    const ID: u32 = 77;
    let vm = small_vm(ID + 1);
    let mut vcpu = vcpu(&vm, breakpoint(), |r| r.general.rbx = 0xabcd);
    exit_on_breakpoints(ID);

    let error = vcpu
        .run(&EmptyBus, &no_control())
        .expect_err("the exit is not handled");
    let ExitReason::Unexpected { number, detail } = &error.reason else {
        panic!("{error}");
    };
    assert_eq!(*number, KVM_EXIT_DEBUG);
    assert!(detail.starts_with("Debug("), "{detail}");
    assert_eq!(error.registers.as_ref().unwrap().general.rbx, 0xabcd);
}

guest_code!(
    wait_for_flag,
    "out dx, al",
    "2: cmp byte ptr [si], 0",
    "je 2b",
    "out dx, al",
    "out 0xf4, al",
);

/// Reports each port write through a channel.
struct NotifyBus(mpsc::Sender<()>);

impl Bus for NotifyBus {
    fn port_read(&self, _: u16, _: &mut [u8]) -> Option<ConfigChange> {
        None
    }
    fn port_write(&self, _: u16, _: &[u8]) -> Option<ConfigChange> {
        self.0.send(()).unwrap();
        None
    }
    fn mmio_read(&self, _: u64, _: &mut [u8]) -> Option<ConfigChange> {
        None
    }
    fn mmio_write(&self, _: u64, _: &[u8]) -> Option<ConfigChange> {
        None
    }
}

const TIMEOUT: Duration = Duration::from_secs(10);

static SIGNALS: AtomicU32 = AtomicU32::new(0);

extern "C" fn count_signal(_: libc::c_int) {
    SIGNALS.fetch_add(1, Ordering::SeqCst);
}

/// Sends a signal that does not belong to TiVisor to a thread that is known to be
/// running.
struct Kicker(libc::pthread_t);

impl Kicker {
    /// Installs the handler and targets the calling thread.
    fn for_this_thread() -> Self {
        // SAFETY: an all-zero `sigaction` is valid, and the handler only uses an
        // atomic, which is allowed in a signal handler.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = count_signal as extern "C" fn(libc::c_int) as usize;
            assert_eq!(
                libc::sigaction(libc::SIGUSR2, &action, std::ptr::null_mut()),
                0
            );
            Self(libc::pthread_self())
        }
    }

    fn kick(&self) {
        // SAFETY: callers send only from scoped threads, which the target joins.
        assert_eq!(unsafe { libc::pthread_kill(self.0, libc::SIGUSR2) }, 0);
    }
}

/// Ends the run of the guest also if a check fails.
struct RequestAtEnd(StopHandle);

impl Drop for RequestAtEnd {
    fn drop(&mut self) {
        self.0.request();
    }
}

#[test]
fn only_a_stop_request_ends_the_run() {
    let vm = vm();
    // The guest loops without exits until the flag in RAM is set.
    let mut vcpu = vcpu(&vm, wait_for_flag(), |_| {});
    let kicker = &Kicker::for_this_thread();
    let stop = vcpu.stop_handle();
    let request = stop.clone();
    let (sender, started) = mpsc::channel();
    let bus = NotifyBus(sender);

    // 1. Signals alone do not end the run. With a stop request, they do.
    let returned = &AtomicBool::new(false);
    std::thread::scope(|s| {
        s.spawn(move || {
            let end = RequestAtEnd(request);
            started.recv_timeout(TIMEOUT).unwrap();
            for _ in 0..10 {
                let before = SIGNALS.load(Ordering::SeqCst);
                kicker.kick();
                let start = Instant::now();
                while SIGNALS.load(Ordering::SeqCst) == before {
                    assert!(start.elapsed() < TIMEOUT);
                    std::thread::yield_now();
                }
            }
            let returned_early = returned.load(Ordering::SeqCst);
            drop(end);
            assert!(!returned_early, "a signal alone ended the run");
        });
        let result = vcpu.run(&bus, &no_control());
        returned.store(true, Ordering::SeqCst);
        assert_eq!(result.unwrap(), Stop::Requested);
    });

    // 2. The guest continues where it was interrupted.
    stop.withdraw();
    vm.write_ram(DATA, &[1]).unwrap();
    let (sender, finished) = mpsc::channel();
    run_to_end(&mut vcpu, &NotifyBus(sender));
    assert_eq!(finished.try_iter().count(), 1);
}

/// Requests a stop while handling a read.
struct StopOnRead<'a>(StopHandle, &'a TestBus);

impl Bus for StopOnRead<'_> {
    fn port_read(&self, port: u16, data: &mut [u8]) -> Option<ConfigChange> {
        self.0.request();
        self.1.port_read(port, data)
    }
    fn port_write(&self, port: u16, data: &[u8]) -> Option<ConfigChange> {
        self.1.port_write(port, data)
    }
    fn mmio_read(&self, address: u64, data: &mut [u8]) -> Option<ConfigChange> {
        self.0.request();
        self.1.mmio_read(address, data)
    }
    fn mmio_write(&self, address: u64, data: &[u8]) -> Option<ConfigChange> {
        self.1.mmio_write(address, data)
    }
}

guest_code!(port_read_once, "in al, dx", "out 0xf4, al");

#[test]
fn stop_completes_a_pending_port_read() {
    let vm = vm();
    let mut vcpu = vcpu(&vm, port_read_once(), |_| {});
    let (stop, bus) = (vcpu.stop_handle(), TestBus::new());

    let result = vcpu.run(&StopOnRead(stop.clone(), &bus), &no_control());
    assert_eq!(result.unwrap(), Stop::Requested);
    let r = vcpu.registers().unwrap().general;
    assert_eq!(r.rax & 0xff, 0x11, "the value reached the register");
    assert_eq!(r.rip, CODE + 1, "the instruction is complete");

    stop.withdraw();
    run_to_end(&mut vcpu, &bus);
    assert_eq!(bus.log(), [PortRead(PORT, 1)], "the read is not repeated");
}

#[test]
fn stop_completes_an_mmio_read_split_into_several_exits() {
    let vm = vm();
    let mut vcpu = vcpu(&vm, mmio_across_pages(), |_| {});
    let (stop, bus) = (vcpu.stop_handle(), TestBus::new());
    let expected = bus.mmio.borrow()[0xffe..0x1002].to_vec();

    let result = vcpu.run(&StopOnRead(stop.clone(), &bus), &no_control());
    assert_eq!(result.unwrap(), Stop::Requested);
    let r = vcpu.registers().unwrap().general;
    assert_eq!((r.rax as u32).to_le_bytes(), *expected);
    assert!(
        bus.log().iter().all(|a| matches!(a, MmioRead(..))),
        "the next instruction has not run: {:?}",
        bus.log()
    );
}

#[test]
fn vcpu_keeps_guest_ram_alive() {
    let vm = vm();
    vm.write_ram(DATA, b"ok\0").unwrap();
    let mut vcpu = vcpu(&vm, print_string(), |_| {});
    drop(vm);

    let bus = TestBus::new();
    run_to_end(&mut vcpu, &bus);
    assert_eq!(bus.port_output(), b"ok");
}

#[test]
fn ram_that_the_host_cannot_map_is_rejected() {
    let host = Host::open().expect("these tests need a host that passes `tivisor check`");
    // The last page that x86-64 defines. Only hosts on which guests can use all 52
    // physical address bits may accept it.
    let page = Region {
        range: AddressRange::new((1 << 52) - 0x1000, 0x1000).unwrap(),
        kind: RegionKind::Ram,
    };
    let map = AddressMap::new([page]).unwrap();
    match VmBuilder::new(&host, &map, Topology::one_package(1)) {
        Ok(_) => {}
        Err(e) => assert!(matches!(e, VmError::AddressTooHigh { .. }), "{e}"),
    }
}

#[test]
fn ram_access_of_the_vmm_is_checked() {
    let vm = vm();
    assert!(vm.write_ram(RAM_SIZE - 1, &[0; 2]).is_err());
    assert!(vm.read_ram(RAM_SIZE, &mut [0]).is_err());
}

fn address_bits() -> u32 {
    let host = Host::open().expect("these tests need a host that passes `tivisor check`");
    host.guest_address_bits().unwrap()
}

const GIB: u64 = 1 << 30;
const LOW_END: u64 = 3 * GIB;
const HIGH_START: u64 = 4 * GIB;

guest_code!(
    copy_over_the_hole,
    ".code64",
    // Swap the values on both sides of the hole.
    "mov rax, [rsi]",
    "mov rbx, [rdi]",
    "mov [rdi], rax",
    "mov [rsi], rbx",
    // Read them again, and the first bytes of the hole.
    "mov r8, [rsi]",
    "mov r9, [rdi]",
    "mov r10, [rsi + 8]",
    "out 0xf4, al",
);

#[test]
fn guest_uses_ram_on_both_sides_of_the_32_bit_hole() {
    const LOW: u64 = 0x1111_2222_3333_4444;
    const HIGH: u64 = 0x5555_6666_7777_8888;
    // 2 MiB of RAM do not fit below 3 GiB and continue at 4 GiB.
    let vm = vm_with(&AddressMap::direct_boot(LOW_END + (2 << 20), address_bits()).unwrap());
    vm.write_ram(LOW_END - 8, &LOW.to_le_bytes()).unwrap();
    vm.write_ram(HIGH_START, &HIGH.to_le_bytes()).unwrap();
    assert!(vm.write_ram(LOW_END - 4, &[0; 8]).is_err());

    let mut vcpu = vcpu(&vm, copy_over_the_hole(), |r| {
        enter_long_mode(&vm, r);
        // Map the large pages before 3 GiB, at 3 GiB and at 4 GiB.
        for (table, page) in [
            (0x7000, LOW_END - (2 << 20)),
            (0x8000, LOW_END),
            (0x9000, HIGH_START),
        ] {
            let directory = 0x5000 + (page >> 30) * 8;
            let entry = table + (page >> 21 & 0x1ff) * 8;
            vm.write_ram(directory, &(table | 0b11).to_le_bytes())
                .unwrap();
            vm.write_ram(entry, &(page | 1 << 7 | 0b11).to_le_bytes())
                .unwrap();
        }
        r.general.rsi = LOW_END - 8;
        r.general.rdi = HIGH_START;
    });

    run_to_end(&mut vcpu, &EmptyBus);
    let r = vcpu.registers().unwrap().general;
    assert_eq!((r.rax, r.rbx), (LOW, HIGH), "values from the VMM");
    assert_eq!((r.r8, r.r9), (HIGH, LOW), "values from the guest");
    assert_eq!(r.r10, u64::MAX, "no RAM in the hole");
    let read = |address| {
        let mut data = [0; 8];
        vm.read_ram(address, &mut data).unwrap();
        u64::from_le_bytes(data)
    };
    assert_eq!((read(LOW_END - 8), read(HIGH_START)), (HIGH, LOW));
}

/// A device whose BAR reads as 0x55. Any write to its registers also sets `stop`, if
/// there is one.
struct Movable {
    space: Mutex<ConfigSpace>,
    stop: Option<StopHandle>,
}

impl PciFunction for Movable {
    fn config_read(&self, offset: usize, data: &mut [u8]) {
        self.space.lock().unwrap().read(offset, data);
    }

    fn config_write(&self, offset: usize, data: &[u8]) -> Option<ConfigChange> {
        if let Some(stop) = &self.stop {
            stop.request();
        }
        self.space.lock().unwrap().write(offset, data)
    }

    fn decoding(&self) -> Decoding {
        self.space.lock().unwrap().decoding()
    }

    fn bar_read(&self, _: u8, _: u64, data: &mut [u8]) -> Option<ConfigChange> {
        data.fill(0x55);
        None
    }

    fn bus_master_disabled(&self, _: &mut SlowOperations, io: IoCompletion) {
        io.complete();
    }

    fn stop(&self, stopped: StopCompletion) {
        stopped.complete();
    }

    fn resume(&self, _: &mut SlowOperations) {}

    fn oldest_io(&self) -> Option<Instant> {
        None
    }
}

// `edi` is the old and `ebx` the new address of the device, whose register for the
// address is selected.
guest_code!(
    move_device,
    ".code64",
    "mov eax, ebx",
    "mov edx, 0xcfc",
    "out dx, eax",
    "mov r8d, [rdi + 8]",
    "mov r9d, [rbx + 8]",
    "mov edx, 0xcf9",
    "mov al, 6",
    "out dx, al",
    "out 0xf4, al",
);

/// Runs `move_device` with a control thread, twice if `stop_on_write`: the first
/// run then ends right after the move.
fn move_device_and_reset(stop_on_write: bool) {
    const OLD: u32 = 0xc000_0000;
    const NEW: u32 = 0xc000_4000;
    let map = AddressMap::direct_boot(2 << 20, address_bits()).unwrap();
    let vm = vm_with(&map);
    let mut vcpu = vcpu(&vm, move_device(), |r| {
        enter_long_mode(&vm, r);
        // Map the first large page of the PCI window.
        vm.write_ram(0x5000 + 3 * 8, &(0x7000u64 | 0b11).to_le_bytes())
            .unwrap();
        let page = u64::from(OLD) | 1 << 7 | 0b11;
        vm.write_ram(0x7000, &page.to_le_bytes()).unwrap();
        r.general.rdi = OLD.into();
        r.general.rbx = NEW.into();
    });

    let mut space = ConfigSpace::new(&Identity::default());
    let kind = BarKind::Memory32;
    space.add_bar(0, Bar { kind, size: 0x1000 });
    space.set(0x10, OLD.to_le_bytes());
    space.set(0x04, [0b010]);
    let stop = vcpu.stop_handle();
    let device = Movable {
        space: Mutex::new(space),
        stop: stop_on_write.then(|| stop.clone()),
    };
    let mut root = PciRoot::new();
    root.add(1, Arc::new(device)).unwrap();
    let (bus, mut editor) = DeviceBus::new(map);
    root.attach(&mut editor).unwrap();
    // Register 0x10 of slot 1.
    let select = bus.port_write(0xcf8, &0x8000_0810_u32.to_le_bytes());
    assert_eq!(select, None);
    let read = |address: u32| {
        let mut value = [0xff];
        assert_eq!(bus.mmio_read(address.into(), &mut value), None);
        value[0]
    };
    assert_eq!((read(OLD), read(NEW)), (0x55, 0xff));
    let (handle, control) = Control::new(editor);
    let control = std::thread::spawn(move || control.run());

    if stop_on_write {
        // "Requested" includes that the move is complete.
        assert_eq!(vcpu.run(&bus, &handle).unwrap(), Stop::Requested);
        assert_eq!((read(OLD), read(NEW)), (0xff, 0x55));
        stop.withdraw();
    }
    // The vCPU that asked for a reset does not run any further.
    assert_eq!(vcpu.run(&bus, &handle).unwrap(), Stop::Terminated);
    assert_eq!(wait::join(control, TIMEOUT), ControlEnd::ResetRequested);

    let r = vcpu.registers().unwrap().general;
    assert_eq!(r.r8, 0xffff_ffff, "nothing is left at the old address");
    assert_eq!(r.r9, 0x5555_5555, "the device is at the new address");
}

/// Fails, instead of blocking, if `f` does not end.
fn with_timeout(f: impl FnOnce() + Send + 'static) {
    let (sender, finished) = mpsc::channel();
    std::thread::spawn(move || {
        f();
        sender.send(()).unwrap();
    });
    finished.recv_timeout(TIMEOUT).expect("deadlock or panic");
}

#[test]
fn guest_continues_after_the_device_moved() {
    with_timeout(|| move_device_and_reset(false));
}

#[test]
fn stop_waits_for_a_requested_change() {
    with_timeout(|| move_device_and_reset(true));
}

guest_code!(
    read_a_port_often,
    "2: in al, dx",
    "dec ecx",
    "jnz 2b",
    "out 0xf4, al",
);
guest_code!(
    write_a_port_often,
    "2: out dx, al",
    "dec ecx",
    "jnz 2b",
    "out 0xf4, al",
);
guest_code!(
    read_mmio_often,
    "2: mov al, es:[0]",
    "dec ecx",
    "jnz 2b",
    "out 0xf4, al",
);

/// Answers at once, so what is left is the time of the run loop and of KVM.
struct NoDevice;

impl Bus for NoDevice {
    fn port_read(&self, _: u16, _: &mut [u8]) -> Option<ConfigChange> {
        None
    }
    fn port_write(&self, _: u16, _: &[u8]) -> Option<ConfigChange> {
        None
    }
    fn mmio_read(&self, _: u64, _: &mut [u8]) -> Option<ConfigChange> {
        None
    }
    fn mmio_write(&self, _: u64, _: &[u8]) -> Option<ConfigChange> {
        None
    }
}

/// Each number is the shortest of many rounds, because other processes only make a round longer.
#[test]
#[ignore = "measures only"]
fn time_of_an_access() {
    const ACCESSES: u32 = 500;
    if !measure::wanted() {
        return;
    }
    for (name, code) in [
        ("read of a port", read_a_port_often()),
        ("write to a port", write_a_port_often()),
        ("read of MMIO", read_mmio_often()),
    ] {
        let vm = vm();
        let mut vcpu = vcpu(&vm, code, |_| {});
        let mut times: Vec<_> = (0..500)
            .map(|_| {
                start_at(&vm, &mut vcpu, code, |r| r.general.rcx = ACCESSES.into());
                let start = Instant::now();
                run_to_end(&mut vcpu, &NoDevice);
                start.elapsed().as_nanos() as f64 / f64::from(ACCESSES)
            })
            .collect();
        times.sort_unstable_by(f64::total_cmp);
        let [least, middle] = [0, times.len() / 2].map(|i| times[i]);
        println!("{name}: at least {least:.0} ns, {middle:.0} ns in the middle");
    }
}
