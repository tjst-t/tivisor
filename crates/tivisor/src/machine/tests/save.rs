//! Saving a whole machine, while its steps fail and while it is reset and ended (S-L1, S-L5).

use std::cell::Cell;
use std::fs::File;
use std::io::Seek;
use std::os::fd::FromRawFd;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::mpsc::Receiver;
use std::sync::{OnceLock, Weak};

use super::hook::{self, Point};
use super::pause::{
    Choice, Function, Ram, assert_requested, busy_config, counters, image_with, run,
    wait_for_progress, wait_until,
};
use super::*;
use crate::blockers::{Code, IO_LIMIT};
use crate::bus::ConfigChange;
use crate::clock::{ClockError, fail_readings};
use crate::config_space::{ConfigSpace, Decoding};
use crate::device_names::DeviceNames;
use crate::devices::NotStopped;
use crate::host_files::HostFiles;
use crate::memory::{CheckedAllocation, GuestMemory};
use crate::pci::{
    DeviceNotRestored, DeviceNotSaved, DeviceState, IoCompletion, PciFunction, PciNotSaved,
    Saveable, SlowOperations, StopCompletion,
};
use crate::power::PowerState;
use crate::save::{Progress, SaveError, SaveFiles, Saved};
use crate::saved::{DeviceKind, RamFileError, SavedState, SavedStateError, read_ram};
use crate::smbios::{SerialNumber, Uuid};
use crate::vcpu_state::StateError;

/// Limit for everything that must finish.
pub(super) const TIMEOUT: Duration = Duration::from_secs(120);
/// Where the device writes a number that grows as long as it works.
const WRITES: u64 = 0xc000;
/// All steps, in their order.
pub(super) const STEPS: [Point; 6] = [
    Point::VcpusPaused,
    Point::ClocksRead,
    Point::DevicesStopped,
    Point::VcpusRead,
    Point::DevicesRead,
    Point::Written,
];

type OnResume = Box<dyn FnOnce(&MachineHandle) + Send>;

/// What a test wants from the devices of all VMs, and what they have done.
#[derive(Default)]
struct Wishes {
    never_stops: AtomicBool,
    has_bug: AtomicBool,
    has_no_state: AtomicBool,
    /// It keeps requests that have failed.
    has_failed_io: AtomicBool,
    /// Its I/O does not end when it has to, but stays here.
    keeps_io: AtomicBool,
    io: Mutex<Vec<IoCompletion>>,
    /// How often a device was told to continue.
    resumes: AtomicU64,
    /// Whether that ever happened while the vCPUs could already run.
    was_resumed_late: AtomicBool,
    /// What happens when a device is told to continue.
    on_resume: Mutex<Option<OnResume>>,
    /// To look at the vCPUs.
    machine: OnceLock<MachineHandle>,
}

impl Wishes {
    /// Whether the vCPUs stay as they are. Those that end do not run either.
    fn vcpus_stand_still(&self) -> bool {
        match &self.machine.get().unwrap().0.lock().phase {
            Phase::Running { vcpus, .. } => vcpus.is_paused() || vcpus.is_ending(),
            _ => true,
        }
    }
}

/// A device that writes to RAM all the time while it works.
struct Scribe {
    function: Function,
    wishes: Arc<Wishes>,
    /// Whether it is stopped. The thread has the lock while it writes.
    stopped: Arc<Mutex<bool>>,
    /// Of a stop that does not end.
    waiting: Mutex<Option<StopCompletion>>,
}

impl Scribe {
    fn new(vm: &Vm, wishes: &Arc<Wishes>) -> Arc<Self> {
        let stopped = Arc::new(Mutex::new(false));
        let (memory, for_thread) = (Arc::downgrade(&vm.ram()), Arc::downgrade(&stopped));
        thread::spawn(move || write_until_gone(&memory, &for_thread));
        Arc::new(Self {
            function: Function::new(),
            wishes: Arc::clone(wishes),
            stopped,
            waiting: Mutex::default(),
        })
    }
}

fn write_until_gone(memory: &Weak<GuestMemory>, stopped: &Weak<Mutex<bool>>) {
    let mut count = 0u32;
    while let (Some(memory), Some(stopped)) = (memory.upgrade(), stopped.upgrade()) {
        let is_stopped = stopped.lock().unwrap();
        if !*is_stopped {
            count += 1;
            memory.write(WRITES, &count.to_le_bytes()).unwrap();
        }
        drop(is_stopped);
        drop((memory, stopped));
        thread::sleep(Duration::from_micros(100));
    }
}

impl PciFunction for Scribe {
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
        match self.wishes.keeps_io.load(SeqCst) {
            true => self.wishes.io.lock().unwrap().push(io),
            false => io.complete(),
        }
    }
    fn stop(&self, stopped: StopCompletion) {
        if self.wishes.never_stops.load(SeqCst) {
            *self.waiting.lock().unwrap() = Some(stopped);
            return;
        }
        *self.stopped.lock().unwrap() = true;
        stopped.complete();
    }
    fn resume(&self, _: &mut SlowOperations) {
        if !self.wishes.vcpus_stand_still() {
            self.wishes.was_resumed_late.store(true, SeqCst);
        }
        if let Some(act) = self.wishes.on_resume.lock().unwrap().take() {
            act(self.wishes.machine.get().unwrap());
        }
        *self.stopped.lock().unwrap() = false;
        self.wishes.resumes.fetch_add(1, SeqCst);
    }
    fn oldest_io(&self) -> Option<Instant> {
        None
    }
    fn failed_io(&self) -> Option<Instant> {
        let has_failed_io = self.wishes.has_failed_io.load(SeqCst);
        has_failed_io.then(Instant::now)
    }
    fn saveable(&self) -> Option<&dyn Saveable> {
        let has_state = !self.wishes.has_no_state.load(SeqCst);
        has_state.then_some(self)
    }
}

impl Saveable for Scribe {
    fn config_space(&self) -> &Mutex<ConfigSpace> {
        &self.function.0
    }
    // It has the state of no other device.
    fn kind(&self) -> Option<DeviceKind> {
        Some(DeviceKind::VirtioRng)
    }
    fn state(&self) -> Result<DeviceState, DeviceNotSaved> {
        if self.wishes.has_bug.load(SeqCst) {
            return Err(DeviceNotSaved::Bug);
        }
        if !*self.stopped.lock().unwrap() {
            return Err(DeviceNotSaved::NotStopped);
        }
        Ok(DeviceState::Empty)
    }
    fn set_state(&self, _: &DeviceState) -> Result<(), DeviceNotRestored> {
        Ok(())
    }
}

/// The files of a save, which are only in memory.
pub(super) struct Files {
    pub(super) state: File,
    pub(super) ram: File,
}

impl Files {
    pub(super) fn new() -> Self {
        let create = || {
            // SAFETY: the name is a valid string, and the result is a new descriptor.
            unsafe {
                let fd = libc::memfd_create(c"saved".as_ptr(), libc::MFD_CLOEXEC);
                assert!(fd >= 0, "{}", io::Error::last_os_error());
                File::from_raw_fd(fd)
            }
        };
        Self {
            state: create(),
            ram: create(),
        }
    }

    pub(super) fn borrow(&self) -> SaveFiles<'_> {
        SaveFiles {
            state: &self.state,
            ram: &self.ram,
        }
    }

    /// Checks that a new VM takes the state and the RAM. Returns both.
    pub(super) fn check(&self, saved: &Saved) -> (SavedState, GuestMemory) {
        let mut file = &self.state;
        file.rewind().unwrap();
        let state = SavedState::read_from(file).unwrap();
        assert_eq!(state.id, saved.id);
        let contents = &state.contents;
        let (topology, map) = (
            contents.configuration.topology,
            &contents.configuration.addresses,
        );
        let ranges: Vec<_> = map.ram_ranges().to_vec();
        let ram = GuestMemory::new(&ranges).unwrap();
        let host = HostFiles::open();
        let allocation = CheckedAllocation::new(&host, RamAllocation::OnDemand, &ranges).unwrap();
        let ram = read_ram(ram, &allocation, state.id, &self.ram, &|| false);

        let host = Host::open().unwrap();
        let vm = VmBuilder::new(&host, map, topology).unwrap().build();
        let vcpus = vm.create_vcpus_to_restore().unwrap();
        let vcpus = vcpus.prepare(contents.vcpus.clone()).unwrap();
        let vcpus = vcpus.set_clocks(&contents.clocks, Duration::ZERO).unwrap();
        let vcpus = vcpus.finish().unwrap();
        let interrupts = vm.interrupts().stop();
        interrupts.restore(&contents.ioapic, &vcpus).unwrap();
        (state, ram.unwrap().0)
    }
}

pub(super) fn never() -> bool {
    false
}

fn all_bytes(ram: &GuestMemory) -> Vec<u8> {
    let mut all = Vec::new();
    for (range, _) in ram.file().1 {
        let begin = all.len();
        all.resize(begin + range.len() as usize, 0);
        ram.read(range.start(), &mut all[begin..]).unwrap();
    }
    all
}

/// A machine with a guest that runs on all vCPUs, and a device that writes to RAM.
pub(super) struct Guest {
    pub(super) handle: MachineHandle,
    pub(super) choice: Arc<Choice>,
    wishes: Arc<Wishes>,
    pub(super) ram: Ram,
    pub(super) events: Receiver<Event>,
    pub(super) result: Receiver<Result<End, MachineError>>,
}

fn identity() -> SystemIdentity {
    SystemIdentity {
        uuid: Uuid::parse("00112233-4455-6677-8899-aabbccddeeff"),
        serial_number: SerialNumber::new("SN 1"),
    }
}

impl Guest {
    fn new() -> Self {
        Self::with(|_| {})
    }

    fn with(change: impl FnOnce(&mut Machine)) -> Self {
        Self::with_run(change, run)
    }

    fn with_run(
        change: impl FnOnce(&mut Machine),
        run: impl FnOnce(Machine) -> Receiver<Result<End, MachineError>>,
    ) -> Self {
        let guest = Self::start(change, run);
        guest.assert_works();
        guest
    }

    /// Its VMs have more devices, and the machine for this configuration can be a restored one.
    pub(super) fn made_with(
        change: impl FnOnce(&mut Config),
        make: impl FnOnce(Config) -> Machine,
        run: impl FnOnce(Machine) -> Receiver<Result<End, MachineError>>,
    ) -> Self {
        let guest = Self::start_with(change, make, run);
        guest.assert_works();
        guest
    }

    pub(super) fn new_machine(config: Config) -> Machine {
        let mut machine = Machine::new(Host::open().unwrap(), config).unwrap();
        machine.plan.identity = identity();
        machine
    }

    /// Its vCPUs may be paused from the beginning.
    fn start(
        change: impl FnOnce(&mut Machine),
        run: impl FnOnce(Machine) -> Receiver<Result<End, MachineError>>,
    ) -> Self {
        let make = |config| {
            let mut machine = Self::new_machine(config);
            change(&mut machine);
            machine
        };
        Self::start_with(|_| {}, make, run)
    }

    fn start_with(
        change_config: impl FnOnce(&mut Config),
        make: impl FnOnce(Config) -> Machine,
        run: impl FnOnce(Machine) -> Receiver<Result<End, MachineError>>,
    ) -> Self {
        let wishes = Arc::<Wishes>::default();
        let for_devices = Arc::clone(&wishes);
        let create = move |vm: &Vm| Scribe::new(vm, &for_devices) as _;
        let choice = Choice::new(false);
        let (mut config, ram, events) = busy_config(&choice, create);
        change_config(&mut config);
        let machine = make(config);
        let _ = wishes.machine.set(machine.handle());
        let guest = Self {
            handle: machine.handle(),
            choice,
            wishes,
            ram,
            events,
            result: run(machine),
        };
        wait_until("the machine runs", || guest.handle.has_started());
        guest
    }

    pub(super) fn memory(&self) -> Arc<GuestMemory> {
        self.ram.lock().unwrap().upgrade().expect("there is a VM")
    }

    fn writes(&self) -> Option<u32> {
        let memory = self.ram.lock().unwrap().upgrade()?;
        let mut data = [0; 4];
        memory.read(WRITES, &mut data).unwrap();
        Some(u32::from_le_bytes(data))
    }

    /// The vCPUs run, and the device writes.
    pub(super) fn assert_works(&self) {
        // Between two VMs, the RAM changes too, although no guest runs.
        wait_until("the VM is complete", || {
            // Not the last one after a reset.
            let state = self.handle.0.lock();
            state
                .announced_vcpus()
                .is_some_and(|vcpus| !vcpus.is_ending())
        });
        wait_until("there is a VM", || {
            counters(&self.ram).is_some_and(|counts| counts.iter().all(|n| *n > 0))
        });
        wait_for_progress(&self.ram);
        let before = self.writes();
        wait_until("the device writes", || self.writes() != before);
        assert_eq!(self.handle.state(), VmState::Running);
        assert!(!self.wishes.was_resumed_late.load(SeqCst));
    }

    /// Nothing changes the RAM.
    fn assert_stands_still(&self) {
        assert_eq!(self.handle.state(), VmState::Paused);
        let before = all_bytes(&self.memory());
        thread::sleep(Duration::from_millis(5));
        assert!(all_bytes(&self.memory()) == before);
    }

    pub(super) fn save(&self, files: &Files) -> Result<Saved, SaveError> {
        self.handle.save(&files.borrow(), TIMEOUT, &never)
    }

    /// The state has what the devices of the paused VM have now.
    fn assert_same(&self, state: &SavedState) {
        let contents = &state.contents;
        let source = match &self.handle.0.lock().phase {
            Phase::Running { source, .. } => Arc::clone(source),
            _ => panic!("there is no VM"),
        };
        assert_eq!(contents.power, source.power.state());
        assert_eq!(contents.serial, source.serial.state());
        assert_eq!(contents.rtc.memory, source.clock.state().memory);
        let pci = source.control.ask_for_pci_state().recv().unwrap();
        let pci = pci.unwrap();
        let configuration = &contents.configuration;
        assert_eq!(
            (&contents.pci, &configuration.devices),
            (&pci.state, &pci.devices)
        );
        assert_eq!(configuration.addresses, *source.vm.address_map());
        let id = |vcpu: &VcpuConfiguration| {
            let mut leaves = vcpu.cpuid.iter();
            leaves.find(|e| e.function == 1).map(|e| e.ebx >> 24)
        };
        let ids: Vec<_> = configuration.vcpus.iter().filter_map(id).collect();
        assert_eq!(ids, [0, 1, 2, 3]);
        assert_eq!(configuration.identity, identity());
    }

    /// The events about pauses and resets until now.
    fn events(&self) -> Vec<Event> {
        let vcpus = match &self.handle.0.lock().phase {
            Phase::Running { vcpus, .. } => Some(vcpus.clone()),
            _ => None,
        };
        // An event can come later than the function returns that has caused it.
        if let Some(vcpus) = vcpus {
            vcpus.wait_for_control(None).unwrap();
        }
        let is_known = |event: &Event| {
            use Event::{Paused, Reset, Resumed, SaveNotFinished, Started};
            matches!(
                event,
                Paused | Resumed | Reset(_) | SaveNotFinished | Started { .. }
            )
        };
        self.events.try_iter().filter(is_known).collect()
    }

    /// Somebody who only sees these events knows whether the VM is paused. It was `paused` before
    /// them. Returns whether it is after them.
    fn follow(mut paused: bool, events: &[Event]) -> bool {
        for event in events {
            let (is_possible, after) = match event {
                Event::Paused => (!paused, true),
                Event::Resumed => (paused, false),
                Event::Started { paused: tells, .. } => (*tells || !paused, *tells),
                _ => (true, paused),
            };
            assert!(is_possible, "{events:?}");
            paused = after;
        }
        paused
    }

    pub(super) fn end(self) {
        assert!(self.handle.end());
        self.wait_for_end();
    }

    /// Somebody has asked for the end.
    pub(super) fn wait_for_end(&self) {
        assert_requested(&self.result);
    }
}

fn is_busy(handle: &MachineHandle) -> bool {
    let blockers = handle.blockers(IO_LIMIT);
    blockers.iter().any(|b| b.code == Code::Busy)
}

/// Only the codes, or the whole error if it has another reason.
fn codes(result: Result<Saved, SaveError>) -> Vec<(Code, Option<PciSlot>)> {
    match result {
        Err(SaveError::Blocked(blockers)) => blockers.iter().map(|b| (b.code, b.slot)).collect(),
        result => panic!("{result:?}"),
    }
}

#[test]
fn a_saved_vm_does_nothing_until_it_is_resumed() {
    let guest = Guest::new();
    let files = Files::new();
    guest.events();
    for round in 0..3 {
        if round == 1 {
            // It waits in the registers, because the guest does not know it.
            guest.handle.press_power_button().unwrap();
            // The host is not always too busy.
            fail_readings(20);
        }
        let saved = guest.save(&files).unwrap();
        // The files have everything until the end of the save, and nothing changes after it.
        let live = all_bytes(&guest.memory());
        guest.assert_stands_still();
        let (state, ram) = files.check(&saved);
        assert!(all_bytes(&ram) == live);
        assert_eq!(state.contents.vcpus.len(), 4);
        let devices = &state.contents.configuration.devices;
        assert_eq!(
            devices.iter().map(|d| d.slot).collect::<Vec<_>>(),
            [5].map(PciSlot::from)
        );
        guest.assert_same(&state);
        assert_eq!(guest.handle.blockers(IO_LIMIT), []);
        guest.handle.resume(TIMEOUT).unwrap();
        guest.assert_works();
        assert_eq!(guest.events(), [Event::Paused, Event::Resumed]);
        let pressed = state.contents.power != PowerState::default();
        assert_eq!(pressed, round > 0);
    }
    assert_eq!(guest.wishes.resumes.load(SeqCst), 3);
    guest.end();
}

/// Somebody may already use the data of the first save, so the devices may not even work between
/// two saves, also if the second one fails.
#[test]
fn the_devices_stay_stopped_when_a_paused_vm_is_saved_again() {
    let guest = Guest::new();
    guest.handle.pause(TIMEOUT).unwrap();
    // The devices still work.
    let before = guest.writes();
    wait_until("the device writes", || guest.writes() != before);
    let files = Files::new();
    let first = guest.save(&files).unwrap();
    let live = all_bytes(&guest.memory());
    let (old, _) = files.check(&first);
    let second = guest.save(&files).unwrap();
    assert_ne!(first.id, second.id);
    let (new, ram) = files.check(&second);
    assert!(all_bytes(&ram) == live);
    assert_eq!(old.contents.pci, new.contents.pci);
    let general = |state: &SavedState| {
        let vcpus = state.contents.vcpus.iter();
        vcpus.map(|vcpu| vcpu.general).collect::<Vec<_>>()
    };
    assert_eq!(general(&old), general(&new));

    let read_only = File::open("/dev/null").unwrap();
    let wrong = SaveFiles {
        state: &files.state,
        ram: &read_only,
    };
    let error = guest.handle.save(&wrong, TIMEOUT, &never).unwrap_err();
    assert!(matches!(error, SaveError::Ram(_)), "{error}");
    guest.assert_stands_still();
    assert_eq!(guest.wishes.resumes.load(SeqCst), 0);
    guest.handle.resume(TIMEOUT).unwrap();
    guest.assert_works();
    guest.end();
}

/// The RAM would erase the state, and nobody would see that before the restore.
#[test]
fn one_file_for_both_parts_is_an_error_before_the_vm_stops() {
    let guest = Guest::new();
    guest.events();
    let files = Files::new();
    let names = [1, 2].map(|number| {
        let name = format!("tivisor-save-{}-{number}", std::process::id());
        std::env::temp_dir().join(name)
    });
    let first = File::create_new(&names[0]).unwrap();
    let link = std::fs::hard_link(&names[0], &names[1]);
    let second = File::options().write(true).open(&names[1]);
    let _ = names.map(std::fs::remove_file);
    link.unwrap();
    let second = second.unwrap();
    let copy = files.state.try_clone().unwrap();
    let same = [
        (&files.state, &files.state),
        (&files.state, &copy),
        (&first, &second),
    ];
    for is_paused in [false, true] {
        if is_paused {
            guest.handle.pause(TIMEOUT).unwrap();
            guest.events();
        }
        for (state, ram) in same {
            let result = guest
                .handle
                .save(&SaveFiles { state, ram }, TIMEOUT, &never);
            assert!(matches!(result, Err(SaveError::SameFile)), "{result:?}");
            assert_eq!(state.metadata().unwrap().len(), 0);
        }
        // The save has stopped neither the vCPUs nor the devices.
        assert_eq!(guest.events(), []);
        assert_eq!(guest.wishes.resumes.load(SeqCst), 0);
        assert!(!is_busy(&guest.handle));
    }
    assert_eq!(guest.handle.state(), VmState::Paused);
    guest.handle.resume(TIMEOUT).unwrap();
    guest.assert_works();
    // Two files are not the same only because they have the same content or directory.
    let saved = guest.save(&files).unwrap();
    files.check(&saved);
    guest.end();
}

/// Lets each step fail as it could really fail. The VM must then be as before.
#[test]
fn a_vm_whose_save_fails_is_as_before() {
    type Prepare = fn(&Guest);
    type IsExpected = fn(&SaveError) -> bool;
    let too_busy: IsExpected = |e| matches!(e, SaveError::Clocks(ClockError::Imprecise { .. }));
    let failures: [(&str, Prepare, IsExpected); 7] = [
        ("clocks", |_| fail_readings(200), too_busy),
        (
            "devices",
            |guest| guest.wishes.never_stops.store(true, SeqCst),
            |e| match e {
                SaveError::Devices(NotStopped::Unfinished(devices)) => devices[0].slot == 5.into(),
                _ => false,
            },
        ),
        (
            "vCPUs",
            |guest| {
                // The clocks do not fit any more if a vCPU has run.
                let handle = guest.handle.clone();
                hook::set(Point::DevicesStopped, move || {
                    let Phase::Running { vcpus, .. } = &handle.0.lock().phase else {
                        unreachable!();
                    };
                    vcpus.run();
                    vcpus.wait_until_running(None).unwrap();
                    vcpus.pause();
                    vcpus.wait_until_paused(None).unwrap();
                });
            },
            |e| matches!(e, SaveError::Vcpu(StateError::OldClocks)),
        ),
        (
            "PCI",
            |guest| guest.wishes.has_bug.store(true, SeqCst),
            |e| matches!(e, SaveError::Pci(PciNotSaved::Bug { slot }) if *slot == 5.into()),
        ),
        (
            "state",
            |_| {},
            |e| matches!(e, SaveError::State(SavedStateError::Io(_))),
        ),
        (
            "RAM",
            |_| {},
            |e| matches!(e, SaveError::Ram(RamFileError::Io(_))),
        ),
        (
            "panic",
            |_| hook::set(Point::DevicesRead, || panic!("a part of the test")),
            |_| unreachable!(),
        ),
    ];
    let guest = Guest::new();
    let files = Files::new();
    let read_only = File::open("/dev/null").unwrap();
    for (name, prepare, is_expected) in failures {
        for is_paused in [false, true] {
            if is_paused {
                guest.handle.pause(TIMEOUT).unwrap();
            }
            guest.events();
            prepare(&guest);
            let is_wrong = |file| name == file;
            let borrowed = SaveFiles {
                state: if is_wrong("state") {
                    &read_only
                } else {
                    &files.state
                },
                ram: if is_wrong("RAM") {
                    &read_only
                } else {
                    &files.ram
                },
            };
            let timeout = if name == "devices" {
                Duration::from_secs(3)
            } else {
                TIMEOUT
            };
            let save = || guest.handle.save(&borrowed, timeout, &never);
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(save));
            match result {
                Ok(result) => {
                    let error = result.expect_err(name);
                    assert!(is_expected(&error), "{name}: {error:?}");
                }
                Err(_) => assert_eq!(name, "panic"),
            }
            guest.wishes.never_stops.store(false, SeqCst);
            guest.wishes.has_bug.store(false, SeqCst);
            fail_readings(0);

            assert!(!is_busy(&guest.handle), "{name}");
            // The devices work in both cases.
            let before = guest.writes();
            wait_until("the device writes", || guest.writes() != before);
            if is_paused {
                assert_eq!(guest.handle.state(), VmState::Paused, "{name}");
                assert_eq!(guest.events(), [], "{name}");
                let before = counters(&guest.ram);
                thread::sleep(Duration::from_millis(5));
                assert_eq!(counters(&guest.ram), before, "{name}");
                guest.handle.resume(TIMEOUT).unwrap();
            }
            guest.assert_works();
            if !is_paused {
                let events = guest.events();
                assert_eq!(events, [Event::Paused, Event::Resumed], "{name}");
            }
            // Nothing of the failure is left.
            let saved = guest.save(&files).unwrap();
            files.check(&saved);
            guest.handle.resume(TIMEOUT).unwrap();
        }
    }
    guest.end();
}

/// Whoever saves the VM can give up at any time, and the VM continues.
#[test]
fn a_canceled_save_leaves_the_vm_as_before() {
    let guest = Guest::new();
    let files = Files::new();
    let points = [Point::PauseWanted, Point::Paused];
    for point in points.into_iter().chain(STEPS) {
        guest.events();
        let is_canceled = Rc::new(Cell::new(false));
        let for_hook = Rc::clone(&is_canceled);
        hook::set(point, move || for_hook.set(true));
        let canceled = || is_canceled.get();
        let result = guest.handle.save(&files.borrow(), TIMEOUT, &canceled);
        match result {
            // It was too late.
            Ok(saved) => {
                assert_eq!(point, Point::Written);
                files.check(&saved);
                guest.handle.resume(TIMEOUT).unwrap();
            }
            Err(error) => {
                assert!(matches!(error, SaveError::Canceled), "{point:?}: {error:?}");
                assert_ne!(point, Point::Written);
            }
        }
        guest.assert_works();
        let events = guest.events();
        let pairs = events
            .chunks(2)
            .all(|e| e == [Event::Paused, Event::Resumed]);
        assert!(pairs, "{point:?}: {events:?}");
    }
    // While it waits for the devices, nothing else would end it for 2 minutes.
    guest.wishes.never_stops.store(true, SeqCst);
    let start = Instant::now();
    let canceled = || start.elapsed() > Duration::from_millis(200);
    let error = guest.handle.save(&files.borrow(), TIMEOUT, &canceled);
    assert!(matches!(error, Err(SaveError::Canceled)), "{error:?}");
    guest.assert_works();
    guest.wishes.never_stops.store(false, SeqCst);
    // The same for the vCPUs.
    let random = guest.choice.random.lock().unwrap();
    wait_until("a vCPU waits", || guest.choice.is_waited_for());
    let start = Instant::now();
    let canceled = || start.elapsed() > Duration::from_millis(200);
    let error = guest.handle.save(&files.borrow(), TIMEOUT, &canceled);
    drop(random);
    assert!(matches!(error, Err(SaveError::Canceled)), "{error:?}");
    guest.assert_works();
    guest.end();
}

/// A storage that does not answer can fail long after somebody has given up.
#[test]
fn an_error_of_the_host_does_not_hide_that_nobody_wants_the_files_any_more() {
    type Act = fn(&MachineHandle, &Cell<bool>);
    type IsExpected = fn(&SaveError) -> bool;
    let acts: [(Act, IsExpected); 3] = [
        (
            |_, is_canceled| is_canceled.set(true),
            |e| matches!(e, SaveError::Canceled),
        ),
        (
            |handle, _| _ = handle.reset().unwrap(),
            |e| matches!(e, SaveError::Reset),
        ),
        (
            |handle, _| assert!(handle.end()),
            |e| matches!(e, SaveError::Operation(OperationError::Ended)),
        ),
    ];
    let read_only = File::open("/dev/null").unwrap();
    for (act, is_expected) in acts {
        for name in ["state", "RAM"] {
            let guest = Guest::new();
            let files = Files::new();
            let mut borrowed = files.borrow();
            match name {
                "state" => borrowed.state = &read_only,
                _ => borrowed.ram = &read_only,
            }
            let is_canceled = Rc::new(Cell::new(false));
            let (handle, for_hook) = (guest.handle.clone(), Rc::clone(&is_canceled));
            // The write has failed already.
            hook::set(Point::Withdrawn, move || act(&handle, &for_hook));
            let canceled = || is_canceled.get();
            let error = guest.handle.save(&borrowed, TIMEOUT, &canceled);
            let error = error.unwrap_err();
            assert!(is_expected(&error), "{name}: {error:?}");
            // The third one has done this before, and the VM can be gone already.
            guest.handle.end();
            assert_requested(&guest.result);
        }
    }
}

/// The operator does not wait for a save. Whether that succeeds is decided at one moment.
#[test]
fn a_reset_cancels_a_save_until_it_has_succeeded() {
    let guest = Guest::new();
    let files = Files::new();
    let points = [Point::PauseWanted, Point::Paused];
    for is_paused in [false, true] {
        for point in points.into_iter().chain(STEPS).chain([Point::Saved]) {
            let has_pause = points.contains(&point);
            if is_paused && has_pause {
                continue;
            }
            if is_paused {
                guest.handle.pause(TIMEOUT).unwrap();
            }
            guest.events();
            let resets = guest.handle.reset_statistics().count;
            let handle = guest.handle.clone();
            let has_succeeded = point == Point::Saved;
            hook::set(point, move || {
                handle.reset().unwrap();
                if has_succeeded {
                    // Whoever looks for the number of the VM only now finds the next one.
                    wait_until("the number is the next one", || {
                        handle.reset_statistics().count > resets
                    });
                }
            });
            let result = guest.save(&files);
            match result {
                Ok(saved) => {
                    assert!(has_succeeded, "{point:?}");
                    // Not the number of the next VM.
                    assert_eq!(saved.moment.boot, resets);
                    assert!(!guest.handle.is_unchanged_since(saved.moment));
                    let (_, ram) = files.check(&saved);
                    let mut writes = [0; 4];
                    ram.read(WRITES, &mut writes).unwrap();
                    assert_ne!(writes, [0; 4]);
                }
                Err(error) => {
                    assert!(matches!(error, SaveError::Reset), "{point:?}: {error:?}");
                    assert!(!has_succeeded);
                }
            }
            wait_until("the VM is reset", || {
                guest.handle.reset_statistics().count == resets + 1
            });
            wait_until("the next VM exists", || {
                guest.handle.0.lock().announced_vcpus().is_some()
            });
            // A save that has succeeded leaves the VM paused, and so is the next one.
            let stays_paused = is_paused || has_succeeded;
            let mut events = guest.events();
            let told = Guest::follow(is_paused, &events);
            assert_eq!(told, stays_paused, "{point:?}: {events:?}");
            if stays_paused {
                assert_eq!(guest.handle.state(), VmState::Paused, "{point:?}");
                assert_eq!(counters(&guest.ram), Some([0; 4]), "{point:?}");
                guest.handle.resume(TIMEOUT).unwrap();
            }
            guest.assert_works();
            events.append(&mut guest.events());
            assert!(!Guest::follow(is_paused, &events), "{point:?}: {events:?}");
            let started = |e: &&Event| matches!(e, Event::Started { .. });
            assert_eq!(events.iter().filter(started).count(), 1, "{events:?}");
        }
    }
    // The next save works.
    let saved = guest.save(&files).unwrap();
    files.check(&saved);
    guest.end();
}

/// The pause is complete, but the save does not have the VM yet. So the next VM starts during the
/// save, and is paused like the last one until the save gives up.
#[test]
fn a_vm_that_starts_during_a_canceled_save_is_resumed() {
    let guest = Guest::new();
    guest.events();
    let files = Files::new();
    let is_reset = Cell::new(false);
    let handle = &guest.handle;
    let canceled = || {
        if handle.state() == VmState::Paused && !is_reset.replace(true) {
            handle.reset().unwrap();
            wait_until("the next VM exists", || {
                let state = handle.0.lock();
                state.statistics.count == 1 && state.announced_vcpus().is_some()
            });
        }
        false
    };
    let error = handle.save(&files.borrow(), TIMEOUT, &canceled);
    assert!(matches!(error, Err(SaveError::Reset)), "{error:?}");
    guest.assert_works();
    let events = guest.events();
    assert!(!Guest::follow(false, &events), "{events:?}");
    let is_paused = |e: &Event| matches!(e, Event::Started { paused: true, .. });
    assert!(events.iter().any(is_paused), "{events:?}");
    guest.end();
}

/// The next VM can start as soon as the canceled save has let the last one go. It must not start
/// paused only because of that save.
#[test]
fn a_canceled_save_withdraws_its_pause_before_it_lets_the_vm_go() {
    let guest = Guest::new();
    guest.events();
    let files = Files::new();
    let was_withdrawn = Rc::new(Cell::new(false));
    let (handle, for_hook) = (guest.handle.clone(), Rc::clone(&was_withdrawn));
    hook::set(Point::DevicesRead, move || {
        let source = match &handle.0.lock().phase {
            Phase::Running { source, .. } => Arc::downgrade(source),
            _ => panic!("there is no VM"),
        };
        handle.reset().unwrap();
        wait_until("only the save has the VM", || source.strong_count() == 1);
        hook::set(Point::Withdrawn, move || {
            assert_eq!(source.strong_count(), 1);
            let state = handle.0.lock();
            assert_eq!(state.hold, Hold::No);
            assert!(!matches!(state.phase, Phase::Running { .. }));
            for_hook.set(true);
        });
    });
    let error = guest.save(&files).unwrap_err();
    assert!(matches!(error, SaveError::Reset), "{error:?}");
    assert!(was_withdrawn.get());
    guest.assert_works();
    let events = guest.events();
    assert!(!Guest::follow(false, &events), "{events:?}");
    guest.end();
}

/// The time for the stop does not count for what follows it.
#[test]
fn the_limit_ends_with_the_stop() {
    let guest = Guest::new();
    let files = Files::new();
    // A busy host can need more.
    for timeout in [200, 1000, 5000, 120_000].map(Duration::from_millis) {
        let is_stopped = Rc::new(Cell::new(false));
        let for_hook = Rc::clone(&is_stopped);
        let end = Instant::now() + timeout;
        hook::set(Point::DevicesStopped, move || {
            for_hook.set(true);
            thread::sleep(end.saturating_duration_since(Instant::now()));
            assert!(Instant::now() >= end);
        });
        let result = guest.handle.save(&files.borrow(), timeout, &never);
        if is_stopped.get() {
            files.check(&result.unwrap());
            break;
        }
        assert!(result.is_err());
    }
    guest.handle.resume(TIMEOUT).unwrap();
    guest.end();
}

/// The operation belongs to the first call of [`Machine::run`], and the second one waits until the
/// save has let the VM go.
#[test]
fn a_save_has_no_effect_on_a_machine_that_was_started_again() {
    for point in STEPS {
        let guest = Guest::with_run(
            |_| {},
            |mut machine| {
                let (sender, result) = mpsc::channel();
                thread::spawn(move || {
                    for _ in 0..2 {
                        let _ = sender.send(machine.run());
                    }
                });
                result
            },
        );
        guest.events();
        let files = Files::new();
        let handle = guest.handle.clone();
        hook::set(point, move || {
            assert!(handle.end());
            wait_until("it is started again", || {
                let state = handle.0.lock();
                state.runs == 2 && matches!(state.phase, Phase::Starting)
            });
        });
        let error = guest.save(&files).unwrap_err();
        let is_ended = matches!(error, SaveError::Operation(OperationError::Ended));
        assert!(is_ended, "{point:?}: {error:?}");
        assert_requested(&guest.result);
        guest.assert_works();
        let events = guest.events();
        let started: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                Event::Started { paused, .. } => Some(*paused),
                _ => None,
            })
            .collect();
        assert_eq!(started, [false], "{point:?}");
        let saved = guest.save(&files).unwrap();
        files.check(&saved);
        guest.end();
    }
}

/// The vCPUs stop because one of them has failed, and not because of the save.
#[test]
fn a_failure_during_a_save_is_its_reason() {
    let guest = Guest::with(|machine| machine.failure_timeout = Duration::MAX);
    let files = Files::new();
    let (choice, handle) = (Arc::clone(&guest.choice), guest.handle.clone());
    hook::set(Point::PauseWanted, move || {
        *choice.random.lock().unwrap() = Box::new(|| panic!("a part of the test"));
        wait_until("the VM has failed", || {
            handle.result().is_some_and(|result| result.is_err())
        });
    });
    let blocked = codes(guest.save(&files));
    assert_eq!(blocked[0], (Code::VmFailed, None));
    wait_until("the VM waits", || guest.handle.state() == VmState::Failed);
    assert!(guest.handle.end());
    let result = guest.result.recv_timeout(TIMEOUT).unwrap();
    assert!(matches!(result, Err(MachineError::Failed(_))));
}

#[test]
fn the_end_of_the_vm_cancels_a_save_until_it_has_succeeded() {
    let files = Files::new();
    for point in STEPS.into_iter().chain([Point::PauseWanted, Point::Saved]) {
        let guest = Guest::new();
        let handle = guest.handle.clone();
        // The end is more important than a reset.
        hook::set(point, move || {
            handle.reset().unwrap();
            assert!(handle.end());
        });
        match guest.save(&files) {
            Ok(saved) => {
                assert_eq!(point, Point::Saved);
                files.check(&saved);
            }
            Err(error) => {
                let is_ended = matches!(error, SaveError::Operation(OperationError::Ended));
                assert!(is_ended, "{point:?}: {error:?}");
                assert_ne!(point, Point::Saved);
            }
        }
        assert_requested(&guest.result);
        assert_eq!(guest.handle.state(), VmState::Ended);
    }
}

/// The same as with the function that the caller of the save has.
#[test]
fn a_cancellation_of_all_operations_ends_a_save() {
    let files = Files::new();
    // The guest runs after each of these, and whoever cancels the save has to know that.
    for point in STEPS.into_iter().chain([Point::PauseWanted, Point::Paused]) {
        let guest = Guest::new();
        let handle = guest.handle.clone();
        hook::set(point, move || assert!(!handle.cancel_operations()));
        let error = guest.save(&files).unwrap_err();
        assert!(matches!(error, SaveError::Canceled), "{point:?}: {error:?}");
        guest.assert_works();
        guest.end();
    }
    // After this, it stays paused.
    let guest = Guest::new();
    let handle = guest.handle.clone();
    hook::set(Point::Saved, move || assert!(handle.cancel_operations()));
    files.check(&guest.save(&files).unwrap());
    guest.assert_stands_still();
    guest.end();
    // The save has not paused this one.
    let guest = Guest::new();
    guest.handle.pause(TIMEOUT).unwrap();
    let handle = guest.handle.clone();
    hook::set(Point::Written, move || assert!(handle.cancel_operations()));
    let error = guest.save(&files).unwrap_err();
    assert!(matches!(error, SaveError::Canceled), "{error:?}");
    assert_eq!(guest.handle.state(), VmState::Paused);
    guest.end();
}

/// Whoever decides that the save is over learns whether its files are complete, at any moment.
#[test]
fn a_save_that_is_closed_has_either_succeeded_or_changes_nothing() {
    for point in [Point::Written, Point::Saved] {
        let guest = Guest::new();
        let files = Files::new();
        let earlier = guest.save(&files).unwrap().moment;
        guest.handle.resume(TIMEOUT).unwrap();
        let progress = Arc::new(Progress::default());
        let (other, closed) = (Arc::clone(&progress), Arc::new(OnceLock::new()));
        let to_set = Arc::clone(&closed);
        hook::set(point, move || {
            to_set.set(other.close().map(|s| s.moment)).unwrap();
        });
        let result = (guest.handle).save_with_progress(&files.borrow(), TIMEOUT, &never, &progress);
        let closed = *closed.get().unwrap();
        match result {
            Ok(saved) => {
                assert_eq!((point, closed), (Point::Saved, Some(saved.moment)));
                assert_ne!(saved.moment, earlier);
                guest.assert_stands_still();
            }
            Err(_) => {
                assert_eq!((point, closed), (Point::Written, None));
                guest.assert_works();
            }
        }
        guest.end();
    }
}

/// The devices can change until the save has stopped everything. Then the last names count.
#[test]
fn a_save_reads_the_names_when_no_device_can_change_any_more() {
    let slot = PciSlot::from(2);
    // At which point the slot gets another device, and whether the save fails then.
    for (point, fails, expected) in [
        (Point::PauseWanted, false, 3),
        (Point::WaitsForChanges, false, 3),
        (Point::VcpusPaused, false, 2),
        (Point::Written, false, 2),
        // It has not come to the second look.
        (Point::PauseWanted, true, 2),
    ] {
        let guest = Guest::new();
        let names = DeviceNames::default();
        names.add(slot, "disks/early");
        let progress = Progress::new(names.clone());
        assert_eq!(progress.names()[0].1.number, 1);
        // Before the operation has begun.
        names.add(slot, "disks/disk0");
        let handle = guest.handle.clone();
        hook::set(point, move || {
            names.add(slot, "disks/disk0");
            if fails {
                handle.cancel_operations();
            }
        });
        let files = Files::new();
        let files = files.borrow();
        let result = (guest.handle).save_with_progress(&files, TIMEOUT, &never, &progress);
        assert_eq!(result.is_err(), fails, "{point:?}");
        let found = progress.names();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].1.number, expected, "{point:?}, {fails}");
        guest.end();
    }
}

/// The reason is about the device that is there after the pause.
#[test]
fn a_reason_that_begins_during_a_save_has_the_name_of_its_device() {
    let guest = Guest::new();
    let slot = PciSlot::from(5);
    let names = DeviceNames::default();
    names.add(slot, "disks/disk0");
    let progress = Progress::new(names.clone());
    let wishes = Arc::clone(&guest.wishes);
    hook::set(Point::Paused, move || {
        names.add(slot, "nics/nic0");
        wishes.has_no_state.store(true, SeqCst);
    });
    let files = Files::new();
    let files = files.borrow();
    let result = (guest.handle).save_with_progress(&files, TIMEOUT, &never, &progress);
    assert_eq!(codes(result), [(Code::DeviceStateNotSaveable, Some(slot))]);
    assert_eq!(progress.names()[0].1.id, "nics/nic0");
    guest.end();
}

/// The next VM is only paused because of the save.
#[test]
fn a_cancellation_after_a_reset_during_a_save_knows_that_the_guest_runs() {
    let guest = Guest::new();
    let handle = guest.handle.clone();
    hook::set(Point::VcpusRead, move || {
        handle.reset().unwrap();
        assert!(!handle.cancel_operations());
    });
    let error = guest.save(&Files::new()).unwrap_err();
    assert!(matches!(error, SaveError::Reset), "{error:?}");
    guest.assert_works();
    guest.end();
}

/// The disk can change from then on, so the VM does not stay paused.
#[test]
fn a_resume_is_not_canceled_after_the_devices_of_a_saved_vm_have_continued() {
    let guest = Guest::new();
    guest.save(&Files::new()).unwrap();
    let act = |handle: &MachineHandle| assert!(!handle.cancel_operations());
    *guest.wishes.on_resume.lock().unwrap() = Some(Box::new(act));
    guest.handle.resume(TIMEOUT).unwrap();
    assert!(guest.wishes.on_resume.lock().unwrap().is_none());
    guest.assert_works();
    guest.end();

    // Before that, the guest and the devices do not move.
    let guest = Guest::new();
    guest.save(&Files::new()).unwrap();
    assert!(guest.handle.cancel_operations());
    let error = guest.handle.resume(TIMEOUT);
    assert_eq!(error, Err(OperationError::Canceled));
    assert_eq!(guest.wishes.resumes.load(SeqCst), 0);
    guest.assert_stands_still();
    guest.end();
}

/// The same if there is another VM before the vCPUs run, and it comes too late.
#[test]
fn the_next_vm_runs_after_the_devices_of_a_saved_one_have_continued() {
    for is_canceled in [false, true] {
        let guest = Guest::new();
        guest.save(&Files::new()).unwrap();
        guest.events();
        let act = move |handle: &MachineHandle| {
            handle.reset().unwrap();
            assert!(!is_canceled || !handle.cancel_operations());
        };
        *guest.wishes.on_resume.lock().unwrap() = Some(Box::new(act));
        let creation = guest.choice.creation.lock().unwrap();
        let error = guest.handle.resume(Duration::from_millis(1));
        let late = Err(OperationError::ResumedLate(vec![0, 1, 2, 3]));
        assert_eq!(error, late);
        assert_eq!(guest.handle.state(), VmState::Running);
        drop(creation);
        guest.assert_works();
        let events = guest.events();
        assert!(!Guest::follow(true, &events), "{events:?}");
        guest.end();
    }
}

/// The same if the next VM cannot even be created. The one after it is not paused.
#[test]
fn a_reset_after_a_failure_does_not_pause_a_vm_whose_devices_have_continued() {
    let fails = Arc::new(AtomicBool::new(false));
    let for_devices = Arc::clone(&fails);
    let guest = Guest::with(|machine| {
        machine.failure_timeout = Duration::MAX;
        let add = &mut machine.plan.add_devices;
        let mut others = std::mem::replace(add, Box::new(|_, _, _| Ok(())));
        *add = Box::new(move |vm, root, editor| {
            if for_devices.swap(false, SeqCst) {
                return Err("a part of the test".into());
            }
            others(vm, root, editor)
        });
    });
    guest.save(&Files::new()).unwrap();
    guest.events();
    let act = move |handle: &MachineHandle| {
        fails.store(true, SeqCst);
        handle.reset().unwrap();
    };
    *guest.wishes.on_resume.lock().unwrap() = Some(Box::new(act));
    // "Ended" would mean that nothing was changed.
    let interrupted = Err(OperationError::ResumeInterrupted);
    assert_eq!(guest.handle.resume(TIMEOUT), interrupted);
    assert_eq!(guest.handle.state(), VmState::Failed);
    guest.handle.reset().unwrap();
    guest.assert_works();
    let events = guest.events();
    assert!(!Guest::follow(true, &events), "{events:?}");
    guest.end();
}

/// Its devices have continued, so whoever waits for the next VM must learn that there is none, also if
/// the machine has no result yet.
#[test]
fn a_slow_receiver_of_events_does_not_hide_that_a_saved_vm_was_interrupted() {
    let wishes = Arc::<Wishes>::default();
    let for_devices = Arc::clone(&wishes);
    let create = move |vm: &Vm| Scribe::new(vm, &for_devices) as _;
    let (mut config, _, _) = busy_config(&Choice::new(false), create);
    let is_reported = Arc::new(AtomicBool::new(false));
    let for_event = Arc::clone(&is_reported);
    let (go, wait) = mpsc::channel::<()>();
    config.on_event = Box::new(move |_, event| {
        if event == (Event::IoNotFinished { slot: 5.into() }) {
            for_event.store(true, SeqCst);
            let _ = wait.recv();
        }
    });
    let mut machine = Machine::new(Host::open().unwrap(), config).unwrap();
    machine.leave_timeout = Duration::from_millis(1);
    let handle = machine.handle();
    let _ = wishes.machine.set(handle.clone());
    let result = run(machine);
    wait_until("the machine runs", || handle.has_started());
    handle
        .save(&Files::new().borrow(), TIMEOUT, &never)
        .unwrap();
    wishes.keeps_io.store(true, SeqCst);
    let act = |handle: &MachineHandle| {
        handle.reset().unwrap();
    };
    *wishes.on_resume.lock().unwrap() = Some(Box::new(act));
    let is_over = || is_reported.load(SeqCst);
    let limit = Limit::new(TIMEOUT).unless(&is_over);
    let mut operation = Operation::begin(&handle.0, Action::Resume).unwrap();
    let resumed = operation.resume(PauseReasons::OPERATOR, &limit);
    assert!(is_over(), "{resumed:?}");
    assert_eq!(resumed, Err(OperationError::ResumeInterrupted));
    assert_eq!(handle.result(), None);
    drop(operation);
    drop(go);
    let error = result.recv_timeout(TIMEOUT).unwrap().unwrap_err();
    assert!(error.to_string().contains("PCI slots [5]"), "{error}");
}

/// The VM does not go on, but its disk can have changed.
#[test]
fn whoever_resumes_a_saved_vm_learns_that_its_devices_have_continued_before_the_end() {
    let guest = Guest::new();
    guest.save(&Files::new()).unwrap();
    let act = |handle: &MachineHandle| assert!(handle.end());
    *guest.wishes.on_resume.lock().unwrap() = Some(Box::new(act));
    let interrupted = Err(OperationError::ResumeInterrupted);
    assert_eq!(guest.handle.resume(TIMEOUT), interrupted);
    assert_eq!(guest.wishes.resumes.load(SeqCst), 1);
    assert_requested(&guest.result);
}

/// The same if the guest has never run. The disk can still have changed, so the ownership record must
/// not say the same as before the VM.
#[test]
fn a_vm_whose_devices_have_continued_before_its_guest_has_run_has_continued() {
    let guest = Guest::start(|machine| machine.pause_at_start(), run);
    guest.save(&Files::new()).unwrap();
    assert!(!guest.handle.has_continued());
    let act = |handle: &MachineHandle| assert!(handle.end());
    *guest.wishes.on_resume.lock().unwrap() = Some(Box::new(act));
    let interrupted = Err(OperationError::ResumeInterrupted);
    assert_eq!(guest.handle.resume(TIMEOUT), interrupted);
    assert!(guest.handle.has_continued());
    assert_requested(&guest.result);
}

/// The operation belongs to the first call of [`Machine::run`]. As long as it is not over, nobody
/// can pause the VM of the second one, so the resume cannot end such a pause.
#[test]
fn a_resume_has_no_effect_on_a_machine_that_was_started_again() {
    let guest = Guest::with_run(
        // The devices of the last VM can take as long as they want.
        |machine| machine.leave_timeout = Duration::MAX,
        |mut machine| {
            let (sender, result) = mpsc::channel();
            thread::spawn(move || {
                for _ in 0..2 {
                    let _ = sender.send(machine.run());
                }
            });
            result
        },
    );
    guest.save(&Files::new()).unwrap();
    guest.events();
    let act = |handle: &MachineHandle| {
        assert!(handle.end());
        wait_until("it is started again", || {
            let state = handle.0.lock();
            state.runs == 2 && matches!(state.phase, Phase::Starting)
        });
        assert_eq!(handle.pause(TIMEOUT), Err(OperationError::Busy));
        assert_eq!(handle.0.lock().hold, Hold::No);
    };
    *guest.wishes.on_resume.lock().unwrap() = Some(Box::new(act));
    let interrupted = Err(OperationError::ResumeInterrupted);
    assert_eq!(guest.handle.resume(TIMEOUT), interrupted);
    assert_requested(&guest.result);
    guest.assert_works();
    let events = guest.events();
    let started = |e: &&Event| matches!(e, Event::Started { paused: false, .. });
    assert_eq!(events.iter().filter(started).count(), 1, "{events:?}");
    guest.handle.pause(TIMEOUT).unwrap();
    assert_eq!(guest.handle.state(), VmState::Paused);
    guest.end();
}

/// Whoever relies on the data of a save must notice everything that the VM has done since then, also
/// if it is paused again. It must not matter how that began or ended.
#[test]
fn a_vm_knows_whether_it_has_continued_since_a_save() {
    let guest = Guest::new();
    let handle = &guest.handle;
    let files = Files::new();
    let first = guest.save(&files).unwrap().moment;
    assert_eq!(first.boot, 0);
    // None of these lets it continue.
    assert_eq!(guest.save(&files).unwrap().moment, first);
    handle.press_power_button().unwrap();
    assert!(handle.is_unchanged_since(first));

    handle.resume(TIMEOUT).unwrap();
    assert!(!handle.is_unchanged_since(first));
    handle.pause(TIMEOUT).unwrap();
    assert!(!handle.is_unchanged_since(first));
    assert_eq!(handle.end_if_unchanged_since(first), Err(ChangedSinceSave));

    let third = guest.save(&files).unwrap().moment;
    assert!(handle.is_unchanged_since(third) && !handle.is_unchanged_since(first));
    assert_eq!(handle.end_if_unchanged_since(first), Err(ChangedSinceSave));
    // From the moment of the request.
    assert_eq!(handle.reset(), Ok(1));
    assert!(!handle.is_unchanged_since(third));
    assert_eq!(handle.end_if_unchanged_since(third), Err(ChangedSinceSave));
    let fourth = guest.save(&files).unwrap().moment;
    assert_eq!(fourth.boot, 1);
    assert!(!handle.is_unchanged_since(third));
    assert_eq!(handle.state(), VmState::Paused);

    assert_eq!(handle.end_if_unchanged_since(fourth), Ok(true));
    let is_unchanged = |moment| guest.handle.is_unchanged_since(moment);
    assert!(is_unchanged(fourth) && !is_unchanged(third));
    assert_requested(&guest.result);
    // It has never continued.
    wait_until("the end", || guest.handle.state() == VmState::Ended);
    assert!(is_unchanged(fourth) && !is_unchanged(third));
    assert_eq!(guest.handle.end_if_unchanged_since(fourth), Ok(false));
    assert_eq!(guest.wishes.resumes.load(SeqCst), 1);
}

/// The next guest can also end without anybody who asks for that. This must not look like the end of
/// the saved VM.
#[test]
fn a_machine_that_was_started_again_is_not_the_saved_vm() {
    let guest = Guest::with_run(
        |_| {},
        |mut machine| {
            let (sender, result) = mpsc::channel();
            thread::spawn(move || {
                for _ in 0..2 {
                    let _ = sender.send(machine.run());
                }
            });
            result
        },
    );
    let moment = guest.save(&Files::new()).unwrap().moment;
    assert_eq!(guest.handle.end_if_unchanged_since(moment), Ok(true));
    assert_requested(&guest.result);
    guest.assert_works();
    assert!(!guest.handle.is_unchanged_since(moment));
    *guest.choice.random.lock().unwrap() = Box::new(|| panic!("a part of the test"));
    let result = guest.result.recv_timeout(TIMEOUT).unwrap();
    assert!(matches!(result, Err(MachineError::Failed(_))));
    assert_eq!(guest.handle.state(), VmState::Ended);
    assert!(!guest.handle.is_unchanged_since(moment));
}

/// A new VM Generation ID changes the RAM of a paused VM. The next save has it.
#[test]
fn a_new_generation_id_is_a_change_since_the_save() {
    let guest = Guest::new();
    let files = Files::new();
    let first = guest.save(&files).unwrap().moment;
    let id = GenerationId::from_bytes([7; 16]);
    guest.handle.change_generation_id(id).unwrap();
    assert!(!guest.handle.is_unchanged_since(first));
    assert_eq!(
        guest.handle.end_if_unchanged_since(first),
        Err(ChangedSinceSave)
    );
    let second = guest.save(&files).unwrap().moment;
    assert!(guest.handle.is_unchanged_since(second) && !guest.handle.is_unchanged_since(first));
    // No later save has the same number.
    guest.handle.resume(TIMEOUT).unwrap();
    let third = guest.save(&files).unwrap().moment;
    assert!(guest.handle.is_unchanged_since(third) && !guest.handle.is_unchanged_since(second));
    guest.end();
}

/// A signal can cancel a resume. The guest and the devices have then done nothing.
#[test]
fn a_resume_that_is_canceled_before_it_begins_changes_nothing() {
    let guest = Guest::new();
    let moment = guest.save(&Files::new()).unwrap().moment;
    let handle = guest.handle.clone();
    hook::set(Point::ResumeWanted, move || {
        assert!(handle.cancel_operations());
    });
    let error = guest.handle.resume(TIMEOUT);
    assert_eq!(error, Err(OperationError::Canceled));
    assert_eq!(guest.wishes.resumes.load(SeqCst), 0);
    assert!(guest.handle.is_unchanged_since(moment));
    assert_eq!(guest.handle.end_if_unchanged_since(moment), Ok(true));
    assert_requested(&guest.result);
}

/// A resume and the end at the same time: the VM either ends as it was saved, or is not ended.
#[test]
fn a_vm_that_is_resumed_at_the_same_time_is_not_ended_or_never_continues() {
    let guest = Guest::new();
    let moment = guest.save(&Files::new()).unwrap().moment;
    let act = move |handle: &MachineHandle| {
        assert!(!handle.is_unchanged_since(moment));
        assert_eq!(handle.end_if_unchanged_since(moment), Err(ChangedSinceSave));
    };
    *guest.wishes.on_resume.lock().unwrap() = Some(Box::new(act));
    guest.handle.resume(TIMEOUT).unwrap();
    guest.assert_works();

    let moment = guest.save(&Files::new()).unwrap().moment;
    let handle = guest.handle.clone();
    hook::set(Point::ResumeWanted, move || {
        assert_eq!(handle.end_if_unchanged_since(moment), Ok(true));
    });
    let error = guest.handle.resume(TIMEOUT);
    assert_eq!(error, Err(OperationError::Ended));
    assert_requested(&guest.result);
    assert!(guest.handle.is_unchanged_since(moment));
    assert_eq!(guest.wishes.resumes.load(SeqCst), 1);
}

/// The disk of a saved VM can already be used elsewhere.
#[test]
fn the_devices_of_a_saved_vm_do_not_continue_when_it_ends() {
    for is_reset in [false, true] {
        let guest = Guest::new();
        let files = Files::new();
        guest.save(&files).unwrap();
        if is_reset {
            guest.handle.reset().unwrap();
            guest.handle.resume(TIMEOUT).unwrap();
            guest.assert_works();
            // The devices of the last VM did not continue, and the next one was not stopped.
            assert_eq!(guest.wishes.resumes.load(SeqCst), 0);
            guest.save(&files).unwrap();
        }
        // Usually nothing is left that could continue. But if a vCPU does not end in time, it still
        // has the devices.
        let root = match &guest.handle.0.lock().phase {
            Phase::Running { source, .. } => source.devices.root().unwrap(),
            _ => panic!("there is no VM"),
        };
        assert!(root.is_some());
        let wishes = Arc::clone(&guest.wishes);
        guest.end();
        assert_eq!(wishes.resumes.load(SeqCst), 0);
    }
}

/// The guest cannot run away from a save.
#[test]
fn a_reset_by_the_guest_does_not_cancel_a_save() {
    let mut config = config(&image_with(super::pause::resets()), b"");
    config.ram_allocation = RamAllocation::OnDemand;
    let machine = Machine::new(Host::open().unwrap(), config).unwrap();
    let handle = machine.handle();
    let result = run(machine);
    // From now on, each reset is delayed, and there is no VM nearly all the time.
    wait_until("the limit is reached", || {
        handle.delay_statistics().count > 0
    });
    let files = Files::new();
    for _ in 0..3 {
        let saved = handle.save(&files.borrow(), TIMEOUT, &never).unwrap();
        files.check(&saved);
        let resets = handle.reset_statistics().count;
        handle.resume(TIMEOUT).unwrap();
        wait_until("the guest resets the VM", || {
            handle.reset_statistics().count > resets
        });
    }
    assert!(handle.end());
    assert_requested(&result);
}

/// The reset comes while the save waits for the vCPUs.
#[test]
fn a_save_takes_the_next_vm_if_the_guest_resets_itself() {
    let guest = Guest::new();
    let (choice, handle) = (Arc::clone(&guest.choice), guest.handle.clone());
    hook::set(Point::PauseWanted, move || {
        *choice.random.lock().unwrap() = Box::new(|| 0);
        *choice.next_reset.lock().unwrap() = Some(Instant::now());
        wait_until("the guest resets the VM", || {
            handle.reset_statistics().count == 1
        });
    });
    let files = Files::new();
    let saved = guest.save(&files).unwrap();
    let (_, ram) = files.check(&saved);
    let mut counts = [1; 16];
    ram.read(super::pause::COUNTERS, &mut counts).unwrap();
    assert_eq!(counts, [0; 16]);
    assert_eq!(guest.handle.reset_statistics().count, 1);
    *guest.choice.next_reset.lock().unwrap() = None;
    guest.handle.resume(TIMEOUT).unwrap();
    guest.assert_works();
    guest.end();
}

#[test]
fn only_the_end_and_a_reset_are_possible_during_a_save() {
    let guest = Guest::new();
    let files = Files::new();
    let seen = Rc::new(Cell::new(0));
    for (count, point) in (1..).zip(STEPS) {
        let (handle, for_hook) = (guest.handle.clone(), Rc::clone(&seen));
        hook::set(point, move || {
            assert_eq!(handle.state(), VmState::Paused);
            let files = Files::new();
            let blocked = codes(handle.save(&files.borrow(), TIMEOUT, &never));
            assert_eq!(blocked, [(Code::Busy, None)]);
            assert!(is_busy(&handle));
            assert_eq!(handle.pause(TIMEOUT), Err(OperationError::Busy));
            assert_eq!(handle.resume(TIMEOUT), Err(OperationError::Busy));
            let refused = PowerButtonError::Saving;
            assert_eq!(handle.press_power_button(), Err(refused));
            assert_eq!(handle.ask_to_turn_off(), Err(refused));
            for_hook.set(count);
        });
        let saved = guest.save(&files).unwrap();
        assert_eq!(seen.get(), count);
        files.check(&saved);
        // All of that is over at once.
        assert!(!is_busy(&guest.handle));
        assert_eq!(guest.handle.press_power_button(), Ok(()));
        guest.handle.resume(TIMEOUT).unwrap();
        guest.assert_works();
    }
    guest.end();
}

#[test]
fn a_vm_with_a_reason_against_a_save_does_not_stop() {
    let guest = Guest::new();
    let files = Files::new();
    guest.events();
    guest.wishes.has_no_state.store(true, SeqCst);
    let device = (Code::DeviceStateNotSaveable, Some(5.into()));
    assert_eq!(codes(guest.save(&files)), [device]);
    if let Phase::Running { source, .. } = &guest.handle.0.lock().phase {
        source.vm.pretend_tsc_frequency(None);
    }
    let blocked = codes(guest.save(&files));
    assert_eq!(blocked, [(Code::TscFrequencyUnknown, None), device]);
    assert_eq!(guest.events(), []);
    guest.assert_works();
    // The next VM has both again.
    guest.wishes.has_no_state.store(false, SeqCst);
    guest.handle.reset().unwrap();
    wait_until("the VM is reset", || {
        let state = guest.handle.0.lock();
        state.statistics.count == 1 && state.announced_vcpus().is_some()
    });
    guest.save(&files).unwrap();
    let handle = guest.handle.clone();
    guest.end();
    // There is nothing to save, so there are no reasons either.
    let error = handle.save(&files.borrow(), TIMEOUT, &never).unwrap_err();
    let expected = OperationError::NotAllowed(VmState::Ended);
    assert!(
        matches!(&error, SaveError::Operation(e) if *e == expected),
        "{error:?}"
    );
}

/// The look at the reasons before the pause does not see them.
#[test]
fn a_reason_that_begins_during_a_save_is_told() {
    let guest = Guest::new();
    let files = Files::new();
    let device = |code| (code, Some(PciSlot::from(5)));
    // A reset during the pause brings another VM. Here, only its device changes.
    let wishes = Arc::clone(&guest.wishes);
    hook::set(Point::Paused, move || {
        wishes.has_no_state.store(true, SeqCst)
    });
    let blocked = codes(guest.save(&files));
    assert_eq!(blocked, [device(Code::DeviceStateNotSaveable)]);
    guest.assert_works();
    // Its devices were not even stopped.
    assert_eq!(guest.wishes.resumes.load(SeqCst), 0);
    guest.wishes.has_no_state.store(false, SeqCst);

    // I/O can fail until the devices have stopped.
    let wishes = Arc::clone(&guest.wishes);
    hook::set(Point::ClocksRead, move || {
        wishes.has_failed_io.store(true, SeqCst)
    });
    let blocked = codes(guest.save(&files));
    assert_eq!(blocked, [device(Code::FailedIoHeld)]);
    guest.assert_works();
    assert_eq!(files.state.metadata().unwrap().len(), 0);
    guest.wishes.has_failed_io.store(false, SeqCst);
    guest.save(&files).unwrap();
    guest.end();
}

/// The reason that the save finds meanwhile says less than what the operator has done.
#[test]
fn the_end_and_a_reset_come_before_a_reason_that_begins_with_them() {
    let guest = Guest::new();
    let files = Files::new();
    for ends in [false, true] {
        let (wishes, handle) = (Arc::clone(&guest.wishes), guest.handle.clone());
        hook::set(Point::DevicesStopped, move || {
            wishes.has_failed_io.store(true, SeqCst);
            if ends {
                handle.end();
            } else {
                handle.reset().unwrap();
            }
        });
        let error = guest.save(&files).unwrap_err();
        guest.wishes.has_failed_io.store(false, SeqCst);
        if ends {
            let has_ended = matches!(error, SaveError::Operation(OperationError::Ended));
            assert!(has_ended, "{error:?}");
        } else {
            assert!(matches!(error, SaveError::Reset), "{error:?}");
            wait_until("the next VM exists", || {
                guest.handle.0.lock().announced_vcpus().is_some()
            });
            guest.assert_works();
        }
    }
    assert_requested(&guest.result);
}

/// Writing the RAM takes most of the time. The end must not wait for the rest of it.
#[test]
fn the_end_and_a_reset_stop_the_writing_of_the_ram() {
    for ends in [false, true] {
        let guest = Guest::new();
        // Otherwise most of the RAM would be a hole, for which nobody asks anything.
        let ram = guest.memory();
        for (range, _) in ram.file().1 {
            let mut address = range.start().max(16 << 20);
            while address + 4096 <= range.end() {
                ram.write(address, &[0x5a]).unwrap();
                address += 4096;
            }
        }
        drop(ram);
        let files = Files::new();
        let begins = Rc::new(Cell::new(false));
        let for_hook = Rc::clone(&begins);
        hook::set(Point::DevicesRead, move || for_hook.set(true));
        let asked = Cell::new(0);
        let handle = guest.handle.clone();
        let canceled = || {
            if begins.get() {
                asked.set(asked.get() + 1);
                // The first question comes before the state is written.
                if asked.get() == 10 {
                    if ends {
                        assert!(handle.end());
                    } else {
                        handle.reset().unwrap();
                    }
                }
            }
            false
        };
        let result = guest.handle.save(&files.borrow(), TIMEOUT, &canceled);
        match result {
            Err(SaveError::Operation(OperationError::Ended)) if ends => {}
            Err(SaveError::Reset) if !ends => {}
            result => panic!("{result:?}"),
        }
        // No other part was written.
        assert_eq!(asked.get(), 10);
        let len = files.ram.metadata().unwrap().len();
        assert_eq!(len >> 20, 66);
        if ends {
            assert_requested(&guest.result);
        } else {
            guest.assert_works();
            guest.end();
        }
    }
}

/// The disk can need any time for the last data. The next VM waits for that, and the operator
/// learns why.
#[test]
fn the_next_vm_waits_until_a_canceled_save_has_let_the_last_one_go() {
    // The thread of the device also has the RAM for a moment.
    const LIMIT: Duration = Duration::from_millis(500);
    for ends in [false, true] {
        let guest = Guest::with(|machine| machine.leave_timeout = LIMIT);
        guest.events();
        let files = Files::new();
        let reported = Rc::new(Cell::new(false));
        let (for_hook, handle) = (Rc::clone(&reported), guest.handle.clone());
        // As if the file system did not answer at this moment.
        let (sender, events) = mpsc::channel();
        let forward = {
            let (stop, is_stopped) = mpsc::channel::<()>();
            let events = guest.events;
            let thread = thread::spawn(move || {
                while is_stopped.try_recv() == Err(mpsc::TryRecvError::Empty) {
                    if let Ok(event) = events.recv_timeout(Duration::from_millis(1)) {
                        let _ = sender.send(event);
                    }
                }
            });
            (stop, thread)
        };
        hook::set(Point::DevicesRead, move || {
            handle.reset().unwrap();
            let start = Instant::now();
            loop {
                assert!(start.elapsed() < TIMEOUT);
                match events.recv_timeout(TIMEOUT).unwrap() {
                    Event::SaveNotFinished => break,
                    Event::Reset(_) | Event::Started { .. } => panic!("the next VM is there"),
                    _ => {}
                }
            }
            // Another one of these times has no effect.
            thread::sleep(LIMIT * 3 / 2);
            assert!(matches!(handle.0.lock().phase, Phase::Starting));
            assert!(!events.try_iter().any(|e| e == Event::SaveNotFinished));
            if ends {
                assert!(handle.end());
                wait_until("the machine ends", || handle.state() == VmState::Ended);
            }
            for_hook.set(true);
        });
        let result = guest.handle.save(&files.borrow(), TIMEOUT, &never);
        assert!(reported.get());
        match result {
            Err(SaveError::Operation(OperationError::Ended)) if ends => {}
            Err(SaveError::Reset) if !ends => {
                wait_until("the VM is reset", || {
                    let state = guest.handle.0.lock();
                    state.statistics.count == 1 && state.announced_vcpus().is_some()
                });
                assert!(guest.handle.end());
            }
            result => panic!("{result:?}"),
        }
        assert_requested(&guest.result);
        forward.0.send(()).unwrap();
        forward.1.join().unwrap();
    }
}
