//! The clocks of a guest on the real KVM (S-T1 to S-T6), and how they move to new VMs (S-L1,
//! S-L2).

use std::cell::Cell;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use kvm_bindings::{KVM_MP_STATE_INIT_RECEIVED, KVM_MP_STATE_RUNNABLE};
use tivisor::address_map::{AddressMap, Region, RegionKind};
use tivisor::bus::{Bus, BusEditor, ConfigChange, DeviceBus};
use tivisor::clock::{ClockError, ClockMoment, ClockState, ClockStatus, VcpuClock};
use tivisor::control::Control;
use tivisor::host::Host;
use tivisor::power::PowerManagement;
use tivisor::range_map::AddressRange;
use tivisor::stop::StopHandle;
use tivisor::topology::Topology;
use tivisor::vcpu::{Stop, Vcpu};
use tivisor::vcpu_state::{LapicState, StateAtClocks, StateError, TimerMode, VcpuState};
use tivisor::vm::{Vm, VmBuilder, VmError};

#[macro_use]
mod common;
#[path = "common/boot.rs"]
mod boot;
#[path = "common/clocks.rs"]
mod clocks;
#[path = "common/remote.rs"]
mod remote;
use clocks::read_clocks;
use remote::Remote;

const RAM_SIZE: u64 = 0x1_0000;
const CODE: u64 = 0x1000;
/// The kvmclock page of each vCPU, 64 bytes apart.
const CLOCKS: u64 = 0x2000;
/// What each vCPU has seen, 64 bytes apart.
const TIMES: u64 = 0x3000;
const HANDLER: u64 = 0x4000;
const TIMER_VECTOR: u8 = 0x40;
/// A write to this port stops the vCPU.
const STOP_PORT: u16 = 0xf0;
/// Longer than any run.
const TIMEOUT: Duration = Duration::from_secs(60);

const MSR_KVMCLOCK_OLD: u32 = 0x12;
const MSR_KVMCLOCK: u32 = 0x4b56_4d01;

const COMMON: ClockStatus = ClockStatus {
    same_tsc_offset: true,
    kvm_has_one_clock: true,
};

// Reads the TSC, the power management timer and the TSC again, each time it runs. Before that,
// it adds EBP to the TSC, and starts kvmclock with the MSR in ESI, every time if BX is not 0.
machine_code!(
    look,
    ".code16",
    "test ebp, ebp",
    "jz 2f",
    "mov ecx, 0x3b", // IA32_TSC_ADJUST
    "mov eax, ebp",
    "xor edx, edx",
    "wrmsr",
    "2: mov ecx, esi",
    "movzx eax, di",
    "sub eax, 0x0fff", // the page of this vCPU, enabled
    "xor edx, edx",
    "wrmsr",
    "3: rdtsc",
    "mov [di], eax",
    "mov [di+4], edx",
    "mov dx, 0x608",
    "in eax, dx",
    "mov [di+8], eax",
    "rdtsc",
    "mov [di+16], eax",
    "mov [di+20], edx",
    "out 0xf0, al",
    "test bx, bx",
    "jz 3b",
    "jmp 2b",
);

// Starts the timer of the LAPIC with the mode in EDI, and counts its interrupts.
machine_code!(
    use_timer,
    ".code16",
    "mov ecx, 0x1b", // the LAPIC with MSRs
    "rdmsr",
    "or eax, 0xc00",
    "wrmsr",
    "xor edx, edx",
    "mov ecx, 0x80f",
    "mov eax, 0x1ff",
    "wrmsr",
    "mov ecx, 0x83e", // 16 ns for each step
    "mov eax, 0b0011",
    "wrmsr",
    "mov ecx, 0x832",
    "mov eax, edi",
    "wrmsr",
    "rdtsc",
    "mov [0x3000], eax",
    "mov [0x3004], edx",
    "xor edx, edx",
    "mov ecx, 0x838",
    "mov eax, esi",
    "test edi, 0x40000", // the mode with the TSC deadline
    "jz 3f",
    "mov eax, [0x3000]",
    "mov edx, [0x3004]",
    "add eax, esi",
    "adc edx, 0",
    "mov ecx, 0x6e0",
    "3: wrmsr",
    "out 0xf0, al",
    "sti",
    "2: hlt",
    "jmp 2b",
);
machine_code!(
    timer,
    ".code16",
    "rdtsc",
    "mov [0x3008], eax",
    "mov [0x300c], edx",
    "xor edx, edx",
    "xor eax, eax",
    "mov ecx, 0x80b", // EOI
    "wrmsr",
    "out 0xf0, al",
    "iret",
);

// Sends an INIT to vCPU 1.
machine_code!(
    send_init,
    ".code16",
    "mov ecx, 0x1b",
    "rdmsr",
    "or eax, 0xc00",
    "wrmsr",
    "xor edx, edx",
    "mov ecx, 0x80f",
    "mov eax, 0x1ff",
    "wrmsr",
    "mov edx, 1",
    "mov ecx, 0x830",
    "mov eax, 0x4500",
    "wrmsr",
    "2: out 0xf0, al",
    "jmp 2b",
);

/// The devices, and the port that stops the vCPU.
struct GuestBus {
    devices: DeviceBus,
    stop: StopHandle,
    /// Whether the guest has asked for the stop.
    stopped_itself: Cell<bool>,
}

impl Bus for GuestBus {
    fn port_read(&self, port: u16, data: &mut [u8]) -> Option<ConfigChange> {
        self.devices.port_read(port, data)
    }
    fn port_write(&self, port: u16, data: &[u8]) -> Option<ConfigChange> {
        if port == STOP_PORT {
            self.stopped_itself.set(true);
            self.stop.request();
            return None;
        }
        self.devices.port_write(port, data)
    }
    fn mmio_read(&self, address: u64, _: &mut [u8]) -> Option<ConfigChange> {
        panic!("{address:#x}");
    }
    fn mmio_write(&self, address: u64, _: &[u8]) -> Option<ConfigChange> {
        panic!("{address:#x}");
    }
}

/// Everything of a VM that a save contains.
#[derive(Debug, Clone)]
struct Saved {
    clocks: ClockState,
    vcpus: Vec<VcpuState>,
    ram: Vec<u8>,
}

struct Guest {
    vcpus: Vec<Vcpu>,
    vm: Vm,
    _power: Arc<PowerManagement>,
    devices: DeviceBus,
    _editor: BusEditor,
    /// [`Seen::kvmclock_delay`] of the page that each vCPU has now.
    page_delays: Vec<f64>,
}

/// What one vCPU has seen in one run.
#[derive(Debug, Clone, Copy)]
struct Seen {
    /// Before and after the timer was read.
    tsc: [u64; 2],
    /// Unlike in the guest, this does not wrap around.
    pm_ticks: u64,
    /// The time that a guest calculates from the first TSC.
    kvmclock: u64,
    /// How much too late that can be, in nanoseconds. Without a common clock, KVM reads the TSC and
    /// then the time for the page of each vCPU. If something interrupts the CPU in between, for
    /// example the hypervisor below, the page has a later time for that TSC. Both readings are
    /// before the guest runs, so the guest can bound the time between them. With a common clock,
    /// this has no meaning.
    kvmclock_delay: f64,
}

fn builder(vcpus: u32) -> VmBuilder {
    let host = Host::open().expect("these tests need a host that passes `tivisor check`");
    let ram = Region {
        range: AddressRange::new(0, RAM_SIZE).unwrap(),
        kind: RegionKind::Ram,
    };
    let map = AddressMap::new([ram]).unwrap();
    VmBuilder::new(&host, &map, Topology::one_package(vcpus)).unwrap()
}

fn new_vm(vcpus: u32, khz: Option<u32>) -> Vm {
    let mut vm = builder(vcpus);
    if let Some(khz) = khz {
        let frequency = vm.set_tsc_khz(khz).unwrap();
        assert_eq!(frequency.guest_khz(), khz);
    }
    vm.build()
}

fn u64_at(data: &[u8], at: u64) -> u64 {
    let at = at as usize;
    u64::from_le_bytes(data[at..at + 8].try_into().unwrap())
}

impl Guest {
    /// A guest whose vCPUs all begin at `CODE`. `change` can set more registers.
    fn start(
        vcpus: u32,
        khz: Option<u32>,
        code: &[u8],
        change: impl Fn(u32, &mut VcpuState),
    ) -> Self {
        let vm = new_vm(vcpus, khz);
        let new = vm.create_vcpus().unwrap();
        let mut ram = vec![0; RAM_SIZE as usize];
        ram[CODE as usize..][..code.len()].copy_from_slice(code);
        ram[HANDLER as usize..][..timer().len()].copy_from_slice(timer());
        let vector = usize::from(TIMER_VECTOR) * 4;
        ram[vector..vector + 4].copy_from_slice(&(HANDLER as u32).to_le_bytes());
        let states = new.iter().map(|vcpu| {
            let mut state = vcpu.state().unwrap();
            state.mp_state = KVM_MP_STATE_RUNNABLE;
            state.special.cs.selector = 0;
            state.special.cs.base = 0;
            state.general.rip = CODE;
            state.general.rflags = 2;
            state.general.rsp = 0x8000;
            state.general.rdx = 0;
            change(vcpu.id(), &mut state);
            state
        });
        let states = states.collect();
        let saved = Saved {
            clocks: clocks(&vm, &new).0,
            vcpus: states,
            ram,
        };
        Self::restore(&saved, Duration::ZERO).0
    }

    /// A guest with the code `look`.
    fn that_looks(vcpus: u32, khz: Option<u32>, change: impl Fn(u32, &mut VcpuState)) -> Self {
        Self::start(vcpus, khz, look(), |id, state| {
            state.general.rdi = TIMES + 64 * u64::from(id);
            state.general.rsi = MSR_KVMCLOCK.into();
            state.general.rbp = 0;
            state.general.rbx = 0;
            change(id, state);
        })
    }

    /// Also returns whether the vCPUs share one clock.
    fn restore(saved: &Saved, advance: Duration) -> (Self, ClockStatus) {
        Self::restore_slowly(saved, advance, Duration::ZERO)
    }

    /// With a pause after the clocks are set.
    fn restore_slowly(saved: &Saved, advance: Duration, pause: Duration) -> (Self, ClockStatus) {
        let vm = new_vm(saved.vcpus.len() as u32, Some(saved.clocks.tsc_khz));
        vm.write_ram(0, &saved.ram).unwrap();
        let (power, devices, editor) = attach(&vm);
        let new = vm.create_vcpus_to_restore().unwrap();
        let prepared = new.prepare(saved.vcpus.clone()).unwrap();
        let timed = prepared.set_clocks(&saved.clocks, advance);
        let timed = timed.unwrap();
        let status = timed.clock_status();
        std::thread::sleep(pause);
        let vcpus = timed.finish().unwrap().vcpus;
        let guest = Self {
            page_delays: vec![0.0; vcpus.len()],
            vcpus,
            vm,
            _power: power,
            devices,
            _editor: editor,
        };
        (guest, status)
    }

    /// Reads the clocks, waits, and reads the rest.
    fn save(&self, wait: Duration) -> Saved {
        let (clocks, moment) = clocks(&self.vm, &self.vcpus);
        std::thread::sleep(wait);
        let states = self.vcpus.iter().map(|v| v.state_since(&moment).unwrap());
        let vcpus = states.map(StateAtClocks::into_state).collect();
        let mut ram = vec![0; RAM_SIZE as usize];
        self.vm.read_ram(0, &mut ram).unwrap();
        Saved { clocks, vcpus, ram }
    }

    /// Runs one vCPU until it stops itself.
    fn run(&mut self, vcpu: usize) {
        assert!(self.run_for(vcpu, TIMEOUT), "the guest does not stop");
    }

    /// Runs one vCPU until it stops itself or the time is over. Returns whether it has stopped
    /// itself.
    fn run_for(&mut self, vcpu: usize, time: Duration) -> bool {
        let vcpu = &mut self.vcpus[vcpu];
        let stop = vcpu.stop_handle();
        let bus = GuestBus {
            devices: self.devices.clone(),
            stop: stop.clone(),
            stopped_itself: Cell::new(false),
        };
        let control = Control::new(DeviceBus::new(AddressMap::new([]).unwrap()).1).0;
        let (ended, end) = mpsc::channel::<()>();
        let result = std::thread::scope(|s| {
            s.spawn(|| {
                if end.recv_timeout(time) == Err(mpsc::RecvTimeoutError::Timeout) {
                    stop.request();
                }
                // Nothing may request a stop after this.
                drop(end);
            });
            let result = vcpu.run(&bus, &control);
            drop(ended);
            result
        });
        assert_eq!(result.unwrap_or_else(|e| panic!("{e}")), Stop::Requested);
        stop.withdraw();
        bus.stopped_itself.get()
    }

    /// Lets all vCPUs look at the clocks, one after the other. `last` is what they saw before.
    fn look(&mut self, last: Option<&[Seen]>) -> Vec<Seen> {
        let mut last_ticks = last.map_or(0, |last| last.last().unwrap().pm_ticks);
        let vcpus = 0..self.vcpus.len();
        let khz = f64::from(self.vm.tsc_frequency().unwrap().guest_khz());
        let read_ram = |vm: &Vm| {
            let mut ram = vec![0; RAM_SIZE as usize];
            vm.read_ram(0, &mut ram).unwrap();
            ram
        };
        let look = |vcpu| {
            let page = CLOCKS + 64 * vcpu as u64;
            let version = u64_at(&read_ram(&self.vm), page) as u32;
            let before = clocks(&self.vm, &self.vcpus).0.tsc[vcpu];
            self.run(vcpu);
            let after = clocks(&self.vm, &self.vcpus).0.tsc[vcpu];
            let ram = read_ram(&self.vm);
            let times = TIMES + 64 * vcpu as u64;
            let tsc = [u64_at(&ram, times), u64_at(&ram, times + 16)];
            if u64_at(&ram, page) as u32 != version {
                let cycles = match u64_at(&ram, page + 8) {
                    // From the common clock, which KVM reads at one moment.
                    read if read < before => 0,
                    read if read <= tsc[0] => tsc[0] - read,
                    // KVM has written the page again after the guest has read its TSC.
                    read => after - read,
                };
                self.page_delays[vcpu] = cycles as f64 * 1e6 / khz;
            }
            // The timer cannot wrap around between two looks.
            let ticks = u64_at(&ram, times + 8) as u32;
            last_ticks += u64::from(ticks.wrapping_sub(last_ticks as u32));
            Seen {
                tsc,
                pm_ticks: last_ticks,
                kvmclock: kvmclock(&ram, page, tsc[0]),
                kvmclock_delay: self.page_delays[vcpu],
            }
        };
        vcpus.map(look).collect()
    }
}

fn attach(vm: &Vm) -> (Arc<PowerManagement>, DeviceBus, BusEditor) {
    let (devices, mut editor) = DeviceBus::new(vm.address_map().clone());
    let power = PowerManagement::attach(vm.interrupts(), &mut editor).unwrap();
    (power, devices, editor)
}

fn assert_common(status: ClockStatus) {
    assert_eq!(status, COMMON, "is the clocksource of this host the TSC?");
}

fn vcpu_clocks(vcpus: &[Vcpu]) -> Vec<VcpuClock> {
    vcpus.iter().map(|v| v.clock().unwrap()).collect()
}

fn clocks(vm: &Vm, vcpus: &[Vcpu]) -> (ClockState, ClockMoment) {
    read_clocks(vm, || vcpu_clocks(vcpus))
}

/// Calculates kvmclock like a guest, as the documentation of KVM says.
///
/// Without a common clock, KVM writes the page again whenever the vCPU has moved to another
/// CPU. This can happen after the guest has read the TSC, so the time can also go back.
fn kvmclock(ram: &[u8], page: u64, tsc: u64) -> u64 {
    let version = u64_at(ram, page) as u32;
    assert!(version != 0 && version.is_multiple_of(2), "{version}");
    let cycles = i128::from(tsc) - i128::from(u64_at(ram, page + 8));
    let nanoseconds = time_on_page(ram, page, cycles);
    u64_at(ram, page + 16).wrapping_add_signed(nanoseconds as i64)
}

/// How much time the guest sees on kvmclock in these cycles of its TSC, in nanoseconds.
fn time_on_page(ram: &[u8], page: u64, cycles: i128) -> i128 {
    let multiplier = u64_at(ram, page + 24) as u32;
    let shift = ram[page as usize + 28].cast_signed();
    let cycles = if shift < 0 {
        cycles >> -shift
    } else {
        cycles << shift
    };
    (cycles * i128::from(multiplier)) >> 32
}

/// There is no PIT and no device at this port. Linux measures the TSC with channel 2 of the
/// PIT, and waits until the port says that the delay is over. It would wait forever if the
/// bit stayed 0 (S-T6).
#[test]
fn port_0x61_says_that_the_delay_of_the_pit_is_over() {
    const PORT: u16 = 0x61;
    const OUTPUT_OF_CHANNEL_2: u8 = 1 << 5;
    const GATE: u8 = 1 << 0;
    const SPEAKER: u8 = 1 << 1;
    let mut guest = Remote::new(1);
    assert_ne!(guest.in8(PORT) & OUTPUT_OF_CHANNEL_2, 0);
    // As Linux does it: the gate is open, the speaker is off, and channel 2 counts once.
    let value = guest.in8(PORT) & !SPEAKER | GATE;
    guest.out8(PORT, value);
    for (port, value) in [(0x43, 0xb0), (0x42, 0xff), (0x42, 0xff)] {
        guest.out8(port, value);
    }
    assert_ne!(guest.in8(PORT) & OUTPUT_OF_CHANNEL_2, 0);
    // With the gate closed, too.
    guest.out8(PORT, 0);
    assert_ne!(guest.in8(PORT) & OUTPUT_OF_CHANNEL_2, 0);
}

/// The possible difference between the power management timer and the TSC, in nanoseconds.
#[derive(Debug, Clone, Copy)]
struct Difference {
    min: f64,
    max: f64,
}

/// Compares the clocks of a guest over many moves. All differences are to the first look.
struct Comparison {
    khz: f64,
    first: Vec<Seen>,
    last: Vec<Seen>,
    timer: Difference,
    /// The largest change of kvmclock against the TSC, over all and in one move.
    kvmclock: f64,
    kvmclock_in_one_move: f64,
    /// For each move, the largest change, and by how much one is larger than
    /// [`Seen::kvmclock_delay`] explains.
    moves: Vec<[f64; 2]>,
}

impl Comparison {
    fn new(khz: u32, first: Vec<Seen>) -> Self {
        let mut this = Self {
            khz: khz.into(),
            last: first.clone(),
            first,
            timer: Difference {
                min: f64::NEG_INFINITY,
                max: f64::INFINITY,
            },
            kvmclock: 0.0,
            kvmclock_in_one_move: 0.0,
            moves: Vec::new(),
        };
        for vcpu in 0..this.first.len() {
            this.narrow_timer(this.first[vcpu]);
        }
        this
    }

    fn nanoseconds(&self, cycles: u64) -> f64 {
        cycles as f64 * 1e6 / self.khz
    }

    /// The timer was read at some moment between the two values of the TSC.
    fn narrow_timer(&mut self, seen: Seen) {
        let tick = 1e9 / 3_579_545.0;
        let [before, after] = seen.tsc.map(|t| self.nanoseconds(t - self.first[0].tsc[0]));
        let time = seen.pm_ticks as f64 * tick;
        self.timer.min = self.timer.min.max(time - after);
        self.timer.max = self.timer.max.min(time + tick - before);
    }

    /// How far the values of the timer contradict each other, in nanoseconds.
    fn timer_change(&self) -> f64 {
        (self.timer.min - self.timer.max).max(0.0)
    }

    /// The vCPUs must not see any clock go back, not even against another vCPU if they share
    /// one.
    fn add(&mut self, seen: Vec<Seen>, share: bool) {
        let (mut largest, mut unexplained) = (0f64, 0f64);
        for (vcpu, now) in seen.iter().enumerate() {
            let before = match share {
                true if vcpu > 0 => seen[vcpu - 1],
                true => *self.last.last().unwrap(),
                false => self.last[vcpu],
            };
            assert!(now.tsc[0] > before.tsc[1], "{now:?} after {before:?}");
            assert!(now.tsc[1] > now.tsc[0]);
            let delay = if share { 0.0 } else { before.kvmclock_delay };
            let kvmclock = now.kvmclock as f64 + delay;
            assert!(
                kvmclock > before.kvmclock as f64,
                "{now:?} after {before:?}"
            );
            assert!(now.pm_ticks >= before.pm_ticks);
            let change = |from: Seen| {
                let time = now.kvmclock.wrapping_sub(from.kvmclock).cast_signed() as f64;
                time - self.nanoseconds(now.tsc[0] - from.tsc[0])
            };
            let last = self.last[vcpu];
            let (all, one) = (change(self.first[vcpu]), change(last));
            self.kvmclock = self.kvmclock.max(all.abs());
            self.kvmclock_in_one_move = self.kvmclock_in_one_move.max(one.abs());
            let [old, new] = [last, *now].map(|seen| seen.kvmclock_delay);
            largest = largest.max(one.abs());
            unexplained = unexplained.max(one - new).max(-one - old);
            if share {
                self.narrow_timer(*now);
            }
        }
        self.last = seen;
        self.moves.push([largest, unexplained]);
    }
}

/// How far the clocks of a guest may drift apart in this time. The kernel knows the frequency
/// of the TSC in whole kHz, so its other clocks differ from the TSC by a part of 1 ppm.
fn drift(nanoseconds: f64) -> f64 {
    1_000.0 + nanoseconds / 1e6
}

/// The power management timer against the TSC of the first vCPU, in nanoseconds.
fn timer_against_tsc(clocks: &ClockState) -> f64 {
    clocks.pm_timer as f64 - clocks.tsc[0] as f64 * 1e6 / f64::from(clocks.tsc_khz)
}

/// Moves a guest with four vCPUs from VM to VM.
fn move_often(moves: u32, wait: Duration) {
    let mut guest = Guest::that_looks(4, None, |_, _| {});
    let khz = guest.vm.tsc_frequency().unwrap().guest_khz();
    guest.look(None);
    let mut comparison = Comparison::new(khz, guest.look(None));
    let first = clocks(&guest.vm, &guest.vcpus).0;
    let mut timer = 0f64;
    for _ in 0..moves {
        let saved = guest.save(wait);
        assert!(saved.clocks.was_common, "{:?}", saved.clocks);
        assert!(saved.clocks.error < 10_000);
        let change = timer_against_tsc(&saved.clocks) - timer_against_tsc(&first);
        timer = timer.max(change.abs());
        drop(guest);
        let before = Instant::now();
        let (restored, status) = Guest::restore(&saved, Duration::ZERO);
        assert_common(status);
        guest = restored;
        let seen = guest.look(Some(&comparison.last));
        // The time between the two VMs does not count.
        let passed = comparison.nanoseconds(seen[0].tsc[0] - saved.clocks.tsc[0]);
        let limit = before.elapsed().as_nanos() as f64;
        assert!(passed < limit * 1.001, "{passed} ns in {limit} ns");
        comparison.add(seen, true);
        // It also holds after the vCPUs have run.
        let status = guest.vm.clock_status(&vcpu_clocks(&guest.vcpus));
        assert_common(status.unwrap());
    }
    let time = comparison.nanoseconds(comparison.last[0].tsc[0] - comparison.first[0].tsc[0]);
    println!(
        "{moves} moves, {time} ns: kvmclock {} ns, in one move {} ns; timer {timer} ns, as the \
         guest sees it {:?}",
        comparison.kvmclock, comparison.kvmclock_in_one_move, comparison.timer,
    );
    assert!(comparison.kvmclock_in_one_move < 100.0);
    assert!(comparison.kvmclock < drift(time));
    assert!(timer < drift(time));
    assert!(comparison.timer_change() < drift(time));
}

#[test]
fn the_clocks_of_a_moved_guest_stay_together() {
    move_often(50, Duration::ZERO);
}

#[test]
#[ignore = "takes a minute"]
fn the_clocks_of_a_moved_guest_stay_together_long() {
    move_often(1000, Duration::ZERO);
}

/// The devices are stopped between the clocks and the vCPUs, which can take long.
#[test]
fn the_time_between_the_clocks_and_the_vcpus_does_not_matter() {
    move_often(2, Duration::from_secs(5));
}

const HOUR: Duration = Duration::from_secs(3600);
const MONTH: Duration = Duration::from_secs(30 * 24 * 3600);

/// How much further each of the other clocks went than kvmclock, in nanoseconds: the TSC of each
/// vCPU, and the power management timer.
fn differences(saved: &ClockState, now: &ClockState) -> Vec<i64> {
    let passed = i128::from(now.kvmclock - saved.kvmclock);
    let tsc = now.tsc.iter().zip(&saved.tsc).map(|(now, then)| {
        // The guest can make the TSC wrap around.
        let cycles = i128::from(now.wrapping_sub(*then));
        cycles * 1_000_000 / i128::from(saved.tsc_khz)
    });
    let timer = i128::from(now.pm_timer - saved.pm_timer);
    let all = tsc.chain([timer]);
    all.map(|time| (time - passed) as i64).collect()
}

/// Compares the clocks after a restore with this advance. kvmclock is advanced as on the page of the
/// guest, which has no exact frequency (S-T3).
///
/// The restore reads the clocks too, and does not tell the error. It is small unless the host
/// interrupts the reading, which does not happen every time.
fn advance_clocks(advance: Duration, change: impl Fn(u32, &mut VcpuState)) {
    let mut attempts = 0..5;
    assert!(
        attempts.any(|_| clocks_stay_together(advance, &change)),
        "always too far apart"
    );
}

/// Restores a guest with this advance, and compares all clocks with each other. The guest does it
/// too, for the clocks that it can read. Returns whether they are as close as after a restore that
/// nothing interrupts.
fn clocks_stay_together(advance: Duration, change: impl Fn(u32, &mut VcpuState)) -> bool {
    /// More than this, in nanoseconds, is an error in any case, because the restore reads again.
    const READING: u64 = 10_000;
    /// The clocks can be this far apart, besides the errors of the two readings. Each clock is
    /// rounded down to a nanosecond or a cycle a few times.
    const ROUNDING: u64 = 20;
    let mut guest = Guest::that_looks(3, None, change);
    guest.look(None);
    let before = guest.look(None);
    let saved = guest.save(Duration::ZERO);
    drop(guest);
    let start = Instant::now();
    let (mut guest, _) = Guest::restore(&saved, advance);
    let now = clocks(&guest.vm, &guest.vcpus).0;
    let longest = start.elapsed();

    let cycles = advance.as_nanos() * u128::from(saved.clocks.host_khz) / 1_000_000;
    let on_page = time_on_page(&saved.ram, CLOCKS, cycles.cast_signed());
    // At most 1 of 2^31, because only the multiplier on the page is rounded.
    let slower = advance.as_nanos().cast_signed() - on_page;
    assert!(
        (0..=(advance.as_nanos() >> 31).cast_signed() + 2).contains(&slower),
        "{slower}"
    );
    let passed = now.kvmclock - saved.clocks.kvmclock;
    let passed = Duration::from_nanos(passed + slower as u64);
    // The clock of the host that limits this can be a little slower.
    let more = passed.checked_sub(advance).expect("not less");
    assert!(more <= longest + longest / 1000 + Duration::from_micros(10));
    let limit = saved.clocks.error + now.error + ROUNDING + drift(more.as_nanos() as f64) as u64;
    let host = differences(&saved.clocks, &now);
    let host: Vec<_> = host.iter().map(|d| d - slower as i64).collect();
    println!("{advance:?}: {host:?} ns, limit {limit} ns");
    let most = host.iter().map(|d| d.unsigned_abs()).max().unwrap();
    assert!(most < limit + READING, "{host:?}");
    if most >= limit {
        return false;
    }

    // As the guest sees it. The timer wraps around every 20 minutes.
    let after = guest.look(Some(&before));
    let khz = i128::from(saved.clocks.tsc_khz);
    for (vcpu, (before, after)) in before.iter().zip(&after).enumerate() {
        let time = |from: u64, to: u64| i128::from(to - from) * 1_000_000 / khz;
        let kvmclock = i128::from(after.kvmclock - before.kvmclock) + slower;
        assert!(kvmclock > advance.as_nanos() as i128);
        let delay = match saved.clocks.was_common {
            true => 0,
            false => (before.kvmclock_delay + after.kvmclock_delay) as u64,
        };
        let difference = kvmclock - time(before.tsc[0], after.tsc[0]);
        let real = kvmclock - advance.as_nanos() as i128;
        let limit = i128::from(delay + ROUNDING) + drift(real as f64) as i128;
        println!("vCPU {vcpu}: kvmclock {difference} ns, limit {limit} ns");
        assert!(difference.abs() < limit, "{difference} ns");

        // Each reading of the timer is between the two of the TSC.
        let ticks = |time: i128| time * 3_579_545 / 1_000_000_000;
        let least = ticks(time(before.tsc[1], after.tsc[0]));
        let most = ticks(time(before.tsc[0], after.tsc[1]));
        let ticks = (after.pm_ticks as u32).wrapping_sub(before.pm_ticks as u32);
        // How far it is after the least possible value.
        let slack = ticks.wrapping_sub(least as u32).cast_signed();
        let tolerance = ticks_of(limit);
        assert!(
            (-tolerance..=(most - least) + tolerance).contains(&i128::from(slack)),
            "{slack} ticks more than {least}, at most {most}"
        );
    }
    true
}

/// Of the power management timer. One tick is lost by rounding.
fn ticks_of(nanoseconds: i128) -> i128 {
    nanoseconds * 3_579_545 / 1_000_000_000 + 2
}

#[test]
fn all_clocks_are_advanced_by_the_same_time() {
    for advance in [Duration::ZERO, Duration::from_secs(1), HOUR, MONTH] {
        advance_clocks(advance, |_, _| {});
    }
}

/// Restores a guest again and again with this advance, and compares the page of each vCPU before and
/// after: for the same TSC, both have to give the same time. The pages of the last restore are also
/// compared with those before the first one.
///
/// Before each save, the guest seems to have run for `age` more. The page of a scaled guest and the
/// kvmclock of KVM drift apart while the guest runs (S-T3).
fn compare_pages(khz: u32, age: Duration, advance: Duration, restores: i64) {
    /// For one restore, in nanoseconds.
    const LIMIT: i64 = 10;
    /// For each of many, because each rounds down a few times.
    const ROUNDING: i64 = 3;
    // KVM writes the pages again when the second vCPU runs for the first time. The first one gets its
    // new page when it runs again. Without that, it has one from before.
    let look = |guest: &mut Guest| {
        guest.look(None);
        guest.run(0);
    };
    let mut guest = Guest::that_looks(2, Some(khz), |_, _| {});
    look(&mut guest);
    let mut all = [0; 2];
    let mut worst = 0;
    for _ in 0..restores {
        let mut saved = guest.save(Duration::ZERO);
        let scaled = saved.clocks.tsc_was_scaled;
        drop(guest);
        seem_to_run(&mut saved.clocks, age);
        let (restored, status) = Guest::restore(&saved, advance);
        assert_common(status);
        guest = restored;
        look(&mut guest);
        let after = guest.save(Duration::ZERO);
        assert!(saved.clocks.was_common && after.clocks.was_common);
        for vcpu in 0..2 {
            let page = CLOCKS + 64 * vcpu as u64;
            let before = |tsc| kvmclock(&saved.ram, page, tsc) as i64;
            let tsc = u64_at(&after.ram, page + 8);
            let mut change = kvmclock(&after.ram, page, tsc) as i64 - before(tsc);
            let apart = saved.clocks.kvmclock as i64 - before(saved.clocks.tsc[vcpu]);
            if scaled {
                // KVM wrote the page again only when the vCPU ran.
                let advanced = advance.as_nanos() as i128 * i128::from(khz) / 1_000_000;
                let cycles = i128::from(tsc - saved.clocks.tsc[vcpu]) - advanced;
                let more =
                    time_on_page(&saved.ram, page, cycles) - cycles * 1_000_000 / i128::from(khz);
                change += more as i64;
            } else {
                assert!(apart.abs() <= LIMIT, "{khz} kHz: {apart} ns");
            }
            assert!(change.abs() <= LIMIT, "{khz} kHz, {advance:?}: {change} ns");
            worst = worst.max(change.abs());
            all[vcpu] += change;
        }
    }
    println!(
        "{khz} kHz, {age:?}, {advance:?}: at most {worst} ns, in {restores} restores {all:?} ns"
    );
    let limit = LIMIT + ROUNDING * restores;
    assert!(
        all.iter().all(|all| all.abs() <= limit),
        "{khz} kHz: {all:?} ns"
    );
}

/// As if the guest had run for this long after KVM wrote its pages.
fn seem_to_run(clocks: &mut ClockState, time: Duration) {
    let time = time.as_nanos() as u64;
    let cycles = |khz: u32| u128::from(time) * u128::from(khz) / 1_000_000;
    let khz = if clocks.tsc_was_scaled {
        clocks.tsc_khz
    } else {
        clocks.host_khz
    };
    for tsc in &mut clocks.tsc {
        *tsc += cycles(khz) as u64;
    }
    clocks.pm_timer += time;
    // KVM itself counts the cycles of the host with a multiplier of 32 bits that is rounded down.
    let mut dividend = 1_000_000_000u128 << 32;
    let mut bits = 32;
    let hz = u128::from(clocks.host_khz) * 1000;
    while dividend / hz < 1 << 31 {
        dividend *= 2;
        bits += 1;
    }
    clocks.kvmclock += ((cycles(clocks.host_khz) * (dividend / hz)) >> bits) as u64;
}

/// Without a common clock, a page is right only for the moment when KVM wrote it. That is no error of
/// TiVisor only if the host does not use the TSC.
fn has_common_clock() -> bool {
    let name = "/sys/devices/system/clocksource/clocksource0/current_clocksource";
    let source = std::fs::read_to_string(name).unwrap();
    let is_tsc = source.trim() == "tsc";
    if !is_tsc {
        println!("NOT TESTED, the clock source of this host is {source}");
    }
    is_tsc
}

/// The frequencies that this host can give to a guest, with and without scaling. For some, KVM can
/// calculate the frequency of the page exactly.
fn possible_frequencies() -> (u32, Vec<u32>) {
    let host = new_vm(1, None).tsc_frequency().unwrap().host_khz();
    let near = [host, host + 300, host - 700];
    let other = [
        host * 2,
        host / 2,
        host / 10 * 9,
        host / 10 * 11,
        2_000_000,
        2_900_000,
    ];
    let can = |khz: &u32| match builder(1).set_tsc_khz(*khz) {
        Ok(_) => true,
        Err(ClockError::NoScaling { .. }) => {
            println!("NOT TESTED with {khz} kHz, this host cannot scale the TSC to it");
            false
        }
        Err(e) => panic!("{e}"),
    };
    (host, near.into_iter().chain(other).filter(can).collect())
}

/// Otherwise the time of the guest makes a step at the restore, and can go back.
#[test]
fn a_guest_reads_the_same_kvmclock_for_the_same_tsc_after_a_restore() {
    if !has_common_clock() {
        return;
    }
    let (_, frequencies) = possible_frequencies();
    for khz in frequencies {
        for advance in [Duration::ZERO, Duration::from_secs(600), MONTH] {
            compare_pages(khz, Duration::ZERO, advance, 3);
        }
        for age in [HOUR, 12 * MONTH] {
            for advance in [Duration::ZERO, Duration::from_secs(600)] {
                compare_pages(khz, age, advance, 3);
            }
        }
    }
}

/// Restores do not add a difference of their own, however many there are.
#[test]
fn the_kvmclock_page_stays_the_same_over_many_restores() {
    if !has_common_clock() {
        return;
    }
    let (host, frequencies) = possible_frequencies();
    for khz in frequencies
        .into_iter()
        .filter(|khz| [host, 2_900_000].contains(khz))
    {
        compare_pages(khz, HOUR * 24, Duration::from_secs(600), 100);
    }
}

#[test]
#[ignore = "takes a minute"]
fn a_guest_reads_the_same_kvmclock_for_the_same_tsc_with_many_frequencies_long() {
    let (host, frequencies) = possible_frequencies();
    // Far enough from the host to need scaling.
    if !has_common_clock() || !frequencies.contains(&(host / 10 * 9)) {
        return;
    }
    for khz in (0..300u32).map(|n| 1_000_000 + n * 20_011) {
        // KVM would ignore the difference on other hosts, or refuse it.
        if khz.abs_diff(host) > host / 1000 {
            compare_pages(khz, MONTH, MONTH, 1);
        }
    }
}

/// KVM writes all pages again when a vCPU runs for the first time. That can be long after a restore, if the
/// vCPU is halted or offline, and then the time of the others would go back by as much as their pages
/// were ahead. TiVisor prevents it with something that the documentation of KVM does not promise, so
/// this also finds a kernel for which it is not enough.
#[test]
fn a_vcpu_that_runs_late_does_not_move_the_clock() {
    /// As for one restore.
    const LIMIT: i64 = 10;
    /// Without the prevention, 1 of 2,899,999 of this, which is 690 ns.
    const LATE: Duration = Duration::from_secs(2);
    /// Without scaling, the restore does not prevent it, and the step depends on the host (S-T3).
    const KHZ: u32 = 2_900_000;
    if !has_common_clock() || !possible_frequencies().1.contains(&KHZ) {
        return;
    }
    // The last one does not run at all before the save.
    let mut guest = Guest::that_looks(3, Some(KHZ), |_, _| {});
    (0..2).for_each(|vcpu| guest.run(vcpu));
    for _ in 0..2 {
        let saved = guest.save(Duration::ZERO);
        guest = Guest::restore(&saved, Duration::ZERO).0;
        guest.run(0);
        let ram = |guest: &Guest| {
            let mut ram = vec![0; RAM_SIZE as usize];
            guest.vm.read_ram(0, &mut ram).unwrap();
            ram
        };
        let before = ram(&guest);
        for late in [1, 2] {
            std::thread::sleep(LATE);
            guest.run(late);
            guest.run(0);
            let after = ram(&guest);
            let tsc = u64_at(&after, TIMES);
            let times = [&before, &after].map(|ram| kvmclock(ram, CLOCKS, tsc));
            let change = times[1].cast_signed() - times[0].cast_signed();
            println!("vCPU {late}: {change} ns");
            assert!(change.abs() <= LIMIT, "vCPU {late}: {change} ns");
        }
    }
}

/// Whatever a guest writes to its page or its MSR, the other clocks and the timer go on as without that,
/// and kvmclock only changes by as much as the page of any guest can be ahead.
#[test]
fn what_a_guest_writes_to_its_page_changes_only_its_kvmclock() {
    const KHZ: u32 = 2_900_000;
    const STEP: u64 = 16;
    const LENGTH: u64 = 60_000_000_000;
    const DAY: u64 = 24 * 3600 * 1_000_000_000;
    /// The most for a day: 1 of 2,899,999.
    const MOST: i64 = (DAY / 2_899_999) as i64;
    /// For the time between the reads of the timer and of the clocks.
    const TOLERANCE: i64 = 1_000_000;
    if !has_common_clock() || !possible_frequencies().1.contains(&KHZ) {
        return;
    }
    let mut guest = Guest::start(1, Some(KHZ), use_timer(), |_, state| {
        state.general.rdi = TIMER_VECTOR.into();
        state.general.rsi = LENGTH / STEP;
    });
    guest.run(0);
    let mut saved = guest.save(Duration::ZERO);
    drop(guest);
    seem_to_run(&mut saved.clocks, Duration::from_nanos(DAY));
    let clocks = &saved.clocks;
    let page = |tsc: u64, time: u64, multiplier: u32| {
        let mut page = [0; 32];
        page[0] = 2;
        page[8..16].copy_from_slice(&tsc.to_le_bytes());
        page[16..24].copy_from_slice(&time.to_le_bytes());
        page[24..28].copy_from_slice(&multiplier.to_le_bytes());
        page[28] = -1i8 as u8;
        page[29] = 1;
        page
    };
    // KVM writes this for 2,899,999 kHz (`clock/tests.rs`).
    const MULTIPLIER: u32 = 2_962_047_432;
    let (tsc, kvmclock) = (clocks.tsc[0], clocks.kvmclock);
    let (on, most) = (CLOCKS | 1, MOST as u64);
    for (name, msr, page, ahead) in [
        ("no page", 0, [0; 32], 0),
        (
            "the latest time",
            on,
            page(tsc, kvmclock + most, MULTIPLIER),
            MOST,
        ),
        (
            "much later",
            on,
            page(tsc, kvmclock + 2 * most, MULTIPLIER),
            0,
        ),
        ("the largest time", on, page(tsc, u64::MAX, MULTIPLIER), 0),
        ("earlier", on, page(tsc, kvmclock / 2, MULTIPLIER), 0),
        ("another rate", on, page(tsc, kvmclock + most, u32::MAX), 0),
        (
            "a later TSC",
            on,
            page(tsc + 1, kvmclock + most, MULTIPLIER),
            0,
        ),
        ("all bits", on, [0xff; 32], 0),
        ("the end of the RAM", (RAM_SIZE - 32) | 1, [0xff; 32], 0),
    ] {
        let mut changed = saved.clone();
        let state = &mut changed.vcpus[0];
        let at = state.msrs.iter_mut().find(|m| m.index == MSR_KVMCLOCK);
        at.expect("KVM has kvmclock").value = msr;
        changed.ram[CLOCKS as usize..][..32].copy_from_slice(&page);
        let restore = |advance: u64| {
            let (guest, status) = Guest::restore(&changed, Duration::from_nanos(advance));
            assert_common(status);
            let now = guest.save(Duration::ZERO);
            let passed = (now.clocks.pm_timer - clocks.pm_timer) as i64;
            assert!(passed >= advance as i64, "{name}");
            let cycles = i128::from(now.clocks.tsc[0] - tsc);
            let by_tsc = (cycles * 1_000_000 / i128::from(KHZ)) as i64;
            assert!(
                (by_tsc - passed).abs() < 10_000,
                "{name}: {by_tsc} {passed}"
            );
            let left = |saved: &Saved| i64::from(saved.vcpus[0].lapic.timer().remaining);
            let by_timer = (left(&saved) - left(&now)) * STEP as i64;
            // The advance itself is converted with the rate of the page (S-T3).
            let on_page = (advance / 2_899_999) as i64;
            let more = (now.clocks.kvmclock - kvmclock) as i64 - passed - on_page;
            println!("{name}, {advance} ns: kvmclock {more} ns ahead");
            assert!((more - ahead).abs() < 10_000, "{name}: {more} ns");
            (by_timer - passed).abs()
        };
        for advance in [0, 5_000_000_000] {
            // The host can interrupt the restore before it writes the timer, but not every time.
            let is_exact = (0..10).any(|_| restore(advance) < TOLERANCE);
            assert!(is_exact, "{name}, {advance} ns: the timer is never right");
        }
    }
}

/// The guest has given its vCPUs different TSCs. The differences stay.
#[test]
fn different_clocks_are_advanced_by_the_same_time() {
    for advance in [HOUR, MONTH] {
        advance_clocks(advance, |id, state| {
            state.general.rbx = 1;
            state.general.rbp = 1_000_000 * u64::from(id);
        });
    }
}

/// The guest can cause both. Neither may prevent a save.
#[test]
fn guests_without_a_common_clock_can_be_moved() {
    /// For the median of the changes, in nanoseconds. Interruptions are rare, so they do not
    /// change it, but an error in every move does.
    const USUAL: f64 = 2_000.0;
    /// Between the TSCs of the two vCPUs.
    const DISTANCE: u64 = 1_000_000;
    // Both let KVM write the page just before the guest reads its TSC, in every run. After a
    // restore, the first instructions of the guest are slow.
    fn different_tsc(id: u32, state: &mut VcpuState) {
        state.general.rbx = 1;
        state.general.rbp = DISTANCE * u64::from(id);
    }
    fn old_kvmclock(id: u32, state: &mut VcpuState) {
        state.general.rbx = 1;
        if id == 0 {
            state.general.rsi = MSR_KVMCLOCK_OLD.into();
        }
    }
    let changes = [
        (different_tsc as fn(_, &mut _), DISTANCE),
        (old_kvmclock, 0),
    ];
    for (change, distance) in changes {
        let mut guest = Guest::that_looks(2, None, change);
        let khz = guest.vm.tsc_frequency().unwrap().guest_khz();
        guest.look(None);
        let mut comparison = Comparison::new(khz, guest.look(None));
        for _ in 0..50 {
            let status = guest.vm.clock_status(&vcpu_clocks(&guest.vcpus)).unwrap();
            assert!(!status.is_common());
            assert_eq!(status.same_tsc_offset, distance == 0);
            let saved = guest.save(Duration::ZERO);
            assert!(!saved.clocks.was_common);
            assert!(saved.clocks.error < 10_000);
            let tsc = &saved.clocks.tsc;
            // Exactly, however often the guest is moved.
            assert_eq!(tsc[1] - tsc[0], distance);
            drop(guest);
            let (restored, status) = Guest::restore(&saved, Duration::ZERO);
            assert_eq!(status.kvm_has_one_clock, distance == 0);
            assert_eq!(status.is_common(), distance == 0);
            guest = restored;
            let last = comparison.last.clone();
            comparison.add(guest.look(Some(&last)), false);
            let time = comparison.nanoseconds(comparison.last[0].tsc[0] - last[0].tsc[0]);
            let error = saved.clocks.error as f64;
            let [_, unexplained] = *comparison.moves.last().unwrap();
            assert!(
                unexplained < error + drift(time),
                "{unexplained} ns with an error of {error} ns, {last:?} {:?}",
                comparison.last
            );
        }
        let mut changes: Vec<_> = comparison.moves.iter().map(|[change, _]| *change).collect();
        changes.sort_by(f64::total_cmp);
        let usual = changes[changes.len() / 2];
        println!(
            "kvmclock in one move: usually {usual} ns, up to {} ns, in all {} ns",
            comparison.kvmclock_in_one_move, comparison.kvmclock
        );
        assert!(usual < USUAL, "{changes:?}");
    }
}

/// How a LAPIC timer is moved to another VM.
#[derive(Debug, Clone, Copy)]
struct TimerMove {
    mode: TimerMode,
    length: Duration,
    /// Between the clocks and the rest of the state.
    wait: Duration,
    /// Between the setting of the clocks and of the timer.
    pause: Duration,
    /// The time that the guest misses.
    advance: Duration,
    /// Whether the timer has ended just before the save, and its interrupt has not come.
    is_over: bool,
}

/// Returns when the clocks of the first VM were read and when the interrupts came, after the timer
/// was set.
fn move_timer(case: TimerMove) -> (Duration, Vec<Duration>) {
    const STEP: u64 = 16;
    let (mode, steps) = match case.mode {
        TimerMode::OneShot => (0, case.length.as_nanos() as u64 / STEP),
        TimerMode::Periodic => (1, case.length.as_nanos() as u64 / STEP),
        TimerMode::TscDeadline => {
            let khz = new_vm(1, None).tsc_frequency().unwrap().guest_khz();
            (2, case.length.as_millis() as u64 * u64::from(khz))
        }
    };
    let mode = mode << 17;
    let mut guest = Guest::start(1, None, use_timer(), |_, state| {
        state.general.rdi = u64::from(mode | u32::from(TIMER_VECTOR));
        state.general.rsi = steps;
    });
    guest.run(0);
    let before = guest.vcpus[0].state().unwrap();
    let deadline = before.tsc_deadline;
    let before = before.lapic.timer();
    let mut saved = guest.save(case.wait);
    drop(guest);
    let timer = saved.vcpus[0].lapic.timer();
    if case.mode == TimerMode::TscDeadline {
        // It was not over when the clocks were read.
        assert!(deadline != 0, "{case:?}");
        assert_eq!(saved.vcpus[0].tsc_deadline, deadline);
    } else {
        assert_eq!(timer.initial, steps as u32);
    }
    assert_eq!(timer.mode, before.mode);
    assert!(timer.remaining <= before.remaining);
    if case.is_over {
        saved.vcpus[0].lapic.set_timer_remaining(0);
    }

    let time = |from: u64, to: u64| {
        let nanoseconds = u128::from(to - from) * 1_000_000 / u128::from(saved.clocks.tsc_khz);
        Duration::from_nanos(nanoseconds as u64)
    };
    let saved_at = time(u64_at(&saved.ram, TIMES), saved.clocks.tsc[0]);
    let (mut guest, _) = Guest::restore_slowly(&saved, case.advance, case.pause);
    let periodic = case.mode == TimerMode::Periodic;
    let count = if periodic { 3 } else { 1 };
    let mut interrupts = Vec::new();
    for _ in 0..count {
        guest.run(0);
        let mut times = [0; 16];
        guest.vm.read_ram(TIMES, &mut times).unwrap();
        interrupts.push(time(u64_at(&times, 0), u64_at(&times, 8)));
    }
    if !periodic {
        assert!(!guest.run_for(0, case.length / 2), "another interrupt");
    }
    (saved_at, interrupts)
}

/// Each interrupt must come once and not too early. A busy host can delay it, but not always.
fn check_timer(mode: TimerMode, [length, wait, pause]: [u64; 3]) {
    const LATE: Duration = Duration::from_millis(250);
    let [length, wait, pause] = [length, wait, pause].map(Duration::from_millis);
    let case = TimerMove {
        mode,
        length,
        wait,
        pause,
        advance: Duration::ZERO,
        is_over: false,
    };
    for _ in 0..5 {
        let (_, interrupts) = move_timer(case);
        println!("{case:?}: {interrupts:?}");
        let mut in_time = true;
        for (time, round) in interrupts.iter().zip(1..) {
            // The clock of the timer may be 500 ppm slower than the TSC while NTP corrects it.
            let due = length * round;
            assert!(*time > due * 9_995 / 10_000, "{case:?}: {interrupts:?}");
            // It cannot come before the vCPU runs.
            in_time &= *time < due.max(pause) + LATE;
        }
        if in_time {
            return;
        }
    }
    panic!("{case:?}: always too late");
}

#[test]
fn a_one_shot_timer_ends_in_time() {
    check_timer(TimerMode::OneShot, [1000, 500, 0]);
}

#[test]
fn a_periodic_timer_ends_in_time() {
    check_timer(TimerMode::Periodic, [1000, 500, 0]);
}

/// The devices are stopped in between, which can take longer than a period.
#[test]
fn a_timer_that_ends_during_the_save_is_neither_lost_nor_early() {
    check_timer(TimerMode::OneShot, [1000, 2500, 0]);
    check_timer(TimerMode::Periodic, [1000, 2500, 0]);
}

#[test]
fn a_tsc_deadline_ends_in_time() {
    let check = |times| check_timer(TimerMode::TscDeadline, times);
    check([1000, 500, 0]);
    // It passes while the devices are stopped, or while the vCPUs are restored.
    check([1000, 2500, 0]);
    check([1000, 0, 1600]);
}

/// As [`check_timer`], but the time of the guest is advanced. All times are those of the guest, which
/// include this.
fn check_advanced_timer(mode: TimerMode, length: Duration, advance: Duration) {
    check_advanced(TimerMove {
        mode,
        length,
        wait: Duration::ZERO,
        pause: Duration::ZERO,
        advance,
        is_over: false,
    });
}

fn check_advanced(case: TimerMove) {
    const LATE: Duration = Duration::from_millis(250);
    let TimerMove {
        mode,
        length,
        pause,
        advance,
        ..
    } = case;
    for _ in 0..5 {
        let (saved_at, interrupts) = move_timer(case);
        println!("{case:?}: {interrupts:?}");
        // The guest continues at this time, or a little later.
        let start = saved_at + advance + pause;
        let mut due = vec![length];
        if mode == TimerMode::Periodic {
            // The one that was missed comes at once, however many there were. The others come when
            // they would have come without the move.
            let (first, begin) = match case.is_over {
                true => (0, saved_at),
                false => (1, Duration::ZERO),
            };
            let ended = ((start - begin).as_nanos() / length.as_nanos()) as u32;
            let next = ended.max(first);
            due = [next, next + 1, next + 2]
                .map(|round| begin + length * round)
                .to_vec();
        }
        assert_eq!(interrupts.len(), due.len());
        let mut in_time = true;
        for (time, due) in interrupts.iter().zip(due) {
            let due = due.max(start);
            // The clock of the timer may be 500 ppm slower than the TSC while NTP corrects it. That
            // only counts for the time that has really passed.
            let tolerance = (due - start + saved_at + pause) / 2000;
            assert!(
                *time + tolerance >= due,
                "{case:?}: {interrupts:?}, {due:?}"
            );
            in_time &= *time < due + LATE;
        }
        if in_time {
            return;
        }
    }
    panic!("{case:?}: always too late");
}

/// Whether the timer ends after the time that the guest misses or in it, there is one interrupt.
#[test]
fn a_timer_ends_in_time_when_the_clocks_are_advanced() {
    const SECOND: Duration = Duration::from_secs(1);
    let tail = Duration::from_millis(700);
    for mode in [
        TimerMode::OneShot,
        TimerMode::Periodic,
        TimerMode::TscDeadline,
    ] {
        check_advanced_timer(mode, tail, Duration::ZERO);
        check_advanced_timer(mode, SECOND + tail / 2, SECOND);
        // Several periods have ended, so another interrupt for each of them would be seen.
        check_advanced_timer(mode, tail, SECOND * 10);
        for advance in [HOUR, MONTH] {
            check_advanced_timer(mode, tail, advance);
        }
    }
}

/// Compares the time that is left on the timer of each vCPU just after a restore with the right one.
/// Unlike the time of an interrupt, this does not depend on when the host lets the vCPU run.
///
/// Fails if a timer is early by more than about 0.1 ms. The test cannot see less, because it does not
/// know at which moment the timer is read. Returns by how much the last one is late at least, or
/// [`Duration::MAX`] if that is unknown because a period ends while the test reads the timer.
fn how_late_timers_are(mode: TimerMode, lengths: &[Duration], advance: Duration) -> Duration {
    /// In nanoseconds.
    const STEP: u64 = 16;
    let is_periodic = u32::from(mode == TimerMode::Periodic);
    let mut guest = Guest::start(lengths.len() as u32, None, use_timer(), |id, state| {
        state.general.rdi = u64::from(is_periodic << 17 | u32::from(TIMER_VECTOR));
        state.general.rsi = lengths[id as usize].as_nanos() as u64 / STEP;
    });
    for vcpu in 0..lengths.len() {
        guest.run(vcpu);
    }
    let saved = guest.save(Duration::ZERO);
    drop(guest);
    let (guest, _) = Guest::restore(&saved, advance);
    let mut latest = 0;
    for (vcpu, before) in guest.vcpus.iter().zip(&saved.vcpus) {
        let before = before.lapic.timer();
        // How far the clocks are after the save, before and after the timer is read.
        let passed = || clocks(&guest.vm, &guest.vcpus).0.kvmclock - saved.clocks.kvmclock;
        let least = passed();
        let lapic = vcpu.state().unwrap().lapic;
        let most = passed();
        let timer = lapic.timer();
        assert_eq!((timer.mode, timer.initial), (Some(mode), before.initial));

        let [left, period] = [before.remaining, before.initial].map(|n| u64::from(n) * STEP);
        let has_ended = least >= left;
        assert_eq!(has_ended, most >= left, "it ends while the test reads it");
        assert_eq!(lapic.is_requested(TIMER_VECTOR), has_ended);
        // The time until it ends, or until it ends again.
        let until_end = |passed: u64| match has_ended {
            true => period - (passed - left) % period,
            false => left - passed,
        };
        let range = [until_end(most), until_end(least)];
        if range[0] > range[1] {
            return Duration::MAX;
        }
        let now = u64::from(timer.remaining) * STEP;
        println!("vCPU {}: {now} ns left, right is {range:?}", vcpu.id());
        // The count is rounded a few times. The clock of the timer may be 500 ppm slower than the
        // TSC while NTP corrects it, but the time that has really passed is short.
        let tolerance = 3 * STEP + (most - advance.as_nanos() as u64) / 2000;
        assert!(now + tolerance >= range[0], "too early");
        latest = latest.max(now.saturating_sub(range[1]));
    }
    Duration::from_nanos(latest)
}

/// Each vCPU has its own timer, and each of them misses the same time. A TSC deadline is not here,
/// because it has no time that is left.
#[test]
fn every_vcpu_has_the_right_time_left_on_its_timer() {
    /// The host can interrupt the restore while it writes a LAPIC, but not every time. The test
    /// does not find an error that is shorter.
    const LATE: Duration = Duration::from_millis(1);
    // Seconds away from the ends of all timers.
    let advance = Duration::from_secs(20);
    for (mode, lengths) in [
        (TimerMode::OneShot, [40_000, 50_000, 60_000]),
        // One of them has ended once, and one several times.
        (TimerMode::Periodic, [14_000, 60_000, 6400]),
    ] {
        let lengths = lengths.map(Duration::from_millis);
        let is_in_time = |_| how_late_timers_are(mode, &lengths, advance) < LATE;
        assert!((0..5).any(is_in_time), "{mode:?}: always too late");
    }
}

/// It is not known when the last period ended, so the next one begins with the save. The restore
/// does not move it.
#[test]
fn a_period_that_was_over_does_not_begin_again_at_the_restore() {
    let part = Duration::from_millis(400);
    for (pause, advance) in [
        (Duration::ZERO, Duration::ZERO),
        (Duration::ZERO, Duration::from_secs(1) + part),
        (Duration::ZERO, HOUR + part),
        // With many vCPUs, the timer is set long after the clocks.
        (part, Duration::ZERO),
        (part, Duration::from_secs(1)),
    ] {
        check_advanced(TimerMove {
            mode: TimerMode::Periodic,
            length: Duration::from_secs(1),
            wait: Duration::ZERO,
            pause,
            advance,
            is_over: true,
        });
    }
}

/// With many vCPUs, their timers are set long after the clocks.
#[test]
fn the_time_after_the_clocks_are_set_counts_for_the_timer() {
    check_timer(TimerMode::OneShot, [2000, 0, 1000]);
    check_timer(TimerMode::Periodic, [2000, 0, 1000]);
    // It ends in between.
    check_timer(TimerMode::OneShot, [1000, 0, 1600]);
    check_timer(TimerMode::Periodic, [1000, 0, 1600]);
}

/// The guest turns the whole LAPIC off, and the registers of its periodic timer stay.
#[test]
fn a_disabled_lapic_gets_no_request_from_its_timer() {
    let mut guest = Guest::start(1, None, use_timer(), |_, state| {
        state.general.rdi = u64::from(1u32 << 17 | u32::from(TIMER_VECTOR));
        // 1 ms.
        state.general.rsi = 62_500;
    });
    guest.run(0);
    let mut saved = guest.save(Duration::ZERO);
    let state = &mut saved.vcpus[0];
    // Off, and in xAPIC mode. The ID is 0 in both.
    state.special.apic_base &= !0xc00;
    let mut lapic = *state.lapic.as_bytes();
    lapic[0x390..0x394].copy_from_slice(&1000u32.to_le_bytes());
    lapic[0x200..0x280].fill(0);
    state.lapic = LapicState::from_bytes(lapic);
    let (guest, _) = Guest::restore_slowly(&saved, Duration::ZERO, Duration::from_millis(20));
    let state = guest.vcpus[0].state().unwrap();
    assert!(!state.lapic.is_requested(TIMER_VECTOR));

    // The same when a period ends between the timer and the clocks of a save. A busy host may
    // need longer than the period to read the timer, so the period grows.
    for period in [100, 1000, 10_000].map(Duration::from_millis) {
        // Steps of 16 ns.
        let steps = (period.as_nanos() / 16) as u32;
        for register in [0x380, 0x390] {
            lapic[register..register + 4].copy_from_slice(&steps.to_le_bytes());
        }
        saved.vcpus[0].lapic = LapicState::from_bytes(lapic);
        let (guest, _) = Guest::restore(&saved, Duration::ZERO);
        let values = vcpu_clocks(&guest.vcpus);
        // The timer has not ended before the values were read, because it does not go on after
        // its end while the vCPU is stopped.
        if guest.vcpus[0].state().unwrap().lapic.timer().remaining == 0 {
            continue;
        }
        std::thread::sleep(period);
        let moment = read_clocks(&guest.vm, || values.clone()).1;
        let state = guest.vcpus[0].state_since(&moment).unwrap();
        assert!(!state.lapic.is_requested(TIMER_VECTOR));
        return;
    }
    panic!("the timer has always ended before it was read");
}

/// The state would get a timer from the past.
#[test]
fn clocks_from_before_a_run_are_refused() {
    let mut guest = Guest::that_looks(2, None, |_, _| {});
    let error = |guest: &Guest, vcpu: usize, moment: &ClockMoment| {
        guest.vcpus[vcpu].state_since(moment).err()
    };
    let old = clocks(&guest.vm, &guest.vcpus).1;
    assert_eq!(error(&guest, 0, &old), None);
    guest.run(0);
    assert_eq!(error(&guest, 0, &old), Some(StateError::OldClocks));
    assert_eq!(error(&guest, 1, &old), None);
    // One of the values is from before the next run.
    let values = vcpu_clocks(&guest.vcpus);
    guest.run(1);
    let mixed = read_clocks(&guest.vm, || values.clone()).1;
    assert_eq!(error(&guest, 0, &mixed), None);
    assert_eq!(error(&guest, 1, &mixed), Some(StateError::OldClocks));
    let new = clocks(&guest.vm, &guest.vcpus).1;
    assert_eq!([0, 1].map(|vcpu| error(&guest, vcpu, &new)), [None, None]);
}

/// The LAPICs of one run say nothing about the interrupts of another one.
#[test]
fn an_ioapic_is_not_saved_with_states_of_another_run() {
    let mut guest = Guest::that_looks(2, None, |_, _| {});
    let read = |guest: &Guest| {
        let moment = clocks(&guest.vm, &guest.vcpus).1;
        let states = guest.vcpus.iter().map(|v| v.state_since(&moment).unwrap());
        (states.collect::<Vec<_>>(), moment)
    };
    let (old_states, old) = read(&guest);
    guest.run(1);
    let (new_states, new) = read(&guest);
    let stopped = guest.vm.interrupts().stop();
    for (moment, states) in [(&old, &old_states), (&new, &new_states)] {
        assert_eq!(stopped.state(moment, states).unwrap().1, 0);
    }
    for (moment, states) in [(&new, &old_states), (&old, &new_states)] {
        let result = stopped.state(moment, states);
        assert!(matches!(result, Err(VmError::OtherClocks)), "{result:?}");
    }
}

/// The timers in the states are as at the moment of their clocks. With other clocks, they would
/// be wrong by the time between the two.
#[test]
fn an_ioapic_is_not_saved_with_states_of_other_clocks_of_the_same_pause() {
    let mut guest = Guest::that_looks(2, None, |_, _| {});
    guest.run(1);
    let [first, second] = [(); 2].map(|()| clocks(&guest.vm, &guest.vcpus).1);
    // The order in which the clocks and the states are read does not matter.
    let [of_first, of_second] = [&first, &second].map(|moment| {
        let states = guest.vcpus.iter().map(|v| v.state_since(moment).unwrap());
        states.collect::<Vec<_>>()
    });
    let mixed = [of_first[0].clone(), of_second[1].clone()];
    let stopped = guest.vm.interrupts().stop();
    let state = |moment: &ClockMoment, states: &[StateAtClocks]| stopped.state(moment, states);
    assert!(state(&first, &of_first).is_ok());
    assert!(state(&first.clone(), &of_first).is_ok());
    assert!(state(&second, &of_second).is_ok());
    for (moment, states) in [
        (&second, &of_first[..]),
        (&first, &of_second),
        (&first, &mixed),
        (&second, &mixed),
    ] {
        let result = state(moment, states);
        assert!(matches!(result, Err(VmError::OtherClocks)), "{result:?}");
    }
}

/// KVM handles the INIT, which resets the LAPIC, when something reads the MP state. The timer
/// must not be read before that.
#[test]
fn an_init_that_waits_ends_the_timer_before_it_is_saved() {
    let code = [use_timer(), send_init()].concat();
    let mut guest = Guest::start(2, None, &code, |id, state| {
        state.general.rdi = u64::from(1u32 << 17 | u32::from(TIMER_VECTOR));
        state.general.rsi = 1 << 30;
        if id == 0 {
            state.general.rip += use_timer().len() as u64;
        }
    });
    guest.run(1);
    guest.run(0);
    let saved = guest.save(Duration::ZERO);
    assert_eq!(saved.vcpus[1].mp_state, KVM_MP_STATE_INIT_RECEIVED);
    let timer = saved.vcpus[1].lapic.timer();
    assert_eq!((timer.initial, timer.remaining), (0, 0));
    let (guest, _) = Guest::restore(&saved, Duration::ZERO);
    let state = guest.vcpus[1].state().unwrap();
    assert!(state == saved.vcpus[1], "the vCPU has another state");
}

/// A device can send an INIT while it is being stopped, which is after the clocks. The timer of
/// the LAPIC is then gone, and must not come back.
#[test]
fn an_init_after_the_clocks_ends_the_timer() {
    const IOAPIC: u64 = 0xfec0_0000;
    const INPUT: u8 = 5;
    for mode in [
        TimerMode::OneShot,
        TimerMode::Periodic,
        TimerMode::TscDeadline,
    ] {
        // The vCPUs never run. Only the first registers matter.
        let guest = Guest::start(2, None, &[], |id, state| {
            state.special.apic_base |= 0xc00;
            let mut lapic = *state.lapic.as_bytes();
            let (entry, steps) = match mode {
                TimerMode::OneShot => (0, u32::MAX),
                TimerMode::Periodic => (1 << 17, u32::MAX),
                TimerMode::TscDeadline => (2 << 17, 0),
            };
            for (register, value) in [
                (0x20, id),
                (0xd0, 1 << id), // calculated from the ID
                (0xf0, 0x1ff),
                (0x320, entry | u32::from(TIMER_VECTOR)),
                (0x3e0, 0b1010), // 128 ns for each step
                (0x380, steps),
                (0x390, steps),
            ] {
                lapic[register..register + 4].copy_from_slice(&value.to_le_bytes());
            }
            state.lapic = LapicState::from_bytes(lapic);
            if mode == TimerMode::TscDeadline {
                state.tsc_deadline = u64::MAX / 2;
            }
        });
        let ioapic = Region {
            range: AddressRange::new(IOAPIC, 0x1000).unwrap(),
            kind: RegionKind::IoApic,
        };
        let (devices, mut editor) = DeviceBus::new(AddressMap::new([ioapic]).unwrap());
        guest.vm.interrupts().attach(&mut editor).unwrap();
        let write = |register: u8, value: u32| {
            assert_eq!(devices.mmio_write(IOAPIC, &[register]), None);
            assert_eq!(
                devices.mmio_write(IOAPIC + 0x10, &value.to_le_bytes()),
                None
            );
        };
        let mut line = guest.vm.interrupts().line(INPUT).unwrap();
        let registers = 0x10 + 2 * INPUT;
        write(registers + 1, 1 << 24); // to vCPU 1

        let before = guest.vcpus[1].state().unwrap();
        let timer = before.lapic.timer();
        assert_eq!(timer.mode, Some(mode));
        assert!(timer.remaining != 0 || before.tsc_deadline != 0);
        let (clocks, moment) = clocks(&guest.vm, &guest.vcpus);
        write(registers, 0x500); // INIT, edge-triggered
        line.set(true);
        let states = guest.vcpus.iter().map(|v| v.state_since(&moment).unwrap());
        let vcpus: Vec<_> = states.map(StateAtClocks::into_state).collect();
        assert_eq!(vcpus[1].mp_state, KVM_MP_STATE_INIT_RECEIVED);
        let timer = vcpus[1].lapic.timer();
        assert_eq!((timer.initial, timer.remaining), (0, 0), "{mode:?}");
        assert_eq!(vcpus[1].tsc_deadline, 0);
        // The other vCPU keeps its timer.
        let timer = vcpus[0].lapic.timer();
        assert_eq!(timer.mode, Some(mode));
        assert!(timer.remaining != 0 || vcpus[0].tsc_deadline != 0);

        let ram = vec![0; RAM_SIZE as usize];
        let saved = Saved { clocks, vcpus, ram };
        let (guest, _) = Guest::restore(&saved, Duration::ZERO);
        let state = guest.vcpus[1].state().unwrap();
        assert!(state == saved.vcpus[1], "the vCPU has another state");
    }
}

#[test]
fn a_guest_keeps_another_frequency_than_the_host() {
    let host = new_vm(1, None).tsc_frequency().unwrap();
    assert!(host.is_exact());
    let khz = host.host_khz() / 10 * 9;
    let mut builder = builder(1);
    match builder.set_tsc_khz(khz) {
        Ok(frequency) => {
            assert!(frequency.is_exact());
            assert_eq!(frequency.host_khz(), host.host_khz());
        }
        Err(ClockError::NoScaling { .. }) => {
            println!("skipped: this host cannot scale the TSC");
            return;
        }
        Err(e) => panic!("{e}"),
    }
    // This compares only the TSC and the power management timer. What was measured of kvmclock
    // is in chapter 6 of the design.
    let mut guest = Guest::that_looks(2, Some(khz), |_, _| {});
    let first = clocks(&guest.vm, &guest.vcpus).0;
    assert_eq!((first.tsc_khz, first.host_khz), (khz, host.host_khz()));
    assert!(first.tsc_was_scaled);
    let mut last: Option<Vec<Seen>> = None;
    for _ in 0..50 {
        let seen = guest.look(last.as_deref());
        let saved = guest.save(Duration::ZERO);
        // What the guest reads fits to what is saved.
        for (seen, tsc) in seen.iter().zip(&saved.clocks.tsc) {
            assert!(seen.tsc[1] < *tsc, "{seen:?} {tsc}");
        }
        if let Some(last) = &last {
            assert!(seen[0].tsc[0] > last[1].tsc[1], "{seen:?} after {last:?}");
            assert!(seen[0].pm_ticks >= last[1].pm_ticks);
        }
        let time = (saved.clocks.tsc[0] - first.tsc[0]) as f64 * 1e6 / f64::from(khz);
        let change = timer_against_tsc(&saved.clocks) - timer_against_tsc(&first);
        assert!(change.abs() < drift(time), "{change} ns in {time} ns");
        drop(guest);
        let (restored, status) = Guest::restore(&saved, Duration::ZERO);
        assert_common(status);
        (guest, last) = (restored, Some(seen));
    }
}

#[test]
fn frequencies_that_the_host_cannot_give_are_errors() {
    let host = new_vm(1, None).tsc_frequency().unwrap().host_khz();
    for khz in [0, u32::MAX] {
        let error = builder(1).set_tsc_khz(khz).unwrap_err();
        println!("{khz}: {error}");
    }
    // KVM does not correct this one, and the caller learns it.
    let tolerance = std::fs::read_to_string("/sys/module/kvm/parameters/tsc_tolerance_ppm");
    let tolerance: u32 = tolerance.unwrap().trim().parse().unwrap();
    if tolerance <= 100 {
        println!("skipped, because KVM tolerates only {tolerance} ppm: a smaller difference");
        return;
    }
    let khz = host + host / 10_000;
    let mut vm = builder(1);
    let frequency = vm.set_tsc_khz(khz).unwrap();
    assert!(!frequency.is_exact());
    assert!((frequency.error_ppm() + 100.0).abs() < 1.0);
    // The last one counts, and is still compared with the host.
    assert!(vm.set_tsc_khz(host).unwrap().is_exact());
    assert_eq!(vm.set_tsc_khz(khz).unwrap(), frequency);
    let vm = vm.build();
    assert_eq!(vm.tsc_frequency(), Some(frequency));
}

#[test]
fn clocks_that_do_not_fit_to_the_vm_are_refused() {
    let guest = Guest::that_looks(2, None, |_, _| {});
    let saved = guest.save(Duration::ZERO);
    let try_with = |change: &dyn Fn(&mut ClockState), advance| {
        let vm = new_vm(2, None);
        let new = vm.create_vcpus_to_restore().unwrap();
        let prepared = new.prepare(saved.vcpus.clone()).unwrap();
        let mut clocks = saved.clocks.clone();
        change(&mut clocks);
        prepared.set_clocks(&clocks, advance)
    };
    const ZERO: Duration = Duration::ZERO;
    assert!(try_with(&|_| {}, ZERO).is_ok());
    let result = try_with(&|c| c.tsc.truncate(1), ZERO);
    assert!(matches!(
        result,
        Err(ClockError::Vm(VmError::VcpuCount {
            vcpus: 2,
            values: 1
        }))
    ));
    let result = try_with(&|c| c.tsc_khz += 1, ZERO);
    assert!(matches!(result, Err(ClockError::WrongFrequency { .. })));
    let too_large = [
        try_with(&|c| c.kvmclock = u64::MAX, ZERO),
        try_with(&|c| c.pm_timer = u64::MAX / 2, ZERO),
        try_with(&|_| {}, Duration::from_secs(1 << 40)),
        try_with(&|_| {}, Duration::MAX),
    ];
    for result in too_large {
        assert!(matches!(result, Err(ClockError::TooLarge(_))));
    }
    let result = guest.vm.clocks(vcpu_clocks(&guest.vcpus[..1]));
    assert!(matches!(
        result,
        Err(ClockError::Vm(VmError::VcpuCount { .. }))
    ));
}
