//! The clocks that all vCPUs of a VM share, and how they are saved and restored (S-T1 to S-T3,
//! S-L1, S-L2, D-7).
//!
//! These clocks move together. [`Vm::clocks`](crate::vm::Vm::clocks) reads all of them for one
//! moment, and [`PreparedVcpus::set_clocks`](crate::vcpu_state::PreparedVcpus::set_clocks) sets
//! all of them for one moment:
//!
//! - kvmclock,
//! - the TSC of each vCPU,
//! - the power management timer of ACPI.
//!
//! The TSC of the host connects them, because everything else can be read together with it. The
//! real-time clock is not one of them. It shows the time of the host (D-7).
//!
//! A guest with another TSC frequency than the host calculates a slightly later time than the
//! kvmclock of KVM. `GuestPages` finds out how much later, so that the time does not go back.

use std::arch::x86_64::{__cpuid, _mm_lfence, _rdtsc};
use std::fmt;
use std::io;
use std::os::fd::AsRawFd;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use kvm_bindings::{KVM_CLOCK_HOST_TSC, KVM_CLOCK_REALTIME, KVM_CLOCK_TSC_STABLE, kvm_clock_data};
use kvm_ioctls::{Cap, VmFd};

#[cfg(doc)]
use crate::control::Event;
use crate::host_files::{HostFile, KVM_TOLERANCE_PATH};
use crate::memory::GuestMemory;
#[cfg(doc)]
use crate::pm_timer::PmTimer;
use crate::saved::format::record;
use crate::saved::{ItemError, MAX_VCPUS};
use crate::vcpu::Vcpu;
use crate::vcpu_state::{LapicState, StateAtClocks, VcpuState};
use crate::vm::{VmError, VmKeepAlive, kvm_error};

/// The largest difference between the frequency that a guest expects and the one that it gets
/// (S-T2). KVM does not correct smaller differences.
const TOLERANCE_PPM: u32 = 250;

/// How often the clocks are read to find the most exact result.
const ATTEMPTS: usize = 10;
/// How often this is repeated during a restore, which could not start again.
const RETRIES: usize = 100;
/// The largest accepted error between the clocks, in nanoseconds (S-L1).
const MAX_ERROR: u64 = 10_000;
/// No clock can be further from its start, in nanoseconds. This is 146 years.
const MAX_TIME: u64 = i64::MAX as u64 / 2;

/// The flags of `KVM_GET_CLOCK` with which one call returns all clocks for one moment.
const PAIR: u32 = KVM_CLOCK_TSC_STABLE | KVM_CLOCK_REALTIME | KVM_CLOCK_HOST_TSC;

/// With the address of the kvmclock page of a vCPU. With the older MSR, `0x12`, KVM has no common clock,
/// so [`GuestPages`] does not need it.
const MSR_KVMCLOCK: u32 = 0x4b56_4d01;

// `_IO(KVMIO, 0xa2)` and `_IO(KVMIO, 0xa3)`. `VmFd` has no methods for these.
const KVM_SET_TSC_KHZ: libc::Ioctl = 0xaea2;
const KVM_GET_TSC_KHZ: libc::Ioctl = 0xaea3;

/// Why the clocks of a VM could not be read or set.
#[derive(Debug)]
pub enum ClockError {
    /// KVM refused an operation.
    Vm(VmError),
    /// The host was too busy to read the clocks at one moment. Another attempt can work. If
    /// all attempts fail, VMs cannot be saved on this host (S-L1).
    Imprecise {
        /// The possible error, in nanoseconds.
        nanoseconds: u64,
    },
    /// This clock has a value that no VM can reach.
    TooLarge(&'static str),
    /// More time has passed since the save than the guest may miss
    /// ([`GuestTime::Real`]). A larger limit allows it.
    TooLong {
        /// The time since the save.
        passed: Duration,
        /// How long the guest had been stopped before the save.
        stopped: Duration,
        /// The limit.
        max: Duration,
    },
    /// The VM was created with another TSC frequency than the saved one.
    WrongFrequency {
        /// The frequency of the VM in kHz.
        vm: u32,
        /// The saved frequency in kHz.
        saved: u32,
    },
    /// The TSC of the guest cannot have had the saved frequency on the host that saved it.
    Impossible {
        /// The frequency of that host in kHz.
        host: u32,
        /// The saved frequency of the guest in kHz.
        guest: u32,
    },
    /// The CPU of this host cannot give the guest another TSC frequency.
    NoScaling {
        /// The frequency of the host in kHz.
        host: u32,
        /// The frequency that the guest needs in kHz.
        guest: u32,
    },
    /// KVM would ignore the frequency, because the host tolerates large differences.
    Ignored {
        /// The frequency of the host in kHz.
        host: u32,
        /// The frequency that the guest needs in kHz.
        guest: u32,
        /// The tolerance of KVM in ppm.
        tolerance: u32,
    },
    /// A vCPU does not have the TSC that was set. KVM scales it in another way than expected,
    /// or not at all.
    WrongTsc {
        /// The ID of the vCPU.
        vcpu: u32,
        /// What the guest would read minus the least possible value.
        cycles: i64,
    },
    /// The tolerance of KVM could not be read, and the frequencies differ.
    ReadTolerance(io::Error),
    /// The host could not tell the frequency of its TSC when the VM was created, because its
    /// TSC is not stable. The VM works, but nothing can be saved or restored (S-T2).
    UnknownFrequency,
}

impl fmt::Display for ClockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Vm(e) => e.fmt(f),
            Self::Imprecise { nanoseconds } => write!(
                f,
                "the clocks could only be read with an error of {nanoseconds} ns; try again"
            ),
            Self::TooLarge(clock) => write!(f, "the value of the {clock} is too large"),
            Self::TooLong {
                passed,
                stopped,
                max,
            } => write!(
                f,
                "{:.3} s have passed since the VM was saved, and it had already been stopped for {:.3} s \
                 then, but its guest may only miss {} s in total",
                passed.as_secs_f64(),
                stopped.as_secs_f64(),
                max.as_secs_f64()
            ),
            Self::WrongFrequency { vm, saved } => write!(
                f,
                "the TSC of the VM has {vm} kHz, but the saved one had {saved} kHz"
            ),
            Self::Impossible { host, guest } => write!(
                f,
                "a host with {host} kHz cannot have saved a TSC with {guest} kHz in this \
                 way, for example without scaling it"
            ),
            Self::NoScaling { host, guest } => write!(
                f,
                "the guest needs a TSC with {guest} kHz, but this host has {host} kHz and \
                 cannot change it for a guest"
            ),
            Self::Ignored {
                host,
                guest,
                tolerance,
            } => write!(
                f,
                "the guest needs a TSC with {guest} kHz, but this host has {host} kHz and KVM \
                 ignores differences up to {tolerance} ppm (tsc_tolerance_ppm)"
            ),
            Self::WrongTsc { vcpu, cycles } => write!(
                f,
                "the TSC of vCPU {vcpu} is wrong after it was set: it is {cycles:+} cycles from \
                 the least possible value"
            ),
            Self::ReadTolerance(e) => write!(f, "cannot read {KVM_TOLERANCE_PATH}: {e}"),
            Self::UnknownFrequency => write!(
                f,
                "the TSC of this host is not stable, so its frequency is unknown"
            ),
        }
    }
}

impl std::error::Error for ClockError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Vm(e) => Some(e),
            Self::ReadTolerance(e) => Some(e),
            _ => None,
        }
    }
}

impl From<VmError> for ClockError {
    fn from(error: VmError) -> Self {
        Self::Vm(error)
    }
}

/// Whether all vCPUs of a VM have the same time.
///
/// Without that, the guest works, but its time can go back when a thread moves to another
/// vCPU, and Windows gets much slower.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClockStatus {
    /// The TSCs of all vCPUs have the same offset. The guest can change this with
    /// IA32_TSC_ADJUST, which `kvm_has_one_clock` does not show.
    pub same_tsc_offset: bool,
    /// KVM calculates kvmclock for all vCPUs from one moment. This needs a host whose
    /// clocksource is the TSC, and the guest can also prevent it.
    ///
    /// KVM decides this when it sets kvmclock and when a vCPU runs. A changed offset shows
    /// only after that.
    pub kvm_has_one_clock: bool,
}

impl ClockStatus {
    /// `offsets` are those of all vCPUs.
    pub(crate) fn read(vm: &VmFd, offsets: &[u64]) -> Result<Self, VmError> {
        let clock = vm.get_clock().map_err(kvm_error("read kvmclock"))?;
        Ok(Self {
            same_tsc_offset: all_equal(offsets),
            kvm_has_one_clock: clock.flags & KVM_CLOCK_TSC_STABLE != 0,
        })
    }

    /// Asks KVM again. The offsets are still the same.
    pub(crate) fn again(self, vm: &VmKeepAlive) -> Result<Self, VmError> {
        Ok(Self {
            same_tsc_offset: self.same_tsc_offset,
            ..Self::read(vm.fd(), &[0])?
        })
    }

    /// Whether the vCPUs share one clock.
    pub fn is_common(self) -> bool {
        self.same_tsc_offset && self.kvm_has_one_clock
    }
}

fn all_equal(values: &[u64]) -> bool {
    values.iter().all(|value| *value == values[0])
}

/// The frequency of the TSC that a guest sees. It is the same for all vCPUs (S-T2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TscFrequency {
    host_khz: u32,
    guest_khz: u32,
    /// The CPU multiplies the TSC of the host by this number, which has so many bits after
    /// the point. `None` if the guest gets the frequency of the host.
    ratio: Option<(u64, u32)>,
}

impl TscFrequency {
    /// The frequency of the host, which a new VM has. `None` if the TSC of the host is not
    /// stable. This can change later, so it must be read once, when the VM is created (S-T2).
    pub(crate) fn of_host(vm: &VmFd) -> Result<Option<Self>, VmError> {
        // SAFETY: the call has no argument.
        let khz = unsafe { libc::ioctl(vm.as_raw_fd(), KVM_GET_TSC_KHZ, 0) };
        Self::from_kvm(khz, kvm_ioctls::Error::last())
    }

    /// `error` is the one of the call, if `khz` is negative.
    fn from_kvm(khz: i32, error: kvm_ioctls::Error) -> Result<Option<Self>, VmError> {
        match u32::try_from(khz) {
            Ok(0) => Ok(None),
            Ok(khz) => Ok(Some(Self {
                host_khz: khz,
                guest_khz: khz,
                ratio: None,
            })),
            Err(_) if error.errno() == libc::EIO => Ok(None),
            Err(_) => Err(kvm_error("read the TSC frequency")(error)),
        }
    }

    /// Sets the frequency for all vCPUs that are created later. `self` is what the VM has now.
    /// `tolerance` is the file with the largest difference that KVM ignores.
    pub(crate) fn set(self, vm: &VmFd, khz: u32, tolerance: &HostFile) -> Result<Self, ClockError> {
        if khz == self.guest_khz {
            return Ok(self);
        }
        let tolerance = kvm_tolerance(tolerance).map_err(ClockError::ReadTolerance)?;
        let can_scale = vm.check_extension(Cap::TscControl);
        let is_scaled = needs_scaling(self.host_khz, khz, tolerance, can_scale)?;
        // SAFETY: the argument is a number and no pointer.
        let result =
            unsafe { libc::ioctl(vm.as_raw_fd(), KVM_SET_TSC_KHZ, libc::c_ulong::from(khz)) };
        if result != 0 {
            let error = kvm_ioctls::Error::last();
            return Err(kvm_error("set the TSC frequency")(error).into());
        }
        let bits = if is_intel() { 48 } else { 32 };
        let ratio = (u128::from(khz) << bits) / u128::from(self.host_khz);
        Ok(Self {
            guest_khz: khz,
            ratio: is_scaled.then_some((ratio as u64, bits)),
            ..self
        })
    }

    /// The frequency of the host in kHz.
    pub fn host_khz(&self) -> u32 {
        self.host_khz
    }

    /// The frequency that the guest expects in kHz. If [`Self::is_exact`] is false, the TSC
    /// has the frequency of the host instead.
    pub fn guest_khz(&self) -> u32 {
        self.guest_khz
    }

    /// Whether the CPU changes the frequency for the guest.
    pub(crate) fn is_scaled(&self) -> bool {
        self.ratio.is_some()
    }

    /// Whether the guest gets the frequency that it expects.
    pub fn is_exact(&self) -> bool {
        self.ratio.is_some() || self.guest_khz == self.host_khz
    }

    /// How much faster the TSC of the guest is than expected, in ppm. A guest that uses the
    /// TSC as its clock, and does not correct it from outside, gets wrong by this much.
    pub fn error_ppm(&self) -> f64 {
        if self.is_exact() {
            return 0.0;
        }
        (f64::from(self.host_khz) / f64::from(self.guest_khz) - 1.0) * 1e6
    }

    /// The TSC of the guest, without its offset, when the host has this one.
    fn scale(&self, host_tsc: u64) -> u64 {
        match self.ratio {
            None => host_tsc,
            Some((ratio, bits)) => ((u128::from(host_tsc) * u128::from(ratio)) >> bits) as u64,
        }
    }

    /// The time from one TSC of the host to another.
    fn nanoseconds(&self, from: u64, to: u64) -> i64 {
        let cycles = i128::from(to.wrapping_sub(from).cast_signed());
        (cycles * 1_000_000 / i128::from(self.host_khz)) as i64
    }
}

/// KVM ignores small differences between the frequencies, and does not say so.
fn real_khz(guest_khz: u32, host_khz: u32, is_scaled: bool) -> u32 {
    if is_scaled { guest_khz } else { host_khz }
}

/// The cycles in this time. This can be more than a TSC can count before it starts at 0 again.
fn cycles(nanoseconds: u64, khz: u32) -> u128 {
    u128::from(nanoseconds) * u128::from(khz) / 1_000_000
}

/// The frequency with which KVM calculates the kvmclock page of a guest, in kHz. `None` if the host
/// has none.
///
/// This was measured, because KVM does not tell it (chapter 6 of the design). With scaling, KVM
/// converts the frequency of the host with the ratio for the CPU, and rounds both down. That gives
/// 1 kHz less than the guest has, unless the ratio is exact.
fn page_khz(guest_khz: u32, host_khz: u32, is_scaled: bool) -> Option<u32> {
    if !is_scaled {
        return Some(host_khz);
    }
    let is_exact = (u64::from(guest_khz) << 32).checked_rem(host_khz.into())? == 0;
    Some(if is_exact {
        guest_khz
    } else {
        guest_khz.saturating_sub(1)
    })
}

/// How the kvmclock page of a guest converts cycles of the TSC to nanoseconds, as the documentation
/// of KVM describes `tsc_shift` and `tsc_to_system_mul`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PageRate {
    multiplier: u32,
    shift: i8,
}

impl PageRate {
    /// The multiplier is rounded down, and has its highest bit set. `None` if the frequency is 0.
    fn new(khz: u32) -> Option<Self> {
        // The nanoseconds for one cycle, with 32 bits after the point.
        let one = |shift: i8| {
            let hz = u128::from(khz) * 1000;
            let second = 1_000_000_000u128 << 32;
            let (dividend, divisor) = match shift {
                0.. => (second, hz << shift),
                _ => (second << shift.unsigned_abs(), hz),
            };
            dividend.checked_div(divisor)
        };
        // All frequencies above 0 are between these: 1 kHz needs 20, and 2^32 kHz needs -12.
        (-12..=20).find_map(|shift| {
            let multiplier = u32::try_from(one(shift)?).ok()?;
            (multiplier >> 31 == 1).then_some(Self { multiplier, shift })
        })
    }

    /// `None` if the result does not fit into 64 bits. `cycles` has less than 76.
    fn nanoseconds(self, cycles: u128) -> Option<u64> {
        let shifted = match self.shift {
            0.. => cycles << self.shift,
            _ => cycles >> self.shift.unsigned_abs(),
        };
        u64::try_from((shifted * u128::from(self.multiplier)) >> 32).ok()
    }
}

/// How far two calculations of the same time can differ because they round, in nanoseconds.
const ROUNDING: u64 = 10;

/// A copy of the kvmclock page of one vCPU, `struct pvclock_vcpu_time_info`. The guest can have
/// written anything there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct GuestPage {
    version: u32,
    /// The TSC of the guest when the page was right.
    tsc: u64,
    /// The time at that moment.
    time: u64,
    rate: PageRate,
    flags: u8,
}

impl GuestPage {
    const LEN: usize = 32;
    /// The time of all vCPUs belongs together.
    const TSC_STABLE: u8 = 1 << 0;

    fn new(bytes: &[u8; Self::LEN]) -> Self {
        let [v0, v1, v2, v3, _, _, _, _, rest @ ..] = *bytes;
        let [t0, t1, t2, t3, t4, t5, t6, t7, rest @ ..] = rest;
        let [s0, s1, s2, s3, s4, s5, s6, s7, rest @ ..] = rest;
        let [m0, m1, m2, m3, shift, flags, _, _] = rest;
        Self {
            version: u32::from_le_bytes([v0, v1, v2, v3]),
            tsc: u64::from_le_bytes([t0, t1, t2, t3, t4, t5, t6, t7]),
            time: u64::from_le_bytes([s0, s1, s2, s3, s4, s5, s6, s7]),
            rate: PageRate {
                multiplier: u32::from_le_bytes([m0, m1, m2, m3]),
                shift: shift.cast_signed(),
            },
            flags,
        }
    }

    /// Where the guest has its page. `None` if it uses none, or if the page is where KVM or Linux
    /// would not have it.
    fn address(msr: u64) -> Option<u64> {
        const ENABLED: u64 = 1 << 0;
        const SMALLEST_PAGE: u64 = 4096;
        let address = msr & !ENABLED;
        // So it is also in one range of RAM, or in none.
        let is_in_one_page = address % SMALLEST_PAGE <= SMALLEST_PAGE - Self::LEN as u64;
        (msr & ENABLED != 0 && address.is_multiple_of(4) && is_in_one_page).then_some(address)
    }

    /// Reads the page once. `None` if it is not in RAM.
    fn copy(ram: &GuestMemory, msr: u64) -> Option<Self> {
        let mut bytes = [0; Self::LEN];
        ram.read(Self::address(msr)?, &mut bytes)?;
        Some(Self::new(&bytes))
    }

    /// Returns what the guest calculates from this page for this TSC. `None` if KVM has not written
    /// the page like this for a guest with this rate.
    fn time_at(&self, tsc: u64, rate: PageRate) -> Option<u64> {
        let is_complete = self.version != 0 && self.version.is_multiple_of(2);
        if !is_complete || self.flags & Self::TSC_STABLE == 0 || self.rate != rate {
            return None;
        }
        let cycles = tsc.checked_sub(self.tsc)?;
        self.time.checked_add(rate.nanoseconds(cycles.into())?)
    }
}

/// The kvmclock pages of a guest that is being restored, in the order of its vCPUs. They were read
/// once, and nothing else looks at what the guest has there.
#[derive(Debug)]
pub(crate) struct GuestPages(Vec<Option<GuestPage>>);

impl GuestPages {
    /// The RAM must have its content, and KVM must not know the addresses yet. It writes to the
    /// pages.
    ///
    /// This never fails: a page that cannot be read is not used.
    pub(crate) fn read(ram: &GuestMemory, states: &[VcpuState]) -> Self {
        let read = |state: &VcpuState| {
            let mut msrs = state.msrs.iter();
            let msr = msrs.find(|msr| msr.index == MSR_KVMCLOCK)?;
            GuestPage::copy(ram, msr.value)
        };
        Self(states.iter().map(read).collect())
    }
}

/// The CPUs of Intel have more bits after the point of the ratio: "TSC multiplier" of VMX, and
/// "TSC Ratio MSR" of SVM.
fn is_intel() -> bool {
    __cpuid(0).ebx == u32::from_le_bytes(*b"Genu")
}

fn kvm_tolerance(file: &HostFile) -> io::Result<u32> {
    file.read()?.trim().parse().map_err(io::Error::other)
}

/// Whether KVM would call the two frequencies equal with this tolerance.
fn is_within(host: u32, guest: u32, ppm: u32) -> bool {
    const MILLION: u64 = 1_000_000;
    let limit = |parts: u64| u64::from(host) * parts / MILLION;
    let ppm = u64::from(ppm).min(MILLION);
    (limit(MILLION - ppm)..=limit(MILLION + ppm)).contains(&guest.into())
}

/// Decides how a guest gets its frequency (S-T2).
fn needs_scaling(
    host: u32,
    guest: u32,
    tolerance: u32,
    can_scale: bool,
) -> Result<bool, ClockError> {
    if guest == 0 {
        return Err(ClockError::NoScaling { host, guest });
    }
    match (is_within(host, guest, tolerance), can_scale) {
        (true, _) if is_within(host, guest, TOLERANCE_PPM) => Ok(false),
        (true, _) => Err(ClockError::Ignored {
            host,
            guest,
            tolerance,
        }),
        (false, true) => Ok(true),
        (false, false) => Err(ClockError::NoScaling { host, guest }),
    }
}

/// Gives all vCPUs the TSC offset of the first one, before any of them has run.
///
/// KVM also does this when it creates vCPUs, but under conditions of its own.
pub(crate) fn unify(vm: &VmFd, vcpus: &[Vcpu]) -> Result<(), VmError> {
    write_first_offset(&vcpus.iter().collect::<Vec<_>>())?;
    // KVM looks at the offsets now. Otherwise the status is known only after a run.
    let clock = vm.get_clock().map_err(kvm_error("read kvmclock"))?.clock;
    set_kvmclock(vm, clock)
}

fn write_first_offset(vcpus: &[&Vcpu]) -> Result<(), VmError> {
    let Some(first) = vcpus.first() else {
        return Ok(());
    };
    let offset = first.tsc_offset()?;
    // Also the first one, because KVM counts only the vCPUs that were written.
    vcpus
        .iter()
        .try_for_each(|vcpu| vcpu.set_tsc_offset(offset))
}

/// Without the real time, so that KVM does not advance the clock by itself (S-L2).
fn set_kvmclock(vm: &VmFd, clock: u64) -> Result<(), VmError> {
    let clock = kvm_clock_data {
        clock,
        ..Default::default()
    };
    vm.set_clock(&clock).map_err(kvm_error("set kvmclock"))
}

/// The clocks of a VM at one moment, for saving and restoring it.
///
/// The values are what the guest would read. They do not depend on the host any more, so
/// another host needs to know nothing about the first one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClockState {
    /// kvmclock in nanoseconds, also if the guest does not use it (S-T5).
    pub kvmclock: u64,
    /// The TSC of each vCPU, in the order of their IDs. The guest can make them different.
    pub tsc: Vec<u64>,
    /// The TSC frequency that the guest expects, in kHz.
    pub tsc_khz: u32,
    /// The TSC frequency of the host that saved this, in kHz.
    pub host_khz: u32,
    /// Whether the TSC of the guest really had `tsc_khz`. Otherwise it had `host_khz`.
    pub tsc_was_scaled: bool,
    /// The time of the power management timer since it was 0, in nanoseconds.
    pub pm_timer: u64,
    /// The time of the host, in nanoseconds since 1970. It tells later how much time has
    /// passed since the clocks were read.
    pub real_time: u64,
    /// For how long the guest had already been stopped, in nanoseconds. Its clocks have moved by
    /// that and it has not noticed yet (S-T3). Rather too long than too short. [`Vm::clocks`] does
    /// not know it, so it is 0 there.
    ///
    /// [`Vm::clocks`]: crate::vm::Vm::clocks
    pub stopped: u64,
    /// The TSC offset of each vCPU. This is only for the log.
    pub tsc_offsets: Vec<u64>,
    /// Whether the vCPUs shared one clock. Only then does a restore use the kvmclock pages of the
    /// guest (S-T3).
    pub was_common: bool,
    /// How far from the same moment the values can be, in nanoseconds. This is only for the
    /// log. It is not the error of the restored clocks: without a common clock, the vCPUs
    /// also differ from each other.
    pub error: u64,
}

record!(ClockState {
    kvmclock: u64,
    tsc: Vec<u64> [MAX_VCPUS],
    tsc_khz: u32,
    host_khz: u32,
    tsc_was_scaled: bool,
    pm_timer: u64,
    real_time: u64,
    stopped: u64,
    tsc_offsets: Vec<u64> [MAX_VCPUS],
    was_common: bool,
    error: u64,
} check |state: &ClockState| {
    state.check(0).map(drop).map_err(|e| match e {
        ClockError::TooLarge(clock) => ItemError::Value(clock),
        ClockError::Impossible { .. } => {
            ItemError::Conflict("TSC frequency of the guest", "TSC frequency of the host")
        }
        _ => ItemError::Value("the clocks"),
    })
});

impl ClockState {
    /// Returns what kvmclock and the power management timer show `advance` nanoseconds later, which
    /// for kvmclock is not exactly as much more ([`Self::advance_on_page`]). Fails if no
    /// VM can reach them, or if the guest cannot have had its TSC frequency.
    fn check(&self, advance: u64) -> Result<(u64, u64), ClockError> {
        let &Self {
            tsc_khz, host_khz, ..
        } = self;
        let impossible = ClockError::Impossible {
            host: host_khz,
            guest: tsc_khz,
        };
        if !self.tsc_was_scaled && !is_within(host_khz, tsc_khz, TOLERANCE_PPM) {
            return Err(impossible);
        }
        // No guest can have been stopped for longer than it exists.
        if self.stopped > MAX_TIME {
            return Err(ClockError::TooLarge("time that the guest was stopped"));
        }
        let advanced = |value: u64, advance: u64, name| match value.checked_add(advance) {
            Some(sum) if sum <= MAX_TIME => Ok(sum),
            _ => Err(ClockError::TooLarge(name)),
        };
        let pm_timer = advanced(self.pm_timer, advance, "power management timer")?;
        // A page that goes slower must not move the limit. From here, `advance` is small enough to
        // be converted.
        advanced(self.kvmclock, advance, "kvmclock")?;
        let Some(on_page) = self.advance_on_page(advance) else {
            return Err(impossible);
        };
        Ok((advanced(self.kvmclock, on_page, "kvmclock")?, pm_timer))
    }

    /// By how much kvmclock has to advance, so that the guest reads the same time for the same TSC
    /// as with the page that it had before the save (S-T3). `None` if the frequency is 0.
    ///
    /// `advance` is at most a little more than [`MAX_TIME`], and the result at most twice as much.
    fn advance_on_page(&self, advance: u64) -> Option<u64> {
        let rate = PageRate::new(page_khz(self.tsc_khz, self.host_khz, self.tsc_was_scaled)?)?;
        let khz = real_khz(self.tsc_khz, self.host_khz, self.tsc_was_scaled);
        rate.nanoseconds(cycles(advance, khz))
    }

    /// As [`Self::check`], but kvmclock goes on from the last time that the guest could read. What the
    /// guest has on its pages is no reason to refuse it.
    fn restored_values(&self, pages: &GuestPages, advance: u64) -> Result<(u64, u64), ClockError> {
        let (kvmclock, pm_timer) = self.check(advance)?;
        let ahead = kvmclock.checked_add(self.ahead_on(pages));
        let ahead = ahead.filter(|sum| *sum <= MAX_TIME);
        Ok((ahead.unwrap_or(kvmclock), pm_timer))
    }

    /// How much later the last time is that the guest could read than [`Self::kvmclock`], in
    /// nanoseconds (S-T3). It is 0 if the guest does not use kvmclock, or if its pages are not as KVM
    /// writes them.
    ///
    /// The result is at most [`Self::most_ahead`], whatever the guest has written.
    fn ahead_on(&self, GuestPages(pages): &GuestPages) -> u64 {
        // Without scaling, a page and KVM calculate in the same way. Without a common clock, KVM writes
        // the pages again and again, and each is only right for its own vCPU.
        if !self.tsc_was_scaled || !self.was_common {
            return 0;
        }
        let khz = page_khz(self.tsc_khz, self.host_khz, self.tsc_was_scaled);
        let (Some(rate), Some(most)) = (khz.and_then(PageRate::new), self.most_ahead()) else {
            return 0;
        };
        let possible = self.kvmclock.saturating_sub(ROUNDING)..=self.kvmclock.saturating_add(most);
        let times = pages.iter().zip(&self.tsc).filter_map(|(page, tsc)| {
            let page = page.as_ref()?;
            let time = page.time_at(*tsc, rate)?;
            possible.contains(&time).then_some((page.tsc, time))
        });
        // A vCPU that has not run for long can have a page from before KVM has written the others
        // again. So the newest page counts, and not the one with the latest time.
        let newest = times.max();
        newest.map_or(0, |(_, time)| time.saturating_sub(self.kvmclock))
    }

    /// The most by which the pages can be ahead of kvmclock, if KVM has never written them again. This
    /// depends on nothing that the guest can choose. `None` for clocks that [`Self::check`]
    /// refuses, and for a few with extreme values that it accepts. The pages do not count then.
    fn most_ahead(&self) -> Option<u64> {
        // The guest cannot have run for longer than kvmclock says. kvmclock itself can be too slow,
        // because KVM rounds its multiplier down too, by less than 1 of 2^31.
        let longest = self.kvmclock.checked_add(self.kvmclock >> 31)?;
        let on_page = self.advance_on_page(longest)?.checked_add(ROUNDING)?;
        on_page.checked_sub(self.kvmclock)
    }

    /// [`Self::real_time`] as text, such as `2000-02-29T23:59:59Z`. The clock of the host can have been
    /// wrong, so this does not tell which of two states is newer.
    pub fn utc(&self) -> String {
        // At most 18,446,744,073, so it always fits.
        let seconds = (self.real_time / 1_000_000_000).cast_signed();
        let (year, month, day) = crate::rtc::date(seconds / 86_400);
        let (hour, minute, second) = (seconds / 3_600 % 24, seconds / 60 % 60, seconds % 60);
        format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
    }

    /// How long the guest had been stopped when the clocks were read.
    pub(crate) fn stopped(&self) -> Duration {
        Duration::from_nanos(self.stopped)
    }

    /// Sets [`Self::stopped`].
    pub(crate) fn set_stopped(&mut self, stopped: Duration) {
        self.stopped = nanoseconds(stopped).min(MAX_TIME);
    }
}

/// If a guest was stopped for longer than this, it can read wrong times just after it continues
/// ([`GuestTime::Real`]). [`Event::LongStop`] tells that.
pub const LONG_STOP: Duration = Duration::from_secs(600);

/// What the clocks of a restored guest show when it continues (D-7).
///
/// The real-time clock does not depend on this. It always shows the time of the host.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum GuestTime {
    /// The time of the save. The guest does not notice how long it was stopped, so its time of day
    /// is wrong until something corrects it.
    #[default]
    Saved,
    /// The time since the save has passed for the guest too. All clocks and timers go on by the
    /// same time, and a timer that has ended in between sends one interrupt at once. kvmclock counts
    /// this time as the guest has seen it before, which is not exact (S-T3).
    ///
    /// The time is the difference between the clocks of the two hosts, which must be synchronized.
    /// If the clock of this host is behind the one of the save, the guest continues with the time
    /// of the save, and [`Event::RealTimeWentBack`] tells it.
    Real {
        /// The restore fails if more time has passed, together with the time that the guest had
        /// been stopped before the save (`ClockState::stopped`). This finds a host whose clock is
        /// wrong.
        ///
        /// **With more than [`GuestTime::REAL`] allows, the guest can read wrong times.** When Linux
        /// 6.8 missed about 18 minutes or more, `CLOCK_MONOTONIC` was sometimes much too small just
        /// after the restore, and right again soon (S-T3). It does not matter which part of that
        /// was before the save.
        max: Duration,
    },
}

impl GuestTime {
    /// [`Self::Real`] with a limit of 10 minutes.
    pub const REAL: Self = Self::Real { max: LONG_STOP };
}

/// By how much the clocks of a restored guest are advanced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Advance {
    /// The same for all clocks and timers. kvmclock converts it ([`ClockState::advance_on_page`]).
    pub(crate) time: Duration,
    /// How far the clock of this host is behind the one of the save. `None` if it is not, or if
    /// nobody has asked for the real time.
    pub(crate) behind: Option<Duration>,
}

impl ClockState {
    /// Decides by how much the clocks are advanced if they are set now. The result is only right for
    /// this moment, and one restore must use the same one for everything (S-T3).
    pub(crate) fn advance(&self, time: GuestTime) -> Result<Advance, ClockError> {
        let now = host_clock(libc::CLOCK_REALTIME);
        #[cfg(test)]
        let now = now + nanoseconds(tests::LATER.get());
        self.advance_at(time, now)
    }

    /// `now` is the time of the host, in nanoseconds since 1970.
    fn advance_at(&self, time: GuestTime, now: u64) -> Result<Advance, ClockError> {
        let mut advance = Advance {
            time: Duration::ZERO,
            behind: None,
        };
        if let GuestTime::Real { max } = time {
            match now.checked_sub(self.real_time) {
                Some(passed) => {
                    advance.time = Duration::from_nanos(passed);
                    let stopped = self.stopped();
                    if stopped.saturating_add(advance.time) > max {
                        return Err(ClockError::TooLong {
                            passed: advance.time,
                            stopped,
                            max,
                        });
                    }
                }
                None => advance.behind = Some(Duration::from_nanos(self.real_time - now)),
            }
        }
        // `max` can be anything.
        self.check(nanoseconds(advance.time))?;
        Ok(advance)
    }
}

/// More than any clock can have if there are too many.
fn nanoseconds(time: Duration) -> u64 {
    u64::try_from(time.as_nanos()).unwrap_or(u64::MAX)
}

/// What has to be read from a stopped vCPU before the clocks of the VM ([`Vcpu::clock`]).
#[derive(Debug, Clone)]
pub struct VcpuClock {
    /// The VM, by [`VmKeepAlive::id`].
    pub(crate) vm: u64,
    pub(crate) vcpu: u32,
    /// [`Vcpu::runs`] at that time.
    pub(crate) runs: u64,
    pub(crate) tsc_offset: u64,
    /// With the timer, which goes on while the vCPU is stopped.
    pub(crate) lapic: LapicState,
    pub(crate) tsc_deadline: u64,
    /// Before and after the LAPIC was read.
    pub(crate) read: [Instant; 2],
}

/// The moment to which a [`ClockState`] belongs, and the timers at about that time.
#[derive(Debug, Clone)]
pub struct ClockMoment {
    /// Different for all moments of this process, but the same for clones.
    id: u64,
    /// Before and after the clocks were read.
    time: [Instant; 2],
    vcpus: Arc<[VcpuClock]>,
}

impl ClockMoment {
    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    /// What was read from this vCPU, and the least time that has passed from there until the
    /// moment of the clocks. `None` if the clocks belong to another VM.
    pub(crate) fn of(&self, vm: u64, vcpu: u32) -> Option<(&VcpuClock, Duration)> {
        let known = self.vcpus.iter().find(|c| (c.vm, c.vcpu) == (vm, vcpu))?;
        Some((known, self.time[0].saturating_duration_since(known.read[1])))
    }

    /// Fails if these are not the states of all vCPUs of this VM, in the order of their IDs, or
    /// if they belong to another moment. That can be in the same pause, but the timers in the
    /// states would not fit to the clocks. A vCPU that has run in between has no such state.
    pub(crate) fn check_states(&self, vm: u64, states: &[StateAtClocks]) -> Result<(), VmError> {
        if states.len() != self.vcpus.len() {
            let (vcpus, values) = (self.vcpus.len(), states.len());
            return Err(VmError::VcpuCount { vcpus, values });
        }
        let is_same = |(known, state): (&VcpuClock, &StateAtClocks)| {
            (known.vm, known.vcpu) == (vm, state.id) && state.vm() == vm
        };
        if !self.vcpus.iter().zip(states).all(is_same) {
            return Err(VmError::OtherVcpus);
        }
        if states.iter().any(|state| state.moment() != self.id) {
            return Err(VmError::OtherClocks);
        }
        Ok(())
    }
}

/// Repeats what only fails because the host is busy, but not without an end.
fn retry<T>(mut read: impl FnMut() -> Result<T, ClockError>) -> Result<T, ClockError> {
    for _ in 1..RETRIES {
        match read() {
            // The other work on this CPU needs some time.
            Err(ClockError::Imprecise { .. }) => std::thread::sleep(Duration::from_millis(1)),
            result => return result,
        }
    }
    read()
}

/// Checks that the guest would read the TSC that `frequency` and `offset` give. Whether KVM
/// scales the TSC, and how it rounds, is only known from outside (S-T2).
fn check_tsc(vcpu: &Vcpu, frequency: &TscFrequency, offset: u64) -> Result<(), ClockError> {
    #[cfg(test)]
    tests::be_too_busy(&tests::BUSY_CHECKS)?;
    let mut nanoseconds = 0;
    for _ in 0..ATTEMPTS {
        let before = host_tsc();
        let tsc = vcpu.tsc()?;
        let after = host_tsc();
        let least = frequency.scale(before);
        let cycles = tsc.wrapping_sub(offset).wrapping_sub(least);
        if cycles > frequency.scale(after).wrapping_sub(least) {
            return Err(ClockError::WrongTsc {
                vcpu: vcpu.id(),
                cycles: cycles.cast_signed(),
            });
        }
        // A long interruption would hide a wrong value.
        nanoseconds = frequency.nanoseconds(before, after).unsigned_abs();
        if nanoseconds <= MAX_ERROR {
            return Ok(());
        }
    }
    Err(ClockError::Imprecise { nanoseconds })
}

/// The clocks of the host and kvmclock at one moment.
struct Reading {
    host_tsc: u64,
    kvmclock: u64,
    real_time: u64,
    /// The clock of [`PmTimer`].
    raw_time: u64,
    kvm_has_one_clock: bool,
    /// In nanoseconds.
    error: u64,
}

impl Reading {
    fn take(vm: &VmFd, frequency: &TscFrequency) -> Result<Self, ClockError> {
        #[cfg(test)]
        tests::be_too_busy(&tests::BUSY_READINGS)?;
        let read = || vm.get_clock().map_err(kvm_error("read kvmclock"));
        let clock = read()?;
        let has_pair = clock.flags & PAIR == PAIR;
        let (host_tsc, clock, real_time, width) = if has_pair {
            (clock.host_tsc, clock, clock.realtime, 0)
        } else {
            // The guest can cause this, so it must not prevent a save (S-L1).
            let (tsc, (clock, real_time), width) =
                bracket(|| Ok((read()?, host_clock(libc::CLOCK_REALTIME))))?;
            (tsc, clock, real_time, width)
        };
        let (raw_tsc, raw_time, raw_width) = bracket(|| Ok(host_clock(libc::CLOCK_MONOTONIC_RAW)))?;
        let since = frequency.nanoseconds(raw_tsc, host_tsc);
        let error = u128::from(width.max(raw_width)) * 1_000_000 / u128::from(frequency.host_khz);
        let error = u64::try_from(error).unwrap_or(u64::MAX);
        #[cfg(test)]
        let error = tests::ERROR_OF_READINGS.get().unwrap_or(error);
        check_error(error)?;
        Ok(Self {
            host_tsc,
            kvmclock: clock.clock,
            real_time,
            raw_time: raw_time.wrapping_add_signed(since),
            kvm_has_one_clock: clock.flags & KVM_CLOCK_TSC_STABLE != 0,
            error,
        })
    }
}

fn check_error(nanoseconds: u64) -> Result<(), ClockError> {
    if nanoseconds > MAX_ERROR {
        return Err(ClockError::Imprecise { nanoseconds });
    }
    Ok(())
}

/// Reads something several times between two values of the host TSC, and keeps the result with
/// the least cycles in between. Returns the middle, the result and the cycles.
fn bracket<T>(read: impl Fn() -> Result<T, VmError>) -> Result<(u64, T, u64), VmError> {
    let attempt = || {
        let before = host_tsc();
        let result = read()?;
        // Below 0, which wraps around, if the TSCs of the host do not agree. Such a result is
        // the worst.
        let cycles = host_tsc().wrapping_sub(before);
        Ok((before.wrapping_add(cycles / 2), result, cycles))
    };
    let mut best = attempt()?;
    for _ in 1..ATTEMPTS {
        let next = attempt()?;
        if next.2 < best.2 {
            best = next;
        }
    }
    Ok(best)
}

/// The TSC of the host, not read earlier or later than its place in the code.
fn host_tsc() -> u64 {
    // SAFETY: every x86-64 CPU that runs KVM has these instructions.
    unsafe {
        _mm_lfence();
        let tsc = _rdtsc();
        _mm_lfence();
        tsc
    }
}

/// A clock of the host in nanoseconds.
pub(crate) fn host_clock(clock: libc::clockid_t) -> u64 {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `time` is valid for writes.
    let result = unsafe { libc::clock_gettime(clock, &raw mut time) };
    assert_eq!(result, 0, "every supported host has this clock");
    time.tv_sec as u64 * 1_000_000_000 + time.tv_nsec as u64
}

/// Reads all clocks for one moment. `vcpus` belong to all vCPUs, which must be stopped.
pub(crate) fn read(
    vm: &VmKeepAlive,
    vcpus: Vec<VcpuClock>,
) -> Result<(ClockState, ClockMoment), ClockError> {
    let offsets: Vec<u64> = vcpus.iter().map(|vcpu| vcpu.tsc_offset).collect();
    let before = Instant::now();
    let frequency = vm.tsc_frequency().ok_or(ClockError::UnknownFrequency)?;
    let reading = Reading::take(vm.fd(), &frequency)?;
    static NEXT_ID: AtomicU64 = AtomicU64::new(0);
    let moment = ClockMoment {
        id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
        time: [before, Instant::now()],
        vcpus: vcpus.into(),
    };
    let host_tsc = frequency.scale(reading.host_tsc);
    let state = ClockState {
        kvmclock: reading.kvmclock,
        tsc: offsets.iter().map(|o| host_tsc.wrapping_add(*o)).collect(),
        tsc_khz: frequency.guest_khz,
        host_khz: frequency.host_khz,
        tsc_was_scaled: frequency.ratio.is_some(),
        pm_timer: vm.pm_timer().elapsed_at(reading.raw_time),
        real_time: reading.real_time,
        stopped: 0,
        was_common: reading.kvm_has_one_clock && all_equal(&offsets),
        tsc_offsets: offsets,
        error: reading.error,
    };
    Ok((state, moment))
}

/// Sets all clocks to the time `advance` after the saved values ([`ClockState::check`]), before any
/// vCPU has run (step 5 of S-L2). They go on from here, although the vCPUs do not run yet.
///
/// Returns whether the vCPUs will share one clock, a time at which the clocks already had the
/// saved values or more, and how far from the same moment they can be, in nanoseconds.
pub(crate) fn set(
    vm: &VmKeepAlive,
    vcpus: &[&Vcpu],
    state: &ClockState,
    pages: &GuestPages,
    advance: Duration,
) -> Result<(ClockStatus, Instant, u64), ClockError> {
    // Names all fields, so that none can be forgotten.
    let ClockState {
        // `check` returns both.
        kvmclock: _,
        pm_timer: _,
        tsc,
        tsc_khz,
        host_khz,
        tsc_was_scaled,
        real_time: _,
        stopped: _,
        tsc_offsets: _,
        // `ahead_on` uses it.
        was_common: _,
        error: _,
    } = state;
    let frequency = vm.tsc_frequency().ok_or(ClockError::UnknownFrequency)?;
    if tsc.len() != vcpus.len() {
        let (vcpus, values) = (vcpus.len(), tsc.len());
        return Err(VmError::VcpuCount { vcpus, values }.into());
    }
    if *tsc_khz != frequency.guest_khz {
        return Err(ClockError::WrongFrequency {
            vm: frequency.guest_khz,
            saved: *tsc_khz,
        });
    }
    let advance = nanoseconds(advance);
    let (kvmclock, pm_timer) = state.restored_values(pages, advance)?;

    // KVM returns the TSC of the host only while all offsets are the same.
    write_first_offset(vcpus)?;
    set_kvmclock(vm.fd(), kvmclock)?;
    // Before the clocks are read, which can need many attempts.
    let since = Instant::now();
    let reading = retry(|| Reading::take(vm.fd(), &frequency))?;
    // The time that has passed since kvmclock was set.
    let elapsed = reading.kvmclock.saturating_sub(kvmclock);
    let host_tsc = frequency.scale(reading.host_tsc);
    // As fast as the TSC was before the save, because the guest knows it like that (S-T3).
    let khz = real_khz(*tsc_khz, *host_khz, *tsc_was_scaled);
    let cycles = cycles(advance + elapsed, khz) as u64;
    for (vcpu, tsc) in vcpus.iter().zip(tsc) {
        // Different values stay different.
        let now = tsc.wrapping_add(cycles);
        let offset = now.wrapping_sub(host_tsc);
        vcpu.set_tsc_offset(offset)?;
        retry(|| check_tsc(vcpu, &frequency, offset))?;
    }
    vm.pm_timer().set(reading.raw_time, pm_timer + elapsed);
    let same_tsc_offset = all_equal(tsc);
    let status = ClockStatus {
        same_tsc_offset,
        // KVM finds out about different offsets when a vCPU runs.
        kvm_has_one_clock: reading.kvm_has_one_clock && same_tsc_offset,
    };
    Ok((status, since, reading.error))
}

#[cfg(test)]
pub(crate) use tests::{ERROR_OF_READINGS, LATER, fail_readings, read_clocks, read_clocks_of};

#[cfg(test)]
mod tests;
