//! VMs whose vCPUs cannot end, and what happens after that.

use std::sync::mpsc::{Receiver, Sender, channel};

use super::*;
use crate::bus::{ConfigChange, Device};
use crate::config_space::{ConfigSpace, Decoding, Identity};
use crate::host_work::HostWork;
use crate::memory::GuestMemory;
use crate::pci::{IoCompletion, PciFunction, SlowOperations, StopCompletion};

const TIMEOUT: Duration = Duration::from_secs(60);
/// The guest continues when this is not 0.
const FLAG: u64 = 0x1_0000;
/// The guest sets this when nothing but the flag above can stop it.
const RUNS: u64 = 0x1_0004;
const PORT: u16 = 0x300;

/// Keeps signals from the thread of the vCPU. A request to stop then has no effect during
/// `KVM_RUN`, but still prevents that it begins.
struct NoSignals;

impl Device for NoSignals {
    fn read(&self, _: u64, _: &mut [u8]) -> Option<ConfigChange> {
        // SAFETY: the set is initialized before it is used, and only this thread changes.
        unsafe {
            let mut signals = std::mem::zeroed();
            libc::sigfillset(&raw mut signals);
            libc::pthread_sigmask(libc::SIG_BLOCK, &raw const signals, std::ptr::null_mut());
        }
        None
    }
    fn write(&self, _: u64, _: &[u8]) -> Option<ConfigChange> {
        None
    }
}

/// A machine whose guest cannot be stopped before the flag is set, and then writes to the
/// memory of the clock. Also returns its RAM.
fn stubborn_machine() -> (Machine, Receiver<Arc<GuestMemory>>) {
    const CODE: &[u8] = &[
        0xb0, 0x40, // mov al, 0x40
        0xe6, 0x70, // out 0x70, al
        0x66, 0xba, 0x00, 0x03, // mov dx, 0x300
        0xec, // in al, dx
        0xc6, 0x04, 0x25, 0x04, 0x00, 0x01, 0x00, 0x01, // mov byte ptr [0x10004], 1
        0x83, 0x3c, 0x25, 0x00, 0x00, 0x01, 0x00, 0x00, // cmp dword ptr [0x10000], 0
        0x74, 0xf6, // je to the line above
        0xb0, 0x42, // mov al, 0x42
        0xe6, 0x71, // out 0x71, al
        0xeb, 0xfe, // jmp to itself
    ];
    const ENTRY: usize = 3 * 512 + 0x200;
    let mut kernel = linux::tests::image();
    kernel[ENTRY..ENTRY + CODE.len()].copy_from_slice(CODE);
    let mut config = config(&kernel, b"");
    config.ram_allocation = RamAllocation::OnDemand;
    let (memory_sender, memory) = channel();
    config.add_devices = Box::new(move |vm, _, editor| {
        editor.add_ports(PORT, 1, Arc::new(NoSignals))?;
        memory_sender.send(vm.ram())?;
        editor.ending.set_timeout_for_test(Duration::from_secs(2));
        Ok(())
    });
    let machine = Machine::new(Host::open().unwrap(), config).unwrap();
    (machine, memory)
}

/// Runs the machine on another thread, and returns both. Whoever waits for them with a limit fails if
/// the machine waits forever for somebody who resets it, instead of blocking all tests.
fn run(mut machine: Machine) -> Receiver<(Machine, Result<End, MachineError>)> {
    let (sender, receiver) = channel();
    thread::spawn(move || {
        let result = machine.run();
        let _ = sender.send((machine, result));
    });
    receiver
}

/// A vCPU that does not end in time can still write to the clock.
#[test]
fn the_battery_is_kept_when_the_last_vcpu_has_ended() {
    let (machine, memory) = stubborn_machine();
    let handle = machine.handle();
    let ended = run(machine);
    let memory = memory.recv_timeout(TIMEOUT).unwrap();
    let start = Instant::now();
    let mut runs = [0];
    while runs == [0] {
        assert!(start.elapsed() < TIMEOUT);
        thread::yield_now();
        memory.read(RUNS, &mut runs).unwrap();
    }
    handle.end();
    let (mut machine, result) = ended.recv_timeout(TIMEOUT).unwrap();
    let error = result.unwrap_err();
    assert!(matches!(error, MachineError::NotEnded(_)), "{error}");
    memory.write(FLAG, &[1]).unwrap();
    drop(memory);
    machine.wait_until_unused(TIMEOUT).unwrap();
    assert!(machine.wait_for_last_vm().unwrap());
    let Stage::Empty(kept) = &machine.stage else {
        panic!("a VM is left");
    };
    let mut expected = Battery::new(0);
    expected.set_for_test(0x40, 0x42);
    assert_eq!(kept.battery, expected);
}

/// Whoever reads the events has to learn why there is no VM, however often that happens. The
/// caller of the other function learns it from the result.
#[test]
fn every_attempt_that_fails_because_of_io_is_reported() {
    // Without a guest that has run, nobody can reset the machine after the failure, whatever the time.
    for failure_timeout in [Duration::ZERO, Duration::MAX] {
        attempts_fail_because_of_io(failure_timeout);
    }
}

fn attempts_fail_because_of_io(failure_timeout: Duration) {
    const SLOT: u8 = 5;
    let mut machine = after_a_vm(4 << 20);
    machine.leave_timeout = Duration::from_millis(1);
    machine.failure_timeout = failure_timeout;
    let (sender, events) = channel();
    let handle = machine.handle();
    let on_event = move |_, event| sender.send((event, handle.reset())).unwrap();
    let limits = Limits::new(Box::new(on_event));
    let battery = Battery::new(0);
    let vm = {
        let (host, map) = (&machine.plan.host, &machine.plan.map);
        let builder = VmBuilder::new(host, map, Topology::one_package(1)).unwrap();
        builder.build().watch()
    };
    let mut work = HostWork::without_control();
    let _in_flight = work.wait_for_io(SLOT.into());
    machine.stage = Stage::Leaving(Box::new(Leaving {
        kept: Box::new(Kept { battery, limits }),
        clock: None,
        vm,
        remains: None,
        vcpus: None,
        io: work.io,
    }));
    let is_io = |error| matches!(error, MachineError::IoNotFinished { slots } if slots == [SLOT].map(PciSlot::from));
    for _ in 0..3 {
        let result = machine.wait_until_unused(Duration::ZERO);
        assert!(is_io(result.unwrap_err()));
        assert!(events.try_recv().is_err());
        let result;
        (machine, result) = run(machine).recv_timeout(TIMEOUT).unwrap();
        let error = result.unwrap_err();
        assert!(error.to_string().contains("PCI slots [5]"), "{error}");
        assert!(is_io(error));
        let event = Event::IoNotFinished { slot: SLOT.into() };
        let refused = Err(OperationError::Ended);
        assert_eq!(events.try_recv(), Ok((event, refused)));
    }
}

#[test]
fn the_wait_for_an_old_vm_can_have_no_limit() {
    let shared = Shared::new(Phase::Finished, Arc::default(), RamStatus::default());
    let mut looks = 0;
    let is_gone = || {
        looks += 1;
        looks == 3
    };
    assert_eq!(
        shared.wait_until_gone(is_gone, Duration::MAX, true),
        Wait::Gone
    );
}

/// Reading the first port blocks a vCPU, and the second one does what the test says.
const BLOCK: u16 = 0x310;
const NEXT: u16 = 0x311;

/// What the read of [`NEXT`] does.
pub(super) enum Next {
    /// The guest turns MMCONFIG off. The control thread then waits for all accesses.
    MoveDevices,
    /// The device asks for this change.
    Ask(ConfigChange),
    /// The guest causes a triple fault.
    TripleFault,
    /// The device has a defect.
    Panic,
}

/// Blocks each vCPU that reads it until there is a value, or until the test has ended.
struct Steps<T> {
    entered: Mutex<Sender<()>>,
    values: Mutex<Receiver<T>>,
    act: fn(T, &mut [u8]) -> Option<ConfigChange>,
}

impl<T: Send> Device for Steps<T> {
    fn read(&self, _: u64, data: &mut [u8]) -> Option<ConfigChange> {
        data.fill(0);
        let _ = self.entered.lock().unwrap().send(());
        let value = self.values.lock().unwrap().recv().ok()?;
        (self.act)(value, data)
    }
    fn write(&self, _: u64, _: &[u8]) -> Option<ConfigChange> {
        None
    }
}

fn steps<T: Send + 'static>(
    act: fn(T, &mut [u8]) -> Option<ConfigChange>,
) -> (Arc<Steps<T>>, Receiver<()>, Sender<T>) {
    let (sender, entered) = channel();
    let (values, receiver) = channel();
    let device = Steps {
        entered: Mutex::new(sender),
        values: Mutex::new(receiver),
        act,
    };
    (Arc::new(device), entered, values)
}

/// Tells when the control thread begins to move devices.
struct Watched(Mutex<Sender<()>>);

impl PciFunction for Watched {
    fn config_read(&self, _: usize, _: &mut [u8]) {}
    fn config_write(&self, _: usize, _: &[u8]) -> Option<ConfigChange> {
        None
    }
    fn decoding(&self) -> Decoding {
        let _ = self.0.lock().unwrap().send(());
        ConfigSpace::new(&Identity::default()).decoding()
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

/// A VM in which a device blocks vCPU 0, and two others wait for the test. The threads of a
/// test that failed can be left.
pub(super) struct Blocked {
    pub(super) handle: MachineHandle,
    pub(super) result: Receiver<Result<End, MachineError>>,
    pub(super) events: Receiver<Event>,
    updates: Receiver<()>,
    pub(super) next: Option<Sender<Next>>,
    pub(super) unblock: Sender<()>,
}

impl Blocked {
    pub(super) fn new(timeout: Duration) -> Self {
        Self::with_failure_timeout(timeout, Duration::ZERO)
    }

    pub(super) fn with_failure_timeout(timeout: Duration, failure_timeout: Duration) -> Self {
        // Enables the x2APIC mode, sends INIT and SIPI to the others, and reads `BLOCK`.
        const FIRST: &[u8] = &[
            0xb9, 0x1b, 0x00, 0x00, 0x00, // mov ecx, 0x1b
            0x0f, 0x32, // rdmsr
            0x0d, 0x00, 0x04, 0x00, 0x00, // or eax, 1 << 10
            0x0f, 0x30, // wrmsr
            0x31, 0xd2, // xor edx, edx
            0xb9, 0x0f, 0x08, 0x00, 0x00, // mov ecx, 0x80f
            0xb8, 0xff, 0x01, 0x00, 0x00, // mov eax, 0x1ff
            0x0f, 0x30, // wrmsr
            0xb9, 0x30, 0x08, 0x00, 0x00, // mov ecx, 0x830
            0xb8, 0x00, 0x45, 0x0c, 0x00, // mov eax, 0xc4500
            0x0f, 0x30, // wrmsr
            0xb8, 0x09, 0x46, 0x0c, 0x00, // mov eax, 0xc4609
            0x0f, 0x30, // wrmsr
            0x66, 0xba, 0x10, 0x03, // mov dx, 0x310
            0xec, // in al, dx
            0xeb, 0xfe, // jmp to itself
        ];
        // In real mode. The value 0 does nothing, 2 causes a triple fault, and others turn
        // MMCONFIG off.
        const OTHERS: &[u8] = &[
            0xba, 0x11, 0x03, // mov dx, 0x311
            0xec, // in al, dx
            0x84, 0xc0, // test al, al
            0x74, 0xfb, // je to the read
            0x3c, 0x02, // cmp al, 2
            0x75, 0x07, // jne to the line after the next two
            0x2e, 0x0f, 0x01, 0x1e, 0x00, 0x01, // lidt cs:[0x100]
            0xcc, // int3
            0xba, 0xf8, 0x0c, // mov dx, 0xcf8
            0x66, 0xb8, 0x60, 0x00, 0x00, 0x80, // mov eax, 0x80000060
            0x66, 0xef, // out dx, eax
            0xba, 0xfc, 0x0c, // mov dx, 0xcfc
            0x66, 0x31, 0xc0, // xor eax, eax
            0x66, 0xef, // out dx, eax
            0xeb, 0xd8, // jmp to the start
        ];
        const START: u64 = 0x9000;
        const ENTRY: usize = 3 * 512 + 0x200;
        let mut kernel = linux::tests::image();
        kernel[ENTRY..ENTRY + FIRST.len()].copy_from_slice(FIRST);
        let mut config = config(&kernel, b"");
        config.ram_allocation = RamAllocation::OnDemand;
        config.topology = Topology::one_package(3);
        let (sender, events) = channel();
        config.on_event = Box::new(move |_, event| {
            let _ = sender.send(event);
        });
        let (block, blocked, unblock) = steps(|(), _: &mut _| None);
        let (others, waiting, next) = steps(|next, data: &mut [u8]| match next {
            Next::MoveDevices => {
                data.fill(1);
                None
            }
            Next::TripleFault => {
                data.fill(2);
                None
            }
            Next::Ask(change) => Some(change),
            Next::Panic => panic!("a part of the test"),
        });
        let (sender, updates) = channel();
        config.add_devices = Box::new(move |vm, root, editor| {
            vm.ram().write(START, OTHERS).ok_or("no RAM")?;
            // A table without entries.
            vm.ram().write(START + 0x100, &[0; 6]).ok_or("no RAM")?;
            editor.add_ports(BLOCK, 1, Arc::clone(&block) as _)?;
            editor.add_ports(NEXT, 1, Arc::clone(&others) as _)?;
            root.add(5, Arc::new(Watched(Mutex::new(sender.clone()))))?;
            editor.ending.set_timeout_for_test(timeout);
            Ok(())
        });
        config.failure_timeout = failure_timeout;
        let mut machine = Machine::new(Host::open().unwrap(), config).unwrap();
        let handle = machine.handle();
        let (sender, result) = channel();
        thread::spawn(move || sender.send(machine.run()));
        blocked.recv_timeout(TIMEOUT).unwrap();
        for _ in 0..2 {
            waiting.recv_timeout(TIMEOUT).unwrap();
        }
        // The first update made the devices visible, before the guest started.
        while updates.try_recv().is_ok() {}
        Self {
            handle,
            result,
            events,
            updates,
            next: Some(next),
            unblock,
        }
    }

    /// One vCPU makes the control thread wait for the vCPU that is blocked.
    pub(super) fn block_control(&self) {
        let next = self.next.as_ref().unwrap();
        next.send(Next::MoveDevices).unwrap();
        self.updates.recv_timeout(TIMEOUT).unwrap();
    }

    /// One vCPU asks for this. Then the device blocks nobody but vCPU 0 any more.
    fn ask(&mut self, change: ConfigChange) {
        self.last(Next::Ask(change));
    }

    pub(super) fn last(&mut self, what: Next) {
        self.next.take().unwrap().send(what).unwrap();
    }

    /// Only the vCPU that the device blocks could not end.
    fn assert_not_ended(&self, limit: Duration) {
        let result = self.result.recv_timeout(limit).expect("a result in time");
        assert_eq!(
            result.unwrap_err().to_string(),
            "cannot end the VM: vCPUs [0] did not answer in time"
        );
    }
}

/// Shorter than [`END_TIMEOUT`], so that a test finds out if the time begins again.
const LIMIT: Duration = Duration::from_secs(20);

/// The control thread waits for a device, so it cannot handle what the guest asks for. The
/// time limit begins anyway. The vCPUs that only wait for the control thread end.
#[test]
fn a_blocked_control_thread_does_not_keep_the_guest_from_ending() {
    for change in [ConfigChange::Reset, ConfigChange::PowerOff] {
        let mut vm = Blocked::new(Duration::from_millis(300));
        vm.block_control();
        vm.ask(change);
        vm.assert_not_ended(LIMIT);
        let is_off = change == ConfigChange::PowerOff;
        assert_eq!(vm.handle.has_powered_off(), is_off);
    }
}

/// They could end only after the control thread had given up.
#[test]
fn vcpus_that_wait_for_the_control_thread_are_not_reported() {
    let mut vm = Blocked::new(Duration::from_millis(300));
    vm.block_control();
    vm.ask(ConfigChange::UpdatePci(None));
    assert!(vm.handle.end());
    vm.assert_not_ended(LIMIT);
}

/// The time limit begins with the first request, whatever is asked for later.
#[test]
fn requests_of_the_guest_do_not_extend_the_time_limit() {
    for change in [ConfigChange::Reset, ConfigChange::PowerOff] {
        let mut vm = Blocked::new(Duration::from_secs(1));
        assert!(vm.handle.end());
        vm.ask(change);
        vm.assert_not_ended(LIMIT);
        let is_off = change == ConfigChange::PowerOff;
        assert_eq!(vm.handle.has_powered_off(), is_off);
    }
}

/// The operator has asked for a reset, and the control thread has given up. The guest turns its
/// power off before the time for the vCPUs is over, which counts more (D-8).
#[test]
fn a_power_off_after_the_control_thread_has_given_up_is_not_lost() {
    let mut attempts = 0;
    loop {
        let mut vm = Blocked::new(Duration::from_millis(100));
        vm.block_control();
        vm.handle.reset().unwrap();
        let has_given_up = || {
            let state = vm.handle.0.lock();
            let control = state.progress.as_ref().map(|p| p.ending.control());
            control.is_none_or(|end| end.is_some())
        };
        let start = Instant::now();
        while !has_given_up() {
            assert!(start.elapsed() < TIMEOUT);
            thread::yield_now();
        }
        vm.ask(ConfigChange::PowerOff);
        vm.unblock.send(()).unwrap();
        let result = loop {
            assert!(start.elapsed() < TIMEOUT);
            if let Ok(result) = vm.result.recv_timeout(Duration::from_millis(1)) {
                break result;
            }
            let is_reset = |event| matches!(event, Event::Reset(_));
            assert!(!vm.events.try_iter().any(is_reset), "the VM restarts");
        };
        match result {
            Ok(end) => {
                assert_eq!(end, End::PoweredOff);
                assert!(vm.handle.has_powered_off());
                break;
            }
            // The time was over on a busy host.
            Err(MachineError::NotEnded(_)) if attempts < 20 => attempts += 1,
            Err(e) => panic!("{e}"),
        }
    }
}

/// The guest has asked for a reset, but the control thread does not know that yet.
#[test]
fn the_power_button_knows_what_the_guest_has_asked_for() {
    let not_running = Err(PowerButtonError::NotRunning);
    for change in [ConfigChange::Reset, ConfigChange::PowerOff] {
        let mut vm = Blocked::new(TIMEOUT * 10);
        vm.block_control();
        assert_eq!(vm.handle.press_power_button(), Ok(()));
        vm.ask(change);
        let start = Instant::now();
        while vm.handle.press_power_button() != Err(PowerButtonError::Ending) {
            assert!(start.elapsed() < TIMEOUT);
            thread::yield_now();
        }
        assert!(vm.result.try_recv().is_err());
        // The request is not lost.
        vm.unblock.send(()).unwrap();
        if change == ConfigChange::Reset {
            let is_reset = |event| event == Event::Reset(ResetReason::Guest);
            while !is_reset(vm.events.recv_timeout(TIMEOUT).unwrap()) {}
            assert!(vm.handle.end());
            // For the threads of the next VM.
            drop(vm.unblock);
            let result = vm.result.recv_timeout(TIMEOUT).unwrap();
            assert_eq!(result.unwrap(), End::Requested);
        } else {
            let result = vm.result.recv_timeout(TIMEOUT).unwrap();
            assert_eq!(result.unwrap(), End::PoweredOff);
        }
        assert_eq!(vm.handle.press_power_button(), not_running);
    }
}

/// Whoever does not want to wait for the threads needs the result before.
#[test]
fn the_result_is_known_before_the_threads_have_ended() {
    for what in [Next::Ask(ConfigChange::PowerOff), Next::Panic] {
        let is_panic = matches!(what, Next::Panic);
        let mut vm = Blocked::new(TIMEOUT * 10);
        assert_eq!(vm.handle.result(), None);
        vm.last(what);
        let start = Instant::now();
        let early = loop {
            if let Some(result) = vm.handle.result() {
                break result;
            }
            assert!(start.elapsed() < TIMEOUT);
            thread::yield_now();
        };
        assert!(vm.result.try_recv().is_err());
        vm.unblock.send(()).unwrap();
        let result = vm.result.recv_timeout(TIMEOUT).unwrap();
        let result = result.map_err(|e| e.to_string());
        assert_eq!(early, result);
        assert_eq!(vm.handle.result(), Some(result.clone()));
        assert_eq!(vm.handle.has_powered_off(), !is_panic);
        if is_panic {
            let error = result.unwrap_err();
            assert!(error.contains("panicked"), "{error}");
        } else {
            assert_eq!(result, Ok(End::PoweredOff));
        }
    }
}

/// After these, another VM can follow, or the guest can still turn its power off.
#[test]
fn a_result_that_can_change_is_not_known() {
    for what in [Next::Ask(ConfigChange::Reset), Next::TripleFault] {
        let mut vm = Blocked::new(TIMEOUT * 10);
        vm.last(what);
        let start = Instant::now();
        while vm.handle.press_power_button() != Err(PowerButtonError::Ending) {
            assert!(start.elapsed() < TIMEOUT);
            thread::yield_now();
        }
        assert_eq!(vm.handle.result(), None);
        assert!(vm.handle.end());
        assert_eq!(vm.handle.result(), None);
        vm.unblock.send(()).unwrap();
        let result = vm.result.recv_timeout(TIMEOUT).unwrap();
        assert_eq!(result.unwrap(), End::Requested);
        assert_eq!(vm.handle.result(), Some(Ok(End::Requested)));
    }
}

#[test]
fn a_failure_is_more_important_than_the_end_of_the_control_thread() {
    let progress = |control| {
        let ending = Arc::new(Ending::new());
        ending.set_control(control);
        Progress {
            ending,
            failures: Arc::default(),
            disks: PausingDisks::default(),
        }
    };
    let removed = MachineError::BarNotRemoved.to_string();
    let without = MachineError::FirmwareWithoutVariables.to_string();
    for (control, result) in [
        (ControlEnd::PoweredOff, Some(Ok(End::PoweredOff))),
        (ControlEnd::BarNotRemoved, Some(Err(removed))),
        (ControlEnd::FirmwareWithoutVariables, Some(Err(without))),
        (ControlEnd::VariablesFailed, None),
        (ControlEnd::ResetRequested, None),
        (ControlEnd::Unused, None),
        (ControlEnd::NotEnded, None),
    ] {
        let progress = progress(control);
        assert_eq!(progress.result(), result);
        progress.failures.add("a".into());
        progress.failures.add("b".into());
        assert_eq!(progress.result(), Some(Err("a\nb".into())));
    }
}
