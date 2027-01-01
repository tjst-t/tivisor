//! Pauses of a whole machine, while it is reset and ended (S-L5, D-5).
//!
//! The long version of the test with random requests is ignored by `cargo test`. To run it:
//!
//! ```text
//! cargo test --release -p tivisor --lib random_requests -- --ignored --nocapture
//! ```

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::SeqCst};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{OnceLock, Weak};

use super::end::{Blocked, Next};
use super::hook::{self, Point};
use super::restore::{ended, run_with};
use super::*;
use crate::bus::{ConfigChange, Device};
use crate::config_space::{Bar, BarKind, ConfigSpace, Decoding, Identity};
use crate::device_state::random_numbers;
use crate::memory::GuestMemory;
use crate::pci::{IoCompletion, PciFunction, SlowOperations, StopCompletion};
use crate::range_map::AddressRange;

/// Limit for everything that must finish.
const TIMEOUT: Duration = Duration::from_secs(120);
const VCPUS: usize = 4;
/// Where the other vCPUs start, and the handler for their timer.
const OTHERS: u64 = 0x9000;
const HANDLER: u64 = 0x9800;
/// The entry for vector 0x40 in real mode.
const VECTOR: u64 = 0x100;
/// One number of 32 bits for each vCPU, which grows as long as the vCPU runs.
pub(super) const COUNTERS: u64 = 0xa000;
/// Reading this tells a vCPU what to do next.
const CHOICE: u16 = 0x320;
/// What to write for [`GIVE_BACK`], all at first.
pub(super) const TO_GIVE_BACK: u64 = 0xa0f0;
const COMPUTE: u8 = 0;
const HALT: u8 = 1;
const MOVE_BAR: u8 = 2;
const RESET: u8 = 3;
/// Give the devices behind the ports for hotplug back that have a bit at [`TO_GIVE_BACK`].
pub(super) const GIVE_BACK: u8 = 4;
/// Allow the event for hotplug, and then no event.
pub(super) const ALLOW_EVENT: u8 = 5;

// The first vCPU starts the others. It has no handler for interrupts, so it does not halt.
machine_code!(
    first,
    "mov ecx, 0x1b",
    "rdmsr",
    "or eax, 0x400", // x2APIC mode
    "wrmsr",
    "xor edx, edx",
    "mov ecx, 0x80f",
    "mov eax, 0x1ff",
    "wrmsr",
    "mov ecx, 0x830", // INIT and SIPI to all others
    "mov eax, 0xc4500",
    "wrmsr",
    "mov eax, 0xc4609",
    "wrmsr",
    "mov ebp, 0xc0000000",
    "1: inc dword ptr [0xa000]",
    "mov dx, 0x320",
    "in al, dx",
    "cmp al, 2",
    "je 3f",
    "cmp al, 3",
    "je 4f",
    "cmp al, 4",
    "je 6f",
    "cmp al, 5",
    "je 7f",
    "mov ecx, 500",
    "2: inc dword ptr [0xa000]",
    "dec ecx",
    "jnz 2b",
    "jmp 1b",
    "3: mov dx, 0xcf8",
    "mov eax, 0x80002810",
    "out dx, eax",
    "mov dx, 0xcfc",
    "xor ebp, 0x4000",
    "mov eax, ebp",
    "out dx, eax",
    "jmp 1b",
    "4: mov dx, 0xcf9",
    "mov al, 6",
    "out dx, al",
    "jmp 1b",
    "6: mov dx, 0x64c",
    "mov eax, dword ptr [0xa0f0]",
    "out dx, eax",
    "jmp 1b",
    "7: mov dx, 0x622",
    "mov ax, 2",
    "out dx, ax",
    "xor eax, eax",
    "out dx, ax",
    "jmp 1b",
);

machine_code!(
    others,
    ".code16",
    "cli",
    "xor ax, ax",
    "mov ds, ax",
    "mov ss, ax",
    "mov eax, 1",
    "cpuid",
    "shr ebx, 24",
    "mov edi, ebx",
    "mov esp, edi",
    "shl esp, 6",
    "add esp, 0xb040",
    "mov ebp, edi",
    "shl ebp, 20",
    "add ebp, 0xc0000000",
    "mov ecx, 0x1b",
    "rdmsr",
    "or eax, 0x400",
    "wrmsr",
    "xor edx, edx",
    "mov ecx, 0x80f",
    "mov eax, 0x1ff",
    "wrmsr",
    "mov ecx, 0x83e",
    "mov eax, 0xb", // divide by 1
    "wrmsr",
    "mov ecx, 0x832",
    "mov eax, 0x40", // once, with vector 0x40
    "wrmsr",
    "1: inc dword ptr [edi * 4 + 0xa000]",
    "mov dx, 0x320",
    "in al, dx",
    "cmp al, 1",
    "je 5f",
    "cmp al, 2",
    "je 3f",
    "cmp al, 3",
    "je 4f",
    "cmp al, 4",
    "je 6f",
    "cmp al, 5",
    "je 7f",
    "mov ecx, 500",
    "2: inc dword ptr [edi * 4 + 0xa000]",
    "dec ecx",
    "jnz 2b",
    "jmp 1b",
    "3: mov dx, 0xcf8",
    "mov eax, 0x80002810",
    "out dx, eax",
    "mov dx, 0xcfc",
    "xor ebp, 0x4000",
    "mov eax, ebp",
    "out dx, eax",
    "jmp 1b",
    "4: mov dx, 0xcf9",
    "mov al, 6",
    "out dx, al",
    "jmp 1b",
    "6: mov dx, 0x64c",
    "mov eax, dword ptr [0xa0f0]",
    "out dx, eax",
    "jmp 1b",
    "7: mov dx, 0x622",
    "mov ax, 2",
    "out dx, ax",
    "xor eax, eax",
    "out dx, ax",
    "jmp 1b",
    "5: xor edx, edx",
    "mov ecx, 0x838",
    "mov eax, 20000",
    "wrmsr",
    "sti",
    "hlt",
    "cli",
    "jmp 1b",
);

machine_code!(
    timer_handler,
    ".code16",
    "xor eax, eax",
    "xor edx, edx",
    "mov ecx, 0x80b",
    "wrmsr",
    ".byte 0xcf", // iret with 16-bit operands
);

machine_code!(triple_fault, "lidt [0xb000]", "int3");

/// A guest that resets itself at once.
pub(super) fn resets() -> &'static [u8] {
    triple_fault()
}

/// Tells the vCPUs what to do. All VMs of a machine share it.
pub(super) struct Choice {
    /// A vCPU that asks waits as long as a test has this.
    pub(super) random: Mutex<Box<dyn FnMut() -> u64 + Send>>,
    reads: AtomicU64,
    /// How many of the reads were not kept waiting by `random`, or not any more.
    answers: AtomicU64,
    /// When the guest may reset the VM again. `None` if it must not.
    pub(super) next_reset: Mutex<Option<Instant>>,
    /// The guest turns the power off.
    pub(super) power_off: AtomicBool,
    /// The guest gives devices back, and allows the event for hotplug.
    pub(super) uses_hotplug: AtomicBool,
    /// What comes before everything else. One vCPU does each of them.
    pub(super) orders: Mutex<VecDeque<u8>>,
    /// While a test has this, no other VM can be created.
    pub(super) creation: Mutex<()>,
}

impl Choice {
    pub(super) fn new(resets: bool) -> Arc<Self> {
        Arc::new(Self {
            random: Mutex::new(Box::new(random_numbers(7))),
            reads: AtomicU64::new(0),
            answers: AtomicU64::new(0),
            next_reset: Mutex::new(resets.then(Instant::now)),
            power_off: AtomicBool::new(false),
            uses_hotplug: AtomicBool::new(false),
            orders: Mutex::default(),
            creation: Mutex::default(),
        })
    }

    /// Whether a vCPU waits. The caller has the lock of `random`.
    pub(super) fn is_waited_for(&self) -> bool {
        self.reads.load(SeqCst) > self.answers.load(SeqCst)
    }
}

impl Device for Choice {
    fn read(&self, _: u64, data: &mut [u8]) -> Option<ConfigChange> {
        self.reads.fetch_add(1, SeqCst);
        let mut random = self.random.lock().unwrap();
        self.answers.fetch_add(1, SeqCst);
        if self.power_off.load(SeqCst) {
            return Some(ConfigChange::PowerOff);
        }
        let order = self.orders.lock().unwrap().pop_front();
        if let Some(order) = order {
            data.fill(order);
            return None;
        }
        let random = random();
        let mut next_reset = self.next_reset.lock().unwrap();
        // More resets would only be delayed (D-28).
        if random.is_multiple_of(500) && next_reset.is_some_and(|next| Instant::now() >= next) {
            *next_reset = Some(Instant::now() + Duration::from_secs(1));
            data.fill(RESET);
            return None;
        }
        let choices = [COMPUTE, HALT, MOVE_BAR, GIVE_BACK, ALLOW_EVENT];
        let count = if self.uses_hotplug.load(SeqCst) { 5 } else { 3 };
        data.fill(choices[(random >> 32) as usize % count]);
        None
    }
    fn write(&self, _: u64, _: &[u8]) -> Option<ConfigChange> {
        None
    }
}

/// A function with one BAR.
pub(super) struct Function(pub(super) Mutex<ConfigSpace>);

impl Function {
    pub(super) fn new() -> Self {
        let mut space = ConfigSpace::new(&Identity::default());
        let kind = BarKind::Memory32;
        space.add_bar(0, Bar { kind, size: 0x1000 });
        space.set(0x04, [0b010]);
        Self(Mutex::new(space))
    }
}

impl PciFunction for Function {
    fn config_read(&self, offset: usize, data: &mut [u8]) {
        self.0.lock().unwrap().read(offset, data);
    }
    fn config_write(&self, offset: usize, data: &[u8]) -> Option<ConfigChange> {
        self.0.lock().unwrap().write(offset, data)
    }
    fn decoding(&self) -> Decoding {
        self.0.lock().unwrap().decoding()
    }
    fn bus_master_disabled(&self, _: &mut SlowOperations, io: IoCompletion) {
        io.complete();
    }
    fn stop(&self, stopped: StopCompletion) {
        stopped.complete();
    }
    fn resume(&self, _: &mut SlowOperations) {}
    fn oldest_io(&self) -> Option<Instant> {
        None
    }
}

/// The RAM of the newest VM. This does not keep it.
pub(super) type Ram = Arc<Mutex<Weak<GuestMemory>>>;

pub(super) fn counters(ram: &Ram) -> Option<[u32; VCPUS]> {
    let ram = ram.lock().unwrap().upgrade()?;
    let mut data = [[0; 4]; VCPUS];
    ram.read(COUNTERS, data.as_flattened_mut()).unwrap();
    Some(data.map(u32::from_le_bytes))
}

pub(super) fn image_with(code: &[u8]) -> Vec<u8> {
    const ENTRY: usize = 3 * 512 + 0x200;
    let mut kernel = linux::tests::image();
    kernel[ENTRY..ENTRY + code.len()].copy_from_slice(code);
    kernel
}

/// A machine with a guest that runs on all vCPUs, and its events.
fn busy_machine(choice: &Arc<Choice>) -> (Machine, Ram, Receiver<Event>) {
    busy_machine_with(choice, |_| Arc::new(Function::new()))
}

/// The same with another device in slot 5, which has a BAR of 4 KiB.
pub(super) fn busy_machine_with(
    choice: &Arc<Choice>,
    create: impl FnMut(&Vm) -> Arc<dyn PciFunction> + Send + 'static,
) -> (Machine, Ram, Receiver<Event>) {
    let (config, ram, events) = busy_config(choice, create);
    let machine = Machine::new(Host::open().unwrap(), config).unwrap();
    (machine, ram, events)
}

pub(super) fn busy_config(
    choice: &Arc<Choice>,
    mut create: impl FnMut(&Vm) -> Arc<dyn PciFunction> + Send + 'static,
) -> (Config, Ram, Receiver<Event>) {
    let mut config = config(&image_with(first()), b"");
    config.ram_allocation = RamAllocation::OnDemand;
    config.topology = Topology::one_package(VCPUS as u32);
    let (sender, events) = channel();
    config.on_event = Box::new(move |_, event| {
        let _ = sender.send(event);
    });
    let ram = Ram::default();
    let (choice, newest) = (Arc::clone(choice), Arc::clone(&ram));
    config.add_devices = Box::new(move |vm, root, editor| {
        drop(choice.creation.lock().unwrap());
        vm.write_ram(OTHERS, others())?;
        vm.write_ram(HANDLER, timer_handler())?;
        vm.write_ram(TO_GIVE_BACK, &[0xff; 4])?;
        vm.write_ram(VECTOR, &(HANDLER as u32).to_le_bytes())?;
        *newest.lock().unwrap() = Arc::downgrade(&vm.ram());
        editor.add_ports(CHOICE, 1, Arc::clone(&choice) as _)?;
        root.add(5, create(vm))?;
        Ok(())
    });
    (config, ram, events)
}

pub(super) fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
    let start = Instant::now();
    while !condition() {
        assert!(start.elapsed() < TIMEOUT, "waited too long until {what}");
        thread::yield_now();
    }
}

pub(super) fn run(mut machine: Machine) -> Receiver<Result<End, MachineError>> {
    let (sender, result) = channel();
    thread::spawn(move || sender.send(machine.run()));
    result
}

pub(super) fn assert_requested(result: &Receiver<Result<End, MachineError>>) {
    let result = result.recv_timeout(TIMEOUT).expect("the machine ends");
    assert_eq!(result.unwrap(), End::Requested);
}

pub(super) fn wait_for_progress(ram: &Ram) {
    let before = counters(ram);
    wait_until("all vCPUs make progress", || {
        let pairs = before
            .iter()
            .flatten()
            .zip(counters(ram).into_iter().flatten());
        pairs.filter(|(a, b)| *a != b).count() == VCPUS
    });
}

fn spin(time: Duration) {
    let start = Instant::now();
    while start.elapsed() < time {
        std::hint::spin_loop();
    }
}

pub(super) fn vm_is_paused(state: &State) -> bool {
    state
        .announced_vcpus()
        .is_some_and(ThreadsHandle::is_paused)
}

/// Everything that the two threads with the requests share.
struct Requests {
    handle: MachineHandle,
    ram: Ram,
    choice: Arc<Choice>,
    /// How often something began that ends a pause.
    starts: AtomicU64,
    /// How often [`Machine::run`] has returned.
    ends: AtomicU64,
    pauses: AtomicU64,
    resumes: AtomicU64,
    /// Requests that were refused because of the state or of the other thread. They do not
    /// count.
    refused: AtomicU64,
    /// Checks that no vCPU ran.
    checks: AtomicU64,
    /// The longest pause during which the VM was not reset, and the longest of all.
    longest: Mutex<[Duration; 2]>,
}

impl Requests {
    /// The number of requests that were not refused, besides resets.
    fn handled(&self) -> u64 {
        let numbers = [&self.pauses, &self.resumes, &self.ends];
        numbers.map(|n| n.load(SeqCst)).iter().sum()
    }

    fn refused(&self, error: &OperationError) {
        use OperationError::{Busy, Ended, NotAllowed, ResumeInterrupted};
        assert!(
            matches!(error, Busy | Ended | NotAllowed(_) | ResumeInterrupted),
            "{error}"
        );
        self.refused.fetch_add(1, SeqCst);
    }

    fn pause(&self, random: u64) {
        let resets = self.handle.reset_statistics().count;
        let start = Instant::now();
        let result = self.handle.pause(TIMEOUT);
        let time = start.elapsed();
        if let Err(e) = result {
            return self.refused(&e);
        }
        self.pauses.fetch_add(1, SeqCst);
        // As long as this is locked, the other thread cannot resume or end the VM.
        let state = self.handle.0.lock();
        // It can have done that just before. If nobody did, the events show it.
        if state.hold != Hold::Complete || state.end {
            return;
        }
        // A reset keeps the pause, but there may be no VM at the moment.
        let is_reset = match &state.phase {
            Phase::Running { vcpus, .. } => vcpus.is_ending(),
            _ => true,
        };
        if is_reset {
            return;
        }
        assert!(vm_is_paused(&state));
        let look = || (counters(&self.ram).unwrap(), self.choice.reads.load(SeqCst));
        let before = look();
        spin(Duration::from_micros(if random.is_multiple_of(50) {
            1000
        } else {
            random % 50
        }));
        assert_eq!(before, look(), "a vCPU ran during a pause");
        self.checks.fetch_add(1, SeqCst);
        let mut longest = self.longest.lock().unwrap();
        longest[1] = longest[1].max(time);
        if state.statistics.count == resets {
            longest[0] = longest[0].max(time);
        }
    }

    fn resume(&self, random: u64) {
        self.starts.fetch_add(1, SeqCst);
        if let Err(e) = self.handle.resume(TIMEOUT) {
            return self.refused(&e);
        }
        self.resumes.fetch_add(1, SeqCst);
        if random.is_multiple_of(20) {
            // Unless the other thread does something, the guest continues.
            let look = || {
                let (reads, pauses) = (&self.choice.reads, &self.pauses);
                [reads, pauses, &self.starts].map(|n| n.load(SeqCst))
            };
            let before = look();
            wait_until("the guest continues", || look() != before);
        }
    }

    fn end(&self) {
        let ends = self.ends.load(SeqCst);
        self.starts.fetch_add(1, SeqCst);
        if self.handle.end() {
            wait_until("the machine ends", || self.ends.load(SeqCst) > ends);
        }
    }
}

#[test]
fn random_requests_of_two_threads_are_handled() {
    request_at_random(1_000);
}

#[test]
#[ignore = "takes minutes"]
fn random_requests_of_two_threads_are_handled_long() {
    request_at_random(100_000);
}

/// No guest asks for this.
const RUN_HAS_ENDED: Event = Event::SleepIgnored { sleep_type: 0xff };

fn request_at_random(count: u64) {
    let choice = Choice::new(true);
    let (mut machine, ram, _) = busy_machine(&choice);
    let (sender, events) = channel();
    let run_has_ended = sender.clone();
    let Stage::Built(built) = &mut machine.stage else {
        unreachable!();
    };
    built.kept.limits = Limits::new(Box::new(move |_, event| sender.send(event).unwrap()));
    let requests = Arc::new(Requests {
        handle: machine.handle(),
        ram,
        choice,
        starts: AtomicU64::new(0),
        ends: AtomicU64::new(0),
        pauses: AtomicU64::new(0),
        resumes: AtomicU64::new(0),
        refused: AtomicU64::new(0),
        checks: AtomicU64::new(0),
        longest: Mutex::default(),
    });
    let is_over = Arc::new(AtomicBool::new(false));
    let runner = {
        let (requests, is_over) = (Arc::clone(&requests), Arc::clone(&is_over));
        thread::spawn(move || {
            while !is_over.load(SeqCst) {
                assert_eq!(machine.run().unwrap(), End::Requested);
                run_has_ended.send(RUN_HAS_ENDED).unwrap();
                requests.ends.fetch_add(1, SeqCst);
            }
        })
    };
    let threads = [1, 2].map(|seed| {
        let requests = Arc::clone(&requests);
        thread::spawn(move || {
            let mut random = random_numbers(seed);
            let mut last = 0;
            loop {
                let handled = requests.handled();
                if handled >= count {
                    break;
                }
                let number = random() >> 8;
                // Requests that are refused take no time, so they must not lead to more ends.
                match random() % 200 {
                    0 if handled != last => requests.end(),
                    1 if handled != last => drop(requests.handle.reset()),
                    2..101 => requests.pause(number),
                    _ => requests.resume(number),
                }
                last = handled;
                // Often no time at all.
                spin(Duration::from_micros((random() % 200).saturating_sub(100)));
            }
        })
    });
    for thread in threads {
        // Every wait of these threads has a limit.
        thread.join().unwrap();
    }
    wait_until("the machine runs", || {
        requests.handle.state() != VmState::Ended
    });
    if requests.handle.state() == VmState::Paused {
        requests.handle.resume(TIMEOUT).unwrap();
        requests.resumes.fetch_add(1, SeqCst);
    }
    let reads = requests.choice.reads.load(SeqCst);
    wait_until("the guest continues", || {
        requests.choice.reads.load(SeqCst) > reads
    });
    is_over.store(true, SeqCst);
    requests.end();
    wait_until("the runner ends", || runner.is_finished());
    runner.join().unwrap();

    let [pauses, resumes, refused, checks, ends] = [
        &requests.pauses,
        &requests.resumes,
        &requests.refused,
        &requests.checks,
        &requests.ends,
    ]
    .map(|n| n.load(SeqCst));
    let [longest, with_resets] = *requests.longest.lock().unwrap();
    let resets = requests.handle.reset_statistics();
    println!(
        "{count} requests: {pauses} pauses, {resumes} resumes, {refused} refused; {checks} checks, \
         {ends} ends, {} resets; the longest pause took {longest:?}, with a reset {with_resets:?}",
        resets.count
    );
    assert!(checks > 0 && ends > 1 && resets.count > 0);

    // Every pause has its event, and a VM that continues was paused before.
    let mut is_paused = false;
    let mut found = [0, 0];
    for event in events.try_iter() {
        match event {
            RUN_HAS_ENDED => is_paused = false,
            Event::Paused => {
                assert!(!is_paused);
                is_paused = true;
                found[0] += 1;
            }
            Event::Resumed => {
                assert!(is_paused);
                is_paused = false;
                found[1] += 1;
            }
            _ => {}
        }
    }
    assert_eq!(found[0], pauses);
    // The machine can end while a thread resumes it.
    assert!(
        found[1] >= resumes && found[1] <= resumes + ends,
        "{found:?}"
    );
}

#[test]
fn each_state_allows_its_operations() {
    use OperationError::NotAllowed;
    let choice = Choice::new(false);
    let (mut machine, ram, _events) = busy_machine(&choice);
    let handle = machine.handle();
    let assert_not_allowed = |state| {
        assert_eq!(handle.state(), state);
        assert_eq!(handle.pause(TIMEOUT), Err(NotAllowed(state)));
        assert_eq!(handle.resume(TIMEOUT), Err(NotAllowed(state)));
    };
    assert_not_allowed(VmState::NotStarted);
    let (sender, results) = channel();
    let runner = thread::spawn(move || {
        for _ in 0..2 {
            let _ = sender.send(machine.run());
        }
        machine
    });
    wait_until("the machine runs", || handle.has_started());
    assert_eq!(handle.resume(TIMEOUT), Err(NotAllowed(VmState::Running)));
    handle.pause(TIMEOUT).unwrap();
    assert_eq!(handle.state(), VmState::Paused);
    assert_eq!(handle.pause(TIMEOUT), Err(NotAllowed(VmState::Paused)));
    assert_eq!(handle.press_power_button(), Ok(()));
    handle.resume(TIMEOUT).unwrap();
    assert_eq!(handle.state(), VmState::Running);
    wait_for_progress(&ram);
    // The end of a paused VM. The next one runs, and nothing of the pause is left.
    handle.pause(TIMEOUT).unwrap();
    assert!(handle.end());
    assert_requested(&results);
    wait_until("the machine runs", || handle.state() == VmState::Running);
    wait_until("there is RAM", || counters(&ram).is_some());
    wait_for_progress(&ram);
    assert!(handle.end());
    assert_requested(&results);
    drop(runner.join().unwrap());
    assert_not_allowed(VmState::Ended);
}

/// Calls `pause` on another thread, and returns when that waits.
fn pause_elsewhere(handle: &MachineHandle) -> Receiver<Result<(), OperationError>> {
    let (sender, result) = channel();
    let for_thread = handle.clone();
    thread::spawn(move || sender.send(for_thread.pause(TIMEOUT * 10)));
    wait_until("the pause begins", || handle.0.lock().hold == Hold::Wanted);
    result
}

/// The time is over while a device blocks a vCPU. The others must not stay paused.
#[test]
fn a_pause_that_takes_too_long_is_withdrawn() {
    let mut vm = Blocked::new(TIMEOUT * 10);
    let result = vm.handle.pause(Duration::from_millis(50));
    let Err(OperationError::TimedOut(LateAnswer::Vcpus(ids))) = result else {
        panic!("{result:?}");
    };
    assert!(ids.contains(&0), "{ids:?}");
    assert_eq!(vm.handle.state(), VmState::Running);
    {
        let state = vm.handle.0.lock();
        assert!(state.hold == Hold::No && state.operating.is_none());
    }
    // From now on, the device blocks nobody.
    vm.next = None;
    vm.unblock.send(()).unwrap();
    vm.handle.pause(TIMEOUT).unwrap();
    vm.handle.resume(TIMEOUT).unwrap();
    assert!(vm.handle.end());
    assert_requested(&vm.result);
    // The pause that failed has no event.
    let is_pause = |event: &Event| matches!(event, Event::Paused | Event::Resumed);
    let events: Vec<_> = vm.events.try_iter().filter(is_pause).collect();
    assert_eq!(events, [Event::Paused, Event::Resumed]);
}

/// The device still blocks the vCPU, so only the cancellation can have ended the pause.
#[test]
fn a_pause_that_is_canceled_is_withdrawn() {
    let mut vm = Blocked::new(TIMEOUT * 10);
    let pause = pause_elsewhere(&vm.handle);
    // The guest runs again as soon as the device lets it.
    assert!(!vm.handle.cancel_operations());
    let result = pause.recv_timeout(TIMEOUT).unwrap();
    assert_eq!(result, Err(OperationError::Canceled));
    assert_eq!(vm.handle.state(), VmState::Running);
    assert!(vm.handle.0.lock().hold == Hold::No);
    vm.next = None;
    vm.unblock.send(()).unwrap();
    // A later one has no effect either.
    assert_eq!(vm.handle.pause(TIMEOUT), Err(OperationError::Canceled));
    assert!(!vm.handle.cancel_operations());
    assert!(vm.handle.end());
    assert_requested(&vm.result);
    let is_pause = |event: &Event| matches!(event, Event::Paused | Event::Resumed);
    assert_eq!(vm.events.try_iter().filter(is_pause).count(), 0);
}

/// Whoever cancels learns whether the guest runs, and that does not change afterwards.
#[test]
fn a_cancellation_at_any_moment_of_a_pause_decides_whether_the_guest_runs() {
    let choice = Choice::new(false);
    for point in [Point::PauseWanted, Point::Paused] {
        let (machine, ram, _events) = busy_machine(&choice);
        let handle = machine.handle();
        let result = run(machine);
        wait_until("the machine runs", || handle.has_started());
        let for_hook = handle.clone();
        hook::set(point, move || assert!(!for_hook.cancel_operations()));
        assert_eq!(handle.pause(TIMEOUT), Err(OperationError::Canceled));
        wait_for_progress(&ram);
        assert!(handle.end());
        assert_requested(&result);
    }
    // After the pause, or without one.
    for is_paused in [true, false] {
        let (machine, ram, _events) = busy_machine(&choice);
        let handle = machine.handle();
        let result = run(machine);
        wait_until("the machine runs", || handle.has_started());
        if is_paused {
            handle.pause(TIMEOUT).unwrap();
        }
        assert_eq!(handle.cancel_operations(), is_paused);
        if is_paused {
            assert_eq!(handle.resume(TIMEOUT), Err(OperationError::Canceled));
            assert_eq!(handle.state(), VmState::Paused);
            assert!(vm_is_paused(&handle.0.lock()));
        } else {
            wait_for_progress(&ram);
        }
        assert!(handle.end());
        assert_requested(&result);
    }
}

/// The resume waits for the next VM, and must not let that one run.
#[test]
fn a_resume_during_a_reset_can_be_canceled() {
    let choice = Choice::new(false);
    let (machine, ram, events) = busy_machine(&choice);
    let handle = machine.handle();
    let result = run(machine);
    wait_until("the machine runs", || handle.has_started());
    handle.pause(TIMEOUT).unwrap();
    let creation = choice.creation.lock().unwrap();
    handle.reset().unwrap();
    let resuming = handle.clone();
    let resume = thread::spawn(move || resuming.resume(TIMEOUT * 10));
    wait_until("the resume begins", || handle.0.lock().operating.is_some());
    assert!(handle.cancel_operations());
    wait_until("the resume ends", || resume.is_finished());
    assert_eq!(resume.join().unwrap(), Err(OperationError::Canceled));
    drop(creation);
    wait_until("the next VM exists", || vm_is_paused(&handle.0.lock()));
    assert_eq!(counters(&ram), Some([0; VCPUS]));
    assert!(handle.end());
    assert_requested(&result);
    assert!(!events.try_iter().any(|event| event == Event::Resumed));
}

/// The machine can be used again.
#[test]
fn a_cancellation_does_not_last_longer_than_the_run() {
    let choice = Choice::new(false);
    let (mut machine, ram, _events) = busy_machine(&choice);
    let handle = machine.handle();
    let (sender, results) = channel();
    thread::spawn(move || {
        for _ in 0..2 {
            let _ = sender.send(machine.run());
        }
    });
    wait_until("the machine runs", || handle.has_started());
    wait_for_progress(&ram);
    handle.cancel_operations();
    assert!(handle.end());
    assert_requested(&results);
    wait_until("it runs again", || handle.state() == VmState::Running);
    handle.pause(TIMEOUT).unwrap();
    assert!(handle.end());
    assert_requested(&results);
}

/// A device never answers. The end works anyway, and whoever waits for the pause learns it
/// before the time for the vCPUs is over.
#[test]
fn the_end_does_not_wait_for_a_pause() {
    let vm = Blocked::new(Duration::from_secs(3));
    let pause = pause_elsewhere(&vm.handle);
    assert_eq!(vm.handle.pause(TIMEOUT), Err(OperationError::Busy));
    assert_eq!(vm.handle.resume(TIMEOUT), Err(OperationError::Busy));
    assert_eq!(vm.handle.press_power_button(), Ok(()));
    assert!(vm.handle.end());
    assert_eq!(
        pause.recv_timeout(TIMEOUT).unwrap(),
        Err(OperationError::Ended)
    );
    assert!(vm.handle.pause(TIMEOUT).is_err());
    let result = vm.result.recv_timeout(TIMEOUT).unwrap();
    assert!(matches!(result, Err(MachineError::NotEnded(_))));
}

#[test]
fn a_power_off_and_a_failure_end_a_pause() {
    for what in [Next::Ask(ConfigChange::PowerOff), Next::Panic] {
        let mut vm = Blocked::new(TIMEOUT * 10);
        let pause = pause_elsewhere(&vm.handle);
        vm.last(what);
        let result = pause.recv_timeout(TIMEOUT).unwrap();
        assert_eq!(result, Err(OperationError::Ended));
        // This was known although the VM still existed.
        assert!(vm.result.try_recv().is_err());
        vm.unblock.send(()).unwrap();
        let _ = vm.result.recv_timeout(TIMEOUT).unwrap();
    }
}

/// The control thread waits for a device, so it does not know that the power is off.
#[test]
fn a_power_off_ends_a_pause_although_the_control_thread_is_blocked() {
    // How long the pause took to notice it, once for each kind.
    let mut fastest = [Duration::MAX; 2];
    for round in 0..10 {
        let is_reset = round % 2 == 1;
        let mut vm = Blocked::new(TIMEOUT * 10);
        vm.block_control();
        if is_reset {
            // The pause then waits for the next VM and not for the vCPUs.
            vm.handle.reset().unwrap();
        }
        let pause = pause_elsewhere(&vm.handle);
        assert!(pause.recv_timeout(Duration::from_millis(50)).is_err());
        let start = Instant::now();
        vm.last(Next::Ask(ConfigChange::PowerOff));
        let result = pause.recv_timeout(TIMEOUT).unwrap();
        let fastest = &mut fastest[usize::from(is_reset)];
        *fastest = start.elapsed().min(*fastest);
        assert_eq!(result, Err(OperationError::Ended));
        assert!(vm.result.try_recv().is_err());
        // The same is true for whoever asks later.
        assert_eq!(vm.handle.pause(TIMEOUT), Err(OperationError::Ended));
        assert_eq!(vm.handle.reset(), Err(OperationError::Ended));
        vm.unblock.send(()).unwrap();
        let result = vm.result.recv_timeout(TIMEOUT).unwrap();
        assert_eq!(result.unwrap(), End::PoweredOff);
        assert_eq!(vm.handle.reset_statistics().count, 0);
    }
    println!("a pause ended after {fastest:?}");
    // Not only because it looks from time to time.
    assert!(fastest.iter().all(|&time| time < REPEAT / 2));
}

/// The vCPUs have paused, but the VM is reset or ends before the pause is complete.
#[test]
fn a_request_at_the_last_moment_of_a_pause_is_not_overlooked() {
    let choice = Choice::new(false);
    let (machine, ram, events) = busy_machine(&choice);
    let handle = machine.handle();
    let result = run(machine);
    wait_until("the machine runs", || handle.has_started());
    wait_for_progress(&ram);
    let for_hook = handle.clone();
    hook::set(Point::Paused, move || {
        for_hook.reset().unwrap();
    });
    handle.pause(TIMEOUT).unwrap();
    // This is the next VM.
    assert_eq!(handle.reset_statistics().count, 1);
    assert!(vm_is_paused(&handle.0.lock()));
    assert_eq!(counters(&ram), Some([0; VCPUS]));
    handle.resume(TIMEOUT).unwrap();
    let for_hook = handle.clone();
    hook::set(Point::Paused, move || assert!(for_hook.end()));
    assert_eq!(handle.pause(TIMEOUT), Err(OperationError::Ended));
    assert_requested(&result);
    let is_pause = |event: &Event| matches!(event, Event::Paused | Event::Resumed);
    let events: Vec<_> = events.iter().filter(is_pause).collect();
    assert_eq!(events, [Event::Paused, Event::Resumed]);
}

/// The pause has succeeded, but the caller does not know it yet. Whoever cancels it has to know that
/// the guest will not run any more, or would wait for it.
#[test]
fn a_cancellation_at_the_end_of_a_pause_knows_that_the_guest_stays_paused() {
    let choice = Choice::new(false);
    let (machine, _, _) = busy_machine(&choice);
    let handle = machine.handle();
    let result = run(machine);
    wait_until("the machine runs", || handle.has_started());
    let for_hook = handle.clone();
    hook::set(Point::PauseDone, move || {
        assert!(for_hook.0.lock().operating.is_some());
        assert!(for_hook.cancel_operations());
    });
    handle.pause(TIMEOUT).unwrap();
    assert_eq!(handle.state(), VmState::Paused);
    assert!(handle.end());
    assert_requested(&result);
}

/// The guest can have done something, so the caller must not think that the VM was only paused.
#[test]
fn an_end_after_the_vcpus_may_run_interrupts_the_resume() {
    let choice = Choice::new(false);
    let (machine, _, _) = busy_machine(&choice);
    let handle = machine.handle();
    let result = run(machine);
    wait_until("the machine runs", || handle.has_started());
    handle.pause(TIMEOUT).unwrap();
    let for_hook = handle.clone();
    hook::set(Point::Resumed, move || {
        assert!(for_hook.end());
        // Also if the request has been forgotten already.
        wait_until("the machine ends", || {
            matches!(for_hook.0.lock().phase, Phase::Finished)
        });
    });
    let resumed = handle.resume(TIMEOUT);
    assert_eq!(resumed, Err(OperationError::ResumeInterrupted));
    assert_requested(&result);
}

/// It does not matter who ends the VM. After a reset, there is another one that runs.
#[test]
fn a_resume_succeeds_only_if_a_vm_runs_afterwards() {
    enum What {
        PowerOff,
        Failure,
        Reset,
    }
    for what in [What::PowerOff, What::Failure, What::Reset] {
        let choice = Choice::new(false);
        let (machine, _, _) = busy_machine(&choice);
        let handle = machine.handle();
        let result = run(machine);
        wait_until("the machine runs", || handle.has_started());
        handle.pause(TIMEOUT).unwrap();
        let expected = match what {
            What::PowerOff => {
                choice.power_off.store(true, SeqCst);
                Err(OperationError::ResumeInterrupted)
            }
            What::Failure => {
                *choice.random.lock().unwrap() = Box::new(|| panic!("a part of the test"));
                Err(OperationError::ResumeInterrupted)
            }
            What::Reset => {
                *choice.next_reset.lock().unwrap() = Some(Instant::now());
                let mut has_reset = false;
                *choice.random.lock().unwrap() =
                    Box::new(move || u64::from(std::mem::replace(&mut has_reset, true)));
                Ok(())
            }
        };
        let for_hook = handle.clone();
        // From now, because the machine can forget them before they have to end.
        let vcpus = handle.0.lock().announced_vcpus().cloned().unwrap();
        let is_reset = matches!(what, What::Reset);
        hook::set(Point::Resumed, move || {
            wait_until("the VM ends", || {
                if is_reset {
                    for_hook.reset_statistics().count == 1
                } else {
                    // The result can be known before the vCPUs have to end. If all of them run in
                    // between, the resume is a success.
                    for_hook.result().is_some() && vcpus.is_ending()
                }
            });
        });
        assert_eq!(handle.resume(TIMEOUT), expected);
        handle.end();
        let _ = result.recv_timeout(TIMEOUT).expect("the machine ends");
    }
}

/// The machine has no result yet, and only the request tells that no other VM follows.
#[test]
fn an_end_interrupts_a_resume_before_the_machine_has_a_result() {
    let (machine, _, _) = busy_machine(&Choice::new(false));
    let handle = machine.handle();
    let (go, wait) = channel::<()>();
    let result = run_with(machine, Point::Over, move |_| {
        let _ = wait.recv();
    });
    wait_until("the machine runs", || handle.has_started());
    handle.pause(TIMEOUT).unwrap();
    let for_hook = handle.clone();
    hook::set(Point::Resumed, move || assert!(for_hook.end()));
    let resumed = handle.resume(TIMEOUT);
    assert_eq!(resumed, Err(OperationError::ResumeInterrupted));
    assert_eq!(handle.result(), None);
    go.send(()).unwrap();
    ended(&result);
}

/// A function whose I/O goes on after the VM has ended, as long as somebody keeps the list.
struct Endless {
    function: Function,
    io: Arc<Mutex<Vec<IoCompletion>>>,
}

impl PciFunction for Endless {
    fn config_read(&self, offset: usize, data: &mut [u8]) {
        self.function.config_read(offset, data);
    }
    fn config_write(&self, offset: usize, data: &[u8]) -> Option<ConfigChange> {
        self.function.config_write(offset, data)
    }
    fn decoding(&self) -> Decoding {
        self.function.decoding()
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

/// It is decided that the VM or the next one has failed, and nothing but an event tells it yet. Only
/// with a `failure_timeout`, the operator can still reset it.
fn assert_reset_during_event(handle: &MachineHandle, failure_timeout: Duration) {
    let is_final = failure_timeout.is_zero();
    let is_ending = handle.status().activity == Some(Activity::Ending);
    assert_eq!(is_ending, is_final);
    let expected = match is_final {
        true => Err(OperationError::Ended),
        false => Ok(1),
    };
    assert_eq!(handle.reset(), expected);
}

/// The receiver of the event about I/O that does not end takes long. The machine has no result and
/// has not failed yet, but it is decided that no VM follows.
#[test]
fn a_slow_receiver_of_events_does_not_hide_that_no_vm_can_follow() {
    for failure_timeout in [Duration::ZERO, Duration::MAX] {
        let io = Arc::new(Mutex::new(Vec::new()));
        let for_device = Arc::clone(&io);
        let (mut config, _, _) = busy_config(&Choice::new(false), move |_| {
            Arc::new(Endless {
                function: Function::new(),
                io: Arc::clone(&for_device),
            })
        });
        let (sender, is_reported) = channel();
        let (go, wait) = channel::<()>();
        config.on_event = Box::new(move |_, event| {
            if event == (Event::IoNotFinished { slot: 5.into() }) {
                let _ = sender.send(());
                let _ = wait.recv();
            }
        });
        config.failure_timeout = failure_timeout;
        let mut machine = Machine::new(Host::open().unwrap(), config).unwrap();
        machine.leave_timeout = Duration::from_millis(1);
        let handle = machine.handle();
        let result = run(machine);
        wait_until("the machine runs", || handle.has_started());
        handle.pause(TIMEOUT).unwrap();
        let for_hook = handle.clone();
        hook::set(Point::Resumed, move || {
            for_hook.reset().unwrap();
            is_reported.recv_timeout(TIMEOUT).unwrap();
            assert_reset_during_event(&for_hook, failure_timeout);
        });
        let resumed = handle.resume(TIMEOUT);
        assert_eq!(resumed, Err(OperationError::ResumeInterrupted));
        assert_eq!(handle.result(), None);
        assert_eq!(handle.state(), VmState::Running);
        drop(go);
        let is_io = |error: &str| error.contains("PCI slots [5]");
        if failure_timeout.is_zero() {
            let error = result.recv_timeout(TIMEOUT).unwrap().unwrap_err();
            assert!(is_io(&error.to_string()), "{error}");
            continue;
        }
        wait_until("the VM has failed", || handle.state() == VmState::Failed);
        assert!(is_io(&handle.result().unwrap().unwrap_err()));
        // From now on, the phase tells it.
        assert!(!handle.0.lock().next_vm_failed);
        assert!(handle.end());
        let _ = result.recv_timeout(TIMEOUT).expect("the machine ends");
    }
}

/// The same if the vCPUs do not end, and the host has refused to send a signal to one of them. The
/// event about the signal comes before the machine tells how the VM has ended.
#[test]
fn a_slow_receiver_of_events_does_not_hide_that_a_vcpu_has_not_ended() {
    for failure_timeout in [Duration::ZERO, Duration::MAX] {
        let choice = Choice::new(false);
        let (mut config, _, _) = busy_config(&choice, |_| Arc::new(Function::new()));
        let mut add_devices = config.add_devices;
        config.add_devices = Box::new(move |vm, root, editor| {
            // Longer than all other vCPUs need, so that only the blocked ones are left.
            editor.ending.set_timeout_for_test(Duration::from_secs(1));
            add_devices(vm, root, editor)
        });
        let (sender, is_reported) = channel();
        let (go, wait) = channel::<()>();
        config.on_event = Box::new(move |_, event| {
            if let Event::SignalNotSent { .. } = event {
                let _ = sender.send(());
                let _ = wait.recv();
            }
        });
        config.failure_timeout = failure_timeout;
        let machine = Machine::new(Host::open().unwrap(), config).unwrap();
        let handle = machine.handle();
        let result = run(machine);
        wait_until("the machine runs", || handle.has_started());
        handle.pause(TIMEOUT).unwrap();
        // From now on, the device keeps every vCPU that asks it.
        let block = choice.random.lock().unwrap();
        let (for_hook, waits) = (handle.clone(), Arc::clone(&choice));
        hook::set(Point::Resumed, move || {
            wait_until("a vCPU is blocked", || waits.is_waited_for());
            let vcpus = for_hook.0.lock().announced_vcpus().cloned().unwrap();
            vcpus.set_signal_error_for_test(libc::EAGAIN);
            for_hook.reset().unwrap();
            is_reported.recv_timeout(TIMEOUT).unwrap();
            assert_reset_during_event(&for_hook, failure_timeout);
        });
        let resumed = handle.resume(TIMEOUT);
        assert_eq!(resumed, Err(OperationError::ResumeInterrupted));
        assert_eq!(handle.result(), None);
        assert_eq!(handle.state(), VmState::Running);
        drop(go);
        if failure_timeout.is_zero() {
            let result = result.recv_timeout(TIMEOUT).unwrap();
            assert!(
                matches!(result, Err(MachineError::NotEnded(_))),
                "{result:?}"
            );
            drop(block);
            continue;
        }
        wait_until("the VM has failed", || handle.state() == VmState::Failed);
        // From now on, the phase tells it.
        assert!(!handle.0.lock().next_vm_failed);
        drop(block);
        // The operator can still decide that another one follows.
        handle.reset().unwrap();
        wait_until("the next VM runs", || {
            handle.state() == VmState::Running && handle.has_started()
        });
        assert!(handle.end());
        assert_requested(&result);
    }
}

/// A function whose BAR the host does not remove, as long as somebody wants that.
struct Fixed {
    function: Function,
    is_fixed: Arc<AtomicBool>,
}

impl Fixed {
    fn new(is_fixed: &Arc<AtomicBool>) -> Self {
        Self {
            function: Function::new(),
            is_fixed: Arc::clone(is_fixed),
        }
    }
}

impl PciFunction for Fixed {
    fn config_read(&self, offset: usize, data: &mut [u8]) {
        self.function.config_read(offset, data);
    }
    fn config_write(&self, offset: usize, data: &[u8]) -> Option<ConfigChange> {
        self.function.config_write(offset, data)
    }
    fn decoding(&self) -> Decoding {
        self.function.decoding()
    }
    fn detach_bar(&self, _: u8, _: AddressRange, _: &mut SlowOperations) -> io::Result<()> {
        match self.is_fixed.load(SeqCst) {
            true => Err(io::Error::other("a part of the test")),
            false => Ok(()),
        }
    }
    fn bus_master_disabled(&self, _: &mut SlowOperations, io: IoCompletion) {
        io.complete();
    }
    fn stop(&self, stopped: StopCompletion) {
        stopped.complete();
    }
    fn resume(&self, _: &mut SlowOperations) {}
    fn oldest_io(&self) -> Option<Instant> {
        None
    }
}

/// Waits until the guest runs after the first reset.
fn wait_for_next_vm(handle: &MachineHandle, ram: &Ram) {
    wait_until("the reset begins", || handle.reset_statistics().count == 1);
    // Nobody can have the RAM of the last VM any more when this is the one of the next.
    wait_until("the next VM exists", || {
        handle.0.lock().announced_vcpus().is_some()
    });
    wait_for_progress(ram);
}

/// The VM has failed because of a BAR, and the receiver of the event about that takes long. A reset
/// that the operator asks for meanwhile is refused or done.
#[test]
fn a_slow_receiver_of_events_does_not_hide_that_a_bar_was_not_removed() {
    for failure_timeout in [Duration::ZERO, Duration::MAX] {
        let is_fixed = Arc::new(AtomicBool::new(true));
        let for_device = Arc::clone(&is_fixed);
        let (mut config, ram, _) = busy_config(&Choice::new(false), move |_| {
            Arc::new(Fixed::new(&for_device))
        });
        let (sender, is_reported) = channel();
        let (go, wait) = channel::<()>();
        config.on_event = Box::new(move |_, event| {
            if let Event::BarNotRemoved { .. } = event {
                let _ = sender.send(());
                let _ = wait.recv();
            }
        });
        config.failure_timeout = failure_timeout;
        let machine = Machine::new(Host::open().unwrap(), config).unwrap();
        let handle = machine.handle();
        let result = run(machine);
        is_reported.recv_timeout(TIMEOUT).unwrap();
        let error = MachineError::BarNotRemoved.to_string();
        assert_eq!(handle.result(), Some(Err(error)));
        assert_reset_during_event(&handle, failure_timeout);
        is_fixed.store(false, SeqCst);
        drop(go);
        if failure_timeout.is_zero() {
            let error = result.recv_timeout(TIMEOUT).unwrap().unwrap_err();
            assert!(matches!(error, MachineError::BarNotRemoved), "{error}");
            continue;
        }
        wait_for_next_vm(&handle, &ram);
        assert!(handle.end());
        assert_requested(&result);
    }
}

/// The VM has failed, and somebody resets it. A resume that decides its result before the machine has
/// begun with the next VM is interrupted, although that VM runs later. A resume that decides it
/// afterwards is a success.
#[test]
fn a_reset_after_a_failure_counts_for_the_resume_when_it_has_begun() {
    for has_begun in [false, true] {
        let is_fixed = Arc::new(AtomicBool::new(false));
        let for_device = Arc::clone(&is_fixed);
        let (mut config, ram, _) = busy_config(&Choice::new(false), move |_| {
            Arc::new(Fixed::new(&for_device))
        });
        let (go, wait) = channel::<()>();
        config.on_event = Box::new(move |_, event| {
            if let Event::Failed { .. } = event {
                let _ = wait.recv();
            }
        });
        config.failure_timeout = Duration::MAX;
        let machine = Machine::new(Host::open().unwrap(), config).unwrap();
        let handle = machine.handle();
        let result = run(machine);
        wait_until("the machine runs", || handle.has_started());
        handle.pause(TIMEOUT).unwrap();
        // The VM fails when its guest moves the device.
        is_fixed.store(true, SeqCst);
        let (for_hook, for_go) = (handle.clone(), go.clone());
        hook::set(Point::Resumed, move || {
            wait_until("the VM has failed", || for_hook.state() == VmState::Failed);
            is_fixed.store(false, SeqCst);
            assert_eq!(for_hook.reset(), Ok(1));
            if has_begun {
                for_go.send(()).unwrap();
                wait_until("the reset begins", || {
                    for_hook.reset_statistics().count == 1
                });
            }
        });
        let expected = match has_begun {
            true => Ok(()),
            false => Err(OperationError::ResumeInterrupted),
        };
        assert_eq!(handle.resume(TIMEOUT), expected);
        let _ = go.send(());
        wait_for_next_vm(&handle, &ram);
        assert!(handle.end());
        assert_requested(&result);
    }
}

/// A function that keeps the control thread when the guest moves it.
struct Keeper {
    function: Function,
    keeps: AtomicBool,
    has_control: AtomicBool,
}

impl PciFunction for Keeper {
    fn config_read(&self, offset: usize, data: &mut [u8]) {
        self.function.config_read(offset, data);
    }
    fn config_write(&self, offset: usize, data: &[u8]) -> Option<ConfigChange> {
        self.function.config_write(offset, data)
    }
    fn decoding(&self) -> Decoding {
        let start = Instant::now();
        while self.keeps.load(SeqCst) && start.elapsed() < TIMEOUT {
            self.has_control.store(true, SeqCst);
            thread::sleep(Duration::from_millis(1));
        }
        self.function.decoding()
    }
    fn bus_master_disabled(&self, _: &mut SlowOperations, io: IoCompletion) {
        io.complete();
    }
    fn stop(&self, stopped: StopCompletion) {
        stopped.complete();
    }
    fn resume(&self, _: &mut SlowOperations) {}
    fn oldest_io(&self) -> Option<Instant> {
        None
    }
}

/// The control thread waits for a device, so neither it nor the machine knows that the power is off.
#[test]
fn a_power_off_interrupts_a_resume_although_the_control_thread_is_blocked() {
    let keeper = Arc::new(Keeper {
        function: Function::new(),
        keeps: AtomicBool::new(false),
        has_control: AtomicBool::new(false),
    });
    let choice = Choice::new(false);
    // No vCPU moves the device yet. Otherwise, all could do so after the pause, and then none turns
    // the power off.
    *choice.random.lock().unwrap() = Box::new(|| 0);
    let device = Arc::clone(&keeper);
    let (machine, _, _) = busy_machine_with(&choice, move |_| Arc::clone(&device) as _);
    let handle = machine.handle();
    let result = run(machine);
    wait_until("the machine runs", || handle.has_started());
    handle.pause(TIMEOUT).unwrap();
    // The first answer lets one vCPU move the device, and the others go on (see [`Choice::read`]).
    let mut next = 2_u64 << 32;
    *choice.random.lock().unwrap() = Box::new(move || std::mem::take(&mut next));
    keeper.keeps.store(true, SeqCst);
    let (for_hook, device) = (handle.clone(), Arc::clone(&keeper));
    hook::set(Point::Resumed, move || {
        wait_until("the control thread is blocked", || {
            device.has_control.load(SeqCst)
        });
        choice.power_off.store(true, SeqCst);
        // Before that, all vCPUs run, and the resume is a success.
        wait_until("the vCPUs have to end", || {
            let state = for_hook.0.lock();
            let vcpus = state.announced_vcpus().unwrap();
            vcpus.is_ending()
        });
    });
    let resumed = handle.resume(TIMEOUT);
    assert_eq!(resumed, Err(OperationError::ResumeInterrupted));
    assert_eq!(handle.result(), None);
    keeper.keeps.store(false, SeqCst);
    let end = result.recv_timeout(TIMEOUT).unwrap();
    assert_eq!(end.unwrap(), End::PoweredOff);
}

/// The VM of the operation has ended, and somebody starts the machine again. That is no success of the
/// resume, although nothing but the number of the run tells it.
#[test]
fn a_new_start_does_not_hide_that_a_resume_was_interrupted() {
    let (mut machine, _, _) = busy_machine(&Choice::new(false));
    let handle = machine.handle();
    let (sender, results) = channel();
    thread::spawn(move || {
        for _ in 0..2 {
            let _ = sender.send(machine.run());
        }
    });
    wait_until("the machine runs", || handle.has_started());
    handle.pause(TIMEOUT).unwrap();
    let for_hook = handle.clone();
    hook::set(Point::Resumed, move || {
        assert!(for_hook.end());
        // It gets no further, because the resume still keeps the last VM.
        wait_until("the machine is started again", || {
            let state = for_hook.0.lock();
            state.runs == 2 && matches!(state.phase, Phase::Starting)
        });
    });
    let resumed = handle.resume(TIMEOUT);
    assert_eq!(resumed, Err(OperationError::ResumeInterrupted));
    assert_requested(&results);
    wait_until("the next VM runs", || {
        handle.0.lock().announced_vcpus().is_some()
    });
    assert!(handle.end());
    assert_requested(&results);
}

/// The machine ends and starts again after the operation has begun.
#[test]
fn an_operation_has_no_effect_on_a_vm_that_was_started_later() {
    for action in [Action::Pause, Action::Resume] {
        let choice = Choice::new(false);
        let (mut machine, ram, events) = busy_machine(&choice);
        let handle = machine.handle();
        let (sender, results) = channel();
        thread::spawn(move || {
            for _ in 0..2 {
                let _ = sender.send(machine.run());
            }
        });
        wait_until("the machine runs", || handle.has_started());
        if action == Action::Resume {
            handle.pause(TIMEOUT).unwrap();
        }
        let mut operation = Operation::begin(&handle.0, action).unwrap();
        assert!(handle.end());
        assert_requested(&results);
        wait_until("the machine runs again", || {
            let state = handle.0.lock();
            state.runs == 2 && state.announced_vcpus().is_some()
        });
        let limit = Limit::new(TIMEOUT);
        let result = match action {
            Action::Pause => operation.pause(&limit),
            _ => operation.resume(PauseReasons::OPERATOR, &limit),
        };
        assert_eq!(result, Err(OperationError::Ended), "{action:?}");
        drop(operation);
        // It has left nothing behind either.
        assert_eq!(handle.state(), VmState::Running);
        wait_for_progress(&ram);
        assert!(handle.end());
        assert_requested(&results);
        let events: Vec<_> = events.iter().collect();
        assert!(!events.contains(&Event::Resumed), "{events:?}");
        let pauses = events.iter().filter(|e| **e == Event::Paused).count();
        assert_eq!(pauses, usize::from(action == Action::Resume));
    }
}

/// It would wait for itself.
#[test]
fn the_thread_that_runs_the_vm_cannot_pause_or_resume_it() {
    let mut config = config(&image_with(first()), b"");
    config.ram_allocation = RamAllocation::OnDemand;
    let handle = Arc::new(OnceLock::<MachineHandle>::new());
    let (sender, results) = channel();
    let for_event = Arc::clone(&handle);
    config.on_event = Box::new(move |_, event| {
        let handle = for_event.get().unwrap();
        let timeout = Duration::from_secs(1);
        match event {
            // Here, there is no VM that could be paused, and later there is one.
            Event::Started { .. } | Event::Paused => {
                let results = [handle.pause(timeout), handle.resume(timeout)];
                sender.send(results).unwrap();
            }
            _ => {}
        }
    });
    let machine = Machine::new(Host::open().unwrap(), config).unwrap();
    assert!(handle.set(machine.handle()).is_ok());
    let handle = handle.get().unwrap();
    let result = run(machine);
    let refused = [const { Err(OperationError::WrongThread) }; 2];
    assert_eq!(results.recv_timeout(TIMEOUT).unwrap(), refused);
    // Other threads can.
    wait_until("the machine runs", || handle.has_started());
    handle.pause(TIMEOUT).unwrap();
    assert_eq!(results.recv_timeout(TIMEOUT).unwrap(), refused);
    assert_eq!(handle.state(), VmState::Paused);
    handle.resume(TIMEOUT).unwrap();
    assert!(handle.end());
    assert_requested(&result);
}

/// The guest can run already when the time is over, so whoever has resumed the VM must not think
/// that it is still paused.
#[test]
fn a_late_resume_is_another_error_than_a_paused_vm() {
    let choice = Choice::new(false);
    let (machine, ram, _events) = busy_machine(&choice);
    let handle = machine.handle();
    let result = run(machine);
    wait_until("the machine runs", || handle.has_started());
    let mut late = 0;
    // The vCPUs hardly ever leave the pause without any time.
    for _ in 0..1000 {
        handle.pause(TIMEOUT).unwrap();
        let result = handle.resume(Duration::ZERO);
        assert_eq!(handle.state(), VmState::Running);
        match result {
            Ok(()) => {}
            Err(OperationError::ResumedLate(ids)) => {
                assert!(!ids.is_empty() && ids.iter().all(|&id| id < VCPUS as u32));
                late += 1;
            }
            Err(e) => panic!("{e}"),
        }
        if late == 3 {
            break;
        }
    }
    assert!(late > 0);
    wait_for_progress(&ram);
    assert!(handle.end());
    assert_requested(&result);
}

/// The control thread does not handle requests while it delivers an event.
#[test]
fn a_pause_waits_for_the_control_thread() {
    let choice = Choice::new(false);
    let (mut machine, ram, _) = busy_machine(&choice);
    let (sender, continues) = channel::<()>();
    let entered = Arc::new(AtomicU32::new(0));
    let count = Arc::clone(&entered);
    let Stage::Built(built) = &mut machine.stage else {
        unreachable!();
    };
    built.kept.limits = Limits::new(Box::new(move |_, event| {
        if event == Event::Paused {
            count.fetch_add(1, SeqCst);
            let _ = continues.recv();
        }
    }));
    let handle = machine.handle();
    let result = run(machine);
    wait_until("the machine runs", || handle.has_started());
    handle.pause(TIMEOUT).unwrap();
    wait_until("the event arrives", || entered.load(SeqCst) == 1);
    handle.resume(TIMEOUT).unwrap();
    // The first of these can also find a vCPU that waits for the control thread.
    let late = handle.pause(Duration::from_millis(500)).unwrap_err();
    assert!(matches!(late, OperationError::TimedOut(_)), "{late}");
    // The guest does not need the control thread if it does not move the BAR.
    {
        let state = handle.0.lock();
        let Phase::Running { vcpus, .. } = &state.phase else {
            unreachable!();
        };
        let deadline = Some(Instant::now() + Duration::from_millis(100));
        let answer = vcpus.wait_for_control(deadline);
        assert_eq!(answer, Err(RecvTimeoutError::Timeout));
    }
    drop(sender);
    wait_for_progress(&ram);
    handle.pause(TIMEOUT).unwrap();
    assert!(handle.end());
    assert_requested(&result);
}

/// Without the threads, which are different each time.
fn started(paused: bool) -> Event {
    let threads = Vec::new();
    Event::Started { threads, paused }
}

/// Whoever pins the vCPUs to CPUs of the host, for example, does it before the guest begins.
#[test]
fn a_vm_can_begin_with_a_pause() {
    for is_reset in [false, true] {
        let choice = Choice::new(false);
        let (machine, ram, events) = busy_machine(&choice);
        let handle = machine.handle();
        machine.pause_at_start();
        assert_eq!(handle.state(), VmState::NotStarted);
        let result = run(machine);
        wait_until("the VM is there", || handle.has_started());
        assert_eq!(handle.state(), VmState::Paused);
        if is_reset {
            assert_eq!(handle.reset(), Ok(1));
            wait_until("the next VM is there", || {
                let state = handle.0.lock();
                state.statistics.count == 1 && state.announced_vcpus().is_some()
            });
        }
        spin(Duration::from_millis(20));
        assert_eq!(counters(&ram), Some([0; VCPUS]));
        // Somebody pauses it already.
        assert_eq!(
            handle.pause(TIMEOUT),
            Err(OperationError::NotAllowed(VmState::Paused))
        );
        handle.resume(TIMEOUT).unwrap();
        wait_for_progress(&ram);
        assert!(handle.end());
        assert_requested(&result);
        let events = events.try_iter().filter_map(|event| match event {
            Event::Started { paused, .. } => Some(started(paused)),
            event @ (Event::Reset(_) | Event::Paused | Event::Resumed) => Some(event),
            _ => None,
        });
        let expected: &[_] = match is_reset {
            false => &[started(true), Event::Resumed],
            true => &[
                started(true),
                Event::Reset(ResetReason::Operator),
                started(true),
                Event::Resumed,
            ],
        };
        assert_eq!(events.collect::<Vec<_>>(), expected);
    }
}

/// Nobody has to wait for a guest that has done nothing.
#[test]
fn a_vm_that_has_never_run_can_end() {
    let (machine, ram, _events) = busy_machine(&Choice::new(false));
    let handle = machine.handle();
    machine.pause_at_start();
    let result = run(machine);
    wait_until("the VM is there", || handle.has_started());
    // As `tivisor run` does after a signal. It stays paused.
    assert!(handle.cancel_operations());
    assert_eq!(counters(&ram), Some([0; VCPUS]));
    assert!(handle.end());
    assert_requested(&result);
}

/// A guest or an operator that resets the VM does not avoid the pause.
#[test]
fn a_pause_during_a_reset_stops_the_next_vm_before_its_first_instruction() {
    let choice = Choice::new(false);
    let (machine, ram, events) = busy_machine(&choice);
    let handle = machine.handle();
    let result = run(machine);
    wait_until("the machine runs", || handle.has_started());
    for round in 0..20 {
        wait_for_progress(&ram);
        // Without this, the next VM could run before the pause begins.
        let creation = choice.creation.lock().unwrap();
        handle.reset().unwrap();
        if round % 2 == 0 {
            let pause = pause_elsewhere(&handle);
            drop(creation);
            pause.recv_timeout(TIMEOUT).unwrap().unwrap();
        } else {
            // The same, but the pause learns late that the VM exists.
            let operation = Operation::begin(&handle.0, Action::Pause).unwrap();
            handle.0.lock().hold = Hold::Wanted;
            drop(creation);
            wait_until("the next VM exists", || {
                let state = handle.0.lock();
                state.statistics.count == round + 1 && state.announced_vcpus().is_some()
            });
            thread::sleep(Duration::from_millis(20));
            assert_eq!(counters(&ram), Some([0; VCPUS]));
            operation.pause(&Limit::new(TIMEOUT)).unwrap();
        }
        assert_eq!(handle.reset_statistics().count, round + 1);
        assert_eq!(counters(&ram), Some([0; VCPUS]));
        spin(Duration::from_millis(1));
        assert_eq!(counters(&ram), Some([0; VCPUS]));
        handle.resume(TIMEOUT).unwrap();
    }
    assert!(handle.end());
    assert_requested(&result);
    let events: Vec<_> = events
        .try_iter()
        .filter(|e| {
            use Event::{ClockNotShared, HugePagesMissing, NewGenerationId};
            !matches!(
                e,
                HugePagesMissing(_) | ClockNotShared(_) | NewGenerationId(_)
            )
        })
        .map(|e| match e {
            Event::Started { paused, .. } => started(paused),
            e => e,
        })
        .collect();
    let round = [
        Event::Reset(ResetReason::Operator),
        // This VM is paused only by the event after this one.
        started(false),
        Event::Paused,
        Event::Resumed,
    ];
    assert_eq!(events[0], started(false));
    assert_eq!(events.len(), 1 + 20 * round.len());
    for events in events[1..].chunks(round.len()) {
        assert_eq!(events, round);
    }
}

/// Whichever comes first, the VM is paused afterwards. It has not run since the reset, unless it
/// did so before the pause began. The tests with [`Choice::creation`] and [`Point::Paused`] do not
/// depend on time.
#[test]
fn a_reset_at_the_moment_of_the_pause_is_not_overlooked() {
    let choice = Choice::new(false);
    let (machine, ram, _events) = busy_machine(&choice);
    let handle = machine.handle();
    let result = run(machine);
    wait_until("the machine runs", || handle.has_started());
    let mut random = random_numbers(3);
    let (mut before, mut ran) = (0, 0);
    let mut typical = Duration::from_millis(1);
    for resets in 1..=300 {
        let for_thread = handle.clone();
        let time = typical.mul_f64((random() % 1000) as f64 / 700.0);
        let begin = Arc::new(std::sync::Barrier::new(2));
        let for_begin = Arc::clone(&begin);
        let thread = thread::spawn(move || {
            for_begin.wait();
            spin(time);
            for_thread.reset().unwrap();
        });
        begin.wait();
        // The host can delay this thread until the next VM runs.
        let (sender, can_have_run) = channel();
        let for_hook = handle.clone();
        hook::set(Point::PauseWanted, move || {
            let state = for_hook.0.lock();
            let is_running = matches!(state.phase, Phase::Running { .. });
            let _ = sender.send(is_running && state.statistics.count == resets);
        });
        let start = Instant::now();
        handle.pause(TIMEOUT).unwrap();
        let time = start.elapsed();
        assert_eq!(handle.state(), VmState::Paused);
        if handle.reset_statistics().count == resets {
            before += 1;
        } else {
            // This is how long a pause without a reset takes.
            typical = (typical * 3 + time) / 4;
        }
        thread.join().unwrap();
        wait_until("the next VM is paused", || {
            handle.reset_statistics().count == resets && vm_is_paused(&handle.0.lock())
        });
        if can_have_run.recv().unwrap() {
            ran += 1;
        } else {
            assert_eq!(counters(&ram), Some([0; VCPUS]));
        }
        handle.resume(TIMEOUT).unwrap();
    }
    println!("{before} resets came before the end of the pause, which took about {typical:?}");
    println!("{ran} of these VMs could run before the pause began");
    assert!(handle.end());
    assert_requested(&result);
}

/// The next VM must not run before the operator wants it, or the reason for the pause, like
/// work on the storage, would be ignored.
#[test]
fn a_vm_that_is_reset_during_a_pause_stays_paused() {
    reset_during_pauses(50);
}

#[test]
#[ignore = "takes a minute"]
fn a_vm_that_is_reset_during_a_pause_stays_paused_long() {
    reset_during_pauses(1_000);
}

fn reset_during_pauses(count: u64) {
    let choice = Choice::new(false);
    let (machine, ram, events) = busy_machine(&choice);
    let handle = machine.handle();
    let result = run(machine);
    wait_until("the machine runs", || handle.has_started());
    let mut random = random_numbers(5);
    let mut resets = 0;
    for _ in 0..count {
        wait_for_progress(&ram);
        handle.pause(TIMEOUT).unwrap();
        // Every VM of the machine uses this device.
        let reads = choice.reads.load(SeqCst);
        for _ in 0..=random() % 2 {
            handle.reset().unwrap();
            resets += 1;
            assert_eq!(handle.state(), VmState::Paused);
            wait_until("the next VM is paused", || {
                handle.reset_statistics().count == resets && vm_is_paused(&handle.0.lock())
            });
        }
        spin(Duration::from_micros(random() % 2000));
        assert_eq!(counters(&ram), Some([0; VCPUS]));
        assert_eq!(choice.reads.load(SeqCst), reads);
        assert_eq!(handle.state(), VmState::Paused);
        handle.resume(TIMEOUT).unwrap();
    }
    wait_for_progress(&ram);
    assert!(handle.end());
    assert_requested(&result);
    // The iterator ends because nobody can send any more.
    let events: Vec<_> = events.iter().collect();
    let count_events = |f: fn(&Event) -> bool| events.iter().filter(|&e| f(e)).count() as u64;
    assert_eq!(count_events(|e| *e == Event::Paused), count);
    assert_eq!(count_events(|e| *e == Event::Resumed), count);
    // Whoever reads the events can see why the guest does not run after a reset.
    let started = count_events(|e| matches!(e, Event::Started { .. }));
    let paused = count_events(|e| matches!(e, Event::Started { paused: true, .. }));
    assert_eq!((started, paused), (resets + 1, resets));
}

/// Requests while a paused VM is reset. The next one cannot be built before the test wants it.
#[test]
fn a_resume_during_a_reset_waits_for_the_next_vm() {
    for ends_during_build in [false, true] {
        requests_during_a_reset(ends_during_build);
    }
}

/// The last reset is followed by the end, at any time or while the next VM is being built.
fn requests_during_a_reset(ends_during_build: bool) {
    use OperationError::{Busy, Ended, NotAllowed, TimedOut};
    let mut config = config(&image_with(first()), b"");
    config.ram_allocation = RamAllocation::OnDemand;
    let (sender, events) = channel();
    config.on_event = Box::new(move |_, event| {
        let _ = sender.send(event);
    });
    let (build, builds) = channel();
    build.send(()).unwrap();
    let (sender, begun) = channel();
    config.add_devices = Box::new(move |_, _, _| {
        sender.send(())?;
        Ok(builds.recv_timeout(TIMEOUT)?)
    });
    let machine = Machine::new(Host::open().unwrap(), config).unwrap();
    begun.try_recv().unwrap();
    let handle = machine.handle();
    let result = run(machine);
    wait_until("the machine runs", || handle.has_started());
    let resume_elsewhere = || {
        let for_thread = handle.clone();
        let thread = thread::spawn(move || for_thread.resume(TIMEOUT));
        wait_until("the resume waits", || handle.0.lock().operating.is_some());
        thread
    };

    handle.pause(TIMEOUT).unwrap();
    handle.reset().unwrap();
    assert_eq!(handle.pause(TIMEOUT), Err(NotAllowed(VmState::Paused)));
    let late = handle.resume(Duration::from_millis(20));
    assert_eq!(late, Err(TimedOut(LateAnswer::NextVm)));
    assert_eq!(handle.state(), VmState::Paused);
    let resume = resume_elsewhere();
    assert_eq!(handle.resume(TIMEOUT), Err(Busy));
    assert_eq!(handle.state(), VmState::Paused);
    build.send(()).unwrap();
    resume.join().unwrap().unwrap();
    assert_eq!(handle.state(), VmState::Running);
    begun.try_recv().unwrap();

    // The end does not wait for the resume, and the resume not for the VM.
    handle.pause(TIMEOUT).unwrap();
    handle.reset().unwrap();
    let resume = resume_elsewhere();
    if ends_during_build {
        begun.recv_timeout(TIMEOUT).unwrap();
    }
    assert!(handle.end());
    assert_eq!(resume.join().unwrap(), Err(Ended));
    // If the end came before the next VM is built, there is none, and nobody receives this.
    let _ = build.send(());
    assert_requested(&result);

    let events: Vec<_> = events
        .try_iter()
        .filter_map(|e| match e {
            Event::Started { paused: false, .. } => Some("started"),
            Event::Started { paused: true, .. } => Some("started, paused"),
            Event::Reset(_) => Some("reset"),
            Event::Paused => Some("paused"),
            Event::Resumed => Some("resumed"),
            _ => None,
        })
        .collect();
    let expected = [
        "started",
        "paused",
        "reset",
        "started, paused",
        "resumed",
        "paused",
    ];
    assert_eq!(events[..expected.len()], expected);
    let rest = &events[expected.len()..];
    if ends_during_build {
        assert_eq!(rest, ["reset", "started, paused"]);
    } else {
        // The last reset has an event if it began before the end.
        assert!(!rest.contains(&"resumed"), "{rest:?}");
    }
}

/// Nearly all the time, there is no VM that could be paused.
#[test]
fn a_guest_that_resets_itself_all_the_time_can_be_paused() {
    let mut config = config(&image_with(triple_fault()), b"");
    config.ram_allocation = RamAllocation::OnDemand;
    let machine = Machine::new(Host::open().unwrap(), config).unwrap();
    let handle = machine.handle();
    let result = run(machine);
    // From now on, each reset is delayed.
    wait_until("the limit is reached", || {
        handle.delay_statistics().count > 0
    });
    for _ in 0..4 {
        handle.pause(TIMEOUT).unwrap();
        let resets = handle.reset_statistics().count;
        thread::sleep(Duration::from_millis(50));
        assert_eq!(handle.state(), VmState::Paused);
        assert_eq!(handle.reset_statistics().count, resets);
        handle.resume(TIMEOUT).unwrap();
        wait_until("the guest resets the VM", || {
            handle.reset_statistics().count > resets
        });
    }
    // Now it is too late for this VM and too early for the next one.
    let late = handle.pause(Duration::ZERO);
    if let Err(e) = &late {
        assert!(matches!(e, OperationError::TimedOut(_)), "{e}");
    }
    assert!(handle.end());
    assert_requested(&result);
}

/// The RAM of the next VM is prepared while somebody waits for the pause.
#[test]
fn the_end_works_while_a_pause_waits_for_a_slow_reset() {
    let mut config = config(&image_with(first()), b"");
    config.ram = 2 << 30;
    let machine = Machine::new(Host::open().unwrap(), config).unwrap();
    let handle = machine.handle();
    let result = run(machine);
    wait_until("the machine runs", || handle.has_started());
    handle.reset().unwrap();
    wait_until("the next VM is built", || {
        matches!(handle.0.lock().phase, Phase::Starting)
    });
    let late = handle.pause(Duration::ZERO);
    let timed_out = OperationError::TimedOut(LateAnswer::NextVm);
    let pause = pause_elsewhere(&handle);
    let start = Instant::now();
    assert!(handle.end());
    let ended = pause.recv_timeout(TIMEOUT).unwrap();
    println!("the pause ended after {:?}", start.elapsed());
    assert_requested(&result);
    println!("the machine ended after {:?}", start.elapsed());
    assert_eq!(ended, Err(OperationError::Ended));
    assert_eq!(late, Err(timed_out));
}

/// The vCPUs would stay paused forever.
#[test]
fn a_panic_during_a_pause_lets_the_vm_continue() {
    let choice = Choice::new(false);
    let (machine, ram, _events) = busy_machine(&choice);
    let handle = machine.handle();
    let result = run(machine);
    wait_until("the machine runs", || handle.has_started());
    let for_thread = handle.clone();
    let (sender, paused) = channel();
    let thread = thread::spawn(move || {
        let _operation = Operation::begin(&for_thread.0, Action::Pause).unwrap();
        let mut state = for_thread.0.lock();
        state.hold = Hold::Wanted;
        let Phase::Running { vcpus, .. } = &state.phase else {
            unreachable!();
        };
        let vcpus = vcpus.clone();
        vcpus.pause();
        drop(state);
        vcpus.wait_until_paused(None).unwrap();
        drop(vcpus);
        sender.send(()).unwrap();
        panic!("a part of the test");
    });
    paused.recv_timeout(TIMEOUT).unwrap();
    assert!(thread.join().is_err());
    assert_eq!(handle.state(), VmState::Running);
    wait_for_progress(&ram);
    handle.pause(TIMEOUT).unwrap();
    assert!(handle.end());
    assert_requested(&result);
}

/// The guest can cause this, so it must not be reported after every reset.
#[test]
fn a_clock_that_is_not_shared_is_reported_once() {
    let (sender, events) = channel();
    let mut limits = Limits::new(Box::new(move |_, event| sender.send(event).unwrap()));
    let status = |same_tsc_offset, kvm_has_one_clock| ClockStatus {
        same_tsc_offset,
        kvm_has_one_clock,
    };
    limits.report_clock(status(true, true));
    assert!(events.try_recv().is_err());
    limits.report_clock(status(true, false));
    let expected = Event::ClockNotShared(status(true, false));
    assert_eq!(events.try_recv(), Ok(expected));
    limits.report_clock(status(false, false));
    assert!(events.try_recv().is_err());
}
