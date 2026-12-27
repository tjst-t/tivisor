//! A small guest with 4 vCPUs in which many kinds of interrupts are on their way all the time, and
//! the devices of the test that request them and count what arrives.
//!
//! The devices only act when a vCPU accesses their ports. So nothing happens while the vCPUs are
//! stopped, and the saved state and the counts belong to the same moment. A device requests the
//! next interrupt only after the guest has handled the last one. With that, each interrupt has one
//! request, and it is certain whether one was lost or came without a request.

#![allow(dead_code, reason = "no test file uses everything")]

use std::fmt::{self, Write};
use std::fs::File;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use tivisor::bus::{BusEditor, BusError, ConfigChange, Device};
use tivisor::interrupts::IrqLine;
use tivisor::saved::SavedState;
use tivisor::vm::Vm;

use super::{boot, ram_file};

pub const VCPUS: usize = 4;

/// The same moment on the clocks of the host.
#[derive(Debug, Clone, Copy)]
pub struct HostTime {
    /// Like the TSC, nothing changes its rate.
    pub raw: Duration,
    /// Something that synchronizes the time can make it faster or slower, by up to about 10 %. KVM can
    /// use it for the timers.
    pub monotonic: Duration,
    /// The same rate as `monotonic`, but it can also be set.
    pub real: Duration,
}

impl HostTime {
    pub fn now() -> Self {
        for _ in 0..1_000 {
            let raw = Self::raw();
            let now = Self {
                raw,
                monotonic: time_of(libc::CLOCK_MONOTONIC),
                real: time_of(libc::CLOCK_REALTIME),
            };
            // The host can have done something else in between.
            if Self::raw() - raw < Duration::from_nanos(500) {
                return now;
            }
        }
        panic!("the clocks of the host are too slow for this test: is its clocksource the TSC?");
    }

    pub fn raw() -> Duration {
        time_of(libc::CLOCK_MONOTONIC_RAW)
    }

    /// Whether `CLOCK_MONOTONIC` had nearly the usual rate since `earlier`: within 500 ppm, which is
    /// the limit for the correction of its frequency. The last part is for the reading of the
    /// clocks. This is the average, so a faster change in a short part of the time stays unseen.
    pub fn is_steady_since(&self, earlier: &Self) -> bool {
        let raw = self.raw - earlier.raw;
        let difference = raw.abs_diff(self.monotonic - earlier.monotonic);
        difference <= raw / 2_000 + Duration::from_nanos(2_000)
    }

    /// The same for the time since then, and also just now. A short time alone says too little.
    pub fn was_steady_until_now(&self) -> bool {
        let now = Self::now();
        while Self::raw() - now.raw < Duration::from_millis(20) {
            std::hint::spin_loop();
        }
        now.is_steady_since(self) && Self::now().is_steady_since(&now)
    }
}

fn time_of(clock: libc::clockid_t) -> Duration {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `time` is valid for writes.
    let result = unsafe { libc::clock_gettime(clock, &raw mut time) };
    assert_eq!(result, 0, "every supported host has this clock");
    Duration::new(time.tv_sec as u64, time.tv_nsec as u32)
}

const PORTS: u16 = 0x700;
const PORTS_LEN: u32 = 0x80;
const SHARED: u64 = 0x80_0000;

// The memory of the guest:
//   0x800000  shared: the lock, the newest TSC (+8), kvmclock (+16) and PM timer (+24), whether the
//             LAPICs use xAPIC mode (+32), and the register for the interrupt table (+0x40)
//   0x801000  one page for each vCPU: the page of kvmclock, and the mode of the timer (+64)
//   0x810000  the interrupt table
//   0x910000  the ends of the stacks, 64 KiB apart
//   0x9000    where the other vCPUs start
// R13 is the shared memory, R14 the page of the vCPU, and R15 its number. Nothing changes them.
machine_code!(
    stress,
    "80: mov r13d, 0x800000",
    "mov edx, 0x760", // the mode of the LAPICs
    "in eax, dx",
    "mov [r13 + 32], eax",
    // The interrupt table. At first, everything is a fault.
    "mov esp, 0x910000",
    "xor edi, edi",
    "lea rax, [rip + 47f]",
    "1: call 46f",
    "inc edi",
    "cmp edi, 256",
    "jne 1b",
    "mov edi, 2",
    "lea rax, [rip + 42f]",
    "call 46f",
    "mov edi, 0x50",
    "lea rax, [rip + 40f]",
    "2: call 46f",
    "add rax, 16",
    "inc edi",
    "cmp edi, 0x60",
    "jne 2b",
    "mov edi, 0x70",
    "lea rax, [rip + 43f]",
    "call 46f",
    "mov edi, 0xff",
    "lea rax, [rip + 44f]",
    "call 46f",
    "mov word ptr [r13 + 0x40], 0xfff",
    "mov qword ptr [r13 + 0x42], 0x810000",
    // The code for the other vCPUs.
    "lea rsi, [rip + 20f]",
    "mov edi, 0x9000",
    "mov ecx, 0x100",
    "rep movsb",
    "lea rsi, [rip + 20f]",
    "lea rax, [rip + 22f]",
    "sub rax, rsi",
    "lea rcx, [rip + 30f]",
    "mov [rax + 0x9002], ecx",
    "sgdt [0x9f00]",
    "mov rax, cr3",
    "mov [0x9f10], eax",
    "jmp 30f",
    // They begin in real mode.
    ".code16",
    "20: cli",
    "xor eax, eax",
    "mov ds, ax",
    "lgdt [0x9f00]",
    "mov eax, 0x20", // PAE
    "mov cr4, eax",
    "mov eax, [0x9f10]",
    "mov cr3, eax",
    "mov ecx, 0xc0000080",
    "xor edx, edx",
    "mov eax, 0x100", // LME
    "wrmsr",
    "mov eax, 0x80000011",
    "mov cr0, eax",
    "22: .byte 0x66, 0xea", // jump to the code segment 0x10
    ".long 0",
    ".word 0x10",
    ".code64",
    // All vCPUs.
    "30: mov eax, 0x18",
    "mov ds, eax",
    "mov es, eax",
    "mov ss, eax",
    "mov eax, 1",
    "cpuid",
    "mov r15d, ebx",
    "shr r15d, 24",
    "mov r13d, 0x800000",
    "lea r14d, [r15 + 0x801]",
    "shl r14d, 12",
    "lea esp, [r15 + 0x91]",
    "shl esp, 16",
    "lidt [r13 + 0x40]",
    "cmp dword ptr [r13 + 32], 0",
    "jne 3f",
    "mov ecx, 0x1b",
    "rdmsr",
    "or eax, 0x400",
    "wrmsr",
    "3: mov ecx, 0xf0",
    "mov eax, 0x1ff",
    "call 45f",
    "mov ecx, 0x3e0", // steps of 1 ns
    "mov eax, 0xb",
    "call 45f",
    "lea edx, [r15 * 4 + 0x750]", // the mode of the timer
    "in eax, dx",
    "mov [r14 + 64], eax",
    "or eax, 0x70",
    "mov ecx, 0x320",
    "call 45f",
    "mfence",
    "mov ecx, 0x4b564d01",
    "lea eax, [r14 + 1]",
    "xor edx, edx",
    "wrmsr",
    "test r15d, r15d",
    "jnz 70f",
    "mov eax, 0xc4500", // INIT and SIPI to all others
    "mov ecx, 0x300",
    "call 45f",
    "mov eax, 0xc4609",
    "mov ecx, 0x300",
    "call 45f",
    // The entries of the IOAPIC, until the index is 0.
    "mov ebx, 0xfec00000",
    "4: mov edx, 0x764",
    "in eax, dx",
    "test eax, eax",
    "jz 70f",
    "mov [rbx], eax",
    "in eax, dx",
    "mov [rbx + 16], eax",
    "jmp 4b",
    // Some tests have more code after this, which is called once by each vCPU.
    "70: mov edx, 0x768",
    "in eax, dx",
    "test eax, eax",
    "jz 6f",
    "lea rcx, [rip + 80b]",
    "add rax, rcx",
    "call rax",
    // Interrupts can come only after the next instruction.
    "6: sti",
    "nop",
    // The main loop. The device tells what to do.
    "5: cli",
    "lea edx, [r15 * 4 + 0x740]",
    "in eax, dx",
    "mov ebx, eax",
    "shr ebx, 8",
    "movzx eax, al",
    "cmp eax, 1",
    "je 11f",
    "cmp eax, 2",
    "je 12f",
    "cmp eax, 3",
    "je 13f",
    "cmp eax, 4",
    "je 14f",
    "cmp eax, 5",
    "je 15f",
    "jmp 50f",
    // An interrupt or an NMI for vCPU `ebx`.
    "11: lea eax, [rbx + 0x4058]",
    "jmp 8f",
    "12: mov eax, 0x4400",
    "8: cmp dword ptr [r13 + 32], 0",
    "jne 9f",
    "mov edx, ebx",
    "mov ecx, 0x830",
    "wrmsr",
    "jmp 6b",
    "9: shl ebx, 24",
    "mov ecx, 0xfee00300",
    "mov [rcx + 16], ebx",
    "mov [rcx], eax",
    "jmp 6b",
    // Starts the timer, and tells the time before.
    "13: rdtsc",
    "shl rdx, 32",
    "or rax, rdx",
    "mov rsi, rax",
    "mov edi, 1",
    "call 49f",
    "mov rax, rsi",
    "call 48f",
    "test dword ptr [r14 + 64], 0x40000",
    "jz 7f",
    "lea rax, [rsi + rbx]",
    "mov rdx, rax",
    "shr rdx, 32",
    "mov ecx, 0x6e0",
    "wrmsr",
    "jmp 6b",
    "7: mov eax, ebx",
    "mov ecx, 0x380",
    "call 45f",
    "jmp 6b",
    // Waits for an interrupt, which cannot come before the HLT.
    "14: sti",
    "hlt",
    "jmp 5b",
    // Reads the TSC all the time, so that the last value is from just before the vCPU stops.
    "15: sti",
    "16: call 61f",
    "pause",
    "dec ebx",
    "jns 16b",
    "jmp 5b",
    // Compares the clocks with those that any vCPU has read last. Tells them if `ebx` is not 0.
    "50: lock bts dword ptr [r13], 0",
    "jnc 51f",
    "pause",
    "jmp 50b",
    "51: mov r10d, [r14]",
    "mov r12, [r13 + 8]",
    "lfence",
    "rdtsc",
    "lfence",
    "shl rdx, 32",
    "or rax, rdx",
    "mov rsi, rax",
    "sub rax, [r14 + 8]",
    "movsx ecx, byte ptr [r14 + 28]",
    "test ecx, ecx",
    "js 52f",
    "shl rax, cl",
    "jmp 53f",
    "52: neg ecx",
    "shr rax, cl",
    "53: mov edx, [r14 + 24]",
    "mul rdx",
    "shrd rax, rdx, 32",
    "add rax, [r14 + 16]",
    "mov r8, rax",
    "lfence",
    "cmp r10d, [r14]",
    "jne 51b",
    "test r10d, 1",
    "jnz 51b",
    "mov edx, 0x608",
    "in eax, dx",
    "mov r9d, eax",
    "lfence",
    "rdtsc",
    "shl rdx, 32",
    "or rax, rdx",
    "mov r11, rax",
    "cmp rsi, r12",
    "jae 54f",
    "mov edi, 2",
    "call 49f",
    "mov rax, r12",
    "call 48f",
    "mov rax, rsi",
    "call 48f",
    "54: mov rax, r12", // the others change it without the lock
    "lock cmpxchg [r13 + 8], rsi",
    "mov r12, [r13 + 16]",
    "cmp r8, r12",
    "jae 55f",
    "mov edi, 3",
    "call 49f",
    "mov rax, r12",
    "call 48f",
    "mov rax, r8",
    "call 48f",
    "55: mov r12d, [r13 + 24]",
    "mov eax, r9d",
    "sub eax, r12d", // it can overflow
    "jns 56f",
    "mov edi, 4",
    "call 49f",
    "mov rax, r12",
    "call 48f",
    "mov rax, r9",
    "call 48f",
    "56: mov [r13 + 16], r8",
    "mov [r13 + 24], r9d",
    "mov dword ptr [r13], 0",
    "test ebx, ebx",
    "jz 6b",
    "mov edi, 5",
    "call 49f",
    "mov rax, rsi",
    "call 48f",
    "mov rax, r8",
    "call 48f",
    "mov rax, r9",
    "call 48f",
    "mov rax, r11",
    "call 48f",
    "jmp 6b",
    // Compares the TSC with the newest one that any vCPU has read, and stores it. If another vCPU
    // has stored one in between, that one stays: it is hardly older. Changes RAX, RCX and RDX.
    "61: mov rcx, [r13 + 8]",
    "lfence",
    "rdtsc",
    "shl rdx, 32",
    "or rdx, rax",
    "mov rax, rcx",
    "cmp rdx, rcx",
    "jb 62f",
    "lock cmpxchg [r13 + 8], rdx",
    "ret",
    // It has gone back. An interrupt must not tell something in between.
    "62: pushfq",
    "cli",
    "push rdi",
    "push rcx",
    "push rdx",
    "mov edi, 2",
    "call 49f",
    "mov rax, [rsp + 8]",
    "call 48f",
    "mov rax, [rsp]",
    "call 48f",
    "pop rdx",
    "pop rcx",
    "pop rdi",
    "popfq",
    "ret",
    // Tells the number in `edi` or `rax`.
    "49: mov eax, edi",
    "48: lea edx, [r15 * 4 + 0x750]",
    "out dx, eax",
    "shr rax, 32",
    "out dx, eax",
    "ret",
    // Writes `eax` to the register `ecx` of the LAPIC. Changes ECX and EDX.
    "45: cmp dword ptr [r13 + 32], 0",
    "jne 57f",
    "shr ecx, 4",
    "add ecx, 0x800",
    "xor edx, edx",
    "wrmsr",
    "ret",
    "57: add ecx, 0xfee00000",
    "mov [rcx], eax",
    "ret",
    // Lets the vector `edi` go to `rax`. Changes ECX and EDX.
    "46: mov ecx, edi",
    "shl ecx, 4",
    "add ecx, 0x810000",
    "mov [rcx], ax",
    "mov dword ptr [rcx + 2], 0x8e000010",
    "mov rdx, rax",
    "shr rdx, 16",
    "mov [rcx + 6], dx",
    "shr rdx, 16",
    "mov [rcx + 8], rdx",
    "ret",
    // The interrupts of the vectors 0x50 to 0x5f.
    ".balign 16",
    "40:",
    ".set tivisor_test_stress_number, 0",
    ".rept 16",
    ".balign 16",
    "push rax",
    ".byte 0xb8", // mov eax, the number
    ".long tivisor_test_stress_number",
    "jmp 41f",
    ".set tivisor_test_stress_number, tivisor_test_stress_number + 1",
    ".endr",
    "41: push rdx",
    "push rcx",
    // Without this, the VM would hardly ever be saved between here and the end of the request.
    "push rax",
    "mov ecx, 10",
    "60: push rcx",
    "call 61b",
    "pause",
    "pop rcx",
    "dec ecx",
    "jnz 60b",
    "pop rax",
    "lea edx, [rax * 4 + 0x700]",
    "in eax, dx",
    "58: mov ecx, 0xb0",
    "xor eax, eax",
    "call 45b",
    "pop rcx",
    "pop rdx",
    "pop rax",
    "iretq",
    // The NMI.
    "42: push rax",
    "push rdx",
    "lea edx, [r15 * 4 + 0x730]",
    "in eax, dx",
    "pop rdx",
    "pop rax",
    "iretq",
    // The timer. It tells its time.
    "43: push rax",
    "push rdx",
    "push rcx",
    "rdtsc",
    "mov ecx, edx",
    "lea edx, [r15 * 4 + 0x760]",
    "out dx, eax",
    "mov eax, ecx",
    "out dx, eax",
    "jmp 58b",
    // The spurious interrupt.
    "44: iretq",
    // A fault. It tells the first values on the stack.
    "47: mov edx, 0x700",
    "pop rax",
    "out dx, eax",
    "pop rax",
    "out dx, eax",
    "59: cli",
    "hlt",
    "jmp 59b",
);

/// The image of the kernel.
pub fn image() -> Vec<u8> {
    boot::bzimage(stress())
}

/// The image with more code, for [`Board::with_more_code`].
pub fn image_with(more: &[u8]) -> Vec<u8> {
    let mut code = stress().to_vec();
    assert!(code.len() <= MORE_CODE as usize);
    code.resize(MORE_CODE as usize, 0);
    code.extend(more);
    boot::bzimage(&code)
}

/// The place of the additional code.
const MORE_CODE: u32 = 0x1000;

/// A small pseudo-random generator, so that the sequence only depends on the seed.
#[derive(Debug, Clone)]
pub struct Random(u64);

impl Random {
    pub fn new(seed: u64) -> Self {
        // Also spreads small seeds. The state must not be 0.
        Self(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
    }

    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        // The lowest bits are the least random ones.
        self.0 >> 16
    }

    pub fn below(&mut self, end: u64) -> u64 {
        self.next() % end
    }
}

const LEVELS: usize = 4;
const EDGES: usize = 2;
const IPI: usize = 8;
const NMI: usize = 12;
/// The inputs of the first sources, which no other device uses.
const PINS: [u8; LEVELS + EDGES] = [5, 6, 10, 11, 7, 12];
/// The vCPUs that get them.
const PIN_VCPUS: [u8; LEVELS + EDGES] = [0, 1, 2, 3, 1, 3];

const NAMES: [&str; 16] = [
    "level 0", "level 1", "level 2", "level 3", "edge 1", "edge 3", "", "", "IPI 0", "IPI 1",
    "IPI 2", "IPI 3", "NMI 0", "NMI 1", "NMI 2", "NMI 3",
];

fn is_used(source: usize) -> bool {
    !(LEVELS + EDGES..IPI).contains(&source)
}

/// Something that sends an interrupt, and then waits until the guest has handled it.
#[derive(Debug, Clone, Copy, Default)]
struct Source {
    /// How many are requested. For a level-triggered input, the line stays active until the guest
    /// has handled all.
    pending: u32,
    requested: u64,
    handled: u64,
    /// Those without a request.
    extra: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Deadline = 0x4_0000,
    OneShot = 0,
    Periodic = 0x2_0000,
}

const MODES: [Mode; VCPUS] = [Mode::Deadline, Mode::OneShot, Mode::Periodic, Mode::OneShot];
/// Often longer than two saves need, and sometimes one ends while a new VM is not running yet.
pub const PERIOD: u64 = 3_000_000;

/// The timer of a LAPIC.
#[derive(Debug, Clone, Copy, Default)]
struct Timer {
    /// Whether an interrupt is still to come. Always, for a periodic one.
    pending: bool,
    /// How many nanoseconds it needs, and the TSC just before its start.
    length: u64,
    since: u64,
    /// The time of the host when the guest has told this.
    started: Option<HostTime>,
    /// Interrupts since the start. For a periodic timer, those that can no longer come count too.
    interrupts: u64,
    handled: u64,
    /// Those that came too early, which includes those that were not requested.
    early: u64,
    /// How many more the restores may cause, because the saved state does not tell whether the
    /// guest has got the last one (S-T3). Each restore causes one at most, and none for a periodic
    /// timer.
    may_repeat: u8,
    /// What is known about the first one that was too early.
    first_early: Option<Early>,
    /// The last interrupts, the newest one at the end.
    last: [Arrival; 8],
    repeated: u64,
    /// Those of `handled` that would be too early, but the clock of the host that KVM can use for
    /// the timers was much faster than usual.
    not_judged: u64,
    /// How many of them the restores have reported.
    reported: u64,
    /// The longest time that an interrupt came too late, in nanoseconds. This depends on the
    /// load of the host, and on how long the VM was stopped.
    latest: u64,
}

/// An interrupt of a timer, in nanoseconds.
#[derive(Debug, Clone, Copy, Default)]
#[expect(dead_code, reason = "for the message of a failure")]
struct Arrival {
    is_pending: bool,
    length: u64,
    since_start: f64,
    since_save: f64,
}

/// An interrupt that came too early. All times are in nanoseconds.
#[derive(Debug, Clone, Copy)]
#[expect(dead_code, reason = "for the message of a failure")]
struct Early {
    is_pending: bool,
    length: u64,
    since_start: f64,
    since_save: f64,
    saved: Option<Saved>,
    /// Those before it.
    last: [Arrival; 8],
}

/// How often a clock went back, and by how much at most.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Backwards {
    pub times: u64,
    pub most: u64,
}

/// What the guest reads from its clocks at one moment.
#[derive(Debug, Clone, Copy)]
struct Sample {
    tsc: u64,
    kvmclock: u64,
    pm_timer: u32,
    /// After the timer was read.
    tsc_after: u64,
}

/// How far a clock is ahead of the TSC, in nanoseconds.
#[derive(Debug, Clone, Copy, Default)]
pub struct Difference {
    first: Option<f64>,
    last: f64,
    /// Whether there was a restore after the last value.
    moved: bool,
    /// The largest change between the last value before a restore and the first one after it.
    pub in_one_move: f64,
    /// The largest one between two values without a restore.
    pub without_a_move: f64,
}

impl Difference {
    fn add(&mut self, value: f64) {
        if self.first.is_some() {
            let change = (value - self.last).abs();
            let most = if self.moved {
                &mut self.in_one_move
            } else {
                &mut self.without_a_move
            };
            *most = most.max(change);
        }
        self.first.get_or_insert(value);
        self.last = value;
        self.moved = false;
    }

    /// The change since the first value.
    pub fn over_all(&self) -> f64 {
        self.last - self.first.unwrap_or(self.last)
    }
}

/// What the devices know. It stays when the VM is restored. A reset forgets it, but not that something
/// was wrong.
#[derive(Debug, Clone)]
pub struct Counts {
    sources: [Source; 16],
    timers: [Timer; VCPUS],
    /// How often each vCPU has asked what to do.
    rounds: [u64; VCPUS],
    /// How often each vCPU has told its clocks.
    samples: [u64; VCPUS],
    /// The TSC, kvmclock and the PM timer.
    backwards: [Backwards; 3],
    pub kvmclock: Difference,
    pub pm_timer: Difference,
    /// A TSC, and a time on the host when the guest had not reached it yet. That is the saved one
    /// after a restore, and otherwise the first one that the guest tells.
    base: Option<(u64, Duration)>,
    /// By how many nanoseconds the TSC was ahead of the host at most since then, and the least and the
    /// most of that for all VMs until now. They are below 0, and each tells how much could be wrong
    /// without a failure.
    ahead: Option<f64>,
    ahead_of_vms: Option<(f64, f64)>,
    /// When each vCPU has asked last what to do. It reads the clocks after that.
    asked: [Option<Duration>; VCPUS],
    /// How often the guest has started. This stays after a reset.
    pub starts: u64,
    /// What was wrong before the last reset. This stays too.
    earlier: Option<String>,
    /// The restores since the guest has started.
    pub restores: u64,
    /// The last save. A vCPU can have read its clocks before that, and tell them now.
    saved: Option<Saved>,
    last_pm_timer: Option<(u32, u64)>,
    faults: Vec<u32>,
    parts: [Vec<u32>; VCPUS],
    timer_parts: [Option<u32>; VCPUS],
    /// How many of the values for the IOAPIC the guest has read.
    entries: usize,
    /// Whether nothing new may begin.
    is_quiet: bool,
    /// How often each device was told to change something, see [`Change`].
    pub changes: [[u64; 2]; 2],
    /// When each device may do that again.
    next_change: [Option<Instant>; 2],
}

/// What a PCI device of the additional code has to do now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    MoveBar = 1,
    /// Turns the bus master bit off and on again.
    StopBusMaster = 2,
}

impl Counts {
    pub fn new(starts: u64) -> Self {
        Self {
            starts,
            sources: Default::default(),
            timers: Default::default(),
            rounds: Default::default(),
            samples: Default::default(),
            backwards: Default::default(),
            kvmclock: Difference::default(),
            pm_timer: Difference::default(),
            base: None,
            ahead: None,
            ahead_of_vms: None,
            asked: [None; VCPUS],
            earlier: None,
            restores: 0,
            saved: None,
            last_pm_timer: None,
            faults: Vec::new(),
            parts: Default::default(),
            timer_parts: Default::default(),
            entries: 0,
            is_quiet: false,
            changes: Default::default(),
            next_change: Default::default(),
        }
    }

    /// The first thing that has not gone on this often since `before`.
    pub fn standing(&self, before: &Self, times: u64) -> Option<String> {
        for (n, (now, old)) in self.sources.iter().zip(&before.sources).enumerate() {
            if is_used(n) && now.handled < old.handled + times {
                return Some(format!("{}: {now:?}", NAMES[n]));
            }
        }
        for vcpu in 0..VCPUS {
            let (now, old) = (&self.timers[vcpu], &before.timers[vcpu]);
            if now.handled < old.handled + times {
                return Some(format!("timer {vcpu}: {now:?}"));
            }
            if self.samples[vcpu] < before.samples[vcpu] + times {
                return Some(format!("the clocks of vCPU {vcpu}"));
            }
        }
        None
    }

    /// For each vCPU, a number that tells which of its timers runs. No other timer of the VM has it.
    pub fn running_timers(&self) -> [Option<u64>; VCPUS] {
        std::array::from_fn(|n| {
            let timer = &self.timers[n];
            let has_started = timer.pending && timer.since != u64::MAX;
            // The periodic one never starts again. Its start is corrected, see below.
            let is_periodic = MODES[n] == Mode::Periodic;
            has_started.then_some(if is_periodic { 0 } else { timer.since })
        })
    }

    /// How much the guest has done, as far as it tells: its rounds and its interrupts.
    pub fn done(&self) -> u64 {
        let sources = self.sources.iter().map(|s| s.handled + s.extra);
        let timers = self.timers.iter().map(|t| t.handled + t.early + t.repeated);
        self.rounds.iter().sum::<u64>() + sources.sum::<u64>() + timers.sum::<u64>()
    }

    /// Whether everything that was requested has arrived.
    pub fn is_idle(&self) -> bool {
        let is_idle = |vcpu: usize| MODES[vcpu] == Mode::Periodic || !self.timers[vcpu].pending;
        self.sources.iter().all(|s| s.pending == 0) && (0..VCPUS).all(is_idle)
    }

    /// Fails if anything is wrong that does not need time to show, also if it was before a reset.
    pub fn check(&self) {
        if let Some(problem) = self.earlier.clone().or_else(|| self.problem()) {
            panic!("{problem}");
        }
    }

    /// What is wrong now.
    fn problem(&self) -> Option<String> {
        if !self.faults.is_empty() {
            return Some(format!("the guest has a fault: {:x?}\n{self}", self.faults));
        }
        for (source, name) in self.sources.iter().zip(NAMES) {
            let is_complete = source.handled + u64::from(source.pending) == source.requested;
            if !is_complete || source.extra != 0 {
                return Some(format!("{name}: too many interrupts\n{self}"));
            }
        }
        for (vcpu, timer) in self.timers.iter().enumerate() {
            if timer.early != 0 {
                return Some(format!("timer {vcpu} is early\n{self}"));
            }
            // The test decides on its own which ones it accepts.
            if timer.repeated > timer.reported {
                return Some(format!("timer {vcpu}: more than reported\n{self}"));
            }
        }
        let [tsc, kvmclock, pm_timer] = self.backwards;
        if (tsc.times, pm_timer.times) != (0, 0) || kvmclock.most >= SMALL {
            return Some(format!("a clock goes back\n{self}"));
        }
        // Each restore has changed kvmclock by 3 ns at most, and by 0.2 ns on average.
        let kvmclock = (
            self.kvmclock,
            1_000.0,
            1_000.0 + 10.0 * self.restores as f64,
        );
        for (difference, at_once, over_all) in [kvmclock, (self.pm_timer, LARGE, LARGE)] {
            let most = difference.in_one_move.max(difference.without_a_move);
            if most >= at_once || difference.over_all().abs() >= over_all {
                return Some(format!("the clocks move apart\n{self}"));
            }
        }
        // Also for the VMs that have ended.
        let ahead = [self.ahead, self.ahead_of_vms.map(|(_, most)| most)];
        if ahead.into_iter().flatten().any(|ahead| ahead >= AHEAD) {
            return Some(format!("all clocks are ahead\n{self}"));
        }
        None
    }

    /// The next VM continues with `saved`, or starts.
    fn end_vm(&mut self) {
        if let Some(ahead) = self.ahead.take() {
            let (least, most) = self.ahead_of_vms.unwrap_or((ahead, ahead));
            self.ahead_of_vms = Some((least.min(ahead), most.max(ahead)));
        }
    }
}

/// kvmclock can go back by less than this for a moment, which is counted on its own.
const SMALL: u64 = 1_000;
/// The PM timer must not move away from the TSC by this, in nanoseconds. The time of its value is not
/// known exactly. It is far more than was measured, and far less than what a program would notice.
const LARGE: f64 = 100_000.0;
/// The clocks of the guest run as fast as those of the host, or stand still between a save and its
/// restore. So they must never get ahead of the host. The time of the host is always from the safe side
/// of the reading, however busy it is.
const AHEAD: f64 = 1_000.0;

impl fmt::Display for Counts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut text = String::new();
        for (n, s) in self.sources.iter().enumerate().filter(|(n, _)| is_used(*n)) {
            write!(text, "{} {}/{}", NAMES[n], s.handled, s.requested)?;
            if s.extra > 0 {
                write!(text, " and {} WITHOUT A REQUEST", s.extra)?;
            }
            text += ", ";
        }
        writeln!(f, "handled/requested: {text}{} restores", self.restores)?;
        for (t, mode) in self.timers.iter().zip(MODES) {
            let late = Duration::from_nanos(t.latest);
            write!(
                f,
                "timer {mode:?}: {}, {} repeated, ",
                t.handled, t.repeated
            )?;
            if t.early > 0 {
                write!(f, "{} TOO EARLY, {:?}, ", t.early, t.first_early)?;
            }
            if t.not_judged > 0 {
                write!(f, "{} not judged, ", t.not_judged)?;
            }
            writeln!(f, "at most {late:?} late")?;
        }
        let [tsc, kvmclock, pm] = self.backwards;
        writeln!(
            f,
            "back: TSC {tsc:?}, kvmclock {kvmclock:?}, PM timer {pm:?}"
        )?;
        for (name, d) in [("kvmclock", self.kvmclock), ("PM timer", self.pm_timer)] {
            write!(
                f,
                "{name} against the TSC: at most {:.0} ns in a",
                d.in_one_move
            )?;
            write!(f, " restore and {:.0} ns otherwise, ", d.without_a_move)?;
            writeln!(f, "{:.0} ns over all", d.over_all())?;
        }
        write!(
            f,
            "TSC ahead of the host: {:.0?} ns, and for the other VMs (from, to): {:.0?}\n\
             samples of each vCPU: {:?}",
            self.ahead, self.ahead_of_vms, self.samples
        )
    }
}

struct Shared {
    counts: Counts,
    random: Random,
}

/// The newest TSC that a vCPU has read until the save.
pub fn newest_tsc(ram: &File) -> u64 {
    let mut value = [0; 8];
    ram_file::read(ram, SHARED + 8, &mut value);
    u64::from_le_bytes(value)
}

/// What the devices need to know about the saved state.
#[derive(Debug, Clone, Copy)]
pub struct Saved {
    tsc: u64,
    /// Whether the restore adds an interrupt of each timer: it has ended, and the state does not tell
    /// whether the guest has got its interrupt.
    is_added: [bool; VCPUS],
    /// Whether the interrupt of each timer waits for its delivery, and whether its handler runs.
    is_requested: [bool; VCPUS],
    is_in_service: [bool; VCPUS],
    /// When the timers end: the TSC deadline, or the count that is left.
    ends: [u64; VCPUS],
}

impl From<&SavedState> for Saved {
    fn from(state: &SavedState) -> Self {
        let vcpus = &state.contents.vcpus;
        let is_requested = std::array::from_fn(|n| {
            let lapic = &vcpus[n].lapic;
            lapic.is_requested(lapic.timer().vector)
        });
        let is_in_service = std::array::from_fn(|n| {
            let lapic = &vcpus[n].lapic;
            lapic.is_in_service(lapic.timer().vector)
        });
        Self {
            tsc: state.contents.clocks.tsc[0],
            is_added: std::array::from_fn(|n| {
                let timer = vcpus[n].lapic.timer();
                let has_ended = match MODES[n] {
                    // The restore replaces 0 by 1, which is over at once. If the vCPU has not run
                    // since then, the next save still has it. The guest never writes 1.
                    Mode::Deadline => match vcpus[n].tsc_deadline {
                        0 => !is_in_service[n],
                        deadline => deadline == 1,
                    },
                    Mode::OneShot => timer.initial != 0 && timer.remaining == 0,
                    Mode::Periodic => false,
                };
                // If one waits, the two become one.
                has_ended && !is_requested[n]
            }),
            ends: std::array::from_fn(|n| match MODES[n] {
                Mode::Deadline => vcpus[n].tsc_deadline,
                _ => vcpus[n].lapic.timer().remaining.into(),
            }),
            is_requested,
            is_in_service,
        }
    }
}

/// What stays when the VM changes.
#[derive(Clone)]
pub struct Board {
    shared: Arc<Mutex<Shared>>,
    /// Whether each vCPU has to stay in its next access.
    is_held: Arc<AtomicBool>,
    xapic: bool,
    has_more_code: bool,
}

/// The devices of one VM.
struct Devices {
    board: Board,
    lines: Mutex<Vec<IrqLine>>,
    tsc_khz: u64,
}

impl Board {
    pub fn new(seed: u64, xapic: bool) -> Self {
        Self {
            shared: Arc::new(Mutex::new(Shared {
                counts: Counts::new(0),
                random: Random::new(seed),
            })),
            is_held: Arc::default(),
            xapic,
            has_more_code: false,
        }
    }

    /// For a guest from [`image_with`].
    pub fn with_more_code(seed: u64, xapic: bool) -> Self {
        Self {
            has_more_code: true,
            ..Self::new(seed, xapic)
        }
    }

    /// Another board that knows the same. Two VMs can continue from one save.
    pub fn copy(&self) -> Self {
        let shared = self.lock();
        let shared = Shared {
            counts: shared.counts.clone(),
            random: shared.random.clone(),
        };
        Self {
            shared: Arc::new(Mutex::new(shared)),
            is_held: Arc::default(),
            ..*self
        }
    }

    /// Lets each vCPU stay in its next access until this ends, so that the guest hardly runs.
    pub fn hold(&self, is_held: bool) {
        self.is_held.store(is_held, Ordering::SeqCst);
    }

    fn wait_while_held(&self) {
        let start = Instant::now();
        while self.is_held.load(Ordering::SeqCst) {
            assert!(start.elapsed() < Duration::from_secs(300), "still held");
            thread::sleep(Duration::from_micros(20));
        }
    }

    fn lock(&self) -> MutexGuard<'_, Shared> {
        self.shared.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn counts(&self) -> Counts {
        self.lock().counts.clone()
    }

    /// As if an interrupt had come without a request.
    pub fn add_mistake(&self) {
        self.lock().counts.sources[0].extra += 1;
    }

    /// As if the clocks of the guest had been a second ahead for a moment.
    pub fn advance_clocks(&self) {
        self.lock().counts.ahead = Some(1e9);
    }

    pub fn set_quiet(&self, is_quiet: bool) {
        self.lock().counts.is_quiet = is_quiet;
    }

    /// The clocks of a restored VM have still not started again. Without this, the time of
    /// [`Self::attach`] counts, which is earlier.
    pub fn clocks_are_still_stopped(&self) {
        if let Some((_, time)) = &mut self.lock().counts.base {
            *time = HostTime::raw();
        }
    }

    /// The restore has told this, before the vCPUs run.
    pub fn restored(&self, timer_interrupts_added: &[u32]) {
        for vcpu in timer_interrupts_added {
            self.lock().counts.timers[*vcpu as usize].reported += 1;
        }
    }

    /// Adds the devices to a new VM. It starts, or it continues with this state.
    pub fn attach(
        &self,
        vm: &Vm,
        editor: &mut BusEditor,
        saved: Option<Saved>,
    ) -> Result<(), BusError> {
        let mut shared = self.lock();
        let counts = &mut shared.counts;
        counts.end_vm();
        if let Some(saved) = saved {
            counts.saved = Some(saved);
            counts.base = Some((saved.tsc, HostTime::raw()));
            for (n, timer) in counts.timers.iter_mut().enumerate() {
                // An additional one of an earlier restore may still be on its way, or it has counted
                // for a later timer, which then still runs. But no more can come than the handler
                // that runs, the one that waits and the one of the timer.
                let is_added = u8::from(saved.is_added[n]);
                // 1 is the deadline that the restore has written. But a count of 1 is a timer that has
                // ended during the save, and whose own interrupt is still to come (S-L1).
                let is_running = match MODES[n] {
                    Mode::Deadline => saved.ends[n] > 1,
                    Mode::OneShot | Mode::Periodic => saved.ends[n] > 0,
                };
                let can_come = u8::from(saved.is_in_service[n])
                    + is_added.max(saved.is_requested[n].into())
                    + u8::from(is_running);
                timer.may_repeat = (timer.may_repeat + is_added).min(can_come);
            }
            counts.restores += 1;
            counts.kvmclock.moved = true;
            counts.pm_timer.moved = true;
        } else {
            let earlier = counts.earlier.take().or_else(|| counts.problem());
            *counts = Counts {
                earlier,
                ahead_of_vms: counts.ahead_of_vms,
                ..Counts::new(counts.starts + 1)
            };
        }
        let mut lines: Vec<_> = PINS
            .iter()
            .map(|pin| vm.interrupts().line(*pin).expect("the pin exists"))
            .collect();
        for (line, source) in lines.iter_mut().zip(&counts.sources).take(LEVELS) {
            line.set(source.pending > 0);
        }
        drop(shared);
        let frequency = vm.tsc_frequency().expect("the frequency is known");
        // KVM does not change the TSC for a small difference.
        let khz = if frequency.is_exact() {
            frequency.guest_khz()
        } else {
            frequency.host_khz()
        };
        let devices = Devices {
            board: self.clone(),
            lines: Mutex::new(lines),
            tsc_khz: khz.into(),
        };
        editor.add_ports(PORTS, PORTS_LEN, Arc::new(devices))
    }
}

/// What a vCPU does next, in the lowest byte. The rest is a number.
mod action {
    pub const CLOCKS: u32 = 0;
    pub const IPI: u32 = 1;
    pub const NMI: u32 = 2;
    pub const TIMER: u32 = 3;
    pub const HALT: u32 = 4;
    pub const SPIN: u32 = 5;
}

impl Devices {
    /// Sometimes a [`Change`], and mostly 0. The changes of the BARs have a limit for the whole VM
    /// (D-28). Above it, the test would only wait.
    fn change(&self, device: usize) -> u32 {
        let mut shared = self.board.lock();
        let Shared { counts, random } = &mut *shared;
        let now = Instant::now();
        if counts.next_change[device].is_some_and(|next| now < next) || random.below(4) != 0 {
            return 0;
        }
        counts.next_change[device] = Some(now + Duration::from_millis(5));
        let change = [Change::MoveBar, Change::StopBusMaster][random.below(2) as usize];
        counts.changes[device][change as usize - 1] += 1;
        change as u32
    }

    fn acknowledge(&self, number: usize) {
        let mut shared = self.board.lock();
        let source = &mut shared.counts.sources[number];
        if source.pending == 0 {
            source.extra += 1;
            return;
        }
        source.pending -= 1;
        source.handled += 1;
        if number < LEVELS && source.pending == 0 {
            self.lines.lock().unwrap()[number].set(false);
        }
    }

    /// Requests interrupts, and tells the vCPU what to do.
    fn next(&self, vcpu: usize) -> u32 {
        let mut shared = self.board.lock();
        let Shared { counts, random } = &mut *shared;
        counts.rounds[vcpu] += 1;
        counts.asked[vcpu] = Some(HostTime::raw());
        // Until then, interrupts would be lost.
        let is_ready = counts.entries == Self::entries().len() && !counts.rounds.contains(&0);
        if counts.is_quiet || !is_ready {
            return action::SPIN | 100 << 8;
        }
        for number in 0..LEVELS + EDGES {
            let source = &mut counts.sources[number];
            if source.pending > 0 || random.below(4) != 0 {
                continue;
            }
            source.pending = if number < LEVELS {
                1 + random.below(3) as u32
            } else {
                1
            };
            source.requested += u64::from(source.pending);
            let mut lines = self.lines.lock().unwrap();
            lines[number].set(true);
            if number >= LEVELS {
                lines[number].set(false);
            }
        }
        let timer = &mut counts.timers[vcpu];
        if !timer.pending && random.below(3) == 0 {
            // From 1 ns to 1 ms, with each length equally often. A new VM needs a part of this until
            // its vCPUs run, so only longer ones show that a timer ends too early.
            timer.length = 1 + random.next() % (1 << (1 + random.below(20)));
            if random.below(3) == 0 {
                // The number of steps for a deadline must not be too large.
                let more = if MODES[vcpu] == Mode::Deadline {
                    1_500_000
                } else {
                    14_000_000
                };
                timer.length = 2_000_000 + random.below(more);
            }
            if MODES[vcpu] == Mode::Periodic {
                timer.length = PERIOD;
            }
            (timer.pending, timer.since) = (true, u64::MAX);
            let steps = if MODES[vcpu] == Mode::Deadline {
                timer.length * self.tsc_khz / 1_000_000 + 1
            } else {
                timer.length
            };
            assert!(steps < 1 << 24, "the number is too large");
            return action::TIMER | (steps as u32) << 8;
        }
        let choice = random.below(16);
        let mut send = |first: usize, action: u32| {
            let target = random.below(VCPUS as u64) as usize;
            let source = &mut counts.sources[first + target];
            if source.pending > 0 {
                return action::CLOCKS;
            }
            source.pending = 1;
            source.requested += 1;
            action | (target as u32) << 8
        };
        match choice {
            0..=2 => send(IPI, action::IPI),
            3..=4 => send(NMI, action::NMI),
            // The timer ends the wait.
            5..=8 if counts.timers[vcpu].pending => action::HALT,
            9..=10 => action::SPIN | (random.below(400) as u32) << 8,
            11..=12 => action::CLOCKS | 1 << 8,
            _ => action::CLOCKS,
        }
    }

    fn nanoseconds(&self, tsc: u64) -> f64 {
        tsc as f64 * 1e6 / self.tsc_khz as f64
    }

    fn timer(&self, vcpu: usize, tsc: u64) {
        let mut shared = self.board.lock();
        let saved = shared.counts.saved;
        let timer = &mut shared.counts.timers[vcpu];
        // The first difference of two large numbers is exact.
        let passed = self.nanoseconds(tsc.wrapping_sub(timer.since));
        let last = timer.last;
        timer.last.rotate_left(1);
        timer.last[7] = Arrival {
            is_pending: timer.pending,
            length: timer.length,
            since_start: passed,
            since_save: saved.map_or(0.0, |s| self.nanoseconds(tsc.wrapping_sub(s.tsc))),
        };
        let due = timer.length as f64 * (timer.interrupts + 1) as f64;
        // KVM may count with a clock of the host that the kernel makes faster by up to 500 ppm, and
        // its divider rounds. For a periodic timer, this adds up, see below.
        let is_periodic = MODES[vcpu] == Mode::Periodic;
        let tolerance = if is_periodic {
            timer.length as f64 / 10.0
        } else {
            timer.length as f64 * 5e-4 + 50.0
        };
        let is_expected = timer.pending && timer.since != u64::MAX;
        if !is_expected || passed + tolerance < due {
            if timer.may_repeat > 0 {
                timer.may_repeat -= 1;
                timer.repeated += 1;
                return;
            }
            if !is_expected || timer.started.is_none_or(|t| t.was_steady_until_now()) {
                timer.early += 1;
                timer.first_early.get_or_insert(Early {
                    is_pending: timer.pending,
                    length: timer.length,
                    since_start: passed,
                    since_save: saved.map_or(0.0, |s| self.nanoseconds(tsc.wrapping_sub(s.tsc))),
                    saved,
                    last,
                });
                return;
            }
            timer.not_judged += 1;
        }
        timer.interrupts += 1;
        timer.handled += 1;
        if is_periodic {
            // The periods are counted from the earliest one.
            let early = (due - passed).max(0.0);
            timer.since -= (early * self.tsc_khz as f64 / 1e6) as u64;
            // While the vCPU gets none, several become one. But when it goes on after that, up to
            // three come for the periods that have passed, so two can still wait after the first.
            // This was measured without a save: 80,000 interrupts, never more than periods. An
            // additional one because of a restore can thus stay hidden here. Tests with a single
            // timer look for that.
            let periods = (passed / timer.length as f64) as u64;
            timer.interrupts = timer.interrupts.max(periods.saturating_sub(2));
        } else {
            timer.latest = timer.latest.max((passed - due) as u64);
            timer.pending = false;
            // An additional one comes before the end of a timer that starts after the restore. But a
            // short one can end just before that, and then its own interrupt counts for the next
            // timer, and so on. This ends with a long one that comes in time. If it is late, the vCPU may
            // have been stopped before it has started the timer.
            let is_clear = timer.length >= 1_000_000 && passed < due + 50_000.0;
            if is_clear && saved.is_some_and(|saved| timer.since > saved.tsc) {
                timer.may_repeat = 0;
            }
        }
    }

    /// Takes what the main loop of a vCPU tells: a kind, and as many numbers as belong to it.
    fn tell(&self, vcpu: usize, value: u32) {
        let mut shared = self.board.lock();
        let counts = &mut shared.counts;
        counts.parts[vcpu].push(value);
        let parts = counts.parts[vcpu].as_chunks::<2>().0.iter();
        let numbers: Vec<_> = parts
            .map(|p| u64::from(p[1]) << 32 | u64::from(p[0]))
            .collect();
        let is_whole = counts.parts[vcpu].len().is_multiple_of(2);
        match numbers[..] {
            _ if !is_whole => return,
            [1, tsc] => {
                let timer = &mut counts.timers[vcpu];
                (timer.since, timer.interrupts) = (tsc, 0);
                timer.started = Some(HostTime::now());
            }
            [kind @ 2..=4, old, new] => {
                let clock = &mut counts.backwards[kind as usize - 2];
                clock.times += 1;
                clock.most = clock.most.max(old.wrapping_sub(new));
            }
            [5, tsc, kvmclock, pm_timer, tsc_after] => {
                counts.samples[vcpu] += 1;
                let sample = Sample {
                    tsc,
                    kvmclock,
                    pm_timer: pm_timer as u32,
                    tsc_after,
                };
                self.compare(counts, vcpu, &sample);
            }
            [1..=5] | [2..=4, _] | [5, _] | [5, _, _] | [5, _, _, _] => return,
            _ => panic!("the guest tells {numbers:?}"),
        }
        counts.parts[vcpu].clear();
    }

    fn compare(&self, counts: &mut Counts, vcpu: usize, sample: &Sample) {
        const PM_TIMER_HZ: f64 = 3_579_545.0;
        if counts.saved.is_some_and(|saved| sample.tsc <= saved.tsc) {
            return;
        }
        let asked = counts.asked[vcpu].expect("the vCPU has asked before");
        let (first, time) = *counts.base.get_or_insert((sample.tsc, asked));
        // Another vCPU can have read an older one.
        let passed = self.nanoseconds(sample.tsc.saturating_sub(first));
        // The frequency of the TSC may not be exact.
        let ahead = passed - HostTime::raw().saturating_sub(time).as_nanos() as f64 * 1.0005;
        counts.ahead = Some(counts.ahead.map_or(ahead, |most| most.max(ahead)));
        let tsc = self.nanoseconds(sample.tsc);
        counts.kvmclock.add(sample.kvmclock as f64 - tsc);
        // It has 32 bits, which overflow after 20 minutes.
        let (last, over_all) = counts.last_pm_timer.unwrap_or((sample.pm_timer, 0));
        let over_all = over_all + u64::from(sample.pm_timer.wrapping_sub(last));
        // The vCPUs tell this after the lock, so an older value can come later.
        if sample.pm_timer.wrapping_sub(last) > u32::MAX / 2 {
            return;
        }
        counts.last_pm_timer = Some((sample.pm_timer, over_all));
        // If the host has interrupted the reading, the time of the value is not known.
        if self.nanoseconds(sample.tsc_after - sample.tsc) < 10_000.0 {
            let middle = tsc + self.nanoseconds(sample.tsc_after - sample.tsc) / 2.0;
            let time = over_all as f64 * 1e9 / PM_TIMER_HZ;
            counts.pm_timer.add(time - middle);
        }
    }

    /// The values for the registers of the IOAPIC: an index and a value, and so on.
    fn entries() -> Vec<u32> {
        const LEVEL: u32 = 1 << 15;
        let mut values = Vec::new();
        for (n, (pin, vcpu)) in PINS.iter().zip(PIN_VCPUS).enumerate() {
            let index = 0x10 + 2 * u32::from(*pin);
            let trigger = if n < LEVELS { LEVEL } else { 0 };
            values.extend([index + 1, u32::from(vcpu) << 24]);
            values.extend([index, trigger | (0x50 + n as u32)]);
        }
        values.push(0);
        values
    }
}

impl Device for Devices {
    fn read(&self, offset: u64, data: &mut [u8]) -> Option<ConfigChange> {
        self.board.wait_while_held();
        let field = (offset / 4) as usize;
        let value = match field {
            0..16 => {
                self.acknowledge(field);
                0
            }
            16..20 => self.next(field - 16),
            20..24 => MODES[field - 20] as u32,
            24 => self.board.xapic.into(),
            25 => {
                let mut shared = self.board.lock();
                let read = &mut shared.counts.entries;
                *read += 1;
                Self::entries()[*read - 1]
            }
            26 => u32::from(self.board.has_more_code) * MORE_CODE,
            27..29 => self.change(field - 27),
            _ => panic!("the guest reads port {offset:#x}"),
        };
        data.copy_from_slice(&value.to_le_bytes());
        None
    }

    fn write(&self, offset: u64, data: &[u8]) -> Option<ConfigChange> {
        self.board.wait_while_held();
        let field = (offset / 4) as usize;
        let value = u32::from_le_bytes(data.try_into().expect("the guest writes 4 bytes"));
        match field {
            20..24 => self.tell(field - 20, value),
            24..28 => {
                let vcpu = field - 24;
                let low = self.board.lock().counts.timer_parts[vcpu].take();
                match low {
                    Some(low) => self.timer(vcpu, u64::from(value) << 32 | u64::from(low)),
                    None => self.board.lock().counts.timer_parts[vcpu] = Some(value),
                }
            }
            0 => self.board.lock().counts.faults.push(value),
            _ => panic!("the guest writes port {offset:#x}"),
        }
        None
    }
}
