//! Linux uses the virtio devices with its standard drivers.

use std::collections::BTreeSet;
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::FromRawFd;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use tivisor::address_map::AddressMap;
use tivisor::blockers::IO_LIMIT;
use tivisor::bus::{ConfigChange, DeviceBus};
use tivisor::clock::GuestTime;
use tivisor::config_space::Decoding;
use tivisor::control::{Control, Event, ResetReason};
use tivisor::host::Host;
use tivisor::linux::Kernel;
use tivisor::machine::{BootSource, Config, End, Machine, SavedVm, VmState};
use tivisor::pci::{
    DeviceState, FailureReporter, IoCompletion, PciFunction, PciRoot, Saveable, SlowOperations,
    StopCompletion,
};
use tivisor::range_map::AddressRange;
use tivisor::save::SaveFiles;
use tivisor::saved::SavedState;
use tivisor::topology::Topology;
use tivisor::virtio::{DeviceThread, VirtioPci};
use tivisor::vmgenid::OnRestore;

#[macro_use]
mod common;
#[path = "common/boot.rs"]
mod boot;
#[path = "common/linux_events.rs"]
mod linux_events;
#[path = "common/remote.rs"]
mod remote;
#[path = "common/stuck.rs"]
mod stuck;
#[path = "common/wait.rs"]
mod wait;
use boot::{cpio_files, elf, has_no_problems, kernel, program_output, virtio_rng_module};
use remote::{Output, Remote, TIMEOUT};

/// How often the program attaches the driver again.
const REPEATS: usize = 20;

/// The vCPU that gets the interrupts of the first device. Linux chooses it. The program removes the
/// driver on it.
const INTERRUPTED_CPU: u32 = 1;

// Loads the driver and reads random numbers. Then it removes the driver from the first
// device and gives it back many times, and reads from each device in turn. At the end it
// restarts the machine. A failed system call ends the program with the error number, and
// the kernel panic that follows shows that number.
//
// The second device always keeps its driver. If the last source of random numbers goes away
// right after it came, this version of Linux can wait forever for its own thread
// (CVE-2026-45949).
//
// When Linux removes a driver, interrupts that the device has sent before its reset can still be
// on their way to a vCPU. The program removes the driver on the vCPU that gets them, so that they
// arrive before Linux frees the vector. It does the rest on the other vCPU. The test checks the
// destination, and which vCPU resets the device.
//
// An interrupt that the device sends after its reset is an error. This test finds it only if
// several arrive, because Linux ignores the first one. `no_interrupt_follows_a_reset` in the
// library finds every one.
machine_code!(
    rng_init,
    "sub rsp, 4096",
    "lea rdi, [rip + 20f]",
    "lea rsi, [rip + 21f]",
    "call 3f",
    "mov eax, 83", // mkdir
    "lea rdi, [rip + 22f]",
    "xor esi, esi",
    "call 4f",
    "lea rdi, [rip + 22f]",
    "lea rsi, [rip + 23f]",
    "call 3f",
    "mov eax, 83",
    "lea rdi, [rip + 24f]",
    "xor esi, esi",
    "call 4f",
    "lea rdi, [rip + 24f]",
    "lea rsi, [rip + 25f]",
    "call 3f",
    "lea rdi, [rip + 26f]",
    "xor esi, esi",
    "call 5f",
    "mov edi, eax",
    "mov eax, 313", // finit_module
    "lea rsi, [rip + 27f]",
    "mov edx, 4", // MODULE_INIT_COMPRESSED_FILE
    "call 4f",
    "call 7f",
    // Print /proc/interrupts.
    "lea rdi, [rip + 28f]",
    "xor esi, esi",
    "call 5f",
    "mov ebx, eax",
    "10: xor eax, eax", // read
    "mov edi, ebx",
    "mov rsi, rsp",
    "mov edx, 4096",
    "call 4f",
    "mov edx, eax",
    "mov rsi, rsp",
    "test eax, eax",
    "jz 11f",
    "call 2f",
    "jmp 10b",
    "11: mov ebx, {repeats}",
    "12: lea rdx, [rip + 37f]",
    "call 8f",
    "lea rdi, [rip + 29f]",
    "lea r14, [rip + 32f]",
    "mov r15d, 7",
    "call 6f",
    "lea rdx, [rip + 38f]",
    "call 8f",
    "call 7f",
    "lea rdi, [rip + 30f]",
    "call 6f",
    "lea rdi, [rip + 35f]",
    "lea r14, [rip + 36f]",
    "mov r15d, 12",
    "call 6f",
    "call 7f",
    "dec ebx",
    "jnz 12b",
    "lea rsi, [rip + 31f]",
    "mov edx, 27",
    "call 2f",
    "mov eax, 16", // ioctl
    "mov edi, 1",
    "mov esi, 0x5409", // TCSBRK, with an argument that means tcdrain
    "mov edx, 1",
    "call 4f",
    "mov eax, 169", // reboot
    "mov edi, 0xfee1dead",
    "mov esi, 672274793",
    "mov edx, 0x1234567", // LINUX_REBOOT_CMD_RESTART
    "call 4f",
    // Writes `edx` bytes at `rsi` to the console.
    "2: mov eax, 1",
    "mov edi, 1",
    "jmp 4f",
    // Mounts the file system `rsi` at `rdi`.
    "3: mov eax, 165",
    "mov rdx, rsi",
    "xchg rsi, rdi",
    "xor r10d, r10d",
    "xor r8d, r8d",
    "jmp 4f",
    // Opens `rdi` with the flags `esi`.
    "5: mov eax, 2",
    // Makes a system call and ends the program if it fails.
    "4: syscall",
    "test rax, rax",
    "js 9f",
    "ret",
    "9: neg eax",
    "mov edi, eax",
    "mov eax, 60", // exit
    "syscall",
    // Continues on the CPU in the mask at `rdx`, or on the same one if the VM has only one.
    "8: mov eax, 203", // sched_setaffinity
    "xor edi, edi",
    "mov esi, 8",
    "syscall",
    "cmp rax, -22", // EINVAL: no such CPU
    "jne 15f",
    "xor eax, eax",
    "15: test rax, rax",
    "js 9b",
    "ret",
    // Writes `r15d` bytes at `r14` to the file `rdi`.
    "6: mov esi, 1",
    "call 5b",
    "mov r12d, eax",
    "mov edi, eax",
    "mov eax, 1",
    "mov rsi, r14",
    "mov edx, r15d",
    "call 4b",
    "mov eax, 3", // close
    "mov edi, r12d",
    "jmp 4b",
    // Reads 16 bytes and prints them as a line of hexadecimal digits.
    "7: sub rsp, 64",
    "lea rdi, [rip + 33f]",
    "xor esi, esi",
    "call 5b",
    "mov r12d, eax",
    "xor r13d, r13d",
    "13: xor eax, eax", // read
    "mov edi, r12d",
    "lea rsi, [rsp + r13]",
    "mov edx, 16",
    "sub edx, r13d",
    "call 4b",
    "add r13d, eax",
    "cmp r13d, 16",
    "jne 13b",
    "mov eax, 3",
    "mov edi, r12d",
    "call 4b",
    "lea rdx, [rip + 34f]",
    "xor ecx, ecx",
    "14: movzx eax, byte ptr [rsp + rcx]",
    "mov esi, eax",
    "shr esi, 4",
    "and eax, 15",
    "mov al, [rdx + rax]",
    "mov ah, al",
    "mov al, [rdx + rsi]",
    "mov [rsp + rcx * 2 + 17], ax",
    "inc ecx",
    "cmp ecx, 16",
    "jne 14b",
    "mov byte ptr [rsp + 16], 61", // '='
    "mov byte ptr [rsp + 49], 10",
    "lea rsi, [rsp + 16]",
    "mov edx, 34",
    "call 2b",
    "add rsp, 64",
    "ret",
    "20: .asciz \"/dev\"",
    "21: .asciz \"devtmpfs\"",
    "22: .asciz \"/proc\"",
    "23: .asciz \"proc\"",
    "24: .asciz \"/sys\"",
    "25: .asciz \"sysfs\"",
    "26: .asciz \"/virtio-rng\"",
    "27: .asciz \"\"",
    "28: .asciz \"/proc/interrupts\"",
    "29: .asciz \"/sys/bus/virtio/drivers/virtio_rng/unbind\"",
    "30: .asciz \"/sys/bus/virtio/drivers/virtio_rng/bind\"",
    "31: .ascii \"TiVisor: virtio-rng works.\\n\"",
    "32: .ascii \"virtio0\"",
    "33: .asciz \"/dev/hwrng\"",
    "34: .ascii \"0123456789abcdef\"",
    "35: .asciz \"/sys/class/misc/hw_random/rng_current\"",
    "36: .ascii \"virtio_rng.0\"",
    ".balign 8",
    "37: .quad {interrupted}",
    "38: .quad {other}";
    repeats = REPEATS,
    interrupted = 1 << INTERRUPTED_CPU,
    other = 1 << (1 - INTERRUPTED_CPU),
);

/// What the test counts for a device, over all VMs.
#[derive(Default)]
struct Counts {
    slow_operations: AtomicU32,
    /// Notifications that reached the VMM because KVM did not take them.
    notifications: AtomicU32,
    lost_messages: AtomicU64,
    /// For each time when the driver stopped the device, the APIC ID that got the interrupts of the
    /// queue, and the thread of the vCPU that did it.
    resets: Mutex<Vec<(u32, String)>>,
}

/// Watches what reaches a device.
struct Watched {
    device: Arc<VirtioPci>,
    counts: Arc<Counts>,
}

impl Watched {
    /// Calls the device and counts its slow operations.
    fn count<T>(
        &self,
        operations: &mut SlowOperations,
        f: impl FnOnce(&mut SlowOperations) -> T,
    ) -> T {
        let before = operations.count();
        let result = f(operations);
        let count = operations.count() - before;
        self.counts
            .slow_operations
            .fetch_add(count, Ordering::Relaxed);
        result
    }

    /// Notes where the interrupts of the queue go and which vCPU this is, if this write is the reset
    /// of a device that the driver uses.
    fn note_reset(&self, bar: u8, offset: u64, data: &[u8]) {
        const DEVICE_STATUS: u64 = 0x14;
        const DRIVER_OK: u8 = 4;
        /// The second vector in the table. The queue uses it.
        const VECTOR: u64 = 0x8000 + 16;
        if offset != DEVICE_STATUS || data != [0] {
            return;
        }
        let mut status = [0];
        self.device.bar_read(bar, offset, &mut status);
        if status[0] & DRIVER_OK != 0 {
            let mut address = [0; 4];
            self.device.bar_read(bar, VECTOR, &mut address);
            let destination = u32::from_le_bytes(address) >> 12 & 0xff;
            let thread = std::thread::current().name().unwrap_or_default().into();
            let mut resets = self.counts.resets.lock().unwrap();
            resets.push((destination, thread));
        }
    }
}

impl Drop for Watched {
    fn drop(&mut self) {
        let lost = self.device.lost_messages();
        self.counts.lost_messages.fetch_add(lost, Ordering::Relaxed);
    }
}

impl PciFunction for Watched {
    fn config_read(&self, offset: usize, data: &mut [u8]) {
        self.device.config_read(offset, data);
    }
    fn config_write(&self, offset: usize, data: &[u8]) -> Option<ConfigChange> {
        self.device.config_write(offset, data)
    }
    fn decoding(&self) -> Decoding {
        self.device.decoding()
    }
    fn bar_read(&self, bar: u8, offset: u64, data: &mut [u8]) -> Option<ConfigChange> {
        self.device.bar_read(bar, offset, data)
    }
    fn bar_write(&self, bar: u8, offset: u64, data: &[u8]) -> Option<ConfigChange> {
        if (0x3000..0x4000).contains(&offset) {
            self.counts.notifications.fetch_add(1, Ordering::Relaxed);
        }
        self.note_reset(bar, offset, data);
        self.device.bar_write(bar, offset, data)
    }
    fn attach_bar(
        &self,
        bar: u8,
        range: AddressRange,
        operations: &mut SlowOperations,
    ) -> io::Result<()> {
        self.count(operations, |o| self.device.attach_bar(bar, range, o))
    }
    fn detach_bar(
        &self,
        bar: u8,
        range: AddressRange,
        operations: &mut SlowOperations,
    ) -> io::Result<()> {
        self.count(operations, |o| self.device.detach_bar(bar, range, o))
    }
    fn bars_attached(&self) {
        self.device.bars_attached();
    }
    fn bus_master_enabled(&self, operations: &mut SlowOperations) {
        self.count(operations, |o| self.device.bus_master_enabled(o));
    }
    fn bus_master_disabled(&self, operations: &mut SlowOperations, io: IoCompletion) {
        self.count(operations, |o| self.device.bus_master_disabled(o, io));
    }
    fn apply_registers(
        &self,
        operations: &mut SlowOperations,
        wait_for_io: &mut dyn FnMut() -> IoCompletion,
    ) {
        self.count(operations, |o| self.device.apply_registers(o, wait_for_io));
    }
    fn connect(&self, failures: FailureReporter) {
        self.device.connect(failures);
    }

    fn stop(&self, stopped: StopCompletion) {
        self.device.stop(stopped);
    }

    fn resume(&self, operations: &mut SlowOperations) {
        self.count(operations, |o| self.device.resume(o));
    }

    fn oldest_io(&self) -> Option<Instant> {
        self.device.oldest_io()
    }
}

#[test]
fn linux_reads_random_numbers() {
    let output = Output::default();
    let (sender, events) = channel();
    let counts = [(); 2].map(|()| Arc::new(Counts::default()));
    let for_devices = counts.clone();
    let program = elf(rng_init());
    let module = virtio_rng_module();
    let boot = BootSource::Kernel(Kernel {
        image: kernel(),
        initramfs: cpio_files(&[("init", &program), ("virtio-rng", &module)]),
        command_line: b"console=ttyS0 panic=-1".to_vec(),
    });
    let mut config = Config::new(Topology::one_package(2), 256 << 20, boot, Duration::ZERO);
    config.serial = Box::new(output.clone());
    config.add_devices = Box::new(move |vm, root, _| {
        let thread = DeviceThread::new()?;
        for (slot, counts) in (3..).zip(&for_devices) {
            let device = VirtioPci::rng(vm, &thread)?;
            let counts = Arc::clone(counts);
            root.add(slot, Arc::new(Watched { device, counts }))?;
        }
        Ok(())
    });
    config.on_event = Box::new(move |_, event| {
        // Whether 2 MiB pages are missing depends on the host.
        if !matches!(
            event,
            Event::Started { .. } | Event::NewGenerationId(_) | Event::HugePagesMissing(_)
        ) {
            sender.send(event).unwrap();
        }
    });
    let mut machine = Machine::new(Host::open().unwrap(), config).unwrap();
    let handle = machine.handle();
    let thread = std::thread::spawn(move || machine.run());
    let text = || String::from_utf8_lossy(&output.0.lock().unwrap()).into_owned();
    // The devices work in the first VM, and also in the one after a reset.
    for boot in 1..=2 {
        let event = linux_events::next(&events, &output);
        assert_eq!(event, Ok(Event::Reset(ResetReason::Guest)), "{}", text());
        // One notification of the queue is added and removed. That is all that Linux
        // needs, however often it starts the devices.
        for counts in &counts {
            let slow_operations = counts.slow_operations.load(Ordering::Relaxed);
            assert!(
                (boot..=2 * boot + 1).contains(&slow_operations),
                "{slow_operations}"
            );
        }
    }
    handle.end();
    assert_eq!(wait::join(thread, TIMEOUT).unwrap(), End::Requested);
    let delays = handle.delay_statistics();
    assert_eq!(delays.count, 0, "{delays:?}");
    let text = text();
    // If this fails, the program removes the driver on the wrong vCPU.
    let resets = counts[0].resets.lock().unwrap();
    assert!(resets.len() >= 2 * REPEATS, "{resets:?}");
    let expected = (INTERRUPTED_CPU, format!("vcpu-{INTERRUPTED_CPU}"));
    assert!(resets.iter().all(|reset| *reset == expected), "{resets:?}");
    has_no_problems(&text);
    for counts in &counts {
        // KVM took every notification, and every interrupt reached a vCPU.
        assert_eq!(counts.notifications.load(Ordering::Relaxed), 0);
        assert_eq!(counts.lost_messages.load(Ordering::Relaxed), 0);
    }

    let program = program_output(&text);
    assert!(program.matches("TiVisor: virtio-rng works.").count() >= 2);
    for name in ["virtio0", "virtio1"] {
        for (vector, kind) in ["config", "input"].iter().enumerate() {
            let name = format!("{name}-{kind}");
            let line = program.lines().find(|l| l.contains(&name));
            let line = line.unwrap_or_else(|| panic!("no {name} in:\n{text}"));
            assert!(line.contains("PCI-MSIX-0000:00:0"), "{line}");
            assert!(line.contains(&format!("{vector}-edge")), "{line}");
        }
    }
    // The third VM may have printed more.
    let numbers: Vec<_> = program
        .lines()
        .filter_map(|l| l.strip_prefix('='))
        .collect();
    assert!(numbers.len() >= 2 * (1 + 2 * REPEATS), "{program}");
    assert!(numbers.iter().all(|n| n.len() == 32), "{numbers:?}");
    let different: BTreeSet<_> = numbers.iter().collect();
    assert_eq!(different.len(), numbers.len(), "{numbers:?}");
}

/// A device that is replaced by new ones, which continue with its state.
///
/// The devices stay in the same VM, because a new one with the same vCPUs is not possible yet.
/// Everything else happens as in a restore: an unused VM, which exists only for the move, gets
/// the state of the whole PCI bus.
struct Moving {
    slot: u8,
    device: Mutex<Arc<VirtioPci>>,
    /// Those that were not used yet.
    others: Mutex<Vec<Arc<VirtioPci>>>,
    /// Where the BAR is.
    range: Mutex<Option<AddressRange>>,
    failures: Mutex<Option<FailureReporter>>,
    moves: Arc<AtomicU32>,
    /// Of the VM.
    map: AddressMap,
}

impl Moving {
    fn device(&self) -> Arc<VirtioPci> {
        Arc::clone(&self.device.lock().unwrap())
    }

    /// Replaces the device. No vCPU may run. If `fails`, the new one stops as soon as it works.
    fn replace(&self, fails: bool) {
        let new = self.others.lock().unwrap().pop().unwrap();
        let old = self.device();
        let map = &self.map;
        let mut state = {
            let mut root = PciRoot::new();
            root.add(self.slot, Arc::new(OnlyStops(Arc::clone(&old))))
                .unwrap();
            let mut editor = DeviceBus::new(map.clone()).1;
            root.attach(&mut editor).unwrap();
            let (_handle, control) = Control::new(editor);
            let mut devices = control.devices();
            let stopped = devices.stop(TIMEOUT).unwrap();
            let state = control.pci_state().unwrap();
            drop(stopped);
            state
        };
        if fails {
            // As if the guest had changed its indexes, which only the first turn can find.
            let mut functions = state.functions.iter_mut();
            let function = functions.find(|f| f.slot == self.slot.into()).unwrap();
            let DeviceState::Virtio(device) = &mut function.device else {
                panic!("{function:?}");
            };
            let position = &mut device.rings[0].as_mut().unwrap().position;
            for index in [&mut position.next_available, &mut position.next_used] {
                *index = index.wrapping_add(1 << 14);
            }
        }
        let range = *self.range.lock().unwrap();
        if let Some(range) = range {
            let operations = &mut SlowOperations::default();
            old.detach_bar(0, range, operations).unwrap();
        }
        let mut root = PciRoot::new();
        root.add(self.slot, Arc::<VirtioPci>::clone(&new)).unwrap();
        // Before the unused VM connects it, which changes nothing then.
        if let Some(failures) = self.failures.lock().unwrap().clone() {
            new.connect(failures);
        }
        let restored = root.restore(map, &state).unwrap();
        let bus = restored.attach(DeviceBus::new(map.clone()).1).unwrap();
        let (_handle, control, restored) = Control::restored(bus);
        // From here on, the VM uses the new device.
        *self.device.lock().unwrap() = new;
        restored.resume(&control).unwrap();
        self.moves.fetch_add(1, Ordering::Relaxed);
    }
}

impl PciFunction for Moving {
    fn config_read(&self, offset: usize, data: &mut [u8]) {
        self.device().config_read(offset, data);
    }
    fn config_write(&self, offset: usize, data: &[u8]) -> Option<ConfigChange> {
        self.device().config_write(offset, data)
    }
    fn decoding(&self) -> Decoding {
        self.device().decoding()
    }
    fn bar_read(&self, bar: u8, offset: u64, data: &mut [u8]) -> Option<ConfigChange> {
        self.device().bar_read(bar, offset, data)
    }
    fn bar_write(&self, bar: u8, offset: u64, data: &[u8]) -> Option<ConfigChange> {
        self.device().bar_write(bar, offset, data)
    }
    fn attach_bar(
        &self,
        bar: u8,
        range: AddressRange,
        operations: &mut SlowOperations,
    ) -> io::Result<()> {
        *self.range.lock().unwrap() = Some(range);
        self.device().attach_bar(bar, range, operations)
    }
    fn detach_bar(
        &self,
        bar: u8,
        range: AddressRange,
        operations: &mut SlowOperations,
    ) -> io::Result<()> {
        *self.range.lock().unwrap() = None;
        self.device().detach_bar(bar, range, operations)
    }
    fn bars_attached(&self) {
        self.device().bars_attached();
    }
    fn bus_master_enabled(&self, operations: &mut SlowOperations) {
        self.device().bus_master_enabled(operations);
    }
    fn bus_master_disabled(&self, operations: &mut SlowOperations, io: IoCompletion) {
        self.device().bus_master_disabled(operations, io);
    }
    fn apply_registers(
        &self,
        operations: &mut SlowOperations,
        wait_for_io: &mut dyn FnMut() -> IoCompletion,
    ) {
        self.device().apply_registers(operations, wait_for_io);
    }
    fn connect(&self, failures: FailureReporter) {
        *self.failures.lock().unwrap() = Some(failures.clone());
        self.device().connect(failures);
    }
    fn stop(&self, stopped: StopCompletion) {
        self.device().stop(stopped);
    }
    fn resume(&self, operations: &mut SlowOperations) {
        self.device().resume(operations);
    }
    fn oldest_io(&self) -> Option<Instant> {
        self.device().oldest_io()
    }
}

/// The old device, in the VM that only takes its state. It works no more after the stop.
struct OnlyStops(Arc<VirtioPci>);

impl PciFunction for OnlyStops {
    fn config_read(&self, offset: usize, data: &mut [u8]) {
        self.0.config_read(offset, data);
    }
    fn config_write(&self, _: usize, _: &[u8]) -> Option<ConfigChange> {
        None
    }
    fn decoding(&self) -> Decoding {
        self.0.decoding()
    }
    fn bus_master_disabled(&self, _: &mut SlowOperations, io: IoCompletion) {
        io.complete();
    }
    fn stop(&self, stopped: StopCompletion) {
        self.0.stop(stopped);
    }
    fn resume(&self, _: &mut SlowOperations) {}
    fn oldest_io(&self) -> Option<Instant> {
        self.0.oldest_io()
    }
    fn saveable(&self) -> Option<&dyn Saveable> {
        self.0.saveable()
    }
}

const MOVING_RAM: u64 = 256 << 20;
/// How often each device is replaced in a VM.
const MOVES: usize = 20;

/// What the guest prints at the end.
const WORKS: &[u8] = b"TiVisor: virtio-rng works.";

/// Replaces the devices when the guest prints a number, and in the first VM once more at the
/// end, by some that fail. The only vCPU waits for that.
struct MovesDevices {
    output: Output,
    line: Vec<u8>,
    /// See [`replacer`].
    replace: Sender<(bool, Sender<()>)>,
    moves: usize,
    /// How many devices have failed, as the events tell.
    failures: Arc<AtomicU32>,
    is_first_vm: bool,
}

impl MovesDevices {
    fn replace(&self, fails: bool) {
        let (done, is_done) = channel();
        self.replace.send((fails, done)).unwrap();
        is_done.recv().unwrap();
    }
}

/// Returns what replaces all devices. This connects them to a VM, which the threads of the vCPUs
/// may not do (D-35), so another thread does it.
fn replacer(devices: Arc<Mutex<Vec<Weak<Moving>>>>) -> Sender<(bool, Sender<()>)> {
    let (sender, receiver) = channel::<(bool, Sender<()>)>();
    std::thread::spawn(move || {
        for (fails, done) in receiver {
            for device in &*devices.lock().unwrap() {
                device.upgrade().unwrap().replace(fails);
            }
            done.send(()).unwrap();
        }
    });
    sender
}

impl Write for MovesDevices {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        for &byte in data {
            if byte != b'\n' {
                self.line.push(byte);
                if self.line == b"=" && self.moves < MOVES {
                    self.moves += 1;
                    self.replace(false);
                }
                continue;
            }
            let line = std::mem::take(&mut self.line);
            if line.trim_ascii_end().ends_with(WORKS) {
                self.moves = 0;
                if std::mem::take(&mut self.is_first_vm) {
                    self.replace(true);
                    // The guest resets the devices next, which can hide the failures. If they
                    // are missing, the test finds it.
                    let start = Instant::now();
                    while self.failures.load(Ordering::SeqCst) < 2 && start.elapsed() < TIMEOUT {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
            }
        }
        self.output.write(data)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The driver notices nothing when the device continues in another process. The last devices
/// fail, and the operator hears of that although they were not there when the VM began.
#[test]
fn linux_reads_random_numbers_after_moves() {
    let output = Output::default();
    let (sender, events) = channel();
    let program = elf(rng_init());
    let module = virtio_rng_module();
    let boot = BootSource::Kernel(Kernel {
        image: kernel(),
        initramfs: cpio_files(&[("init", &program), ("virtio-rng", &module)]),
        command_line: b"console=ttyS0 panic=-1".to_vec(),
    });
    let mut config = Config::new(Topology::one_package(1), MOVING_RAM, boot, Duration::ZERO);
    let devices = Arc::new(Mutex::new(Vec::new()));
    let failures = Arc::new(AtomicU32::new(0));
    config.serial = Box::new(MovesDevices {
        output: output.clone(),
        line: Vec::new(),
        replace: replacer(Arc::clone(&devices)),
        moves: 0,
        failures: Arc::clone(&failures),
        is_first_vm: true,
    });
    let moves = Arc::new(AtomicU32::new(0));
    let for_devices = Arc::clone(&moves);
    let bits = Host::open().unwrap().guest_address_bits().unwrap();
    let map = AddressMap::direct_boot(MOVING_RAM, bits).unwrap();
    config.add_devices = Box::new(move |vm, root, _| {
        let thread = DeviceThread::new()?;
        let mut devices = devices.lock().unwrap();
        devices.clear();
        for slot in 3..5 {
            let device = Arc::new(Moving {
                slot,
                device: Mutex::new(VirtioPci::rng(vm, &thread)?),
                others: Mutex::new(
                    (0..=MOVES)
                        .map(|_| VirtioPci::rng(vm, &thread))
                        .collect::<Result<_, _>>()?,
                ),
                range: Mutex::default(),
                failures: Mutex::default(),
                moves: Arc::clone(&for_devices),
                map: map.clone(),
            });
            devices.push(Arc::downgrade(&device));
            root.add(slot, device)?;
        }
        Ok(())
    });
    let failed = Arc::clone(&failures);
    config.on_event = Box::new(move |_, event| {
        if let Event::DeviceFailed { .. } = event {
            failed.fetch_add(1, Ordering::SeqCst);
        }
        // Whether 2 MiB pages are missing depends on the host.
        if !matches!(
            event,
            Event::Started { .. } | Event::NewGenerationId(_) | Event::HugePagesMissing(_)
        ) {
            sender.send(event).unwrap();
        }
    });
    let mut machine = Machine::new(Host::open().unwrap(), config).unwrap();
    let handle = machine.handle();
    let thread = std::thread::spawn(move || machine.run());
    let text = || String::from_utf8_lossy(&output.0.lock().unwrap()).into_owned();
    let mut failed = BTreeSet::new();
    for _ in 0..2 {
        match linux_events::next(&events, &output) {
            Ok(Event::DeviceFailed { slot, error }) => {
                assert!(error.contains("the driver broke a rule"), "{error}");
                failed.insert(slot);
            }
            other => panic!("{other:?}, after the failures of {failed:?}:\n{}", text()),
        }
    }
    assert_eq!(failed, BTreeSet::from([3.into(), 4.into()]));
    let event = linux_events::next(&events, &output);
    assert_eq!(event, Ok(Event::Reset(ResetReason::Guest)), "{}", text());
    handle.end();
    assert_eq!(wait::join(thread, TIMEOUT).unwrap(), End::Requested);
    let text = text();
    has_no_problems(&text);
    // The next VM may have done some too.
    assert!(moves.load(Ordering::Relaxed) as usize >= 2 * (MOVES + 1));
    let program = program_output(&text);
    assert!(program.contains("TiVisor: virtio-rng works."), "{text}");
    let numbers: Vec<_> = program
        .lines()
        .filter_map(|l| l.strip_prefix('='))
        .collect();
    assert!(numbers.len() > 2 * REPEATS, "{program}");
    let different: BTreeSet<_> = numbers.iter().collect();
    assert_eq!(different.len(), numbers.len(), "{numbers:?}");
}

/// An entropy device, as a guest without interrupts uses it. The configuration space is
/// enough for all registers, so notifications are the only accesses to the BAR.
struct Driver {
    slot: u32,
    /// Offset of the capability for accesses through the configuration space.
    window: u32,
    /// Address of the queue. The buffer follows.
    queue: u32,
    requests: u16,
}

impl Driver {
    const COMMAND: u32 = 0x04;
    const BAR: u32 = 0x10;
    const MEMORY_AND_BUS_MASTER: u32 = 0b110;
    /// Offsets of the parts of the queue.
    const AVAILABLE: u32 = 0x1000;
    const USED: u32 = 0x2000;
    const BUFFER: u32 = 0x3000;

    /// Starts the device. Its BAR is at `bar` then.
    fn start(guest: &mut Remote, slot: u32, bar: u32) -> Self {
        const WINDOW: u32 = 5;
        let mut driver = Self {
            slot,
            window: 0,
            queue: 0x200_0000 + slot * 0x1_0000,
            requests: 0,
        };
        let mut next = driver.config_read(guest, 0x34) & 0xff;
        while driver.window == 0 {
            assert_ne!(next, 0, "no capability");
            let header = driver.config_read(guest, next);
            if header & 0xff == 9 && header >> 24 == WINDOW {
                driver.window = next;
            }
            next = header >> 8 & 0xff;
        }
        driver.move_bar(guest, bar);
        driver.config_write(guest, Self::COMMAND, Self::MEMORY_AND_BUS_MASTER);

        for (status, step) in [(0, 0), (1 | 2, 1), (1 | 2 | 8, 2)] {
            driver.register(guest, 0x14, 1, status);
            if step == 1 {
                // VERSION_1
                driver.register(guest, 0x08, 4, 1);
                driver.register(guest, 0x0c, 4, 1);
            }
        }
        let queue = driver.queue;
        for (field, address) in [
            (0x20, queue),
            (0x28, queue + Self::AVAILABLE),
            (0x30, queue + Self::USED),
        ] {
            driver.register(guest, field, 4, address);
        }
        driver.register(guest, 0x1c, 2, 1);
        driver.register(guest, 0x14, 1, 1 | 2 | 4 | 8);
        // All requests use the first descriptor: 64 bytes for the device to write.
        for (offset, value) in [(0, queue + Self::BUFFER), (4, 0), (8, 64), (12, 2)] {
            guest.write(queue + offset, value);
        }
        driver
    }

    fn select(&self, guest: &mut Remote, register: u32) {
        guest.out32(0xcf8, 1 << 31 | self.slot << 11 | register);
    }
    fn config_read(&self, guest: &mut Remote, register: u32) -> u32 {
        self.select(guest, register);
        guest.in32(0xcfc)
    }
    fn config_write(&self, guest: &mut Remote, register: u32, value: u32) {
        self.select(guest, register);
        guest.out32(0xcfc, value);
    }

    /// Writes to the common configuration.
    fn register(&self, guest: &mut Remote, offset: u32, len: u32, value: u32) {
        for (at, value) in [(8, offset), (12, len), (16, value)] {
            self.config_write(guest, self.window + at, value);
        }
    }

    fn status(&self, guest: &mut Remote) -> u32 {
        for (at, value) in [(8, 0x14), (12, 1)] {
            self.config_write(guest, self.window + at, value);
        }
        self.config_read(guest, self.window + 16) & 0xff
    }

    fn move_bar(&self, guest: &mut Remote, bar: u32) {
        self.config_write(guest, Self::BAR, bar);
        self.config_write(guest, Self::BAR + 4, 0);
    }

    /// Adds a request, but sends no notification.
    fn offer(&mut self, guest: &mut Remote) {
        self.requests += 1;
        let index = u32::from(self.requests) << 16;
        guest.write(self.queue + Self::AVAILABLE, index);
    }

    fn notify(guest: &mut Remote, bar: u32) {
        guest.write(bar + 0x3000, 0);
    }

    /// Whether the device has processed all requests.
    fn is_idle(&self, guest: &mut Remote) -> bool {
        guest.read(self.queue + Self::USED) >> 16 == u32::from(self.requests)
    }

    #[track_caller]
    fn wait(&self, guest: &mut Remote) {
        let start = Instant::now();
        while !self.is_idle(guest) {
            assert!(start.elapsed() < TIMEOUT, "the device does not respond");
        }
    }

    #[track_caller]
    fn use_at(&mut self, guest: &mut Remote, bar: u32) {
        self.offer(guest);
        Self::notify(guest, bar);
        self.wait(guest);
    }

    /// A notification at this address reaches no device.
    #[track_caller]
    fn is_not_at(&mut self, guest: &mut Remote, bar: u32) {
        // The device can still have an earlier notification, but not many.
        let reaches = (0..10).all(|_| {
            self.offer(guest);
            Self::notify(guest, bar);
            std::thread::sleep(Duration::from_millis(50));
            self.is_idle(guest)
        });
        assert!(!reaches, "the device is still at {bar:#x}");
    }
}

/// The guest could otherwise prevent the maintenance of the host (S-Q5).
#[test]
fn a_device_that_needs_a_reset_does_not_prevent_a_save() {
    const BAR: u32 = 0xc000_0000;
    const NEEDS_RESET: u32 = 1 << 6;
    let mut guest = Remote::start(Remote::create(
        1,
        0,
        Box::new(|vm, root, _| {
            let device = VirtioPci::rng(vm, &DeviceThread::new()?)?;
            root.add(3, device)?;
            Ok(())
        }),
    ));
    guest.wait_for_start();
    let mut driver = Driver::start(&mut guest, 3, BAR);
    driver.use_at(&mut guest, BAR);
    let blockers = |guest: &Remote| [Duration::ZERO, IO_LIMIT].map(|l| guest.handle.blockers(l));
    assert_eq!(blockers(&guest), [[], []]);
    assert_eq!(driver.status(&mut guest) & NEEDS_RESET, 0);

    // The next request begins with a descriptor that does not exist.
    guest.write(driver.queue + Driver::AVAILABLE + 4, 0xffff_ffff);
    driver.offer(&mut guest);
    Driver::notify(&mut guest, BAR);
    let event = guest.event().0;
    assert!(
        matches!(event, Event::DeviceFailed { slot, .. } if slot == 3.into()),
        "{event:?}"
    );
    assert_ne!(driver.status(&mut guest) & NEEDS_RESET, 0);
    assert_eq!(blockers(&guest), [[], []]);
    // The same for a paused VM, which is what a save looks at.
    guest.handle.pause(TIMEOUT).unwrap();
    assert_eq!(blockers(&guest), [[], []]);
    guest.handle.end();
    assert_eq!(guest.join().1.unwrap(), End::Requested);
}

/// The saved data can come from anywhere, and the RAM is not a part of the check. The rest of the
/// VM must not suffer (S-Q5).
#[test]
fn a_wrong_position_of_a_saved_queue_only_stops_its_device() {
    const BARS: [(u32, u32); 2] = [(3, 0xc000_0000), (4, 0xc001_0000)];
    const NEEDS_RESET: u32 = 1 << 6;
    let extra = || -> remote::Extra {
        Box::new(|vm, root, _| {
            for (slot, _) in BARS {
                root.add(slot as u8, VirtioPci::rng(vm, &DeviceThread::new()?)?)?;
            }
            Ok(())
        })
    };
    let mut guest = Remote::start(Remote::create(1, 0, extra()));
    guest.wait_for_start();
    let mut drivers = BARS.map(|(slot, bar)| {
        let mut driver = Driver::start(&mut guest, slot, bar);
        driver.use_at(&mut guest, bar);
        driver
    });
    let files = [(); 2].map(|()| memory_file());
    let [state, ram] = &files;
    let saved = SaveFiles { state, ram };
    guest.handle.save(&saved, TIMEOUT, &|| false).unwrap();
    guest.handle.end();
    assert_eq!(guest.join().1.unwrap(), End::Requested);

    // More requests than the queue has, so the available ring breaks a rule.
    let mut state = SavedState::read_from_file(state).unwrap();
    let mut functions = state.contents.pci.functions.iter_mut();
    let function = functions.find(|f| f.slot == 3.into()).unwrap();
    let DeviceState::Virtio(device) = &mut function.device else {
        panic!("{:?}", function.device);
    };
    let position = &mut device.rings[0].as_mut().unwrap().position;
    position.next_available = position.next_available.wrapping_sub(1000);
    position.next_used = position.next_used.wrapping_sub(1000);

    let (config, parts) = Remote::config(1, extra());
    let saved = SavedVm {
        state,
        ram,
        generation_id: OnRestore::New,
        waits: false,
        time: GuestTime::Saved,
    };
    let machine = Machine::restore(Host::open().unwrap(), config, saved, &|| false).unwrap();
    let mut guest = Remote::start((machine, parts));
    let (event, _) = guest.event();
    assert!(matches!(event, Event::Restored(_)), "{event:?}");
    let (event, _) = guest.event();
    assert!(
        matches!(event, Event::DeviceFailed { slot, .. } if slot == 3.into()),
        "{event:?}"
    );
    assert_ne!(drivers[0].status(&mut guest) & NEEDS_RESET, 0);
    assert_eq!(drivers[1].status(&mut guest) & NEEDS_RESET, 0);
    for _ in 0..10 {
        drivers[1].use_at(&mut guest, BARS[1].1);
    }
    assert_eq!(guest.handle.state(), VmState::Running);
    // The guest can repair it.
    for ring in [Driver::AVAILABLE, Driver::USED] {
        guest.write(drivers[0].queue + ring, 0);
    }
    let mut driver = Driver::start(&mut guest, 3, BARS[0].1);
    driver.use_at(&mut guest, BARS[0].1);
    guest.handle.end();
    assert_eq!(guest.join().1.unwrap(), End::Requested);
}

fn memory_file() -> File {
    // SAFETY: the name is a valid string, and the result is a new descriptor.
    unsafe {
        let fd = libc::memfd_create(c"saved".as_ptr(), libc::MFD_CLOEXEC);
        assert!(fd >= 0, "{}", std::io::Error::last_os_error());
        File::from_raw_fd(fd)
    }
}

/// KVM takes the notifications at the new place and no longer at the old one, also when
/// another device was or will be there.
#[test]
fn notifications_follow_the_bar() {
    const PLACES: [u32; 3] = [0xc000_0000, 0xc001_0000, 0xc002_0000];
    let counts = [(); 2].map(|()| Arc::new(Counts::default()));
    let for_devices = counts.clone();
    let mut guest = Remote::start(Remote::create(
        1,
        0,
        Box::new(move |vm, root, _| {
            let thread = DeviceThread::new()?;
            for (slot, counts) in (3..).zip(&for_devices) {
                let device = VirtioPci::rng(vm, &thread)?;
                let counts = Arc::clone(counts);
                root.add(slot, Arc::new(Watched { device, counts }))?;
            }
            Ok(())
        }),
    ));
    guest.wait_for_start();
    let mut remote = guest;
    let guest = &mut remote;
    let [a, b, c] = PLACES;
    let mut first = Driver::start(guest, 3, a);
    let mut second = Driver::start(guest, 4, b);
    first.use_at(guest, a);
    second.use_at(guest, b);
    for _ in 0..10 {
        // The first device leaves its place, and the second one goes there.
        first.move_bar(guest, c);
        first.is_not_at(guest, a);
        first.use_at(guest, c);
        second.move_bar(guest, a);
        second.use_at(guest, a);
        first.is_not_at(guest, a);
        first.move_bar(guest, b);
        // This needs no notification, because one could have been lost.
        first.wait(guest);
        first.use_at(guest, b);
        // Both exchange their places. For a moment they are at the same one.
        first.move_bar(guest, a);
        second.move_bar(guest, b);
        first.use_at(guest, a);
        second.use_at(guest, b);
        // Without the memory bit there is nothing.
        first.config_write(guest, Driver::COMMAND, 0b100);
        first.is_not_at(guest, a);
        first.config_write(guest, Driver::COMMAND, Driver::MEMORY_AND_BUS_MASTER);
        first.wait(guest);
        first.use_at(guest, a);
    }
    for counts in &counts {
        // Otherwise KVM would have refused an address.
        assert_eq!(counts.notifications.load(Ordering::Relaxed), 0);
        assert!(counts.slow_operations.load(Ordering::Relaxed) >= 40);
    }
    remote.handle.end();
    assert_eq!(remote.join().1.unwrap(), End::Requested);
}
