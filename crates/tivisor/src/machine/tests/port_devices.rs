//! Devices that come and go behind the ports of a machine: with real disks, and a guest that does its part
//! only when the test wants it (chapters 3, 4 and 6 in `07-hotplug.md`). `hotplug_linux` has a real guest.

use std::mem;
use std::os::fd::OwnedFd;
use std::sync::OnceLock;
use std::sync::atomic::Ordering::SeqCst;
use std::sync::mpsc::{Receiver, TryRecvError, channel};

use super::hook::{self, Point};
use super::pause::{ALLOW_EVENT, GIVE_BACK, TO_GIVE_BACK, run, wait_until};
use super::save::{Files, Guest, TIMEOUT};
use super::*;
use crate::clock::GuestTime;
use crate::device_files::DeviceFiles;
use crate::device_names::DeviceNames;
use crate::hotplug::ready_tests::{
    NOT_CREATED, disk, is_locked, new_file, open_again, wait_until_unlocked,
};
use crate::hotplug::{Flushed, PortDevice, ReadyDevice, Removed};
use crate::machine::HotplugConfig;
use crate::machine::devices::{Failure, Listener, Phase as JobPhase, Refusal, Step};
use crate::machine::port_devices::NotRequested;
use crate::pci::PciFunction;
use crate::root_port::HotplugPortState;
use crate::saved::SavedState;
use crate::virtio::tests::net::unused_nic;
use crate::virtio::{Disk, DiskOptions};
use crate::virtqueue::Random;
use crate::vmgenid::OnRestore;

/// Has a disk from the start, if the test wants that.
pub(super) const FIRST: u8 = 6;
/// Is empty at the start.
pub(super) const SECOND: u8 = 7;
/// Never ends by itself.
pub(super) const LONG: Duration = Duration::from_secs(3600);
/// How long to watch something that must not happen.
const WATCH: Duration = Duration::from_millis(5);

/// What somebody learns who has asked for a change.
pub(super) struct Steps(Receiver<Step<Removed>>);

impl Steps {
    pub(super) fn new() -> (Listener<Removed>, Self) {
        let (sender, steps) = channel();
        let listener = move |step| {
            let _ = sender.send(step);
        };
        (Box::new(listener), Self(steps))
    }

    #[track_caller]
    fn expect(&self, expected: Step<Removed>) {
        assert_eq!(self.0.recv_timeout(TIMEOUT), Ok(expected));
    }

    #[track_caller]
    pub(super) fn expect_phases(&self, phases: &[JobPhase]) {
        for phase in phases {
            self.expect(Step::Phase(*phase));
        }
    }

    /// Nothing follows.
    #[track_caller]
    pub(super) fn expect_end(self, expected: Step<Removed>) {
        self.expect(expected);
        assert!(self.0.recv_timeout(TIMEOUT).is_err(), "the last step");
    }

    /// The disk is gone, and nothing of it is lost.
    #[track_caller]
    pub(super) fn expect_removed(self) {
        let removed = Removed {
            flushed: Flushed::Done,
            lost: Default::default(),
        };
        self.expect_end(Step::Removed(removed));
    }

    #[track_caller]
    fn expect_failure(self) -> Failure {
        loop {
            match self.0.recv_timeout(TIMEOUT).unwrap() {
                Step::Phase(_) => {}
                Step::Failed(failure) => return failure,
                step => panic!("{step:?}"),
            }
        }
    }

    #[track_caller]
    fn expect_nothing(&self) {
        assert!(self.0.recv_timeout(WATCH).is_err());
    }
}

struct TestMachine {
    guest: Guest,
    saved: Files,
    files: DeviceFiles,
    names: DeviceNames,
    /// What [`FIRST`] has at the start of the process.
    first: Option<OwnedFd>,
}

fn open_disk(file: &OwnedFd) -> Disk {
    let file = open_again(file, false);
    // SAFETY: the descriptor is open.
    let result = unsafe {
        let fd = std::os::fd::AsRawFd::as_raw_fd(&file);
        libc::fcntl(fd, libc::F_SETFL, libc::O_RDWR | libc::O_DIRECT)
    };
    assert_eq!(result, 0);
    Disk::new(file, DiskOptions::default()).unwrap()
}

/// The ports of a process with this disk.
pub(super) fn hotplug(first: Option<&OwnedFd>) -> HotplugConfig {
    let config = HotplugConfig::default();
    let device = first.map(|file| PortDevice {
        ready: ReadyDevice::from_disk(open_disk(file), &config.files).unwrap(),
        name: config.names.add(PciSlot::behind_port(FIRST, 0), "first"),
    });
    HotplugConfig {
        ports: vec![(FIRST, device), (SECOND, None)],
        ..config
    }
}

impl TestMachine {
    fn new() -> Self {
        Self::with(true, |_| {})
    }

    fn with(has_first: bool, change: impl FnOnce(&mut Config)) -> Self {
        let first = has_first.then(new_file);
        Self::made_with(first, change, Guest::new_machine, run)
    }

    fn made_with(
        first: Option<OwnedFd>,
        change: impl FnOnce(&mut Config),
        make: impl FnOnce(Config) -> Machine,
        run: impl FnOnce(Machine) -> Receiver<Result<End, MachineError>>,
    ) -> Self {
        let hotplug = hotplug(first.as_ref());
        let (files, names) = (hotplug.files.clone(), hotplug.names.clone());
        let guest = Guest::made_with(
            |config| {
                config.hotplug = hotplug;
                change(config);
            },
            make,
            run,
        );
        Self {
            guest,
            saved: Files::new(),
            files,
            names,
            first,
        }
    }

    /// Ends this VM and continues from its saved state, with these disks behind the two ports.
    fn restore(self, disks: [Option<&OwnedFd>; 2]) -> Self {
        let Self { guest, saved, .. } = self;
        guest.save(&saved).unwrap();
        guest.end();
        for file in disks.iter().flatten() {
            wait_until_unlocked(file);
        }
        let state = SavedState::read_from_file(&saved.state).unwrap();
        let config = HotplugConfig::default();
        let mut ports = Vec::new();
        for (port, file) in [FIRST, SECOND].into_iter().zip(disks) {
            let device = file.map(|file| PortDevice {
                ready: ReadyDevice::from_disk(open_disk(file), &config.files).unwrap(),
                name: config.names.add(PciSlot::behind_port(port, 0), "restored"),
            });
            ports.push((port, device));
        }
        let hotplug = HotplugConfig { ports, ..config };
        let (files, names) = (hotplug.files.clone(), hotplug.names.clone());
        let restore = |config| {
            let saved = SavedVm {
                state,
                ram: &saved.ram,
                generation_id: OnRestore::New,
                waits: false,
                time: GuestTime::Saved,
            };
            Machine::restore(Host::open().unwrap(), config, saved, &|| false).unwrap()
        };
        let guest = Guest::made_with(|config| config.hotplug = hotplug, restore, run);
        Self {
            guest,
            saved: Files::new(),
            files,
            names,
            first: None,
        }
    }

    fn handle(&self) -> &MachineHandle {
        &self.guest.handle
    }

    fn try_add(
        &self,
        port: u8,
        file: &OwnedFd,
        name: &str,
        limit: Duration,
    ) -> Result<Steps, NotRequested> {
        let (listener, steps) = Steps::new();
        let device = disk(open_again(file, false), false);
        let name = self.names.reserve(name);
        let result = self
            .handle()
            .add_device(port, device, name, limit, listener);
        result.map(|()| steps).map_err(|(e, _)| e)
    }

    /// The check has ended.
    #[track_caller]
    fn add(&self, port: u8, limit: Duration) -> (OwnedFd, Steps) {
        let file = new_file();
        let steps = self.try_add(port, &file, "new", limit).unwrap();
        steps.expect_phases(&[JobPhase::Checking]);
        (file, steps)
    }

    #[track_caller]
    fn remove(&self, port: u8, limit: Duration) -> Steps {
        let (listener, steps) = Steps::new();
        self.handle().remove_device(port, limit, listener).unwrap();
        steps.expect_phases(&[JobPhase::WaitingForResume]);
        steps
    }

    /// The guest does this once.
    fn order(&self, order: u8) {
        self.guest.choice.orders.lock().unwrap().push_back(order);
    }

    #[track_caller]
    fn allow_event(&self) {
        self.order(ALLOW_EVENT);
        wait_until("the guest is ready", || self.state(FIRST).guest_was_ready);
    }

    /// The guest uses the device behind this port, as a driver does.
    #[track_caller]
    fn use_device(&self, port: u8) {
        let function = self.functions().into_iter().find(|(p, _)| *p == port);
        let (_, function) = function.expect("there is a device");
        let _ = function.config_write(4, &[0b10]);
        // The write of a vCPU would pass the change on.
        let vcpus = self.handle().0.lock().announced_vcpus().cloned();
        vcpus.unwrap().look_at_device_changes();
    }

    fn give_back(&self, port: u8) {
        let bit = 1u32 << port;
        let memory = self.guest.memory();
        memory.write(TO_GIVE_BACK, &bit.to_le_bytes()).unwrap();
        self.order(GIVE_BACK);
    }

    fn root(&self) -> Arc<PciRoot> {
        let source = match &self.handle().0.lock().phase {
            Phase::Running { source, .. } => Arc::clone(source),
            _ => panic!("there is no VM"),
        };
        source.devices.root().unwrap().unwrap()
    }

    fn state(&self, port: u8) -> HotplugPortState {
        self.root().hotplug().port_state(port)
    }

    fn functions(&self) -> Vec<(u8, Arc<dyn PciFunction>)> {
        let root = self.root();
        let list = root.list();
        let behind = list.functions().filter(|(s, _)| s.function().is_some());
        let mut all: Vec<_> = behind.map(|(s, f)| (s.device(), Arc::clone(f))).collect();
        // The list has them in the order in which they came.
        all.sort_by_key(|(port, _)| *port);
        all
    }

    /// The ports with a device, and its name.
    #[track_caller]
    fn expect_devices(&self, expected: &[(u8, &str)]) {
        let ports: Vec<_> = self.functions().iter().map(|(port, _)| *port).collect();
        let names = self.names.all().into_iter();
        let mut names: Vec<_> = names.map(|(slot, d)| (slot.device(), d.id)).collect();
        names.sort_unstable();
        let expected_ports: Vec<_> = expected.iter().map(|(port, _)| *port).collect();
        assert_eq!(ports, expected_ports);
        let names: Vec<_> = names.iter().map(|(port, id)| (*port, &id[..])).collect();
        assert_eq!(names, expected);
    }

    /// The operator resets the VM, and the next one runs.
    #[track_caller]
    fn reset(&self) {
        let boot = self.handle().reset().unwrap();
        self.wait_for_boot(boot);
        self.guest.assert_works();
    }

    #[track_caller]
    fn wait_for_boot(&self, boot: u64) {
        wait_until("the VM is reset", || {
            // The names of the devices come just before everybody knows of the VM.
            let state = self.handle().0.lock();
            state.statistics.count == boot && state.announced_vcpus().is_some()
        });
    }

    /// The machine ends, and nobody has any file any more.
    #[track_caller]
    fn end(self) {
        let Self { guest, files, .. } = self;
        guest.end();
        wait_until("all files are closed", || files.len() == 0);
    }

    #[track_caller]
    fn expect_all_closed(&self) {
        wait_until("all files are closed", || self.files.len() == 0);
    }
}

/// What a test can have before it begins. The guest has never allowed the event.
#[derive(Debug, Clone, Copy)]
enum Beginning {
    New,
    Reset,
    Restored,
}

const BEGINNINGS: [Beginning; 3] = [Beginning::New, Beginning::Reset, Beginning::Restored];

/// With a disk behind [`FIRST`], which this also returns.
fn begun(way: Beginning) -> (TestMachine, OwnedFd) {
    println!("{way:?}");
    let mut machine = TestMachine::new();
    let file = machine.first.take().unwrap();
    let machine = match way {
        Beginning::New => machine,
        Beginning::Reset => {
            machine.reset();
            machine
        }
        Beginning::Restored => machine.restore([Some(&file), None]),
    };
    assert!(is_locked(&file));
    (machine, file)
}

/// The usual way of a device: in, in use, out again. The same disk can come again, and nothing adds up.
#[test]
fn a_device_comes_and_goes() {
    use JobPhase::*;
    for way in BEGINNINGS {
        let (machine, first) = begun(way);
        let first_name = machine.names.all()[0].1.id.clone();
        let (file, steps) = machine.add(SECOND, LONG);
        steps.expect_phases(&[WaitingForOs]);
        assert!(is_locked(&file));
        assert_eq!(machine.files.len(), 2);
        // Nobody else can have the port or the disk.
        let again = machine.try_add(SECOND, &new_file(), "other", LONG);
        assert!(matches!(again, Err(NotRequested::Port(Refusal::InUse))));
        machine.expect_devices(&[(FIRST, &first_name)]);
        machine.allow_event();
        steps.expect_phases(&[WaitingForGuest]);
        // The step comes before the device.
        wait_until("the device is there", || machine.functions().len() == 2);
        wait_until("it has its name", || machine.names.all().len() == 2);
        machine.expect_devices(&[(FIRST, &first_name), (SECOND, "new")]);
        steps.expect_nothing();
        machine.use_device(SECOND);
        steps.expect_end(Step::Added);

        for round in 0..3 {
            let steps = machine.remove(SECOND, LONG);
            steps.expect_phases(&[WaitingForGuest]);
            wait_until("the guest knows", || machine.state(SECOND).is_removing);
            let (listener, _) = Steps::new();
            let again = machine.handle().remove_device(SECOND, LONG, listener);
            assert!(matches!(again, Err(NotRequested::Port(Refusal::InUse))));
            assert!(is_locked(&file));
            machine.give_back(SECOND);
            steps.expect_phases(&[Destroying]);
            steps.expect_removed();
            machine.expect_devices(&[(FIRST, &first_name)]);
            assert_eq!(machine.files.len(), 1);
            wait_until_unlocked(&file);

            let steps = machine.try_add(SECOND, &file, "again", LONG).unwrap();
            steps.expect_phases(&[Checking, WaitingForGuest]);
            wait_until("the device is there", || machine.functions().len() == 2);
            machine.use_device(SECOND);
            steps.expect_end(Step::Added);
            machine.expect_devices(&[(FIRST, &first_name), (SECOND, "again")]);
            if round == 1 {
                // It is there without the event.
                machine.reset();
                machine.expect_devices(&[(FIRST, &first_name), (SECOND, "again")]);
                machine.allow_event();
            }
        }
        assert!(is_locked(&first));
        machine.guest.assert_works();
        machine.end();
        for file in [first, file] {
            wait_until_unlocked(&file);
        }
    }
}

/// A guest gives a device back that nobody has asked for, before it has used it or after that.
#[test]
fn a_guest_gives_a_device_back_by_itself() {
    use JobPhase::*;
    let machine = TestMachine::with(false, |_| {});
    machine.allow_event();
    let (file, steps) = machine.add(SECOND, LONG);
    steps.expect_phases(&[WaitingForGuest]);
    wait_until("the device is there", || machine.functions().len() == 1);
    machine.give_back(SECOND);
    steps.expect_end(Step::Failed(Failure::RemovedByGuest));
    wait_until_unlocked(&file);
    wait_until("the port is free", || {
        !matches!(
            machine.try_add(SECOND, &file, "again", LONG),
            Err(NotRequested::Port(Refusal::InUse))
        )
    });
    // This is the one that has just begun.
    wait_until("the device is there", || machine.functions().len() == 1);
    machine.use_device(SECOND);
    wait_until("nobody waits for it", || {
        let (listener, steps) = Steps::new();
        let result = machine.handle().remove_device(SECOND, LONG, listener);
        std::mem::forget(steps);
        result.is_ok()
    });
    machine.give_back(SECOND);
    machine.expect_all_closed();
    machine.end();
}

/// A reset gives the next VM what has come until then, and takes what somebody wants back, whether the
/// guest knows of it or the VM was paused.
#[test]
fn a_reset_makes_the_changes_that_wait() {
    use JobPhase::*;
    for is_paused in [false, true] {
        for way in BEGINNINGS {
            println!("paused: {is_paused}");
            let (machine, first) = begun(way);
            let handle = machine.handle();
            if is_paused {
                handle.pause(TIMEOUT).unwrap();
            }
            let (_file, added) = machine.add(SECOND, LONG);
            added.expect_phases(&[match is_paused {
                true => WaitingForResume,
                false => WaitingForOs,
            }]);
            let removed = machine.remove(FIRST, LONG);
            if is_paused {
                removed.expect_nothing();
                assert!(!machine.state(FIRST).is_removing);
            } else {
                removed.expect_phases(&[WaitingForGuest]);
                wait_until("the guest knows", || machine.state(FIRST).is_removing);
            }
            let boot = handle.reset().unwrap();
            machine.wait_for_boot(boot);
            added.expect_phases(&[WaitingForGuest]);
            removed.expect_phases(&[Destroying]);
            removed.expect_removed();
            machine.expect_devices(&[(SECOND, "new")]);
            wait_until_unlocked(&first);
            if is_paused {
                assert_eq!(handle.state(), VmState::Paused);
                handle.resume(TIMEOUT).unwrap();
            }
            machine.allow_event();
            machine.use_device(SECOND);
            added.expect_end(Step::Added);
            machine.end();
        }
    }
}

/// From the start of a pause and of a save until the VM continues, nothing changes, and then everything
/// does in its order.
#[test]
fn changes_wait_for_the_end_of_a_pause() {
    use JobPhase::*;
    for saves in [false, true] {
        let (machine, first) = begun(Beginning::New);
        machine.allow_event();
        let handle = machine.handle();
        // Somebody waits for the guest before the pause, and for nothing else.
        let removed = machine.remove(FIRST, LONG);
        removed.expect_phases(&[WaitingForGuest]);
        wait_until("the guest knows", || machine.state(FIRST).is_removing);
        if saves {
            let saved = machine.guest.save(&machine.saved).unwrap();
            let (state, _) = machine.saved.check(&saved);
            let ports: Vec<_> = state.contents.pci.hotplug_ports().collect();
            assert!(ports[0].1.is_removing);
        } else {
            handle.pause(TIMEOUT).unwrap();
        }
        let (_file, added) = machine.add(SECOND, LONG);
        added.expect_phases(&[WaitingForResume]);
        added.expect_nothing();
        removed.expect_nothing();
        machine.expect_devices(&[(FIRST, "first")]);
        handle.resume(TIMEOUT).unwrap();
        added.expect_phases(&[WaitingForGuest]);
        wait_until("the device is there", || machine.functions().len() == 2);
        machine.use_device(SECOND);
        added.expect_end(Step::Added);
        machine.give_back(FIRST);
        removed.expect_phases(&[Destroying]);
        removed.expect_removed();
        wait_until_unlocked(&first);
        // One that waits for the guest already has to wait for the pause too.
        let (_, steps) = machine.add(FIRST, LONG);
        steps.expect_phases(&[WaitingForGuest]);
        machine.end();
    }
}

/// What was asked for before the pause, but could not begin, tells that it waits for something else now.
#[test]
fn a_pause_is_a_phase_of_what_waits_for_the_guest_to_start() {
    use JobPhase::*;
    let machine = TestMachine::new();
    let (_file, steps) = machine.add(SECOND, LONG);
    steps.expect_phases(&[WaitingForOs]);
    // A pause can take long, so this is known before its end.
    let (sender, seen) = channel();
    let steps = Arc::new(Mutex::new(steps));
    let for_hook = Arc::clone(&steps);
    hook::set(Point::PauseWanted, move || {
        let _ = sender.send(for_hook.lock().unwrap().0.try_recv());
    });
    machine.handle().pause(TIMEOUT).unwrap();
    assert_eq!(seen.try_recv(), Ok(Ok(Step::Phase(WaitingForResume))));
    let steps = steps.lock().unwrap();
    steps.expect_nothing();
    machine.handle().resume(TIMEOUT).unwrap();
    steps.expect_phases(&[WaitingForOs]);
    machine.end();
}

/// The change begins when its reason to wait is gone, also if the guest then does nothing that the control
/// thread has to look at.
#[test]
fn a_change_does_not_need_a_busy_guest() {
    use JobPhase::*;
    let handle = Arc::new(OnceLock::<MachineHandle>::new());
    let (sender, requested) = channel();
    let (listener, removed) = Steps::new();
    let mut listener = Some(listener);
    let for_event = Arc::clone(&handle);
    let machine = TestMachine::with(true, |config| {
        let mut on_event = mem::replace(&mut config.on_event, Box::new(|_, _| {}));
        config.on_event = Box::new(move |count, event| {
            // The VM has its devices already, but nobody can change it yet.
            if matches!(event, Event::Started { .. })
                && let Some(handle) = for_event.get()
                && let Some(listener) = listener.take()
            {
                let _ = sender.send(handle.remove_device(FIRST, LONG, listener));
            }
            on_event(count, event);
        });
    });
    // All vCPUs only compute.
    *machine.guest.choice.random.lock().unwrap() = Box::new(|| 1);
    let (_file, added) = machine.add(SECOND, LONG);
    added.expect_phases(&[WaitingForOs]);
    added.expect_nothing();
    machine.allow_event();
    added.expect_phases(&[WaitingForGuest]);

    assert!(handle.set(machine.handle().clone()).is_ok());
    let boot = machine.handle().reset().unwrap();
    machine.wait_for_boot(boot);
    assert!(matches!(requested.recv_timeout(TIMEOUT), Ok(Ok(()))));
    removed.expect_phases(&[WaitingForResume, WaitingForGuest]);
    wait_until("the guest knows", || machine.state(FIRST).is_removing);
    machine.end();
}

/// A guest that never does its part. If it has never seen the device, nothing is left of it. Otherwise it
/// keeps what it has, and can still do its part later.
#[test]
fn a_job_ends_when_the_guest_takes_too_long() {
    use JobPhase::*;
    const SHORT: Duration = Duration::from_millis(300);
    let machine = TestMachine::new();
    let start = Instant::now();
    let (file, steps) = machine.add(SECOND, SHORT);
    steps.expect_phases(&[WaitingForOs]);
    steps.expect_end(Step::Failed(Failure::GuestNotStarted));
    assert!(start.elapsed() >= SHORT);
    wait_until_unlocked(&file);
    assert_eq!(machine.files.len(), 1);

    machine.allow_event();
    machine.expect_devices(&[(FIRST, "first")]);
    let start = Instant::now();
    let steps = machine.try_add(SECOND, &file, "late", SHORT).unwrap();
    steps.expect_phases(&[Checking, WaitingForGuest]);
    steps.expect_end(Step::Failed(Failure::GuestDidNotRespond));
    assert!(start.elapsed() >= SHORT);
    machine.expect_devices(&[(FIRST, "first"), (SECOND, "late")]);

    for _ in 0..2 {
        let steps = machine.remove(FIRST, SHORT);
        steps.expect_phases(&[WaitingForGuest]);
        steps.expect_end(Step::Failed(Failure::GuestDidNotRespond));
        assert!(machine.state(FIRST).is_removing);
    }
    machine.give_back(FIRST);
    wait_until_unlocked(machine.first.as_ref().unwrap());
    wait_until("the name is gone", || machine.names.all().len() == 1);
    machine.expect_devices(&[(SECOND, "late")]);
    machine.end();
}

/// The time of a paused VM is not the time of its guest.
#[test]
fn a_pause_takes_no_time_from_the_guest() {
    const SHORT: Duration = Duration::from_millis(300);
    let machine = TestMachine::new();
    let (_file, added) = machine.add(SECOND, LONG);
    let removed = machine.remove(FIRST, SHORT);
    removed.expect_phases(&[JobPhase::WaitingForGuest]);
    machine.handle().pause(TIMEOUT).unwrap();
    thread::sleep(SHORT * 3);
    removed.expect_nothing();
    machine.handle().resume(TIMEOUT).unwrap();
    removed.expect_end(Step::Failed(Failure::GuestDidNotRespond));
    drop(added);
    machine.end();
}

/// The host needs time to create the next VM, and the guest can do nothing in it.
#[test]
fn the_creation_of_a_vm_takes_no_time_from_the_guest() {
    // The VM before the reset counts for a second at least.
    const LIMIT: Duration = Duration::from_secs(3);
    let machine = TestMachine::new();
    let (_file, added) = machine.add(SECOND, LIMIT);
    added.expect_phases(&[JobPhase::WaitingForOs]);
    let creation = machine.guest.choice.creation.lock().unwrap();
    let boot = machine.handle().reset().unwrap();
    thread::sleep(LIMIT + Duration::from_millis(500));
    let steps: Vec<_> = added.0.try_iter().collect();
    let has_ended = steps.iter().any(|step| !matches!(step, Step::Phase(_)));
    assert!(!has_ended, "{steps:?}");
    drop(creation);
    machine.wait_for_boot(boot);
    let failure = added.expect_failure();
    assert_eq!(failure, Failure::GuestDidNotRespond);
    machine.end();
}

/// A guest that does everything that it can do again and again. It cannot make the deadline later, and no
/// work piles up for it.
#[test]
fn a_busy_guest_cannot_delay_the_deadline() {
    const LIMIT: Duration = Duration::from_secs(3);
    for resets in [false, true] {
        let machine = TestMachine::new();
        let choice = &machine.guest.choice;
        // It gives nothing back, but asks for that all the time.
        machine.guest.memory().write(TO_GIVE_BACK, &[0; 4]).unwrap();
        // After a reset, the guest has all devices to give back.
        choice.uses_hotplug.store(!resets, SeqCst);
        let start = Instant::now();
        let steps = machine.remove(FIRST, LIMIT);
        steps.expect_phases(&[JobPhase::WaitingForGuest]);
        if resets {
            // Not before the guest was asked, so that the phases are known. The reset takes the device.
            *choice.next_reset.lock().unwrap() = Some(Instant::now());
            steps.expect_phases(&[JobPhase::Destroying]);
            steps.expect_removed();
            let (_file, steps) = machine.add(SECOND, LIMIT);
            let failure = steps.expect_failure();
            assert_eq!(failure, Failure::GuestDidNotRespond);
        } else {
            steps.expect_end(Step::Failed(Failure::GuestDidNotRespond));
        }
        let time = start.elapsed();
        assert!(time >= LIMIT / 2, "{time:?}");
        // The machine can be slow.
        assert!(time < LIMIT * 10, "{time:?}");
        *choice.next_reset.lock().unwrap() = None;
        choice.uses_hotplug.store(false, SeqCst);
        machine.end();
    }
}

/// How a VM ends while changes wait.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Way {
    Fails,
    Ends,
    PowersOff,
}

/// All jobs end at once, and nothing that no guest has seen stays open. After a failure, the next VM has the
/// other devices.
#[test]
fn the_end_of_the_vm_ends_the_jobs() {
    use JobPhase::*;
    for way in [Way::Fails, Way::Ends, Way::PowersOff] {
        for is_ready in [false, true] {
            println!("{way:?}, ready: {is_ready}");
            let machine = TestMachine::with(true, |config| config.failure_timeout = LONG);
            let first = machine.first.as_ref().unwrap();
            if is_ready {
                machine.allow_event();
            }
            let (file, added) = machine.add(SECOND, LONG);
            added.expect_phases(&[match is_ready {
                true => WaitingForGuest,
                false => WaitingForOs,
            }]);
            if is_ready {
                wait_until("it has its name", || machine.names.all().len() == 2);
            }
            let removed = machine.remove(FIRST, LONG);
            removed.expect_phases(&[WaitingForGuest]);
            let expected = match way {
                Way::Fails => Step::Failed(Failure::VmFailed),
                Way::Ends | Way::PowersOff => Step::Ending,
            };
            match way {
                Way::Fails => {
                    let random = &machine.guest.choice.random;
                    *random.lock().unwrap() = Box::new(|| panic!("a part of the test"));
                }
                Way::Ends => {
                    // The VM cannot end yet, and the jobs do not wait for that.
                    let busy = machine.guest.choice.random.lock().unwrap();
                    assert!(machine.handle().end());
                    for steps in [&added, &removed] {
                        assert_eq!(steps.0.try_recv(), Ok(expected.clone()));
                        assert_eq!(steps.0.try_recv(), Err(TryRecvError::Disconnected));
                    }
                    drop(busy);
                }
                Way::PowersOff => machine.guest.choice.power_off.store(true, SeqCst),
            }
            if way != Way::Ends {
                added.expect_end(expected.clone());
                removed.expect_end(expected);
            }
            if !is_ready {
                wait_until_unlocked(&file);
            }
            if way != Way::Fails {
                machine.expect_all_closed();
                continue;
            }
            wait_until("the VM has failed", || {
                machine.handle().state() == VmState::Failed
            });
            let (listener, _) = Steps::new();
            let late = machine.handle().remove_device(FIRST, LONG, listener);
            let expected = OperationError::NotAllowed(VmState::Failed);
            assert!(matches!(late, Err(NotRequested::Vm(e)) if e == expected));
            assert_eq!(machine.files.len(), 1 + usize::from(is_ready));
            let random = &machine.guest.choice.random;
            random.clear_poison();
            *random.lock().unwrap() = Box::new(crate::device_state::random_numbers(7));
            machine.reset();
            // The guest was asked to give the first one back.
            wait_until("the last change ends", || {
                let state = machine.handle().0.lock();
                state.changes.running().count() == 0
            });
            wait_until_unlocked(first);
            match is_ready {
                true => machine.expect_devices(&[(SECOND, "new")]),
                false => machine.expect_devices(&[]),
            }
            machine.end();
        }
    }
}

/// The host cannot create the new device: while the VM runs, only the job fails. During a reset, the VM
/// fails, because its next guest would miss a device. Nothing of the new one is left then, so another
/// reset works.
#[test]
fn a_device_that_the_host_cannot_create_leaves_nothing() {
    let machine = TestMachine::with(true, |config| config.failure_timeout = LONG);
    for is_reset in [false, true] {
        let name = format!("not created, reset {is_reset}");
        NOT_CREATED.lock().unwrap().push(name.clone());
        if !is_reset {
            machine.allow_event();
        }
        let file = new_file();
        let steps = machine.try_add(SECOND, &file, &name, LONG).unwrap();
        if is_reset {
            steps.expect_phases(&[JobPhase::Checking, JobPhase::WaitingForOs]);
            machine.handle().reset().unwrap();
            assert_eq!(steps.expect_failure(), Failure::VmFailed);
            wait_until("the reset fails", || {
                machine.handle().state() == VmState::Failed
            });
        } else {
            let failure = steps.expect_failure();
            assert!(matches!(failure, Failure::NotCreated(_)), "{failure:?}");
        }
        wait_until_unlocked(&file);
        wait_until("only the first disk is there", || machine.files.len() == 1);
        // The next one begins without the event.
        machine.reset();
        machine.expect_devices(&[(FIRST, "first")]);
    }
    machine.end();
}

/// No machine, no files, also if the creation has come as far as the devices.
#[test]
fn a_machine_that_is_not_created_keeps_no_file() {
    let first = new_file();
    for fails in [false, true] {
        let mut hotplug = hotplug(Some(&first));
        let files = hotplug.files.clone();
        let device = hotplug.ports[0].1.as_mut().unwrap();
        device.name.id = format!("never created {fails}");
        if fails {
            NOT_CREATED.lock().unwrap().push(device.name.id.clone());
        }
        let mut config = super::config(&linux::tests::image(), b"");
        config.ram_allocation = RamAllocation::OnDemand;
        config.hotplug = hotplug;
        let result = Machine::new(Host::open().unwrap(), config);
        assert_eq!(result.is_err(), fails);
        assert_eq!(files.len(), usize::from(!fails));
        // Nobody has to run it, and somebody can still have a handle.
        let handle = result.map(|machine| machine.handle());
        wait_until("the disk is closed", || files.len() == 0);
        wait_until_unlocked(&first);
        drop(handle);
    }
}

/// The check fails for every usual reason, and because the addresses do not suffice. The VM does not notice
/// it, and the port is free again.
#[test]
fn a_device_that_cannot_be_used_is_closed() {
    let machine = TestMachine::new();
    machine.allow_event();
    let handle = machine.handle();
    let first = machine.first.as_ref().unwrap();
    let locked = new_file();
    let other = open_again(&locked, false);
    Disk::lock(std::os::fd::AsFd::as_fd(&other), false).unwrap();
    for (file, is_used) in [(first, true), (&locked, true), (&new_file(), false)] {
        if !is_used {
            let mut state = handle.0.lock();
            let (_, windows) = state.hotplug.addresses.as_mut().unwrap();
            (windows.memory_32, windows.memory_64) = (None, None);
        }
        let steps = machine.try_add(SECOND, file, "bad", LONG).unwrap();
        let failure = steps.expect_failure();
        let Failure::NotCreated(text) = failure else {
            panic!("{failure:?}");
        };
        println!("{text}");
        wait_until("the file is closed", || machine.files.len() == 1);
        assert_eq!(is_locked(file), is_used);
    }
    machine.expect_devices(&[(FIRST, "first")]);
    let no_port = machine.try_add(5, &new_file(), "no port", LONG);
    assert!(matches!(no_port, Err(NotRequested::Port(Refusal::NoPort))));
    machine.end();
}

/// The VM is reset while a check goes on. It does not wait for it, and the device comes to the next one.
#[test]
fn a_reset_does_not_wait_for_a_check() {
    use JobPhase::*;
    let machine = TestMachine::new();
    let file = new_file();
    // The check waits here for its registration.
    let list = machine.files.hold_for_test();
    let steps = machine.try_add(SECOND, &file, "new", LONG).unwrap();
    steps.expect_phases(&[Checking]);
    let boot = machine.handle().reset().unwrap();
    machine.wait_for_boot(boot);
    assert_eq!(machine.functions().len(), 1);
    drop(list);
    steps.expect_phases(&[WaitingForOs]);
    machine.allow_event();
    steps.expect_phases(&[WaitingForGuest]);
    wait_until("the device is there", || machine.functions().len() == 2);
    machine.use_device(SECOND);
    steps.expect_end(Step::Added);
    machine.end();
}

/// Everything goes on in a VM that was saved with a request to its guest, and is paused, reset or not.
#[test]
fn a_restored_vm_knows_what_its_guest_was_asked_for() {
    let mut machine = TestMachine::new();
    let first = machine.first.take().unwrap();
    machine.allow_event();
    let steps = machine.remove(FIRST, LONG);
    steps.expect_phases(&[JobPhase::WaitingForGuest]);
    wait_until("the guest knows", || machine.state(FIRST).is_removing);
    let machine = machine.restore([Some(&first), None]);
    steps.expect_end(Step::Ending);
    // Nobody waits for it, but it stays requested.
    assert!(machine.state(FIRST).is_removing);
    assert!(is_locked(&first));
    machine.reset();
    machine.expect_all_closed();
    wait_until_unlocked(&first);
    wait_until("the name is gone", || machine.names.all().is_empty());
    machine.expect_devices(&[]);
    machine.end();
}

/// A network interface also goes this way. Real taps need more rights than a test has.
#[test]
fn a_nic_from_the_start_comes_back() {
    let machine = TestMachine::with(false, |config| {
        let hotplug = &mut config.hotplug;
        let nic = ReadyDevice::from_nic(unused_nic(), false, &hotplug.files).unwrap();
        let slot = PciSlot::behind_port(SECOND, 0);
        hotplug.ports[1].1 = Some(PortDevice {
            ready: nic,
            name: hotplug.names.add(slot, "nic"),
        });
    });
    machine.expect_devices(&[(SECOND, "nic")]);
    machine.reset();
    machine.expect_devices(&[(SECOND, "nic")]);
    let steps = machine.remove(SECOND, LONG);
    steps.expect_phases(&[JobPhase::WaitingForGuest]);
    machine.give_back(SECOND);
    steps.expect_phases(&[JobPhase::Destroying]);
    let removed = Removed {
        flushed: Flushed::NotNeeded,
        lost: Default::default(),
    };
    steps.expect_end(Step::Removed(removed));
    machine.expect_devices(&[]);
    machine.end();
}

/// Whoever gets the steps has the lock of the machine. Without the check, this would hang.
#[test]
fn a_listener_that_uses_the_machine_is_found() {
    let machine = TestMachine::new();
    let handle = machine.handle().clone();
    let for_listener = handle.clone();
    let (sender, result) = channel();
    thread::spawn(move || {
        let add = std::panic::AssertUnwindSafe(|| {
            let listener = Box::new(move |_| {
                for_listener.state();
            });
            let _ = handle.remove_device(FIRST, LONG, listener);
        });
        sender.send(std::panic::catch_unwind(add)).unwrap();
    });
    let error = result.recv_timeout(TIMEOUT).expect("it does not hang");
    let error = error.unwrap_err();
    let text = error.downcast_ref::<String>().unwrap();
    assert!(text.contains("a listener uses the machine"), "{text}");
    machine.end();
}

/// Random requests of the operator and answers of the guest. Every job ends exactly once, no change is lost,
/// the names are those of the devices, and nothing stays open.
#[test]
fn random_changes_end_well() {
    for seed in 0..10 {
        random_round(seed, 60);
    }
}

fn random_round(seed: u64, steps: u32) {
    let mut random = Random(seed);
    println!("seed {seed}");
    let machine = TestMachine::with(seed.is_multiple_of(2), |_| {});
    let handle = machine.handle();
    let mut jobs: Vec<Steps> = Vec::new();
    let mut disks = Vec::new();
    let mut is_paused = false;
    for _ in 0..steps {
        let port = [FIRST, SECOND][random.within(0..2) as usize];
        let limit = [Duration::from_millis(20), LONG][random.within(0..2) as usize];
        match random.within(0..9) {
            0 | 1 => {
                let file = new_file();
                if let Ok(steps) = machine.try_add(port, &file, "random", limit) {
                    jobs.push(steps);
                    disks.push(file);
                }
            }
            2 => {
                let (listener, steps) = Steps::new();
                if handle.remove_device(port, limit, listener).is_ok() {
                    jobs.push(steps);
                }
            }
            3 if !is_paused => machine.allow_event(),
            4 if !is_paused => machine.give_back(port),
            5 => {
                let there = machine.functions();
                if there.iter().any(|(p, _)| *p == port) {
                    let (_, function) = there.into_iter().find(|(p, _)| *p == port).unwrap();
                    let _ = function.config_write(4, &[0b10]);
                }
            }
            6 => {
                let result = match is_paused {
                    true => handle.resume(TIMEOUT),
                    false => handle.pause(TIMEOUT),
                };
                result.unwrap();
                is_paused = !is_paused;
            }
            7 if random.within(0..3) == 0 => {
                let boot = handle.reset().unwrap();
                machine.wait_for_boot(boot);
            }
            _ => thread::sleep(Duration::from_micros(random.within(0..3000))),
        }
    }
    if is_paused {
        handle.resume(TIMEOUT).unwrap();
    }
    // Everything that has not been decided is decided now.
    machine.reset();
    wait_until("nothing goes on", || {
        let state = handle.0.lock();
        state.changes.running().count() == 0
    });
    let names = machine.names.all().into_iter();
    let mut names: Vec<_> = names.map(|(slot, _)| slot.device()).collect();
    names.sort_unstable();
    let ports: Vec<_> = machine.functions().iter().map(|(p, _)| *p).collect();
    assert_eq!(names, ports);
    wait_until("only these files are open", || {
        machine.files.len() == ports.len()
    });
    let files = disks.iter().filter(|file| is_locked(file)).count();
    println!("{} jobs, {files} disks at the end", jobs.len());
    machine.end();
    for steps in jobs {
        let all: Vec<_> = steps.0.iter().collect();
        let (last, others) = all.split_last().unwrap();
        assert!(!matches!(last, Step::Phase(_)), "{all:?}");
        assert!(
            others.iter().all(|s| matches!(s, Step::Phase(_))),
            "{all:?}"
        );
    }
    for file in &disks {
        wait_until_unlocked(file);
    }
}
