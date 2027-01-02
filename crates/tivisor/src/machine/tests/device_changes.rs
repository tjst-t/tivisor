//! Changes of the devices behind root ports together with everything that stops the devices, lets them
//! continue, or ends the VM (6.1 in `07-hotplug.md`).

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::fs::File;
use std::os::fd::BorrowedFd;
use std::rc::Rc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering::SeqCst};
use std::sync::mpsc::{Receiver, TryRecvError};

use super::hook::{self, Point};
use super::pause::{Ram, busy_machine_with, vm_is_paused, wait_until};
use super::restore::{Text, letters_config};
use super::save::{Files, Guest, STEPS, TIMEOUT, never};
use super::*;
use crate::blockers::{Blocker, Code};
use crate::bus::{ConfigChange, Device as _};
use crate::clock::GuestTime;
use crate::config_space::{Bar, BarKind, ConfigSpace, Decoding, ExpressKind, Identity};
use crate::devices::NotStopped;
use crate::host_work::WaitCause;
use crate::hotplug::{
    End as ChangeEnd, FlushFailure, LeftOpen, LostWrites, NotChanged, NotMade, OpenFile, Ports,
    Wanted,
};
use crate::memory::GuestMemory;
use crate::pci::{
    DeviceNotRestored, DeviceNotSaved, DeviceState, FailureReporter, IoCompletion, Mmconfig,
    NotDetachable, PciFunction, Saveable, SlowOperations, StopCompletion,
};
use crate::save::{SaveError, SaveFiles, Saved};
use crate::saved::{DeviceKind, SavedState};
use crate::virtqueue::Random;
use crate::vmgenid::OnRestore;

/// Both have a device from the start of each VM.
const PORTS: [u8; 2] = [6, 7];
/// Where the devices write, one page for each port.
const PLACES: u64 = 0x10_0000;
/// Any open file.
// SAFETY: nobody closes it before the end of the process.
const STDERR: BorrowedFd<'static> = unsafe { BorrowedFd::borrow_raw(2) };
/// How long to watch something that must not happen.
const WATCH: Duration = Duration::from_millis(5);

/// What a device may do now.
#[derive(Default)]
struct Work {
    is_stopped: bool,
    has_ended: bool,
    detaching: Detaching,
}

/// How far the host has got its file back.
#[derive(Default, Clone, Copy, PartialEq)]
enum Detaching {
    #[default]
    No,
    /// The device stops for it.
    Begun,
    Done(Instant),
}

impl Work {
    fn may_run(&self) -> bool {
        !self.is_stopped && !self.has_ended && self.detaching != Detaching::Begun
    }
}

/// What a test wants from all of these devices, and what must never happen.
#[derive(Default)]
pub(super) struct Wishes {
    /// The I/O of a device that is removed or detached stays here.
    keeps_io: AtomicBool,
    io: Mutex<Vec<IoCompletion>>,
    /// The I/O of a removed device ends a little later, for the numbers that this gives.
    delays_io: Mutex<Option<Random>>,
    /// The device is gone when somebody stops it.
    vanishes: AtomicBool,
    /// Nothing may stop the devices while a change is in progress.
    must_not_stop: AtomicBool,
    mistakes: Mutex<Vec<&'static str>>,
    /// Devices that were stopped or told to continue although they had ended. That is right at the end
    /// of the VM, when they are still in the list, and a mistake if the device was removed. The reporter
    /// knows which of the two it was, at the latest when the change is over.
    after_end: Mutex<Vec<(FailureReporter, &'static str)>>,
    /// Somebody else still has the file of the device that was removed from this port.
    holds_file_of: AtomicU8,
    /// The last flush of a removed device fails.
    flush_fails: AtomicBool,
    /// Each removed device has lost this many writes.
    lost: AtomicU8,
    /// What happens just before a removed device is registered as removed.
    during_removal: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl Wishes {
    fn check(&self, is_right: bool, mistake: &'static str) {
        if !is_right {
            self.mistakes.lock().unwrap().push(mistake);
        }
    }

    /// The I/O of a device ends when the test wants it.
    fn finish_io(&self, io: IoCompletion) {
        if let Some(random) = &mut *self.delays_io.lock().unwrap() {
            let time = Duration::from_micros(random.within(0..2000));
            thread::spawn(move || {
                thread::sleep(time);
                io.complete();
            });
        } else if self.keeps_io.load(SeqCst) {
            self.io.lock().unwrap().push(io);
        } else {
            io.complete();
        }
    }

    fn check_end(&self, has_ended: bool, device: &Walker, mistake: &'static str) {
        if has_ended {
            let reporter = device.failures.get().expect("only connected devices end");
            let mut after_end = self.after_end.lock().unwrap();
            after_end.push((reporter.clone(), mistake));
        }
    }
}

/// A device behind a port. It writes to RAM all the time while it works.
pub(super) struct Walker {
    space: Mutex<ConfigSpace>,
    work: Arc<Mutex<Work>>,
    wishes: Arc<Wishes>,
    failures: OnceLock<FailureReporter>,
    /// The drop does not end before this is false.
    hangs: Option<Arc<AtomicBool>>,
    port: u8,
    /// As a real device: the next VM waits until this is gone.
    _memory: Option<Arc<GuestMemory>>,
}

fn place(port: u8) -> u64 {
    PLACES + u64::from(port) * 0x1000
}

impl Walker {
    pub(super) fn new(memory: &Arc<GuestMemory>, port: u8, wishes: &Arc<Wishes>) -> Arc<Self> {
        let mut walker = Self::without_ram(memory, port, wishes);
        walker._memory = Some(Arc::clone(memory));
        Arc::new(walker)
    }

    /// Does not keep the RAM.
    fn without_ram(memory: &Arc<GuestMemory>, port: u8, wishes: &Arc<Wishes>) -> Self {
        let mut space = ConfigSpace::new(&Identity {
            vendor: 0x1234,
            device: port.into(),
            ..Identity::default()
        });
        let kind = BarKind::Memory32;
        space.add_bar(0, Bar { kind, size: 0x1000 });
        space.make_express(ExpressKind::Endpoint);
        let work = Arc::<Mutex<Work>>::default();
        let (memory, for_thread) = (Arc::downgrade(memory), Arc::downgrade(&work));
        thread::spawn(move || {
            let mut count = 0u32;
            while let (Some(memory), Some(work)) = (memory.upgrade(), for_thread.upgrade()) {
                let work = work.lock().unwrap();
                if work.may_run() {
                    count = count.wrapping_add(1);
                    memory.write(place(port), &count.to_le_bytes()).unwrap();
                }
                drop(work);
                drop(memory);
                thread::sleep(Duration::from_micros(100));
            }
        });
        Self {
            space: Mutex::new(space),
            work,
            wishes: Arc::clone(wishes),
            failures: OnceLock::new(),
            hangs: None,
            port,
            _memory: None,
        }
    }
}

impl Drop for Walker {
    /// The thread can be just before a write, and nobody waits for it.
    fn drop(&mut self) {
        // Also after a failed test, which would end the whole process otherwise.
        let work = self.work.lock();
        work.unwrap_or_else(PoisonError::into_inner).has_ended = true;
        while self.hangs.as_ref().is_some_and(|hangs| hangs.load(SeqCst)) {
            thread::sleep(Duration::from_millis(1));
        }
    }
}

impl PciFunction for Walker {
    fn config_read(&self, offset: usize, data: &mut [u8]) {
        self.space.lock().unwrap().read(offset, data);
    }
    fn config_write(&self, offset: usize, data: &[u8]) -> Option<ConfigChange> {
        self.space.lock().unwrap().write(offset, data)
    }
    fn decoding(&self) -> Decoding {
        self.space.lock().unwrap().decoding()
    }
    fn connect(&self, failures: FailureReporter) {
        assert!(self.failures.set(failures).is_ok());
    }
    fn bus_master_disabled(&self, _: &mut SlowOperations, io: IoCompletion) {
        io.complete();
    }
    fn vm_ended(&self, _: &mut SlowOperations, work: IoCompletion) {
        let was_ended = std::mem::replace(&mut self.work.lock().unwrap().has_ended, true);
        self.wishes.check(!was_ended, "a device has ended twice");
        let act = self.wishes.during_removal.lock().unwrap().take();
        if let Some(act) = act {
            act();
        }
        self.wishes.finish_io(work);
    }
    fn begin_detach(&self, stopped: IoCompletion) -> Result<(), NotDetachable> {
        let mut work = self.work.lock().unwrap();
        let wishes = &self.wishes;
        wishes.check(!work.is_stopped, "a change has begun during a stop");
        wishes.check(!work.has_ended, "a removed device is detached");
        match work.detaching {
            Detaching::Done(_) => return Err(NotDetachable::NoFile),
            Detaching::Begun => wishes.check(false, "a device is detached twice"),
            Detaching::No => {}
        }
        work.detaching = Detaching::Begun;
        drop(work);
        self.wishes.finish_io(stopped);
        Ok(())
    }
    fn cancel_detach(&self, _: &mut SlowOperations) {
        let mut work = self.work.lock().unwrap();
        let is_right = work.detaching == Detaching::Begun && !work.has_ended;
        self.wishes.check(is_right, "it was too late to go on");
        work.detaching = Detaching::No;
    }
    fn detach(&self, _: &mut SlowOperations) -> Option<LeftOpen> {
        let mut work = self.work.lock().unwrap();
        let is_right = work.detaching == Detaching::Begun && !work.has_ended;
        self.wishes.check(is_right, "nobody wants the file");
        self.wishes
            .check(!work.is_stopped, "a device is detached during a stop");
        work.detaching = Detaching::No;
        drop(work);
        let left = self.left_open();
        self.work.lock().unwrap().detaching = Detaching::Done(Instant::now());
        left
    }
    fn detached_since(&self) -> Option<Instant> {
        match self.work.lock().unwrap().detaching {
            Detaching::Done(since) => Some(since),
            _ => None,
        }
    }
    fn stop(&self, stopped: StopCompletion) {
        let mut work = self.work.lock().unwrap();
        let wishes = &self.wishes;
        wishes.check(!work.is_stopped, "a device was stopped twice");
        wishes.check_end(work.has_ended, self, "a removed device was stopped");
        let is_detaching = work.detaching == Detaching::Begun;
        wishes.check(!is_detaching, "a device was stopped while it is detached");
        let may_stop = !wishes.must_not_stop.load(SeqCst);
        wishes.check(may_stop, "a device was stopped during a change");
        work.is_stopped = true;
        if wishes.vanishes.load(SeqCst) {
            drop(stopped);
        } else {
            stopped.complete();
        }
    }
    fn resume(&self, _: &mut SlowOperations) {
        let mut work = self.work.lock().unwrap();
        let wishes = &self.wishes;
        wishes.check(work.is_stopped, "a new device was told to continue");
        wishes.check_end(
            work.has_ended,
            self,
            "a removed device was told to continue",
        );
        work.is_stopped = false;
    }
    fn left_open(&self) -> Option<LeftOpen> {
        self.detached_since().is_none().then_some(())?;
        let mut delays = self.wishes.delays_io.lock().unwrap();
        let time = delays.as_mut().map_or(0, |random| random.within(0..500));
        Some(LeftOpen::new(WalkerFile {
            wishes: Arc::clone(&self.wishes),
            port: self.port,
            closes_at: Instant::now() + Duration::from_micros(time),
        }))
    }
    fn oldest_io(&self) -> Option<Instant> {
        None
    }
    fn saveable(&self) -> Option<&dyn Saveable> {
        Some(self)
    }
}

struct WalkerFile {
    wishes: Arc<Wishes>,
    port: u8,
    closes_at: Instant,
}

impl OpenFile for WalkerFile {
    fn to_flush(&self) -> Option<BorrowedFd<'_>> {
        // Nobody uses it.
        let fails = self.wishes.flush_fails.load(SeqCst);
        fails.then_some(STDERR)
    }
    fn flush(&mut self) -> Result<(), FlushFailure> {
        Err(FlushFailure {
            error: "no disk any more".into(),
            is_new: true,
        })
    }
    fn close(&mut self) -> bool {
        self.wishes.holds_file_of.load(SeqCst) != self.port && self.closes_at <= Instant::now()
    }
    fn leave_to_others(&mut self) {}
    fn lost(&self) -> LostWrites {
        LostWrites {
            failed: self.wishes.lost.load(SeqCst).into(),
            unknown: 0,
        }
    }
}

impl Saveable for Walker {
    fn config_space(&self) -> &Mutex<ConfigSpace> {
        &self.space
    }
    fn kind(&self) -> Option<DeviceKind> {
        Some(DeviceKind::VirtioRng)
    }
    fn state(&self) -> Result<DeviceState, DeviceNotSaved> {
        match self.work.lock().unwrap().is_stopped {
            true => Ok(DeviceState::Empty),
            false => Err(DeviceNotSaved::NotStopped),
        }
    }
    fn set_state(&self, _: &DeviceState) -> Result<(), DeviceNotRestored> {
        // It begins to work when the VM continues.
        self.work.lock().unwrap().is_stopped = true;
        Ok(())
    }
}

/// A walker that can tell the same as a disk with `--write-errors pause`.
struct WaitingDisk(FailureReporter);

impl WaitingDisk {
    fn fail(&self) {
        let failures = &self.0;
        failures.report_waiting_disk("no space".into(), WaitCause::NoSpace);
        failures.pause_for_disk();
    }

    fn pause_vm(&self, machine: &View) {
        self.fail();
        let handle = machine.handle();
        wait_until("the disk pauses the VM", || {
            handle.status().pause_reasons == PauseReasons::DISK_ERROR
                && vm_is_paused(&handle.0.lock())
        });
    }

    /// The operator lets it try again, and that succeeds.
    fn works(&self, machine: &View) {
        self.0.disk_tries_again();
        self.0.disk_works();
        let handle = machine.handle();
        handle
            .resume_from(PauseReasons::DISK_ERROR, TIMEOUT)
            .unwrap();
    }
}

/// What several threads need.
#[derive(Clone)]
struct View {
    handle: MachineHandle,
    ram: Ram,
    wishes: Arc<Wishes>,
}

struct TestMachine {
    view: View,
    guest: Guest,
    files: Files,
}

impl std::ops::Deref for TestMachine {
    type Target = View;

    fn deref(&self) -> &View {
        &self.view
    }
}

/// The program makes these VMs in different ways, but the operator can do the same with all of them.
#[derive(Debug, Clone, Copy)]
enum Beginning {
    New,
    Reset,
    Restored,
}

const BEGINNINGS: [Beginning; 3] = [Beginning::New, Beginning::Reset, Beginning::Restored];

type Results = Receiver<ChangeEnd>;

impl TestMachine {
    fn new() -> Self {
        Self::with_failure_timeout(Duration::ZERO)
    }

    fn with_failure_timeout(timeout: Duration) -> Self {
        Self::with(
            move |config| config.failure_timeout = timeout,
            super::pause::run,
        )
    }

    /// A VM that was made in this way, with the devices from its beginning.
    fn begun(way: Beginning, failure_timeout: Duration) -> Self {
        println!("{way:?}");
        let first = Self::with_failure_timeout(failure_timeout);
        match way {
            Beginning::New => first,
            Beginning::Reset => {
                first.handle().reset().unwrap();
                first.check(&PORTS);
                first
            }
            Beginning::Restored => {
                first.save().unwrap();
                let Self { view, guest, files } = first;
                guest.end();
                view.check_mistakes();
                let state = SavedState::read_from_file(&files.state).unwrap();
                let restore = |config| {
                    let saved = SavedVm {
                        state,
                        ram: &files.ram,
                        generation_id: OnRestore::New,
                        waits: false,
                        time: GuestTime::Saved,
                    };
                    Machine::restore(Host::open().unwrap(), config, saved, &|| false).unwrap()
                };
                let restored = Self::made_with(
                    move |config| config.failure_timeout = failure_timeout,
                    restore,
                    super::pause::run,
                );
                restored.check(&PORTS);
                restored
            }
        }
    }

    fn with(
        change: impl FnOnce(&mut Config),
        run: impl FnOnce(Machine) -> Receiver<Result<End, MachineError>>,
    ) -> Self {
        Self::made_with(change, Guest::new_machine, run)
    }

    fn made_with(
        change: impl FnOnce(&mut Config),
        make: impl FnOnce(Config) -> Machine,
        run: impl FnOnce(Machine) -> Receiver<Result<End, MachineError>>,
    ) -> Self {
        let wishes = Arc::<Wishes>::default();
        let for_devices = Arc::clone(&wishes);
        let guest = Guest::made_with(
            move |config| {
                change(config);
                let mut add =
                    std::mem::replace(&mut config.add_devices, Box::new(|_, _, _| Ok(())));
                config.add_devices = Box::new(move |vm, root, editor| {
                    add(vm, root, editor)?;
                    for port in PORTS {
                        let walker = Walker::new(&vm.ram(), port, &for_devices);
                        root.add_hotplug_port(port, vec![walker])?;
                    }
                    Ok(())
                });
            },
            make,
            run,
        );
        Self {
            view: View {
                handle: guest.handle.clone(),
                ram: Arc::clone(&guest.ram),
                wishes,
            },
            guest,
            files: Files::new(),
        }
    }

    /// The VM runs, has exactly the devices behind these ports, and they work.
    #[track_caller]
    fn check(&self, ports: &[u8]) {
        self.guest.assert_works();
        self.check_devices(ports);
    }

    fn save(&self) -> Result<Saved, SaveError> {
        self.guest.save(&self.files)
    }

    /// The saved list of the devices, their states and the VM agree. `ports` have a device.
    #[track_caller]
    fn check_files(&self, saved: &Saved, ports: &[u8]) {
        let (state, _) = self.files.check(saved);
        let listed = state.contents.configuration.devices.iter();
        let listed: Vec<_> = listed.map(|device| device.slot).collect();
        let with_state = state.contents.pci.functions.iter();
        // The host bridge is no device of the configuration.
        let with_state: Vec<_> = with_state.map(|f| f.slot).skip(1).collect();
        assert_eq!(listed, with_state);
        let behind = listed.iter().filter(|slot| slot.function().is_some());
        let behind: Vec<_> = behind.map(|slot| slot.device()).collect();
        assert_eq!(behind, ports);
    }

    fn end(self) {
        self.guest.end();
        self.view.check_mistakes();
    }

    /// The machine comes back when it has ended.
    fn with_machine() -> (Self, Receiver<Machine>) {
        let (sender, machines) = std::sync::mpsc::channel();
        let test = Self::with(
            |_| {},
            move |mut machine| {
                let (result, receiver) = std::sync::mpsc::channel();
                thread::spawn(move || {
                    let _ = result.send(machine.run());
                    let _ = sender.send(machine);
                });
                receiver
            },
        );
        (test, machines)
    }

    /// The errors of the disks since the last call.
    fn disk_errors(&self) -> Vec<(u8, String)> {
        let events = self.guest.events.try_iter();
        let errors = events.filter_map(|event| match event {
            Event::DiskError { slot, error } => Some((slot.device(), error)),
            _ => None,
        });
        errors.collect()
    }
}

impl View {
    fn handle(&self) -> &MachineHandle {
        &self.handle
    }

    fn memory(&self) -> Arc<GuestMemory> {
        self.ram.lock().unwrap().upgrade().expect("there is a VM")
    }

    fn walker(&self, port: u8) -> Wanted {
        Wanted::Add(vec![Walker::new(&self.memory(), port, &self.wishes)])
    }

    fn wanted(&self, port: u8, is_add: bool) -> Wanted {
        match is_add {
            true => self.walker(port),
            false => Wanted::Remove,
        }
    }

    fn boot(&self) -> u64 {
        self.handle().status().boot
    }

    fn request(&self, port: u8, is_add: bool) -> Results {
        self.ask(port, self.wanted(port, is_add))
    }

    fn ask(&self, port: u8, wanted: Wanted) -> Results {
        self.handle()
            .change_device(port, wanted, self.boot())
            .unwrap()
    }

    /// Makes the change now.
    fn change(&self, port: u8, is_add: bool) {
        check_made(self.request(port, is_add), is_add);
    }

    /// Replaces the device behind the port.
    fn add_disk(&self, port: u8) -> WaitingDisk {
        if self.devices().contains(&port) {
            self.change(port, false);
        }
        let walker = Walker::new(&self.memory(), port, &self.wishes);
        let failures = Arc::downgrade(&walker);
        let result = self
            .handle()
            .change_device(port, Wanted::Add(vec![walker]), self.boot());
        check_made(result.unwrap(), true);
        let walker = failures.upgrade().expect("it is in the list");
        WaitingDisk(walker.failures.get().cloned().unwrap())
    }

    /// The ports with a device. This never has a device itself: the last one that has it also drops it, and
    /// the drop of some of them waits for the test.
    fn devices(&self) -> Vec<u8> {
        let state = self.handle().0.lock();
        let Phase::Running { source, .. } = &state.phase else {
            return Vec::new();
        };
        let root = source.devices.root().unwrap().unwrap();
        // Whoever has the list keeps it, but the control thread waits for that.
        let list = root.list();
        let slots = list.functions().map(|(slot, _)| slot);
        let behind = slots.filter(|slot| slot.function().is_some());
        behind.map(|slot| slot.device()).collect()
    }

    fn functions(&self) -> Vec<(PciSlot, Arc<dyn PciFunction>)> {
        let state = self.handle().0.lock();
        let Phase::Running { source, .. } = &state.phase else {
            return Vec::new();
        };
        let root = source.devices.root().unwrap().unwrap();
        let list = root.list();
        let functions = list.functions().map(|(slot, f)| (slot, Arc::clone(f)));
        functions.collect()
    }

    /// Whether the guest still has a device without its file.
    fn has_detached(&self) -> bool {
        let functions = self.functions();
        functions.iter().any(|(_, f)| f.detached_since().is_some())
    }

    /// Waits until the control thread has done everything that it was asked for until now.
    fn wait_for_control(&self) {
        let vcpus = self.handle().0.lock().announced_vcpus().cloned();
        vcpus.unwrap().wait_for_control(None).unwrap();
    }

    fn count(&self, port: u8) -> u32 {
        let mut data = [0; 4];
        self.memory().read(place(port), &mut data).unwrap();
        u32::from_le_bytes(data)
    }

    #[track_caller]
    fn check_devices(&self, ports: &[u8]) {
        assert_eq!(self.devices(), ports);
        for port in PORTS {
            let before = self.count(port);
            if ports.contains(&port) {
                wait_until("the device works", || self.count(port) != before);
            }
        }
        let gone = PORTS.iter().filter(|port| !ports.contains(port));
        let before: Vec<_> = gone.clone().map(|port| self.count(*port)).collect();
        thread::sleep(WATCH);
        assert!(gone.map(|port| self.count(*port)).eq(before));
        self.check_mistakes();
        // The guest can have given a device back a moment ago.
        wait_until("the last change ends", || {
            let state = self.handle().0.lock();
            assert!(!state.changes.has_waiting());
            state.changes.running().count() == 0
        });
    }

    #[track_caller]
    fn check_mistakes(&self) {
        let mistakes = self.wishes.mistakes.lock().unwrap().clone();
        assert_eq!(mistakes, [""; 0]);
        // Without the lock, because the devices need it when this fails.
        let after_end = self.wishes.after_end.lock().unwrap().clone();
        let removed = after_end.iter().filter(|(device, _)| device.was_removed());
        let mistakes: Vec<_> = removed.map(|(_, mistake)| *mistake).collect();
        assert_eq!(mistakes, [""; 0]);
    }
}

#[track_caller]
pub(super) fn check_made(result: Results, is_add: bool) {
    match (result.recv_timeout(TIMEOUT).unwrap(), is_add) {
        (ChangeEnd::Added, true) => {}
        (ChangeEnd::Removed(_), false) => {}
        (end, _) => panic!("{end:?}"),
    }
}

#[track_caller]
fn check_given_back(result: &Results, is_add: bool, expected: NotMade) {
    match result.recv_timeout(TIMEOUT).unwrap() {
        ChangeEnd::NotMade(reason, wanted) => {
            assert_eq!(reason, expected);
            assert_eq!(matches!(wanted, Wanted::Add(_)), is_add);
        }
        end => panic!("{end:?}"),
    }
}

/// How an operation goes on after the change was asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Way {
    Succeeds,
    IsCanceled,
    Fails,
    IsReset,
    Ends,
}

const WAYS: [Way; 5] = [
    Way::Succeeds,
    Way::IsCanceled,
    Way::Fails,
    Way::IsReset,
    Way::Ends,
];

/// Asks for a change of port 6 at each point of a pause and of a save, on every way that these can take.
/// The change never begins before the devices have continued, always begins then, and is given back if
/// that VM does not come to it. What a save has written is always the state without the change.
#[test]
fn a_change_waits_until_the_devices_have_continued() {
    const PORT: u8 = PORTS[0];
    let of_pause = [Point::PauseWanted, Point::Paused, Point::PauseDone];
    let of_save = [
        Point::PauseWanted,
        Point::Paused,
        Point::PauseDone,
        Point::WaitsForChanges,
    ]
    .into_iter()
    .chain(STEPS)
    .chain([Point::Saved]);
    let points = of_pause.map(|point| (false, point)).into_iter();
    let points: Vec<_> = points.chain(of_save.map(|point| (true, point))).collect();
    let null = File::open("/dev/null").unwrap();
    for is_add in [true, false] {
        let mut machine = TestMachine::new();
        for (&(saves, point), way) in points.iter().flat_map(|p| WAYS.map(|way| (p, way))) {
            // It fails before these.
            if way == Way::Fails && matches!(point, Point::Written | Point::Saved) {
                continue;
            }
            // Nobody can cancel a pause, and it cannot fail after it has succeeded.
            if !saves && matches!(way, Way::IsCanceled | Way::Fails) {
                continue;
            }
            let name = format!("add {is_add}, save {saves}, {point:?}, {way:?}");
            println!("{name}");
            // After a reset, both ports have a device again.
            if machine.devices().contains(&PORT) == is_add {
                machine.change(PORT, !is_add);
            }
            let before = machine.devices();
            // The result comes only after the operation, which can wait for the next VM. So this one must
            // not keep the RAM.
            let walker = || Walker::without_ram(&machine.memory(), PORT, &machine.wishes);
            let wanted = match is_add {
                true => Wanted::Add(vec![Arc::new(walker())]),
                false => Wanted::Remove,
            };
            let (handle, boot) = (machine.handle().clone(), machine.boot());
            let result = Rc::new(RefCell::new(None));
            let is_canceled = Rc::new(Cell::new(false));
            let (for_hook, canceled) = (Rc::clone(&result), Rc::clone(&is_canceled));
            hook::set(point, move || {
                let receiver = handle.change_device(PORT, wanted, boot).unwrap();
                match way {
                    Way::Succeeds | Way::Fails => {}
                    Way::IsCanceled => canceled.set(true),
                    Way::IsReset => _ = handle.reset().unwrap(),
                    Way::Ends => assert!(handle.end()),
                }
                thread::sleep(WATCH);
                *for_hook.borrow_mut() = Some(receiver);
            });
            let files = &machine.files;
            let files = SaveFiles {
                state: &files.state,
                ram: if way == Way::Fails { &null } else { &files.ram },
            };
            let handle = machine.handle();
            let saved = saves.then(|| handle.save(&files, TIMEOUT, &|| is_canceled.get()));
            let paused = (!saves).then(|| handle.pause(TIMEOUT));
            let result = result.take().expect("the operation has reached the point");
            let is_paused = matches!(saved, Some(Ok(_))) || matches!(paused, Some(Ok(())));
            match way {
                Way::Succeeds => assert!(is_paused, "{name}"),
                Way::Fails => assert!(!is_paused, "{name}"),
                _ => {}
            }
            if let Some(Ok(saved)) = &saved {
                machine.check_files(saved, &before);
            }
            if way == Way::Ends {
                check_given_back(&result, is_add, NotMade::Ended);
                machine.guest.wait_for_end();
                machine.check_mistakes();
                machine = TestMachine::new();
                continue;
            }
            if way == Way::IsReset {
                check_given_back(&result, is_add, NotMade::Reset);
                if handle.state() == VmState::Paused {
                    handle.resume(TIMEOUT).unwrap();
                }
                machine.check(&PORTS);
                continue;
            }
            if is_paused {
                thread::sleep(WATCH);
                assert!(
                    matches!(result.try_recv(), Err(TryRecvError::Empty)),
                    "{name}"
                );
                assert_eq!(machine.devices(), before, "{name}");
                handle.resume(TIMEOUT).unwrap();
            }
            check_made(result, is_add);
            let after = if is_add { &PORTS[..] } else { &PORTS[1..] };
            machine.check(after);
            // Nothing of it is left, and the next save has the new device or not the old one.
            let saved = machine.save().unwrap();
            machine.check_files(&saved, after);
            handle.resume(TIMEOUT).unwrap();
            machine.check(after);
        }
        machine.end();
    }
}

/// During a resume, the change still waits, and it begins when the devices have continued. Another
/// reason for the pause does not matter: it can be a disk that somebody wants to remove.
#[test]
fn a_change_begins_after_the_resume_although_a_disk_pauses_the_vm() {
    let machine = TestMachine::new();
    let handle = machine.handle();
    for (round, saves) in [false, true, false, true].into_iter().enumerate() {
        let is_add = round % 2 == 1;
        let disk = machine.add_disk(7);
        disk.pause_vm(&machine);
        if saves {
            machine.save().unwrap();
        } else {
            handle.pause(TIMEOUT).unwrap();
        }
        let result = machine.request(6, is_add);
        thread::sleep(WATCH);
        assert!(matches!(result.try_recv(), Err(TryRecvError::Empty)));
        handle.resume(TIMEOUT).unwrap();
        check_made(result, is_add);
        // The guest still does not run, and the next change does not wait.
        assert_eq!(handle.status().pause_reasons, PauseReasons::DISK_ERROR);
        machine.change(6, !is_add);
        machine.change(6, is_add);
        assert_eq!(handle.status().pause_reasons, PauseReasons::DISK_ERROR);
        disk.works(&machine);
        machine.check(if is_add { &PORTS } else { &[7] });
    }
    machine.end();
}

/// Nobody could remove the reason any more. As long as another disk waits, or the operator wants the
/// pause, the guest does not run.
#[test]
fn the_removal_of_the_last_disk_that_waits_ends_the_pause() {
    let machine = TestMachine::new();
    let handle = machine.handle();
    let reasons = || handle.status().pause_reasons;
    for operator_pauses in [false, true] {
        let disks = PORTS.map(|port| machine.add_disk(port));
        disks.iter().for_each(|disk| disk.fail());
        wait_until("the disks pause the VM", || {
            reasons() == PauseReasons::DISK_ERROR
                && vm_is_paused(&handle.0.lock())
                && handle.failed_writes().waiting.len() == 2
        });
        machine.change(6, false);
        thread::sleep(WATCH);
        assert_eq!(reasons(), PauseReasons::DISK_ERROR);
        assert!(vm_is_paused(&handle.0.lock()));
        if operator_pauses {
            // The control thread has begun the removal, and does not know yet that the reason is over.
            let handle = handle.clone();
            let act = move || {
                let for_thread = handle.clone();
                thread::spawn(move || for_thread.pause(TIMEOUT).unwrap());
                // The pause is complete only when this thread goes on.
                wait_until("the operator wants a pause too", || {
                    handle.0.lock().hold != Hold::No
                });
            };
            *machine.wishes.during_removal.lock().unwrap() = Some(Box::new(act));
        }
        machine.change(7, false);
        if operator_pauses {
            wait_until("only the operator pauses the VM", || {
                reasons() == PauseReasons::OPERATOR
            });
            thread::sleep(WATCH);
            assert!(vm_is_paused(&handle.0.lock()));
            // The thread can still be in the call.
            wait_until("the pause can end", || handle.resume(TIMEOUT).is_ok());
        } else {
            wait_until("nothing pauses the VM", || reasons().is_empty());
        }
        machine.check(&[]);
        assert_eq!(
            handle.failed_writes().removed,
            PORTS.map(|port| PciSlot::behind_port(port, 0))
        );
        PORTS.iter().for_each(|port| machine.change(*port, true));
        machine.check(&PORTS);
    }
    machine.end();
}

/// Begins to remove the device behind this port. Its I/O does not end before the result of this is
/// completed. When this returns, everything knows that the device was removed.
fn begin_removal(machine: &TestMachine, port: u8) -> (Results, IoCompletion) {
    machine.wishes.keeps_io.store(true, SeqCst);
    let result = machine.request(port, false);
    let io = &machine.wishes.io;
    wait_until("the device has ended", || !io.lock().unwrap().is_empty());
    machine.wishes.keeps_io.store(false, SeqCst);
    // The device ends before the change is complete.
    machine.wait_for_control();
    let io = io.lock().unwrap().pop().unwrap();
    assert!(!machine.devices().contains(&port));
    assert!(matches!(result.try_recv(), Err(TryRecvError::Empty)));
    (result, io)
}

/// A save waits for the I/O of a removed device and until nothing of it is left. Changes that come
/// meanwhile wait for the save, or it could wait forever.
#[test]
fn a_save_waits_for_a_change_that_has_begun() {
    let machine = TestMachine::new();
    let handle = machine.handle();
    for is_paused in [false, true] {
        let (result, io) = begin_removal(&machine, 6);
        if is_paused {
            // This does not wait, and the change goes on meanwhile.
            handle.pause(TIMEOUT).unwrap();
        }
        machine.wishes.must_not_stop.store(true, SeqCst);
        let other = Rc::new(RefCell::new(None));
        let (for_hook, for_act) = (Rc::clone(&other), handle.clone());
        let boot = machine.boot();
        let wishes = Arc::clone(&machine.wishes);
        hook::set(Point::WaitsForChanges, move || {
            *for_hook.borrow_mut() = Some(for_act.change_device(7, Wanted::Remove, boot).unwrap());
            thread::spawn(move || {
                thread::sleep(WATCH);
                wishes.holds_file_of.store(6, SeqCst);
                io.complete();
                thread::sleep(WATCH);
                assert!(matches!(result.try_recv(), Err(TryRecvError::Empty)));
                wishes.must_not_stop.store(false, SeqCst);
                wishes.holds_file_of.store(0, SeqCst);
                check_made(result, false);
            });
        });
        let saved = machine.save().unwrap();
        machine.check_files(&saved, &[7]);
        let other = other.take().unwrap();
        assert!(matches!(other.try_recv(), Err(TryRecvError::Empty)));
        handle.resume(TIMEOUT).unwrap();
        check_made(other, false);
        machine.check(&[]);
        for port in PORTS {
            machine.change(port, true);
        }
        machine.check(&PORTS);
    }
    machine.end();
}

/// If the I/O does not end in time, the save fails and names the port, and the VM goes on. Somebody can
/// also cancel it, reset the VM or end it.
#[test]
fn a_save_that_waits_for_a_change_ends_as_usual() {
    for way in [Way::Fails, Way::IsCanceled, Way::IsReset, Way::Ends] {
        let machine = TestMachine::new();
        let handle = machine.handle().clone();
        let (result, io) = begin_removal(&machine, 6);
        let (for_act, is_canceled) = (handle.clone(), Rc::new(Cell::new(false)));
        let canceled = Rc::clone(&is_canceled);
        hook::set(Point::WaitsForChanges, move || match way {
            Way::IsCanceled => canceled.set(true),
            Way::IsReset => _ = for_act.reset().unwrap(),
            Way::Ends => assert!(for_act.end()),
            _ => {}
        });
        let timeout = match way {
            Way::Fails => Duration::from_secs(3),
            _ => TIMEOUT,
        };
        let files = machine.files.borrow();
        let error = handle
            .save(&files, timeout, &|| is_canceled.get())
            .unwrap_err();
        let is_expected = match (way, &error) {
            (Way::Fails, SaveError::Devices(NotStopped::Unfinished(devices))) => {
                devices.len() == 1 && devices[0].slot == PciSlot::behind_port(6, 0)
            }
            (Way::IsCanceled, SaveError::Canceled) | (Way::IsReset, SaveError::Reset) => true,
            (Way::Ends, SaveError::Operation(OperationError::Ended)) => true,
            _ => false,
        };
        assert!(is_expected, "{way:?}: {error:?}");
        if way == Way::Fails || way == Way::IsCanceled {
            // The other devices were not even stopped.
            machine.guest.assert_works();
            assert_eq!(machine.devices(), [7]);
            // Another device goes on although this one does not.
            machine.change(7, false);
            machine.change(7, true);
            let refused = handle.change_device(6, machine.walker(6), machine.boot());
            assert!(matches!(
                refused,
                Err((OperationError::Busy, Wanted::Add(_)))
            ));
            // Its device writes to RAM, although nobody can see it.
            drop(refused);
            io.complete();
            check_made(result, false);
            machine.check(&[7]);
            machine.change(6, true);
            machine.check(&PORTS);
            machine.end();
            continue;
        }
        // The next VM waits for the I/O, and the machine does not forget the device.
        if way == Way::Ends {
            io.complete();
            check_made(result, false);
            machine.guest.wait_for_end();
            machine.check_mistakes();
            continue;
        }
        thread::sleep(Duration::from_millis(100));
        let state = handle.status();
        assert!(!state.has_started || state.vcpus.is_empty(), "{state:?}");
        // It only waits for the I/O and the RAM, and not for the files.
        machine.wishes.holds_file_of.store(6, SeqCst);
        io.complete();
        machine.guest.assert_works();
        assert!(matches!(result.try_recv(), Err(TryRecvError::Empty)));
        // As long as something of the device is left, its port is in use, and nobody can save the VM.
        let refused = handle.change_device(6, Wanted::Remove, machine.boot());
        assert!(matches!(refused, Err((OperationError::Busy, _))));
        let error = handle.save(&machine.files.borrow(), Duration::from_secs(3), &never);
        assert!(
            matches!(error, Err(SaveError::Devices(NotStopped::Unfinished(_)))),
            "{error:?}"
        );
        machine.wishes.holds_file_of.store(0, SeqCst);
        check_made(result, false);
        machine.check(&PORTS);
        machine.end();
    }
}

/// Begins to detach the device behind this port, whose I/O does not end before the result is completed.
fn begin_detach(machine: &TestMachine, port: u8) -> (Results, IoCompletion) {
    machine.wishes.keeps_io.store(true, SeqCst);
    let result = machine.ask(port, Wanted::Detach(TIMEOUT));
    let io = &machine.wishes.io;
    wait_until("the device stops", || !io.lock().unwrap().is_empty());
    machine.wishes.keeps_io.store(false, SeqCst);
    machine.wait_for_control();
    let io = io.lock().unwrap().pop().unwrap();
    assert!(matches!(result.try_recv(), Err(TryRecvError::Empty)));
    (result, io)
}

#[track_caller]
fn check_detached(result: &Results) {
    let end = result.recv_timeout(TIMEOUT).unwrap();
    assert!(matches!(end, ChangeEnd::Detached(_)), "{end:?}");
}

/// The port of the only device because of which the VM cannot be saved.
#[track_caller]
fn check_not_saved(result: Result<Saved, SaveError>, port: u8) {
    let error = result.unwrap_err();
    let SaveError::Blocked(blockers) = &error else {
        panic!("{error:?}");
    };
    let is_expected = |b: &Blocker| {
        b.code == Code::DeviceDetached
            && b.slot == Some(PciSlot::behind_port(port, 0))
            && b.since.is_some()
    };
    assert!(
        blockers.len() == 1 && is_expected(&blockers[0]),
        "{error:?}"
    );
}

/// The saved VM could not have the device: it is there, but its file is not. As soon as the guest has given
/// it back, or in the next VM, there is no reason any more.
#[test]
fn a_vm_with_a_detached_device_cannot_be_saved() {
    for beginning in BEGINNINGS {
        let machine = TestMachine::begun(beginning, Duration::ZERO);
        let handle = machine.handle();
        for (is_paused, is_reset) in [(false, false), (true, false), (false, true)] {
            check_detached(&machine.ask(6, Wanted::Detach(TIMEOUT)));
            // Nothing else has changed.
            machine.check(&PORTS);
            let state = handle.blockers(crate::blockers::IO_LIMIT);
            assert_eq!(state.len(), 1);
            if is_paused {
                handle.pause(TIMEOUT).unwrap();
            }
            check_not_saved(machine.save(), 6);
            if is_paused {
                handle.resume(TIMEOUT).unwrap();
            }
            machine.check(&PORTS);
            // It has nothing left that somebody could take.
            let end = machine
                .ask(6, Wanted::Detach(TIMEOUT))
                .recv_timeout(TIMEOUT);
            assert!(
                matches!(
                    end,
                    Ok(ChangeEnd::NotMade(
                        NotMade::Refused(NotChanged::NoFile),
                        Wanted::Detach(_)
                    ))
                ),
                "{end:?}"
            );
            // Another device goes on.
            machine.change(7, false);
            machine.change(7, true);
            if is_reset {
                handle.reset().unwrap();
                machine.guest.assert_works();
            } else {
                machine.change(6, false);
                machine.check(&[7]);
                machine.change(6, true);
            }
            assert_eq!(handle.blockers(crate::blockers::IO_LIMIT), []);
            let saved = machine.save().unwrap();
            machine.check_files(&saved, &PORTS);
            handle.resume(TIMEOUT).unwrap();
            machine.check(&PORTS);
        }
        machine.end();
    }
}

/// A save waits until it is known how the change ends. If the host gets the file, the save fails; if
/// somebody takes the change back meanwhile, it does not.
#[test]
fn a_save_waits_for_a_device_that_is_detached() {
    for beginning in BEGINNINGS {
        let machine = TestMachine::begun(beginning, Duration::ZERO);
        let handle = machine.handle();
        for is_canceled in [true, false] {
            let (result, io) = begin_detach(&machine, 6);
            machine.wishes.must_not_stop.store(true, SeqCst);
            let (for_act, wishes) = (handle.clone(), Arc::clone(&machine.wishes));
            hook::set(Point::WaitsForChanges, move || {
                thread::spawn(move || {
                    thread::sleep(WATCH);
                    wishes.must_not_stop.store(false, SeqCst);
                    if is_canceled {
                        assert!(for_act.cancel_device_change(6));
                    } else {
                        io.complete();
                    }
                });
            });
            let saved = machine.save();
            if is_canceled {
                check_given_back(&result, false, NotMade::Canceled);
                machine.check_files(&saved.unwrap(), &PORTS);
                handle.resume(TIMEOUT).unwrap();
            } else {
                check_detached(&result);
                check_not_saved(saved, 6);
            }
            machine.check(&PORTS);
        }
        machine.end();
    }
}

/// While the operator pauses the VM, a change that comes waits. One that has begun goes on: the devices
/// are not stopped.
#[test]
fn a_pause_holds_only_a_detach_that_has_not_begun() {
    for beginning in BEGINNINGS {
        let machine = TestMachine::begun(beginning, Duration::ZERO);
        let handle = machine.handle();
        let (first, io) = begin_detach(&machine, 6);
        handle.pause(TIMEOUT).unwrap();
        let second = machine.ask(7, Wanted::Detach(TIMEOUT));
        io.complete();
        check_detached(&first);
        thread::sleep(WATCH);
        assert!(matches!(second.try_recv(), Err(TryRecvError::Empty)));
        // The guest does not run, but its device is still there.
        assert_eq!(machine.devices(), PORTS);
        handle.resume(TIMEOUT).unwrap();
        check_detached(&second);
        machine.check(&PORTS);
        machine.end();
    }
}

/// The operator wants to take the disk away whose writes fail. That works while it pauses the VM, and the
/// guest runs again when no disk is left that waits for anything.
#[test]
fn a_disk_that_pauses_the_vm_can_be_detached() {
    for beginning in BEGINNINGS {
        let machine = TestMachine::begun(beginning, Duration::ZERO);
        let handle = machine.handle();
        let disks = PORTS.map(|port| machine.add_disk(port));
        disks.iter().for_each(|disk| disk.fail());
        wait_until("the disks pause the VM", || {
            handle.status().pause_reasons == PauseReasons::DISK_ERROR
                && vm_is_paused(&handle.0.lock())
                && handle.failed_writes().waiting.len() == 2
        });
        check_detached(&machine.ask(6, Wanted::Detach(TIMEOUT)));
        thread::sleep(WATCH);
        assert_eq!(handle.status().pause_reasons, PauseReasons::DISK_ERROR);
        assert!(vm_is_paused(&handle.0.lock()));
        check_detached(&machine.ask(7, Wanted::Detach(TIMEOUT)));
        wait_until("nothing pauses the VM", || {
            handle.status().pause_reasons.is_empty()
        });
        machine.check(&PORTS);
        // The operator still learns at the end that writes are lost.
        let failed = handle.failed_writes();
        assert_eq!(failed.waiting, []);
        let slots = PORTS.map(|port| PciSlot::behind_port(port, 0));
        assert_eq!(failed.removed, slots);
        machine.end();
    }
}

/// The VM is reset, ends or fails while the I/O has not ended. The device goes as one that is removed. The
/// next VM waits for the I/O, and has its own device there.
#[test]
fn the_vm_ends_while_a_device_is_detached() {
    let ways = [Way::IsReset, Way::Ends, Way::Fails];
    for (beginning, way) in BEGINNINGS.iter().flat_map(|b| ways.map(|way| (*b, way))) {
        let machine = TestMachine::begun(beginning, Duration::MAX);
        let handle = machine.handle().clone();
        let (result, io) = begin_detach(&machine, 6);
        // The same I/O delays the end of the VM.
        machine.wishes.keeps_io.store(true, SeqCst);
        match way {
            Way::IsReset => _ = handle.reset().unwrap(),
            Way::Ends => assert!(handle.end()),
            _ => {
                let random = &machine.guest.choice.random;
                *random.lock().unwrap() = Box::new(|| panic!("a part of the test"));
                wait_until("the VM has failed", || handle.state() == VmState::Failed);
            }
        }
        let count = || machine.wishes.io.lock().unwrap().len();
        wait_until("all devices know of the end", || count() == PORTS.len());
        assert!(matches!(result.try_recv(), Err(TryRecvError::Empty)));
        // Too late.
        handle.cancel_device_change(6);
        machine.wishes.keeps_io.store(false, SeqCst);
        io.complete();
        let ios = std::mem::take(&mut *machine.wishes.io.lock().unwrap());
        assert_eq!(ios.len(), PORTS.len());
        ios.into_iter().for_each(IoCompletion::complete);
        check_made(result, false);
        if way == Way::Fails {
            let random = &machine.guest.choice.random;
            random.clear_poison();
            *random.lock().unwrap() = Box::new(crate::device_state::random_numbers(7));
            handle.reset().unwrap();
        }
        if way != Way::Ends {
            machine.guest.assert_works();
            machine.check(&PORTS);
            assert!(!machine.has_detached());
            machine.end();
        } else {
            machine.guest.wait_for_end();
            machine.check_mistakes();
        }
    }
}

/// A device that is gone does not look like the end of the VM: only the save fails. Nobody can cause
/// that as long as the changes wait for the stop.
#[test]
fn a_device_that_vanishes_during_a_stop_is_not_the_end_of_the_vm() {
    let machine = TestMachine::new();
    machine.wishes.vanishes.store(true, SeqCst);
    let error = machine.save().unwrap_err();
    let slot = PciSlot::behind_port(6, 0);
    let is_expected = matches!(&error, SaveError::Devices(NotStopped::Lost(s)) if *s == slot);
    assert!(is_expected, "{error:?}");
    assert!(error.to_string().contains(&slot.to_string()));
    machine.check(&PORTS);
    machine.wishes.vanishes.store(false, SeqCst);
    let saved = machine.save().unwrap();
    machine.check_files(&saved, &PORTS);
    machine.handle().resume(TIMEOUT).unwrap();
    machine.check(&PORTS);
    machine.end();
}

#[test]
fn a_change_that_waits_can_be_taken_back() {
    let machine = TestMachine::new();
    let handle = machine.handle();
    assert!(!handle.cancel_device_change(6));
    handle.pause(TIMEOUT).unwrap();
    let results = PORTS.map(|port| machine.request(port, false));
    let refused = handle.change_device(6, Wanted::Remove, machine.boot());
    assert!(matches!(
        refused,
        Err((OperationError::Busy, Wanted::Remove))
    ));
    assert!(handle.cancel_device_change(6));
    assert!(!handle.cancel_device_change(6));
    let [canceled, other] = results;
    check_given_back(&canceled, false, NotMade::Canceled);
    handle.resume(TIMEOUT).unwrap();
    check_made(other, false);
    machine.check(&[6]);
    // It is too late for one that has begun.
    let (result, io) = begin_removal(&machine, 6);
    assert!(handle.cancel_device_change(6));
    io.complete();
    check_made(result, false);
    machine.check(&[]);
    machine.end();
}

/// A change can only be about a VM that is there.
#[test]
fn a_change_needs_a_vm() {
    let choice = super::pause::Choice::new(false);
    let (machine, _ram, _events) =
        busy_machine_with(&choice, |_| Arc::new(super::pause::Function::new()));
    let refused = machine.handle().change_device(6, Wanted::Remove, 0);
    let expected = OperationError::NotAllowed(VmState::NotStarted);
    assert!(matches!(refused, Err((e, Wanted::Remove)) if e == expected));

    let machine = TestMachine::new();
    for (port, is_add, expected) in [
        (5, false, NotChanged::NoPort),
        (5, true, NotChanged::NoPort),
        (9, true, NotChanged::NoPort),
        (200, true, NotChanged::NoPort),
        (6, true, NotChanged::InUse),
    ] {
        let result = machine.request(port, is_add);
        check_given_back(&result, is_add, NotMade::Refused(expected));
    }
    machine.change(6, false);
    let result = machine.request(6, false);
    check_given_back(&result, false, NotMade::Refused(NotChanged::Empty));
    machine.check(&[7]);
    machine.end();
}

/// The write is lost, so the operator learns that. But no disk waits for anything, so the VM goes on,
/// and a new disk pauses it as usual. It does not matter whether the write fails while the disk is being
/// removed or later.
#[test]
fn a_write_that_fails_after_the_removal_does_not_pause_the_vm() {
    let machine = TestMachine::new();
    let handle = machine.handle();
    let slot = PciSlot::behind_port(6, 0);
    let mut removed = Vec::new();
    for is_early in [false, true, false, true] {
        machine.change(6, false);
        let walker = Walker::new(&machine.memory(), 6, &machine.wishes);
        let failures = Arc::downgrade(&walker);
        let result = handle.change_device(6, Wanted::Add(vec![walker]), machine.boot());
        check_made(result.unwrap(), true);
        let failures = failures.upgrade().unwrap().failures.get().cloned().unwrap();
        let reporter = failures.clone();
        let fail = move || {
            failures.report_waiting_disk("no space".into(), WaitCause::NoSpace);
            failures.pause_for_disk();
        };
        fail();
        let failures = &reporter;
        wait_until("the disk pauses the VM", || {
            handle.status().pause_reasons == PauseReasons::DISK_ERROR
        });
        failures.disk_tries_again();
        failures.disk_works();
        let resume = || handle.resume_from(PauseReasons::DISK_ERROR, TIMEOUT);
        resume().unwrap();
        let expected = |removed: &[PciSlot]| FailedWrites {
            removed: removed.into(),
            ..FailedWrites::default()
        };
        assert_eq!(handle.failed_writes(), expected(&removed));

        if is_early {
            *machine.wishes.during_removal.lock().unwrap() = Some(Box::new(fail.clone()));
        }
        let (result, io) = begin_removal(&machine, 6);
        if !is_early {
            fail();
        }
        removed = vec![slot];
        assert_eq!(handle.failed_writes(), expected(&removed));
        thread::sleep(WATCH);
        machine.guest.assert_works();
        assert!(handle.status().pause_reasons.is_empty());
        io.complete();
        check_made(result, false);
        machine.change(6, true);
        machine.check(&PORTS);
    }
    // Nobody can write them any more, also not after a reset or the end.
    handle.reset().unwrap();
    machine.check(&PORTS);
    assert_eq!(handle.failed_writes().removed, removed);
    assert!(handle.end());
    machine.guest.wait_for_end();
    assert_eq!(handle.failed_writes().removed, removed);
}

/// The limit for the events is that of the new disk. It neither delays the last error of the removed
/// one, nor does that delay the first of the new one.
#[test]
fn a_new_disk_has_its_own_limit_for_events() {
    let machine = TestMachine::new();
    machine.guest.events.try_iter().for_each(drop);
    // Those with an error of a disk, until this one.
    let events_until = |last: &str| {
        let mut texts = Vec::<String>::new();
        wait_until(last, || {
            texts.extend(
                machine
                    .guest
                    .events
                    .try_iter()
                    .filter_map(|event| match event {
                        Event::DiskError { error, .. } | Event::DiskWaits { error, .. } => {
                            Some(error)
                        }
                        _ => None,
                    }),
            );
            texts.last().is_some_and(|text| text.contains(last))
        });
        texts
    };
    let disk = machine.add_disk(6);
    disk.0.report_disk_error("first".into());
    assert_eq!(events_until("first"), ["first"]);
    disk.0.report_disk_error("second".into());
    thread::sleep(WATCH);
    assert_eq!(
        machine.guest.events.try_iter().count(),
        0,
        "there is a limit"
    );
    let disk = machine.add_disk(6);
    disk.0.report_disk_error("third".into());
    assert_eq!(events_until("third"), ["second", "third"]);
    machine.end();
}

/// The limit for the events can delay the last error of a disk. But whoever hears that the file is free also
/// has all errors of it, in whatever way the disk goes.
#[test]
fn the_last_error_of_a_disk_comes_before_the_result() {
    #[derive(Debug, Clone, Copy)]
    enum Goes {
        Removed,
        Detached,
        /// While it is detached, the VM is reset.
        WithTheVm,
    }
    for goes in [Goes::Removed, Goes::Detached, Goes::WithTheVm] {
        println!("{goes:?}");
        let machine = TestMachine::new();
        let disk = machine.add_disk(6);
        machine.disk_errors();
        disk.0.report_disk_error("first".into());
        let mut errors = Vec::new();
        wait_until("the first error", || {
            errors.extend(machine.disk_errors());
            !errors.is_empty()
        });
        disk.0.report_disk_error("second".into());
        machine.wait_for_control();
        assert_eq!(machine.disk_errors(), [], "there is a limit");
        let (result, io) = match goes {
            Goes::Removed => begin_removal(&machine, 6),
            Goes::Detached | Goes::WithTheVm => begin_detach(&machine, 6),
        };
        if let Goes::WithTheVm = goes {
            // The I/O ends after the devices, or the disk could still be detached.
            machine.wishes.keeps_io.store(true, SeqCst);
            machine.handle().reset().unwrap();
            let ios = &machine.wishes.io;
            wait_until("the devices end", || {
                ios.lock().unwrap().len() == PORTS.len()
            });
            machine.wishes.keeps_io.store(false, SeqCst);
            std::mem::take(&mut *ios.lock().unwrap())
                .into_iter()
                .for_each(IoCompletion::complete);
        }
        io.complete();
        let end = result.recv_timeout(TIMEOUT).unwrap();
        // Without waiting: they are there already.
        assert_eq!(machine.disk_errors(), [(6, "second".into())], "{end:?}");
        let is_expected = match goes {
            Goes::Detached => matches!(end, ChangeEnd::Detached(_)),
            Goes::Removed | Goes::WithTheVm => matches!(end, ChangeEnd::Removed(_)),
        };
        assert!(is_expected, "{end:?}");
        machine.guest.assert_works();
        machine.end();
    }
}

/// At which step the end of a removed device hangs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hangs {
    Drop,
    Close,
}

impl TestMachine {
    /// Removes both devices. What is left of the first one stays until the result is false, or until
    /// nobody holds its file. That one does not keep the RAM.
    fn remove_but_hang(&self, hangs: Hangs, by_guest: bool) -> Arc<AtomicBool> {
        self.change(6, false);
        let mut walker = Walker::without_ram(&self.memory(), 6, &self.wishes);
        let gate = Arc::new(AtomicBool::new(hangs == Hangs::Drop));
        walker.hangs = Some(Arc::clone(&gate));
        let wanted = Wanted::Add(vec![Arc::new(walker)]);
        let result = self.handle().change_device(6, wanted, self.boot());
        check_made(result.unwrap(), true);
        if hangs == Hangs::Close {
            self.wishes.holds_file_of.store(6, SeqCst);
        }
        if by_guest {
            self.guest.choice.uses_hotplug.store(true, SeqCst);
            wait_until("the guest gives both back", || self.devices().is_empty());
            self.guest.choice.uses_hotplug.store(false, SeqCst);
        } else {
            let result = self.request(6, false);
            self.change(7, false);
            wait_until("the device is gone", || self.devices().is_empty());
            assert!(matches!(result.try_recv(), Err(TryRecvError::Empty)));
        }
        wait_until("only one is left", || self.running() == [6]);
        gate
    }

    fn running(&self) -> Vec<u8> {
        let state = self.handle().0.lock();
        state.changes.running().map(|(port, _)| port).collect()
    }

    /// Nobody can save the VM, and the answer comes in time.
    #[track_caller]
    fn cannot_be_saved(&self) {
        let files = self.files.borrow();
        // Other steps come before the one that waits, and take longer if the host is busy.
        let mut limit = WATCH;
        let error = loop {
            let is_reached = Rc::new(Cell::new(false));
            let for_hook = Rc::clone(&is_reached);
            hook::set(Point::WaitsForChanges, move || for_hook.set(true));
            let error = self.handle().save(&files, limit, &never).unwrap_err();
            if is_reached.get() {
                break error;
            }
            limit *= 2;
            assert!(limit < TIMEOUT, "{error:?}");
        };
        let slot = PciSlot::behind_port(6, 0);
        let is_expected = matches!(&error, SaveError::Devices(NotStopped::Unfinished(list))
            if list.len() == 1 && list[0].slot == slot);
        assert!(is_expected, "{error:?}");
        self.guest.assert_works();
    }
}

/// Only a save waits, and only until its limit: the state could not have the device, and the next
/// owner of the state could want its file.
#[test]
fn a_device_that_does_not_end_delays_nothing_but_a_save() {
    for hangs in [Hangs::Drop, Hangs::Close] {
        for by_guest in [true, false] {
            println!("{hangs:?}, by the guest: {by_guest}");
            let machine = TestMachine::new();
            let handle = machine.handle();
            let gate = machine.remove_but_hang(hangs, by_guest);
            let begin = Instant::now();
            handle.pause(TIMEOUT).unwrap();
            handle.resume(TIMEOUT).unwrap();
            machine.guest.assert_works();
            machine.change(7, true);
            let is_busy = || {
                let refused = handle.change_device(6, Wanted::Remove, machine.boot());
                assert!(matches!(refused, Err((OperationError::Busy, _))));
            };
            is_busy();
            machine.cannot_be_saved();

            // The next VM has all devices again. The first port still cannot change.
            handle.reset().unwrap();
            machine.guest.assert_works();
            assert_eq!(machine.devices(), PORTS);
            assert_eq!(machine.running(), [6]);
            is_busy();
            machine.cannot_be_saved();
            machine.change(7, false);
            // Nothing has waited for a limit of the machine.
            assert!(begin.elapsed() < END_TIMEOUT);

            gate.store(false, SeqCst);
            machine.wishes.holds_file_of.store(0, SeqCst);
            wait_until("the port is free", || machine.running().is_empty());
            let saved = machine.save().unwrap();
            machine.check_files(&saved, &[6]);
            handle.resume(TIMEOUT).unwrap();
            machine.change(7, true);
            machine.check(&PORTS);
            machine.end();
        }
    }
}

/// The VM ends without a wait. But whoever wants to use the disks next has to know that one is in use.
#[test]
fn the_end_of_the_vm_does_not_wait_for_a_device_but_its_files_do() {
    for hangs in [Hangs::Drop, Hangs::Close] {
        let (test, machines) = TestMachine::with_machine();
        let gate = test.remove_but_hang(hangs, true);
        assert!(test.handle().end());
        test.guest.wait_for_end();
        let mut machine = machines.recv().unwrap();
        // The last devices of the VM do not matter here.
        wait_until("the VM is gone", || {
            let slot = PciSlot::behind_port(6, 0);
            matches!(machine.wait_until_unused(WATCH),
                Err(MachineError::IoNotFinished { slots }) if slots == [slot])
        });
        gate.store(false, SeqCst);
        test.wishes.holds_file_of.store(0, SeqCst);
        machine.wait_until_unused(TIMEOUT).unwrap();
        assert!(machine.plan.cleaner.is_some());
        test.view.check_mistakes();
    }
}

/// The last flush fails when there is another VM already. The operator learns it all the same.
#[test]
fn an_event_about_a_removed_device_survives_a_reset() {
    let machine = TestMachine::new();
    machine.wishes.flush_fails.store(true, SeqCst);
    // The other one fails at once.
    let gate = machine.remove_but_hang(Hangs::Drop, true);
    let next = |port| {
        let mut found = Vec::new();
        wait_until("the event", || {
            found.extend(
                machine
                    .guest
                    .events
                    .try_iter()
                    .filter_map(|event| match event {
                        Event::DiskError { slot, error } => Some((slot, error)),
                        _ => None,
                    }),
            );
            found.iter().any(|(slot, _)| slot.device() == port)
        });
        found
    };
    next(7);
    machine.handle().reset().unwrap();
    machine.guest.assert_works();
    gate.store(false, SeqCst);
    let found = next(6);
    let [(slot, error)] = &found[..] else {
        panic!("{found:?}");
    };
    assert_eq!(*slot, PciSlot::behind_port(6, 0));
    assert!(
        error.contains("after its removal: no disk any more"),
        "{error}"
    );
    machine.check(&PORTS);
    machine.end();
}

/// Most VMs need no thread for this.
#[test]
fn a_vm_without_ports_for_hotplug_has_no_cleaner() {
    let choice = super::pause::Choice::new(false);
    let (machine, _ram, _events) =
        busy_machine_with(&choice, |_| Arc::new(super::pause::Function::new()));
    let handle = machine.handle();
    let result = super::restore::run_with(machine, Point::Begun, |_| {});
    wait_until("the machine runs", || handle.has_started());
    assert!(handle.end());
    let (machine, _) = result.recv_timeout(TIMEOUT).unwrap();
    assert!(machine.plan.cleaner.is_none());
}

/// Nobody knows when the operator resets or ends the VM, so nobody waits for that.
#[test]
fn a_failure_of_the_vm_gives_the_changes_back() {
    for is_add in [false, true] {
        let machine = TestMachine::with_failure_timeout(Duration::MAX);
        if is_add {
            machine.change(6, false);
        }
        let wanted = machine.wanted(6, is_add);
        let (handle, boot) = (machine.handle().clone(), machine.boot());
        let choice = Arc::clone(&machine.guest.choice);
        let result = Rc::new(RefCell::new(None));
        let for_hook = Rc::clone(&result);
        hook::set(Point::PauseWanted, move || {
            *for_hook.borrow_mut() = Some(handle.change_device(6, wanted, boot).unwrap());
            *choice.random.lock().unwrap() = Box::new(|| panic!("a part of the test"));
            wait_until("the VM has failed", || {
                handle.result().is_some_and(|result| result.is_err())
            });
        });
        let handle = machine.handle();
        assert!(handle.pause(TIMEOUT).is_err());
        let result = result.take().expect("the pause has begun");
        check_given_back(&result, is_add, NotMade::VmFailed);
        assert_eq!(handle.state(), VmState::Failed);
        let refused = handle.change_device(6, Wanted::Remove, boot);
        let expected = OperationError::NotAllowed(VmState::Failed);
        assert!(matches!(refused, Err((e, _)) if e == expected));
        let random = &machine.guest.choice.random;
        random.clear_poison();
        *random.lock().unwrap() = Box::new(crate::device_state::random_numbers(7));
        handle.reset().unwrap();
        machine.check(&PORTS);
        machine.end();
    }
}

/// How a VM goes on after it is known that it ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Next {
    OperatorEnds,
    OperatorResets,
    /// The operator can reset the VM later.
    Fails,
    FailsForGood,
    PowerOff,
    /// Something else resets it, such as a triple fault of another vCPU.
    GuestResets,
}

/// A failure of a vCPU, and that the guest has turned the power off, are known a little before the vCPUs
/// have to end. A change that has waited must not begin in between, as a new one would be refused. Whatever
/// comes next, whoever wants the change gets it back.
#[test]
fn no_change_begins_when_the_end_is_known() {
    use Next::{Fails, FailsForGood, GuestResets, OperatorEnds, OperatorResets, PowerOff};
    let after_failure = [
        (OperatorEnds, NotMade::Ended),
        (OperatorResets, NotMade::Reset),
        (Fails, NotMade::VmFailed),
        (FailsForGood, NotMade::Ended),
        (PowerOff, NotMade::Ended),
        (GuestResets, NotMade::Reset),
    ];
    let cases = after_failure.map(|(finish, expected)| (true, finish, expected));
    let cases = cases.into_iter().chain([(false, PowerOff, NotMade::Ended)]);
    for (has_failed, finish, expected) in cases {
        for is_add in [false, true] {
            let name = format!("add {is_add}, failure {has_failed}, {finish:?}");
            println!("{name}");
            let machine = TestMachine::with_failure_timeout(match finish {
                FailsForGood => Duration::ZERO,
                _ => Duration::MAX,
            });
            if is_add {
                machine.change(6, false);
            }
            let before = machine.devices();
            let wanted = match is_add {
                // The next VM does not wait for one without the RAM.
                true => {
                    let walker = Walker::without_ram(&machine.memory(), 6, &machine.wishes);
                    Wanted::Add(vec![Arc::new(walker)])
                }
                false => Wanted::Remove,
            };
            let (handle, boot) = (machine.handle().clone(), machine.boot());
            let result = Rc::new(RefCell::new(None));
            let for_hook = Rc::clone(&result);
            hook::set(Point::PauseWanted, move || {
                *for_hook.borrow_mut() = Some(handle.change_device(6, wanted, boot).unwrap());
                // Only the record. The vCPUs go on, as in the time before they learn it.
                // They record it without the lock.
                let (failures, ending) = {
                    let state = handle.0.lock();
                    let progress = state.progress.as_ref().unwrap();
                    (Arc::clone(&progress.failures), Arc::clone(&progress.ending))
                };
                if has_failed {
                    failures.add("a part of the test".into());
                } else {
                    // This would end the vCPUs, a little later than the record.
                    ending.on_power_off(|| {});
                    ending.begin_for_guest(ControlEnd::PoweredOff);
                }
            });
            let handle = machine.handle();
            // The changes that have waited for the pause could begin after this.
            let paused = handle.pause(TIMEOUT);
            assert_eq!(paused, Err(OperationError::Ended), "{name}");
            // After a power-off, the control thread can drop the question instead of the answer. As the vCPUs do
            // not have to end yet, it has done what it was asked for before that then, too.
            let vcpus = handle.0.lock().announced_vcpus().cloned().unwrap();
            let answer = vcpus.wait_for_control(None);
            assert!(answer.is_ok() || !has_failed, "{name}");
            assert!(!vcpus.is_ending(), "{name}");
            // The guest cannot give a device back any more either. No change waits for this one.
            let other = PORTS.into_iter().find(|port| *port != 6).unwrap();
            assert!(
                handle.0.begin_removal_by_guest(other, None).is_none(),
                "{name}"
            );
            // The next VM waits until nobody has the devices.
            drop(vcpus);
            let result = result.take().expect("the pause has begun");
            assert!(
                matches!(result.try_recv(), Err(TryRecvError::Empty)),
                "{name}"
            );
            assert_eq!(machine.devices(), before, "{name}");

            let choice = &machine.guest.choice;
            match finish {
                OperatorEnds => assert!(handle.end()),
                OperatorResets => _ = handle.reset().unwrap(),
                Fails | FailsForGood => {
                    *choice.random.lock().unwrap() = Box::new(|| panic!("a part of the test"));
                }
                PowerOff => choice.power_off.store(true, SeqCst),
                GuestResets => {
                    *choice.next_reset.lock().unwrap() = Some(Instant::now());
                }
            }
            check_given_back(&result, is_add, expected);
            if finish == Fails {
                assert_eq!(handle.state(), VmState::Failed);
                choice.random.clear_poison();
                *choice.random.lock().unwrap() = Box::new(crate::device_state::random_numbers(7));
                handle.reset().unwrap();
            }
            if expected == NotMade::Ended {
                wait_until("the machine has ended", || handle.state() == VmState::Ended);
                machine.check_mistakes();
            } else {
                machine.check(&PORTS);
                machine.end();
            }
        }
    }
}

/// A reset by the guest is no failure and not the end of the machine. From when the vCPUs have to end, no
/// change begins any more, also if the control thread was asked for it just before.
#[test]
fn no_change_begins_when_the_guest_resets_the_vm() {
    for is_add in [false, true] {
        let machine = TestMachine::new();
        if is_add {
            machine.change(6, false);
        }
        let wanted = match is_add {
            // The next VM does not wait for one without the RAM.
            true => {
                let walker = Walker::without_ram(&machine.memory(), 6, &machine.wishes);
                Wanted::Add(vec![Arc::new(walker)])
            }
            false => Wanted::Remove,
        };
        let (handle, boot) = (machine.handle().clone(), machine.boot());
        let (sender, results) = mpsc::channel();
        let (go, gate) = mpsc::channel::<()>();
        let choice = Arc::clone(&machine.guest.choice);
        // The control thread does this during another change, so it looks for the next one after this.
        *machine.wishes.during_removal.lock().unwrap() = Some(Box::new(move || {
            // A vCPU that waits here keeps the VM where it is. Not earlier, because the removal waits for
            // the vCPUs that use a device. All of them can wait for the control thread now, and end soon
            // then, so this does not wait for long.
            let is_blocked = Arc::new(AtomicBool::new(false));
            let blocks = Arc::clone(&is_blocked);
            *choice.random.lock().unwrap() = Box::new(move || {
                blocks.store(true, SeqCst);
                let _ = gate.recv();
                0
            });
            let start = Instant::now();
            while !is_blocked.load(SeqCst) && start.elapsed() < Duration::from_secs(1) {
                thread::yield_now();
            }
            let result = handle.change_device(6, wanted, boot).unwrap();
            // As another vCPU does it.
            let (ending, vcpus) = {
                let state = handle.0.lock();
                let ending = Arc::clone(&state.progress.as_ref().unwrap().ending);
                (ending, state.announced_vcpus().cloned().unwrap())
            };
            ending.begin_for_guest(ControlEnd::ResetRequested);
            vcpus.end();
            sender.send(result).unwrap();
        }));
        let other = machine.request(7, false);
        let result = results.recv_timeout(TIMEOUT).unwrap();
        // Time for the control thread to begin the change, if it did that.
        thread::sleep(WATCH * 4);
        drop(go);
        check_given_back(&result, is_add, NotMade::Reset);
        let random = crate::device_state::random_numbers(7);
        *machine.guest.choice.random.lock().unwrap() = Box::new(random);
        check_made(other, false);
        machine.check(&PORTS);
        machine.end();
    }
}

/// A device uses the RAM of the VM that it was made for.
#[test]
fn a_device_never_gets_into_the_next_vm() {
    let machine = TestMachine::new();
    machine.change(6, false);
    // One that keeps the RAM would keep the next VM from its start.
    let walker = Walker::without_ram(&machine.memory(), 6, &machine.wishes);
    let (old, wanted) = (machine.boot(), Wanted::Add(vec![Arc::new(walker)]));
    machine.handle().reset().unwrap();
    wait_until("the next VM runs", || machine.boot() != old);
    machine.check(&PORTS);
    machine.change(6, false);
    let result = machine.handle().change_device(6, wanted, old).unwrap();
    check_given_back(&result, true, NotMade::Reset);
    machine.check(&[7]);
    machine.end();
}

/// All of it at the same time and in a random order, while others read the registers of the devices.
#[test]
fn random_changes_stops_and_resets() {
    random_rounds(false);
}

/// The same with a guest whose vCPUs all give the devices back all the time, and allow and forbid the
/// event for hotplug. A save finds what the guest has allowed and that it was ready as one state.
#[test]
fn random_changes_while_the_guest_gives_devices_back() {
    random_rounds(true);
}

fn random_rounds(uses_hotplug: bool) {
    let number = |name: &str, default: u64| {
        let value = std::env::var(name).ok();
        value.map_or(default, |value| value.parse().unwrap())
    };
    let rounds = number("TIVISOR_CHANGE_ROUNDS", 3);
    let steps = number("TIVISOR_CHANGE_STEPS", 60);
    let first = number("TIVISOR_CHANGE_SEED", 1);
    for seed in first..first + rounds {
        println!("seed {seed}");
        random_round(seed, steps, uses_hotplug);
    }
}

/// Runs until the flag says that the round is over.
type ThreadOfTest = Box<dyn FnOnce(&View, &AtomicBool) + Send>;

fn random_round(seed: u64, steps: u64, uses_hotplug: bool) {
    let machine = TestMachine::new();
    let guest = &machine.guest.choice.uses_hotplug;
    guest.store(uses_hotplug, SeqCst);
    *machine.wishes.delays_io.lock().unwrap() = Some(Random(!seed));
    let is_over = Arc::new(AtomicBool::new(false));
    // Whoever fails must not leave the others alone forever.
    let (sender, ended) = std::sync::mpsc::channel();
    let begin = |f: ThreadOfTest| {
        let (machine, is_over, sender) =
            (machine.view.clone(), Arc::clone(&is_over), sender.clone());
        thread::spawn(move || {
            f(&machine, &is_over);
            sender.send(()).unwrap();
        });
    };
    for port in PORTS {
        begin(Box::new(move |machine, is_over| {
            change_randomly(machine, port, seed, is_over);
        }));
    }
    // As vCPUs do it.
    begin(Box::new(|machine, is_over| {
        while !is_over.load(SeqCst) {
            read_registers(machine);
        }
    }));
    let mut random = Random(seed);
    let handle = machine.handle();
    for step in 0..steps {
        let what = random.within(0..8);
        let timeout = match random.one_in(4) {
            true => Duration::from_micros(random.within(0..20_000)),
            false => TIMEOUT,
        };
        println!("step {step}: {what}, {timeout:?}");
        // Each can fail, because of the short time or because of the others.
        match what {
            0 | 1 => drop(handle.pause(timeout)),
            2 | 3 => {
                let files = &machine.files;
                // Nobody changes the devices of a saved VM.
                if let Ok(saved) = handle.save(&files.borrow(), timeout, &never) {
                    assert!(!machine.has_detached());
                    let devices = machine.devices();
                    machine.check_files(&saved, &devices);
                    assert_eq!(machine.devices(), devices);
                }
            }
            4..=6 => drop(handle.resume(timeout)),
            _ => {
                if random.one_in(3) {
                    drop(handle.reset());
                }
            }
        }
        thread::sleep(Duration::from_micros(random.within(0..3000)));
        machine.check_mistakes();
    }
    is_over.store(true, SeqCst);
    // Whatever waits can go on now.
    wait_until("the VM runs", || {
        let _ = handle.resume(TIMEOUT);
        handle.state() == VmState::Running
    });
    for _ in 0..3 {
        ended.recv_timeout(TIMEOUT).expect("a thread has not ended");
    }
    // The last step can be a reset that is not done yet.
    machine.guest.assert_works();
    if uses_hotplug {
        // Whatever came before, the guest still can give everything back.
        wait_until("the guest has given all back", || {
            machine.devices().is_empty()
        });
        guest.store(false, SeqCst);
        // Each vCPU may still do what it was told last.
        machine.save().unwrap();
        handle.resume(TIMEOUT).unwrap();
        machine.guest.assert_works();
        for port in PORTS {
            machine.change(port, true);
        }
    }
    // Such a VM cannot be saved until the devices are gone.
    let devices = machine.devices();
    machine.check(&devices);
    for (slot, function) in machine.functions() {
        if function.detached_since().is_some() {
            drop(function);
            machine.change(slot.device(), false);
        }
    }
    let devices = machine.devices();
    let saved = machine.save().unwrap();
    machine.check_files(&saved, &devices);
    handle.resume(TIMEOUT).unwrap();
    machine.check(&devices);
    machine.end();
}

fn change_randomly(machine: &View, port: u8, seed: u64, is_over: &AtomicBool) {
    let mut random = Random(seed << 8 | u64::from(port));
    let mut ends = BTreeMap::<&str, u32>::new();
    while !is_over.load(SeqCst) {
        let what = random.within(0..6);
        let is_add = what < 3;
        // If the VM is reset after this, it does not get the device.
        let boot = machine.boot();
        let wanted = match is_add {
            true => {
                let Some(memory) = machine.ram.lock().unwrap().upgrade() else {
                    continue;
                };
                Wanted::Add(vec![Walker::new(&memory, port, &machine.wishes)])
            }
            false if what == 3 => Wanted::Remove,
            // Its I/O can need up to 2 ms.
            false => Wanted::Detach(Duration::from_micros(random.within(0..4000))),
        };
        let Ok(result) = machine.handle().change_device(port, wanted, boot) else {
            *ends.entry("refused at once").or_default() += 1;
            thread::sleep(Duration::from_micros(200));
            continue;
        };
        if random.one_in(5) {
            machine.handle().cancel_device_change(port);
        }
        let end = match result.recv_timeout(TIMEOUT).expect("the change has no end") {
            ChangeEnd::Added => "added",
            ChangeEnd::Removed(_) => "removed",
            ChangeEnd::Detached(_) => "detached",
            ChangeEnd::PassedOn(_) => unreachable!("only without a machine"),
            ChangeEnd::NotMade(NotMade::Refused(NotChanged::Stopped), _) => {
                panic!("a change has begun while the devices were stopped")
            }
            ChangeEnd::NotMade(NotMade::Refused(_), _) => "refused",
            ChangeEnd::NotMade(NotMade::Canceled, _) => "canceled",
            ChangeEnd::NotMade(NotMade::TimedOut, Wanted::Detach(_)) => "too late",
            ChangeEnd::NotMade(NotMade::Reset, _) => "reset",
            ChangeEnd::NotMade(reason, _) => panic!("{reason:?}"),
        };
        *ends.entry(end).or_default() += 1;
        thread::sleep(Duration::from_micros(random.within(0..500)));
    }
    println!("port {port}: {ends:?}");
}

/// Reads the IDs behind both ports, which are those of the device there or ones.
fn read_registers(machine: &View) {
    let source = match &machine.handle().0.lock().phase {
        Phase::Running { source, .. } => source.devices.clone(),
        _ => return,
    };
    let Ok(Some(root)) = source.root() else {
        return;
    };
    let registers = Mmconfig(root);
    for (bus, port) in (1..).zip(PORTS) {
        let mut data = [0xff; 4];
        assert_eq!(registers.read(bus << 20, &mut data), None);
        let id = u32::from_le_bytes(data);
        assert!(id == !0 || id == u32::from(port) << 16 | 0x1234, "{id:#x}");
        // It does nothing, but looks at everything that a write needs.
        let _ = registers.write(bus << 20 | 0x3c, &[0]);
    }
}

/// The guest gives a device back while the operator pauses the VM, when changes wait already. It does not
/// wait for the end of the pause. The change of the operator is over, because the device is gone.
#[test]
fn a_guest_that_gives_a_device_back_is_faster_than_a_change_that_waits() {
    for saves in [false, true] {
        let machine = TestMachine::new();
        let handle = machine.handle().clone();
        // A mistake of the operator: there is a device.
        let wanted = Walker::without_ram(&machine.memory(), 7, &machine.wishes);
        let wanted = Wanted::Add(vec![Arc::new(wanted)]);
        let (view, choice) = (machine.view.clone(), Arc::clone(&machine.guest.choice));
        let is_done = Rc::new(Cell::new(false));
        let for_hook = Rc::clone(&is_done);
        hook::set(Point::PauseWanted, move || {
            let boot = view.boot();
            let change = |port, wanted| handle.change_device(port, wanted, boot).unwrap();
            let [removal, addition] = [change(6, Wanted::Remove), change(7, wanted)];
            thread::sleep(WATCH);
            assert_eq!(view.devices(), PORTS);
            choice.uses_hotplug.store(true, SeqCst);
            check_made(removal, false);
            check_given_back(&addition, true, NotMade::Refused(NotChanged::InUse));
            assert_eq!(view.devices(), []);
            choice.uses_hotplug.store(false, SeqCst);
            for_hook.set(true);
        });
        let handle = machine.handle();
        if saves {
            let saved = machine.save().unwrap();
            machine.check_files(&saved, &[]);
        } else {
            handle.pause(TIMEOUT).unwrap();
        }
        assert!(is_done.get());
        handle.resume(TIMEOUT).unwrap();
        machine.check(&[]);
        for port in PORTS {
            machine.change(port, true);
        }
        machine.check(&PORTS);
        machine.end();
    }
}

/// A vCPU can still write while the VM is reset or ends, or while its device goes already. Nothing
/// happens then, and the next VM has its devices.
#[test]
fn a_guest_cannot_give_a_device_back_that_is_not_its_own_any_more() {
    let machine = TestMachine::new();
    let handle = machine.handle();
    let give_back = || handle.0.begin_removal_by_guest(6, None).map(drop);
    let (result, io) = begin_removal(&machine, 6);
    assert_eq!(give_back(), None);
    io.complete();
    check_made(result, false);
    machine.change(6, true);

    let creation = machine.guest.choice.creation.lock().unwrap();
    handle.reset().unwrap();
    assert_eq!(give_back(), None);
    drop(creation);
    machine.check(&PORTS);

    // The first one has it, until it has ended.
    let change = handle.0.begin_removal_by_guest(6, None).unwrap();
    assert_eq!(give_back(), None);
    drop(change);
    assert_eq!(give_back(), Some(()));
    machine.check(&PORTS);
    assert!(handle.end());
    assert_eq!(give_back(), None);
    machine.guest.wait_for_end();
}

/// The process never forgets what a removed disk has lost, also if only an earlier VM knew it.
#[test]
fn writes_that_were_lost_before_are_known_when_the_device_is_gone() {
    let machine = TestMachine::new();
    let handle = machine.handle();
    let gate = machine.remove_but_hang(Hangs::Close, true);
    // The others are gone.
    machine.wishes.lost.store(2, SeqCst);
    let slots = |ports: &[u8]| -> Vec<_> {
        let slots = ports.iter().map(|port| PciSlot::behind_port(*port, 0));
        slots.collect()
    };
    assert_eq!(handle.failed_writes().removed, slots(&[]));
    handle.reset().unwrap();
    machine.guest.assert_works();
    gate.store(false, SeqCst);
    machine.wishes.holds_file_of.store(0, SeqCst);
    wait_until("the port is free", || machine.running().is_empty());
    assert_eq!(handle.failed_writes().removed, slots(&[6]));
    let handle = handle.clone();
    machine.end();
    assert_eq!(handle.failed_writes().removed, slots(&[6]));
}

/// The guest can give a disk back whose writes fail while somebody ends the VM. Then only one of the two
/// is told: a second warning would look like another loss. The disks of `run/defects/end.rs` show the
/// warnings and the exit code for each list.
#[test]
fn a_write_is_lost_only_once_at_the_end() {
    let machine = TestMachine::new();
    let handle = machine.handle().clone();
    let [six, seven, eight] = [6, 7, 8].map(|port| PciSlot::behind_port(port, 0));
    // Another disk was there before.
    handle.0.has_lost_writes(seven);
    machine.add_disk(7).pause_vm(&machine);
    machine.add_disk(6).fail();
    wait_until("both wait", || {
        handle.failed_writes().waiting == [six, seven]
    });
    let mut expected = FailedWrites {
        waiting: vec![six, seven],
        removed: vec![seven],
        ..FailedWrites::default()
    };
    assert_eq!(handle.failed_writes(), expected);
    assert!(handle.end());
    for slot in [six, seven, eight] {
        handle.0.has_lost_writes(slot);
    }
    expected.removed.push(eight);
    assert_eq!(handle.failed_writes(), expected);
    machine.guest.wait_for_end();
    assert_eq!(handle.failed_writes(), expected);
}

/// The rest of a removed device can end after the VM. Whoever waits for its file is then the last one who
/// can tell what was lost. This is only about removed devices.
#[test]
fn what_goes_wrong_after_the_end_is_told_before_the_files_are_free() {
    let (test, machines) = TestMachine::with_machine();
    let handle = test.handle().clone();
    let reporter_of = |port| {
        let functions = test.functions();
        assert!(functions.iter().any(|(slot, _)| slot.device() == port));
        test.add_disk(port).0
    };
    let (removed, other) = (reporter_of(6), reporter_of(7));
    test.wishes.flush_fails.store(true, SeqCst);
    test.wishes.lost.store(1, SeqCst);
    let (_result, io) = begin_removal(&test, 6);
    assert!(handle.end());
    test.guest.wait_for_end();
    let mut machine = machines.recv().unwrap();
    test.disk_errors();
    assert_eq!(handle.failed_writes(), FailedWrites::default());

    removed.report_disk_error("too late".into());
    other.report_disk_error("not removed".into());
    let result = machine.wait_until_unused(Duration::ZERO);
    assert!(matches!(result, Err(MachineError::IoNotFinished { .. })));
    // It is the same as the last look, so it does not wait for the next one.
    assert_eq!(test.disk_errors(), [(6, "too late".into())]);
    io.complete();
    machine.wait_until_unused(TIMEOUT).unwrap();
    let errors = test.disk_errors();
    let [(6, error)] = &errors[..] else {
        panic!("{errors:?}");
    };
    assert!(error.contains("after its removal"), "{error}");
    let slot = PciSlot::behind_port(6, 0);
    assert_eq!(handle.failed_writes().removed, [slot]);
    // Nothing is told twice.
    machine.wait_until_unused(TIMEOUT).unwrap();
    assert_eq!(test.disk_errors(), []);
}

/// Something can go wrong with a device of the last VM just before the next one is announced. If that one
/// is paused, nothing else wakes its control thread.
#[test]
fn an_event_before_the_vm_is_announced_does_not_wait_for_another_request() {
    let choice = super::pause::Choice::new(false);
    let (machine, _ram, events) =
        busy_machine_with(&choice, |_| Arc::new(super::pause::Function::new()));
    let handle = machine.handle();
    machine.pause_at_start();
    let event = Event::DiskError {
        slot: PciSlot::behind_port(6, 0),
        error: "from the last VM".into(),
    };
    let expected = event.clone();
    let result = super::restore::run_with(machine, Point::Announced, move |handle| {
        handle.0.report(event);
    });
    wait_until("the event", || events.try_iter().any(|e| e == expected));
    assert_eq!(handle.status().pause_reasons, PauseReasons::OPERATOR);
    assert!(handle.end());
    super::restore::ended(&result);
}

/// Lets a device go on whose drop hangs.
struct OpenAtTheEnd(Arc<AtomicBool>);

impl Drop for OpenAtTheEnd {
    fn drop(&mut self) {
        self.0.store(false, SeqCst);
    }
}

/// Who has asked for a new device can have stopped waiting for the result. The control thread then must
/// not drop a device that was refused, because that can take long.
#[test]
fn a_refused_device_that_nobody_wants_delays_nothing() {
    #[derive(Debug, Clone, Copy)]
    enum Why {
        InUse,
        NoPort,
        /// The guest has given the device back that was there.
        Guest,
    }
    for why in [Why::InUse, Why::NoPort, Why::Guest] {
        println!("{why:?}");
        let (machine, machines) = TestMachine::with_machine();
        let handle = machine.handle();
        let port = if let Why::NoPort = why { 9 } else { 6 };
        let gate = Arc::new(AtomicBool::new(true));
        // If the test fails, the machine can end nevertheless.
        let _open = OpenAtTheEnd(Arc::clone(&gate));
        let wanted = || {
            let mut walker = Walker::without_ram(&machine.memory(), port, &machine.wishes);
            walker.hangs = Some(Arc::clone(&gate));
            Wanted::Add(vec![Arc::new(walker)])
        };
        let (wanted, boot) = (wanted(), machine.boot());
        // The devices that were there really are removed, and would tell this.
        if !matches!(why, Why::Guest) {
            machine.wishes.flush_fails.store(true, SeqCst);
            machine.wishes.lost.store(1, SeqCst);
        }
        if let Why::Guest = why {
            let (handle, choice) = (handle.clone(), Arc::clone(&machine.guest.choice));
            let view = machine.view.clone();
            hook::set(Point::PauseWanted, move || {
                drop(handle.change_device(port, wanted, boot).unwrap());
                choice.uses_hotplug.store(true, SeqCst);
                wait_until("the guest gives both back", || view.devices().is_empty());
                choice.uses_hotplug.store(false, SeqCst);
            });
            machine.handle().pause(TIMEOUT).unwrap();
        } else {
            drop(handle.change_device(port, wanted, boot).unwrap());
        }
        let with_files = || {
            let state = machine.handle().0.lock();
            Vec::from_iter(state.changes.with_files())
        };
        // The device that the guest has given back can have the same port, and its clean-up takes time.
        wait_until("only this one is left", || {
            with_files() == [port] && machine.running().is_empty()
        });
        machine.wait_for_control();
        assert_eq!(machine.running(), []);
        // Neither the port nor a save has to do with it.
        if let Why::Guest = why {
            handle.resume(TIMEOUT).unwrap();
            machine.change(6, true);
            machine.change(7, true);
        }
        machine.check(&PORTS);
        machine.save().unwrap();
        handle.resume(TIMEOUT).unwrap();
        machine.check(&PORTS);

        assert!(handle.end());
        machine.guest.wait_for_end();
        let mut ended = machines.recv().unwrap();
        let slot = PciSlot::behind_port(port, 0);
        wait_until("the VM is gone", || {
            matches!(ended.wait_until_unused(WATCH),
                Err(MachineError::IoNotFinished { slots }) if slots == [slot])
        });
        gate.store(false, SeqCst);
        ended.wait_until_unused(TIMEOUT).unwrap();
        assert_eq!(with_files(), []);
        // The operator would believe that this is about the device that works.
        let is_wrong =
            |event: &Event| matches!(event, Event::DiskError { .. } | Event::IoNotFinished { .. });
        let wrong = Vec::from_iter(machine.guest.events.try_iter().filter(is_wrong));
        assert!(wrong.is_empty(), "{wrong:?}");
        assert_eq!(handle.failed_writes(), FailedWrites::default());
    }
}

/// The first VM after a restore is made in another way than the others, but it has the same ports.
#[test]
fn a_restored_vm_does_not_wait_for_a_removed_device() {
    let config = |ram: &Ram| {
        let text = Text::default();
        let (mut config, newest) = (letters_config(&text), Arc::clone(ram));
        config.add_devices = Box::new(move |vm, root, _| {
            *newest.lock().unwrap() = Arc::downgrade(&vm.ram());
            root.add_hotplug_port(6, vec![])?;
            Ok(())
        });
        (config, text)
    };
    let (ram, files) = (Ram::default(), Files::new());
    let (new, text) = config(&ram);
    let machine = Machine::new(Host::open().unwrap(), new).unwrap();
    let handle = machine.handle();
    let result = super::pause::run(machine);
    wait_until("the guest runs", || text.len() > 10);
    handle.save(&files.borrow(), TIMEOUT, &never).unwrap();
    assert!(handle.end());
    super::pause::assert_requested(&result);

    let saved = SavedVm {
        state: SavedState::read_from_file(&files.state).unwrap(),
        ram: &files.ram,
        generation_id: OnRestore::New,
        waits: false,
        time: GuestTime::Saved,
    };
    let machine =
        Machine::restore(Host::open().unwrap(), config(&ram).0, saved, &|| false).unwrap();
    let handle = machine.handle();
    let result = super::pause::run(machine);
    wait_until("the machine runs", || handle.has_started());
    let wait_for_control = || {
        let vcpus = handle.0.lock().announced_vcpus().cloned();
        vcpus
            .unwrap()
            .wait_for_control(Some(Instant::now() + TIMEOUT))
            .unwrap();
    };
    let gate = Arc::new(AtomicBool::new(false));
    let _open = OpenAtTheEnd(Arc::clone(&gate));
    let memory = ram.lock().unwrap().upgrade().expect("there is a VM");
    let mut walker = Walker::without_ram(&memory, 6, &Arc::default());
    drop(memory);
    walker.hangs = Some(Arc::clone(&gate));
    let is_there = Arc::new(walker);
    let device = Arc::downgrade(&is_there);
    let added = handle.change_device(6, Wanted::Add(vec![is_there]), 0);
    check_made(added.unwrap(), true);
    // Only now, so that a refused one does not hang here.
    gate.store(true, SeqCst);
    let removed = handle.change_device(6, Wanted::Remove, 0).unwrap();
    wait_until("the device goes", || device.strong_count() == 0);
    wait_for_control();
    assert!(matches!(removed.try_recv(), Err(TryRecvError::Empty)));
    gate.store(false, SeqCst);
    check_made(removed, false);
    assert!(handle.end());
    super::pause::assert_requested(&result);
}

/// There is no thread that could drop the device, so the control thread must not get it.
#[test]
fn a_vm_without_ports_for_hotplug_refuses_a_device_at_once() {
    let choice = super::pause::Choice::new(false);
    let (machine, ram, _events) =
        busy_machine_with(&choice, |_| Arc::new(super::pause::Function::new()));
    let handle = machine.handle();
    let result = super::pause::run(machine);
    wait_until("the machine runs", || handle.has_started());
    let memory = ram.lock().unwrap().upgrade().expect("there is a VM");
    let walker = Walker::new(&memory, 6, &Arc::default());
    drop(memory);
    let answer = handle
        .change_device(6, Wanted::Add(vec![walker]), 0)
        .unwrap();
    let is_expected = matches!(
        answer.try_recv(),
        Ok(ChangeEnd::NotMade(
            NotMade::Refused(NotChanged::NoPort),
            Wanted::Add(_)
        ))
    );
    assert!(is_expected);
    assert!(handle.end());
    super::pause::assert_requested(&result);
}

/// Everybody learns that the VM has failed before the changes are given back: if nobody waits for one, its
/// device is dropped here, and that can take long.
#[test]
fn the_failure_is_known_before_a_device_is_dropped() {
    let machine = TestMachine::with_failure_timeout(Duration::MAX);
    machine.change(6, false);
    let mut walker = Walker::without_ram(&machine.memory(), 6, &machine.wishes);
    let gate = Arc::new(AtomicBool::new(true));
    walker.hangs = Some(Arc::clone(&gate));
    let wanted = Wanted::Add(vec![Arc::new(walker)]);
    let (handle, boot) = (machine.handle().clone(), machine.boot());
    let choice = Arc::clone(&machine.guest.choice);
    hook::set(Point::PauseWanted, move || {
        drop(handle.change_device(6, wanted, boot).unwrap());
        let (sender, steps) = std::sync::mpsc::channel();
        let waiter = thread::spawn(move || {
            let mut state = handle.0.lock();
            sender.send(()).unwrap();
            while !matches!(state.phase, Phase::Failed { .. }) {
                // Without a repetition: this is about the one who tells it.
                let limit = Duration::from_secs(20);
                let (next, wait) = handle.0.changed.wait_timeout(state, limit).unwrap();
                if wait.timed_out() {
                    return false;
                }
                state = next;
            }
            true
        });
        // It has the lock until it waits.
        steps.recv().unwrap();
        *choice.random.lock().unwrap() = Box::new(|| panic!("a part of the test"));
        let was_told = waiter.join().unwrap();
        gate.store(false, SeqCst);
        assert!(was_told);
    });
    let handle = machine.handle();
    assert!(handle.pause(TIMEOUT).is_err());
    let random = &machine.guest.choice.random;
    random.clear_poison();
    *random.lock().unwrap() = Box::new(crate::device_state::random_numbers(7));
    handle.reset().unwrap();
    machine.check(&PORTS);
    machine.end();
}
