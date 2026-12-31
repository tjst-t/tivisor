//! The end and the reset of a real VM, while the kernel works on a request of its disk.

use std::sync::OnceLock;
use std::sync::mpsc::Receiver;

use super::disk::{Call, DIRECT, FakeHost, options, unblock_at_the_end};
use super::requests::LoneDisk;
use super::*;
use crate::bus::ConfigChange;
use crate::config_space::{ConfigSpace, Decoding, Identity};
use crate::control::{ResetReason, WaitCause};
use crate::devices::Health;
use crate::host_work::{IoCompletion, StopCompletion};
use crate::linux::{self, Kernel};
use crate::machine::{AddDevices, BootSource, Config, End, Machine, MachineError, MachineHandle};
use crate::pci::{PciFunction, SlowOperations};
use crate::seccomp::tests::THREADS_LEFT;
use crate::topology::Topology;

/// The machine waits this long for I/O, so everything that does not wait for it must be
/// much faster.
const IO_TIMEOUT: Duration = Duration::from_secs(30);

/// A machine whose guest does nothing, and its events.
pub(super) fn machine(add_devices: AddDevices) -> (Receiver<Event>, Machine) {
    let (events, machine) = try_machine(add_devices);
    (events, machine.unwrap())
}

fn try_machine(add_devices: AddDevices) -> (Receiver<Event>, Result<Machine, MachineError>) {
    // The entry point is in the kernel, after the setup sectors.
    const SETUP: usize = 3 * 512;
    const JUMP_TO_ITSELF: [u8; 2] = [0xeb, 0xfe];
    let mut kernel = linux::tests::image();
    kernel[SETUP..].as_chunks_mut().0.fill(JUMP_TO_ITSELF);
    let boot = BootSource::Kernel(Kernel::new(kernel));
    let (sender, events) = mpsc::channel();
    let mut config = Config::new(Topology::one_package(1), 64 << 20, boot, Duration::ZERO);
    config.add_devices = add_devices;
    config.on_event = Box::new(move |_, event| {
        let _ = sender.send(event);
    });
    let host = crate::host::Host::open().unwrap();
    (events, Machine::new(host, config))
}

/// A machine whose guest does nothing. Each VM has a disk with one request in flight, whose
/// bus master bit stays on.
struct Guest {
    /// The disk of each VM.
    disks: Receiver<Arc<DiskState>>,
    events: Receiver<Event>,
    handle: MachineHandle,
}

impl Guest {
    fn create() -> (Self, Machine) {
        let (sender, disks) = mpsc::channel();
        let (events, machine) = machine(Box::new(move |vm, root, _| {
            let ((description, create), state) = Disk::device();
            let device = VirtioPci::new(pci::Host::of(vm), &description, create)?;
            // The test does what the driver would do.
            let disk = LoneDisk::from((device, state));
            disk.begin_request();
            root.add(SLOT, disk.device)?;
            sender.send(disk.state)?;
            Ok(())
        }));
        let handle = machine.handle();
        let guest = Self {
            disks,
            events,
            handle,
        };
        (guest, machine)
    }

    /// Waits for the next VM, which has begun its I/O already. Returns its disk.
    fn wait_for_start(&self) -> Arc<DiskState> {
        while !matches!(self.event(), Event::Started { .. }) {}
        // Until the VM runs, which is soon after the event, a reset has no effect.
        let deadline = Instant::now() + TIMEOUT;
        while self.handle.press_power_button().is_err() {
            assert!(Instant::now() < deadline, "the VM does not run");
            std::thread::sleep(Duration::from_millis(1));
        }
        self.disks.try_recv().unwrap()
    }

    fn event(&self) -> Event {
        self.events.recv_timeout(TIMEOUT).unwrap()
    }

    /// Runs the machine while `act` controls it.
    fn run(&self, machine: &mut Machine, act: impl FnOnce()) -> Result<End, MachineError> {
        std::thread::scope(|scope| {
            let running = scope.spawn(|| machine.run());
            // A failed test must not wait for the guest.
            let guard = OnDrop(|| {
                self.handle.end();
            });
            act();
            std::mem::forget(guard);
            running.join().unwrap()
        })
    }

    /// Ends the machine. Returns how long that took.
    fn end(&self) -> Instant {
        assert!(self.handle.end());
        Instant::now()
    }
}

#[track_caller]
fn assert_no_wait(start: Instant) {
    let time = start.elapsed();
    println!("ended after {time:?}");
    assert!(time < IO_TIMEOUT / 2, "{time:?}");
}

#[test]
fn a_vm_can_be_ended_while_io_is_in_flight() {
    let (guest, mut machine) = Guest::create();
    let mut first = None;
    let mut ended = None;
    let result = guest.run(&mut machine, || {
        first = Some(guest.wait_for_start());
        ended = Some(guest.end());
    });
    assert_no_wait(ended.unwrap());
    assert_eq!(result.unwrap(), End::Requested);

    // The caller can find out whether the disk is still in use, and is the only one to know.
    for _ in 0..2 {
        let error = machine.wait_until_unused(WATCH).unwrap_err();
        assert!(
            matches!(&error, MachineError::IoNotFinished { slots } if *slots == [PCI_SLOT]),
            "{error}"
        );
    }
    assert!(guest.events.try_recv().is_err());
    let first = first.unwrap();
    first.finish_one();
    machine.wait_until_unused(Duration::MAX).unwrap();

    // The power can be turned on again.
    let result = guest.run(&mut machine, || {
        guest.wait_for_start();
        guest.end();
    });
    assert_eq!(result.unwrap(), End::Requested);
}

#[test]
fn a_reset_waits_for_io_and_can_be_ended() {
    let (guest, mut machine) = Guest::create();
    let mut ended = None;
    let result = guest.run(&mut machine, || {
        let first = guest.wait_for_start();
        guest.handle.reset().unwrap();
        std::thread::sleep(4 * WATCH);
        assert!(guest.disks.try_recv().is_err(), "there is a second VM");
        first.finish_one();
        // Only after the last request of the old VM.
        assert_eq!(guest.event(), Event::Reset(ResetReason::Operator));
        guest.wait_for_start();

        guest.handle.reset().unwrap();
        // An end that comes before the reset has begun would be the only thing that happens.
        wait_until("the second reset begins", || {
            guest.handle.reset_statistics().count == 2
        });
        std::thread::sleep(4 * WATCH);
        assert!(guest.disks.try_recv().is_err(), "there is a third VM");
        ended = Some(guest.end());
    });
    assert_no_wait(ended.unwrap());
    assert_eq!(result.unwrap(), End::Requested);
    assert_eq!(guest.handle.reset_statistics().count, 2);
}

/// The host has no space for a write whose VM has ended. The event comes before that of the reset,
/// but the request is gone, so there is nothing to try again.
#[test]
fn a_disk_does_not_wait_for_a_write_of_an_ended_vm() {
    // The header with the address, the length, the flags and the next descriptor, the data, and
    // the status.
    const PARTS: [(u64, u32, u16, u16); 3] = [
        (0x10_8000, 16, 1, 1),
        (0x10_9000, 512, 1, 2),
        (0x10_a000, 1, 2, 0),
    ];
    const WRITE: u8 = 1;
    let host = FakeHost::new(DIRECT);
    let _unblock = unblock_at_the_end(&host);
    host.block();
    host.lock().full = true;
    let disk = host.disk(DiskOptions::default());
    let for_devices = disk.clone();
    let mut is_first = true;
    let (sender, trackers) = mpsc::channel();
    let (events, mut machine) = machine(Box::new(move |vm, root, _| {
        let device = for_devices.connect(|description, create| {
            VirtioPci::new(pci::Host::of(vm), description, create)
        })?;
        if is_first {
            is_first = false;
            sender.send(device.io_for_test().clone())?;
            let driver = LoneDisk::from((Arc::clone(&device), Arc::default()));
            let memory = device.memory_for_test();
            memory.guest_write(PARTS[0].0, &[WRITE]);
            for (place, (address, len, flags, next)) in (0x10_0000..).step_by(16).zip(PARTS) {
                memory.guest_write(place, &address.to_le_bytes());
                memory.guest_write(place + 8, &len.to_le_bytes());
                memory.guest_store_u16(place + 12, flags);
                memory.guest_store_u16(place + 14, next);
            }
            memory.guest_store_u16(0x10_4002, 1);
            driver.write(pci::NOTIFY, &[0, 0]);
        }
        root.add(SLOT, device)?;
        Ok(())
    }));
    let handle = machine.handle();
    let next = || events.recv_timeout(TIMEOUT).unwrap();
    std::thread::scope(|scope| {
        let running = scope.spawn(|| machine.run());
        let _end = OnDrop(|| {
            handle.end();
        });
        wait_until("the write", || host.lock().blocked == 1);
        while !matches!(next(), Event::Started { .. }) {}
        // Until the VM runs, a reset has no effect.
        wait_until("the VM runs", || handle.press_power_button().is_ok());
        handle.reset().unwrap();
        let tracker: IoTracker = trackers.recv_timeout(TIMEOUT).unwrap();
        wait_until("the end of the VM", || tracker.keep_vm().is_none());
        assert!(!disk.is_waiting());
        host.unblock();
        let event = next();
        let cause = WaitCause::NoSpace;
        assert!(
            matches!(event, Event::DiskWaits { slot: PCI_SLOT, cause: c, .. } if c == cause),
            "{event:?}"
        );
        assert_eq!(next(), Event::Reset(ResetReason::Operator));
        assert!(!disk.is_waiting());
        assert!(!disk.retry());
        host.lock().full = false;
        while !matches!(next(), Event::Started { .. }) {}
        assert!(!disk.retry());
        assert!(handle.end());
        assert_eq!(running.join().unwrap().unwrap(), End::Requested);
    });
    assert_eq!(host.calls(), [Call::Write(0, 512)]);
}

/// The first attempt fails after 30 seconds. Nobody has waited for the I/O since.
#[test]
fn a_reset_can_be_tried_again_after_late_io() {
    let (guest, mut machine) = Guest::create();
    let mut first = None;
    let mut reset = None;
    let result = guest.run(&mut machine, || {
        first = Some(guest.wait_for_start());
        reset = Some(Instant::now());
        guest.handle.reset().unwrap();
        assert_eq!(guest.event(), Event::IoNotFinished { slot: SLOT.into() });
    });
    assert!(reset.unwrap().elapsed() >= IO_TIMEOUT);
    let error = result.unwrap_err();
    assert!(
        matches!(&error, MachineError::IoNotFinished { slots } if *slots == [PCI_SLOT]),
        "{error}"
    );
    let first = first.unwrap();
    first.finish_one();
    let result = guest.run(&mut machine, || {
        guest.wait_for_start();
        guest.end();
    });
    assert_eq!(result.unwrap(), End::Requested);
}

/// Another process or VM may get the disk as soon as nobody waits any more.
#[test]
fn a_vm_that_has_not_run_can_be_in_use_too() {
    // The threads of the disk need a moment to end, so one attempt would not show much.
    for round in 0..60 {
        let host = FakeHost::new(DIRECT);
        let disk = host.disk(options());
        let file = disk.file_for_test();
        let (_events, mut machine) = machine(Box::new(move |vm, root, _| {
            let host = pci::Host::of(vm);
            let device =
                disk.connect(|description, create| VirtioPci::new(host, description, create))?;
            root.add(SLOT, device)?;
            Ok(())
        }));
        if round % 2 == 0 {
            machine.handle().end();
            assert_eq!(machine.run().unwrap(), End::Requested);
        }
        machine.wait_until_unused(TIMEOUT).unwrap();
        // This has the last reference that is not one of a VM.
        drop(machine);
        assert!(file.upgrade().is_none(), "the file is still in use");
    }
}

/// The host refuses one thread after the other, at the start and at a reset. Nothing keeps the disk
/// and the interface, so another VM can use them.
#[test]
fn a_vm_that_gets_too_few_threads_leaves_its_devices() {
    for is_reset in [false, true] {
        let mut missing = Vec::new();
        for left in 0.. {
            let host = FakeHost::new(DIRECT);
            let (disk, nic) = (host.disk(options()), super::net::unused_nic());
            let (file, tap) = (disk.file_for_test(), nic.file_for_test());
            let mut vms = 0;
            let add_devices = Box::new(move |vm: &_, root: &mut PciRoot, _: &mut _| {
                vms += 1;
                if vms == if is_reset { 2 } else { 1 } {
                    THREADS_LEFT.set(left);
                }
                let device = |host| {
                    disk.connect(|description, create| VirtioPci::new(host, description, create))
                };
                let result = VirtioPci::rng(vm).and_then(|rng| {
                    Ok((rng, device(pci::Host::of(vm))?, VirtioPci::nic(vm, &nic)?))
                });
                THREADS_LEFT.set(usize::MAX);
                let (rng, disk, nic) = result?;
                for (slot, device) in (SLOT..).zip([rng, disk, nic]) {
                    root.add(slot, device)?;
                }
                Ok(())
            });
            let (events, machine) = try_machine(add_devices);
            let error = match machine {
                Err(error) => error,
                Ok(mut machine) => {
                    let handle = machine.handle();
                    let thread = std::thread::spawn(move || (machine.run(), machine));
                    let starts = |event: Result<_, ()>| matches!(event, Ok(Event::Started { .. }));
                    while !starts(events.recv_timeout(TIMEOUT).map_err(|_| ())) {}
                    if is_reset {
                        // Right after the event, the first VM still counts as the new one.
                        wait_until("a reset", || handle.reset().is_ok_and(|boot| boot > 0));
                        wait_until("the next VM", || {
                            thread.is_finished() || starts(events.try_recv().map_err(|_| ()))
                        });
                    }
                    // Without an effect after an error.
                    handle.end();
                    let (result, mut machine) = thread.join().unwrap();
                    machine.wait_until_unused(TIMEOUT).unwrap();
                    match result {
                        Ok(_) => break,
                        Err(error) => error,
                    }
                }
            };
            // The threads that the host did create need a moment to end.
            wait_until("the disk and the interface", || {
                file.strong_count() + tap.strong_count() == 0
            });
            let error = error.to_string();
            assert!(error.contains("`pids.max`"), "{error}");
            let (_, name) = error.split_once("the thread `").unwrap();
            missing.push(name.split_once('`').unwrap().0.to_owned());
        }
        missing.dedup();
        assert_eq!(missing, ["virtio", "disk", "virtio", "nic", "virtio-nic"]);
    }
}

/// The check itself has its tests in `net/socket.rs`.
#[test]
fn a_second_device_for_an_interface_is_refused() {
    let (nic, refused) = (super::net::unused_nic(), Arc::new(OnceLock::new()));
    let result = Arc::clone(&refused);
    let (_events, _machine) = machine(Box::new(move |vm, root, _| {
        root.add(SLOT, VirtioPci::nic(vm, &nic)?)?;
        let second = VirtioPci::nic(vm, &nic).map(drop);
        result.set(second.unwrap_err().kind()).unwrap();
        Ok(())
    }));
    assert_eq!(refused.get(), Some(&io::ErrorKind::AlreadyExists));
}

/// The same for a disk: two devices would keep its file open for each other after a removal.
#[test]
fn a_second_device_for_a_disk_is_refused() {
    let host = FakeHost::new(DIRECT);
    let [disk, other] = [&host, &FakeHost::new(DIRECT)].map(|host| host.disk(options()));
    let (_events, _machine) = machine(Box::new(move |vm, root, _| {
        let is_known = |disk: &crate::virtio::Disk| {
            // A clone is the same disk.
            let error = VirtioPci::disk(vm, &disk.clone()).map(drop).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::AlreadyExists, "{error}");
        };
        root.add(SLOT + 1, VirtioPci::disk(vm, &other)?)?;
        THREADS_LEFT.set(0);
        let result = VirtioPci::disk(vm, &disk).map(drop);
        THREADS_LEFT.set(usize::MAX);
        let error = result.unwrap_err();
        assert_ne!(error.kind(), io::ErrorKind::AlreadyExists, "{error}");
        is_known(&other);
        root.add(SLOT, VirtioPci::disk(vm, &disk)?)?;
        for _ in 0..2 {
            is_known(&disk);
            is_known(&other);
        }
        Ok(())
    }));
}

/// An interface whose device could not be created can be added again. But the attempt to add another
/// device for one that has a device changes nothing.
#[test]
fn an_interface_without_a_device_can_be_added_again() {
    let [nic, other] = super::net::unused_nics();
    let (_events, _machine) = machine(Box::new(move |vm, root, _| {
        let is_known = |nic| {
            let error = VirtioPci::nic(vm, nic).map(drop).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        };
        root.add(SLOT + 1, VirtioPci::nic(vm, &other)?)?;
        for left in 0..2 {
            THREADS_LEFT.set(left);
            let result = VirtioPci::nic(vm, &nic).map(drop);
            THREADS_LEFT.set(usize::MAX);
            let error = result.unwrap_err();
            assert_ne!(error.kind(), io::ErrorKind::AlreadyExists, "{error}");
            // The failure does not make the VM forget an interface that has a device.
            is_known(&other);
        }
        root.add(SLOT, VirtioPci::nic(vm, &nic)?)?;
        for _ in 0..2 {
            is_known(&nic);
        }
        Ok(())
    }));
}

/// The request to end is for `run`, which has not been called yet.
#[test]
fn the_wait_for_a_vm_that_has_not_run_lasts_although_the_end_was_requested() {
    let (guest, mut machine) = Guest::create();
    let first = guest.disks.try_recv().unwrap();
    guest.end();
    let start = Instant::now();
    let error = machine.wait_until_unused(WATCH).unwrap_err();
    assert!(matches!(error, MachineError::StillInUse), "{error}");
    assert!(start.elapsed() >= WATCH, "{:?}", start.elapsed());
    first.finish_one();
    machine.wait_until_unused(TIMEOUT).unwrap();
    // It is not forgotten.
    assert_eq!(machine.run().unwrap(), End::Requested);
    assert!(guest.disks.try_recv().is_err(), "there is a second VM");
}

#[test]
fn a_machine_can_run_after_its_first_vm_was_freed() {
    let (guest, mut machine) = Guest::create();
    let first = guest.disks.try_recv().unwrap();
    // The device has begun a request, which no real one does before the guest runs.
    let error = machine.wait_until_unused(WATCH).unwrap_err();
    assert!(matches!(error, MachineError::StillInUse), "{error}");
    first.finish_one();
    machine.wait_until_unused(TIMEOUT).unwrap();
    assert!(guest.disks.try_recv().is_err(), "there is a second VM");
    let result = guest.run(&mut machine, || {
        guest.wait_for_start();
        guest.end();
    });
    assert_eq!(result.unwrap(), End::Requested);
}

/// Ends the VM while somebody looks at its devices, who then has the last reference to them.
struct EndsTheVm {
    handle: Arc<OnceLock<MachineHandle>>,
    has_ended: Arc<Mutex<Receiver<()>>>,
}

impl PciFunction for EndsTheVm {
    fn config_read(&self, _: usize, _: &mut [u8]) {}
    fn config_write(&self, _: usize, _: &[u8]) -> Option<ConfigChange> {
        None
    }
    fn decoding(&self) -> Decoding {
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
    fn health(&self) -> Health {
        assert!(self.handle.get().unwrap().end());
        let has_ended = self.has_ended.lock().unwrap();
        has_ended.recv_timeout(TIMEOUT).unwrap();
        Health::Works
    }
}

/// Another system call would end the process.
#[test]
fn the_thread_of_the_api_can_free_the_devices() {
    let host = FakeHost::new(DIRECT);
    let disk = host.disk(options());
    let for_handle = Arc::<OnceLock<_>>::default();
    let (sender, has_ended) = mpsc::channel();
    let has_ended = Arc::new(Mutex::new(has_ended));
    let for_vm = Arc::clone(&for_handle);
    let (vms, all) = mpsc::channel();
    let (events, mut machine) = machine(Box::new(move |vm, root, _| {
        root.add(SLOT, VirtioPci::rng(vm)?)?;
        let device = disk.connect(|description, create| {
            VirtioPci::new(pci::Host::of(vm), description, create)
        })?;
        vms.send(Arc::downgrade(&device))?;
        root.add(SLOT + 1, device)?;
        root.add(
            SLOT + 2,
            Arc::new(EndsTheVm {
                handle: Arc::clone(&for_vm),
                has_ended: Arc::clone(&has_ended),
            }),
        )?;
        Ok(())
    }));
    let handle = machine.handle();
    assert!(for_handle.set(handle.clone()).is_ok());
    let for_end = handle.clone();
    std::thread::scope(|scope| {
        let _end = OnDrop(|| {
            for_end.end();
        });
        scope.spawn(move || {
            assert_eq!(machine.run().unwrap(), End::Requested);
            sender.send(()).unwrap();
        });
        // The host can cause others before it.
        let next = || events.recv_timeout(TIMEOUT).unwrap();
        while !matches!(next(), Event::Started { .. }) {}
        let device = all.recv_timeout(TIMEOUT).unwrap();
        let for_thread = Weak::clone(&device);
        let asking = crate::seccomp::spawn("test", crate::api::control::allowed(), move || {
            let status = handle.status();
            (status.devices.len(), for_thread.strong_count())
        });
        assert_eq!(asking.unwrap().join().unwrap(), (4, 0));
    });
}
