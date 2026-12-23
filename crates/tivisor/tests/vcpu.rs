//! Runs small guests on the real KVM.
//!
//! These tests fail, rather than being skipped, when `/dev/kvm` is unavailable.
//! `cargo test --lib` runs only the tests that do not need KVM.

use std::arch::global_asm;
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use tivisor::bus::Bus;
use tivisor::host::Host;
use tivisor::vcpu::{ExitReason, Registers, Stop, Vcpu};
use tivisor::vm::{Vm, VmBuilder};

const RAM_SIZE: usize = 0x1_0000;
const CODE: u64 = 0x1000;
const DATA: u64 = 0x2000;
/// Segment and address of a range without RAM.
const MMIO_SEGMENT: u16 = 0xd000;
const MMIO: u64 = 0xd_0000;
const PORT: u16 = 0x3f8;

/// Defines a function that returns position-independent 16-bit guest code.
macro_rules! guest_code {
    ($name:ident, $($line:literal),+ $(,)?) => {
        global_asm!(
            ".pushsection .rodata",
            concat!("tivisor_guest_", stringify!($name), "_start:"),
            ".code16",
            $($line,)+
            ".code64",
            concat!("tivisor_guest_", stringify!($name), "_end:"),
            ".popsection",
        );
        fn $name() -> &'static [u8] {
            unsafe extern "C" {
                #[link_name = concat!("tivisor_guest_", stringify!($name), "_start")]
                static START: u8;
                #[link_name = concat!("tivisor_guest_", stringify!($name), "_end")]
                static END: u8;
            }
            let (start, end) = (&raw const START, &raw const END);
            // SAFETY: both symbols are in the read-only block above, start first.
            unsafe { std::slice::from_raw_parts(start, end.offset_from(start) as usize) }
        }
    };
}

fn vm() -> Vm {
    let host = Host::open().expect("these tests need a host that passes `tivisor check`");
    let mut builder = VmBuilder::new(&host).unwrap();
    builder.add_ram(0, RAM_SIZE).unwrap();
    builder.build()
}

/// A vCPU in real mode at `code`, with DS=0, ES=`MMIO_SEGMENT` and DX=`PORT`.
fn vcpu(vm: &Vm, id: u32, code: &[u8], change: impl FnOnce(&mut Registers)) -> Vcpu {
    vm.write_ram(CODE, code).unwrap();
    let mut vcpu = vm.create_vcpu(id).unwrap();
    let mut r = vcpu.registers().unwrap();
    r.special.cs.selector = 0;
    r.special.cs.base = 0;
    r.special.es.selector = MMIO_SEGMENT;
    r.special.es.base = MMIO;
    r.general.rip = CODE;
    r.general.rflags = 2;
    r.general.rsp = RAM_SIZE as u64 - 0x10;
    r.general.rsi = DATA;
    r.general.rdx = PORT.into();
    change(&mut r);
    vcpu.set_registers(&r).unwrap();
    vcpu
}

fn run(vcpu: &mut Vcpu, bus: &dyn Bus) -> Stop {
    vcpu.run(bus, &AtomicBool::new(false))
        .unwrap_or_else(|e| panic!("{e}"))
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
    fn port_read(&self, port: u16, data: &mut [u8]) {
        for byte in data.iter_mut() {
            *byte = self.next_port_byte.replace_with(|b| b.wrapping_add(0x11));
        }
        self.log.borrow_mut().push(PortRead(port, data.len()));
    }

    fn port_write(&self, port: u16, data: &[u8]) {
        self.log.borrow_mut().push(PortWrite(port, data.to_vec()));
    }

    fn mmio_read(&self, address: u64, data: &mut [u8]) {
        let start = (address - MMIO) as usize;
        data.copy_from_slice(&self.mmio.borrow()[start..start + data.len()]);
        self.log.borrow_mut().push(MmioRead(address, data.len()));
    }

    fn mmio_write(&self, address: u64, data: &[u8]) {
        let start = (address - MMIO) as usize;
        self.mmio.borrow_mut()[start..start + data.len()].copy_from_slice(data);
        self.log
            .borrow_mut()
            .push(MmioWrite(address, data.to_vec()));
    }
}

/// No device at any address.
struct EmptyBus;

impl Bus for EmptyBus {
    fn port_read(&self, _: u16, _: &mut [u8]) {}
    fn port_write(&self, _: u16, _: &[u8]) {}
    fn mmio_read(&self, _: u64, _: &mut [u8]) {}
    fn mmio_write(&self, _: u64, _: &[u8]) {}
}

guest_code!(
    print_string,
    "2: lodsb",
    "test al, al",
    "jz 3f",
    "out dx, al",
    "jmp 2b",
    "3: hlt",
);

#[test]
fn guest_prints_a_string_and_halts() {
    let vm = vm();
    vm.write_ram(DATA, b"Hello from TiVisor\n\0").unwrap();
    let mut vcpu = vcpu(&vm, 0, print_string(), |_| {});
    let bus = TestBus::new();

    assert_eq!(run(&mut vcpu, &bus), Stop::Halted);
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
    "hlt",
);

#[test]
fn port_values_match_in_both_directions() {
    let vm = vm();
    let mut vcpu = vcpu(&vm, 0, port_round_trip(), |_| {});
    let bus = TestBus::new();

    assert_eq!(run(&mut vcpu, &bus), Stop::Halted);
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
    "hlt",
);

#[test]
fn string_port_access_is_split_into_elements() {
    let vm = vm();
    vm.write_ram(DATA, &[1, 2, 3, 4, 5, 6]).unwrap();
    let mut vcpu = vcpu(&vm, 0, port_strings(), |_| {});
    let bus = TestBus::new();

    assert_eq!(run(&mut vcpu, &bus), Stop::Halted);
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
    "hlt",
);

#[test]
fn mmio_values_match_in_both_directions() {
    let vm = vm();
    let mut vcpu = vcpu(&vm, 0, mmio_copy(), |_| {});
    let bus = TestBus::new();
    let source = bus.mmio.borrow()[0x10..0x18].to_vec();

    assert_eq!(run(&mut vcpu, &bus), Stop::Halted);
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
    "hlt",
);

#[test]
fn mmio_across_a_page_boundary_needs_several_exits() {
    let vm = vm();
    let mut vcpu = vcpu(&vm, 0, mmio_across_pages(), |_| {});
    let bus = TestBus::new();
    let source = bus.mmio.borrow()[0xffe..0x1002].to_vec();

    assert_eq!(run(&mut vcpu, &bus), Stop::Halted);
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
    "hlt",
);

#[test]
fn reads_without_a_device_return_ones() {
    let vm = vm();
    let mut vcpu = vcpu(&vm, 0, read_nothing(), |r| {
        r.general.rax = 0x1234_5678;
        r.general.rbx = 0x1234_5678;
    });

    assert_eq!(run(&mut vcpu, &EmptyBus), Stop::Halted);
    let mut in_ram = [0; 8];
    vm.read_ram(DATA, &mut in_ram).unwrap();
    assert_eq!(in_ram, [0xff; 8]);
}

guest_code!(
    read_cpuid,
    "mov eax, 1",
    "cpuid",
    "mov [si], ebx",
    "mov [si + 4], ecx",
    "hlt",
);

#[test]
fn cpuid_shows_the_vcpu_id_and_a_hypervisor() {
    let vm = vm();
    let mut vcpu = vcpu(&vm, 3, read_cpuid(), |_| {});

    assert_eq!(run(&mut vcpu, &EmptyBus), Stop::Halted);
    let mut in_ram = [0; 8];
    vm.read_ram(DATA, &mut in_ram).unwrap();
    assert_eq!(in_ram[3], 3, "initial APIC ID");
    assert_eq!(in_ram[7] & 0x80, 0x80, "hypervisor bit");
}

guest_code!(invalid_instruction, "ud2");

#[test]
fn triple_fault_is_an_error_with_registers() {
    let vm = vm();
    let mut vcpu = vcpu(&vm, 0, invalid_instruction(), |r| {
        r.general.rbx = 0xabcd;
        // Without a usable IDT, the exception becomes a triple fault.
        r.special.idt.limit = 0;
    });

    let error = vcpu
        .run(&EmptyBus, &AtomicBool::new(false))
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
    let mut vcpu = vcpu(&vm, 0, jump_to_mmio(), |_| {});

    // KVM cannot fetch instructions from an address without RAM.
    let error = vcpu
        .run(&EmptyBus, &AtomicBool::new(false))
        .expect_err("the guest cannot continue");
    assert!(
        matches!(error.reason, ExitReason::InternalError { .. }),
        "{error}"
    );
    let registers = error.registers.as_ref().unwrap();
    assert_eq!(registers.special.cs.base, MMIO);
    assert!(error.to_string().contains("KVM internal error"));
}

guest_code!(
    lower_task_priority,
    ".code64",
    "mov cr8, rax",
    "xor eax, eax",
    "mov cr8, rax",
    "hlt",
);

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

#[test]
fn unexpected_exit_is_an_error_with_registers() {
    let vm = vm();
    let mut vcpu = vcpu(&vm, 0, lower_task_priority(), |r| {
        enter_long_mode(&vm, r);
        r.general.rax = 5;
    });

    // Without a LAPIC in KVM, lowering the task priority causes KVM_EXIT_SET_TPR,
    // which the run loop does not handle.
    let error = vcpu
        .run(&EmptyBus, &AtomicBool::new(false))
        .expect_err("the exit is not handled");
    let expected = ExitReason::Unexpected {
        number: 11,
        detail: "SetTpr".to_owned(),
    };
    assert_eq!(error.reason, expected, "{error}");
    assert_eq!(error.registers.as_ref().unwrap().general.rax, 0);
}

static SIGNALS: AtomicU32 = AtomicU32::new(0);

extern "C" fn count_signal(_: libc::c_int) {
    SIGNALS.fetch_add(1, Ordering::SeqCst);
}

/// Sends the signal to a thread that is known to be running.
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
                libc::sigaction(libc::SIGUSR1, &action, std::ptr::null_mut()),
                0
            );
            Self(libc::pthread_self())
        }
    }

    fn kick(&self) {
        // SAFETY: callers send only from scoped threads, which the target joins.
        assert_eq!(unsafe { libc::pthread_kill(self.0, libc::SIGUSR1) }, 0);
    }
}

guest_code!(
    wait_for_flag,
    "out dx, al",
    "2: cmp byte ptr [si], 0",
    "je 2b",
    "out dx, al",
    "hlt",
);

/// Reports each port write through a channel.
struct NotifyBus(mpsc::Sender<()>);

impl Bus for NotifyBus {
    fn port_read(&self, _: u16, _: &mut [u8]) {}
    fn port_write(&self, _: u16, _: &[u8]) {
        self.0.send(()).unwrap();
    }
    fn mmio_read(&self, _: u64, _: &mut [u8]) {}
    fn mmio_write(&self, _: u64, _: &[u8]) {}
}

const TIMEOUT: Duration = Duration::from_secs(10);

#[test]
fn signals_interrupt_the_guest_only_when_a_stop_is_requested() {
    let vm = vm();
    // The guest loops without exits until the flag in RAM is set.
    let mut vcpu = vcpu(&vm, 0, wait_for_flag(), |_| {});
    let kicker = &Kicker::for_this_thread();
    let stop = &AtomicBool::new(false);
    let (sender, started) = mpsc::channel();
    let bus = NotifyBus(sender);

    // 1. Signals alone do not end the run. With a stop request, they do.
    let returned = &AtomicBool::new(false);
    std::thread::scope(|s| {
        s.spawn(move || {
            // Check after the stop request: a panic here would leave the guest running.
            let ready = started.recv_timeout(TIMEOUT);
            for _ in 0..10 {
                let before = SIGNALS.load(Ordering::SeqCst);
                kicker.kick();
                while SIGNALS.load(Ordering::SeqCst) == before {
                    std::thread::yield_now();
                }
            }
            let returned_early = returned.load(Ordering::SeqCst);
            stop.store(true, Ordering::Release);
            while !returned.load(Ordering::SeqCst) {
                kicker.kick();
                std::thread::sleep(Duration::from_millis(1));
            }
            ready.unwrap();
            assert!(!returned_early, "a signal alone ended the run");
        });
        let result = vcpu.run(&bus, stop);
        returned.store(true, Ordering::SeqCst);
        assert_eq!(result.unwrap(), Stop::Requested);
    });

    // 2. The guest continues where it was interrupted.
    vm.write_ram(DATA, &[1]).unwrap();
    let (sender, finished) = mpsc::channel();
    assert_eq!(run(&mut vcpu, &NotifyBus(sender)), Stop::Halted);
    assert_eq!(finished.try_iter().count(), 1);
}

/// Requests a stop while handling a read.
struct StopOnRead<'a>(&'a AtomicBool, &'a TestBus);

impl Bus for StopOnRead<'_> {
    fn port_read(&self, port: u16, data: &mut [u8]) {
        self.0.store(true, Ordering::Release);
        self.1.port_read(port, data);
    }
    fn port_write(&self, port: u16, data: &[u8]) {
        self.1.port_write(port, data);
    }
    fn mmio_read(&self, address: u64, data: &mut [u8]) {
        self.0.store(true, Ordering::Release);
        self.1.mmio_read(address, data);
    }
    fn mmio_write(&self, address: u64, data: &[u8]) {
        self.1.mmio_write(address, data);
    }
}

guest_code!(port_read_once, "in al, dx", "hlt");

#[test]
fn stop_completes_a_pending_port_read() {
    let vm = vm();
    let mut vcpu = vcpu(&vm, 0, port_read_once(), |_| {});
    let (stop, bus) = (AtomicBool::new(false), TestBus::new());

    let result = vcpu.run(&StopOnRead(&stop, &bus), &stop);
    assert_eq!(result.unwrap(), Stop::Requested);
    let r = vcpu.registers().unwrap().general;
    assert_eq!(r.rax & 0xff, 0x11, "the value reached the register");
    assert_eq!(r.rip, CODE + 1, "the instruction is complete");

    assert_eq!(run(&mut vcpu, &bus), Stop::Halted);
    assert_eq!(bus.log(), [PortRead(PORT, 1)], "the read is not repeated");
}

#[test]
fn stop_completes_an_mmio_read_split_into_several_exits() {
    let vm = vm();
    let mut vcpu = vcpu(&vm, 0, mmio_across_pages(), |_| {});
    let (stop, bus) = (AtomicBool::new(false), TestBus::new());
    let expected = bus.mmio.borrow()[0xffe..0x1002].to_vec();

    let result = vcpu.run(&StopOnRead(&stop, &bus), &stop);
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
    let mut vcpu = vcpu(&vm, 0, print_string(), |_| {});
    drop(vm);

    let bus = TestBus::new();
    assert_eq!(run(&mut vcpu, &bus), Stop::Halted);
    assert_eq!(bus.port_output(), b"ok");
}

#[test]
fn invalid_ram_is_rejected() {
    let host = Host::open().expect("these tests need a host that passes `tivisor check`");
    let mut builder = VmBuilder::new(&host).unwrap();
    builder.add_ram(0, RAM_SIZE).unwrap();
    assert!(builder.add_ram(0x1000, 0x1000).is_err(), "overlap");
    assert!(builder.add_ram(0x2_0800, 0x1000).is_err(), "unaligned");

    let vm = builder.build();
    let end = RAM_SIZE as u64;
    assert!(vm.write_ram(end - 1, &[0; 2]).is_err());
    assert!(vm.read_ram(end, &mut [0]).is_err());
}
