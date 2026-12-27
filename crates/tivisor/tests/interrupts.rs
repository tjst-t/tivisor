//! Delivers interrupts to small guests on the real KVM (S-I2, S-I3).
//!
//! These tests fail, rather than being skipped, when `/dev/kvm` is unavailable.

use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use kvm_bindings::KVM_MP_STATE_HALTED;
use tivisor::address_map::{AddressMap, Region, RegionKind};
use tivisor::bus::{Bus, ConfigChange, Device, DeviceBus};
use tivisor::clock::{ClockMoment, ClockState};
use tivisor::config_space::{Bar, BarKind, ConfigSpace, Identity};
use tivisor::control::Control;
use tivisor::host::Host;
use tivisor::interrupts::{IoapicState, IoapicStateError, IrqLine, StoppedInterrupts};
use tivisor::msix::{Msix, MsixPlace};
use tivisor::range_map::AddressRange;
use tivisor::serial::{self, Serial};
use tivisor::topology::Topology;
use tivisor::vcpu::{Stop, Vcpu};
use tivisor::vcpu_state::{LapicState, StateAtClocks, TimerMode, VcpuState};
use tivisor::vcpu_threads::VcpuThreads;
use tivisor::vm::{Vm, VmBuilder};

#[macro_use]
mod common;
#[path = "common/clocks.rs"]
mod clocks;
#[path = "common/measure.rs"]
mod measure;
#[path = "common/stuck.rs"]
mod stuck;
use clocks::read_clocks;
use stuck::{Threads, describe_vcpu};

const TIMEOUT: Duration = Duration::from_secs(30);
/// How long to watch a guest after a failure.
const LOOK: Duration = Duration::from_secs(2);
/// How long to watch for something that must not happen.
const WATCH: Duration = Duration::from_millis(50);

const RAM_SIZE: u64 = 0x1_0000;
const CODE: u64 = 0x1000;
const COUNTER: u64 = 0x2000;
const HANDLER: u64 = 0x3000;
const STUBS: u64 = 0x4000;
const IOAPIC: u64 = 0xfec0_0000;

const PIN: u8 = 5;
const VECTOR: u8 = 0x40;
const LEVEL: u64 = 1 << 15;
const MASKED: u64 = 1 << 16;
const REMOTE_IRR: u64 = 1 << 14;

// All guests run in real mode, with ES at the registers of the IOAPIC and the LAPIC in
// x2APIC mode.

machine_code!(
    enable_lapic,
    ".code16",
    "mov ecx, 0x1b",
    "rdmsr",
    "or eax, 0x400", // x2APIC mode
    "wrmsr",
    "mov ecx, 0x80f",
    "xor edx, edx",
    "mov eax, 0x1ff", // enabled, spurious vector 0xff
    "wrmsr",
    "sti",
);

// Edges are lost before the LAPIC is enabled, so some tests have to wait for this.
machine_code!(set_flag, ".code16", "mov byte ptr [0x2000], 1");

machine_code!(wait, ".code16", "2: hlt", "jmp 2b");

// The stub of each vector pushes EAX and puts the vector into AL.
machine_code!(
    handler,
    ".code16",
    "out 0xf0, al",
    "push ecx",
    "push edx",
    "mov ecx, 0x80b", // EOI
    "xor eax, eax",
    "xor edx, edx",
    "wrmsr",
    "pop edx",
    "pop ecx",
    "pop eax",
    ".byte 0xcf", // iret with 16-bit operands
);

/// Calls a function for each byte that the guest writes to the port.
struct Port<F>(Mutex<F>);

impl<F: FnMut(u8) + Send> Device for Port<F> {
    fn read(&self, _: u64, _: &mut [u8]) -> Option<ConfigChange> {
        None
    }
    fn write(&self, _: u64, data: &[u8]) -> Option<ConfigChange> {
        self.0.lock().unwrap()(data[0]);
        None
    }
}

/// Accesses the IOAPIC from the test.
struct Registers(DeviceBus);

impl Registers {
    fn new(vm: &Vm) -> Self {
        let (bus, mut editor) = DeviceBus::new(vm.address_map().clone());
        vm.interrupts().attach(&mut editor).unwrap();
        Self(bus)
    }

    fn write(&self, address: u64, data: &[u8]) {
        assert_eq!(self.0.mmio_write(IOAPIC + address, data), None);
    }

    fn set_entry(&self, pin: u8, entry: u64) {
        self.write(0, &[0x11 + 2 * pin]);
        self.write(0x10, &((entry >> 32) as u32).to_le_bytes());
        self.write(0, &[0x10 + 2 * pin]);
        self.write(0x10, &(entry as u32).to_le_bytes());
    }

    fn remote_irr(&self, pin: u8) -> bool {
        self.write(0, &[0x10 + 2 * pin]);
        let mut data = [0; 4];
        assert_eq!(self.0.mmio_read(IOAPIC + 0x10, &mut data), None);
        u64::from(u32::from_le_bytes(data)) & REMOTE_IRR != 0
    }
}

/// A VM with room for the IOAPIC and an [`MsixDevice`].
fn vm() -> Vm {
    vm_with(1)
}

fn vm_with(vcpus: u32) -> Vm {
    let host = Host::open().expect("these tests need a host that passes `tivisor check`");
    let region = |start, len, kind| Region {
        range: AddressRange::new(start, len).unwrap(),
        kind,
    };
    let map = AddressMap::new([
        region(0, RAM_SIZE, RegionKind::Ram),
        region(IOAPIC, 0x1000, RegionKind::IoApic),
        region(MSIX_BAR, MSIX_BAR_SIZE, RegionKind::Tpm),
    ]);
    VmBuilder::new(&host, &map.unwrap(), Topology::one_package(vcpus))
        .unwrap()
        .build()
}

/// Prepares all interrupt vectors of real mode.
fn write_handlers(vm: &Vm, handler: &[u8]) {
    vm.write_ram(HANDLER, handler).unwrap();
    for vector in 0..=255u8 {
        let stub = STUBS + u64::from(vector) * 8;
        let to_handler = (HANDLER.wrapping_sub(stub + 7) as u16).to_le_bytes();
        // push eax; mov al, vector; jmp handler
        let code = [0x66, 0x50, 0xb0, vector, 0xe9, to_handler[0], to_handler[1]];
        vm.write_ram(stub, &code).unwrap();
        // Segment 0 in the upper half.
        vm.write_ram(u64::from(vector) * 4, &(stub as u32).to_le_bytes())
            .unwrap();
    }
}

/// Runs a guest that consists of `code`, while `test` runs on another thread.
///
/// `on_interrupt` is called at the beginning of each interrupt handler, before the
/// EOI. The guest runs until `test` returns.
fn run(
    vm: &Vm,
    code: &[&[u8]],
    mut on_interrupt: impl FnMut(u8) + Send + 'static,
    test: impl FnOnce() + Send,
) {
    vm.write_ram(CODE, &code.concat()).unwrap();
    write_handlers(vm, handler());

    let mut vcpu = vm.create_vcpus().unwrap().remove(0);
    let mut r = vcpu.registers().unwrap();
    r.special.cs.selector = 0;
    r.special.cs.base = 0;
    r.special.es.base = IOAPIC;
    r.general.rip = CODE;
    r.general.rflags = 2;
    r.general.rsp = 0x8000;
    vcpu.set_registers(&r).unwrap();

    let (bus, mut editor) = DeviceBus::new(vm.address_map().clone());
    vm.interrupts().attach(&mut editor).unwrap();
    let count = Arc::new(AtomicU32::new(0));
    let counter = Arc::clone(&count);
    let interrupt = Port(Mutex::new(move |vector| {
        counter.fetch_add(1, Ordering::SeqCst);
        on_interrupt(vector);
    }));
    editor.add_ports(0xf0, 1, Arc::new(interrupt)).unwrap();
    // No device asks for a change, so the control thread does not have to run.
    let control = Control::new(editor).0;

    let stop = vcpu.stop_handle();
    let stop_again = vcpu.stop_handle();
    // SAFETY: this call has no preconditions.
    let thread = Threads::of([unsafe { libc::gettid() }]);
    std::thread::scope(|s| {
        let test = s.spawn(move || {
            // Stop the guest in any case. Otherwise a failure would block the test.
            let result = catch_unwind(AssertUnwindSafe(test));
            if result.is_err() {
                let mut text = String::new();
                thread.watch(LOOK, &mut text);
                println!("{text}");
            }
            stop.request();
            result
        });
        let result = vcpu.run(&bus, &control);
        let test = test.join().unwrap();
        let stop = result.unwrap_or_else(|e| panic!("{e}"));
        if let Err(panic) = test {
            println!("{}", describe_vcpu(&vcpu));
            // Does it go on after a stop? The test fails in any case, because a stop can hide a
            // mistake: it can make up for an interrupt or the report of an EOI that was lost.
            let before = count.load(Ordering::SeqCst);
            stop_again.withdraw();
            s.spawn(move || {
                std::thread::sleep(LOOK);
                stop_again.request();
            });
            let end = vcpu.run(&bus, &control);
            let new = count.load(Ordering::SeqCst).wrapping_sub(before);
            println!("{new} interrupts after the stop, {end:?}");
            resume_unwind(panic);
        }
        assert_eq!(stop, Stop::Requested);
    });
}

/// A line whose device is satisfied after a number of interrupts.
#[derive(Clone)]
struct Source(Arc<Mutex<(IrqLine, u32)>>);

impl Source {
    fn new(vm: &Vm, pin: u8) -> Self {
        let line = vm.interrupts().line(pin).unwrap();
        Self(Arc::new(Mutex::new((line, 0))))
    }

    fn request(&self, interrupts: u32) {
        let mut source = self.0.lock().unwrap();
        source.1 = interrupts;
        source.0.set(true);
    }

    fn acknowledge(&self) {
        let (line, left) = &mut *self.0.lock().unwrap();
        *left = left.saturating_sub(1);
        if *left == 0 {
            line.set(false);
        }
    }
}

/// Reports each vector through a channel and acknowledges it at `source`.
fn reporting(source: &Source) -> (impl FnMut(u8) + Send + 'static, mpsc::Receiver<u8>) {
    let (sender, vectors) = mpsc::channel();
    let source = source.clone();
    let on_interrupt = move |vector| {
        source.acknowledge();
        // The test may have ended already.
        let _ = sender.send(vector);
    };
    (on_interrupt, vectors)
}

fn wait_for_flag(vm: &Vm) {
    wait_until("the guest sets its flag", || {
        let mut flag = [0];
        vm.read_ram(COUNTER, &mut flag).unwrap();
        flag == [1]
    });
}

fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
    let start = Instant::now();
    while !condition() {
        assert!(start.elapsed() < TIMEOUT, "{what}");
        std::thread::yield_now();
    }
}

#[test]
fn every_edge_is_delivered_once() {
    let vm = &vm();
    let source = Source::new(vm, PIN);
    let registers = Registers::new(vm);
    registers.set_entry(PIN, VECTOR.into());
    let (on_interrupt, vectors) = reporting(&source);
    run(
        vm,
        &[enable_lapic(), set_flag(), wait()],
        on_interrupt,
        move || {
            wait_for_flag(vm);
            for _ in 0..10_000 {
                source.request(1);
                assert_eq!(vectors.recv_timeout(TIMEOUT), Ok(VECTOR));
            }
            // The line stays active, but there is no further edge.
            source.request(2);
            assert_eq!(vectors.recv_timeout(TIMEOUT), Ok(VECTOR));
            assert!(vectors.recv_timeout(WATCH).is_err());
            assert!(!registers.remote_irr(PIN));
        },
    );
}

#[test]
fn serial_port_interrupts_when_the_transmitter_is_empty() {
    let vm = &vm();
    let registers = Registers::new(vm);
    registers.set_entry(serial::COM1_IRQ, VECTOR.into());
    let (sender, vectors) = mpsc::channel();
    let on_interrupt = move |vector| {
        let _ = sender.send(vector);
    };
    let serial = &Serial::new(std::io::sink(), vm.interrupts().line(serial::COM1_IRQ));
    let write = |register, value| assert_eq!(serial.write(register, &[value]), None);
    let code = [enable_lapic(), set_flag(), wait()];
    run(vm, &code, on_interrupt, move || {
        let interrupts = |expected| {
            if expected {
                assert_eq!(vectors.recv_timeout(TIMEOUT), Ok(VECTOR));
            }
            vectors.recv_timeout(WATCH).is_err()
        };
        wait_for_flag(vm);
        write(1, 0x02);
        assert!(interrupts(false), "OUT2 is inactive");
        write(4, 0x08);
        assert!(interrupts(true), "the event is still there");
        // A driver may send the next byte without reading the IIR.
        for _ in 0..3 {
            write(0, b'a');
            assert!(interrupts(true));
        }
        // Reading the IIR ends the event.
        let mut iir = [0];
        assert_eq!(serial.read(2, &mut iir), None);
        assert_eq!(iir, [0x02]);
        // Only a level-triggered entry shows whether the line itself is inactive.
        registers.set_entry(serial::COM1_IRQ, LEVEL | u64::from(VECTOR));
        assert!(interrupts(false), "the read makes the line inactive");
        registers.set_entry(serial::COM1_IRQ, VECTOR.into());
        write(4, 0);
        write(4, 0x08);
        assert!(interrupts(false));
        write(4, 0x18);
        write(0, b'a');
        assert!(interrupts(false), "loopback disconnects OUT2");
        write(4, 0x08);
        assert!(interrupts(true));
        write(1, 0);
        write(0, b'a');
        assert!(interrupts(false), "not enabled");
    });
}

/// Without a report of each EOI from KVM, only the first interrupt would arrive (D-2).
#[test]
fn level_is_delivered_again_after_each_eoi() {
    const COUNT: u32 = 5_000;
    let vm = &vm();
    let source = Source::new(vm, PIN);
    let registers = Registers::new(vm);
    registers.set_entry(PIN, LEVEL | u64::from(VECTOR));
    let (on_interrupt, vectors) = reporting(&source);
    run(vm, &[enable_lapic(), wait()], on_interrupt, move || {
        for _ in 0..3 {
            source.request(COUNT);
            for i in 0..COUNT {
                assert_eq!(vectors.recv_timeout(TIMEOUT), Ok(VECTOR), "{i}");
            }
            assert!(vectors.recv_timeout(WATCH).is_err(), "nothing is requested");
            assert!(!registers.remote_irr(PIN));
        }
    });
}

machine_code!(
    enable_lapic_later,
    ".code16",
    "2: cmp byte ptr [0x2000], 0",
    "je 2b",
);

#[test]
fn a_vcpu_that_becomes_ready_later_gets_the_level_interrupt() {
    let vm = &vm();
    let source = Source::new(vm, PIN);
    let registers = Registers::new(vm);
    registers.set_entry(PIN, LEVEL | u64::from(VECTOR));
    let (on_interrupt, vectors) = reporting(&source);
    let code = [enable_lapic_later(), enable_lapic(), wait()];
    run(vm, &code, on_interrupt, move || {
        source.request(2);
        assert!(vectors.recv_timeout(WATCH).is_err());
        assert!(!registers.remote_irr(PIN), "no vCPU has accepted it");
        // Nothing accesses the IOAPIC from now on.
        vm.write_ram(COUNTER, &[1]).unwrap();
        for _ in 0..2 {
            assert_eq!(vectors.recv_timeout(TIMEOUT), Ok(VECTOR));
        }
        assert!(vectors.recv_timeout(WATCH).is_err());
    });
}

#[test]
fn level_continues_after_the_vector_changed_before_the_eoi() {
    const COUNT: u8 = 200;
    let vm = &vm();
    let source = Source::new(vm, PIN);
    let registers = Registers::new(vm);
    registers.set_entry(PIN, LEVEL | u64::from(VECTOR));
    let (mut report, vectors) = reporting(&source);
    let from_handler = Registers::new(vm);
    // Each handler moves the interrupt to the next vector before its EOI.
    let on_interrupt = move |vector: u8| {
        from_handler.set_entry(PIN, LEVEL | u64::from(VECTOR + (vector - VECTOR + 1) % 100));
        assert!(from_handler.remote_irr(PIN));
        report(vector);
    };
    run(vm, &[enable_lapic(), wait()], on_interrupt, move || {
        source.request(COUNT.into());
        for i in 0..COUNT {
            assert_eq!(vectors.recv_timeout(TIMEOUT), Ok(VECTOR + i % 100));
        }
        assert!(vectors.recv_timeout(WATCH).is_err());
        assert!(!registers.remote_irr(PIN), "the last EOI arrived too");
    });
}

/// A LAPIC that has `vector` in service, as a level-triggered interrupt.
fn lapic_in_service(vector: u8) -> LapicState {
    let mut bytes = [0; 1024];
    for first in [0x100, 0x180] {
        let n = usize::from(vector);
        bytes[first + n / 32 * 16 + n % 32 / 8] |= 1 << (n % 8);
    }
    LapicState::from_bytes(bytes)
}

/// The state moves to a new IOAPIC while the handler runs, each time after it has changed the
/// vector. KVM reports the EOI only if the route is that of the old vector.
#[test]
fn level_continues_when_the_ioapic_is_restored_before_the_eoi() {
    const COUNT: u8 = 200;
    let vm = &vm();
    let empty = vm.interrupts().stop().state_beside();
    let source = Source::new(vm, PIN);
    let registers = Registers::new(vm);
    registers.set_entry(PIN, LEVEL | u64::from(VECTOR));
    let (mut report, vectors) = reporting(&source);
    let from_handler = Registers::new(vm);
    let interrupts = vm.interrupts().clone();
    let on_interrupt = move |vector: u8| {
        from_handler.set_entry(PIN, LEVEL | u64::from(VECTOR + (vector - VECTOR + 1) % 100));
        let stopped = interrupts.stop();
        let state = stopped.state_beside();
        assert!(state.pins[usize::from(PIN)].remote_irr);
        stopped.restore_beside(&empty, &[]).unwrap();
        assert!(!from_handler.remote_irr(PIN));
        let lapic = lapic_in_service(vector);
        stopped.restore_beside(&state, &[lapic]).unwrap();
        assert_eq!(stopped.state_beside(), state);
        report(vector);
    };
    run(vm, &[enable_lapic(), wait()], on_interrupt, move || {
        source.request(COUNT.into());
        for i in 0..COUNT {
            assert_eq!(vectors.recv_timeout(TIMEOUT), Ok(VECTOR + i % 100));
        }
        assert!(vectors.recv_timeout(WATCH).is_err());
        assert!(!registers.remote_irr(PIN), "the last EOI arrived too");
    });
}

#[test]
fn a_restored_ioapic_repeats_no_edge() {
    let vm = &vm();
    let empty = vm.interrupts().stop().state_beside();
    let mut line = vm.interrupts().line(PIN).unwrap();
    Registers::new(vm).set_entry(PIN, VECTOR.into());
    let (sender, vectors) = mpsc::channel();
    let on_interrupt = move |vector| {
        let _ = sender.send(vector);
    };
    let code = [enable_lapic(), set_flag(), wait()];
    run(vm, &code, on_interrupt, move || {
        let interrupts = vm.interrupts();
        wait_for_flag(vm);
        for _ in 0..1_000 {
            // Once while the line is active, and once while it is not.
            for active in [true, false] {
                line.set(active);
                if active {
                    assert_eq!(vectors.recv_timeout(TIMEOUT), Ok(VECTOR));
                }
                let stopped = interrupts.stop();
                let state = stopped.state_beside();
                stopped.restore_beside(&empty, &[]).unwrap();
                stopped.restore_beside(&state, &[]).unwrap();
            }
        }
        assert!(vectors.recv_timeout(WATCH).is_err());
    });
}

#[test]
fn a_refused_state_changes_nothing() {
    let vm = &vm();
    let registers = Registers::new(vm);
    registers.set_entry(PIN, LEVEL | u64::from(VECTOR));
    let stopped = vm.interrupts().stop();
    let before = stopped.state_beside();
    let mut state = before.clone();
    state.pins[usize::from(PIN)].entry = 0;
    state.pins[23].remote_irr = true;
    let result = stopped.restore_beside(&state, &[]);
    assert_eq!(result, Err(IoapicStateError::RemoteIrr(23)));
    assert_eq!(stopped.state_beside(), before);
}

// Masks and unmasks pin 5 all the time.
machine_code!(
    toggle_mask,
    ".code16",
    "mov byte ptr es:[0], 0x1a",
    "2: mov dword ptr es:[0x10], 0x18040",
    "mov dword ptr es:[0x10], 0x8040",
    "inc dword ptr [0x2000]",
    "jmp 2b",
);

#[test]
fn mask_changes_lose_no_level_interrupt() {
    const REQUESTS: u32 = 20_000;
    const CHANGES: u32 = 40_000;
    let vm = &vm();
    let source = Source::new(vm, PIN);
    let (on_interrupt, vectors) = reporting(&source);
    run(
        vm,
        &[enable_lapic(), toggle_mask()],
        on_interrupt,
        move || {
            let changes = || {
                let mut data = [0; 4];
                vm.read_ram(COUNTER, &mut data).unwrap();
                u32::from_le_bytes(data)
            };
            let mut requests = 0;
            while requests < REQUESTS || changes() < CHANGES {
                source.request(1);
                let vector = vectors.recv_timeout(TIMEOUT);
                assert_eq!(vector, Ok(VECTOR), "after {requests} requests");
                requests += 1;
            }
            println!("{requests} requests, {} mask changes", changes());
        },
    );
}

#[test]
fn an_unhandled_level_interrupt_is_slowed_down() {
    const COUNT: u32 = 35_000;
    let vm = &vm();
    let source = Source::new(vm, PIN);
    Registers::new(vm).set_entry(PIN, LEVEL | u64::from(VECTOR));
    let (mut report, vectors) = reporting(&source);
    let pauses = Arc::new(AtomicU32::new(0));
    let counter = Arc::clone(&pauses);
    let mut last = Instant::now();
    let on_interrupt = move |vector| {
        if last.elapsed() >= Duration::from_millis(10) {
            counter.fetch_add(1, Ordering::Relaxed);
        }
        last = Instant::now();
        report(vector);
    };
    run(vm, &[enable_lapic(), wait()], on_interrupt, move || {
        source.request(COUNT);
        for _ in 0..COUNT {
            assert_eq!(vectors.recv_timeout(TIMEOUT), Ok(VECTOR));
        }
        assert!(vectors.recv_timeout(WATCH).is_err());
    });
    // The host may add pauses of its own.
    let pauses = pauses.load(Ordering::Relaxed);
    assert!(pauses >= 3, "{pauses}");
}

// Gives pin 5 another vector whenever no interrupt keeps the guest busy.
machine_code!(
    change_vector,
    ".code16",
    "mov byte ptr es:[0], 0x1a",
    "2: mov dword ptr es:[0x10], 0x8040",
    "hlt",
    "mov dword ptr es:[0x10], 0x8041",
    "hlt",
    "jmp 2b",
);

/// The thread that ends the delay has to change the route in KVM then, and not only to send the
/// interrupt.
#[test]
fn a_delayed_interrupt_uses_a_vector_that_the_guest_changed_during_the_delay() {
    const COUNT: u32 = 65_000;
    let vm = &vm();
    let source = Source::new(vm, PIN);
    let (on_interrupt, vectors) = reporting(&source);
    let code = [enable_lapic(), change_vector()];
    run(vm, &code, on_interrupt, move || {
        let mut changes = 0;
        // There are six delays in a round. On a busy host, the guest may not run during any of
        // them.
        wait_until("the guest changes the vector during a delay", || {
            source.request(COUNT);
            // Between the rounds, the guest can change the vector without a delay.
            let mut last = None;
            for i in 0..COUNT {
                let vector = vectors.recv_timeout(TIMEOUT);
                let vector = vector.unwrap_or_else(|e| panic!("after {i} interrupts: {e}"));
                assert!([VECTOR, VECTOR + 1].contains(&vector), "{vector:#x}");
                changes += u32::from(last.is_some_and(|last| last != vector));
                last = Some(vector);
            }
            assert!(vectors.recv_timeout(WATCH).is_err());
            changes > 0
        });
        println!("{changes} changes");
    });
}

fn all_lines(vm: &Vm) -> Vec<IrqLine> {
    assert!(vm.interrupts().line(24).is_none());
    (0..24)
        .map(|pin| vm.interrupts().line(pin).unwrap())
        .collect()
}

/// A small pseudo-random generator, so that failures are repeatable.
fn random(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}

// Writes random values to random registers of the IOAPIC, and reads some. Bits 8-10
// stay 0, because the guest could otherwise reset itself with an INIT. The number of rounds
// is at 0x2004. This never ends.
machine_code!(
    random_accesses,
    ".code16",
    "mov ebx, 1",
    "2: inc dword ptr [0x2004]",
    "imul ebx, ebx, 1103515245",
    "add ebx, 12345",
    "mov eax, ebx",
    "shr eax, 16",
    "and al, 0x3e",
    "or al, 0x10",
    "mov es:[0], al",
    "imul ebx, ebx, 1103515245",
    "add ebx, 12345",
    "mov eax, ebx",
    "ror eax, 16",
    "and eax, 0xfffff8ff",
    "mov es:[0x10], eax",
    "imul ebx, ebx, 1103515245",
    "add ebx, 12345",
    "mov edi, ebx",
    "shr edi, 16",
    "mov ecx, edi",
    "and di, 0xffc",
    "test cx, 0x6000",
    "jnz 3f",
    "and di, 0x1c",
    "3: test cx, 0x1000",
    "jz 4f",
    "mov es:[di], eax",
    "mov es:[di + 1], al",
    "mov es:[di + 2], ax",
    "4: mov eax, es:[di]",
    "mov al, es:[di + 3]",
    "mov ax, es:[di + 1]",
    "jmp 2b",
);

/// The guest runs until there was enough of everything. On a busy host that takes longer, and
/// the test fails only if the guest stands still or gets no interrupts.
#[test]
fn random_guest_accesses_do_not_stop_the_vmm() {
    const ROUNDS: u32 = 100_000;
    const INTERRUPTS: u32 = 300;
    /// Many times the number that a slow host needs for the interrupts.
    const MOST_ROUNDS: u32 = 2_000_000;
    let vm = &vm();
    let lines = Arc::new(Mutex::new(all_lines(vm)));
    let from_handler = Arc::clone(&lines);
    let count = Arc::new(AtomicU32::new(0));
    let counter = Arc::clone(&count);
    let on_interrupt = move |_| {
        counter.fetch_add(1, Ordering::Relaxed);
        // Otherwise the guest would only run its interrupt handler.
        for line in from_handler.lock().unwrap().iter_mut() {
            line.set(false);
        }
    };
    let code = [enable_lapic(), random_accesses()];
    run(vm, &code, on_interrupt, move || {
        let mut state = 1;
        let mut last = 0;
        let mut progress = Instant::now();
        loop {
            let r = random(&mut state);
            lines.lock().unwrap()[(r >> 8) as usize % 24].set(r & 1 != 0);
            let mut rounds = [0; 4];
            vm.read_ram(COUNTER + 4, &mut rounds).unwrap();
            let rounds = u32::from_le_bytes(rounds);
            let interrupts = count.load(Ordering::Relaxed);
            if rounds >= ROUNDS && interrupts >= INTERRUPTS {
                println!("{rounds} rounds, {interrupts} interrupts");
                break;
            }
            if rounds != last {
                (last, progress) = (rounds, Instant::now());
            }
            let seen = format_args!("{rounds} rounds, {interrupts} interrupts");
            assert!(progress.elapsed() < TIMEOUT, "no progress after {seen}");
            assert!(rounds < MOST_ROUNDS, "{seen}");
            std::thread::yield_now();
        }
    });
}

/// Every delivery mode and destination is accepted or refused by the real KVM.
#[test]
fn random_accesses_with_all_values_do_not_panic() {
    let vm = &vm();
    let _vcpu = vm.create_vcpus().unwrap().remove(0);
    let registers = Registers::new(vm);
    let mut lines = all_lines(vm);
    let mut state = 1;
    for _ in 0..100_000 {
        let r = random(&mut state);
        let data = random(&mut state).to_le_bytes();
        let offset = [0, 0, 0x10, 0x10, r >> 16 & 0xff0][(r >> 8) as usize % 5];
        registers.write(offset, &data[..1 + (r >> 32) as usize % 8]);
        lines[(r >> 40) as usize % 24].set(r & 1 != 0);
    }
    // A known entry still works.
    registers.set_entry(PIN, LEVEL | MASKED);
    assert!(!registers.remote_irr(PIN));
}

// All vCPUs run this at `SMP_CODE`. The byte at 0x2000 says whether the LAPICs use xAPIC
// mode. After the start, FS covers all addresses and EDI is the ID of the vCPU.
machine_code!(
    smp_start,
    ".code16",
    "cli",
    "xor ax, ax",
    "mov ds, ax",
    "mov ss, ax",
    // A data segment from 0 to 4 GiB, which stays after protected mode.
    "lgdt [0x2010]",
    "mov eax, cr0",
    "or al, 1",
    "mov cr0, eax",
    "mov bx, 8",
    "mov fs, bx",
    "and al, 0xfe",
    "mov cr0, eax",
    "mov eax, 1",
    "cpuid",
    "shr ebx, 24",
    "mov edi, ebx",
    "mov esp, edi",
    "shl esp, 8",
    "add esp, 0x8000",
    "mov ebp, 0xfee00000",
    "cmp byte ptr [0x2000], 0",
    "jne 3f",
    // x2APIC mode. The logical ID is 1 << ID.
    "mov ecx, 0x1b",
    "rdmsr",
    "or eax, 0x400",
    "wrmsr",
    "mov ecx, 0x80f",
    "xor edx, edx",
    "mov eax, 0x1ff",
    "wrmsr",
    "test edi, edi",
    "jnz 5f",
    "mov ecx, 0x830",
    "mov eax, 0xc4500", // INIT to all others
    "wrmsr",
    "mov eax, 0xc4605", // SIPI
    "wrmsr",
    "jmp 5f",
    // xAPIC mode with the flat model, where the guest sets the logical ID.
    "3: mov dword ptr fs:[ebp + 0xe0], 0xffffffff",
    "mov eax, 0x1000000",
    "mov ecx, edi",
    "shl eax, cl",
    "mov fs:[ebp + 0xd0], eax",
    "mov dword ptr fs:[ebp + 0xf0], 0x1ff",
    "test edi, edi",
    "jnz 5f",
    "mov dword ptr fs:[ebp + 0x300], 0xc4500",
    "mov dword ptr fs:[ebp + 0x300], 0xc4605",
    "5: lock inc byte ptr [0x2001]",
    "sti",
    "test edi, edi",
    "jnz 6f",
    "mov bx, 0x6000",
    "jmp bx",
    "6: hlt",
    "jmp 6b",
);

// Reports the vector and the vCPU, and then ends the interrupt.
machine_code!(
    smp_handler,
    ".code16",
    "mov ah, 0",
    "push edx",
    "push ecx",
    "mov ecx, edi",
    "mov ah, cl",
    "out 0xf0, ax",
    "xor eax, eax",
    "cmp byte ptr [0x2000], 0",
    "jne 2f",
    "xor edx, edx",
    "mov ecx, 0x80b",
    "wrmsr",
    "jmp 3f",
    "2: mov fs:[ebp + 0xb0], eax",
    "3: pop ecx",
    "pop edx",
    "pop eax",
    ".byte 0xcf", // iret with 16-bit operands
);

const SMP_CODE: u64 = 0x5000;
/// What vCPU 0 does after the start. The others only wait.
const FIRST_VCPU_CODE: u64 = 0x6000;
const SMP_VCPUS: u32 = 4;
const LOGICAL: u64 = 1 << 11;
const LOWEST_PRIORITY: u64 = 1 << 8;

/// Calls a function with the vector and the vCPU of each interrupt.
struct SmpPort<F>(F);

impl<F: Fn(u8, u8) + Send + Sync> Device for SmpPort<F> {
    fn read(&self, _: u64, _: &mut [u8]) -> Option<ConfigChange> {
        None
    }
    fn write(&self, _: u64, data: &[u8]) -> Option<ConfigChange> {
        self.0(data[0], data[1]);
        None
    }
}

/// Creates vCPUs that begin at `smp_start`. Later, vCPU 0 runs `code`.
fn smp_vcpus(vm: &Vm, xapic: bool, code: &[u8]) -> Vec<Vcpu> {
    write_handlers(vm, smp_handler());
    vm.write_ram(SMP_CODE, smp_start()).unwrap();
    vm.write_ram(FIRST_VCPU_CODE, code).unwrap();
    vm.write_ram(COUNTER, &[xapic.into(), 0]).unwrap();
    // The descriptor of the table, and the table: nothing, and flat data.
    let table: [u64; 2] = [0, 0x00cf_9300_0000_ffff];
    vm.write_ram(COUNTER + 0x10, &[15, 0, 0x20, 0x20, 0, 0])
        .unwrap();
    vm.write_ram(COUNTER + 0x20, table.map(u64::to_le_bytes).as_flattened())
        .unwrap();

    let mut vcpus = vm.create_vcpus().unwrap();
    let mut r = vcpus[0].registers().unwrap();
    r.special.cs.selector = 0;
    r.special.cs.base = 0;
    r.general.rip = SMP_CODE;
    r.general.rflags = 2;
    vcpus[0].set_registers(&r).unwrap();
    vcpus
}

fn wait_for_vcpus(vm: &Vm, count: usize) {
    wait_until("all vCPUs are ready", || {
        let mut ready = [0];
        vm.read_ram(COUNTER + 1, &mut ready).unwrap();
        usize::from(ready[0]) == count
    });
}

/// Runs `test` while all vCPUs of `vm` wait for interrupts.
fn run_smp(
    vm: &Vm,
    xapic: bool,
    on_interrupt: impl Fn(u8, u8) + Send + Sync + 'static,
    test: impl FnOnce(),
) {
    run_smp_with(vm, xapic, None, wait(), on_interrupt, test);
}

/// The same, while vCPU 0 runs `code` and can use one more device.
fn run_smp_with(
    vm: &Vm,
    xapic: bool,
    device: Option<Arc<MsixDevice>>,
    code: &[u8],
    on_interrupt: impl Fn(u8, u8) + Send + Sync + 'static,
    test: impl FnOnce(),
) {
    let vcpus = smp_vcpus(vm, xapic, code);
    let count = vcpus.len();
    let interrupts = Arc::new(AtomicU32::new(0));
    let counter = Arc::clone(&interrupts);
    let on_interrupt = move |vector, vcpu| {
        counter.fetch_add(1, Ordering::SeqCst);
        on_interrupt(vector, vcpu);
    };
    let (bus, mut editor) = DeviceBus::new(vm.address_map().clone());
    vm.interrupts().attach(&mut editor).unwrap();
    editor
        .add_ports(0xf0, 2, Arc::new(SmpPort(on_interrupt)))
        .unwrap();
    if let Some(device) = device {
        editor.add_mmio(MSIX_BAR, MSIX_BAR_SIZE, device).unwrap();
    }
    let control = Control::new(editor).0;
    let mut threads = VcpuThreads::new(vcpus, Arc::new(bus), control).unwrap();
    let ids = Threads::new(&mut threads);
    threads.resume(TIMEOUT).unwrap();
    wait_for_vcpus(vm, count);
    // If this panics, dropping `threads` ends the guest.
    if let Err(panic) = catch_unwind(AssertUnwindSafe(test)) {
        let interrupts = || interrupts.load(Ordering::SeqCst) as usize;
        println!("{}", ids.describe(&mut threads, interrupts));
        resume_unwind(panic);
    }
    let ended = threads.end(TIMEOUT).unwrap();
    assert!(ended.failures.is_empty(), "{:?}", ended.failures);
}

/// Requests `COUNT` interrupts three times without a break. Returns how many each vCPU
/// handled.
fn level_with_several_vcpus(xapic: bool, destination: u64) -> [u32; SMP_VCPUS as usize] {
    const COUNT: u32 = 5_000;
    let vm = &vm_with(SMP_VCPUS);
    let source = Source::new(vm, PIN);
    let registers = Registers::new(vm);
    registers.set_entry(PIN, LEVEL | u64::from(VECTOR) | destination);
    let counts = Arc::new([const { AtomicU32::new(0) }; SMP_VCPUS as usize]);
    let (counter, device) = (Arc::clone(&counts), source.clone());
    let on_interrupt = move |vector, vcpu: u8| {
        assert_eq!(vector, VECTOR);
        device.acknowledge();
        counter[usize::from(vcpu)].fetch_add(1, Ordering::SeqCst);
    };
    let left = || source.0.lock().unwrap().1;
    run_smp(vm, xapic, on_interrupt, || {
        for _ in 0..3 {
            source.request(COUNT);
            // Every EOI has to be reported, or this stops.
            wait_until("the device is satisfied", || left() == 0);
            wait_until("the last EOI arrives", || !registers.remote_irr(PIN));
        }
        std::thread::sleep(WATCH);
        assert!(!registers.remote_irr(PIN));
    });
    let counts = counts.each_ref().map(|c| c.load(Ordering::SeqCst));
    println!("xAPIC mode: {xapic}, entry {destination:#x}: {counts:?}");
    counts
}

#[test]
fn level_reaches_one_vcpu_at_a_logical_destination() {
    for xapic in [false, true] {
        for id in 0..4 {
            let counts = level_with_several_vcpus(xapic, LOGICAL | 1 << (56 + id));
            let mut expected = [0; 4];
            expected[id] = 15_000;
            assert_eq!(counts, expected);
        }
    }
}

#[test]
fn level_reaches_any_of_several_vcpus_with_the_lowest_priority() {
    for xapic in [false, true] {
        let counts = level_with_several_vcpus(xapic, LOGICAL | LOWEST_PRIORITY | 0b1110 << 56);
        assert_eq!(counts[0], 0);
        assert_eq!(counts.iter().sum::<u32>(), 15_000);
    }
}

/// Each vCPU gets the interrupt and reports an EOI.
#[test]
fn level_reaches_all_vcpus_of_a_logical_destination() {
    for xapic in [false, true] {
        let counts = level_with_several_vcpus(xapic, LOGICAL | 0b1110 << 56);
        assert_eq!(counts[0], 0);
        assert!(counts[1..].iter().all(|&c| c > 0), "{counts:?}");
    }
}

/// KVM reports an EOI only with its vector. That of an edge-triggered interrupt on
/// another vCPU looks the same, so the level-triggered one may come too often. It must
/// never be lost.
#[test]
fn another_vcpu_can_use_the_vector_of_a_level_interrupt() {
    const COUNT: u32 = 20_000;
    let vm = &vm_with(SMP_VCPUS);
    let level = Source::new(vm, PIN);
    let mut edge = vm.interrupts().line(PIN + 1).unwrap();
    let registers = Registers::new(vm);
    // vCPU 1 and vCPU 2, with physical destinations.
    registers.set_entry(PIN, LEVEL | u64::from(VECTOR) | 1 << 56);
    registers.set_entry(PIN + 1, u64::from(VECTOR) | 2 << 56);
    let edges = Arc::new(AtomicU32::new(0));
    let levels = Arc::new(AtomicU32::new(0));
    let (device, edge_counter) = (level.clone(), Arc::clone(&edges));
    let level_counter = Arc::clone(&levels);
    let other = Registers::new(vm);
    let on_interrupt = move |_, vcpu| {
        if vcpu == 1 {
            device.acknowledge();
            level_counter.fetch_add(1, Ordering::SeqCst);
        } else {
            assert_eq!(vcpu, 2);
            // When the routes change, KVM looks for vectors in service.
            let edges = edge_counter.load(Ordering::SeqCst);
            other.set_entry(PIN + 2, u64::from(0x50 + edges % 2) | 3 << 56);
            edge_counter.fetch_add(1, Ordering::SeqCst);
        }
    };
    run_smp(vm, false, on_interrupt, || {
        for i in 0..COUNT {
            level.request(1);
            edge.set(true);
            edge.set(false);
            wait_until("both interrupts arrive", || {
                level.0.lock().unwrap().1 == 0 && edges.load(Ordering::SeqCst) > i
            });
        }
        wait_until("the last EOI arrives", || !registers.remote_irr(PIN));
        assert_eq!(edges.load(Ordering::SeqCst), COUNT);
    });
    println!(
        "{} level-triggered interrupts for {COUNT} requests",
        levels.load(Ordering::SeqCst)
    );
}

/// The vectors of `CHANGING_PIN`. They have a lower priority than `VECTOR`.
const CHANGING: std::ops::Range<u8> = 0x30..0x40;
const CHANGING_PIN: u8 = 6;
const EDGE_PIN: u8 = 7;
/// Another level-triggered input with `VECTOR`, for `SHARING_VCPU`. No input with a lower
/// priority can use this vCPU, because it would hardly get a turn.
const SHARING_PIN: u8 = 9;
const SHARING_VCPU: u8 = 0;
/// Its entry changes, but nobody uses it.
const UNUSED_PIN: u8 = 8;
/// The vCPU that gets edges with `VECTOR` if there are several.
const EDGE_VCPU: u8 = 0;

machine_code!(spin, ".code16", "2: pause", "jmp 2b");

/// While this is not 0, `start_one_shots` starts no timer.
const NO_ONE_SHOTS: u64 = 0x2004;

// Starts a timer for one shot with the vector 0x40 again and again. It needs up to 16 µs, and most
// of the time it is over.
machine_code!(
    start_one_shots,
    ".code16",
    "xor edx, edx",
    "xor ebx, ebx",
    "cmp byte ptr [0x2000], 0",
    "jne 4f",
    "mov ecx, 0x832", // the LVT entry
    "mov eax, 0x40",
    "wrmsr",
    "mov ecx, 0x83e", // steps of 1 ns
    "mov eax, 0xb",
    "wrmsr",
    "mov ecx, 0x838", // the initial count
    "2: pause",
    "cmp byte ptr [0x2004], 0",
    "jne 2b",
    "add ebx, 1237",
    "mov eax, ebx",
    "and eax, 0x3fff",
    "inc eax",
    "wrmsr",
    "mov si, 500",
    "3: pause",
    "dec si",
    "jnz 3b",
    "jmp 2b",
    "4: mov dword ptr fs:[ebp + 0x320], 0x40",
    "mov dword ptr fs:[ebp + 0x3e0], 0xb",
    "5: pause",
    "cmp byte ptr [0x2004], 0",
    "jne 5b",
    "add ebx, 1237",
    "mov eax, ebx",
    "and eax, 0x3fff",
    "inc eax",
    "mov fs:[ebp + 0x380], eax",
    "mov si, 500",
    "6: pause",
    "dec si",
    "jnz 6b",
    "jmp 5b",
);

/// A guest with level-triggered interrupts that never end.
#[derive(Debug, Clone, Copy)]
struct Endless {
    vcpus: u32,
    xapic: bool,
    /// The destination of `PIN`, which always uses `VECTOR`.
    fixed: Option<u64>,
    /// The destination of `CHANGING_PIN`. Each handler changes its vector before the EOI.
    changing: Option<u64>,
    /// Whether `EDGE_VCPU` gets edges with `VECTOR`, one after the other.
    edges: bool,
    /// Whether `SHARING_PIN` uses `VECTOR` too, with another vCPU.
    shares: bool,
    /// Whether each handler of `CHANGING_PIN` also changes the destination.
    moves: bool,
    /// Whether the vCPUs wait with HLT. Most tests are about the check of the EOIs, and
    /// should not depend on how the vCPUs wait.
    halts: bool,
    /// Whether the vCPU that gets `PIN` also has a periodic timer with `VECTOR`. The first move
    /// starts it.
    ///
    /// KVM reports the EOI of the timer like that of the input, so an input that waits for a
    /// lost EOI would go on. Such a mistake only shows without the timer.
    timer: bool,
    /// Whether vCPU 0, which gets `PIN`, starts a timer for one shot with `VECTOR` again and
    /// again. In the saved state, the timer is often over while the input waits for its delivery.
    one_shots: bool,
}

impl Endless {
    fn timer_vcpu(&self) -> usize {
        usize::from(self.vcpus > 1)
    }
}

/// What a move to a new VM needs.
struct Saved {
    vcpus: Vec<StateAtClocks>,
    clocks: ClockState,
    moment: ClockMoment,
    ioapic: IoapicState,
    /// EOIs that KVM has not reported.
    accepted: usize,
}

const ENDLESS: [Endless; 5] = {
    const ONE_VCPU: Endless = Endless {
        vcpus: 1,
        xapic: false,
        fixed: Some(0),
        changing: None,
        edges: false,
        shares: false,
        moves: false,
        halts: false,
        timer: false,
        one_shots: false,
    };
    const FOUR_VCPUS: Endless = Endless {
        vcpus: 4,
        xapic: false,
        fixed: Some(1 << 56),
        changing: Some(LOGICAL | LOWEST_PRIORITY | 0b1100 << 56),
        edges: true,
        shares: false,
        moves: false,
        halts: false,
        timer: false,
        one_shots: false,
    };
    [
        ONE_VCPU,
        Endless {
            fixed: None,
            changing: Some(0),
            ..ONE_VCPU
        },
        FOUR_VCPUS,
        Endless {
            xapic: true,
            ..FOUR_VCPUS
        },
        Endless {
            edges: false,
            shares: true,
            moves: true,
            ..FOUR_VCPUS
        },
    ]
};

/// The devices of one VM. Their lines are always active.
struct EndlessDevices {
    setup: Endless,
    registers: Mutex<Registers>,
    edge: Mutex<IrqLine>,
    _levels: [IrqLine; 3],
    /// Interrupts of `PIN`, of `CHANGING_PIN`, of `EDGE_PIN` and of `SHARING_PIN`.
    counts: [AtomicU32; 4],
}

impl EndlessDevices {
    fn new(vm: &Vm, setup: Endless) -> Self {
        let line = |pin| {
            let mut line = vm.interrupts().line(pin).unwrap();
            line.set(true);
            line
        };
        Self {
            setup,
            registers: Mutex::new(Registers::new(vm)),
            edge: Mutex::new(line(EDGE_PIN)),
            _levels: [PIN, CHANGING_PIN, SHARING_PIN].map(line),
            counts: Default::default(),
        }
    }

    /// Does what the guest does when it starts, after its LAPICs are ready.
    fn start(&self) {
        let registers = self.registers.lock().unwrap();
        if let Some(destination) = self.setup.fixed {
            registers.set_entry(PIN, LEVEL | u64::from(VECTOR) | destination);
        }
        if let Some(destination) = self.setup.changing {
            registers.set_entry(
                CHANGING_PIN,
                LEVEL | u64::from(CHANGING.start) | destination,
            );
        }
        if self.setup.shares {
            let destination = u64::from(SHARING_VCPU) << 56;
            registers.set_entry(SHARING_PIN, LEVEL | u64::from(VECTOR) | destination);
        }
        if self.setup.edges {
            registers.set_entry(EDGE_PIN, u64::from(VECTOR) | u64::from(EDGE_VCPU) << 56);
            self.raise_edge();
        }
    }

    fn raise_edge(&self) {
        let mut edge = self.edge.lock().unwrap();
        edge.set(false);
        edge.set(true);
    }

    fn interrupt(&self, vector: u8, vcpu: u8) {
        let index = if CHANGING.contains(&vector) {
            let next = CHANGING.start + (vector + 1 - CHANGING.start) % CHANGING.len() as u8;
            let mut entry = LEVEL | u64::from(next) | self.setup.changing.unwrap();
            if self.setup.moves {
                // One of the two vCPUs, and then the other.
                entry &= !(1 << if next.is_multiple_of(2) { 58 } else { 59 });
            }
            self.registers
                .lock()
                .unwrap()
                .set_entry(CHANGING_PIN, entry);
            1
        } else if self.setup.edges && vcpu == EDGE_VCPU {
            // The new route makes KVM look for vectors in service.
            let count = self.counts[2].load(Ordering::SeqCst);
            let entry = u64::from(0x50 + count as u8 % 2) | 3 << 56;
            self.registers.lock().unwrap().set_entry(UNUSED_PIN, entry);
            self.raise_edge();
            2
        } else {
            assert_eq!(vector, VECTOR);
            if self.setup.shares && vcpu == SHARING_VCPU {
                3
            } else {
                0
            }
        };
        self.counts[index].fetch_add(1, Ordering::SeqCst);
    }

    fn counts(&self) -> [u32; 4] {
        self.counts.each_ref().map(|c| c.load(Ordering::SeqCst))
    }

    /// Which of the counts must grow.
    fn used(&self) -> [bool; 4] {
        let setup = &self.setup;
        [
            setup.fixed.is_some(),
            setup.changing.is_some(),
            setup.edges,
            setup.shares,
        ]
    }
}

/// A VM with an [`Endless`] guest.
struct EndlessVm {
    // Before the VM, so that the threads end first.
    threads: VcpuThreads,
    ids: Threads,
    /// Exists while the vCPUs are paused.
    stopped: Option<StoppedInterrupts>,
    devices: Arc<EndlessDevices>,
    /// Whether the timer of [`Endless::timer`] runs.
    has_timer: bool,
    vm: Vm,
}

impl EndlessVm {
    fn new(setup: Endless) -> Self {
        let vm = vm_with(setup.vcpus);
        let code = match setup {
            Endless { halts: true, .. } => wait(),
            Endless {
                one_shots: true, ..
            } => start_one_shots(),
            _ => spin(),
        };
        let vcpus = smp_vcpus(&vm, setup.xapic, code);
        if !setup.halts {
            // The other vCPUs, too.
            let hlt = smp_start().len() as u64 - 3;
            let mut code = [0; 3];
            vm.read_ram(SMP_CODE + hlt, &mut code).unwrap();
            assert_eq!(code, [0xf4, 0xeb, 0xfd]); // hlt; jmp to it
            vm.write_ram(SMP_CODE + hlt, &[0x90]).unwrap(); // nop
        }
        let stopped = vm.interrupts().stop();
        let devices = EndlessDevices::new(&vm, setup);
        let mut new = Self::with(vm, stopped, devices, vcpus);
        new.resume();
        wait_for_vcpus(&new.vm, setup.vcpus as usize);
        new.devices.start();
        new
    }

    /// Creates the threads.
    fn with(vm: Vm, stopped: StoppedInterrupts, devices: EndlessDevices, vcpus: Vec<Vcpu>) -> Self {
        let devices = Arc::new(devices);
        let (bus, mut editor) = DeviceBus::new(vm.address_map().clone());
        vm.interrupts().attach(&mut editor).unwrap();
        let for_port = Arc::clone(&devices);
        let port = SmpPort(move |vector, vcpu| for_port.interrupt(vector, vcpu));
        editor.add_ports(0xf0, 2, Arc::new(port)).unwrap();
        let threads = VcpuThreads::new(vcpus, Arc::new(bus), Control::new(editor).0);
        let mut threads = threads.unwrap();
        Self {
            ids: Threads::new(&mut threads),
            threads,
            stopped: Some(stopped),
            devices,
            has_timer: false,
            vm,
        }
    }

    /// Waits for any moment, or for one soon after a handler has begun. The EOI is then near.
    fn spin(&mut self, random: u64) {
        let any_moment = random.is_multiple_of(4);
        let range = if any_moment { 100_000 } else { 10_000 };
        let before = self.devices.counts();
        let start = Instant::now();
        while !any_moment && self.devices.counts() == before {
            if start.elapsed() >= TIMEOUT {
                panic!("no interrupt after {before:?}\n{}", self.describe());
            }
            std::hint::spin_loop();
        }
        let end = Instant::now() + Duration::from_nanos((random >> 8) % range);
        while Instant::now() < end {
            std::hint::spin_loop();
        }
    }

    /// Waits until each input has caused more interrupts.
    fn wait_for_interrupts(&mut self) {
        let before = self.devices.counts();
        let used = self.devices.used();
        for (index, _) in used.iter().enumerate().filter(|(_, used)| **used) {
            let start = Instant::now();
            while self.devices.counts()[index].wrapping_sub(before[index]) < 3 {
                if start.elapsed() >= TIMEOUT {
                    let now = self.devices.counts();
                    let state = self.describe();
                    panic!("input {index}: {before:?} {now:?}\n{state}");
                }
                std::thread::yield_now();
            }
        }
    }

    /// Waits for interrupts of `PIN` while no timer can stand for them, and lets the guest start its
    /// timers again.
    fn wait_without_one_shots(&mut self) {
        // The first three can be those of the restored timer, and of one that the guest was about
        // to start.
        self.wait_for_interrupts();
        self.wait_for_interrupts();
        self.vm.write_ram(NO_ONE_SHOTS, &[0]).unwrap();
    }

    /// Waits for interrupts of the timer, after `PIN` is masked.
    fn wait_for_timer(&mut self) {
        let registers = self.devices.registers.lock().unwrap();
        registers.set_entry(PIN, MASKED);
        drop(registers);
        // At most two were on the way.
        for _ in 0..2 {
            let before = self.devices.counts()[0];
            let start = Instant::now();
            while self.devices.counts()[0].wrapping_sub(before) < 3 {
                if start.elapsed() >= TIMEOUT {
                    panic!("the timer does not go on\n{}", self.describe());
                }
                std::thread::yield_now();
            }
        }
    }

    /// Where the interrupts are. If the EOIs were checked wrongly, an input waits for an EOI,
    /// and no LAPIC has its interrupt. Otherwise, a LAPIC still has it.
    fn describe(&mut self) -> String {
        let interrupts = || {
            let sum = |sum: u32, count: &u32| sum.wrapping_add(*count);
            self.devices.counts().iter().fold(0, sum) as usize
        };
        // At first without a stop of the devices.
        println!("{}", self.ids.describe(&mut self.threads, interrupts));
        let Saved { vcpus, ioapic, .. } = self.pause();
        let mut text = format!("{:?}\n", self.devices.setup);
        for (index, pin) in ioapic.pins.iter().enumerate() {
            if pin.route.is_some() {
                text += &format!("input {index}: {pin:x?}\n");
            }
        }
        for vcpu in &vcpus {
            let vectors = |has: fn(&LapicState, u8) -> bool| -> Vec<u8> {
                (0..=255).filter(|&v| has(&vcpu.lapic, v)).collect()
            };
            text += &format!(
                "vCPU {}: state {}, RIP {:#x}, IRR {:x?}, ISR {:x?}, TMR {:x?}\n",
                vcpu.id,
                vcpu.mp_state,
                vcpu.general.rip,
                vectors(LapicState::is_requested),
                vectors(LapicState::is_in_service),
                vectors(LapicState::is_level_triggered),
            );
        }
        text
    }

    fn pause(&mut self) -> Saved {
        let paused = self.threads.pause(TIMEOUT).unwrap();
        let read = || paused.on_each(|vcpu| vcpu.clock().unwrap()).unwrap();
        let (clocks, moment) = read_clocks(&self.vm, read);
        // The lines of the devices never change, so only the timer is left. The LAPICs come
        // after that, and the IOAPIC comes last.
        let stopped = self.stopped.insert(self.vm.interrupts().stop());
        let for_vcpus = moment.clone();
        let vcpus = paused.on_each(move |vcpu| vcpu.state_since(&for_vcpus));
        let vcpus: Vec<_> = vcpus.unwrap().into_iter().map(Result::unwrap).collect();
        let (ioapic, accepted) = stopped.state(&moment, &vcpus).unwrap();
        Saved {
            vcpus,
            clocks,
            moment,
            ioapic,
            accepted,
        }
    }

    fn resume(&mut self) {
        self.stopped = None;
        self.threads.resume(TIMEOUT).unwrap();
    }

    /// Creates a new VM with the RAM of this one, which must be paused.
    fn moved(&self, saved: &Saved) -> Result<Self, IoapicStateError> {
        let setup = self.devices.setup;
        let states = saved.vcpus.iter().cloned();
        let mut vcpus: Vec<VcpuState> = states.map(StateAtClocks::into_state).collect();
        if setup.timer {
            let lapic = &mut vcpus[setup.timer_vcpu()].lapic;
            if !self.has_timer {
                start_timer(lapic);
            }
            let timer = lapic.timer();
            assert_eq!(
                (timer.mode, timer.vector, timer.initial),
                (Some(TimerMode::Periodic), VECTOR, TIMER_PERIOD)
            );
        }
        let vm = vm_with(setup.vcpus);
        let mut ram = vec![0; RAM_SIZE as usize];
        self.vm.read_ram(0, &mut ram).unwrap();
        vm.write_ram(0, &ram).unwrap();
        if setup.one_shots {
            vm.write_ram(NO_ONE_SHOTS, &[1]).unwrap();
        }
        let prepared = vm.create_vcpus_to_restore().unwrap().prepare(vcpus);
        let prepared = prepared.unwrap();
        let timed = prepared.set_clocks(&saved.clocks, Duration::ZERO);
        let vcpus = timed.unwrap().finish().unwrap();
        let stopped = vm.interrupts().stop();
        let devices = EndlessDevices::new(&vm, setup);
        stopped.restore(&saved.ioapic, &vcpus)?;
        let mut new = Self::with(vm, stopped, devices, vcpus.vcpus);
        new.has_timer = setup.timer;
        new.resume();
        Ok(new)
    }

    fn end(self) {
        let ended = self.threads.end(TIMEOUT).unwrap();
        assert!(ended.failures.is_empty(), "{:?}", ended.failures);
    }
}

/// 300 µs, in steps of 1 ns. KVM makes periods below 200 µs longer.
const TIMER_PERIOD: u32 = 300_000;

fn start_timer(lapic: &mut LapicState) {
    let mut bytes = *lapic.as_bytes();
    for (register, value) in [
        (0x320, 1 << 17 | u32::from(VECTOR)),
        (0x3e0, 0b1011),
        (0x380, TIMER_PERIOD),
        (0x390, TIMER_PERIOD),
    ] {
        bytes[register..register + 4].copy_from_slice(&value.to_le_bytes());
    }
    *lapic = LapicState::from_bytes(bytes);
}

/// Stops the guest at random moments, and moves it to a new VM each time, or lets it continue.
fn move_endless_interrupts(setup: Endless, moves: u32) {
    let mut guest = EndlessVm::new(setup);
    let mut state = 1;
    let [mut corrected, mut unfinished, mut pauses] = [0; 3];
    for moved in 0..moves {
        let start = Instant::now();
        loop {
            assert!(start.elapsed() < TIMEOUT, "after {moved} moves, {setup:?}");
            guest.wait_for_interrupts();
            guest.spin(random(&mut state));
            let saved = guest.pause();
            let halted = saved
                .vcpus
                .iter()
                .any(|vcpu| vcpu.mp_state == KVM_MP_STATE_HALTED);
            let accepted = saved.accepted;
            corrected += accepted;
            unfinished += saved
                .ioapic
                .pins
                .iter()
                .filter(|pin| pin.remote_irr)
                .count();
            pauses += 1;
            // The guest that was stopped still gets the reports.
            let stopped = guest.stopped.as_ref().unwrap();
            let again = stopped.state(&saved.moment, &saved.vcpus).unwrap();
            let first = (saved.ioapic.clone(), accepted);
            assert_eq!(again, first, "after {moved} moves");
            // The EOIs without a report are rare, and a new VM takes long.
            let is_right_moment = if setup.halts {
                halted
            } else if setup.one_shots {
                let lapic = &saved.vcpus[0].lapic;
                let timer = lapic.timer();
                let is_level = lapic.is_requested(VECTOR) && lapic.is_level_triggered(VECTOR);
                is_level && timer.initial != 0 && timer.remaining <= 1
            } else {
                accepted > 0 || random(&mut state).is_multiple_of(16)
            };
            if is_right_moment {
                let new = guest.moved(&saved).unwrap();
                std::mem::replace(&mut guest, new).end();
                if setup.one_shots {
                    guest.wait_without_one_shots();
                }
                break;
            }
            guest.resume();
        }
    }
    guest.wait_for_interrupts();
    if setup.timer {
        guest.wait_for_timer();
    }
    guest.end();
    println!(
        "{setup:?}: {moves} moves, {pauses} pauses, {corrected} EOIs without a report, \
         {unfinished} unfinished interrupts"
    );
}

#[test]
fn level_interrupts_continue_in_a_new_vm() {
    for setup in ENDLESS {
        move_endless_interrupts(setup, 100);
    }
}

#[test]
fn a_timer_with_the_vector_of_a_level_interrupt_continues_in_a_new_vm() {
    for setup in ENDLESS {
        let setup = Endless {
            timer: true,
            ..setup
        };
        move_endless_interrupts(setup, 30);
    }
}

/// Each move happens while the level-triggered interrupt waits for its delivery, and the timer is
/// over. The restored timer ends at once, and its request and the older one can become one.
#[test]
fn a_level_interrupt_stays_when_a_timer_with_its_vector_ends_during_the_move() {
    for xapic in [false, true] {
        let setup = Endless {
            xapic,
            one_shots: true,
            ..ENDLESS[0]
        };
        move_endless_interrupts(setup, 200);
    }
}

/// Each move happens while at least one vCPU is halted.
#[test]
fn level_interrupts_continue_after_a_move_during_hlt() {
    for setup in ENDLESS.into_iter().filter(|setup| setup.vcpus > 1) {
        let setup = Endless {
            halts: true,
            ..setup
        };
        move_endless_interrupts(setup, 20);
    }
}

#[test]
#[ignore = "takes minutes"]
fn level_interrupts_continue_in_a_new_vm_long() {
    std::thread::scope(|s| {
        for setup in ENDLESS {
            s.spawn(move || move_endless_interrupts(setup, 10_000));
        }
    });
}

/// Without the correction, the input would wait forever, so the restore fails.
#[test]
fn an_unreported_eoi_must_be_corrected_before_a_restore() {
    let mut guest = EndlessVm::new(ENDLESS[0]);
    let mut state = 1;
    let mut pauses = 0;
    let mut saved = loop {
        // On the hosts where this was measured, it takes some hundred.
        pauses += 1;
        assert!(pauses < 100_000, "KVM reported every EOI");
        guest.wait_for_interrupts();
        guest.spin(random(&mut state));
        let saved = guest.pause();
        if saved.accepted > 0 {
            break saved;
        }
        guest.resume();
    };
    saved.ioapic.pins[usize::from(PIN)].remote_irr = true;
    let wrong = guest.moved(&saved).err();
    assert_eq!(wrong, Some(IoapicStateError::NoInterrupt(PIN.into())));
    saved.ioapic.pins[usize::from(PIN)].remote_irr = false;
    let mut right = guest.moved(&saved).unwrap();
    right.wait_for_interrupts();
    right.end();
    // The old VM can still continue.
    guest.resume();
    guest.wait_for_interrupts();
    guest.end();
}

/// An input that is active for too long gets no interrupt for a while. If the VM is stopped
/// at that time, the end of the wait must not change anything.
fn stop_during_delays(count: u32) {
    /// Interrupts after which there is a delay.
    const LIMIT: u32 = 10_000;
    /// Longer than the delay.
    const LONG: Duration = Duration::from_millis(30);
    let mut guest = EndlessVm::new(ENDLESS[0]);
    let mut found = 0;
    let start = Instant::now();
    while found < count {
        // On a busy host, the delay is often over before this thread sees it.
        assert!(start.elapsed() < 20 * TIMEOUT, "found {found} delays");
        guest.wait_for_interrupts();
        let begin = Instant::now();
        while !guest.devices.counts()[0].is_multiple_of(LIMIT) && begin.elapsed() < TIMEOUT {
            std::hint::spin_loop();
        }
        // The handler has begun, but its EOI may not have come yet.
        std::thread::sleep(Duration::from_micros(100));
        let before = guest.pause();
        if before.accepted > 0 || before.ioapic.pins[usize::from(PIN)].remote_irr {
            guest.resume();
            continue;
        }
        found += 1;
        std::thread::sleep(LONG);
        let stopped = guest.stopped.as_ref().unwrap();
        let paused = guest.threads.pause(TIMEOUT).unwrap();
        let after = paused.on_each(Vcpu::state).unwrap();
        let after: Vec<_> = after.into_iter().map(Result::unwrap).collect();
        let ioapic = stopped.state(&before.moment, &before.vcpus).unwrap();
        assert_eq!(ioapic, (before.ioapic.clone(), 0));
        assert!(
            after[0].lapic == before.vcpus[0].lapic,
            "the LAPIC has changed"
        );
        // The interrupts go on, in the same VM or in a new one.
        if found.is_multiple_of(2) {
            let new = guest.moved(&before).unwrap();
            std::mem::replace(&mut guest, new).end();
        } else {
            guest.resume();
        }
        guest.wait_for_interrupts();
    }
    guest.end();
}

#[test]
fn a_delayed_interrupt_is_not_sent_while_the_vm_is_stopped() {
    stop_during_delays(20);
}

#[test]
#[ignore = "takes about a minute"]
fn a_delayed_interrupt_is_not_sent_while_the_vm_is_stopped_long() {
    stop_during_delays(100);
}

const MSIX_BAR: u64 = 0xfed4_0000;
const MSIX_BAR_SIZE: u64 = 0x1_0000;
const MSIX_PLACE: MsixPlace = MsixPlace {
    bar: 0,
    table: 0x8000,
    pending_bits: 0x4000,
};

/// A device with MSI-X whose BAR is always at the same place. The test does what the
/// guest would do in the configuration space.
struct MsixDevice {
    space: Mutex<ConfigSpace>,
    msix: Msix,
}

impl MsixDevice {
    /// Enables MSI-X. All vectors are still masked.
    fn new(vm: &Vm, vectors: u16) -> Arc<Self> {
        let mut space = ConfigSpace::new(&Identity::default());
        let (kind, size) = (BarKind::Memory32, MSIX_BAR_SIZE);
        space.add_bar(MSIX_PLACE.bar, Bar { kind, size });
        let msix = Msix::new(vm.interrupts(), &mut space, vectors, MSIX_PLACE);
        let space = Mutex::new(space);
        let device = Arc::new(Self { space, msix });
        device.msix.set_bus_master(true);
        device.mask_function(false);
        device
    }

    fn mask_function(&self, masked: bool) {
        // The upper byte of Message Control, with the enable bit.
        let value = [0x80 | u8::from(masked) << 6];
        assert_eq!(self.space.lock().unwrap().write(0x43, &value), None);
        self.msix.config_written(&self.space, 0x43, value.len());
    }

    fn set_entry(&self, vector: u64, address: u64, data: u32) {
        let write = |offset, value: u32| {
            let offset = 0x8000 + vector * 16 + offset;
            assert!(self.msix.write(0, offset, &value.to_le_bytes()));
        };
        write(12, 1);
        write(0, address as u32);
        write(4, (address >> 32) as u32);
        write(8, data);
        write(12, 0);
    }
}

impl Device for MsixDevice {
    fn read(&self, offset: u64, data: &mut [u8]) -> Option<ConfigChange> {
        self.msix.read(0, offset, data);
        None
    }
    fn write(&self, offset: u64, data: &[u8]) -> Option<ConfigChange> {
        self.msix.write(0, offset, data);
        None
    }
}

// Moves vector 0 of the device all the time, as Linux does: mask, message, unmask. After
// n changes it goes to the vector 0x40 + n % 100 of the vCPU n % 4. The numbers of
// changes that have begun and ended are at 0x2004 and 0x2008.
machine_code!(
    move_msix,
    ".code16",
    "mov esi, 0xfed48000",
    "xor ebx, ebx",
    "2: mov dword ptr fs:[esi + 12], 1",
    "inc dword ptr [0x2004]",
    "inc ebx",
    "cmp ebx, 100",
    "jb 3f",
    "xor ebx, ebx",
    "3: mov eax, ebx",
    "and eax, 3",
    "shl eax, 12",
    "or eax, 0xfee00000",
    "mov fs:[esi], eax",
    "lea eax, [ebx + 0x40]",
    "mov fs:[esi + 8], eax",
    "mov dword ptr fs:[esi + 12], 0",
    "inc dword ptr [0x2008]",
    "jmp 2b",
);

/// Another thread requests interrupts while the guest changes their destination, and
/// while the function mask and the bus master bit change.
#[test]
fn msix_changes_lose_and_repeat_nothing_and_leave_no_old_destination() {
    const REQUESTS: u32 = 20_000;
    const CHANGES: u32 = 50_000;
    const TOGGLES: u32 = 20_000;
    let vm = &vm_with(SMP_VCPUS);
    let device = &MsixDevice::new(vm, 4);
    let (sender, reports) = mpsc::channel();
    let on_interrupt = move |vector, vcpu| {
        let _ = sender.send((vector, vcpu));
    };
    let read = |address| {
        let mut data = [0; 4];
        vm.read_ram(address, &mut data).unwrap();
        u32::from_le_bytes(data)
    };
    // The guest can change the number between the reads of its bytes.
    let number = |address| {
        let mut last = read(address);
        loop {
            let new = read(address);
            if new == last {
                return new;
            }
            last = new;
        }
    };
    let (begun, ended) = (|| number(COUNTER + 4), || number(COUNTER + 8));
    let extra = Some(Arc::clone(device));
    run_smp_with(vm, false, extra, move_msix(), on_interrupt, move || {
        wait_until("the guest sets a destination", || ended() > 0);
        let toggles = &AtomicU32::new(0);
        let finished = &std::sync::atomic::AtomicBool::new(false);
        let mut requests = 0;
        let mut vcpus = [0; SMP_VCPUS as usize];
        let mut vague = 0;
        std::thread::scope(|s| {
            s.spawn(move || {
                while !finished.load(Ordering::SeqCst) {
                    let n = toggles.fetch_add(1, Ordering::SeqCst);
                    if n.is_multiple_of(2) {
                        device.mask_function(true);
                        device.mask_function(false);
                    } else {
                        device.msix.set_bus_master(false);
                        device.msix.set_bus_master(true);
                    }
                    std::thread::yield_now();
                }
            });
            let result = catch_unwind(AssertUnwindSafe(|| {
                while requests < REQUESTS
                    || ended() < CHANGES
                    || toggles.load(Ordering::SeqCst) < TOGGLES
                {
                    let first = ended();
                    assert!(device.msix.request(0));
                    let report = reports.recv_timeout(TIMEOUT);
                    let (vector, vcpu) = report.expect("no interrupt is lost");
                    let last = begun();
                    requests += 1;
                    vcpus[usize::from(vcpu)] += 1;
                    let state = u32::from(vector - VECTOR);
                    assert_eq!(u32::from(vcpu), state % 4, "address and data agree");
                    // The message was valid at some time after the request.
                    let after = (state + 100 - first % 100) % 100;
                    assert!(after <= last - first, "{vector:#x} {first} {last}");
                    vague += u32::from(last - first >= 50);
                }
            }));
            finished.store(true, Ordering::SeqCst);
            if let Err(panic) = result {
                resume_unwind(panic);
            }
        });
        assert!(reports.recv_timeout(WATCH).is_err(), "too many interrupts");
        println!(
            "{requests} requests to {vcpus:?}, {} moves, {} toggles, {vague} vague",
            ended(),
            toggles.load(Ordering::SeqCst)
        );
        assert!(vcpus.iter().all(|&count| count > 100), "{vcpus:?}");
        assert!(vague < requests / 10, "{vague}");
    });
}

/// KVM would accept some of these messages.
#[test]
fn invalid_msix_messages_do_no_harm() {
    const NMI_AND_INIT: u32 = 4;
    /// The valid vector with the lowest priority.
    const LAST: u8 = 0x10;
    let vm = &vm_with(SMP_VCPUS);
    let device = MsixDevice::new(vm, 4);
    let (sender, reports) = mpsc::channel();
    let on_interrupt = move |vector, vcpu| {
        let _ = sender.send((vector, vcpu));
    };
    run_smp(vm, false, on_interrupt, move || {
        let send = |address, data| {
            device.set_entry(3, address, data);
            assert!(device.msix.request(3));
        };
        let all_work = || {
            for vcpu in 0..SMP_VCPUS as u8 {
                send(0xfee0_0000 | u64::from(vcpu) << 12, 0x77);
                assert_eq!(reports.recv_timeout(TIMEOUT), Ok((0x77, vcpu)));
            }
        };
        all_work();
        assert_eq!(device.msix.lost_messages(), 0);
        let vector = u32::from(VECTOR);
        for (address, data) in [
            // Not the address of a message.
            (0, vector),
            (0x2000, vector),
            (0xfed0_0000, vector),
            (0xfef0_0000, vector),
            (0x1_fee0_0000, vector),
            (0xfee0_0000_fee0_0000, vector),
            // All vCPUs, if KVM received it.
            (0xffff_ff00_feef_f000, vector),
            (u64::MAX, u32::MAX),
            // Not a vector for devices.
            (0xfee0_0000, 0),
            (0xfee0_0000, 15),
            // Not a delivery mode that exists here.
            (0xfee0_0000, 0x200 | vector),
            (0xfee0_0000, 0x300 | vector),
            (0xfee0_0000, 0x600 | vector),
            (0xfee0_0000, 0x700 | vector),
            // Level-triggered.
            (0xfee0_0000, 0x8000 | vector),
            (0xfee0_0000, 0xc000 | vector),
            // Not a vCPU. In x2APIC mode 0xff does not mean all of them.
            (0xfeec_8000, vector),
            (0xfeef_f000, vector),
        ] {
            let before = device.msix.lost_messages();
            send(address, data);
            let lost = device.msix.lost_messages() - before;
            assert_eq!(lost, 1, "{address:#x} {data:#x}");
            let report = reports.recv_timeout(Duration::from_millis(10));
            assert!(report.is_err(), "{address:#x} {data:#x}: {report:?}");
        }
        all_work();

        let mut state = 1;
        for _ in 0..50_000 {
            let r = random(&mut state);
            let data = random(&mut state) as u32;
            // Real interrupts would end or disturb this guest. One vector is needed below.
            if data >> 8 & 0b110 != NMI_AND_INIT && data as u8 != LAST {
                let address = 0xfee0_0000 | r & 0xf_ffff;
                send(if r >> 32 & 7 == 0 { r } else { address }, data);
            }
        }
        // Wait for what is still on its way. A vCPU takes this vector after all others.
        for vcpu in 0..SMP_VCPUS as u8 {
            send(0xfee0_0000 | u64::from(vcpu) << 12, LAST.into());
        }
        let mut left = SMP_VCPUS;
        while left > 0 {
            let (vector, _) = reports.recv_timeout(TIMEOUT).unwrap();
            left -= u32::from(vector == LAST);
        }
        all_work();
    });
}

/// How long the device is locked while the guest removes the function mask and all
/// vectors are pending (D-32). It only runs if `TIVISOR_MEASURE` is set.
#[test]
#[ignore = "only measures"]
fn time_to_send_all_vectors() {
    if !measure::wanted() {
        return;
    }
    const VCPUS: u32 = 64;
    const ROUNDS: usize = 1000;
    const VECTORS: u16 = tivisor::msix::MAX_VECTORS;
    let vm = &vm_with(VCPUS);
    let device = MsixDevice::new(vm, VECTORS);
    // xAPIC mode, because there a message can go to all vCPUs.
    run_smp(
        vm,
        true,
        |_, _| {},
        move || {
            for (what, address) in [("one vCPU", 0xfee0_1000), ("all vCPUs", 0xfeef_f000)] {
                for vector in 0..VECTORS {
                    device.set_entry(vector.into(), address, 0x20 + u32::from(vector));
                }
                let mut times: Vec<_> = (0..ROUNDS)
                    .map(|_| {
                        device.mask_function(true);
                        for vector in 0..VECTORS {
                            assert!(device.msix.request(vector));
                        }
                        let start = Instant::now();
                        device.mask_function(false);
                        start.elapsed()
                    })
                    .collect();
                times.sort();
                let [median, p99] = [50, 99].map(|percent| times[ROUNDS * percent / 100]);
                let max = times[ROUNDS - 1];
                println!(
                    "{VECTORS} vectors to {what} of {VCPUS}: {median:?}, 99% {p99:?}, max {max:?}"
                );
            }
            assert_eq!(device.msix.lost_messages(), 0);
        },
    );
}
