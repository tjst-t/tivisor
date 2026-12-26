//! Pauses and ends VMs with several vCPUs on the real KVM (S-V4, S-V6).
//!
//! These tests fail, rather than being skipped, when `/dev/kvm` is unavailable.
//!
//! Some have a long version, which `cargo test` ignores. To run these:
//!
//! ```text
//! cargo test --release -p tivisor --test vcpu_threads -- --ignored --nocapture --test-threads=1
//! ```

use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, mpsc};
use std::time::{Duration, Instant};
use std::{array, io, thread};

use tivisor::address_map::AddressMap;
use tivisor::bus::{Bus, ConfigChange, DeviceBus};
use tivisor::config_space::{Bar, BarKind, ConfigSpace, Decoding, Identity};
use tivisor::control::{Control, ControlEnd};
use tivisor::host::Host;
use tivisor::pci::{IoCompletion, PciFunction, PciRoot, SlowOperations, StopCompletion};
use tivisor::range_map::AddressRange;
use tivisor::topology::{Topology, TopologyError};
use tivisor::vcpu::{ExitReason, Registers, Vcpu};
use tivisor::vcpu_threads::{Failure, Paused, ThreadsError, VcpuThreads};
use tivisor::vm::{Vm, VmBuilder, VmError};

#[macro_use]
mod common;

const TIMEOUT: Duration = Duration::from_secs(30);

/// The threads that receive only one signal for each pause, and whether that was sent.
///
/// `VcpuThreads` repeats a request after a second. One request has to be enough, but the
/// repetition would hide a mistake. The time of a pause does not show it either, because it
/// depends on the load of the host. Without the repetition, a lost request makes the pause
/// fail.
static ONE_SIGNAL: Mutex<BTreeMap<libc::pthread_t, bool>> = Mutex::new(BTreeMap::new());

fn one_signal() -> MutexGuard<'static, BTreeMap<libc::pthread_t, bool>> {
    ONE_SIGNAL.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Replaces the function of the C library in this program.
///
/// # Safety
///
/// As for that function.
#[unsafe(no_mangle)]
unsafe extern "C" fn pthread_kill(thread: libc::pthread_t, signal: libc::c_int) -> libc::c_int {
    if let Some(sent) = one_signal().get_mut(&thread)
        && std::mem::replace(sent, true)
    {
        return 0;
    }
    type Function = unsafe extern "C" fn(libc::pthread_t, libc::c_int) -> libc::c_int;
    static ORIGINAL: OnceLock<Function> = OnceLock::new();
    let original = ORIGINAL.get_or_init(|| {
        // SAFETY: the name is a valid string.
        let function = unsafe { libc::dlsym(libc::RTLD_NEXT, c"pthread_kill".as_ptr()) };
        assert!(!function.is_null());
        // SAFETY: this is the type of the function.
        unsafe { std::mem::transmute::<*mut libc::c_void, Function>(function) }
    });
    // SAFETY: the caller keeps the conditions.
    unsafe { original(thread, signal) }
}

/// Pauses in which each request is sent only once.
struct SinglePauses {
    threads: Vec<libc::pthread_t>,
    count: Cell<u32>,
}

impl SinglePauses {
    fn new(threads: &mut VcpuThreads) -> Self {
        let paused = threads.pause(TIMEOUT).unwrap();
        // SAFETY: this call has no preconditions.
        let ids = paused.on_each(|_| unsafe { libc::pthread_self() }).unwrap();
        threads.resume(TIMEOUT).unwrap();
        one_signal().extend(ids.iter().map(|&id| (id, false)));
        Self {
            threads: ids,
            count: Cell::new(0),
        }
    }

    fn pause<'a>(&self, threads: &'a mut VcpuThreads) -> Paused<'a> {
        let count = self.count.get() + 1;
        self.count.set(count);
        one_signal().extend(self.threads.iter().map(|&id| (id, false)));
        threads
            .pause(TIMEOUT)
            .unwrap_or_else(|e| panic!("a request was lost in pause {count}: {e}"))
    }
}

impl Drop for SinglePauses {
    fn drop(&mut self) {
        // Another thread can get the same ID later.
        one_signal().retain(|id, _| !self.threads.contains(id));
    }
}

const CODE: u64 = 0x1000;
/// One counter of 32 bits for each vCPU, which grows as long as the vCPU runs.
const COUNTERS: u64 = 0x2000;
/// One [`Role`] for each vCPU.
const ROLES: u64 = 0x2800;
/// The vCPUs do nothing before this byte is set.
const GO: u64 = 0x2a00;
/// How many vCPUs are ready.
const READY: u64 = 0x2a04;
const GDT: u64 = 0x2b00;
/// What KVM tells the vCPU with [`Role::Clock`] about the time.
const CLOCK: u64 = 0x2c00;
const HANDLER: u64 = 0x3000;

const NUMBER_PORT: u16 = 0xe0;
const EVENT_PORT: u16 = 0xe4;
/// An access of 4 bytes here crosses a page, so KVM splits it.
const SPLIT: u64 = 0xd000_0ffe;
const BAR: u32 = 0xc000_0000;

/// What a vCPU does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum Role {
    /// Only computes.
    Compute,
    /// Waits in HLT for its timer.
    Timer,
    /// Waits in HLT forever.
    Halt,
    /// Reads numbers from a port. EBX counts the reads.
    ReadPort,
    /// Reads from memory without RAM across a page. EBX counts the reads.
    ReadSplit,
    /// Sends INIT and SIPI to the last vCPU again and again.
    Restart,
    /// Moves a BAR to and fro.
    MoveBar,
    /// Causes a triple fault.
    TripleFault,
    /// Writes to `EVENT_PORT`.
    Event,
    /// Enables the clock of KVM and then computes.
    Clock,
    /// Not started at first. Another vCPU has to use `Restart`.
    Restarted,
    /// Never started.
    Absent,
}

// All vCPUs begin here in real mode, the first one with CS=0. Afterwards FS covers all
// addresses, EDI is the ID, and SI the address of the counter.
machine_code!(
    guest,
    ".code16",
    "cli",
    "cld",
    "xor ax, ax",
    "mov ds, ax",
    "mov ss, ax",
    "lgdt [0x2b00]",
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
    "shl esp, 6",
    "add esp, 0x5040",
    "lea si, [edi * 4 + 0x2000]",
    // x2APIC mode.
    "mov ecx, 0x1b",
    "rdmsr",
    "or eax, 0x400",
    "wrmsr",
    "mov ecx, 0x80f",
    "xor edx, edx",
    "mov eax, 0x1ff",
    "wrmsr",
    "mov ebp, [0x2a08]", // number of vCPUs
    "test edi, edi",
    "jnz 3f",
    // The first vCPU starts the others by their IDs.
    "mov ebx, 1",
    "2: cmp ebx, ebp",
    "jae 3f",
    "cmp byte ptr [ebx + 0x2800], 10", // Restarted, Absent
    "jae 21f",
    "mov edx, ebx",
    "mov ecx, 0x830",
    "mov eax, 0x4500",
    "wrmsr",
    "mov eax, 0x4601",
    "wrmsr",
    "21: inc ebx",
    "jmp 2b",
    "3: lock inc dword ptr [0x2a04]",
    "31: pause",
    "cmp byte ptr [0x2a00], 0",
    "je 31b",
    "xor ebx, ebx",
    "mov al, [edi + 0x2800]",
    "cmp al, 1",
    "je 41f",
    "cmp al, 2",
    "je 42f",
    "cmp al, 3",
    "je 43f",
    "cmp al, 4",
    "je 44f",
    "cmp al, 5",
    "je 45f",
    "cmp al, 6",
    "je 46f",
    "cmp al, 7",
    "je 47f",
    "cmp al, 8",
    "je 48f",
    "cmp al, 9",
    "je 49f",
    // Compute, and Restarted
    "40: inc dword ptr [si]",
    "jmp 40b",
    // Timer
    "41: mov word ptr [0x100], 0x3000", // vector 0x40
    "mov word ptr [0x102], 0",
    "xor edx, edx",
    "mov ecx, 0x83e",
    "mov eax, 0xb", // divide by 1
    "wrmsr",
    "mov ecx, 0x832",
    "mov eax, 0x20040", // periodic
    "wrmsr",
    "mov ecx, 0x838",
    "mov eax, 200000",
    "wrmsr",
    "411: sti",
    "hlt",
    "jmp 411b",
    // Halt
    "42: hlt",
    "jmp 42b",
    // ReadPort
    "43: mov dx, 0xe0",
    "431: in eax, dx",
    "inc ebx",
    "cmp eax, ebx",
    "jne 9f",
    "inc dword ptr [si]",
    "jmp 431b",
    // ReadSplit
    "44: mov ecx, 0xd0000ffe",
    "441: mov eax, fs:[ecx]",
    "inc bx",
    "cmp ax, bx",
    "jne 9f",
    "shr eax, 16",
    "cmp ax, bx",
    "jne 9f",
    "inc dword ptr [si]",
    "jmp 441b",
    // Restart
    "45: lea edx, [ebp - 1]",
    "451: mov ecx, 0x830",
    "mov eax, 0x4500",
    "wrmsr",
    "mov ecx, 3000",
    "452: dec ecx",
    "jnz 452b",
    "mov ecx, 0x830",
    "mov eax, 0x4601",
    "wrmsr",
    "mov ecx, 30000",
    "453: dec ecx",
    "jnz 453b",
    "inc dword ptr [si]",
    "jmp 451b",
    // MoveBar
    "46: mov dx, 0xcf8",
    "mov eax, 0x80000810",
    "out dx, eax",
    "mov eax, 0xc0000000",
    "mov dx, 0xcfc",
    "461: xor eax, 0x4000",
    "out dx, eax",
    "inc dword ptr [si]",
    "jmp 461b",
    // TripleFault
    "47: lidt [0x2a10]",
    "int3",
    // Event
    "48: out 0xe4, al",
    "inc dword ptr [si]",
    "jmp 48b",
    // Clock
    "49: mov ecx, 0x4b564d01",
    "xor edx, edx",
    "mov eax, 0x2c01",
    "wrmsr",
    "jmp 40b",
    // A wrong value: stop counting.
    "9: jmp 9b",
);

machine_code!(
    timer_handler,
    ".code16",
    "inc dword ptr [si]",
    "xor eax, eax",
    "xor edx, edx",
    "mov ecx, 0x80b",
    "wrmsr",
    ".byte 0xcf", // iret with 16-bit operands
);

/// What a write to `EVENT_PORT` does.
type OnEvent = Box<dyn Fn() -> Option<ConfigChange> + Send + Sync>;

/// The devices of the test and those of `pci`.
struct TestBus {
    pci: DeviceBus,
    /// How many numbers have been read, and halves of the split access.
    numbers: AtomicU32,
    halves: AtomicU32,
    on_event: OnEvent,
}

impl Bus for TestBus {
    fn port_read(&self, port: u16, data: &mut [u8]) -> Option<ConfigChange> {
        if port != NUMBER_PORT {
            return self.pci.port_read(port, data);
        }
        let number = self.numbers.fetch_add(1, Ordering::SeqCst) + 1;
        if number.is_multiple_of(8) {
            // Pauses should also find a vCPU inside a device.
            let start = Instant::now();
            while start.elapsed() < Duration::from_micros(50) {}
        }
        data.copy_from_slice(&number.to_le_bytes());
        None
    }
    fn port_write(&self, port: u16, data: &[u8]) -> Option<ConfigChange> {
        if port == EVENT_PORT {
            return (self.on_event)();
        }
        self.pci.port_write(port, data)
    }
    fn mmio_read(&self, address: u64, data: &mut [u8]) -> Option<ConfigChange> {
        if ![SPLIT, SPLIT + 2].contains(&address) {
            return self.pci.mmio_read(address, data);
        }
        let halves = self.halves.fetch_add(1, Ordering::SeqCst);
        data.copy_from_slice(&((halves / 2 + 1) as u16).to_le_bytes());
        None
    }
    fn mmio_write(&self, address: u64, data: &[u8]) -> Option<ConfigChange> {
        self.pci.mmio_write(address, data)
    }
}

/// A function with one BAR.
struct Function {
    space: Mutex<ConfigSpace>,
    /// How many slow operations each move counts as.
    operations: u32,
    /// Whether the host refuses to remove the BAR.
    refuse_detach: AtomicBool,
    /// I/O that was in flight each time the bus master bit was turned off.
    io: Mutex<Vec<IoCompletion>>,
}

impl PciFunction for Function {
    fn config_read(&self, offset: usize, data: &mut [u8]) {
        self.space.lock().unwrap().read(offset, data);
    }
    fn config_write(&self, offset: usize, data: &[u8]) -> Option<ConfigChange> {
        self.space.lock().unwrap().write(offset, data)
    }
    fn decoding(&self) -> Decoding {
        self.space.lock().unwrap().decoding()
    }
    fn bar_read(&self, _: u8, _: u64, data: &mut [u8]) -> Option<ConfigChange> {
        data.fill(0x55);
        None
    }
    fn attach_bar(
        &self,
        _: u8,
        _: AddressRange,
        operations: &mut SlowOperations,
    ) -> io::Result<()> {
        operations.add(self.operations);
        Ok(())
    }
    fn detach_bar(&self, _: u8, _: AddressRange, _: &mut SlowOperations) -> io::Result<()> {
        if self.refuse_detach.load(Ordering::SeqCst) {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        }
        Ok(())
    }
    fn bus_master_disabled(&self, _: &mut SlowOperations, io: IoCompletion) {
        self.io.lock().unwrap().push(io);
    }

    fn stop(&self, stopped: StopCompletion) {
        stopped.complete();
    }

    fn resume(&self, _: &mut SlowOperations) {}

    fn oldest_io(&self) -> Option<Instant> {
        None
    }
}

struct Guest {
    vm: Vm,
    bus: Arc<TestBus>,
    function: Arc<Function>,
    threads: VcpuThreads,
    control_end: mpsc::Receiver<ControlEnd>,
    vcpus: usize,
}

fn host() -> Host {
    Host::open().expect("these tests need a host that passes `tivisor check`")
}

impl Guest {
    /// The vCPUs are still paused.
    fn new(roles: &[Role], operations: u32, on_event: OnEvent) -> Self {
        let host = host();
        let bits = host.guest_address_bits().unwrap();
        let map = AddressMap::direct_boot(2 << 20, bits).unwrap();
        let count = u32::try_from(roles.len()).unwrap();
        let topology = Topology::one_package(count);
        let vm = VmBuilder::new(&host, &map, topology).unwrap().build();
        vm.write_ram(CODE, guest()).unwrap();
        vm.write_ram(HANDLER, timer_handler()).unwrap();
        let table: [u64; 2] = [0, 0x00cf_9300_0000_ffff];
        vm.write_ram(GDT, &[15, 0, 0x10, 0x2b, 0, 0]).unwrap();
        vm.write_ram(GDT + 0x10, table.map(u64::to_le_bytes).as_flattened())
            .unwrap();
        vm.write_ram(READY + 4, &count.to_le_bytes()).unwrap();
        vm.write_ram(ROLES, &roles.iter().map(|&r| r as u8).collect::<Vec<_>>())
            .unwrap();

        let mut vcpus = vm.create_vcpus().unwrap();
        let mut r = vcpus[0].registers().unwrap();
        r.special.cs.selector = 0;
        r.special.cs.base = 0;
        r.general.rip = CODE;
        r.general.rflags = 2;
        vcpus[0].set_registers(&r).unwrap();

        let mut space = ConfigSpace::new(&Identity::default());
        let kind = BarKind::Memory32;
        space.add_bar(0, Bar { kind, size: 0x1000 });
        space.set(0x10, BAR.to_le_bytes());
        space.set(0x04, [0b010]);
        let function = Arc::new(Function {
            space: Mutex::new(space),
            operations,
            refuse_detach: AtomicBool::new(false),
            io: Mutex::default(),
        });
        let mut root = PciRoot::new();
        root.add(1, Arc::clone(&function) as _).unwrap();
        let (pci, mut editor) = DeviceBus::new(map);
        root.attach(&mut editor).unwrap();
        let bus = Arc::new(TestBus {
            pci,
            numbers: AtomicU32::new(0),
            halves: AtomicU32::new(0),
            on_event,
        });
        let (handle, control) = Control::new(editor);
        let threads = VcpuThreads::new(vcpus, Arc::clone(&bus) as _, handle).unwrap();
        let (sender, control_end) = mpsc::channel();
        thread::spawn(move || sender.send(control.run()));
        Self {
            vm,
            bus,
            function,
            threads,
            control_end,
            vcpus: roles.len(),
        }
    }

    /// Lets the vCPUs begin with their roles.
    fn started(roles: &[Role], operations: u32, on_event: OnEvent) -> Self {
        let mut guest = Self::new(roles, operations, on_event);
        guest.start(roles);
        guest
    }

    fn start(&mut self, roles: &[Role]) {
        self.start_without_roles(roles);
        self.vm.write_ram(GO, &[1]).unwrap();
    }

    /// The vCPUs run, but wait before they begin with their roles.
    fn start_without_roles(&mut self, roles: &[Role]) {
        self.threads.resume(TIMEOUT).unwrap();
        let ready = roles.iter().filter(|&&r| (r as u8) < 10).count();
        wait_until("all vCPUs are ready", || {
            self.words::<1>(READY) == [ready as u32]
        });
    }

    /// Waits until a vCPU waits for the I/O of the function.
    fn wait_for_io(&self) {
        wait_until("the bus master bit is turned off", || {
            !self.function.io.lock().unwrap().is_empty()
        });
    }

    fn words<const N: usize>(&self, address: u64) -> [u32; N] {
        let mut data = [[0; 4]; N];
        self.vm.read_ram(address, data.as_flattened_mut()).unwrap();
        data.map(u32::from_le_bytes)
    }

    fn counters(&self) -> Vec<u32> {
        self.words::<256>(COUNTERS)[..self.vcpus].to_vec()
    }

    /// The address that the guest has chosen for the BAR.
    fn bar(&self) -> u32 {
        let mut bar = [0; 4];
        self.function.config_read(0x10, &mut bar);
        u32::from_le_bytes(bar)
    }

    /// Waits until the counters of all vCPUs for which `counts` is true have changed.
    fn wait_for_progress(&self, counts: impl Fn(usize) -> bool) {
        let before = self.counters();
        wait_until("all vCPUs make progress", || {
            let now = self.counters();
            (0..self.vcpus).all(|i| !counts(i) || now[i] != before[i])
        });
    }

    /// Ends the VM. Returns the failures and what the control thread says.
    fn end(self) -> (Vec<Failure>, ControlEnd) {
        let ended = self.threads.end(TIMEOUT).unwrap();
        let panicked = |f: &&Failure| matches!(f, Failure::Panicked(_));
        let panics = ended.failures.iter().filter(panicked).count();
        assert_eq!(ended.vcpus.len() + panics, self.vcpus);
        let end = self.control_end.recv_timeout(TIMEOUT).unwrap();
        (ended.failures, end)
    }
}

fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
    let start = Instant::now();
    while !condition() {
        assert!(start.elapsed() < TIMEOUT, "waited too long until {what}");
        thread::yield_now();
    }
}

fn spin(time: Duration) {
    let start = Instant::now();
    while start.elapsed() < time {
        std::hint::spin_loop();
    }
}

fn no_event() -> OnEvent {
    Box::new(|| None)
}

/// How often a test repeats something.
#[derive(Clone, Copy)]
enum Rounds {
    /// For some seconds, but at least this often. On a busy host, each pause waits for a CPU
    /// several times.
    AtLeast(u32),
    /// The long version of a test.
    All(u32),
}

impl Rounds {
    fn numbers(self) -> impl Iterator<Item = u32> {
        let start = Instant::now();
        (0..).take_while(move |&round| match self {
            Self::AtLeast(least) => round < least || start.elapsed() < Duration::from_secs(8),
            Self::All(all) => round < all,
        })
    }
}

/// Pseudorandom numbers, the same in each run.
struct Random(u64);

impl Random {
    fn below(&mut self, limit: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % limit
    }
}

fn all_registers(paused: &Paused) -> Vec<Registers> {
    paused.on_each(|v| v.registers().unwrap()).unwrap()
}

#[test]
fn a_pause_is_complete_whatever_the_vcpus_are_doing() {
    check_pauses(Rounds::AtLeast(1_000));
}

#[test]
#[ignore = "takes minutes"]
fn a_pause_is_complete_whatever_the_vcpus_are_doing_long() {
    check_pauses(Rounds::All(50_000));
}

fn check_pauses(rounds: Rounds) {
    const ROLES: [Role; 9] = [
        Role::Restart,
        Role::Compute,
        Role::Timer,
        Role::ReadPort,
        Role::ReadSplit,
        Role::MoveBar,
        Role::Halt,
        Role::Absent,
        Role::Restarted,
    ];
    let counts = |i: usize| !matches!(ROLES[i], Role::Halt | Role::Absent);
    let mut guest = Guest::started(&ROLES, 0, no_event());
    guest.wait_for_progress(counts);
    let pauses = SinglePauses::new(&mut guest.threads);
    let mut random = Random(0x1234_5678_9abc_def1);
    let mut longest = Duration::ZERO;
    let mut total = Duration::ZERO;
    // How often the last vCPU had received INIT and not yet SIPI.
    let mut waiting_for_sipi = 0;
    // Mistakes in what a pause completes show at once. The next test looks for lost requests.
    for pause in rounds.numbers() {
        // Often no time at all, so that a pause also meets vCPUs that are about to run.
        spin(Duration::from_micros(random.below(200).saturating_sub(100)));
        let start = Instant::now();
        let paused = pauses.pause(&mut guest.threads);
        let time = start.elapsed();
        (longest, total) = (longest.max(time), total + time);

        let registers = all_registers(&paused);
        let halted = &registers[7];
        assert_eq!(
            (halted.general.rip, halted.special.cs.base),
            (0xfff0, 0xffff_0000)
        );
        waiting_for_sipi += u32::from(registers[8].general.rip == 0xfff0);
        // The guest has the result of the last access of each device.
        let numbers = guest.bus.numbers.load(Ordering::SeqCst);
        if numbers > 0 {
            let r = &registers[3].general;
            assert_eq!(r.rax, u64::from(numbers));
            assert!([r.rbx, r.rbx + 1].contains(&r.rax), "{r:?}");
        }
        let halves = guest.bus.halves.load(Ordering::SeqCst);
        assert_eq!(halves % 2, 0, "one half of an access is missing");
        if halves > 0 {
            let r = &registers[4].general;
            let number = u64::from((halves / 2) as u16);
            // The guest shifts the value after it has checked the first half.
            assert!([number << 16 | number, number].contains(&r.rax), "{r:?}");
        }
        // The BAR is where the guest has put it.
        let mut data = [0xff];
        let address = guest.bar().into();
        assert_eq!(guest.bus.mmio_read(address, &mut data), None);
        assert_eq!(data, [0x55], "{address:#x}");
        // Nothing runs. This takes as long as the rest together.
        if pause.is_multiple_of(8) {
            let before = (guest.counters(), registers);
            if pause.is_multiple_of(64) {
                spin(Duration::from_micros(500));
            }
            let paused = guest.threads.pause(TIMEOUT).unwrap();
            let registers = all_registers(&paused);
            assert!(before == (guest.counters(), registers));
        }

        guest.threads.resume(TIMEOUT).unwrap();
        if pause.is_multiple_of(500) {
            guest.wait_for_progress(counts);
        }
    }
    guest.wait_for_progress(counts);
    let count = pauses.count.get();
    println!(
        "{count} pauses, the longest took {longest:?}, on average {:?}; \
         {waiting_for_sipi} while a vCPU waited for SIPI; counters {:?}",
        total / count,
        guest.counters()
    );
    assert!(waiting_for_sipi > 0);
    drop(pauses);
    let (failures, end) = guest.end();
    assert!(failures.is_empty(), "{failures:?}");
    assert_eq!(end, ControlEnd::Unused);
}

/// Nothing but the start and the end of `KVM_RUN`, as often as possible. A request that is
/// lost once in several thousand pauses is still found nearly always.
#[test]
fn no_request_is_lost_between_two_runs() {
    look_for_lost_requests(Rounds::AtLeast(20_000));
}

#[test]
#[ignore = "takes minutes"]
fn no_request_is_lost_between_two_runs_long() {
    look_for_lost_requests(Rounds::All(100_000));
}

fn look_for_lost_requests(rounds: Rounds) {
    let mut guest = Guest::started(&[Role::Halt, Role::Compute], 0, no_event());
    let pauses = SinglePauses::new(&mut guest.threads);
    let mut longest = Duration::ZERO;
    for _ in rounds.numbers() {
        let start = Instant::now();
        pauses.pause(&mut guest.threads);
        longest = longest.max(start.elapsed());
        guest.threads.resume(TIMEOUT).unwrap();
    }
    println!(
        "{} pauses, the longest took {longest:?}",
        pauses.count.get()
    );
    drop(pauses);
    guest.wait_for_progress(|i| i == 1);
    guest.end();
}

#[test]
fn the_largest_number_of_vcpus_can_pause() {
    pause_the_largest_number(Rounds::AtLeast(50));
}

#[test]
#[ignore = "takes minutes"]
fn the_largest_number_of_vcpus_can_pause_long() {
    pause_the_largest_number(Rounds::All(300));
}

fn pause_the_largest_number(rounds: Rounds) {
    let mut roles = [Role::Timer; 255];
    roles[1..32].fill(Role::Compute);
    let mut guest = Guest::started(&roles, 0, no_event());
    let pauses = SinglePauses::new(&mut guest.threads);
    let mut longest = Duration::ZERO;
    let mut total = Duration::ZERO;
    for _ in rounds.numbers() {
        let start = Instant::now();
        pauses.pause(&mut guest.threads);
        longest = longest.max(start.elapsed());
        total += start.elapsed();
        let before = guest.counters();
        spin(Duration::from_micros(100));
        assert_eq!(guest.counters(), before);
        guest.threads.resume(TIMEOUT).unwrap();
        guest.wait_for_progress(|_| true);
    }
    let count = pauses.count.get();
    println!(
        "{count} pauses, the longest took {longest:?}, on average {:?}",
        total / count
    );
    drop(pauses);
    let (failures, _) = guest.end();
    assert!(failures.is_empty(), "{failures:?}");
}

/// The limit for slow operations can make a vCPU wait for much longer than `TIMEOUT`.
#[test]
fn a_pause_does_not_wait_for_the_limit_of_slow_operations() {
    let mut guest = Guest::started(&[Role::Compute, Role::MoveBar], 100_000, no_event());
    // From now on, each move waits until the next pause.
    wait_until("the first move begins", || guest.bar() != BAR);
    for _ in 0..20 {
        guest.threads.pause(TIMEOUT).unwrap();
        let (before, bar) = (guest.counters()[1], guest.bar());
        guest.threads.resume(TIMEOUT).unwrap();
        wait_until("the next move begins", || guest.bar() != bar);
        // The guest counts between two moves. The pause can come before or after that.
        let after = guest.counters()[1];
        assert!([before, before + 1].contains(&after), "{before}, {after}");
        thread::sleep(Duration::from_millis(5));
        assert_eq!(guest.counters()[1], after);
    }
    let (failures, end) = guest.end();
    assert!(failures.is_empty(), "{failures:?}");
    assert_eq!(end, ControlEnd::Unused);
}

/// Linux uses this to tell a pause from a CPU that hangs (S-T4).
#[test]
fn the_guest_can_see_that_it_was_paused() {
    let mut guest = Guest::started(&[Role::Clock], 0, no_event());
    guest.wait_for_progress(|_| true);
    // The byte with the flags, of which bit 1 says that the guest was stopped.
    let stopped = |guest: &Guest| {
        let mut flags = [0];
        guest.vm.read_ram(CLOCK + 29, &mut flags).unwrap();
        flags[0] & 0b10 != 0
    };
    assert!(!stopped(&guest));
    guest.threads.pause(TIMEOUT).unwrap();
    guest.threads.resume(TIMEOUT).unwrap();
    wait_until("the guest is told", || stopped(&guest));
    guest.end();
}

/// Several reasons to end meet each other and requests to pause.
#[test]
fn all_threads_end_whatever_the_reason_is() {
    const ROUNDS: u32 = 400;
    let mut random = Random(0xfedc_ba98_7654_3210);
    let mut ends = [0; 3];
    for round in 0..ROUNDS {
        let (off, fault) = [(true, false), (false, true), (true, true)][round as usize % 3];
        let role = |on, role| if on { role } else { Role::Halt };
        let roles = [
            Role::Restart,
            role(off, Role::Event),
            role(fault, Role::TripleFault),
            Role::ReadPort,
            Role::MoveBar,
            Role::Absent,
            role(off, Role::Event),
            Role::Restarted,
        ];
        let power_off = Box::new(|| Some(ConfigChange::PowerOff));
        let mut guest = Guest::started(&roles, 0, power_off);
        let mut ended = false;
        for _ in 0..random.below(4) {
            spin(Duration::from_micros(random.below(60)));
            match guest.threads.pause(TIMEOUT) {
                Ok(_) => {}
                Err(ThreadsError::Ended) => ended = true,
                Err(e) => panic!("{e}"),
            }
            match guest.threads.resume(TIMEOUT) {
                Ok(()) => assert!(!ended, "the end is final"),
                Err(ThreadsError::Ended) => ended = true,
                Err(e) => panic!("{e}"),
            }
        }
        // Half of the time, end without waiting for the guest.
        let wait = random.below(2) == 0;
        let first = wait.then(|| guest.control_end.recv_timeout(TIMEOUT).unwrap());
        let vcpus = guest.vcpus;
        let result = guest.threads.end(TIMEOUT).unwrap();
        assert_eq!(result.vcpus.len(), vcpus);
        let end = first.unwrap_or_else(|| guest.control_end.recv_timeout(TIMEOUT).unwrap());
        let failures = result.failures;
        assert!(failures.len() <= usize::from(fault), "{failures:?}");
        for failure in &failures {
            let Failure::Abnormal(exit) = failure else {
                panic!("{failure}")
            };
            assert_eq!(exit.reason, ExitReason::TripleFault);
        }
        match end {
            ControlEnd::PoweredOff => assert!(off),
            ControlEnd::Unused => assert!(!wait || fault),
            _ => panic!("{end:?}"),
        }
        // Someone always reports the reason.
        assert!(!wait || end == ControlEnd::PoweredOff || !failures.is_empty());
        ends[0] += u32::from(end == ControlEnd::PoweredOff);
        ends[1] += u32::from(!failures.is_empty());
        ends[2] += u32::from(end == ControlEnd::Unused && failures.is_empty());
    }
    println!("{ROUNDS} rounds: power off, triple fault, neither: {ends:?}");
    // The rounds that wait for the guest are the same in every run. Whether the owner is ever
    // faster than the guest depends on the load of the host, so the next test ensures that.
    assert!(ends[..2].iter().all(|&n| n > 0), "{ends:?}");
}

/// The guest would have two reasons, but the owner is faster.
#[test]
fn threads_end_before_the_guest_has_a_reason() {
    let roles = [Role::Halt, Role::Event, Role::TripleFault, Role::Event];
    for runs in [false, true] {
        let power_off = Box::new(|| Some(ConfigChange::PowerOff));
        let mut guest = Guest::new(&roles, 0, power_off);
        if runs {
            guest.start_without_roles(&roles);
        }
        let (failures, end) = guest.end();
        assert!(failures.is_empty(), "{failures:?}");
        assert_eq!(end, ControlEnd::Unused);
    }
}

// Starts all other vCPUs, waits for them, and sends an SMI to the second one.
machine_code!(
    send_smi,
    ".code16",
    "mov ecx, 0x1b",
    "rdmsr",
    "or eax, 0x400", // x2APIC mode
    "wrmsr",
    "mov ecx, 0x830",
    "xor edx, edx",
    "mov eax, 0xc4500", // INIT, to all others
    "wrmsr",
    "mov eax, 0xc4603", // SIPI with vector 3
    "wrmsr",
    "2: pause",
    "cmp dword ptr [0x2000], 3",
    "jne 2b",
    "mov edx, 1",
    "mov eax, 0x4200", // SMI
    "wrmsr",
    "3: jmp 3b",
);

machine_code!(
    count_and_compute,
    ".code16",
    "xor ax, ax",
    "mov ds, ax",
    "lock inc dword ptr [0x2000]",
    "2: jmp 2b",
);

/// Only one vCPU has the reason.
#[test]
fn an_smi_for_one_vcpu_is_the_only_failure() {
    let host = host();
    let map = AddressMap::direct_boot(2 << 20, host.guest_address_bits().unwrap()).unwrap();
    for _ in 0..20 {
        let topology = Topology::one_package(4);
        let vm = VmBuilder::new(&host, &map, topology).unwrap().build();
        vm.write_ram(CODE, send_smi()).unwrap();
        vm.write_ram(HANDLER, count_and_compute()).unwrap();
        let mut vcpus = vm.create_vcpus().unwrap();
        let mut r = vcpus[0].registers().unwrap();
        r.special.cs.selector = 0;
        r.special.cs.base = 0;
        r.general.rip = CODE;
        r.general.rflags = 2;
        vcpus[0].set_registers(&r).unwrap();
        let (bus, editor) = DeviceBus::new(map.clone());
        let (handle, control) = Control::new(editor);
        let mut threads = VcpuThreads::new(vcpus, Arc::new(bus), handle).unwrap();
        let (sender, ended) = mpsc::channel();
        thread::spawn(move || sender.send(control.run()));
        // It may already have failed.
        let _ = threads.resume(TIMEOUT);
        ended.recv_timeout(TIMEOUT).unwrap();
        let failures = threads.end(TIMEOUT).unwrap().failures;
        let [Failure::Abnormal(failure)] = failures.as_slice() else {
            panic!("{failures:?}");
        };
        assert_eq!(
            (failure.vcpu, &failure.reason),
            (1, &ExitReason::SmiWithoutSmm)
        );
    }
}

/// The guest turns its power off when the pause has already begun.
#[test]
fn a_power_off_during_a_pause_ends_all_threads() {
    let (entered, is_in_device) = mpsc::channel();
    let (go_on, wait) = mpsc::channel();
    let wait = Mutex::new(wait);
    let on_event = move || {
        entered.send(()).unwrap();
        wait.lock().unwrap().recv().unwrap();
        Some(ConfigChange::PowerOff)
    };
    let roles = [Role::Compute, Role::Event, Role::MoveBar, Role::Absent];
    // The vCPU that moves the BAR waits because of the limit.
    let mut guest = Guest::started(&roles, 100_000, Box::new(on_event));
    is_in_device.recv_timeout(TIMEOUT).unwrap();
    let short = Duration::from_millis(50);
    // On a busy host, the other vCPUs can need longer.
    wait_until("only the vCPU in the device is missing", || {
        guest.threads.pause(short).unwrap_err() == ThreadsError::NoAnswer(vec![1])
    });
    go_on.send(()).unwrap();
    let error = guest.threads.pause(TIMEOUT).unwrap_err();
    assert_eq!(error, ThreadsError::Ended);
    let (failures, end) = guest.end();
    assert!(failures.is_empty(), "{failures:?}");
    assert_eq!(end, ControlEnd::PoweredOff);
}

#[test]
fn a_panic_of_a_device_ends_all_threads() {
    let roles = [Role::Compute, Role::Event, Role::Halt, Role::Absent];
    let mut guest = Guest::started(&roles, 0, Box::new(|| panic!("expected in this test")));
    // The control thread has nothing to do any more, so the owner notices.
    let end = guest.control_end.recv_timeout(TIMEOUT).unwrap();
    assert_eq!(end, ControlEnd::Unused);
    assert_eq!(
        guest.threads.pause(TIMEOUT).unwrap_err(),
        ThreadsError::Ended
    );
    let ended = guest.threads.end(TIMEOUT).unwrap();
    assert!(matches!(ended.failures[..], [Failure::Panicked(1)]));
    let ids: Vec<_> = ended.vcpus.iter().map(Vcpu::id).collect();
    assert_eq!(ids, [0, 2, 3]);
}

#[test]
fn a_blocked_device_is_reported_and_the_request_stays_valid() {
    let blocked = Arc::new(AtomicBool::new(true));
    let device = Arc::clone(&blocked);
    let on_event = move || {
        while device.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(1));
        }
        None
    };
    let roles = [Role::Compute, Role::Event, Role::Halt];
    let mut guest = Guest::started(&roles, 0, Box::new(on_event));
    guest.wait_for_progress(|i| i == 0);
    let short = Duration::from_millis(100);
    // The first request can be faster than the vCPU on its way to the device.
    wait_until("the device blocks the vCPU", || {
        let result = guest.threads.pause(short).map(drop);
        if result.is_ok() {
            guest.threads.resume(TIMEOUT).unwrap();
        }
        result == Err(ThreadsError::NoAnswer(vec![1]))
    });
    blocked.store(false, Ordering::SeqCst);
    guest.threads.pause(TIMEOUT).unwrap();
    guest.threads.resume(TIMEOUT).unwrap();
    guest.wait_for_progress(|i| i < 2);
    let (failures, _) = guest.end();
    assert!(failures.is_empty(), "{failures:?}");
}

/// The other vCPUs must not go on with a BAR at an address where it should not be.
#[test]
fn all_vcpus_end_if_a_bar_cannot_be_removed() {
    let roles = [Role::Compute, Role::MoveBar, Role::Halt, Role::ReadPort];
    let guest = Guest::started(&roles, 0, no_event());
    guest.wait_for_progress(|i| i != 2);
    guest.function.refuse_detach.store(true, Ordering::SeqCst);
    let end = guest.control_end.recv_timeout(TIMEOUT).unwrap();
    assert_eq!(end, ControlEnd::BarNotRemoved);
    // The owner does nothing. Each thread drops the bus when it ends.
    wait_until("all threads have ended", || {
        Arc::strong_count(&guest.bus) == 1
    });
    let ended = guest.threads.end(TIMEOUT).unwrap();
    assert!(ended.failures.is_empty(), "{:?}", ended.failures);
}

/// A guest whose vCPU 1 has turned off the bus master bit, while I/O is in flight.
fn waits_for_io() -> Guest {
    let function = Arc::new(OnceLock::<Arc<Function>>::new());
    let events = AtomicU32::new(0);
    let on_event = {
        let function = Arc::clone(&function);
        move || {
            // Like a guest that turns the bit on and off all the time.
            let on = events.fetch_add(1, Ordering::SeqCst).is_multiple_of(2);
            let command = [0b010 | u8::from(on) << 2];
            function.get().unwrap().config_write(0x04, &command)
        }
    };
    let roles = [Role::Compute, Role::Event, Role::Halt];
    let mut guest = Guest::new(&roles, 0, Box::new(on_event));
    assert!(function.set(Arc::clone(&guest.function)).is_ok());
    guest.start(&roles);
    guest.wait_for_io();
    guest
}

#[test]
fn a_pause_waits_for_the_io_that_a_vcpu_waits_for() {
    let mut guest = waits_for_io();
    let finish_io = |guest: &Guest| {
        let io = std::mem::take(&mut *guest.function.io.lock().unwrap());
        let found = !io.is_empty();
        io.into_iter().for_each(IoCompletion::complete);
        found
    };
    for _ in 0..20 {
        let short = Duration::from_millis(20);
        // On a busy host, the other vCPUs can need longer.
        wait_until("only the vCPU that waits for I/O is missing", || {
            let error = guest.threads.pause(short).unwrap_err();
            let ThreadsError::NoAnswer(missing) = error else {
                panic!("{error}")
            };
            assert!(missing.contains(&1), "{missing:?}");
            missing.len() == 1
        });
        // The owner gives up, and the VM goes on (D-37).
        guest.threads.resume(TIMEOUT).unwrap();
        assert!(finish_io(&guest));
        guest.wait_for_io();
    }
    // The pause is still possible, once the I/O is finished.
    assert!(guest.threads.pause(Duration::from_millis(20)).is_err());
    assert!(finish_io(&guest));
    guest.threads.pause(TIMEOUT).unwrap();
    let (failures, end) = guest.end();
    assert!(failures.is_empty(), "{failures:?}");
    assert_eq!(end, ControlEnd::Unused);
}

#[test]
fn all_threads_end_during_io_that_never_ends() {
    let guest = waits_for_io();
    let function = Arc::clone(&guest.function);
    let (failures, end) = guest.end();
    assert!(failures.is_empty(), "{failures:?}");
    assert_eq!(end, ControlEnd::Unused);
    assert!(!function.io.lock().unwrap().is_empty());
}

#[test]
fn work_runs_on_the_thread_of_each_vcpu() {
    let mut guest = Guest::new(&[Role::Compute; 4], 0, no_event());
    let paused = guest.threads.pause(TIMEOUT).unwrap();
    let results = paused.on_each(|v| (v.id(), thread::current().name().map(String::from)));
    let expected = array::from_fn::<_, 4, _>(|i| (i as u32, Some(format!("vcpu-{i}"))));
    assert_eq!(results.unwrap(), expected);
    // A panic ends the VM instead of blocking the owner.
    let result = paused.on_each(|v| assert_ne!(v.id(), 2, "expected in this test"));
    assert!(result.is_none());
    wait_until("the end is known", || paused.on_each(|_| ()).is_none());
    let (failures, end) = guest.end();
    assert!(matches!(failures[..], [Failure::Panicked(2)]));
    assert_eq!(end, ControlEnd::Unused);
}

/// The limit counts the signals of all processes of the user. It would affect the other
/// tests, so this one runs itself in another process.
#[test]
fn the_limit_of_pending_signals_has_no_effect() {
    const INNER: &str = "TIVISOR_TEST_INNER";
    if std::env::var_os(INNER).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "the_limit_of_pending_signals_has_no_effect"])
            .env(INNER, "1")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{text}");
        assert!(text.contains("1 passed"), "{text}");
        return;
    }
    let limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: the structure is valid. The thread exists, and its signal is refused.
    unsafe {
        assert_eq!(libc::setrlimit(libc::RLIMIT_SIGPENDING, &limit), 0);
        let result = libc::pthread_kill(libc::pthread_self(), libc::SIGRTMAX());
        assert_eq!(result, libc::EAGAIN, "the limit has an effect");
    }

    let roles = [Role::Compute, Role::Halt, Role::Timer, Role::Absent];
    let mut guest = Guest::started(&roles, 0, no_event());
    for _ in 0..1000 {
        guest.threads.pause(TIMEOUT).unwrap();
        guest.threads.resume(TIMEOUT).unwrap();
    }
    guest.wait_for_progress(|i| i == 0);
    let (failures, end) = guest.end();
    assert!(failures.is_empty(), "{failures:?}");
    assert_eq!(end, ControlEnd::Unused);

    // The owner waits for the control thread, and one vCPU has to end the others.
    let roles = [Role::Compute, Role::Halt, Role::TripleFault, Role::Absent];
    let guest = Guest::started(&roles, 0, no_event());
    let end = guest.control_end.recv_timeout(TIMEOUT).unwrap();
    assert_eq!(end, ControlEnd::Unused);
    let failures = guest.threads.end(TIMEOUT).unwrap().failures;
    let [Failure::Abnormal(exit)] = &failures[..] else {
        panic!("{failures:?}")
    };
    assert_eq!(exit.reason, ExitReason::TripleFault);
}

#[test]
fn work_can_be_given_from_several_threads() {
    let mut guest = Guest::new(&[Role::Compute; 4], 0, no_event());
    let paused = &guest.threads.pause(TIMEOUT).unwrap();
    thread::scope(|scope| {
        for n in 0..4 {
            scope.spawn(move || {
                for _ in 0..1000 {
                    let results = paused.on_each(move |v| (n, v.id()));
                    assert_eq!(results.unwrap(), [0, 1, 2, 3].map(|id| (n, id)));
                }
            });
        }
    });
    guest.end();
}

#[test]
fn the_longest_timeout_means_no_limit() {
    let mut guest = Guest::started(&[Role::Compute, Role::Halt], 0, no_event());
    guest.threads.pause(Duration::MAX).unwrap();
    guest.threads.resume(Duration::MAX).unwrap();
    let ended = guest.threads.end(Duration::MAX).unwrap();
    assert!(ended.failures.is_empty(), "{:?}", ended.failures);
}

/// A bus that takes long to drop, like one with a device that waits for something.
struct SlowDrop(Mutex<mpsc::Receiver<()>>);

impl Drop for SlowDrop {
    fn drop(&mut self) {
        // The test ends this earlier, unless it fails.
        let _ = self.0.get_mut().unwrap().recv_timeout(TIMEOUT);
    }
}

impl Bus for SlowDrop {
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

/// The vCPUs from `first` on, which were not started, with a [`SlowDrop`].
fn slow_to_end(first: usize, count: u32) -> (VcpuThreads, Control, mpsc::Sender<()>) {
    let host = host();
    let map = AddressMap::direct_boot(2 << 20, host.guest_address_bits().unwrap()).unwrap();
    let vm = VmBuilder::new(&host, &map, Topology::one_package(count)).unwrap();
    let vcpus = vm.build().create_vcpus().unwrap().split_off(first);
    let (finish, wait) = mpsc::channel();
    let (handle, control) = Control::new(DeviceBus::new(map).1);
    let bus = Arc::new(SlowDrop(Mutex::new(wait)));
    let threads = VcpuThreads::new(vcpus, bus, handle).unwrap();
    (threads, control, finish)
}

#[test]
fn the_time_to_end_includes_the_drop_of_the_devices() {
    let (threads, control, _finish) = slow_to_end(0, 1);
    let (sender, control_end) = mpsc::channel();
    thread::spawn(move || sender.send(control.run()));
    let error = threads.end(Duration::from_millis(100)).unwrap_err();
    assert_eq!(error.vcpus, [0]);
    // The owner may wait for this first, so it does not depend on the devices.
    let end = control_end.recv_timeout(TIMEOUT).unwrap();
    assert_eq!(end, ControlEnd::Unused);
}

/// A vCPU ends for a reason of its own, and the owner waits for the control thread first.
#[test]
fn the_control_thread_does_not_wait_for_the_drop_of_the_devices() {
    let (mut threads, control, _finish) = slow_to_end(0, 1);
    let (sender, control_end) = mpsc::channel();
    thread::spawn(move || sender.send(control.run()));
    let paused = threads.pause(TIMEOUT).unwrap();
    assert!(
        paused
            .on_each(|_| panic!("expected in this test"))
            .is_none()
    );
    // Shorter than the drop takes.
    let end = control_end.recv_timeout(TIMEOUT / 2).unwrap();
    assert_eq!(end, ControlEnd::Unused);
    let error = threads.end(Duration::from_millis(100)).unwrap_err();
    assert_eq!(error.vcpus, [0]);
}

#[test]
fn errors_tell_the_ids_of_the_vcpus() {
    let (threads, _control, _finish) = slow_to_end(2, 3);
    let error = threads.end(Duration::from_millis(100)).unwrap_err();
    assert_eq!(error.vcpus, [2]);

    let (mut threads, _control, finish) = slow_to_end(1, 4);
    finish.send(()).unwrap();
    let paused = threads.pause(TIMEOUT).unwrap();
    assert_eq!(paused.on_each(Vcpu::id).unwrap(), [1, 2, 3]);
    let result = paused.on_each(|v| assert_ne!(v.id(), 3, "expected in this test"));
    assert!(result.is_none());
    let failures = threads.end(TIMEOUT).unwrap().failures;
    assert!(
        matches!(failures[..], [Failure::Panicked(3)]),
        "{failures:?}"
    );
}

/// KVM does not see the configuration before it was checked.
#[test]
fn impossible_numbers_of_vcpus_are_rejected() {
    let host = host();
    let map = AddressMap::direct_boot(2 << 20, host.guest_address_bits().unwrap()).unwrap();
    let error = |vcpus| match VmBuilder::new(&host, &map, Topology::one_package(vcpus)) {
        Err(VmError::Topology(e)) => e,
        result => panic!("{result:?}"),
    };
    assert_eq!(error(0), TopologyError::Empty);
    for vcpus in [256, u32::MAX] {
        assert_eq!(error(vcpus), TopologyError::TooMany { vcpus });
    }
}
