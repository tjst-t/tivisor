//! Whether the state of the LAPICs shows which level-triggered interrupts have ended (S-L1,
//! S-V3, D-2).
//!
//! KVM can keep the report of an EOI when a vCPU stops, and no call shows it. S-L1 therefore
//! looks for the vector in the LAPICs: an interrupt is unfinished if any vCPU has its vector in
//! the IRR or the ISR, and in the TMR. These tests stop small guests at random moments and
//! compare this rule with what the guest does afterwards.
//!
//! They use KVM directly. From tivisor, they only use the names of the bits in the LAPIC. What
//! has really happened comes from the guest: RIP and a counter when it stops, and the reports
//! that KVM gives when it goes on. No new interrupt is sent then.
//!
//! The long test prints the table of the design document:
//!
//! ```text
//! cargo test --release --test eoi_probe -- --ignored --nocapture
//! ```

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, Once, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use kvm_bindings::{
    KVM_CAP_SPLIT_IRQCHIP, KVM_IRQ_ROUTING_MSI, KVM_MAX_CPUID_ENTRIES, KVM_MP_STATE_RUNNABLE,
    KvmIrqRouting, kvm_enable_cap, kvm_irq_routing_entry, kvm_irq_routing_entry__bindgen_ty_1,
    kvm_irq_routing_msi, kvm_lapic_state, kvm_mp_state, kvm_msi, kvm_regs,
    kvm_userspace_memory_region, kvm_vcpu_events,
};
use kvm_ioctls::{Kvm, VcpuExit, VcpuFd, VmFd};
use tivisor::vcpu_state::LapicState;

#[macro_use]
mod common;
#[path = "common/standstill.rs"]
mod standstill;
#[path = "common/stuck.rs"]
mod stuck;
use standstill::{Look, Times, Wait};
use stuck::Threads;

const TIMEOUT: Duration = Duration::from_secs(60);

const PAGE: usize = 4096;
const RAM_SIZE: usize = 0x1_0000;
const CODE: u64 = 0x1000;
/// For each vCPU, 64 bytes apart: how often it was idle, how many interrupts it has begun.
const COUNTERS: u64 = 0x2000;
/// Whether an idle vCPU halts.
const HALT: u64 = 0x2800;
/// How long the handler takes.
const WORK: u64 = 0x2804;
const HANDLER: u64 = 0x3000;
const WAKE_HANDLER: u64 = 0x4000;
/// One page for each vCPU.
const STACKS: u64 = 0x8000;

/// Where the LAPICs are when KVM cannot use APICv. It has to do without if they are not at
/// their usual address.
const MOVED_APIC: u64 = 0xfed0_0000;

const VECTOR: u8 = 0x40;
/// Has a lower priority than `VECTOR`.
const WAKE: u8 = 0x30;
const LEVEL: u32 = 0xc000;
const LOGICAL: u64 = 1 << 2;
const LOWEST_PRIORITY: u32 = 0x100;
/// The vCPU that uses the same vector for edge-triggered interrupts.
const EDGE_VCPU: usize = 2;

// ESI grows in every part, so two moments of a guest never have the same registers.
machine_code!(
    idle,
    ".code16",
    "sti",
    "2: inc esi",
    "inc dword ptr [di]",
    "cmp byte ptr [0x2800], 0",
    "je 2b",
    "hlt",
    "jmp 2b",
);
machine_code!(
    begin,
    ".code16",
    "inc dword ptr [di + 4]",
    "inc esi",
    "mov ecx, [0x2804]",
    "2: dec ecx",
    "jns 2b",
);
machine_code!(
    prepare_eoi,
    ".code16",
    "xor eax, eax",
    "xor edx, edx",
    "mov ecx, 0x80b",
);
machine_code!(eoi_x2apic, ".code16", "wrmsr");
// ES is at the registers of the LAPIC.
machine_code!(eoi_xapic, ".code16", "mov es:[0xb0], eax");
machine_code!(end, ".code16", "inc esi", ".byte 0xcf");

/// Guest memory. The pages stay in the file when they are removed from the guest.
struct Ram(*mut u8);

// SAFETY: threads access it only as atomics, or while no vCPU runs.
unsafe impl Send for Ram {}
// SAFETY: as above.
unsafe impl Sync for Ram {}

impl Ram {
    fn new() -> Self {
        // SAFETY: the name is a C string. The result is checked.
        let file = unsafe { libc::memfd_create(c"eoi-probe".as_ptr(), libc::MFD_CLOEXEC) };
        assert!(file >= 0);
        // SAFETY: nothing else owns the new descriptor.
        let file = unsafe { OwnedFd::from_raw_fd(file) };
        // SAFETY: a new shared mapping of a file that is long enough.
        let start = unsafe {
            assert_eq!(libc::ftruncate(file.as_raw_fd(), RAM_SIZE as i64), 0);
            libc::mmap(
                std::ptr::null_mut(),
                RAM_SIZE,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        assert_ne!(start, libc::MAP_FAILED);
        Self(start.cast())
    }

    fn write(&self, address: u64, data: &[u8]) {
        let offset = address as usize;
        assert!(offset + data.len() <= RAM_SIZE);
        // SAFETY: the range is inside the mapping, and no vCPU runs now.
        unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), self.0.add(offset), data.len()) }
    }

    fn number(&self, address: u64) -> &AtomicU32 {
        let offset = address as usize;
        assert!(offset + 4 <= RAM_SIZE && offset.is_multiple_of(4));
        // SAFETY: inside the mapping and aligned. Nobody has a normal reference to it.
        unsafe { &*self.0.add(offset).cast() }
    }

    /// Makes the next access of the guest to a page leave the guest.
    fn unmap_from_guest(&self, address: u64) {
        let offset = address as usize;
        assert!(offset < RAM_SIZE && offset.is_multiple_of(PAGE));
        // SAFETY: the page is inside the mapping. Its content stays in the file.
        let result = unsafe {
            let page = self.0.add(offset);
            libc::madvise(page.cast(), PAGE, libc::MADV_DONTNEED)
        };
        assert_eq!(result, 0);
    }
}

impl Drop for Ram {
    fn drop(&mut self) {
        // SAFETY: the mapping belongs to this value. The VM is already gone (`Shared`).
        unsafe { libc::munmap(self.0.cast(), RAM_SIZE) };
    }
}

/// What a test runs.
#[derive(Clone, Copy, Debug)]
struct Setup {
    name: &'static str,
    vcpus: usize,
    /// Whether KVM can use APICv, in x2APIC mode. Otherwise xAPIC mode at another address.
    apicv: bool,
    /// Logical destination, one bit for each vCPU.
    destination: u8,
    lowest_priority: bool,
    /// Whether another vCPU uses the vector for edge-triggered interrupts.
    edge: bool,
}

impl Setup {
    fn message(&self) -> (u64, u32) {
        let mode = if self.lowest_priority {
            LOWEST_PRIORITY
        } else {
            0
        };
        let address = 0xfee0_0000 | u64::from(self.destination) << 12 | LOGICAL;
        (address, LEVEL | mode | u32::from(VECTOR))
    }

    /// The vCPUs that can get the level-triggered interrupt.
    fn receivers(&self) -> impl Iterator<Item = usize> {
        (0..self.vcpus).filter(|id| self.destination >> id & 1 != 0)
    }
}

/// The only pin of the IOAPIC. Its device always requests an interrupt.
struct Pin {
    remote_irr: bool,
    /// Sends nothing more.
    held: bool,
}

// The order of the fields matters: the memory must outlive the VM.
struct Shared {
    vm: VmFd,
    ram: Ram,
    pin: Mutex<Pin>,
    setup: Setup,
    /// The vCPUs have to stop.
    stop: AtomicBool,
    /// Whether delivering an interrupt leaves the guest, because its memory is not there.
    unmap: AtomicBool,
}

impl Shared {
    fn send(&self, address: u64, data: u32) -> bool {
        let sent = self.vm.signal_msi(kvm_msi {
            address_lo: address as u32,
            data,
            ..Default::default()
        });
        sent.unwrap() > 0
    }

    /// Sends the level-triggered interrupt if it is due.
    fn update(&self, pin: &mut Pin) {
        if pin.held || pin.remote_irr {
            return;
        }
        if self.unmap.load(Ordering::Relaxed) {
            self.ram.unmap_from_guest(0);
            for id in self.setup.receivers() {
                self.ram.unmap_from_guest(STACKS + (id * PAGE) as u64);
            }
        }
        let (address, data) = self.setup.message();
        pin.remote_irr = self.send(address, data);
    }

    /// Sets the routes. `other` only makes KVM look at the vectors of all LAPICs again.
    fn set_routes(&self, other: u32) {
        let (address, data) = self.setup.message();
        let entries = [(0, address, data), (1, 0xfee0_0000, other)].map(|(gsi, address, data)| {
            kvm_irq_routing_entry {
                gsi,
                type_: KVM_IRQ_ROUTING_MSI,
                u: kvm_irq_routing_entry__bindgen_ty_1 {
                    msi: kvm_irq_routing_msi {
                        address_lo: address as u32,
                        data,
                        ..Default::default()
                    },
                },
                ..Default::default()
            }
        });
        let table = KvmIrqRouting::from_entries(&entries).unwrap();
        self.vm.set_gsi_routing(&table).unwrap();
    }
}

/// An EOI of `VECTOR` that KVM reported.
#[derive(Clone, Copy, Debug)]
struct Report {
    /// The registers at that time.
    regs: kvm_regs,
    /// Whether nothing else has ended `KVM_RUN` before, except for a look.
    first: bool,
}

/// A thread that runs a vCPU each time it is asked to, until `Shared::stop`.
struct Worker {
    vcpu: Arc<Mutex<VcpuFd>>,
    /// In the memory that the vCPU shares with KVM.
    immediate_exit: *const AtomicU8,
    start: Option<mpsc::Sender<()>>,
    stopped: mpsc::Receiver<Vec<Report>>,
    thread: Option<JoinHandle<()>>,
    pthread: libc::pthread_t,
    threads: Threads,
    /// Asks for one look at the vCPU, which then continues.
    looks: mpsc::Sender<mpsc::Sender<Look>>,
}

impl Worker {
    fn new(shared: Arc<Shared>, id: usize, mut vcpu: VcpuFd) -> Self {
        let immediate_exit = immediate_exit(&mut vcpu);
        let vcpu = Arc::new(Mutex::new(vcpu));
        let (start, starts) = mpsc::channel();
        let (stops, stopped) = mpsc::channel();
        let (identity, identities) = mpsc::channel();
        let (looks, wanted) = mpsc::channel();
        let for_thread = Arc::clone(&vcpu);
        let thread = std::thread::spawn(move || {
            // SAFETY: these functions always succeed.
            let ids = unsafe { (libc::pthread_self(), libc::gettid()) };
            identity.send(ids).unwrap();
            for () in starts {
                let reports = run_until_stop(&shared, id, &mut for_thread.lock().unwrap(), &wanted);
                if stops.send(reports).is_err() {
                    return;
                }
            }
        });
        let (pthread, thread_id) = identities.recv().unwrap();
        Self {
            vcpu,
            immediate_exit,
            start: Some(start),
            stopped,
            thread: Some(thread),
            pthread,
            threads: Threads::of([thread_id]),
            looks,
        }
    }

    fn immediate_exit(&self, on: bool) {
        // SAFETY: the mapping lives as long as `self.vcpu`. Another thread changes only other
        // fields, and KVM reads this one.
        unsafe { (*self.immediate_exit).store(on.into(), Ordering::SeqCst) };
    }

    fn interrupt(&self) {
        self.immediate_exit(true);
        // SAFETY: the thread is not joined yet, so its handle is valid.
        unsafe { libc::pthread_kill(self.pthread, libc::SIGUSR1) };
    }

    /// Stops the vCPU, which must be running, and lets it continue.
    fn look(&self) -> Look {
        let (sender, look) = mpsc::channel();
        self.looks.send(sender).unwrap();
        self.interrupt();
        look.recv_timeout(TIMEOUT).expect("the vCPU stops")
    }
}

/// The field in the memory that the vCPU shares with KVM.
fn immediate_exit(vcpu: &mut VcpuFd) -> *const AtomicU8 {
    let run = &raw mut *vcpu.get_kvm_run();
    // SAFETY: the field is inside the structure, which stays mapped with the vCPU.
    unsafe { (&raw const (*run).immediate_exit).cast() }
}

/// What a vCPU shows between two calls of `KVM_RUN`.
fn look_at(id: usize, vcpu: &VcpuFd) -> Look {
    let lapic = vcpu.get_lapic().unwrap().regs.map(|byte| byte as u8);
    Look::new(
        id as u32,
        vcpu.get_mp_state().unwrap().mp_state,
        &vcpu.get_regs().unwrap(),
        &vcpu.get_vcpu_events().unwrap(),
        &LapicState::from_bytes(lapic),
    )
}

/// Does what S-V3 demands: `KVM_RUN` again and again until `EINTR`.
///
/// A look in between changes no result. If the first report comes after it, the registers still
/// tell whether the guest has executed anything since the start.
fn run_until_stop(
    shared: &Shared,
    id: usize,
    vcpu: &mut VcpuFd,
    wanted: &mpsc::Receiver<mpsc::Sender<Look>>,
) -> Vec<Report> {
    let immediate_exit = immediate_exit(vcpu);
    let mut reports = Vec::new();
    let mut first = true;
    loop {
        match vcpu.run() {
            Ok(VcpuExit::IoapicEoi(VECTOR)) => {
                let regs = vcpu.get_regs().unwrap();
                reports.push(Report { regs, first });
                let mut pin = shared.pin.lock().unwrap();
                pin.remote_irr = false;
                shared.update(&mut pin);
            }
            Ok(exit) => panic!("{exit:?}"),
            Err(e) if e.errno() == libc::EINTR => {
                // Before the flags. Whoever sets one of them sets this afterwards.
                // SAFETY: the memory lives as long as `vcpu`, and threads only store here.
                unsafe { (*immediate_exit).store(0, Ordering::SeqCst) };
                if shared.stop.load(Ordering::SeqCst) {
                    return reports;
                }
                if let Ok(look) = wanted.try_recv() {
                    let _ = look.send(look_at(id, vcpu));
                    continue;
                }
            }
            Err(e) if e.errno() == libc::EAGAIN => {}
            Err(e) => panic!("{e}"),
        }
        first = false;
    }
}

/// What a vCPU shows when it is stopped.
struct Stopped {
    regs: kvm_regs,
    lapic: LapicState,
    /// The vector that KVM is delivering again, because the last try was interrupted.
    injected: Option<u8>,
    begun: u32,
}

/// For the message of a failure.
fn describe(vcpus: &[Stopped]) -> String {
    let describe = |(id, state): (usize, &Stopped)| {
        let vectors = |has: fn(&LapicState, u8) -> bool| -> Vec<u8> {
            let has = |&vector: &u8| has(&state.lapic, vector);
            (0..=255).filter(has).collect()
        };
        format!(
            "  vCPU {id}: RIP {:#x}, RFLAGS {:#x}, IRR {:x?}, ISR {:x?}, TMR {:x?}, \
             injected {:x?}, {} begun\n",
            state.regs.rip,
            state.regs.rflags,
            vectors(LapicState::is_requested),
            vectors(LapicState::is_in_service),
            vectors(LapicState::is_level_triggered),
            state.injected,
            state.begun,
        )
    };
    vcpus.iter().enumerate().map(describe).collect()
}

struct Guest {
    workers: Vec<Worker>,
    shared: Arc<Shared>,
    /// Addresses of the EOI in the handler, and of what follows it.
    eoi: u64,
    after_eoi: u64,
    times: Times,
    /// How long a vCPU may take until it is idle.
    limit: Duration,
    /// Whether `finish` looks at every vCPU, without a reason.
    looks: bool,
}

impl Guest {
    fn new(setup: Setup) -> Self {
        static HANDLER_SET: Once = Once::new();
        HANDLER_SET.call_once(|| {
            extern "C" fn nothing(_: libc::c_int) {}
            // SAFETY: the structure is valid without flags, and the handler does nothing. It
            // is without SA_RESTART, so that KVM_RUN returns.
            unsafe {
                let mut action: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction = nothing as extern "C" fn(libc::c_int) as usize;
                let result = libc::sigaction(libc::SIGUSR1, &action, std::ptr::null_mut());
                assert_eq!(result, 0);
            }
        });
        let kvm = Kvm::new().expect("these tests need /dev/kvm");
        let vm = loop {
            match kvm.create_vm() {
                Err(e) if e.errno() == libc::EINTR => {}
                vm => break vm.unwrap(),
            }
        };
        vm.set_tss_address(0xfffb_d000).unwrap();
        let split = kvm_enable_cap {
            cap: KVM_CAP_SPLIT_IRQCHIP,
            args: [24, 0, 0, 0],
            ..Default::default()
        };
        vm.enable_cap(&split).unwrap();
        let ram = Ram::new();
        let region = kvm_userspace_memory_region {
            memory_size: RAM_SIZE as u64,
            userspace_addr: ram.0 as u64,
            ..Default::default()
        };
        // SAFETY: the mapping lives until the VM is gone.
        unsafe { vm.set_user_memory_region(region) }.unwrap();

        let eoi = if setup.apicv {
            eoi_x2apic()
        } else {
            eoi_xapic()
        };
        ram.write(CODE, idle());
        ram.write(HANDLER, &[begin(), prepare_eoi(), eoi, end()].concat());
        ram.write(WAKE_HANDLER, &[prepare_eoi(), eoi, end()].concat());
        for (vector, handler) in [(VECTOR, HANDLER), (WAKE, WAKE_HANDLER)] {
            ram.write(u64::from(vector) * 4, &(handler as u32).to_le_bytes());
        }
        let eoi_address = HANDLER + (begin().len() + prepare_eoi().len()) as u64;

        let cpuid = kvm.get_supported_cpuid(KVM_MAX_CPUID_ENTRIES).unwrap();
        let vcpus: Vec<_> = (0..setup.vcpus)
            .map(|id| {
                let vcpu = vm.create_vcpu(id as u64).unwrap();
                vcpu.set_cpuid2(&cpuid).unwrap();
                prepare_vcpu(&vcpu, id, setup.apicv);
                vcpu
            })
            .collect();
        let shared = Arc::new(Shared {
            vm,
            ram,
            pin: Mutex::new(Pin {
                remote_irr: false,
                held: true,
            }),
            setup,
            stop: AtomicBool::new(true),
            unmap: AtomicBool::new(false),
        });
        shared.set_routes(0x50);
        let workers = vcpus
            .into_iter()
            .enumerate()
            .map(|(id, vcpu)| Worker::new(Arc::clone(&shared), id, vcpu))
            .collect();
        Self {
            workers,
            shared,
            eoi: eoi_address,
            after_eoi: eoi_address + eoi.len() as u64,
            times: Times::NORMAL,
            limit: TIMEOUT,
            looks: false,
        }
    }

    fn start(&self) {
        self.shared.stop.store(false, Ordering::SeqCst);
        for worker in &self.workers {
            worker.immediate_exit(false);
        }
        for worker in &self.workers {
            worker.start.as_ref().unwrap().send(()).unwrap();
        }
    }

    /// Stops all vCPUs as S-V3 and S-V4 say. Returns the reports of each since the start.
    fn stop(&self) -> Vec<Vec<Report>> {
        self.shared.stop.store(true, Ordering::SeqCst);
        for worker in &self.workers {
            worker.interrupt();
        }
        let stopped = self.workers.iter().map(|w| w.stopped.recv_timeout(TIMEOUT));
        stopped.map(|r| r.expect("the vCPU stops")).collect()
    }

    fn idle_rounds(&self, vcpu: usize) -> u32 {
        let counter = self.shared.ram.number(COUNTERS + 64 * vcpu as u64);
        counter.load(Ordering::SeqCst)
    }

    /// Reads what tivisor reads, in the same order (`Vcpu::state`).
    fn read(&self) -> Vec<Stopped> {
        let read = |(id, worker): (usize, &Worker)| {
            let vcpu = worker.vcpu.lock().unwrap();
            vcpu.get_mp_state().unwrap();
            let regs = vcpu.get_regs().unwrap();
            let lapic = vcpu.get_lapic().unwrap().regs.map(|byte| byte as u8);
            let events = vcpu.get_vcpu_events().unwrap().interrupt;
            let begun = self.shared.ram.number(COUNTERS + 64 * id as u64 + 4);
            Stopped {
                regs,
                lapic: LapicState::from_bytes(lapic),
                injected: (events.injected != 0 && events.soft == 0).then_some(events.nr),
                begun: begun.load(Ordering::SeqCst),
            }
        };
        self.workers.iter().enumerate().map(read).collect()
    }

    /// Continues without new interrupts until each vCPU has nothing left to do. Returns the
    /// reports of each.
    fn finish(&self) -> Vec<Vec<Report>> {
        self.shared.pin.lock().unwrap().held = true;
        self.shared.ram.number(HALT).store(0, Ordering::SeqCst);
        let before: Vec<_> = (0..self.workers.len())
            .map(|id| self.idle_rounds(id))
            .collect();
        self.start();
        if self.looks {
            for worker in &self.workers {
                worker.look();
            }
        }
        for (id, before) in before.into_iter().enumerate() {
            let is_idle = || self.idle_rounds(id).wrapping_sub(before) >= 3;
            let worker = &self.workers[id];
            let mut wait = Wait::new(self.times);
            let mut sent: Option<Instant> = None;
            // Interrupts come before the idle loop goes on.
            while !is_idle() {
                // It may be halted. One can arrive between its last look and the halt.
                // On a busy host, a fixed number of rounds here can take seconds.
                // The look for a sleeping vCPU comes first, because each interrupt wakes it.
                if sent.is_none_or(|sent| sent.elapsed() >= Duration::from_micros(500)) {
                    wait.check(&worker.threads, is_idle, || worker.look());
                    let address = 0xfee0_0000 | (1 << id) << 12 | LOGICAL;
                    self.shared.send(address, WAKE.into());
                    sent = Some(Instant::now());
                }
                std::thread::yield_now();
                if wait.is_over(self.limit) && !is_idle() {
                    panic!("vCPU {id} is not idle\n{}", wait.text());
                }
            }
            wait.succeeded();
        }
        self.stop()
    }

    /// How often KVM itself delivered an interrupt to each vCPU. With APICv, the CPU does that,
    /// except when a delivery was interrupted.
    fn injections(&self) -> u64 {
        let of = |w: &Worker| statistic(&w.vcpu.lock().unwrap(), "irq_injections");
        self.workers.iter().map(of).sum()
    }
}

impl Drop for Guest {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        for worker in &mut self.workers {
            worker.start = None;
            // The thread may have ended, but it was not joined.
            worker.interrupt();
        }
        for worker in &mut self.workers {
            // It reported a panic already.
            let _ = worker.thread.take().unwrap().join();
        }
    }
}

fn prepare_vcpu(vcpu: &VcpuFd, id: usize, apicv: bool) {
    let runnable = kvm_mp_state {
        mp_state: KVM_MP_STATE_RUNNABLE,
    };
    vcpu.set_mp_state(runnable).unwrap();
    let mut special = vcpu.get_sregs().unwrap();
    special.cs.selector = 0;
    special.cs.base = 0;
    special.es.base = MOVED_APIC;
    special.apic_base = if apicv {
        special.apic_base | 0xc00
    } else {
        special.apic_base & 0xfff | MOVED_APIC | 0x800
    };
    vcpu.set_sregs(&special).unwrap();
    let mut lapic = vcpu.get_lapic().unwrap();
    set_register(&mut lapic, 0xf0, 0x1ff);
    if !apicv {
        // The flat model. In x2APIC mode, the logical ID is fixed, and the same here.
        set_register(&mut lapic, 0xd0, 1 << (24 + id));
        set_register(&mut lapic, 0xe0, u32::MAX);
    }
    vcpu.set_lapic(&lapic).unwrap();
    let regs = kvm_regs {
        rip: CODE,
        rflags: 2,
        rsp: STACKS + ((id + 1) * PAGE) as u64 - 16,
        rdi: COUNTERS + 64 * id as u64,
        ..Default::default()
    };
    vcpu.set_regs(&regs).unwrap();
}

fn set_register(lapic: &mut kvm_lapic_state, offset: usize, value: u32) {
    let bytes = value.to_le_bytes().map(|byte| byte as _);
    lapic.regs[offset..offset + 4].copy_from_slice(&bytes);
}

/// Reads one number from the statistics of a vCPU (`KVM_GET_STATS_FD`).
fn statistic(vcpu: &VcpuFd, wanted: &str) -> u64 {
    const GET_STATS_FD: libc::c_ulong = 0xaece;
    // SAFETY: the call has no argument, and the result is checked.
    let file = unsafe { libc::ioctl(vcpu.as_raw_fd(), GET_STATS_FD) };
    assert!(file >= 0);
    // SAFETY: nothing else owns the new descriptor.
    let file = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(file) });
    let read = |offset, len| {
        let mut data = vec![0; len];
        std::os::unix::fs::FileExt::read_exact_at(&file, &mut data, offset).unwrap();
        data
    };
    let number =
        |data: &[u8], offset| u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap());
    let header = read(0, 24);
    let [name_size, count] = [4, 8].map(|offset| number(&header, offset) as usize);
    let [descriptors, values] = [16, 20].map(|offset| number(&header, offset));
    let size = 16 + name_size;
    let found = (0..count).find_map(|i| {
        let descriptor = read(u64::from(descriptors) + (i * size) as u64, size);
        let name = descriptor[16..].split(|&byte| byte == 0).next().unwrap();
        (name == wanted.as_bytes()).then(|| number(&descriptor, 8))
    });
    let value = read(u64::from(values + found.expect("KVM has this number")), 8);
    u64::from_le_bytes(value.try_into().unwrap())
}

/// A small pseudo-random generator.
struct Random(u64);

impl Random {
    fn below(&mut self, limit: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 8) % limit
    }
}

/// When a vCPU was stopped, as the guest and KVM show it without the LAPIC.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Moment {
    /// The interrupt was sent, and the vCPU has not begun to deliver it.
    Waiting,
    /// The handler runs and has not reached the EOI.
    InService,
    /// The guest executed the EOI, and KVM keeps the report.
    Reported,
    /// The delivery was interrupted, and KVM has to repeat it.
    Injecting,
}

const MOMENTS: [Moment; 4] = [
    Moment::Waiting,
    Moment::InService,
    Moment::Reported,
    Moment::Injecting,
];

/// A rule that says from the LAPICs whether the interrupt is unfinished.
type Rule = fn(&LapicState) -> bool;

/// The rule of S-L1, and rules that lack one of its parts.
const RULES: [(&str, Rule); 4] = [
    ("S-L1", |l| {
        (l.is_requested(VECTOR) || l.is_in_service(VECTOR)) && l.is_level_triggered(VECTOR)
    }),
    ("without the IRR", |l| {
        l.is_in_service(VECTOR) && l.is_level_triggered(VECTOR)
    }),
    ("without the ISR", |l| {
        l.is_requested(VECTOR) && l.is_level_triggered(VECTOR)
    }),
    ("without the TMR", |l| {
        l.is_requested(VECTOR) || l.is_in_service(VECTOR)
    }),
];

#[derive(Clone, Copy, Debug, Default)]
struct Count {
    stops: u32,
    /// The rule says unfinished, but no EOI follows. The pin would never work again.
    stuck: u32,
    /// The rule says finished, but an EOI follows. The interrupt would come once too often.
    repeated: u32,
}

#[derive(Clone, Copy, Debug, Default)]
struct Results {
    /// Stops while Remote IRR was 1.
    unfinished: u32,
    /// For each rule and each moment. A stop counts for each moment that one of the vCPUs has.
    counts: [[Count; 4]; 4],
    /// For each rule, over all stops.
    totals: [Count; 4],
    /// Reports from the vCPU with the edge-triggered interrupts.
    foreign: u32,
}

impl Results {
    fn add(&mut self, other: &Self) {
        self.unfinished += other.unfinished;
        self.foreign += other.foreign;
        let mine = self.counts.as_flattened_mut().iter_mut();
        let pairs = mine.zip(other.counts.as_flattened());
        for (to, from) in pairs.chain(self.totals.iter_mut().zip(&other.totals)) {
            to.stops += from.stops;
            to.stuck += from.stuck;
            to.repeated += from.repeated;
        }
    }

    fn print(&self, name: &str) {
        println!("{name}: {} stops with Remote IRR", self.unfinished);
        for ((rule, _), (counts, total)) in RULES.iter().zip(self.counts.iter().zip(&self.totals)) {
            print!("  {rule}:");
            for (moment, c) in MOMENTS.iter().zip(counts) {
                print!(" {moment:?} {}/{}/{},", c.stops, c.stuck, c.repeated);
            }
            println!(" all {}/{}/{}", total.stops, total.stuck, total.repeated);
        }
    }
}

/// The moment of one vCPU that can get the level-triggered interrupt. Also checks that KVM
/// reports each EOI of the guest exactly once.
fn moments(guest: &Guest, was: &Stopped, begun: u32, reports: &[Report]) -> (Vec<Moment>, u32) {
    let mut moments = Vec::new();
    // Nothing has changed until the first report, so the EOI was before the stop.
    let kept = reports
        .first()
        .is_some_and(|r| r.first && r.regs == was.regs);
    if kept {
        assert_eq!(was.regs.rip, guest.after_eoi, "just after the EOI");
        moments.push(Moment::Reported);
    }
    let begins = begun.wrapping_sub(was.begun);
    let in_handler = (HANDLER..=guest.eoi).contains(&was.regs.rip);
    let has_counted = in_handler && was.regs.rip != HANDLER;
    if in_handler {
        moments.push(Moment::InService);
    }
    if was.injected == Some(VECTOR) {
        assert!(!in_handler, "interrupts are disabled in the handler");
        assert!(begins > 0, "the handler follows");
        moments.push(Moment::Injecting);
    } else if begins > u32::from(in_handler && !has_counted) {
        moments.push(Moment::Waiting);
    }
    // EOIs that the guest executes after the stop.
    let later = begins + u32::from(has_counted);
    assert_eq!(reports.len() as u32, later + u32::from(kept));
    (moments, later)
}

fn probe(setup: Setup, stops: u32, looks: bool) -> Results {
    let mut guest = Guest::new(setup);
    guest.looks = looks;
    let shared = &guest.shared;
    let ram = &shared.ram;
    let mut random = Random(0x9e37_79b9_7f4a_7c15);
    let mut results = Results::default();
    let mut other_route = 0;
    while results.unfinished < stops {
        ram.number(HALT)
            .store(random.below(2) as u32, Ordering::SeqCst);
        let work = [0, 20, 1000][random.below(3) as usize];
        ram.number(WORK).store(work, Ordering::SeqCst);
        shared.unmap.store(random.below(2) == 0, Ordering::SeqCst);
        guest.start();
        {
            let mut pin = shared.pin.lock().unwrap();
            pin.held = false;
            shared.update(&mut pin);
        }
        let end = Instant::now() + Duration::from_nanos(random.below(100_000));
        while Instant::now() < end {
            if setup.edge {
                let address = 0xfee0_0000 | (1 << EDGE_VCPU) << 12 | LOGICAL;
                shared.send(address, VECTOR.into());
                if random.below(4) == 0 {
                    other_route ^= 1;
                    shared.set_routes(0x50 + other_route);
                }
            }
            std::hint::spin_loop();
        }
        guest.stop();
        let was = guest.read();
        let remote_irr = shared.pin.lock().unwrap().remote_irr;

        let reports = guest.finish();
        let now = guest.read();
        shared.pin.lock().unwrap().remote_irr = false;
        let is_left =
            |state: &Stopped| state.lapic.is_requested(VECTOR) || state.lapic.is_in_service(VECTOR);
        if now.iter().any(is_left) {
            let counts: Vec<_> = reports.iter().map(Vec::len).collect();
            // Before the next step, which may fail too.
            println!(
                "{setup:?}: after {} stops, Remote IRR {remote_irr}\n\
                 when stopped:\n{}when idle, after {counts:?} reports:\n{}",
                results.unfinished,
                describe(&was),
                describe(&now),
            );
            // Whether the vCPU only needed another entry.
            let more: Vec<_> = guest.finish().iter().map(Vec::len).collect();
            panic!(
                "an interrupt is left. When idle again, after {more:?} more reports:\n{}",
                describe(&guest.read()),
            );
        }
        let mut seen = Vec::new();
        let mut later = 0;
        for id in setup.receivers() {
            let (moments, eois) = moments(&guest, &was[id], now[id].begun, &reports[id]);
            seen.extend(moments);
            later += eois;
        }
        if setup.edge {
            results.foreign += reports[EDGE_VCPU].len() as u32;
        }
        if !remote_irr {
            continue;
        }
        results.unfinished += 1;
        assert!(!seen.is_empty(), "the interrupt is somewhere");
        for (rule, (_, is_unfinished)) in RULES.iter().enumerate() {
            let unfinished = was.iter().any(|state| is_unfinished(&state.lapic));
            let affected = MOMENTS.iter().zip(&mut results.counts[rule]);
            let affected = affected.filter(|(moment, _)| seen.contains(moment));
            for count in affected
                .map(|(_, count)| count)
                .chain([&mut results.totals[rule]])
            {
                count.stops += 1;
                count.stuck += u32::from(unfinished && later == 0);
                count.repeated += u32::from(!unfinished && later > 0);
            }
        }
    }
    let begun: u32 = guest.read().iter().map(|state| state.begun).sum();
    println!(
        "{setup:?}: {begun} interrupts, {} injections by KVM, {} foreign reports",
        guest.injections(),
        results.foreign
    );
    if !setup.apicv {
        assert!(guest.injections() >= begun.into(), "APICv is not used");
    }
    results
}

/// Runs all setups with a number of stops each.
fn probe_all(stops: u32, looks: bool) -> Results {
    let setup = |name, vcpus, destination, lowest_priority, edge| Setup {
        name,
        vcpus,
        apicv: true,
        destination,
        lowest_priority,
        edge,
    };
    let mut all = Results::default();
    for setup in [
        setup("1 vCPU", 1, 0b1, false, false),
        setup("one of 4 vCPUs", 4, 0b10, false, false),
        setup("three of 4 vCPUs", 4, 0b1110, false, false),
        setup("lowest priority", 4, 0b1110, true, false),
        setup("edges on another vCPU", 4, 0b10, false, true),
        setup("edges, lowest priority", 4, 0b1010, true, true),
    ] {
        for apicv in [true, false] {
            let results = probe(Setup { apicv, ..setup }, stops, looks);
            results.print(setup.name);
            all.add(&results);
        }
    }
    all.print("all");
    standstill::print_count();
    all
}

fn check(all: &Results, least: u32) {
    for (moment, count) in MOMENTS.iter().zip(&all.counts[0]) {
        assert!(count.stops >= least, "{moment:?}: {count:?}");
        assert_eq!((count.stuck, count.repeated), (0, 0), "{moment:?}");
    }
    // This test would notice a rule that lacks one of these parts.
    let [_, no_irr, no_isr, _] = all.totals;
    assert!(no_irr.repeated > 0 && no_isr.repeated > 0, "{all:?}");
}

#[test]
fn the_lapics_show_which_level_interrupts_are_unfinished() {
    check(&probe_all(1_000, false), 1);
}

/// `finish` may stop a vCPU that does not go on. Here it stops all of them each time, and still
/// counts the same.
#[test]
fn a_stop_while_the_guest_finishes_changes_no_result() {
    check(&probe_all(300, true), 1);
}

fn message(panic: Box<dyn std::any::Any + Send>) -> String {
    *panic.downcast::<String>().unwrap()
}

/// A guest whose vCPU 0 halts, with or without the interrupts enabled.
fn halted_guest(enabled: bool) -> Guest {
    let setup = Setup {
        name: "halted",
        vcpus: 1,
        apicv: true,
        destination: 1,
        lowest_priority: false,
        edge: false,
    };
    let mut guest = Guest::new(setup);
    guest.times = Times {
        before_look: Duration::from_millis(300),
        watch: Duration::from_millis(200),
    };
    guest.limit = Duration::from_secs(3);
    // sti or cli; hlt; jmp to hlt
    let code = [if enabled { 0xfb } else { 0xfa }, 0xf4, 0xeb, 0xfd];
    guest.shared.ram.write(CODE, &code);
    guest
}

#[test]
fn a_vcpu_that_does_not_go_on_is_described() {
    for enabled in [false, true] {
        let guest = halted_guest(enabled);
        let result = catch_unwind(AssertUnwindSafe(|| guest.finish()));
        let text = message(result.unwrap_err());
        println!("{text}");
        assert!(text.starts_with("vCPU 0 is not idle\n"));
        assert!(text.contains(" SS in KVM_RUN "));
        assert!(text.contains(if enabled { "IF 1" } else { "IF 0" }));
        // The interrupt that `finish` sends waits only if the vCPU cannot take it.
        assert!(text.contains(if enabled { "IRR []" } else { "IRR [30]" }));
    }
}

/// A stop is no excuse unless an interrupt waited that the vCPU could take.
#[test]
fn only_a_vcpu_with_an_interrupt_may_go_on_after_a_stop() {
    const IF: u64 = 1 << 9;
    let look = |rflags, shadow, requested: u8, in_service: u8, priority| {
        let mut lapic = [0; 1024];
        for (first, vector) in [(0x200, requested), (0x100, in_service)] {
            let n = usize::from(vector);
            if n != 0 {
                lapic[first + n / 32 * 16 + n % 32 / 8] |= 1 << (n % 8);
            }
        }
        lapic[0x80] = priority;
        let regs = kvm_regs {
            rflags,
            ..Default::default()
        };
        let mut events = kvm_vcpu_events::default();
        events.interrupt.shadow = shadow;
        let state = KVM_MP_STATE_RUNNABLE;
        Look::new(0, state, &regs, &events, &LapicState::from_bytes(lapic))
    };
    let (end, ends) = mpsc::channel::<()>();
    let (identity, identities) = mpsc::channel();
    let sleeper = std::thread::spawn(move || {
        // SAFETY: this call has no preconditions.
        identity.send(unsafe { libc::gettid() }).unwrap();
        let _ = ends.recv();
    });
    let threads = Threads::of([identities.recv().unwrap()]);
    let times = Times {
        before_look: Duration::ZERO,
        watch: Duration::from_millis(100),
    };
    let goes_on_after = |look: Look| {
        let mut wait = Wait::new(times);
        wait.note(&look);
        wait.verdict().ok().map(|text| text.is_some())
    };
    assert_eq!(goes_on_after(look(IF, 0, 0x40, 0, 0)), Some(true));
    assert_eq!(goes_on_after(look(IF, 0, 0x40, 0x3f, 0x30)), Some(true));
    for (why, look) in [
        ("nothing waits", look(IF, 0, 0, 0, 0)),
        ("interrupts are disabled", look(0, 0, 0x40, 0, 0)),
        ("just after sti", look(IF, 1, 0x40, 0, 0)),
        ("another one is in service", look(IF, 0, 0x4f, 0x40, 0)),
        ("the priority is too low", look(IF, 0, 0x4f, 0, 0x40)),
    ] {
        assert_eq!(goes_on_after(look), None, "{why}");
    }
    // A thread that sleeps for another reason than its guest.
    let mut wait = Wait::new(times);
    // On a busy host, it may not sleep yet when it is watched for the first time.
    while !wait.text().contains(" SS not in KVM_RUN ") {
        assert!(!wait.is_over(Duration::from_secs(60)), "{}", wait.text());
        wait.check(&threads, || false, || panic!("no reason to stop it"));
    }
    assert_eq!(wait.verdict(), Ok(None));
    drop(end);
    sleeper.join().unwrap();
}

#[test]
#[ignore = "takes minutes"]
fn the_lapics_show_which_level_interrupts_are_unfinished_long() {
    let all = probe_all(20_000, false);
    check(&all, 100);
    // Too rare for the short test: another vCPU handles an edge-triggered interrupt with the
    // same vector while KVM keeps the report.
    assert!(all.totals[3].stuck > 0, "the TMR is needed too");
}
