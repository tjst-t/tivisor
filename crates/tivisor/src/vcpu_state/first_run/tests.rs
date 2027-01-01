use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Instant;

use kvm_bindings::{
    KVM_MP_STATE_HALTED, KVM_MP_STATE_INIT_RECEIVED, KVM_MP_STATE_RUNNABLE,
    KVM_MP_STATE_UNINITIALIZED,
};

use super::*;
use crate::address_map::{AddressMap, Region, RegionKind};
use crate::clock::{ClockError, read_clocks_of};
use crate::host::Host;
use crate::range_map::AddressRange;
use crate::seccomp::tests::THREADS_LEFT;
use crate::topology::Topology;
use crate::vcpu_state::{LapicState, RestoreError, RestoredVcpus, TimedVcpus, VcpuState};
use crate::vm::{Vm, VmBuilder};

thread_local! {
    /// What happens when this thread has let a vCPU run in a reset, before it writes the state back.
    pub(crate) static ON_VISIT: RefCell<Option<Box<dyn FnMut()>>> = const { RefCell::new(None) };
}

pub(super) fn visited() {
    ON_VISIT.with_borrow_mut(|act| {
        if let Some(act) = act {
            act();
        }
    });
}

const KHZ: u32 = 2_900_000;
const RAM: u64 = 2 << 20;
/// Where tests put code for a vCPU that should find nothing.
/// The next page has no memory.
const CODE: u64 = RAM - PAGE_SIZE;

#[test]
fn the_list_is_known() {
    crate::lists::check("first-run", &allowed(), &[]);
}

fn builder(vcpus: u32) -> VmBuilder {
    let host = Host::open().unwrap();
    let map = AddressMap::direct_boot(RAM, host.guest_address_bits().unwrap()).unwrap();
    VmBuilder::new(&host, &map, Topology::one_package(vcpus)).unwrap()
}

/// A VM whose TSC the CPU scales. `None` if this host cannot do it.
fn scaled_vm(vcpus: u32) -> Option<Vm> {
    let mut builder = builder(vcpus);
    match builder.set_tsc_khz(KHZ) {
        Ok(frequency) if frequency.is_scaled() => Some(builder.build()),
        Ok(_) | Err(ClockError::NoScaling { .. }) => {
            eprintln!("NOT TESTED, this host cannot scale the TSC to {KHZ} kHz");
            None
        }
        Err(e) => panic!("{e}"),
    }
}

/// States that differ from those of a new vCPU, one for each MP state.
fn states() -> Vec<VcpuState> {
    let vm = builder(4).build();
    let vcpus = vm.create_vcpus().unwrap();
    let mp_states = [
        KVM_MP_STATE_RUNNABLE,
        KVM_MP_STATE_HALTED,
        KVM_MP_STATE_INIT_RECEIVED,
        KVM_MP_STATE_UNINITIALIZED,
    ];
    let states = vcpus.iter().zip(mp_states).map(|(vcpu, mp_state)| {
        let mut state = vcpu.state().unwrap();
        state.mp_state = mp_state;
        state.general.rax = 0x1234_5678_9abc_def0;
        state.general.r15 = 0x0fed_cba9_8765_4321;
        state.general.rip = 0x7c00;
        state.general.rflags = 0x246;
        state.special.cs.base = 0;
        state.special.cs.selector = 0;
        state.special.ds.base = 0x1230;
        state.special.ds.selector = 0x123;
        state.special.idt.base = 0x500;
        state.special.cr2 = 0x9999;
        state.debug.db[1] = 0x4444;
        state.debug.dr6 |= 1;
        // XMM0.
        state.xsave[160] = 0x77;
        state.xsave[512] |= 2;
        let msr = state.msrs.iter_mut().find(|msr| msr.index == 0x174);
        msr.expect("every CPU has SYSENTER_CS").value = 8;
        // IA32_ARCH_CAPABILITIES, which KVM does not let change after a run.
        if let Some(msr) = state.msrs.iter_mut().find(|msr| msr.index == 0x10a) {
            msr.value &= msr.value.wrapping_sub(1);
        }
        state.events.nmi.masked = 1;
        state
    });
    states.collect()
}

fn ram(vm: &Vm) -> Vec<u8> {
    let mut ram = vec![0; RAM as usize];
    vm.read_ram(0, &mut ram).unwrap();
    ram
}

fn timed(vm: &Vm, states: Vec<VcpuState>) -> TimedVcpus {
    let prepared = vm.create_vcpus_to_restore().unwrap().prepare(states);
    let prepared = prepared.unwrap();
    let mut clocks = read_clocks_of(&prepared.vcpus[0].vcpu);
    clocks.tsc = vec![clocks.tsc[0]; prepared.vcpus.len()];
    clocks.tsc_offsets = vec![clocks.tsc_offsets[0]; prepared.vcpus.len()];
    let timed = prepared.set_clocks(&clocks, Duration::ZERO).unwrap();
    assert!(timed.clock_status().is_common());
    timed
}

/// Whatever KVM keeps from the run has to be replaced by the state. The guest must not be able to tell
/// whether its vCPU ran before.
#[test]
fn nothing_of_the_first_run_is_left() {
    let (Some(one), Some(other)) = (scaled_vm(4), scaled_vm(4)) else {
        return;
    };
    let states = states();
    let content: Vec<u8> = (0..RAM).map(|i| (i % 251) as u8).collect();
    let finish = |vm: &Vm, finish: &dyn Fn(TimedVcpus) -> RestoredVcpus| {
        vm.write_ram(0, &content).unwrap();
        let restored = finish(timed(vm, states.clone()));
        assert!(ram(vm) == content, "the RAM has changed");
        assert!(restored.timer_interrupts_added.is_empty());
        let states = restored.vcpus.iter().map(|vcpu| {
            assert!(vcpu.is_complete());
            assert_eq!(vcpu.runs(), 0);
            vcpu.state().unwrap()
        });
        states.collect::<Vec<_>>()
    };
    let with = finish(&one, &|timed| timed.finish().unwrap());
    let without = finish(&other, &|timed| timed.finish_states().unwrap());
    for ((with, without), given) in with.iter().zip(&without).zip(&states) {
        assert_eq!(with, without);
        assert_eq!(with.mp_state, given.mp_state);
        assert_eq!(with.general, given.general);
    }
}

/// So the address is free for the VMs of all versions, and no choice can fail.
#[test]
fn no_layout_has_anything_at_the_address() {
    let page = AddressRange::new(EMPTY, PAGE_SIZE).unwrap();
    for kind in [RegionKind::Ram, RegionKind::Firmware, RegionKind::PciWindow] {
        let region = Region { range: page, kind };
        assert!(AddressMap::new([region]).is_err());
    }
}

/// Lets `vcpus` run where they find `code`.
fn run_code(code: &[u8], limit: Duration) -> Option<(RestoreError, Duration)> {
    let vm = scaled_vm(4)?;
    vm.write_ram(CODE, code).unwrap();
    let timed = timed(&vm, states());
    let start = Instant::now();
    let error = timed.run_once(CODE, limit).unwrap_err();
    Some((error, start.elapsed()))
}

/// No such code exists, but if KVM did something else one day, a restore has to fail and not to hang.
#[test]
fn a_first_run_that_does_not_end_is_stopped() {
    const LIMIT: Duration = Duration::from_millis(300);
    let endless: [(&str, &[u8]); 2] = [("jmp $", &[0xeb, 0xfe]), ("hlt", &[0xf4])];
    for (name, code) in endless {
        let Some((error, time)) = run_code(code, LIMIT) else {
            return;
        };
        assert!(
            matches!(
                error,
                RestoreError::FirstRuns(FirstRunsError::TooSlow(LIMIT))
            ),
            "{name}: {error}"
        );
        assert!(time >= LIMIT, "{name}: {time:?}");
        assert!(time < Duration::from_secs(20), "{name}: {time:?}");
    }
}

/// The same for a reset.
#[test]
fn a_visit_that_does_not_end_is_stopped() {
    const LIMIT: Duration = Duration::from_millis(300);
    let vm = builder(4).build();
    vm.write_ram(CODE, &[0xeb, 0xfe]).unwrap(); // jmp $
    let start = Instant::now();
    let result = visit(&mut vm.create_vcpus().unwrap(), CODE, LIMIT);
    let time = start.elapsed();
    assert_eq!(result, Err(FirstRunsError::TooSlow(LIMIT)));
    assert!(time >= LIMIT && time < Duration::from_secs(20), "{time:?}");
}

/// The first vCPU changes the code, so that only the others never end.
#[test]
fn every_vcpu_has_the_limit() {
    const LIMIT: Duration = Duration::from_millis(300);
    /// If the limit does not work, the test ends this way.
    const HELP: Duration = Duration::from_secs(20);
    let Some(vm) = scaled_vm(4) else {
        return;
    };
    let code = [
        &[0xeb, 0x02, 0x90, 0x90][..],         // jmp to the next line
        &[0x2e, 0xc6, 0x06, 0x01, 0x00, 0xfe], // mov byte cs:[1], 0xfe: the first jmp becomes "jmp $"
        &[0xe9, 0xf3, 0x0f],                   // jmp to the next page, which has no memory
    ];
    vm.write_ram(CODE, &code.concat()).unwrap();
    let timed = timed(&vm, states());
    let stops: Vec<_> = timed.vcpus.iter().map(|p| p.vcpu.stop_handle()).collect();
    let (end, ended) = mpsc::channel::<()>();
    let start = Instant::now();
    let error = thread::scope(|scope| {
        scope.spawn(move || {
            if ended.recv_timeout(HELP) == Err(RecvTimeoutError::Timeout) {
                stops.iter().for_each(StopHandle::request);
            }
        });
        let result = timed.run_once(CODE, LIMIT);
        drop(end);
        result.unwrap_err()
    });
    let time = start.elapsed();
    assert!(
        matches!(
            error,
            RestoreError::FirstRuns(FirstRunsError::TooSlow(LIMIT))
        ),
        "{error}"
    );
    assert!(time >= LIMIT && time < HELP, "{time:?}");
    let mut first = [0; 2];
    vm.read_ram(CODE, &mut first).unwrap();
    assert_eq!(first, [0xeb, 0xfe], "the first vCPU has run");
}

/// The clocks go on during the run, and the timers too.
#[test]
fn the_timers_count_from_when_the_clocks_were_set() {
    /// Stands for a slow run. The timer needs 549 seconds.
    const SLOW: Duration = Duration::from_secs(100);
    const STEP: u128 = 128;
    let Some(vm) = scaled_vm(1) else {
        return;
    };
    let mut state = states().remove(0);
    let mut lapic = *state.lapic.as_bytes();
    // One shot, with steps of 128 ns.
    for (register, value) in [(0x3e0, 0b1010), (0x380, u32::MAX), (0x390, u32::MAX)] {
        lapic[register..register + 4].copy_from_slice(&value.to_le_bytes());
    }
    state.lapic = LapicState::from_bytes(lapic);
    let mut timed = timed(&vm, vec![state]);
    timed.clocks.since -= SLOW;
    let restored = timed.finish().unwrap();
    let timer = restored.vcpus[0].state().unwrap().lapic.timer();
    let passed = u128::from(u32::MAX - timer.remaining) * STEP;
    assert!(passed >= SLOW.as_nanos(), "{passed} ns");
}

/// An access must not reach a device, and nothing but the expected end counts as success.
#[test]
fn a_first_run_that_ends_in_another_way_is_an_error() {
    let others: [(&str, &[u8]); 4] = [
        ("IoOut", &[0xe6, 0x80]),                 // out 0x80, al
        ("IoIn", &[0xe4, 0x80]),                  // in al, 0x80
        ("MmioWrite", &[0x2e, 0xa2, 0x00, 0x10]), // mov cs:[0x1000], al
        ("MmioRead", &[0x2e, 0xa0, 0x00, 0x10]),  // mov al, cs:[0x1000]
    ];
    for (name, code) in others {
        let Some((error, _)) = run_code(code, LIMIT) else {
            return;
        };
        let RestoreError::FirstRuns(FirstRunsError::Vcpu {
            id: 0,
            error: FirstRunError::Unexpected(end),
        }) = &error
        else {
            panic!("{name}: {error}");
        };
        assert!(end.starts_with(name), "{end}");
    }
}

/// Without the thread, a restore could hang.
#[test]
fn a_first_run_needs_its_limit() {
    let Some(vm) = scaled_vm(1) else {
        return;
    };
    let timed = timed(&vm, states()[..1].to_vec());
    THREADS_LEFT.set(0);
    let result = timed.finish();
    THREADS_LEFT.set(usize::MAX);
    assert!(
        matches!(
            result,
            Err(RestoreError::FirstRuns(FirstRunsError::Watch(_)))
        ),
        "{result:?}"
    );
}

/// A guest must not be able to tell whether its vCPUs ran before. Here, nothing replaces their state.
#[test]
fn a_visit_leaves_new_vcpus_as_they_were() {
    let [one, other] = [(); 2].map(|()| builder(4).build());
    let content: Vec<u8> = (0..RAM).map(|i| (i % 251) as u8).collect();
    let states = |vm: &Vm, runs: bool| {
        vm.write_ram(0, &content).unwrap();
        let mut vcpus = vm.create_vcpus().unwrap();
        if runs {
            visit(&mut vcpus, EMPTY, LIMIT).unwrap();
        }
        assert!(ram(vm) == content, "the RAM has changed");
        let states = vcpus.iter().map(|vcpu| {
            assert!(vcpu.is_complete());
            assert_eq!(vcpu.runs(), 0);
            (vcpu.state().unwrap(), vcpu.registers().unwrap())
        });
        states.collect::<Vec<_>>()
    };
    let (with, without) = (states(&one, true), states(&other, false));
    assert_eq!(with, without);
    let mp_states: Vec<_> = with.iter().map(|(state, _)| state.mp_state).collect();
    assert_eq!(mp_states[0], KVM_MP_STATE_RUNNABLE);
    assert_eq!(mp_states[1..], [KVM_MP_STATE_UNINITIALIZED; 3]);
}

/// If a new kernel changes something that is not written back, the reset fails.
#[test]
fn a_visit_that_changes_a_vcpu_is_an_error() {
    let vm = builder(1).build();
    let vcpu = &vm.create_vcpus().unwrap()[0];
    let before = vcpu.state().unwrap();
    assert_eq!(before.tsc_deadline, 0);
    assert_eq!(write_back(vcpu, &before), Ok(()));
    let check = |change: &dyn Fn(&mut VcpuState), expected: &str| {
        let mut before = before.clone();
        change(&mut before);
        let error = write_back(vcpu, &before).unwrap_err().to_string();
        assert!(error.contains(expected), "{error}");
    };
    let change_lapic = |state: &mut VcpuState| {
        let mut bytes = *state.lapic.as_bytes();
        bytes[0x80] = 0x20; // the task priority
        state.lapic = LapicState::from_bytes(bytes);
    };
    check(&change_lapic, "LAPIC");
    check(&|state| state.msrs[0].value ^= 1, "MSR");
    check(&|state| state.tsc_deadline = 1, "deadline");
}

/// Otherwise, the time is of no use, or the clock is not better for it.
#[test]
fn only_vcpus_with_one_scaled_clock_run_before_the_guest() {
    /// Without a thread, a run is an error.
    fn runs(vm: &Vm, is_common: bool) -> bool {
        let mut vcpus = vm.create_vcpus().unwrap();
        THREADS_LEFT.set(0);
        let result = after_reset(&mut vcpus, is_common);
        THREADS_LEFT.set(usize::MAX);
        match result {
            Ok(()) => false,
            Err(FirstRunsError::Watch(_)) => true,
            Err(e) => panic!("{e}"),
        }
    }
    assert!(!runs(&builder(2).build(), true));
    let (Some(one), Some(other)) = (scaled_vm(2), scaled_vm(2)) else {
        return;
    };
    assert!(runs(&one, true));
    assert!(!runs(&other, false));
}

/// The signal that stops vCPUs can come at any time, and another signal too.
#[test]
fn a_signal_does_not_end_the_first_run() {
    let vm = builder(1).build();
    let mut vcpu = vm.create_vcpus().unwrap().remove(0);
    vcpu.run_nowhere(EMPTY).unwrap();
    // SAFETY: this call has no preconditions.
    let runner = unsafe { libc::pthread_self() };
    /// Also if the test fails, because the scope waits for the other thread.
    struct End<'a>(&'a AtomicBool);
    impl Drop for End<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }
    let is_over = AtomicBool::new(false);
    thread::scope(|scope| {
        let _end = End(&is_over);
        scope.spawn(|| {
            while !is_over.load(Ordering::Relaxed) {
                // SAFETY: the thread is alive, because it waits for this one. The signal has its handler
                // since the run above.
                unsafe { libc::pthread_kill(runner, libc::SIGUSR1) };
            }
        });
        for _ in 0..1000 {
            vcpu.run_nowhere(EMPTY).unwrap();
        }
    });
    vcpu.stop_handle().request();
    let stopped = vcpu.run_nowhere(EMPTY);
    assert!(matches!(stopped, Err(FirstRunError::Stopped)));
}
