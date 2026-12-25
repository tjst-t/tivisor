//! How the clocks of a VM behave on the real KVM when they are saved and restored
//! (S-T1, S-T2, S-L1, S-L2).
//!
//! These tests use KVM directly and none of the code of tivisor. The short ones check what the
//! design relies on. The long ones only measure, and only if they are asked to:
//!
//! ```text
//! TIVISOR_MEASURE=1 cargo test --release --test clock_probe -- --ignored --nocapture --test-threads=1
//! ```
//!
//! `CLOCK_PROBE_LOAD=<threads>` adds busy threads to a measurement.

use std::arch::x86_64::{__cpuid, _mm_lfence, _rdtsc};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use kvm_bindings::{
    KVM_CAP_ENFORCE_PV_FEATURE_CPUID, KVM_CAP_VM_TSC_CONTROL, KVM_CLOCK_HOST_TSC,
    KVM_CLOCK_REALTIME, KVM_CLOCK_TSC_STABLE, KVM_MAX_CPUID_ENTRIES, KVM_MP_STATE_RUNNABLE,
    KVM_VCPU_TSC_CTRL, KVM_VCPU_TSC_OFFSET, Msrs, kvm_clock_data, kvm_device_attr, kvm_enable_cap,
    kvm_mp_state, kvm_msr_entry, kvm_regs, kvm_userspace_memory_region,
};
use kvm_ioctls::{Cap, Kvm, VcpuExit, VcpuFd, VmFd};

#[macro_use]
mod common;
#[path = "common/measure.rs"]
mod measure;

const RAM_SIZE: usize = 0x1_0000;
const CODE: u64 = 0x1000;
/// The kvmclock page of each vCPU, 64 bytes apart.
const CLOCKS: u64 = 0x2000;
/// The TSC that each vCPU has read, 64 bytes apart.
const TIMES: u64 = 0x3000;
const FAULT_HANDLER: u64 = 0x4000;
const TIMER_HANDLER: u64 = 0x5000;

const TIME_PORT: u16 = 0x10;
const FAULT_PORT: u16 = 0x11;
const TIMER_PORT: u16 = 0x12;

const TIMER_VECTOR: u8 = 0x40;

const MSR_TSC: u32 = 0x10;
const MSR_KVMCLOCK_OLD: u32 = 0x12;
const MSR_TSC_ADJUST: u32 = 0x3b;
const MSR_KVMCLOCK: u32 = 0x4b56_4d01;

/// How early a restored timer may fire, in ns.
const EARLIEST: f64 = -1_000.0;

/// The bits of `KVM_GET_CLOCK` that show one clock for all vCPUs.
const PAIR: u32 = KVM_CLOCK_TSC_STABLE | KVM_CLOCK_REALTIME | KVM_CLOCK_HOST_TSC;

const SET_TSC_KHZ: libc::c_ulong = 0xaea2;
const SET_DEVICE_ATTR: libc::c_ulong = 0x4018_aee1;
const GET_DEVICE_ATTR: libc::c_ulong = 0x4018_aee2;

// Writes an MSR, then reports its TSC each time it runs.
machine_code!(
    write_msr_then_report,
    ".code16",
    "wrmsr",
    "2: rdtsc",
    "mov [di], eax",
    "mov [di+4], edx",
    "out 0x10, al",
    "jmp 2b",
);
machine_code!(fault, ".code16", "out 0x11, al");
machine_code!(
    timer,
    ".code16",
    "rdtsc",
    "mov [di], eax",
    "mov [di+4], edx",
    "out 0x12, al",
);
machine_code!(spin, ".code16", "sti", "2: jmp 2b");
machine_code!(halt, ".code16", "sti", "2: hlt", "jmp 2b");

/// The host TSC, not read earlier or later than its place in the code.
fn host_tsc() -> u64 {
    // SAFETY: every x86-64 CPU that runs KVM has these instructions.
    unsafe {
        _mm_lfence();
        let tsc = _rdtsc();
        _mm_lfence();
        tsc
    }
}

fn realtime() -> u64 {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `time` is valid for the call to write to.
    let result = unsafe { libc::clock_gettime(libc::CLOCK_REALTIME, &raw mut time) };
    assert_eq!(result, 0);
    time.tv_sec as u64 * 1_000_000_000 + time.tv_nsec as u64
}

/// Guest memory. KVM writes to it while a vCPU runs, so it is only accessed by copies.
struct Ram(*mut u8);

impl Ram {
    fn new() -> Self {
        // SAFETY: a new private mapping, at an address that the kernel selects.
        let start = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                RAM_SIZE,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        assert_ne!(start, libc::MAP_FAILED);
        Self(start.cast())
    }

    fn write(&self, address: u64, data: &[u8]) {
        let offset = usize::try_from(address).unwrap();
        assert!(offset + data.len() <= RAM_SIZE);
        // SAFETY: the range is inside the mapping, and no vCPU runs now.
        unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), self.0.add(offset), data.len()) }
    }

    fn read<const N: usize>(&self, address: u64) -> [u8; N] {
        let offset = usize::try_from(address).unwrap();
        assert!(offset + N <= RAM_SIZE);
        let mut data = [0; N];
        // SAFETY: the range is inside the mapping, and no vCPU runs now.
        unsafe { std::ptr::copy_nonoverlapping(self.0.add(offset), data.as_mut_ptr(), N) }
        data
    }
}

impl Drop for Ram {
    fn drop(&mut self) {
        // SAFETY: the mapping belongs to this value. The VM is already gone (`Guest`).
        unsafe { libc::munmap(self.0.cast(), RAM_SIZE) };
    }
}

/// One moment in the clocks of a guest.
#[derive(Clone, Copy, Debug)]
struct Moment {
    kvmclock: u64,
    /// The TSC of the guest.
    tsc: u64,
}

impl Moment {
    /// How much kvmclock has moved against the TSC since `before`, in ns.
    fn change_since(self, before: Self, khz: u32) -> f64 {
        let clock = i128::from(self.kvmclock) - i128::from(before.kvmclock);
        let cycles = i128::from(self.tsc.wrapping_sub(before.tsc).cast_signed());
        let ps = clock * 1_000 - cycles * 1_000_000_000 / i128::from(khz);
        ps as f64 / 1_000.0
    }
}

/// How the frequency of the TSC is set.
#[derive(Clone, Copy, Debug)]
enum Frequency {
    Default,
    Vm(u32),
    Vcpu(u32),
}

// The order of the fields matters: the memory must outlive the VM.
struct Guest {
    vcpus: Vec<VcpuFd>,
    vm: VmFd,
    ram: Ram,
    /// For each vCPU, [`Guest::page_delay`] of the last run in which KVM wrote its page.
    page_delays: Vec<f64>,
}

/// Why there can be no pair, although all vCPUs have the same offset.
const NEEDS_TSC: &str = "is the clocksource of this host the TSC?";

/// What a restore needs.
#[derive(Clone, Debug)]
struct Saved {
    kvmclock: u64,
    /// The TSC of each vCPU at the moment of `kvmclock`.
    tsc: Vec<u64>,
    /// The frequency that was set, and the one that the TSC really had.
    khz: u32,
    real_khz: u32,
}

/// What `KVM_GET_CLOCK` said in the steps of a restore.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Steps {
    created: u32,
    one_offset: u32,
    clock_set: u32,
    offsets_set: u32,
}

impl Guest {
    fn new(vcpus: u32) -> Self {
        Self::with(vcpus, Frequency::Default, false)
    }

    fn with(vcpus: u32, frequency: Frequency, enforce_cpuid: bool) -> Self {
        let kvm = Kvm::new().expect("these tests need /dev/kvm");
        let vm = loop {
            match kvm.create_vm() {
                Err(e) if e.errno() == libc::EINTR => {}
                vm => break vm.unwrap(),
            }
        };
        vm.set_tss_address(0xfffb_d000).unwrap();
        vm.create_irq_chip().unwrap();
        if let Frequency::Vm(khz) = frequency {
            vm_set_tsc_khz(&vm, khz).unwrap();
        }
        let ram = Ram::new();
        let region = kvm_userspace_memory_region {
            memory_size: RAM_SIZE as u64,
            userspace_addr: ram.0 as u64,
            ..Default::default()
        };
        // SAFETY: the mapping lives until the VM is gone.
        unsafe { vm.set_user_memory_region(region) }.unwrap();
        ram.write(FAULT_HANDLER, fault());
        ram.write(TIMER_HANDLER, timer());
        for vector in 0..0x20 {
            ram.write(vector * 4, &(FAULT_HANDLER as u32).to_le_bytes());
        }
        let timer = u64::from(TIMER_VECTOR) * 4;
        ram.write(timer, &(TIMER_HANDLER as u32).to_le_bytes());

        let mut cpuid = kvm.get_supported_cpuid(KVM_MAX_CPUID_ENTRIES).unwrap();
        for entry in cpuid.as_mut_slice() {
            match entry.function {
                // No TSC deadline timer. A hypervisor is present.
                1 => entry.ecx = entry.ecx & !(1 << 24) | 1 << 31,
                // Only the new MSRs of kvmclock.
                0x4000_0001 if enforce_cpuid => entry.eax &= !1,
                _ => {}
            }
        }
        let vcpus: Vec<_> = (0..vcpus)
            .map(|id| {
                let vcpu = vm.create_vcpu(id.into()).unwrap();
                if let Frequency::Vcpu(khz) = frequency {
                    vcpu.set_tsc_khz(khz).unwrap();
                }
                if enforce_cpuid {
                    let cap = kvm_enable_cap {
                        cap: KVM_CAP_ENFORCE_PV_FEATURE_CPUID,
                        args: [1, 0, 0, 0],
                        ..Default::default()
                    };
                    vcpu.enable_cap(&cap).unwrap();
                }
                vcpu.set_cpuid2(&cpuid).unwrap();
                let runnable = kvm_mp_state {
                    mp_state: KVM_MP_STATE_RUNNABLE,
                };
                vcpu.set_mp_state(runnable).unwrap();
                let mut special = vcpu.get_sregs().unwrap();
                special.cs.selector = 0;
                special.cs.base = 0;
                vcpu.set_sregs(&special).unwrap();
                vcpu
            })
            .collect();
        Self {
            page_delays: vec![0.0; vcpus.len()],
            vcpus,
            vm,
            ram,
        }
    }

    /// Puts a vCPU at the start of the code.
    fn start(&self, vcpu: usize, code: &[u8], change: impl FnOnce(&mut kvm_regs)) {
        self.ram.write(CODE, code);
        let mut regs = kvm_regs {
            rip: CODE,
            rflags: 2,
            rsp: 0x8000,
            rdi: TIMES + 64 * vcpu as u64,
            ..Default::default()
        };
        change(&mut regs);
        self.vcpus[vcpu].set_regs(&regs).unwrap();
    }

    /// Runs until the guest writes to a port.
    fn run(&mut self, vcpu: usize) -> u16 {
        let version = self.page_version(vcpu);
        let before = host_tsc();
        let port = loop {
            match self.vcpus[vcpu].run() {
                Ok(VcpuExit::IoOut(port, _)) => break port,
                Ok(exit) => panic!("{exit:?}"),
                Err(e) if matches!(e.errno(), libc::EINTR | libc::EAGAIN) => {}
                Err(e) => panic!("{e}"),
            }
        };
        let after = host_tsc();
        if self.page_version(vcpu) != version {
            self.page_delays[vcpu] = self.page_delay(vcpu, before, after);
        }
        port
    }

    fn page_version(&self, vcpu: usize) -> u32 {
        u32::from_le_bytes(self.ram.read(CLOCKS + 64 * vcpu as u64))
    }

    /// How much too late the kvmclock in the page can be, in ns, after a run between two values
    /// of the host TSC that wrote the page and in which the guest has read its TSC.
    ///
    /// Without a common clock, KVM reads the TSC and then the time for each page. If something
    /// interrupts the CPU in between, the page has a later time for that TSC. In a VM, this can
    /// be the hypervisor below, which can take any time. Both readings are before the guest runs,
    /// so the guest can bound the time between them.
    fn page_delay(&self, vcpu: usize, before: u64, after: u64) -> f64 {
        let khz = self.khz();
        if is_scaled(khz, host_khz()) {
            return f64::INFINITY; // not needed yet
        }
        let offset = self.offset(vcpu);
        let host = |address| {
            let tsc = u64::from_le_bytes(self.ram.read(address));
            tsc.wrapping_sub(offset)
        };
        let page = host(CLOCKS + 64 * vcpu as u64 + 8);
        let guest = host(TIMES + 64 * vcpu as u64);
        if page < before {
            return 0.0; // from the common clock, which KVM reads at one moment
        }
        // KVM can write the page again after the guest has read its TSC.
        ns(if page <= guest { guest } else { after } - page, khz)
    }

    /// Returns whether the guest could write the MSR.
    fn guest_writes(&mut self, vcpu: usize, msr: u32, value: u64) -> bool {
        self.start(vcpu, write_msr_then_report(), |r| {
            r.rcx = msr.into();
            r.rax = value & 0xffff_ffff;
            r.rdx = value >> 32;
        });
        match self.run(vcpu) {
            TIME_PORT => true,
            FAULT_PORT => false,
            port => panic!("{port:#x}"),
        }
    }

    fn start_kvmclock(&mut self, vcpu: usize, msr: u32) -> bool {
        self.guest_writes(vcpu, msr, (CLOCKS + 64 * vcpu as u64) | 1)
    }

    /// Runs every vCPU for a moment.
    fn run_all(&mut self) {
        for vcpu in 0..self.vcpus.len() {
            assert_eq!(self.run(vcpu), TIME_PORT);
        }
    }

    fn start_all_kvmclocks(&mut self) {
        for vcpu in 0..self.vcpus.len() {
            assert!(self.start_kvmclock(vcpu, MSR_KVMCLOCK));
        }
        self.run_all();
    }

    /// The clocks as the guest sees them: the last TSC it read, and the kvmclock that it
    /// calculates from that.
    fn seen(&self, vcpu: usize) -> Moment {
        let tsc = u64::from_le_bytes(self.ram.read(TIMES + 64 * vcpu as u64));
        let page: [u8; 32] = self.ram.read(CLOCKS + 64 * vcpu as u64);
        let u64_at = |at: usize| u64::from_le_bytes(page[at..at + 8].try_into().unwrap());
        let version = u32::from_le_bytes(page[..4].try_into().unwrap());
        assert!(version != 0 && version.is_multiple_of(2), "{version}");
        let multiplier = u32::from_le_bytes(page[24..28].try_into().unwrap());
        let shift = page[28].cast_signed();
        // Below 0 if KVM has written the page again after the guest has read its TSC.
        let cycles = i128::from(tsc) - i128::from(u64_at(8));
        let shifted = if shift < 0 {
            cycles >> -shift
        } else {
            cycles << shift
        };
        let ns = (shifted * i128::from(multiplier)) >> 32;
        Moment {
            kvmclock: u64_at(16).checked_add_signed(ns as i64).unwrap(),
            tsc,
        }
    }

    /// The frequency of the TSC that kvmclock tells the guest.
    fn seen_khz(&self, vcpu: usize) -> f64 {
        let page: [u8; 32] = self.ram.read(CLOCKS + 64 * vcpu as u64);
        let multiplier = u32::from_le_bytes(page[24..28].try_into().unwrap());
        let ns = f64::from(multiplier) * 2f64.powi(i32::from(page[28].cast_signed()) - 32);
        1e6 / ns
    }

    fn clock(&self) -> kvm_clock_data {
        self.vm.get_clock().unwrap()
    }

    fn flags(&self) -> u32 {
        self.clock().flags
    }

    fn offset(&self, vcpu: usize) -> u64 {
        let mut offset = 0;
        self.offset_call(vcpu, GET_DEVICE_ATTR, &mut offset);
        offset
    }

    fn set_offset(&self, vcpu: usize, mut offset: u64) {
        self.offset_call(vcpu, SET_DEVICE_ATTR, &mut offset);
    }

    /// kvm-ioctls has these calls for a vCPU only on Arm.
    fn offset_call(&self, vcpu: usize, call: libc::c_ulong, offset: &mut u64) {
        let attribute = kvm_device_attr {
            flags: 0,
            group: KVM_VCPU_TSC_CTRL,
            attr: KVM_VCPU_TSC_OFFSET.into(),
            addr: &raw mut *offset as u64,
        };
        // SAFETY: KVM reads the attribute, and reads or writes the 8 bytes of `offset`.
        let result =
            unsafe { libc::ioctl(self.vcpus[vcpu].as_raw_fd(), call, &raw const attribute) };
        assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
    }

    fn offsets(&self) -> Vec<u64> {
        (0..self.vcpus.len()).map(|v| self.offset(v)).collect()
    }

    fn msr(&self, vcpu: usize, index: u32) -> u64 {
        let entry = kvm_msr_entry {
            index,
            ..Default::default()
        };
        let mut msrs = Msrs::from_entries(&[entry]).unwrap();
        assert_eq!(self.vcpus[vcpu].get_msrs(&mut msrs).unwrap(), 1);
        msrs.as_slice()[0].data
    }

    fn khz(&self) -> u32 {
        self.vcpus[0].get_tsc_khz().unwrap()
    }

    /// Saves with the pair of KVM.
    fn save(&self) -> Saved {
        let clock = self.clock();
        assert_eq!(clock.flags & PAIR, PAIR, "{NEEDS_TSC}");
        self.saved_at(clock.clock, clock.host_tsc)
    }

    fn saved_at(&self, kvmclock: u64, host_tsc: u64) -> Saved {
        let khz = self.khz();
        let host_khz = host_khz();
        let tsc = scaled(host_tsc, khz, host_khz);
        let offsets = self.offsets().into_iter();
        Saved {
            kvmclock,
            tsc: offsets.map(|offset| tsc.wrapping_add(offset)).collect(),
            khz,
            real_khz: if is_scaled(khz, host_khz) {
                khz
            } else {
                host_khz
            },
        }
    }

    /// Step 5 of S-L2: one offset, kvmclock, the pair of this host, and the final offsets.
    ///
    /// Without the pair of KVM, or with `own_pair`, makes one as for a save. Also returns the
    /// width of its bracket, in ns.
    fn restore(&self, saved: &Saved, host_khz: u32, own_pair: bool) -> (Steps, Option<f64>) {
        let created = self.flags();
        let provisional = self.offset(0);
        for vcpu in 0..self.vcpus.len() {
            self.set_offset(vcpu, provisional);
        }
        let one_offset = self.flags();
        self.set_kvmclock(saved.kvmclock);
        let mut pair = self.clock();
        let clock_set = pair.flags;
        let mut width = None;
        if own_pair || clock_set & PAIR != PAIR {
            let bracket = Bracket::best(self, 10);
            pair = bracket.clock;
            pair.host_tsc = bracket.middle();
            width = Some(ns(bracket.width(), host_khz));
        }
        let elapsed = u128::from(pair.clock - saved.kvmclock);
        let cycles = elapsed * u128::from(saved.real_khz) / 1_000_000;
        let host = scaled(pair.host_tsc, saved.khz, host_khz);
        for (vcpu, tsc) in saved.tsc.iter().enumerate() {
            let now = tsc.wrapping_add(cycles as u64);
            self.set_offset(vcpu, now.wrapping_sub(host));
        }
        let steps = Steps {
            created,
            one_offset,
            clock_set,
            offsets_set: self.flags(),
        };
        (steps, width)
    }

    /// Does not pass a real time, so that KVM does not advance the clock.
    fn set_kvmclock(&self, clock: u64) {
        let clock = kvm_clock_data {
            clock,
            ..Default::default()
        };
        self.vm.set_clock(&clock).unwrap();
    }
}

/// `KVM_SET_TSC_KHZ` for the whole VM, which kvm-ioctls does not have.
fn vm_set_tsc_khz(vm: &VmFd, khz: u32) -> std::io::Result<()> {
    // SAFETY: this call takes a number and no pointer.
    let result = unsafe { libc::ioctl(vm.as_raw_fd(), SET_TSC_KHZ, libc::c_ulong::from(khz)) };
    match result {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error()),
    }
}

/// The largest difference that KVM does not correct. The host can change it.
static TOLERANCE_PPM: LazyLock<u32> = LazyLock::new(|| {
    let text = std::fs::read_to_string("/sys/module/kvm/parameters/tsc_tolerance_ppm");
    text.unwrap().trim().parse().unwrap()
});

/// Whether KVM lets the CPU scale the TSC for this difference.
fn is_scaled(khz: u32, host_khz: u32) -> bool {
    let limit = |parts: u32| (u64::from(host_khz) * u64::from(parts) / 1_000_000) as u32;
    let tolerance = *TOLERANCE_PPM;
    !(limit(1_000_000u32.saturating_sub(tolerance))..=limit(1_000_000u32.saturating_add(tolerance)))
        .contains(&khz)
}

/// A host TSC at the frequency of the guest.
fn scaled(tsc: u64, khz: u32, host_khz: u32) -> u64 {
    if !is_scaled(khz, host_khz) {
        return tsc;
    }
    // The bits of the ratio after the point: "TSC multiplier" of VMX, "TSC Ratio MSR" of SVM.
    let is_intel = __cpuid(0).ebx == u32::from_le_bytes(*b"Genu");
    let bits = if is_intel { 48 } else { 32 };
    let ratio = (u128::from(khz) << bits) / u128::from(host_khz);
    ((u128::from(tsc) * ratio) >> bits) as u64
}

/// Whether this host can give a guest another frequency. If not, says what is skipped.
fn can_scale(skipped: &str) -> bool {
    let can = Kvm::new().unwrap().check_extension(Cap::TscControl);
    if !can {
        println!("skipped, because this host has no TSC scaling: {skipped}");
    }
    can
}

fn host_khz() -> u32 {
    static KHZ: LazyLock<u32> = LazyLock::new(|| Guest::new(1).khz());
    *KHZ
}

/// The narrowest pair that user space can get by itself.
#[derive(Clone, Copy, Debug)]
struct Bracket {
    before: u64,
    after: u64,
    clock: kvm_clock_data,
    realtime: u64,
}

impl Bracket {
    fn take(guest: &Guest) -> Self {
        let before = host_tsc();
        let clock = guest.clock();
        let realtime = realtime();
        let after = host_tsc();
        Self {
            before,
            after,
            clock,
            realtime,
        }
    }

    fn best(guest: &Guest, count: usize) -> Self {
        let all = (0..count).map(|_| Self::take(guest));
        all.min_by_key(|b| b.width()).unwrap()
    }

    fn width(&self) -> u64 {
        self.after - self.before
    }

    fn middle(&self) -> u64 {
        self.before + self.width() / 2
    }
}

fn ns(cycles: u64, khz: u32) -> f64 {
    cycles as f64 * 1e6 / f64::from(khz)
}

/// Prints the spread of absolute values, and the extremes with their signs.
fn report(name: &str, values: &[f64]) {
    let mut sizes: Vec<f64> = values.iter().map(|v| v.abs()).collect();
    sizes.sort_by(f64::total_cmp);
    let at = |part: f64| sizes[((sizes.len() - 1) as f64 * part) as usize];
    let min = values.iter().copied().fold(f64::INFINITY, f64::min);
    let max = values.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    println!(
        "{name}: n={} |50%|={:.1} |90%|={:.1} |99%|={:.1} |99.9%|={:.1} |max|={:.1} \
         (from {min:.1} to {max:.1}) ns",
        sizes.len(),
        at(0.5),
        at(0.9),
        at(0.99),
        at(0.999),
        at(1.0),
    );
}

/// Counts equal values.
fn counts<T: Ord + Clone>(values: impl IntoIterator<Item = T>) -> Vec<(T, usize)> {
    let mut counts = std::collections::BTreeMap::new();
    for value in values {
        *counts.entry(value).or_insert(0) += 1;
    }
    counts.into_iter().collect()
}

fn load_average() -> String {
    let text = std::fs::read_to_string("/proc/loadavg").unwrap();
    text.split(' ').take(3).collect::<Vec<_>>().join(" ")
}

/// Busy threads during a measurement.
struct Load {
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

impl Load {
    fn from_environment() -> Self {
        let count = std::env::var("CLOCK_PROBE_LOAD").map_or(0, |n| n.parse().unwrap());
        println!(
            "added load: {count} threads, load average: {}",
            load_average()
        );
        let stop = Arc::new(AtomicBool::new(false));
        let threads = (0..count)
            .map(|_| {
                let stop = Arc::clone(&stop);
                std::thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        std::hint::spin_loop();
                    }
                })
            })
            .collect();
        Self { stop, threads }
    }
}

impl Drop for Load {
    fn drop(&mut self) {
        println!("load average at the end: {}", load_average());
        self.stop.store(true, Ordering::Relaxed);
        for thread in self.threads.drain(..) {
            thread.join().unwrap();
        }
    }
}

/// What makes a VM differ from one with the same clock on all vCPUs.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Trouble {
    /// The guest moves the TSC of one vCPU. KVM still gives the pair.
    GuestMovesTsc,
    /// The VMM writes different offsets, as it does in the restore of the guest above.
    DifferentOffsets,
    /// vCPU 0 uses the old MSR of kvmclock.
    OldKvmclock,
}

impl Trouble {
    const ALL: [Self; 3] = [
        Self::GuestMovesTsc,
        Self::DifferentOffsets,
        Self::OldKvmclock,
    ];

    fn cause(self, guest: &mut Guest) {
        const CYCLES: u64 = 1_000_000;
        match self {
            Self::GuestMovesTsc => assert!(guest.guest_writes(1, MSR_TSC_ADJUST, CYCLES)),
            Self::DifferentOffsets => {
                guest.set_offset(1, guest.offset(1).wrapping_add(CYCLES));
            }
            Self::OldKvmclock => assert!(guest.start_kvmclock(0, MSR_KVMCLOCK_OLD)),
        }
        guest.run_all();
        let pair = guest.flags() & PAIR;
        assert_eq!(pair, self.pair(), "{self:?}");
    }

    fn pair(self) -> u32 {
        if self == Self::GuestMovesTsc { PAIR } else { 0 }
    }
}

const CHAIN_VCPUS: usize = 4;

/// Restores into new VMs in a chain. Returns the changes of each restore, by the pair of KVM and
/// by what every guest CPU sees, the changes over the whole chain, and the flags.
struct Chain {
    /// From the start of the old VM to the last look at the new one.
    times: Vec<Duration>,
    by_pair: Vec<f64>,
    /// Of all vCPUs.
    by_guest: Vec<[f64; CHAIN_VCPUS]>,
    total: Vec<f64>,
    /// How often KVM did not give the pair to the new VM.
    own_pairs: usize,
    steps: Vec<(Steps, u32)>,
}

fn restore_in_a_chain(count: usize, frequency: Frequency, pause: Duration) -> Chain {
    const VCPUS: u32 = CHAIN_VCPUS as u32;
    let host_khz = host_khz();
    let mut started = Instant::now();
    let mut guest = Guest::with(VCPUS, frequency, false);
    guest.start_all_kvmclocks();
    let first = guest.seen(0);
    let mut chain = Chain {
        times: Vec::new(),
        by_pair: Vec::new(),
        by_guest: Vec::new(),
        total: Vec::new(),
        own_pairs: 0,
        steps: Vec::new(),
    };
    let moment = |clock: &kvm_clock_data, offset: u64, khz| Moment {
        kvmclock: clock.clock,
        tsc: scaled(clock.host_tsc, khz, host_khz).wrapping_add(offset),
    };
    for _ in 0..count {
        guest.run_all();
        let seen: Vec<Moment> = (0..VCPUS as usize).map(|v| guest.seen(v)).collect();
        let saved = guest.save();
        let khz = saved.khz;
        let before = Moment {
            kvmclock: saved.kvmclock,
            tsc: saved.tsc[0],
        };
        std::thread::sleep(pause);
        let next_started = Instant::now();
        let mut next = Guest::with(VCPUS, frequency, false);
        assert_eq!(next.khz(), khz);
        let (steps, own_pair) = next.restore(&saved, host_khz, false);
        chain.own_pairs += usize::from(own_pair.is_some());
        next.start_all_kvmclocks();
        let after = next.clock();
        chain.times.push(started.elapsed());
        started = next_started;
        chain.steps.push((steps, after.flags));
        assert_eq!(after.flags & PAIR, PAIR, "{NEEDS_TSC}");
        let after = moment(&after, next.offset(0), khz);
        chain.by_pair.push(after.change_since(before, khz));
        let change = |vcpu| {
            let (now, seen): (Moment, Moment) = (next.seen(vcpu), seen[vcpu]);
            assert!(now.kvmclock > seen.kvmclock && now.tsc > seen.tsc);
            now.change_since(seen, khz)
        };
        chain.by_guest.push(std::array::from_fn(change));
        chain.total.push(next.seen(0).change_since(first, khz));
        guest = next;
    }
    chain
}

/// What the vCPUs of such a guest see after it was saved and restored. In ns.
struct Restored {
    /// Of the bracket, or 0 with the pair of KVM.
    width: f64,
    vcpus: Vec<Change>,
}

struct Change {
    /// Of kvmclock against the TSC.
    change: f64,
    /// [`Guest::page_delay`] before the save and after the restore.
    delays: [f64; 2],
}

impl Restored {
    /// By how much the changes are larger than the inexact readings can explain. Below 0 if they
    /// are smaller.
    fn unexplained(&self) -> f64 {
        let vcpus = self.vcpus.iter().map(|c| {
            let [old, new] = c.delays;
            (c.change - new).max(-c.change - old) - self.width / 2.0
        });
        vcpus.fold(f64::NEG_INFINITY, f64::max)
    }

    fn largest_change(&self) -> f64 {
        self.vcpus
            .iter()
            .map(|c| c.change.abs())
            .fold(0.0, f64::max)
    }
}

impl std::fmt::Display for Restored {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "width {:.0} ns", self.width)?;
        for (vcpu, Change { change, delays }) in self.vcpus.iter().enumerate() {
            write!(
                f,
                "; vCPU {vcpu}: {change:.0} ns, page delays {delays:.0?} ns"
            )?;
        }
        Ok(())
    }
}

/// Saves such a guest and restores it.
fn restore_with(trouble: Trouble, tries: usize, host_khz: u32) -> Restored {
    const VCPUS: usize = 2;
    let mut guest = Guest::new(VCPUS as u32);
    guest.start_all_kvmclocks();
    trouble.cause(&mut guest);
    let seen: Vec<Moment> = (0..VCPUS).map(|v| guest.seen(v)).collect();
    std::thread::sleep(Duration::from_millis(1));
    let (saved, width) = if trouble.pair() == PAIR {
        (guest.save(), 0)
    } else {
        let bracket = Bracket::best(&guest, tries);
        let saved = guest.saved_at(bracket.clock.clock, bracket.middle());
        (saved, bracket.width())
    };

    let mut next = Guest::new(VCPUS as u32);
    let (steps, own_pair) = next.restore(&saved, host_khz, false);
    // The new VM has the pair, whatever the guest did before.
    assert_eq!(own_pair, None, "{steps:?}, {NEEDS_TSC}");
    for vcpu in 0..VCPUS {
        let old = trouble == Trouble::OldKvmclock && vcpu == 0;
        let msr = if old { MSR_KVMCLOCK_OLD } else { MSR_KVMCLOCK };
        assert!(next.start_kvmclock(vcpu, msr));
    }
    next.run_all();
    assert_eq!(next.flags() & PAIR, 0, "{trouble:?}");
    let distance = |g: &Guest| g.offset(1).wrapping_sub(g.offset(0));
    assert_eq!(distance(&next), distance(&guest));
    let vcpus = (0..VCPUS).map(|v| Change {
        change: next.seen(v).change_since(seen[v], saved.khz),
        delays: [guest.page_delays[v], next.page_delays[v]],
    });
    Restored {
        width: ns(width, host_khz),
        vcpus: vcpus.collect(),
    }
}

/// The order in which the TSC and the LAPIC are restored.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Order {
    TscFirst,
    LapicFirst,
}

#[derive(Clone, Copy, Debug)]
struct Timer {
    halted: bool,
    periodic: bool,
    order: Order,
    /// How far the restore moves the TSC of the new VM, in ns.
    moved: i64,
}

/// Restores a LAPIC timer. Returns how late it fires, and how long it took to start it, both
/// in ns by the host TSC. The time counts from before the start, so a timer that is early by
/// less than the second value may not be found.
fn restore_timer(timer: Timer, remaining: u32, host_khz: u32) -> (f64, f64) {
    let mut guest = Guest::new(1);
    let code = if timer.halted { halt() } else { spin() };
    guest.start(0, code, |_| {});
    // Leaves room for a move back.
    let offset = guest.offset(0).wrapping_add(1 << 40);
    guest.set_offset(0, offset);
    let cycles = i128::from(timer.moved) * i128::from(host_khz) / 1_000_000;
    let offset = offset.wrapping_add_signed(i64::try_from(cycles).unwrap());

    let mut lapic = guest.vcpus[0].get_lapic().unwrap();
    let mut set = |register: usize, value: u32| {
        for (at, byte) in value.to_le_bytes().into_iter().enumerate() {
            lapic.regs[register + at] = byte.cast_signed();
        }
    };
    set(0xf0, 0x1ff);
    set(
        0x320,
        u32::from(TIMER_VECTOR) | u32::from(timer.periodic) << 17,
    );
    // One tick is 1 ns: KVM's bus has 1 GHz, and this divides by 1.
    set(0x3e0, 0xb);
    set(0x380, remaining * 2);
    set(0x390, remaining);

    if timer.order == Order::TscFirst {
        guest.set_offset(0, offset);
    }
    let armed = host_tsc();
    guest.vcpus[0].set_lapic(&lapic).unwrap();
    if timer.order == Order::LapicFirst {
        guest.set_offset(0, offset);
    }
    let start = ns(host_tsc() - armed, host_khz);
    assert_eq!(guest.run(0), TIMER_PORT);
    let fired = u64::from_le_bytes(guest.ram.read(TIMES)).wrapping_sub(offset);
    let elapsed = fired.wrapping_sub(armed).cast_signed();
    let late = elapsed as f64 * 1e6 / f64::from(host_khz) - f64::from(remaining);
    (late, start)
}

/// The frequency of the TSC of a guest against the one of the host, over `time`.
fn measured_ratio(guest: &Guest, time: Duration) -> f64 {
    let sample = || {
        let one = || {
            let before = host_tsc();
            let tsc = guest.msr(0, MSR_TSC);
            let width = host_tsc() - before;
            (width, before + width / 2, tsc)
        };
        (0..50).map(|_| one()).min_by_key(|s| s.0).unwrap()
    };
    let (_, host, tsc) = sample();
    std::thread::sleep(time);
    let (_, host_end, tsc_end) = sample();
    tsc_end.wrapping_sub(tsc) as f64 / (host_end - host) as f64
}

/// Several chains, until enough restores were as quick as those of the measurement in the
/// design. On a busy host, a VM may run much longer between its start and the save.
#[test]
fn a_restore_keeps_the_difference_of_the_clocks() {
    const ENOUGH: usize = 5;
    const QUICK: Duration = Duration::from_secs(1);
    let mut frequencies = vec![Frequency::Default];
    if can_scale("a restore with 90% of the frequency") {
        frequencies.push(Frequency::Vm(host_khz() / 10 * 9));
    }
    for frequency in frequencies {
        let mut quick = 0;
        for _ in 0..20 {
            let chain = restore_in_a_chain(ENOUGH, frequency, Duration::ZERO);
            assert_eq!(chain.own_pairs, 0, "{:?}, {NEEDS_TSC}", chain.steps);
            for (at, time) in chain.times.into_iter().enumerate() {
                if time > QUICK {
                    println!("{frequency:?}: tried again after {time:?}");
                    continue;
                }
                quick += 1;
                let by_guest = chain.by_guest[at].into_iter();
                for change in by_guest.chain([chain.by_pair[at]]) {
                    assert!(change.abs() < 1_000.0, "{frequency:?}: {change} ns");
                }
            }
            if quick >= ENOUGH {
                break;
            }
        }
        assert!(quick >= ENOUGH, "this host is too busy");
    }
}

/// The largest width that was measured with 10 tries was 847 ns. In ns.
const NARROW: f64 = 1_000.0;
/// For the median of the changes in the test below, in ns.
const USUAL: f64 = 2_000.0;

#[test]
fn the_pair_and_the_differences_of_unusual_guests() {
    let khz = host_khz();
    for trouble in Trouble::ALL {
        let mut changes: Vec<_> = (0..21)
            .map(|_| {
                let start = Instant::now();
                let restored = restore_with(trouble, 10, khz);
                // The kernel knows the frequency of the TSC in whole kHz, so its other clocks
                // differ from the TSC by a part of 1 ppm.
                let drift = 1_000.0 + start.elapsed().as_nanos() as f64 / 1e6;
                assert!(restored.unexplained() < drift, "{trouble:?}: {restored}");
                restored.largest_change()
            })
            .collect();
        // Interruptions are rare, so they do not change the median, but an error in every
        // restore does.
        changes.sort_by(f64::total_cmp);
        let usual = changes[changes.len() / 2];
        assert!(usual < USUAL, "{trouble:?}: {changes:.0?} ns");
    }
}

/// As on a host where KVM does not give the pair to the new VM.
#[test]
fn a_restore_can_make_the_pair_itself() {
    let khz = host_khz();
    for _ in 0..20 {
        let mut guest = Guest::new(2);
        guest.start_all_kvmclocks();
        let seen = [guest.seen(0), guest.seen(1)];
        let mut next = Guest::new(2);
        let (_, width) = next.restore(&guest.save(), khz, true);
        let width = width.unwrap();
        if width > NARROW {
            continue;
        }
        next.start_all_kvmclocks();
        for (vcpu, seen) in seen.into_iter().enumerate() {
            let change = next.seen(vcpu).change_since(seen, khz);
            assert!(change.abs() < width, "{change} ns with {width} ns");
        }
        return;
    }
    panic!("this host is too busy");
}

/// With this, a guest cannot take the pair away before the first restore.
#[test]
fn kvm_can_refuse_the_old_kvmclock() {
    let mut guest = Guest::with(2, Frequency::Default, true);
    assert!(!guest.start_kvmclock(0, MSR_KVMCLOCK_OLD));
    guest.start_all_kvmclocks();
    assert_eq!(guest.flags() & PAIR, PAIR, "{NEEDS_TSC}");
}

#[test]
fn a_timer_restored_after_the_tsc_is_not_early() {
    let khz = host_khz();
    for (halted, periodic) in [(false, false), (false, true), (true, false), (true, true)] {
        let timer = Timer {
            halted,
            periodic,
            order: Order::TscFirst,
            moved: 3_600_000_000_000,
        };
        let (late, _) = restore_timer(timer, 5_000_000, khz);
        assert!(late > EARLIEST, "{timer:?}: {late} ns");
    }
}

/// KVM accepts a frequency close to the one of the host and reports it back, but does not
/// apply it.
#[test]
fn a_small_difference_in_frequency_is_not_applied() {
    let tolerance = *TOLERANCE_PPM;
    let host = host_khz();
    let step = |ppm: u32| (u64::from(host) * u64::from(ppm) / 1_000_000) as u32;
    let inside = host + step(tolerance / 2);
    let outside = host + step(tolerance + 100);
    let mut cases = Vec::new();
    if inside == host {
        println!("skipped, because KVM tolerates only {tolerance} ppm: a smaller difference");
    } else {
        cases.push((inside, host));
    }
    if can_scale("a larger difference is applied") {
        cases.push((outside, outside));
    }
    for (khz, real) in cases {
        for frequency in [Frequency::Vm(khz), Frequency::Vcpu(khz)] {
            let mut guest = Guest::with(2, frequency, false);
            guest.start_all_kvmclocks();
            assert_eq!(guest.khz(), khz);
            assert_eq!(guest.flags() & PAIR, PAIR, "{NEEDS_TSC}");
            // This only has to tell whether the guest has the frequency of the host.
            let limit = f64::from(khz.abs_diff(host)) / 10.0;
            let seen = guest.seen_khz(0);
            assert!(
                (seen - f64::from(real)).abs() < limit,
                "{seen} kHz, not {real} kHz"
            );
        }
    }
}

#[test]
#[ignore = "only measures"]
fn measure_restores() {
    if !measure::wanted() {
        return;
    }
    let _load = Load::from_environment();
    let slower = host_khz() / 10 * 9;
    for (name, count, frequency, pause) in [
        ("same frequency", 1_000, Frequency::Default, 0),
        (
            "same frequency, 100 ms between",
            1_000,
            Frequency::Default,
            100,
        ),
        ("90% of the frequency", 1_000, Frequency::Vm(slower), 0),
    ] {
        if matches!(frequency, Frequency::Vm(_)) && !can_scale(name) {
            continue;
        }
        let chain = restore_in_a_chain(count, frequency, Duration::from_millis(pause));
        println!("== {name}");
        report("one restore, by KVM_GET_CLOCK", &chain.by_pair);
        report("one restore, by the guest", chain.by_guest.as_flattened());
        println!(
            "one restore took up to {:?}",
            chain.times.iter().max().unwrap()
        );
        println!("the whole chain: {:.1} ns", chain.total.last().unwrap());
        println!("restores without the pair of KVM: {}", chain.own_pairs);
        for (steps, count) in counts(chain.steps) {
            println!("{count} times {steps:?}");
        }
    }
}

#[test]
#[ignore = "only measures"]
fn measure_the_drift_of_a_running_vm() {
    if !measure::wanted() {
        return;
    }
    let _load = Load::from_environment();
    let host = host_khz();
    for (name, frequency) in [
        ("same frequency", Frequency::Default),
        (
            "200 ppm more, not applied",
            Frequency::Vm(host + host / 5_000),
        ),
    ] {
        let mut guest = Guest::with(2, frequency, false);
        guest.start_all_kvmclocks();
        println!("== {name}, kvmclock says {:.3} kHz", guest.seen_khz(0));
        for seconds in [1, 10, 60] {
            // Starts from a new base.
            guest.set_kvmclock(guest.clock().clock);
            guest.run_all();
            let before = guest.seen(0);
            std::thread::sleep(Duration::from_secs(seconds));
            guest.run_all();
            let same = guest.seen(0).change_since(before, host);
            // New offsets make KVM take a new base, without a new clock value.
            let offset = guest.offset(0);
            for vcpu in 0..2 {
                guest.set_offset(vcpu, offset.wrapping_add(1));
            }
            guest.run_all();
            let new = guest.seen(0).change_since(before, host);
            println!("{seconds} s: {same:.1} ns on the same base, {new:.1} ns on a new one");
        }
    }
}

#[test]
#[ignore = "only measures"]
fn measure_brackets() {
    if !measure::wanted() {
        return;
    }
    const COUNT: usize = 10_000;
    let _load = Load::from_environment();
    let khz = host_khz();
    for trouble in [
        None,
        Some(Trouble::DifferentOffsets),
        Some(Trouble::OldKvmclock),
    ] {
        let mut guest = Guest::new(2);
        guest.start_all_kvmclocks();
        if let Some(trouble) = trouble {
            trouble.cause(&mut guest);
        }
        println!("== {trouble:?}, flags {:#x}", guest.flags());
        for tries in [1, 10] {
            let brackets: Vec<Bracket> = (0..COUNT)
                .map(|_| {
                    std::thread::sleep(Duration::from_millis(1));
                    Bracket::best(&guest, tries)
                })
                .collect();
            let widths: Vec<f64> = brackets.iter().map(|b| ns(b.width(), khz)).collect();
            report(&format!("width, best of {tries}"), &widths);
            for limit in [1e3, 2e3, 5e3, 1e4, 1e5, 1e6] {
                let over = widths.iter().filter(|w| **w > limit).count();
                print!("over {limit} ns: {over}  ");
            }
            println!();
            if trouble.is_none() {
                // KVM says when it took the pair, so the real error is known.
                let error = |b: &Bracket| {
                    let error = b.middle().wrapping_sub(b.clock.host_tsc).cast_signed();
                    error as f64 * 1e6 / f64::from(khz)
                };
                let errors: Vec<f64> = brackets.iter().map(error).collect();
                report("host TSC, error of the middle", &errors);
                let real = |b: &Bracket| b.realtime as f64 - b.clock.realtime as f64;
                let errors: Vec<f64> = brackets.iter().map(real).collect();
                report("real time, after the one of KVM", &errors);
            }
        }
    }
}

#[test]
#[ignore = "only measures"]
fn measure_restores_without_a_pair() {
    if !measure::wanted() {
        return;
    }
    let _load = Load::from_environment();
    let khz = host_khz();
    for trouble in Trouble::ALL {
        for tries in [1, 10] {
            let all: Vec<_> = (0..1_000)
                .map(|_| restore_with(trouble, tries, khz))
                .collect();
            println!("== {trouble:?}, best of {tries}");
            for limit in [1e3, 2e3, 5e3, 1e4] {
                let over = |r: &&Restored| r.vcpus.iter().any(|c| c.change.abs() > limit);
                print!("over {limit} ns: {}  ", all.iter().filter(over).count());
            }
            println!();
            report("width", &all.iter().map(|r| r.width).collect::<Vec<_>>());
            for vcpu in 0..2 {
                let of = |value: fn(&Change) -> f64| -> Vec<f64> {
                    all.iter().map(|r| value(&r.vcpus[vcpu])).collect()
                };
                report(&format!("change that vCPU {vcpu} sees"), &of(|c| c.change));
                report("  page delay before", &of(|c| c.delays[0]));
                report("  page delay after", &of(|c| c.delays[1]));
            }
            let most = all.iter().map(Restored::unexplained);
            let most = most.fold(f64::NEG_INFINITY, f64::max);
            println!("the most that is not explained: {most:.0} ns");
            let large = |r: &&Restored| {
                let large = |c: &Change| c.change.abs() > r.width / 2.0 + 5_000.0;
                r.vcpus.iter().any(large) || r.unexplained() > 200.0
            };
            for restored in all.iter().filter(large).take(20) {
                let unexplained = restored.unexplained();
                println!("  {restored}; not explained: {unexplained:.0} ns");
            }
        }
    }
}

#[test]
#[ignore = "only measures"]
fn measure_timers() {
    if !measure::wanted() {
        return;
    }
    const REMAINING: u32 = 20_000_000;
    let _load = Load::from_environment();
    let khz = host_khz();
    for periodic in [false, true] {
        for halted in [false, true] {
            for moved in [10_000_000, 3_600_000_000_000, -10_000_000] {
                for order in [Order::TscFirst, Order::LapicFirst] {
                    let timer = Timer {
                        halted,
                        periodic,
                        order,
                        moved,
                    };
                    let (late, start): (Vec<_>, Vec<_>) = (0..200)
                        .map(|_| restore_timer(timer, REMAINING, khz))
                        .unzip();
                    report(&format!("{timer:?}"), &late);
                    let early = late.iter().filter(|l| **l < EARLIEST).count();
                    println!("early: {early} of {}", late.len());
                    report("  time to start it", &start);
                }
            }
        }
    }
}

#[test]
#[ignore = "only measures"]
fn measure_frequencies() {
    if !measure::wanted() {
        return;
    }
    let _load = Load::from_environment();
    let kvm = Kvm::new().unwrap();
    let vm_control = kvm.check_extension_raw(KVM_CAP_VM_TSC_CONTROL.into());
    println!(
        "KVM_CAP_TSC_CONTROL {}, KVM_CAP_VM_TSC_CONTROL {vm_control}",
        kvm.check_extension_int(Cap::TscControl),
    );
    let host = host_khz();
    println!("the host has {host} kHz");
    let ppm = |ppm: i64| (i64::from(host) + i64::from(host) * ppm / 1_000_000) as u32;
    let mut frequencies = vec![host, host - 1, host + 1];
    for size in [10, 100, 249, 250, 251, 300, 1_000, 100_000] {
        frequencies.extend([ppm(-size), ppm(size)]);
    }
    // KVM changes its behavior at one of these.
    let limit = (u64::from(host) * u64::from(*TOLERANCE_PPM) / 1_000_000) as u32;
    for difference in limit.saturating_sub(1)..=limit + 3 {
        frequencies.extend([host - difference, host + difference]);
    }
    if !can_scale("larger differences") {
        frequencies.retain(|khz| !is_scaled(*khz, host));
    }
    for khz in frequencies {
        let wanted = f64::from(khz) / f64::from(host);
        let asked = (wanted - 1.0) * 1e6;
        for whole_vm in [false, true] {
            let (guest, offset, result) = if whole_vm {
                (Guest::with(1, Frequency::Vm(khz), false), None, Ok(()))
            } else {
                let guest = Guest::new(1);
                let offset = guest.offset(0);
                let result = guest.vcpus[0].set_tsc_khz(khz);
                (guest, Some(offset), result)
            };
            let after = guest.offset(0);
            let moved = offset.map(|o| after.wrapping_sub(o).cast_signed());
            let got = (measured_ratio(&guest, Duration::from_secs(1)) - 1.0) * 1e6;
            println!(
                "{asked:+.3} ppm, whole VM {whole_vm}: {result:?}, KVM says {} kHz, \
                 measured {got:+.3} ppm, the offset moved by {moved:?}",
                guest.khz(),
            );
        }
    }
    if !can_scale("the common clock with half of the frequency") {
        return;
    }
    // Does a new frequency for each vCPU keep the common clock?
    for frequency in [Frequency::Vcpu(host / 2), Frequency::Vm(host / 2)] {
        let mut guest = Guest::with(2, frequency, false);
        let created = guest.flags();
        guest.start_all_kvmclocks();
        let (run, offsets) = (guest.flags(), guest.offsets());
        println!("{frequency:?}: flags {created:#x}, after a run {run:#x}, offsets {offsets:x?}");
    }
}

// Counts the interrupts of the timer. ES begins at the LAPIC.
machine_code!(
    count_timer,
    ".code16",
    "rdtsc",
    "mov [di], eax",
    "mov [di+4], edx",
    "mov dword ptr es:[0xb0], 0", // EOI
    "out 0x12, al",
    "iret",
);

/// Where the LAPIC is when KVM cannot use APICv.
const MOVED_APIC: u64 = 0xfed0_0000;

#[derive(Clone, Copy, Debug)]
struct Stopped {
    apicv: bool,
    halted: bool,
    /// The bits of the mode in the register: 0 for one shot, 1 for periodic, 2 for the deadline.
    mode: u32,
    /// Whether the LAPIC is also read while the time passes.
    watched: bool,
}

extern "C" fn ignore(_: libc::c_int) {}

/// Stops a vCPU, lets its timer end, and shows what KVM returns then and what the guest gets.
fn end_while_stopped(stopped: Stopped, period: u32, host_khz: u32) {
    // SAFETY: the handler does nothing.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = ignore as *const () as usize;
        libc::sigaction(libc::SIGUSR1, &raw const action, std::ptr::null_mut());
    }
    let mut guest = Guest::new(1);
    guest.ram.write(TIMER_HANDLER, count_timer());
    if stopped.mode == 2 {
        let kvm = Kvm::new().unwrap();
        let mut cpuid = kvm.get_supported_cpuid(KVM_MAX_CPUID_ENTRIES).unwrap();
        for entry in cpuid.as_mut_slice() {
            if entry.function == 1 {
                entry.ecx |= 1 << 24;
            }
        }
        guest.vcpus[0].set_cpuid2(&cpuid).unwrap();
    }
    guest.start(0, if stopped.halted { halt() } else { spin() }, |_| {});
    let mut special = guest.vcpus[0].get_sregs().unwrap();
    if !stopped.apicv {
        special.apic_base = special.apic_base & 0xfff | MOVED_APIC;
    }
    special.es.base = special.apic_base & !0xfff;
    guest.vcpus[0].set_sregs(&special).unwrap();
    let mut lapic = guest.vcpus[0].get_lapic().unwrap();
    let mut set = |register: usize, value: u32| {
        for (at, byte) in value.to_le_bytes().into_iter().enumerate() {
            lapic.regs[register + at] = byte.cast_signed();
        }
    };
    set(0xf0, 0x1ff);
    set(0x320, u32::from(TIMER_VECTOR) | stopped.mode << 17);
    set(0x3e0, 0xb);
    if stopped.mode != 2 {
        set(0x380, period);
        set(0x390, period);
    }
    let offset = guest.offset(0);
    let armed = host_tsc();
    guest.vcpus[0].set_lapic(&lapic).unwrap();
    if stopped.mode == 2 {
        let deadline =
            armed.wrapping_add(offset) + u64::from(period) * u64::from(host_khz) / 1_000_000;
        let entry = kvm_msr_entry {
            index: 0x6e0,
            data: deadline,
            ..Default::default()
        };
        let msrs = Msrs::from_entries(&[entry]).unwrap();
        assert_eq!(guest.vcpus[0].set_msrs(&msrs).unwrap(), 1);
    }
    let since = |tsc: u64| ns(tsc.wrapping_sub(armed), host_khz) / f64::from(period);
    println!("== {stopped:?}");
    if stopped.mode == 1 {
        assert_eq!(guest.run(0), TIMER_PORT);
    }
    // SAFETY: the thread that gets the signals lives longer.
    let me = unsafe { libc::pthread_self() };
    let wait = Duration::from_nanos(u64::from(period) / 4);
    let sender = std::thread::spawn(move || {
        std::thread::sleep(wait);
        // SAFETY: see above.
        unsafe { libc::pthread_kill(me, libc::SIGUSR1) };
    });
    match guest.vcpus[0].run() {
        Err(e) if e.errno() == libc::EINTR => {}
        other => panic!("{other:?}"),
    }
    sender.join().unwrap();
    println!("stopped at {:.3} periods", since(host_tsc()));
    let show = |guest: &Guest| {
        let lapic = guest.vcpus[0].get_lapic().unwrap();
        let register = |at: usize| {
            let bytes = [0, 1, 2, 3].map(|n| lapic.regs[at + n].cast_unsigned());
            u32::from_le_bytes(bytes)
        };
        println!(
            "  at {:.3}: left {:.3}, IRR {}, ISR {}, deadline {:#x}",
            since(host_tsc()),
            f64::from(register(0x390)) / f64::from(period),
            register(0x200 + 0x20) & 1,
            register(0x100 + 0x20) & 1,
            guest.msr(0, 0x6e0),
        );
    };
    for step in 0..5 {
        if stopped.watched || step == 4 {
            show(&guest);
        }
        std::thread::sleep(wait * 2);
    }
    println!("continues at {:.3}", since(host_tsc()));
    let count = if stopped.mode == 1 { 4 } else { 1 };
    for _ in 0..count {
        assert_eq!(guest.run(0), TIMER_PORT);
        let tsc = u64::from_le_bytes(guest.ram.read(TIMES));
        println!("  interrupt at {:.3}", since(tsc.wrapping_sub(offset)));
    }
}

#[test]
#[ignore = "only measures"]
fn measure_timers_that_end_while_stopped() {
    if !measure::wanted() {
        return;
    }
    let host = host_khz();
    for apicv in [true, false] {
        for halted in [false, true] {
            for mode in 0..3 {
                for watched in [true, false] {
                    let stopped = Stopped {
                        apicv,
                        halted,
                        mode,
                        watched,
                    };
                    end_while_stopped(stopped, 100_000_000, host);
                }
            }
        }
    }
}
