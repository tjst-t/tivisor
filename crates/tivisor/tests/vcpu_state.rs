//! Moves the state of vCPUs to new VMs on the real KVM (S-L1, S-L2).
//!
//! These tests fail, rather than being skipped, when `/dev/kvm` is unavailable. The host
//! CPU must have AVX.

use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, LazyLock, Mutex, mpsc};
use std::time::{Duration, Instant};

use kvm_bindings::{
    KVM_MP_STATE_HALTED, KVM_MP_STATE_INIT_RECEIVED, KVM_MP_STATE_RUNNABLE,
    KVM_MP_STATE_SIPI_RECEIVED, KVM_MP_STATE_UNINITIALIZED, KVM_SREGS2_FLAGS_PDPTRS_VALID,
    KVM_X86_SHADOW_INT_MOV_SS,
};
use tivisor::address_map::{AddressMap, Region, RegionKind};
use tivisor::bus::{Bus, ConfigChange, DeviceBus};
use tivisor::clock::ClockState;
use tivisor::control::{Control, ControlHandle};
use tivisor::host::Host;
use tivisor::range_map::AddressRange;
use tivisor::stop::StopHandle;
use tivisor::topology::Topology;
use tivisor::vcpu::{AbnormalExit, ExitReason, Registers, Stop, Vcpu};
use tivisor::vcpu_state::{
    LapicState, Msr, NewVcpus, RestoreError, RestoredVcpus, StateError, TimerMode, VcpuState,
};
use tivisor::vcpu_threads::VcpuThreads;
use tivisor::vm::{Vm, VmBuilder};

#[macro_use]
mod common;
#[path = "common/clocks.rs"]
mod clocks;
use clocks::read_clocks;

const TIMEOUT: Duration = Duration::from_secs(60);

const RAM_SIZE: u64 = 0x1_0000;
const CODE: u64 = 0x1000;
/// Where the guests leave their results.
const DATA: u64 = 0x2000;
const HANDLER: u64 = 0x3000;
/// The real-mode segment of a range without RAM.
const MMIO_SEGMENT: u16 = 0xd000;
/// A write to this port asks for a stop.
const STOP_PORT: u16 = 0xf0;
/// A write to this port ends the run.
const END_PORT: u16 = 0xf4;

/// Defines a function that returns 16-bit guest code.
macro_rules! guest_code {
    ($name:ident, $($line:literal),+ $(,)?) => {
        machine_code!($name, ".code16", $($line),+);
    };
}

fn vm(vcpus: u32) -> Vm {
    let host = Host::open().expect("these tests need a host that passes `tivisor check`");
    let ram = Region {
        range: AddressRange::new(0, RAM_SIZE).unwrap(),
        kind: RegionKind::Ram,
    };
    let map = AddressMap::new([ram]).unwrap();
    VmBuilder::new(&host, &map, Topology::one_package(vcpus))
        .unwrap()
        .build()
}

/// Puts the vCPU into real mode at `CODE`, with DS=0 and ES=`MMIO_SEGMENT`.
fn start(vm: &Vm, vcpu: &mut Vcpu, code: &[u8], change: impl FnOnce(&mut Registers)) {
    vm.write_ram(CODE, code).unwrap();
    let mut r = vcpu.registers().unwrap();
    r.special.cs.selector = 0;
    r.special.cs.base = 0;
    r.special.es.selector = MMIO_SEGMENT;
    r.special.es.base = u64::from(MMIO_SEGMENT) << 4;
    r.general.rip = CODE;
    r.general.rflags = 2;
    r.general.rsp = 0x8000;
    change(&mut r);
    vcpu.set_registers(&r).unwrap();
}

/// Handles the two ports. Other reads return 0.
struct Ports(Option<StopHandle>);

impl Bus for Ports {
    fn port_read(&self, _: u16, data: &mut [u8]) -> Option<ConfigChange> {
        data.fill(0);
        None
    }
    fn port_write(&self, port: u16, _: &[u8]) -> Option<ConfigChange> {
        if port == STOP_PORT {
            self.stop();
        }
        // Without a control thread, any request ends the run.
        (port == END_PORT).then_some(ConfigChange::Reset)
    }
    fn mmio_read(&self, _: u64, data: &mut [u8]) -> Option<ConfigChange> {
        data.fill(0);
        self.stop();
        None
    }
    fn mmio_write(&self, _: u64, _: &[u8]) -> Option<ConfigChange> {
        None
    }
}

impl Ports {
    fn stop(&self) {
        self.0.iter().for_each(StopHandle::request);
    }
}

fn no_control() -> ControlHandle {
    Control::new(DeviceBus::new(AddressMap::new([]).unwrap()).1).0
}

/// Runs until the guest asks for a stop, with a write to `STOP_PORT` or by using MMIO.
fn run_to_stop(vcpu: &mut Vcpu) {
    let stop = vcpu.stop_handle();
    let result = run(vcpu, &Ports(Some(stop.clone())));
    assert_eq!(result.unwrap_or_else(|e| panic!("{e}")), Stop::Requested);
    stop.withdraw();
}

fn run_to_end(vcpu: &mut Vcpu) {
    let result = run(vcpu, &Ports(None));
    assert_eq!(result.unwrap_or_else(|e| panic!("{e}")), Stop::Terminated);
}

/// Fails if the guest does not end the run. A wrong state can lead it anywhere.
fn run(vcpu: &mut Vcpu, ports: &Ports) -> Result<Stop, Box<AbnormalExit>> {
    let stop = vcpu.stop_handle();
    let (sender, ended) = mpsc::channel::<()>();
    std::thread::scope(|s| {
        let watch = s.spawn(move || {
            let late = ended.recv_timeout(TIMEOUT) == Err(RecvTimeoutError::Timeout);
            if late {
                stop.request();
            }
            late
        });
        let result = vcpu.run(ports, &no_control());
        drop(sender);
        assert!(!watch.join().unwrap(), "the guest does not end the run");
        result
    })
}

fn copy_ram(from: &Vm, to: &Vm) {
    let mut ram = vec![0; RAM_SIZE as usize];
    from.read_ram(0, &mut ram).unwrap();
    to.write_ram(0, &ram).unwrap();
}

/// Creates a VM with the RAM of `old` and with these vCPUs. Their states must read the
/// same again.
fn restore(old: &Vm, states: &[VcpuState]) -> (Vm, Vec<Vcpu>) {
    let vm = vm(states.len() as u32);
    let mut ram = vec![0; RAM_SIZE as usize];
    old.read_ram(0, &mut ram).unwrap();
    vm.write_ram(0, &ram).unwrap();
    let new = vm.create_vcpus_to_restore().unwrap();
    let vcpus = finish(new, states.to_vec()).unwrap().vcpus;
    // The RAM of the guest is not part of the states, so they must not change it.
    let mut now = vec![0; RAM_SIZE as usize];
    vm.read_ram(0, &mut now).unwrap();
    let changed = now.iter().zip(&ram).position(|(now, old)| now != old);
    assert_eq!(changed, None, "address of the first byte that has changed");
    for (vcpu, state) in vcpus.iter().zip(states) {
        let mut state = state.clone();
        state.discarded_smi = false;
        state.discarded_shadow = false;
        assert_same(&vcpu.state().unwrap(), &state);
    }
    (vm, vcpus)
}

fn finish(new: NewVcpus, states: Vec<VcpuState>) -> Result<RestoredVcpus, RestoreError> {
    static HOST_KHZ: LazyLock<u32> = LazyLock::new(|| vm(1).tsc_frequency().unwrap().host_khz());
    // The clocks of a VM that has not run. `clock.rs` tests the others.
    let clocks = ClockState {
        kvmclock: 0,
        tsc: vec![0; states.len()],
        tsc_khz: *HOST_KHZ,
        host_khz: *HOST_KHZ,
        tsc_was_scaled: false,
        tsc_offsets: Vec::new(),
        pm_timer: 0,
        real_time: 0,
        stopped: 0,
        was_common: true,
        error: 0,
    };
    let prepared = new.prepare(states)?;
    let timed = prepared.set_clocks(&clocks, Duration::ZERO);
    timed.unwrap().finish()
}

/// Compares item by item, because the XSAVE data makes the whole state hard to read.
fn assert_same(new: &VcpuState, old: &VcpuState) {
    assert_eq!(new.id, old.id);
    assert_eq!(new.mp_state, old.mp_state);
    assert_eq!(new.general, old.general);
    assert_eq!(new.special, old.special);
    let differs = new.xsave.iter().zip(&old.xsave).position(|(n, o)| n != o);
    assert_eq!(differs, None, "offset of the first different XSAVE byte");
    assert_eq!(new.xcr0, old.xcr0);
    assert_eq!(new.debug, old.debug);
    assert_eq!(new.lapic, old.lapic);
    assert_eq!(new.msrs, old.msrs);
    assert_eq!(new.tsc_deadline, old.tsc_deadline);
    assert_eq!(new.events, old.events);
    assert_eq!(new, old, "an item is missing above");
}

/// Runs `code` on the only vCPU until it stops. Returns its state too.
fn stopped(code: &[u8], handler: Option<(u8, &[u8])>) -> (Vm, VcpuState) {
    let vm = vm(1);
    if let Some((vector, code)) = handler {
        vm.write_ram(HANDLER, code).unwrap();
        vm.write_ram(u64::from(vector) * 4, &(HANDLER as u32).to_le_bytes())
            .unwrap();
    }
    let mut vcpu = vm.create_vcpus().unwrap().remove(0);
    start(&vm, &mut vcpu, code, |_| {});
    run_to_stop(&mut vcpu);
    let state = vcpu.state().unwrap();
    (vm, state)
}

fn read_u32(vm: &Vm, address: u64) -> u32 {
    let mut data = [0; 4];
    vm.read_ram(address, &mut data).unwrap();
    u32::from_le_bytes(data)
}

fn read_u64(vm: &Vm, address: u64) -> u64 {
    let mut data = [0; 8];
    vm.read_ram(address, &mut data).unwrap();
    u64::from_le_bytes(data)
}

// Counts in RBX and in all four parts of YMM0 until the first byte at `DATA` is set. Then
// it stores everything that it has set up.
machine_code!(
    compute,
    "xor ecx, ecx",
    "xor edx, edx",
    "mov eax, 7", // x87, SSE and AVX
    "xsetbv",
    "mov eax, 0x11111000",
    "mov dr0, rax",
    "mov eax, 0x44444000",
    "mov dr1, rax",
    "mov eax, 0x55555000",
    "mov dr2, rax",
    "mov eax, 0x22222000",
    "mov dr3, rax",
    "mov eax, 0x401", // the breakpoint at DR0 is on
    "mov dr7, rax",
    "mov eax, 0x33333000",
    "mov cr2, rax",
    "mov eax, 5",
    "mov cr8, rax",
    "fldpi",
    "mov eax, 0x3ff00000", // the upper half of 1.0
    "shl rax, 32",
    "vmovq xmm1, rax",
    "vmovddup xmm1, xmm1",
    "vinsertf128 ymm1, ymm1, xmm1, 1",
    "vxorpd ymm0, ymm0, ymm0",
    "xor ebx, ebx",
    "mov r12, 1",
    "2: imul r12, r12, 0x5851f42d",
    "add r12, 0x3039",
    "vaddpd ymm0, ymm0, ymm1",
    "inc rbx",
    "cmp rbx, 1000",
    "jne 3f",
    "out 0xf0, al", // tells the test that everything is in use
    "3: cmp byte ptr [0x2000], 0",
    "je 2b",
    "mov [0x2008], rbx",
    "mov [0x2010], r12",
    "vmovupd [0x2020], ymm0",
    "fstp qword ptr [0x2040]",
    "mov rax, dr0",
    "mov [0x2048], rax",
    "mov rax, dr3",
    "mov [0x2050], rax",
    "mov rax, dr7",
    "mov [0x2058], rax",
    "mov rax, cr2",
    "mov [0x2060], rax",
    "mov rax, cr8",
    "mov [0x2068], rax",
    "mov rax, dr1",
    "mov [0x2070], rax",
    "mov rax, dr2",
    "mov [0x2078], rax",
    "out 0xf4, al",
);

/// Maps the first 2 MiB to the same addresses, and allows AVX.
fn enter_long_mode(vm: &Vm, r: &mut Registers) {
    for (table, entry) in [(0x4000, 0x5003u64), (0x5000, 0x6003), (0x6000, 0x83)] {
        vm.write_ram(table, &entry.to_le_bytes()).unwrap();
    }
    r.special.cr3 = 0x4000;
    r.special.cr4 = 1 << 5 | 1 << 9 | 1 << 10 | 1 << 18; // PAE, SSE and XSAVE
    r.special.cr0 = 1 << 31 | 1; // PG, PE
    r.special.efer = 1 << 10 | 1 << 8; // LMA, LME
    r.special.cs.l = 1;
}

/// EFER is compared with CR0, CR4 and the CPUID, which must not refuse what a guest can do.
#[test]
fn every_mode_can_be_restored() {
    const PE: u64 = 1;
    const PG: u64 = 1 << 31;
    const PAE: u64 = 1 << 5;
    const LME: u64 = 1 << 8;
    const LMA: u64 = 1 << 10;
    for (mode, cr0, cr4, efer, l) in [
        ("real mode", 0, 0, 0, 0),
        ("real mode, long mode enabled", 0, 0, LME, 0),
        ("protected mode", PE, 0, 0, 0),
        ("protected mode, long mode enabled", PE, 0, LME, 0),
        ("protected mode, everything but paging", PE, PAE, LME, 0),
        ("32-bit paging", PE | PG, 0, 0, 0),
        ("PAE paging", PE | PG, PAE, 0, 0),
        ("compatibility mode", PE | PG, PAE, LME | LMA, 0),
        ("64-bit mode", PE | PG, PAE, LME | LMA, 1),
    ] {
        // SCE and NXE.
        for features in [0, 1, 1 << 11, 1 << 11 | 1] {
            let vm = vm(1);
            let vcpu = &mut vm.create_vcpus().unwrap()[0];
            let mut r = vcpu.registers().unwrap();
            r.special.cr0 = r.special.cr0 & !(PE | PG) | cr0;
            r.special.cr3 = 0x4000;
            r.special.cr4 = cr4;
            r.special.efer = efer | features;
            r.special.cs.l = l;
            vcpu.set_registers(&r).unwrap();
            // Saving checks the state too.
            let (_, moment) = read_clocks(&vm, || vec![vcpu.clock().unwrap()]);
            let state = vcpu.state_since(&moment).unwrap().into_state();
            assert_eq!(state.special.efer, efer | features, "{mode}");
            assert_eq!(state.special.cr0 & (PE | PG), cr0, "{mode}");
            assert_eq!(state.special.cs.l, l, "{mode}");
            restore(&vm, std::slice::from_ref(&state));
            // Outside of long mode, no segment has 64-bit code. KVM refuses that.
            if efer & LMA == 0 {
                let mut wrong = state;
                wrong.special.cs.l = 1;
                let new = crate::vm(1).create_vcpus_to_restore().unwrap();
                let error = finish(new, vec![wrong]).expect_err(mode).to_string();
                assert!(error.contains("special registers"), "{mode}: {error}");
            }
        }
    }
}

/// Tells the test when the guest writes to `STOP_PORT`, but does not stop it.
struct Notify(Mutex<mpsc::Sender<()>>);

impl Bus for Notify {
    fn port_read(&self, _: u16, _: &mut [u8]) -> Option<ConfigChange> {
        None
    }
    fn port_write(&self, _: u16, _: &[u8]) -> Option<ConfigChange> {
        // The test may have failed already.
        let _ = self.0.lock().unwrap().send(());
        None
    }
    fn mmio_read(&self, _: u64, _: &mut [u8]) -> Option<ConfigChange> {
        None
    }
    fn mmio_write(&self, _: u64, _: &[u8]) -> Option<ConfigChange> {
        None
    }
}

/// Starts the threads, and waits until the guest writes to `STOP_PORT`.
fn start_threads(vcpus: Vec<Vcpu>) -> VcpuThreads {
    let (sender, ready) = mpsc::channel();
    let bus = Arc::new(Notify(Mutex::new(sender)));
    let mut threads = VcpuThreads::new(vcpus, bus, no_control()).unwrap();
    threads.resume(TIMEOUT).unwrap();
    ready.recv_timeout(TIMEOUT).expect("the guest started");
    threads
}

fn states(threads: &mut VcpuThreads) -> Vec<VcpuState> {
    let paused = threads.pause(TIMEOUT).unwrap();
    let states = paused.on_each(|vcpu| vcpu.state()).unwrap();
    states.into_iter().map(Result::unwrap).collect()
}

#[test]
fn a_computation_with_avx_and_debug_registers_continues() {
    let vm = vm(1);
    let mut vcpus = vm.create_vcpus().unwrap();
    start(&vm, &mut vcpus[0], compute(), |r| enter_long_mode(&vm, r));
    let mut threads = start_threads(vcpus);
    let states = states(&mut threads);
    assert_eq!(states[0].mp_state, KVM_MP_STATE_RUNNABLE);
    assert_eq!(states[0].xcr0, 7);

    let (vm, mut vcpus) = restore(&vm, &states);
    vm.write_ram(DATA, &[1]).unwrap();
    run_to_end(&mut vcpus[0]);
    let count = read_u64(&vm, DATA + 8);
    assert!(count >= 1000);
    let product = (0..count).fold(1u64, |x, _| {
        x.wrapping_mul(0x5851_f42d).wrapping_add(0x3039)
    });
    assert_eq!(read_u64(&vm, DATA + 0x10), product);
    for part in 0..4 {
        let value = f64::from_bits(read_u64(&vm, DATA + 0x20 + part * 8));
        assert_eq!(value, count as f64, "part {part} of YMM0");
    }
    let pi = f64::from_bits(read_u64(&vm, DATA + 0x40));
    assert_eq!(pi, std::f64::consts::PI);
    let others = [0x48, 0x70, 0x78, 0x50, 0x58, 0x60, 0x68];
    assert_eq!(
        others.map(|offset| read_u64(&vm, DATA + offset)),
        [
            0x1111_1000,
            0x4444_4000,
            0x5555_5000,
            0x2222_2000,
            0x401,
            0x3333_3000,
            5
        ]
    );
}

guest_code!(halt, "out 0xf0, al", "hlt", "out 0xf0, al");

#[test]
fn a_halted_vcpu_stays_halted() {
    let vm = vm(1);
    let mut vcpus = vm.create_vcpus().unwrap();
    start(&vm, &mut vcpus[0], halt(), |_| {});
    let mut threads = start_threads(vcpus);
    // The first pause can come before the HLT.
    let begin = Instant::now();
    let states = loop {
        let states = states(&mut threads);
        if states[0].mp_state == KVM_MP_STATE_HALTED {
            break states;
        }
        assert!(begin.elapsed() < TIMEOUT, "{:?}", states[0].general);
        threads.resume(TIMEOUT).unwrap();
        std::thread::sleep(Duration::from_millis(1));
    };

    let (_vm, vcpus) = restore(&vm, &states);
    let (sender, writes) = mpsc::channel();
    let bus = Arc::new(Notify(Mutex::new(sender)));
    let mut threads = VcpuThreads::new(vcpus, bus, no_control()).unwrap();
    threads.resume(TIMEOUT).unwrap();
    let paused = threads.pause(TIMEOUT).unwrap();
    let state = paused.on_each(|vcpu| vcpu.state()).unwrap().remove(0);
    assert_same(&state.unwrap(), &states[0]);
    assert!(writes.try_recv().is_err());
}

#[test]
fn a_vcpu_that_halted_at_the_reset_vector_stays_halted() {
    let vm = vm(1);
    let mut state = vm.create_vcpus().unwrap()[0].state().unwrap();
    assert_eq!(state.general.rip, 0xfff0);
    state.mp_state = KVM_MP_STATE_HALTED;
    restore(&vm, &[state]);
}

// The LAPIC of the first vCPU gets into x2APIC mode. vCPU 1 gets nothing, vCPU 2 an INIT
// and vCPU 3 an INIT and a SIPI. After the stop, vCPU 1 and 2 get what is missing.
guest_code!(
    start_others,
    "mov ecx, 0x1b",
    "rdmsr",
    "or eax, 0x400",
    "wrmsr",
    "mov ecx, 0x830",  // interrupt command register
    "mov eax, 0x4500", // INIT
    "mov edx, 2",
    "wrmsr",
    "mov edx, 3",
    "wrmsr",
    "mov eax, 0x4603", // SIPI with vector 3
    "wrmsr",
    "out 0xf0, al",
    "mov edx, 2",
    "wrmsr",
    "mov eax, 0x4500",
    "mov edx, 1",
    "wrmsr",
    "mov eax, 0x4603",
    "wrmsr",
    "out 0xf4, al",
);

// Counts how many vCPUs got here.
guest_code!(other, "inc dword ptr [0x2000]", "out 0xf4, al");

#[test]
fn vcpus_that_wait_for_init_or_sipi_can_be_started() {
    const SIPI_VECTOR: u16 = (HANDLER >> 12) as u16;
    let vm = vm(4);
    vm.write_ram(HANDLER, other()).unwrap();
    let mut vcpus = vm.create_vcpus().unwrap();
    start(&vm, &mut vcpus[0], start_others(), |_| {});
    run_to_stop(&mut vcpus[0]);
    // The others have not run, so what they got is still waiting for them.
    let states: Vec<_> = vcpus.iter().map(|v| v.state().unwrap()).collect();
    let mp_states: Vec<_> = states.iter().map(|s| s.mp_state).collect();
    assert_eq!(
        mp_states,
        [
            KVM_MP_STATE_RUNNABLE,
            KVM_MP_STATE_UNINITIALIZED,
            KVM_MP_STATE_INIT_RECEIVED,
            KVM_MP_STATE_RUNNABLE,
        ]
    );
    // The registers belong to the same moment as the MP state.
    assert_eq!(states[3].special.cs.selector, SIPI_VECTOR << 8);
    assert_eq!(states[3].general.rip, 0);

    let (vm, mut vcpus) = restore(&vm, &states);
    for (vcpu, count) in vcpus.iter_mut().zip(0..) {
        run_to_end(vcpu);
        assert_eq!(read_u32(&vm, DATA), count);
    }
}

// Sends vCPU 1 an INIT, an SMI and a SIPI.
guest_code!(
    send_smi_between,
    "mov ecx, 0x1b",
    "rdmsr",
    "or eax, 0x400",
    "wrmsr",
    "mov ecx, 0x830",
    "mov edx, 1",
    "mov eax, 0x4500", // INIT
    "wrmsr",
    "out 0xf0, al",
    "mov eax, 0x4200", // SMI
    "wrmsr",
    "out 0xf0, al",
    "mov eax, 0x4603", // SIPI with vector 3
    "wrmsr",
    "out 0xf4, al",
);

#[test]
fn an_smi_before_the_sipi_does_not_prevent_the_restore() {
    let vm = vm(2);
    vm.write_ram(HANDLER, other()).unwrap();
    let mut vcpus = vm.create_vcpus().unwrap();
    start(&vm, &mut vcpus[0], send_smi_between(), |_| {});
    run_to_stop(&mut vcpus[0]);
    // KVM handles the INIT here. It would remove the SMI.
    assert_eq!(
        vcpus[1].state().unwrap().mp_state,
        KVM_MP_STATE_INIT_RECEIVED
    );
    run_to_stop(&mut vcpus[0]);
    let states: Vec<_> = vcpus.iter().map(|v| v.state().unwrap()).collect();
    assert_eq!(states[1].mp_state, KVM_MP_STATE_INIT_RECEIVED);
    // Linux 6.12 refuses the combination.
    assert_eq!(states[1].events.smi.pending, 0);
    assert!(states[1].discarded_smi && !states[0].discarded_smi);

    let (vm, mut vcpus) = restore(&vm, &states);
    for vcpu in &mut vcpus {
        run_to_end(vcpu);
    }
    assert_eq!(read_u32(&vm, DATA), 1);
}

// Starts vCPU 1 and sends it an SMI.
guest_code!(
    send_smi_after,
    "mov ecx, 0x1b",
    "rdmsr",
    "or eax, 0x400",
    "wrmsr",
    "mov ecx, 0x830",
    "mov edx, 1",
    "mov eax, 0x4500", // INIT
    "wrmsr",
    "mov eax, 0x4603", // SIPI with vector 3
    "wrmsr",
    "out 0xf0, al",
    "mov eax, 0x4200", // SMI
    "wrmsr",
    "out 0xf0, al",
);

#[test]
fn an_smi_and_its_handling_are_kept() {
    let vm = vm(2);
    let mut vcpus = vm.create_vcpus().unwrap();
    start(&vm, &mut vcpus[0], send_smi_after(), |_| {});
    run_to_stop(&mut vcpus[0]);
    // KVM handles the INIT here. It would remove the SMI.
    assert_eq!(vcpus[1].state().unwrap().mp_state, KVM_MP_STATE_RUNNABLE);
    run_to_stop(&mut vcpus[0]);
    let mut states: Vec<_> = vcpus.iter().map(|v| v.state().unwrap()).collect();
    let smi = &mut states[1].events.smi;
    assert_eq!((smi.pending, smi.smm), (1, 0), "{smi:?}");
    assert!(!states[1].discarded_smi);
    restore(&vm, &states);

    // The VM has no memory for SMM, so no guest gets this far.
    let smi = &mut states[1].events.smi;
    (smi.smm, smi.smm_inside_nmi, smi.latched_init) = (1, 1, 1);
    restore(&vm, &states);
}

// The exception for the single step comes after the OUT.
guest_code!(
    single_step,
    "pushf",
    "or word ptr [0x7ffe], 0x100",
    "popf",
    "out 0xf0, al",
    "2: jmp 2b",
);

// Stores DR6 and the address to return to.
guest_code!(
    debug_handler,
    "mov eax, dr6",
    "mov [0x2000], eax",
    "pop word ptr [0x2004]",
    "out 0xf4, al",
);

/// KVM can describe an exception that waits in two ways: its details are in the events, or
/// already in the register where the guest finds them. Returns the state as KVM has described it,
/// and in both ways. A restore expects that KVM then keeps the one that it was given.
fn descriptions(
    state: VcpuState,
    details: u64,
    set_register: impl Fn(&mut VcpuState, bool),
) -> [VcpuState; 3] {
    let describe = |in_events: bool| {
        let mut state = state.clone();
        state.events.exception_has_payload = in_events.into();
        state.events.exception_payload = if in_events { details } else { 0 };
        set_register(&mut state, !in_events);
        state
    };
    let (in_events, in_register) = (describe(true), describe(false));
    [state, in_events, in_register]
}

#[test]
fn a_pending_exception_is_delivered() {
    const SINGLE_STEP: u64 = 1 << 14;
    let (old, state) = stopped(single_step(), Some((1, debug_handler())));
    let exception = state.events.exception;
    assert_eq!((exception.pending, exception.nr), (1, 1), "{exception:?}");
    let next = state.general.rip;
    let states = descriptions(state, SINGLE_STEP, |state, is_set| {
        state.debug.dr6 &= !SINGLE_STEP;
        state.debug.dr6 |= if is_set { SINGLE_STEP } else { 0 };
    });
    for (index, state) in states.into_iter().enumerate() {
        let (vm, mut vcpus) = restore(&old, &[state]);
        run_to_end(&mut vcpus[0]);
        // The bits that are always 1, and no other reason.
        assert_eq!(read_u32(&vm, DATA), 0xffff_4ff0, "{index}: DR6");
        assert_eq!(u64::from(read_u32(&vm, DATA + 4)), next, "{index}");
    }
}

// KVM emulates this MOVSD, because it reads MMIO. Only the write then finds that there is no
// page.
machine_code!(
    copy_to_missing_page,
    "mov esi, 0xd0000",
    "mov edi, 0x200010",
    "movsd",
    "2: jmp 2b",
);

// Stores CR2, the error code, and the address to return to.
machine_code!(
    page_fault_handler,
    "mov rax, cr2",
    "mov [0x2000], rax",
    "pop qword ptr [0x2008]",
    "pop qword ptr [0x2010]",
    "out 0xf4, al",
);

#[test]
fn a_pending_page_fault_is_delivered() {
    const PAGE_FAULT: u8 = 14;
    const ADDRESS: u64 = 0x20_0010;
    const OLD_ADDRESS: u64 = 0x7_7000;
    const DESCRIPTORS: u64 = 0x7000;
    const GATES: u64 = 0x7100;
    let old = vm(1);
    old.write_ram(HANDLER, page_fault_handler()).unwrap();
    // The second descriptor is for 64-bit code.
    let code_segment: u64 = 0x00af_9b00_0000_ffff;
    old.write_ram(DESCRIPTORS + 8, &code_segment.to_le_bytes())
        .unwrap();
    let gate = HANDLER | 8 << 16 | 0x8e00 << 32;
    let place = GATES + u64::from(PAGE_FAULT) * 16;
    old.write_ram(place, &gate.to_le_bytes()).unwrap();
    let mut vcpu = old.create_vcpus().unwrap().remove(0);
    start(&old, &mut vcpu, copy_to_missing_page(), |r| {
        enter_long_mode(&old, r);
        r.special.cr2 = OLD_ADDRESS;
        (r.special.gdt.base, r.special.gdt.limit) = (DESCRIPTORS, 0xf);
        (r.special.idt.base, r.special.idt.limit) = (GATES, 0xff);
    });
    run_to_stop(&mut vcpu);
    let state = vcpu.state().unwrap();
    let exception = state.events.exception;
    let found = (exception.pending, exception.nr);
    assert_eq!(found, (1, PAGE_FAULT), "{exception:?}");
    let instruction = state.general.rip;
    let states = descriptions(state, ADDRESS, |state, is_set| {
        state.special.cr2 = if is_set { ADDRESS } else { OLD_ADDRESS };
    });
    for (index, state) in states.into_iter().enumerate() {
        let (vm, mut vcpus) = restore(&old, &[state]);
        run_to_end(&mut vcpus[0]);
        let found = [0, 8, 16].map(|offset| read_u64(&vm, DATA + offset));
        // The error code of a write without a page.
        assert_eq!(found, [ADDRESS, 2, instruction], "{index}");
    }
}

// Starts vCPU 1, sends it another INIT, and starts it again.
guest_code!(
    start_twice,
    "mov ecx, 0x1b",
    "rdmsr",
    "or eax, 0x400",
    "wrmsr",
    "mov ecx, 0x830",
    "mov edx, 1",
    "mov eax, 0x4500", // INIT
    "wrmsr",
    "mov eax, 0x4603", // SIPI with vector 3
    "wrmsr",
    "out 0xf0, al",
    "mov eax, 0x4500",
    "wrmsr",
    "out 0xf0, al",
    "mov eax, 0x4603",
    "wrmsr",
    "out 0xf4, al",
);

guest_code!(
    single_step_with_stack,
    "mov sp, 0x8000",
    "pushf",
    "or word ptr [0x7ffe], 0x100",
    "popf",
    "out 0xf0, al",
    "2: jmp 2b",
);

#[test]
fn an_init_leaves_nothing_of_an_exception() {
    const DEBUG_HANDLER: u64 = HANDLER + 0x800;
    let vm = vm(2);
    vm.write_ram(HANDLER, single_step_with_stack()).unwrap();
    vm.write_ram(DEBUG_HANDLER, debug_handler()).unwrap();
    vm.write_ram(4, &(DEBUG_HANDLER as u32).to_le_bytes())
        .unwrap();
    let mut vcpus = vm.create_vcpus().unwrap();
    start(&vm, &mut vcpus[0], start_twice(), |_| {});
    run_to_stop(&mut vcpus[0]);
    run_to_stop(&mut vcpus[1]);
    assert_eq!(vcpus[1].state().unwrap().events.exception.pending, 1);
    run_to_stop(&mut vcpus[0]);
    let states: Vec<_> = vcpus.iter().map(|v| v.state().unwrap()).collect();
    assert_eq!(states[1].mp_state, KVM_MP_STATE_INIT_RECEIVED);
    let events = states[1].events;
    assert_eq!(events.exception.pending, 0);
    assert_eq!(
        (events.exception_has_payload, events.exception_payload),
        (0, 0)
    );

    let (vm, mut vcpus) = restore(&vm, &states);
    for vcpu in &mut vcpus {
        run_to_end(vcpu);
    }
    assert_ne!(read_u32(&vm, DATA), 0, "DR6");
}

guest_code!(end, "out 0xf4, al");

#[test]
fn an_injected_interrupt_is_delivered() {
    const VECTOR: u8 = 0x21;
    let (vm, mut state) = stopped(load_ss(), Some((VECTOR, end())));
    // The CPU has accepted the interrupt, but something stopped its delivery.
    state.general.rflags |= 1 << 9;
    state.events.interrupt.shadow = 0;
    state.events.interrupt.injected = 1;
    state.events.interrupt.nr = VECTOR;
    let (_vm, mut vcpus) = restore(&vm, &[state]);
    run_to_end(&mut vcpus[0]);
    let general = vcpus[0].registers().unwrap().general;
    assert_eq!(general.rip & !0xf, HANDLER);
}

guest_code!(
    send_nmi,
    "mov ecx, 0x1b",
    "rdmsr",
    "or eax, 0x400", // x2APIC mode
    "wrmsr",
    "mov ecx, 0x830",
    "mov eax, 0x4400", // NMI
    "xor edx, edx",
    "wrmsr",
    "2: jmp 2b",
);

// The first NMI sends another one, which has to wait for the IRET.
guest_code!(
    nmi_handler,
    "inc dword ptr [0x2000]",
    "cmp dword ptr [0x2000], 2",
    "je 2f",
    "wrmsr",
    "out 0xf0, al",
    "mov dword ptr [0x2004], 1",
    ".byte 0xcf", // iret with 16-bit operands
    "2: out 0xf4, al",
);

#[test]
fn an_nmi_waits_for_the_end_of_the_handler() {
    let (vm, state) = stopped(send_nmi(), Some((2, nmi_handler())));
    let nmi = state.events.nmi;
    assert_eq!((nmi.masked, nmi.pending), (1, 1), "{nmi:?}");

    let (vm, mut vcpus) = restore(&vm, &[state]);
    run_to_end(&mut vcpus[0]);
    assert_eq!(read_u32(&vm, DATA), 2, "number of NMIs");
    assert_eq!(read_u32(&vm, DATA + 4), 1, "the first handler has ended");
}

guest_code!(load_ss, "mov ss, es:[0]", "out 0xf4, al");

#[test]
fn an_interrupt_shadow_is_kept() {
    let (vm, state) = stopped(load_ss(), None);
    let shadow = u32::from(state.events.interrupt.shadow);
    assert_eq!(shadow, KVM_X86_SHADOW_INT_MOV_SS);
    let (_vm, mut vcpus) = restore(&vm, &[state]);
    run_to_end(&mut vcpus[0]);
}

guest_code!(
    load_ss_in_a_single_step,
    "pushf",
    "or word ptr [0x7ffe], 0x100",
    "popf",
    "mov ss, es:[0]",
    "2: jmp 2b",
);

/// KVM executes this MOV SS itself, so it knows the debug exception that belongs to the shadow.
#[test]
fn an_interrupt_shadow_with_its_debug_exception_is_kept() {
    let (vm, state) = stopped(load_ss_in_a_single_step(), Some((1, debug_handler())));
    let (exception, shadow) = (state.events.exception, state.events.interrupt.shadow);
    assert_eq!((exception.pending, exception.nr), (1, 1), "{exception:?}");
    assert_eq!(u32::from(shadow), KVM_X86_SHADOW_INT_MOV_SS);
    assert!(!state.discarded_shadow);

    // No CPU has the exception and the shadow of STI.
    let error = refused(&state, |s| s.events.interrupt.shadow = 2);
    let expected = StateError::Conflict("single step", "interrupt shadow");
    assert_eq!(error, expected);

    let next = state.general.rip;
    let (vm, mut vcpus) = restore(&vm, &[state]);
    run_to_end(&mut vcpus[0]);
    assert_ne!(read_u32(&vm, DATA) & 1 << 14, 0, "DR6");
    assert_eq!(u64::from(read_u32(&vm, DATA + 4)), next);
}

machine_code!(
    in_32_bit_mode,
    ".code32",
    "out 0xf0, al",
    "mov dword ptr [0x2000], 1",
    "out 0xf4, al",
);

#[test]
fn page_directory_pointers_are_not_read_from_ram_again() {
    const DIRECTORY: u64 = 0x5001;
    if !is_intel() {
        println!("skipped: with nested paging, AMD CPUs read the pointers whenever they need them");
        return;
    }
    let vm = vm(1);
    vm.write_ram(0x4000, &DIRECTORY.to_le_bytes()).unwrap();
    // A page of 2 MiB.
    vm.write_ram(0x5000, &0x83u64.to_le_bytes()).unwrap();
    let mut vcpu = vm.create_vcpus().unwrap().remove(0);
    start(&vm, &mut vcpu, in_32_bit_mode(), |r| {
        r.special.cr3 = 0x4000;
        r.special.cr4 = 1 << 5; // PAE
        r.special.cr0 = 1 << 31 | 1; // PG, PE
        r.special.cs.db = 1;
        r.special.cs.limit = u32::MAX;
        r.special.cs.g = 1;
    });
    // The CPU keeps what it loaded together with CR3.
    vm.write_ram(0x4000, &[0; 8]).unwrap();
    run_to_stop(&mut vcpu);
    let state = vcpu.state().unwrap();
    let flags = KVM_SREGS2_FLAGS_PDPTRS_VALID.into();
    assert_eq!(state.special.flags, flags);
    assert_eq!(state.special.pdptrs, [DIRECTORY, 0, 0, 0]);

    let (vm, mut vcpus) = restore(&vm, &[state]);
    run_to_end(&mut vcpus[0]);
    assert_eq!(read_u32(&vm, DATA), 1);
}

fn is_intel() -> bool {
    std::arch::x86_64::__cpuid(0).ebx == u32::from_le_bytes(*b"Genu")
}

guest_code!(stop_and_end, "out 0xf0, al", "out 0xf4, al");

#[test]
fn a_pending_triple_fault_is_kept() {
    let (vm, mut state) = stopped(stop_and_end(), None);
    assert_eq!(state.events.triple_fault.pending, 0);
    state.events.triple_fault.pending = 1;
    let (_vm, mut vcpus) = restore(&vm, &[state]);
    let error = run(&mut vcpus[0], &Ports(None)).unwrap_err();
    assert_eq!(error.reason, ExitReason::TripleFault);
}

#[test]
fn an_incomplete_vcpu_has_no_state() {
    let vm = vm(1);
    let mut vcpu = vm.create_vcpus().unwrap().remove(0);
    assert!(vcpu.state().is_ok());
    start(&vm, &mut vcpu, stop_and_end(), |_| {});
    run_to_stop(&mut vcpu);
    assert!(vcpu.state().is_ok());
    // The OUT that ends the run is not complete.
    run_to_end(&mut vcpu);
    assert_eq!(vcpu.state(), Err(StateError::NotPaused));
}

/// The error for a state that `change` made invalid.
fn refused(state: &VcpuState, change: impl FnOnce(&mut VcpuState)) -> StateError {
    let mut state = state.clone();
    change(&mut state);
    let new = vm(1).create_vcpus_to_restore().unwrap();
    match finish(new, vec![state]).expect_err("the state is invalid") {
        RestoreError::Vcpu { id: 0, error } => error,
        other => panic!("{other}"),
    }
}

#[test]
fn invalid_states_are_refused() {
    let (_, state) = stopped(stop_and_end(), None);
    let expected = state.xsave.len();
    for found in [0, 1, 576, 4095] {
        let error = refused(&state, |s| s.xsave.resize(found, 0));
        assert_eq!(error, StateError::XsaveSize { expected, found });
    }
    let found = expected + 1;
    let error = refused(&state, |s| s.xsave.push(1));
    assert_eq!(error, StateError::XsaveSize { expected, found });
    let error = refused(&state, |s| s.id = 1);
    assert_eq!(error, StateError::WrongVcpu { vcpu: 0, state: 1 });
    // KVM would ignore the parts that are not marked as valid.
    for bit in 0..32 {
        let error = refused(&state, |s| s.events.flags ^= 1 << bit);
        assert_eq!(error, StateError::Unknown("events"), "bit {bit}");
    }

    type Change = fn(&mut VcpuState);
    let refused_by_kvm: [(Change, &str); 5] = [
        // Paging without protected mode.
        (|s| s.special.cr0 = 1 << 31, "write the special registers"),
        // Unknown features in the header.
        (|s| s.xsave[512..520].fill(0xff), "write the XSAVE data"),
        (|s| s.xcr0 = 0, "write XCR0"),
        (|s| s.debug.dr7 = 1 << 32, "write the debug registers"),
        (
            |s| (s.events.exception.pending, s.events.exception.nr) = (1, 40),
            "write the events",
        ),
    ];
    for (change, expected) in refused_by_kvm {
        match refused(&state, change) {
            StateError::Kvm { operation, .. } => assert_eq!(operation, expected),
            other => panic!("{expected}: {other}"),
        }
    }
}

#[test]
fn values_that_kvm_does_not_keep_are_refused() {
    let (_, state) = stopped(stop_and_end(), None);
    type Change = fn(&mut VcpuState);
    let changes: [(Change, &str); 13] = [
        (|s| s.general.rflags = 0, "general registers"),
        (|s| s.special.pdptrs[0] = 0x5001, "special registers"),
        (|s| s.special.cs.padding = 1, "special registers"),
        (|s| s.xsave[464] = 1, "XSAVE data"),
        (|s| s.debug.reserved[0] = 1, "debug registers"),
        (|s| s.events.sipi_vector = 3, "events"),
        (|s| s.events.exception_has_payload = 1, "events"),
        (
            |s| {
                s.events.exception.pending = 1;
                s.events.exception.injected = 1;
                s.events.exception.nr = 13;
            },
            "events",
        ),
        (
            |s| {
                // KVM does not inject the exception of INT3.
                s.events.exception.injected = 1;
                s.events.exception.nr = 3;
            },
            "events",
        ),
        (|s| s.events.interrupt.shadow = 4, "events"),
        (|s| s.events.nmi.pending = 200, "events"),
        (|s| s.events.reserved[0] = 1, "events"),
        // KVM handles this INIT when it is asked for the MP state.
        (|s| s.events.smi.latched_init = 1, "general registers"),
    ];
    for (change, item) in changes {
        assert_eq!(refused(&state, change), StateError::Changed(item));
    }
}

#[test]
fn an_unknown_mp_state_is_refused_at_once() {
    let (_, state) = stopped(stop_and_end(), None);
    let prepare = |change: fn(&mut VcpuState)| {
        let mut state = state.clone();
        change(&mut state);
        let new = vm(1).create_vcpus_to_restore().unwrap();
        match new.prepare(vec![state]).err() {
            Some(RestoreError::Vcpu { id: 0, error }) => Some(error),
            Some(other) => panic!("{other}"),
            None => None,
        }
    };
    assert_eq!(prepare(|_| {}), None);
    let changes: [fn(&mut VcpuState); 3] = [
        |s| s.mp_state = KVM_MP_STATE_SIPI_RECEIVED,
        |s| s.mp_state = 5,
        |s| s.mp_state = u32::MAX,
    ];
    for change in changes {
        assert_eq!(prepare(change), Some(StateError::Unknown("MP state")));
    }
    let conflict = Some(StateError::Conflict("MP state", "SMI"));
    let changes: [fn(&mut VcpuState); 2] = [
        |s| (s.mp_state, s.events.smi.pending) = (KVM_MP_STATE_INIT_RECEIVED, 1),
        |s| (s.mp_state, s.events.smi.smm) = (KVM_MP_STATE_INIT_RECEIVED, 1),
    ];
    for change in changes {
        assert_eq!(prepare(change), conflict);
    }
}

/// KVM accepts these values. They must not harm the VMM.
#[test]
fn a_guest_with_impossible_registers_only_stops() {
    const GENERAL_PROTECTION: u8 = 13;
    let long_mode = {
        let vm = vm(1);
        let mut vcpu = vm.create_vcpus().unwrap().remove(0);
        start(&vm, &mut vcpu, compute(), |r| enter_long_mode(&vm, r));
        run_to_stop(&mut vcpu);
        let state = vcpu.state().unwrap();
        vm.write_ram(DATA, &[1]).unwrap();
        (vm, state)
    };
    let real_mode = stopped(stop_and_end(), Some((GENERAL_PROTECTION, end())));
    type Change = fn(&mut VcpuState);
    let changes: [Change; 5] = [
        |s| s.general.rflags = u64::MAX,
        |s| s.general.rflags |= 1 << 15 | 1 << 63,
        |s| s.general.rflags |= 1 << 17, // virtual-8086 mode
        |s| s.general.rip = 1 << 63,
        |s| s.general.rip = 0x8000_0000_0000,
    ];
    for (index, change) in changes.into_iter().enumerate() {
        for (vm, state) in [&long_mode, &real_mode] {
            let mut state = state.clone();
            change(&mut state);
            let (_vm, mut vcpus) = restore(vm, &[state]);
            match run(&mut vcpus[0], &Ports(None)) {
                Ok(stop) => println!("{index}: {stop:?}"),
                Err(e) => println!("{index}: {e}"),
            }
        }
    }
}

/// Changes a register of the LAPIC.
fn set_lapic(state: &mut VcpuState, register: usize, value: u32) {
    let mut bytes = *state.lapic.as_bytes();
    bytes[register..register + 4].copy_from_slice(&value.to_le_bytes());
    state.lapic = LapicState::from_bytes(bytes);
}

/// As the guest can do it with the MSR for the base address.
fn turn_lapic_off(state: &mut VcpuState) {
    state.special.apic_base &= !(1 << 11 | 1 << 10);
}

fn set_msr(state: &mut VcpuState, index: u32, value: u64) {
    let msr = state.msrs.iter_mut().find(|msr| msr.index == index);
    msr.unwrap().value = value;
}

#[test]
fn a_wrong_msr_is_named() {
    const PAT: u32 = 0x277;
    const MTRR_DEFAULT_TYPE: u32 = 0x2ff;
    let (_, state) = stopped(stop_and_end(), None);
    let new = Msr {
        index: 0x1234,
        value: 0,
    };
    // Memory type 2 does not exist.
    let error = refused(&state, |s| set_msr(s, MTRR_DEFAULT_TYPE, 2));
    assert_eq!(error, StateError::WriteMsr(MTRR_DEFAULT_TYPE));
    let error = refused(&state, |s| set_msr(s, PAT, 2));
    assert_eq!(error, StateError::WriteMsr(PAT));
    let error = refused(&state, |s| s.msrs.insert(3, new));
    assert_eq!(error, StateError::UnknownMsr(new.index));
    let error = refused(&state, |s| s.msrs.push(s.msrs[5]));
    assert_eq!(error, StateError::RepeatedMsr(state.msrs[5].index));
    let error = refused(&state, |s| s.msrs.retain(|m| m.index != MTRR_DEFAULT_TYPE));
    assert_eq!(error, StateError::MissingMsr(MTRR_DEFAULT_TYPE));
    // KVM takes this as a command and keeps no value.
    const ASYNC_PF_ACK: u32 = 0x4b56_4d07;
    let error = refused(&state, |s| set_msr(s, ASYNC_PF_ACK, 1));
    assert_eq!(error, StateError::ChangedMsr(ASYNC_PF_ACK));
    // MCi_CTL2 of the last bank. The CPU of the guest has no interrupts for corrected errors.
    const LAST_BANK_CONTROL: u32 = 0x29f;
    let error = refused(&state, |s| set_msr(s, LAST_BANK_CONTROL, 1));
    assert_eq!(error, StateError::WriteMsr(LAST_BANK_CONTROL));
    // The order in the data does not matter.
    let mut reversed = state.clone();
    reversed.msrs.reverse();
    finish(vm(1).create_vcpus_to_restore().unwrap(), vec![reversed]).unwrap();
}

#[test]
fn a_lapic_that_contradicts_other_items_is_refused() {
    let (_, state) = stopped(stop_and_end(), None);
    for change in [
        (|s| s.special.cr8 = 1) as fn(&mut VcpuState),
        |s| s.special.cr8 = 16,
        |s| set_lapic(s, 0x80, 0x10),
    ] {
        let error = refused(&state, change);
        assert_eq!(error, StateError::Conflict("CR8", "LAPIC"));
    }
    let error = refused(&state, |s| s.tsc_deadline = 1);
    assert_eq!(error, StateError::Conflict("TSC deadline", "LAPIC"));
    // The guest has turned the LAPIC off as a whole.
    let (_, waiting) = with_timer(TSC_DEADLINE_MODE | 0x41);
    let error = refused(&waiting, turn_lapic_off);
    assert_eq!(error, StateError::Conflict("TSC deadline", "LAPIC"));
    for mode in [0, 1 << 17] {
        let error = refused(&state, |s| {
            set_lapic(s, 0x320, mode | 0x41);
            set_lapic(s, 0x380, 1000);
            set_lapic(s, 0x390, 1001);
        });
        let expected = StateError::Conflict("count of the timer", "initial count");
        assert_eq!(error, expected);
    }
    let error = refused(&state, |s| set_lapic(s, 0x30, 0));
    assert_eq!(error, StateError::Changed("LAPIC"));

    // In x2APIC mode, KVM checks the ID.
    let (_, state) = with_timer(0x41);
    match refused(&state, |s| set_lapic(s, 0x20, 1)) {
        StateError::Kvm { operation, .. } => assert_eq!(operation, "write the LAPIC"),
        other => panic!("{other}"),
    }
}

#[test]
fn the_number_of_states_must_be_right() {
    let vm = vm(2);
    let state = vm.create_vcpus().unwrap()[0].state().unwrap();
    let new = crate::vm(2).create_vcpus_to_restore().unwrap();
    let error = finish(new, vec![state.clone()]).unwrap_err();
    assert_eq!(
        error,
        RestoreError::Count {
            vcpus: 2,
            states: 1
        }
    );
    let new = crate::vm(2).create_vcpus_to_restore().unwrap();
    let error = finish(new, vec![state.clone(), state]).unwrap_err();
    let error = match error {
        RestoreError::Vcpu { id: 1, error } => error,
        other => panic!("{other}"),
    };
    assert_eq!(error, StateError::WrongVcpu { vcpu: 1, state: 0 });
}

// Writes the MSRs in the table at 0x4000, stops, and reads them into the same table. Each
// entry has the number and the value. The number 0 ends the table.
guest_code!(
    write_and_read_msrs,
    "mov si, 0x4000",
    "2: mov ecx, [si]",
    "jecxz 3f",
    "mov eax, [si + 4]",
    "mov edx, [si + 8]",
    "wrmsr",
    "add si, 12",
    "jmp 2b",
    "3: out 0xf0, al",
    "mov si, 0x4000",
    "4: mov ecx, [si]",
    "jecxz 5f",
    "rdmsr",
    "mov [si + 4], eax",
    "mov [si + 8], edx",
    "add si, 12",
    "jmp 4b",
    "5: out 0xf4, al",
);

#[test]
fn important_msrs_cannot_be_missing() {
    let (_, state) = stopped(stop_and_end(), None);
    let without = |index: u32| {
        let mut state = state.clone();
        state.msrs.retain(|m| m.index != index);
        finish(vm(1).create_vcpus_to_restore().unwrap(), vec![state])
    };
    let mut important = vec![
        0x174,       // SYSENTER_CS
        0x175,       // SYSENTER_ESP
        0x176,       // SYSENTER_EIP
        0xc000_0081, // STAR
        0xc000_0082, // LSTAR
        0xc000_0083, // CSTAR
        0xc000_0084, // SYSCALL_MASK
        0xc000_0102, // KERNEL_GS_BASE
        0xc000_0103, // TSC_AUX
        0x3b,        // TSC_ADJUST
        0x277,       // PAT
        0x1a0,       // MISC_ENABLE
        0x1d9,       // DEBUGCTL
        0x400,       // machine checks
        0x4b56_4d01, // clock of KVM
        0x4b56_4d03, // steal time
        0x4b56_4d06, // vector for asynchronous page faults
    ];
    // SPEC_CTRL depends on the CPU.
    important.extend(state.msrs.iter().map(|m| m.index).filter(|i| *i == 0x48));
    for index in important {
        let error = RestoreError::Vcpu {
            id: 0,
            error: StateError::MissingMsr(index),
        };
        assert_eq!(without(index).unwrap_err(), error);
    }
    // The number of SMIs.
    assert_eq!(without(0x34).unwrap().missing_msrs, [(0, 0x34)]);
    assert_eq!(without(0).unwrap().missing_msrs, []);
}

/// This is found before the clocks are set, when another host can still take the VM (D-6).
#[test]
fn a_feature_that_the_host_lacks_is_found_early() {
    const FEATURE_CONTROL: u32 = 0x3a;
    if !is_intel() {
        println!("skipped: only CPUs of Intel have this MSR");
        return;
    }
    let (_, mut state) = stopped(stop_and_end(), None);
    set_msr(&mut state, FEATURE_CONTROL, u64::MAX);
    let new = vm(1).create_vcpus_to_restore().unwrap();
    let error = RestoreError::Vcpu {
        id: 0,
        error: StateError::WriteMsr(FEATURE_CONTROL),
    };
    assert_eq!(new.prepare(vec![state]).err(), Some(error));
}

/// KVM does not list the MTRRs, so TiVisor has added them.
#[test]
fn an_msr_that_kvm_does_not_list_is_checked_early() {
    const MTRR_DEFAULT_TYPE: u32 = 0x2ff;
    let (_, mut state) = stopped(stop_and_end(), None);
    set_msr(&mut state, MTRR_DEFAULT_TYPE, 2);
    let new = vm(1).create_vcpus_to_restore().unwrap();
    let error = RestoreError::Vcpu {
        id: 0,
        error: StateError::WriteMsr(MTRR_DEFAULT_TYPE),
    };
    assert_eq!(new.prepare(vec![state]).err(), Some(error));
}

#[test]
fn every_vcpu_is_compared() {
    let vm = vm(3);
    let vcpus = vm.create_vcpus().unwrap();
    let states: Vec<_> = vcpus.iter().map(|v| v.state().unwrap()).collect();
    for id in 0..3 {
        let mut states = states.clone();
        states[id as usize].events.interrupt.shadow = 4;
        let error = RestoreError::Vcpu {
            id,
            error: StateError::Changed("events"),
        };
        let new = crate::vm(3).create_vcpus_to_restore().unwrap();
        assert_eq!(finish(new, states).unwrap_err(), error);
    }
}

#[test]
fn msrs_that_the_guest_wrote_are_kept() {
    const TABLE: u64 = 0x4000;
    // One or more of each kind. All CPUs that TiVisor supports have these.
    let mut msrs = vec![
        (0x174, 0x1234),                      // SYSENTER_CS
        (0x175, 0xffff_8000_1111_2222),       // SYSENTER_ESP
        (0x176, 0xffff_8000_3333_4444),       // SYSENTER_EIP
        (0xc000_0081, 0x23_0010_0000_0000),   // STAR
        (0xc000_0082, 0xffff_8000_5555_6666), // LSTAR
        (0xc000_0083, 0xffff_8000_7777_8888), // CSTAR
        (0xc000_0084, 0x4_7700),              // SYSCALL_MASK
        (0xc000_0102, 0xffff_8000_9999_aaaa), // KERNEL_GS_BASE
        (0xc000_0103, 0x55),                  // TSC_AUX
        (0x3b, 0x1_0000),                     // TSC_ADJUST
        (0x277, 0x0007_0406_0007_0106),       // PAT
        (0x200, 0x8000_0000),                 // the first variable MTRR: address and type
        (0x201, 0xf_8000_0800),               // its size
        (0x20f, 0xf_c000_0800),               // the size of the last one
        (0x250, 0x0606_0606_0606_0606),       // fixed MTRR
        (0x26f, 0x0505_0505_0505_0505),       // the last one
        (0x2ff, 0xc06),                       // MTRR default type
        (0x400, u64::MAX),                    // machine checks: control of the first bank
        (0x47c, u64::MAX),                    // and of the last one
        (0x4b56_4d01, 0x5101),                // clock of KVM
        (0x4b56_4d03, 0x5201),                // steal time
        (0x4b56_4d04, 0x5301),                // PV EOI
        (0x4b56_4d05, 0),                     // polling by the host
        (0x4b56_4d06, 0xf2),                  // vector for asynchronous page faults
        (0x4b56_4d02, 0x5400 | 0b1001),       // asynchronous page faults
    ];
    let vm = vm(1);
    let mut vcpu = vm.create_vcpus().unwrap().remove(0);
    let before = vcpu.state().unwrap().msrs;
    if is_intel() {
        msrs.extend([
            (0x3a, 1),          // FEATURE_CONTROL: locked
            (0xc1, 0x1234),     // performance counter
            (0x186, 0x13_00c0), // its event, which is off
            (
                0x1a0,
                before.iter().find(|m| m.index == 0x1a0).unwrap().value | 1,
            ), // MISC_ENABLE
        ]);
    }
    let has = |index| before.iter().any(|m| m.index == index);
    // The guest can only write the value 0 on hosts without the features that use it.
    println!(
        "XSS: {}, XFD: {}, SPEC_CTRL: {}",
        has(0xda0),
        has(0x1c4),
        has(0x48)
    );
    if has(0x48) {
        msrs.push((0x48, 1)); // SPEC_CTRL: IBRS
    }
    let mut table = Vec::new();
    for &(index, value) in &msrs {
        assert!(has(index), "MSR {index:#x} is not saved");
        table.extend(index.to_le_bytes());
        table.extend(value.to_le_bytes());
    }
    // The guest also asks KVM for the time. This is over when the state is read.
    const WALL_CLOCK: u32 = 0x4b56_4d00;
    assert!(!has(WALL_CLOCK));
    msrs.push((WALL_CLOCK, 0));
    table.extend(WALL_CLOCK.to_le_bytes());
    table.extend(0x5000u64.to_le_bytes());
    vm.write_ram(TABLE, &table).unwrap();
    start(&vm, &mut vcpu, write_and_read_msrs(), |_| {});
    run_to_stop(&mut vcpu);
    let state = vcpu.state().unwrap();
    for &(index, value) in msrs.iter().filter(|(index, _)| *index != WALL_CLOCK) {
        assert!(state.msrs.contains(&Msr { index, value }), "MSR {index:#x}");
    }

    let (vm, mut vcpus) = restore(&vm, &[state]);
    run_to_end(&mut vcpus[0]);
    let mut found = vec![0; table.len()];
    vm.read_ram(TABLE, &mut found).unwrap();
    for ((index, value), entry) in msrs.iter().zip(found.chunks(12)) {
        let found = u64::from_le_bytes(entry[4..].try_into().unwrap());
        assert_eq!(found, *value, "MSR {index:#x}");
    }
}

// Reads the MSR in EDI, writes 0 and 0x1000 to it, and reads it again. Both halves of each value go
// to the RAM together. If a read fails, EAX keeps what it had.
guest_code!(
    access_msr,
    "mov ecx, edi",
    "rdmsr",
    "or eax, edx",
    "mov [0x2004], eax",
    "xor eax, eax",
    "xor edx, edx",
    "wrmsr",
    "mov eax, 0x1000",
    "wrmsr",
    "rdmsr",
    "or eax, edx",
    "mov [0x2008], eax",
    "out 0xf0, al",
);

// Counts the failures, and skips the instruction, which has 2 bytes.
guest_code!(
    skip_msr_access,
    "inc dword ptr [0x2000]",
    "push bp",
    "mov bp, sp",
    "add word ptr [bp + 2], 2",
    "pop bp",
    ".byte 0xcf", // IRET
);

/// A restore leaves these MSRs out if KVM does not list them here. That is right only if the guest
/// sees the same with and without them (S-L2), so this has to succeed on every host.
#[test]
fn msrs_that_a_restore_can_leave_out_are_the_same_on_every_host() {
    const GENERAL_PROTECTION: u64 = 13;
    const NOT_READ: u32 = 0xffff;
    if !is_intel() {
        println!("skipped: on other CPUs, a restore does not leave them out");
        return;
    }
    // Each with the number of accesses that fail, and what the two reads return.
    let ignored = (0, 0, 0);
    let read_only = (2, 0, 0);
    let absent = (4, NOT_READ, 0x1000);
    let mut cases = vec![(0xc001_0117, ignored), (0x3f1, absent), (0x600, absent)];
    cases.extend((0xc001_0000..=0xc001_0007).map(|index| (index, ignored)));
    cases.extend((0x1db..=0x1de).map(|index| (index, read_only)));
    for (index, expected) in cases {
        let vm = vm(1);
        vm.write_ram(HANDLER, skip_msr_access()).unwrap();
        let handler = (HANDLER as u32).to_le_bytes();
        vm.write_ram(GENERAL_PROTECTION * 4, &handler).unwrap();
        let mut vcpu = vm.create_vcpus().unwrap().remove(0);
        start(&vm, &mut vcpu, access_msr(), |r| {
            r.general.rdi = u64::from(index);
            r.general.rax = u64::from(NOT_READ);
            r.general.rdx = 0;
        });
        run_to_stop(&mut vcpu);
        let [failures, before, after] = [0x2000, 0x2004, 0x2008].map(|a| read_u32(&vm, a));
        assert_eq!((failures, before, after), expected, "MSR {index:#x}");
        // Where KVM lists it, the state has the value that a restore can leave out.
        let state = vcpu.state().unwrap();
        let saved = state.msrs.iter().find(|msr| msr.index == index);
        assert_eq!(saved.map_or(0, |msr| msr.value), 0, "MSR {index:#x}");
    }
}

// Sends itself interrupts, in the mode that DX selects: with the MSRs of x2APIC, or in memory.
// The handler of 0x61 sends 0x51 and 0x71. The CPU does not accept them before the handler
// ends, so the test stops it with 0x61 in the ISR and the others in the IRR.
guest_code!(
    send_interrupts,
    "mov ebp, edx",
    "test ebp, ebp",
    "jz 2f",
    "mov ecx, 0x1b",
    "rdmsr",
    "or eax, 0x400",
    "wrmsr",
    "2: mov eax, 0x1ff", // enable the LAPIC
    "mov ebx, 0xf0",
    "call 9f",
    "mov eax, 0x40061", // to itself
    "mov ebx, 0x300",
    "sti",
    "call 9f",
    // All interrupts are handled when the counter reaches this.
    "3: cmp dword ptr [0x200c], 3",
    "jne 3b",
    "out 0xf4, al",
    // Writes EAX to the register EBX of the LAPIC.
    "9: test ebp, ebp",
    "jz 8f",
    "mov ecx, ebx",
    "shr ecx, 4",
    "add ecx, 0x800",
    "xor edx, edx",
    "wrmsr",
    "ret",
    "8: mov dword ptr [ebx + 0xfee00000], eax",
    "ret",
    // The handlers, at fixed places.
    ".org tivisor_test_send_interrupts_start + 0x100",
    "mov eax, 0x40051",
    "mov ebx, 0x300",
    "call 9b",
    "mov eax, 0x40071",
    "call 9b",
    "out 0xf0, al",
    "inc dword ptr [0x2000]",
    "jmp 7f",
    ".org tivisor_test_send_interrupts_start + 0x140",
    "inc dword ptr [0x2004]",
    "jmp 7f",
    ".org tivisor_test_send_interrupts_start + 0x180",
    "inc dword ptr [0x2008]",
    "7: inc dword ptr [0x200c]",
    "xor eax, eax",
    "mov ebx, 0xb0", // EOI
    "call 9b",
    ".byte 0xcf", // iret with 16-bit operands
);

#[test]
fn interrupts_in_the_lapic_are_handled_once() {
    for x2apic in [false, true] {
        let vm = vm(1);
        for (vector, handler) in [(0x61, 0x100), (0x51, 0x140), (0x71, 0x180)] {
            let address = (CODE + handler) as u32;
            vm.write_ram(vector * 4, &address.to_le_bytes()).unwrap();
        }
        let mut vcpu = vm.create_vcpus().unwrap().remove(0);
        start(&vm, &mut vcpu, send_interrupts(), |r| {
            r.general.rdx = x2apic.into();
            // The registers in memory are above 1 MiB.
            r.special.ds.limit = u32::MAX;
            r.special.ds.g = 1;
        });
        run_to_stop(&mut vcpu);
        let state = vcpu.state().unwrap();
        assert_eq!(state.special.apic_base >> 10 & 1, x2apic.into());
        let lapic = &state.lapic;
        let vectors = |f: fn(&LapicState, u8) -> bool| -> Vec<u8> {
            (0..=255).filter(|v| f(lapic, *v)).collect()
        };
        assert_eq!(vectors(LapicState::is_in_service), [0x61], "{lapic:?}");
        assert_eq!(vectors(LapicState::is_requested), [0x51, 0x71], "{lapic:?}");
        assert_eq!(vectors(LapicState::is_level_triggered), []);

        let (vm, mut vcpus) = restore(&vm, &[state]);
        run_to_end(&mut vcpus[0]);
        let counts = [0, 4, 8].map(|offset| read_u32(&vm, DATA + offset));
        assert_eq!(counts, [1, 1, 1], "x2APIC: {x2apic}");
    }
}

// Uses the timer in the mode that EDX selects, and waits for its interrupt.
guest_code!(
    use_timer,
    "mov ebx, edx",
    "mov edi, eax",
    "mov ecx, 0x1b",
    "rdmsr",
    "or eax, 0x400",
    "wrmsr",
    "xor edx, edx",
    "mov ecx, 0x80f",
    "mov eax, 0x1ff",
    "wrmsr",
    "mov ecx, 0x832", // timer
    "mov eax, ebx",
    "wrmsr",
    "mov ecx, 0x838", // initial count
    "mov eax, 0xffffffff",
    "wrmsr",
    "mov ecx, 0x6e0", // deadline
    "mov eax, 0",
    "mov edx, 0x7fffffff",
    "wrmsr",
    "out 0xf0, al",
    "sti",
    "2: hlt",
    "jmp 2b",
);

/// The state of a guest that uses the timer with this entry in the vector table.
fn with_timer(entry: u32) -> (Vm, VcpuState) {
    let vm = vm(1);
    vm.write_ram(HANDLER, end()).unwrap();
    let vector = u64::from(entry as u8);
    vm.write_ram(vector * 4, &(HANDLER as u32).to_le_bytes())
        .unwrap();
    let mut vcpu = vm.create_vcpus().unwrap().remove(0);
    start(&vm, &mut vcpu, use_timer(), |r| {
        r.general.rdx = entry.into();
    });
    run_to_stop(&mut vcpu);
    let state = vcpu.state().unwrap();
    (vm, state)
}

const TSC_DEADLINE_MODE: u32 = 2 << 17;

#[test]
fn the_tsc_deadline_is_written_last_and_arrives() {
    const FAR: u64 = 0x7fff_ffff << 32;
    let (vm, state) = with_timer(TSC_DEADLINE_MODE | 0x41);
    assert_eq!(state.lapic.timer().mode, Some(TimerMode::TscDeadline));
    assert_eq!(state.tsc_deadline, FAR);
    assert!(
        state
            .msrs
            .iter()
            .all(|m| m.index != 0x6e0 && m.index != 0x10)
    );
    restore(&vm, std::slice::from_ref(&state));

    // Now it is over.
    let mut soon = state;
    soon.tsc_deadline = 1;
    let new = crate::vm(1);
    let mut ram = vec![0; RAM_SIZE as usize];
    vm.read_ram(0, &mut ram).unwrap();
    new.write_ram(0, &ram).unwrap();
    let vcpus = new.create_vcpus_to_restore().unwrap();
    let mut restored = finish(vcpus, vec![soon]).unwrap();
    assert_eq!(restored.timer_interrupts_added, []);
    run_to_end(&mut restored.vcpus[0]);
}

#[test]
fn a_timer_without_a_deadline_gets_one_interrupt_and_is_counted() {
    let (vm, mut state) = with_timer(TSC_DEADLINE_MODE | 0x41);
    state.tsc_deadline = 0;
    let move_to_new = |state| {
        let new = crate::vm(1);
        let mut ram = vec![0; RAM_SIZE as usize];
        vm.read_ram(0, &mut ram).unwrap();
        new.write_ram(0, &ram).unwrap();
        let vcpus = new.create_vcpus_to_restore().unwrap();
        (new, finish(vcpus, vec![state]).unwrap())
    };
    let added = |change: fn(&mut VcpuState)| {
        let mut state = state.clone();
        change(&mut state);
        move_to_new(state)
    };
    let (_vm, mut restored) = added(|_| {});
    assert_eq!(restored.timer_interrupts_added, [0]);
    // It stays the same interrupt if the vCPU is saved again before it runs.
    let again = restored.vcpus[0].state().unwrap();
    assert_ne!(again.tsc_deadline == 1, again.lapic.is_requested(0x41));
    run_to_end(&mut restored.vcpus[0]);
    let (_vm, mut restored) = move_to_new(again);
    assert_eq!(restored.timer_interrupts_added, []);
    run_to_end(&mut restored.vcpus[0]);

    // Nothing is missing here.
    let changes: [fn(&mut VcpuState); 6] = [
        turn_lapic_off,
        |s| s.tsc_deadline = u64::MAX,
        |s| set_lapic(s, 0x320, TSC_DEADLINE_MODE | 1 << 16 | 0x41),
        |s| set_lapic(s, 0x320, 0x41),
        |s| set_lapic(s, 0x220, 2),
        |s| set_lapic(s, 0x120, 2),
    ];
    for (index, change) in changes.into_iter().enumerate() {
        let (_vm, restored) = added(change);
        assert_eq!(restored.timer_interrupts_added, [], "{index}");
    }
}

#[test]
fn a_counting_timer_continues() {
    let (vm, state) = with_timer(0x41);
    let timer = state.lapic.timer();
    assert_eq!(timer.mode, Some(TimerMode::OneShot));
    assert_eq!((timer.initial, state.tsc_deadline), (u32::MAX, 0));
    assert!(timer.remaining > 0 && timer.remaining < u32::MAX);

    let new = crate::vm(1);
    let vcpus = new.create_vcpus_to_restore().unwrap();
    let restored = finish(vcpus, vec![state.clone()]).unwrap();
    let now = restored.vcpus[0].state().unwrap().lapic.timer();
    assert!(now.remaining > 0 && now.remaining <= timer.remaining);
    // It does not begin from the start.
    for mode in [0, 1 << 17] {
        let mut state = state.clone();
        set_lapic(&mut state, 0x320, mode | 0x41);
        set_lapic(&mut state, 0x390, 1 << 30);
        let new = crate::vm(1).create_vcpus_to_restore().unwrap();
        let restored = finish(new, vec![state]).unwrap();
        let now = restored.vcpus[0].state().unwrap().lapic.timer();
        assert!(now.remaining <= 1 << 30, "{now:?}");
    }
    drop(vm);

    // It ends while the state is compared, or later.
    let mut state = state;
    let mut lapic = state.lapic;
    lapic.set_timer_remaining(1);
    state.lapic = lapic;
    let new = crate::vm(1);
    new.write_ram(CODE, use_timer()).unwrap();
    new.write_ram(HANDLER, end()).unwrap();
    new.write_ram(0x41 * 4, &(HANDLER as u32).to_le_bytes())
        .unwrap();
    let vcpus = new.create_vcpus_to_restore().unwrap();
    let mut restored = finish(vcpus, vec![state]).unwrap();
    run_to_end(&mut restored.vcpus[0]);
}

// Starts a very short period again and again.
guest_code!(
    use_short_periods,
    "mov ecx, 0x1b",
    "rdmsr",
    "or eax, 0x400", // x2APIC mode
    "wrmsr",
    "xor edx, edx",
    "mov ecx, 0x80f",
    "mov eax, 0x1ff",
    "wrmsr",
    "mov ecx, 0x832", // timer
    "mov eax, 0x20041",
    "wrmsr",
    "mov ecx, 0x838", // initial count
    "2: mov eax, 1",
    "wrmsr",
    "out 0xf0, al",
    "jmp 2b",
);

/// KVM makes the period longer. Without a correction, the restore would refuse the state.
#[test]
fn a_very_short_period_can_be_restored() {
    let vm = vm(1);
    let mut vcpu = vm.create_vcpus().unwrap().remove(0);
    start(&vm, &mut vcpu, use_short_periods(), |_| {});
    for _ in 0..20 {
        run_to_stop(&mut vcpu);
        let state = vcpu.state().unwrap();
        let timer = state.lapic.timer();
        assert_eq!((timer.mode, timer.initial), (Some(TimerMode::Periodic), 1));
        assert!(timer.remaining <= 1, "{timer:?}");
        let new = crate::vm(1).create_vcpus_to_restore().unwrap();
        finish(new, vec![state]).unwrap();
    }
}

/// A timer that had ended when the state was read.
fn with_ended_timer(mode: u32, change: fn(&mut VcpuState)) -> (Vm, RestoredVcpus) {
    let (vm, mut state) = with_timer(mode | 0x41);
    set_lapic(&mut state, 0x390, 0);
    change(&mut state);
    let new = crate::vm(1);
    let mut ram = vec![0; RAM_SIZE as usize];
    vm.read_ram(0, &mut ram).unwrap();
    new.write_ram(0, &ram).unwrap();
    let vcpus = new.create_vcpus_to_restore().unwrap();
    (new, finish(vcpus, vec![state]).unwrap())
}

/// The guest may have handled the interrupt already. The state does not show it.
#[test]
fn a_one_shot_timer_that_has_ended_gets_one_interrupt_and_is_counted() {
    let (_vm, mut restored) = with_ended_timer(0, |_| {});
    assert_eq!(restored.timer_interrupts_added, [0]);
    run_to_end(&mut restored.vcpus[0]);

    let changes: [fn(&mut VcpuState); 5] = [
        |s| set_lapic(s, 0x390, 1 << 30),
        |s| set_lapic(s, 0x380, 0), // never started
        |s| set_lapic(s, 0x320, 1 << 16 | 0x41),
        |s| set_lapic(s, 0x220, 2),
        turn_lapic_off,
    ];
    for (index, change) in changes.into_iter().enumerate() {
        let (_vm, restored) = with_ended_timer(0, change);
        assert_eq!(restored.timer_interrupts_added, [], "{index}");
    }
}

/// A whole period of this timer takes several seconds or more.
#[test]
fn the_interrupt_of_a_period_that_has_ended_comes_at_once() {
    const PERIODIC: u32 = 1 << 17;
    let (_vm, mut restored) = with_ended_timer(PERIODIC, |s| set_lapic(s, 0x3e0, 0xa));
    assert_eq!(restored.timer_interrupts_added, []);
    let before = Instant::now();
    // The timer has already ended here, or ends in a moment. If that was before it was written, the
    // interrupt is requested, and the next period has begun.
    let lapic = loop {
        let lapic = restored.vcpus[0].state().unwrap().lapic;
        if lapic.timer().remaining == 0 || lapic.is_requested(0x41) {
            break lapic;
        }
        assert!(before.elapsed() < TIMEOUT, "{lapic:?}");
    };
    assert!(!lapic.is_in_service(0x41));
    run_to_end(&mut restored.vcpus[0]);
}

// Starts the timer, whose handler stops the test while it runs. EDX is what the handler starts
// the timer with again, if it is not 0. Then the guest waits, and counts the interrupts.
guest_code!(
    handle_timer,
    "mov edi, edx",
    "mov ecx, 0x1b",
    "rdmsr",
    "or eax, 0x400", // x2APIC mode
    "wrmsr",
    "xor edx, edx",
    "mov ecx, 0x80f",
    "mov eax, 0x1ff",
    "wrmsr",
    "mov ecx, 0x832", // timer
    "mov eax, 0x41",
    "wrmsr",
    "mov ecx, 0x838", // initial count
    "mov eax, 1",
    "wrmsr",
    "sti",
    "2: cmp dword ptr [0x2000], 0",
    "je 2b",
    // The interrupts that are due come here.
    "mov ebx, 10",
    "3: call 9f",
    "dec ebx",
    "jnz 3b",
    "out 0xf4, al",
    // Waits for 2^24 cycles.
    "9: rdtsc",
    "mov esi, eax",
    "8: rdtsc",
    "sub eax, esi",
    "cmp eax, 0x1000000",
    "jb 8b",
    "ret",
    ".org tivisor_test_handle_timer_start + 0x100",
    "pushad",
    "inc dword ptr [0x2000]",
    "cmp dword ptr [0x2000], 1",
    "jne 4f",
    "test edi, edi",
    "jz 5f",
    "xor edx, edx",
    "mov ecx, 0x838",
    "mov eax, edi",
    "wrmsr",
    "call 9b",
    "5: out 0xf0, al",
    "4: xor edx, edx",
    "xor eax, eax",
    "mov ecx, 0x80b", // EOI
    "wrmsr",
    "popad",
    ".byte 0xcf", // iret with 16-bit operands
);

/// A restore cannot tell whether the timer has ended before the handler or in it. The guest
/// gets the interrupt in both cases, and it is counted unless the LAPIC has requested it.
#[test]
fn a_one_shot_timer_in_its_handler_ends_once_more() {
    // Not started again, over before the stop, and still counting.
    for again in [0u32, 1, 1 << 22] {
        let old = vm(1);
        let handler = (CODE + 0x100) as u32;
        old.write_ram(0x41 * 4, &handler.to_le_bytes()).unwrap();
        let mut vcpu = old.create_vcpus().unwrap().remove(0);
        start(&old, &mut vcpu, handle_timer(), |r| {
            r.general.rdx = again.into();
        });
        run_to_stop(&mut vcpu);
        let state = vcpu.state().unwrap();
        let lapic = state.lapic;
        assert!(lapic.is_in_service(0x41), "{lapic:?}");
        if again == 0 {
            assert_eq!(lapic.timer().remaining, 0);
            assert!(!lapic.is_requested(0x41));
        }
        // If this host is slow, the timer may still have ended before the stop.
        let is_unknown = lapic.timer().remaining == 0 && !lapic.is_requested(0x41);

        let new = vm(1);
        copy_ram(&old, &new);
        let vcpus = new.create_vcpus_to_restore().unwrap();
        let mut restored = finish(vcpus, vec![state]).unwrap();
        let added: &[u32] = if is_unknown { &[0] } else { &[] };
        assert_eq!(restored.timer_interrupts_added, added, "{again}");
        run_to_end(&mut restored.vcpus[0]);
        assert_eq!(read_u32(&new, DATA), 2, "{again}");
    }
}
