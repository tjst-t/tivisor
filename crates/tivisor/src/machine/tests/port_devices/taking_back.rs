//! The host takes the files of a device back, and somebody takes a change back (4.2, 5 and 6.3 in
//! `07-hotplug.md`).

use std::os::fd::AsRawFd;

use super::*;
use crate::hotplug::LostWrites;
use crate::machine::devices::{Cancel, MOST_UNSEEN};
use crate::virtio::WriteErrors;
use crate::virtio::tests::disk::in_machine::OutsideDriver;
use crate::virtio::tests::disk::{DIRECT, FakeHost, IO_ERROR, OK, unblock_at_the_end};

/// Shorter than any I/O that the test does not let end.
const SHORT: Duration = Duration::from_millis(50);

impl TestMachine {
    /// Asks for the removal of a device.
    #[track_caller]
    fn request(&self, port: u8, is_forced: bool, limit: Duration) -> (u64, Steps) {
        let (listener, steps) = Steps::new();
        let handle = self.handle();
        let number = match is_forced {
            true => handle.detach_device(port, limit, listener),
            false => handle.remove_device(port, limit, listener),
        };
        (number.unwrap(), steps)
    }

    /// As [`Self::try_add`], with the number of the job.
    fn add_numbered(&self, port: u8, file: &OwnedFd) -> Result<(u64, Steps), NotRequested> {
        self.add_opened(port, open_again(file, false))
    }

    fn add_opened(&self, port: u8, file: OwnedFd) -> Result<(u64, Steps), NotRequested> {
        let (listener, steps) = Steps::new();
        let device = disk(file, false);
        let name = self.names.reserve("new");
        let handle = self.handle();
        let result = handle.add_device(port, device, name, LONG, listener);
        result.map(|n| (n, steps)).map_err(|(e, _)| e)
    }

    /// With this disk of a host that the test controls behind [`FIRST`].
    fn with_host(host: &Arc<FakeHost>, options: DiskOptions) -> (Self, OwnedFd) {
        Self::with_host_and(host, options, |_| {})
    }

    fn with_host_and(
        host: &Arc<FakeHost>,
        options: DiskOptions,
        change: impl FnOnce(&mut Config),
    ) -> (Self, OwnedFd) {
        let file = new_file();
        let disk = host.disk_with_file(open_again(&file, false), options);
        let machine = Self::with(false, |config| {
            config.failure_timeout = LONG;
            let hotplug = &mut config.hotplug;
            let slot = PciSlot::behind_port(FIRST, 0);
            hotplug.ports[0].1 = Some(PortDevice {
                ready: ReadyDevice::from_disk(disk, &hotplug.files).unwrap(),
                name: hotplug.names.add(slot, "first"),
            });
            change(config);
        });
        assert!(is_locked(&file));
        (machine, file)
    }

    /// Somebody was told that the file is closed, so it must be at once. The registration tells it, because
    /// it ends after the close. A lock can still be there for a moment: other tests start programs, which
    /// have all files of this process until they begin.
    #[track_caller]
    fn expect_closed(&self, file: &OwnedFd) {
        let file = std::os::fd::AsFd::as_fd(file);
        let identity = Disk::check_received(file, false).unwrap().identity;
        assert!(!self.files.has_disk_for_test(identity), "it is still open");
        wait_until_unlocked(file);
    }

    fn ask(&self, change: crate::bus::ConfigChange) {
        let vcpus = self.handle().0.lock().announced_vcpus().cloned();
        vcpus.unwrap().request_for_test(change);
    }

    /// Starts the device behind [`FIRST`].
    fn driver(&self) -> OutsideDriver {
        let root = self.root();
        let list = root.list();
        let at = |slot: PciSlot| {
            let mut all = list.functions();
            all.find(|(s, _)| *s == slot).expect("it is there").1
        };
        let port = at(PciSlot::on_bus_0(FIRST));
        let function = at(PciSlot::behind_port(FIRST, 0));
        let memory = self.guest.memory();
        OutsideDriver::new(&**port, function, memory, |change| self.ask(change))
    }

    /// Adds a disk while nobody can register one. Returns when its check hangs there.
    #[track_caller]
    fn add_hanging(&self, port: u8, file: OwnedFd) -> (u64, Steps) {
        let before = self.files.disks_for_test();
        let (number, steps) = self.add_opened(port, file).unwrap();
        steps.expect_phases(&[JobPhase::Checking]);
        wait_until("the check hangs", || self.files.disks_for_test() > before);
        (number, steps)
    }

    /// Returns when the control thread has done what it could begin before.
    fn wait_for_control(&self) {
        self.ask(crate::bus::ConfigChange::UpdatePci(Some(0.into())));
    }

    fn running_changes(&self) -> usize {
        self.handle().0.lock().changes.running().count()
    }

    /// Why nobody can add a device behind this port.
    #[track_caller]
    fn refusal(&self, port: u8) -> Refusal {
        match self.try_add(port, &new_file(), "other", LONG) {
            Err(NotRequested::Port(refusal)) => refusal,
            other => panic!("{:?}", other.map(|_| ())),
        }
    }

    /// Everybody who asks for the writes that are lost learns of those of [`FIRST`], and only once.
    #[track_caller]
    fn expect_lost_once(&self) {
        let writes = self.handle().failed_writes();
        let all = [
            &writes.waiting,
            &writes.unknown,
            &writes.dropped,
            &writes.removed,
        ];
        let all: Vec<_> = all.into_iter().flatten().copied().collect();
        assert_eq!(all, [PciSlot::behind_port(FIRST, 0)], "{writes:?}");
    }
}

fn unused() -> Step<Removed> {
    Step::Removed(Removed {
        flushed: Flushed::NotNeeded,
        lost: LostWrites::default(),
    })
}

/// How the guest or its end frees the port.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Last {
    GivesBack,
    Reset,
}

/// The file is free as soon as the job says so. The guest still finds the device, and keeps only the port.
#[test]
fn the_host_takes_a_disk_from_a_guest_that_does_nothing() {
    use JobPhase::*;
    for way in BEGINNINGS {
        for last in [Last::GivesBack, Last::Reset] {
            println!("{last:?}");
            let (machine, first) = begun(way);
            let name = machine.names.all()[0].1.id.clone();
            let mut state = machine.handle().0.lock();
            state.hotplug.add_to_boot_order_for_test(FIRST);
            drop(state);
            assert!(!machine.state(FIRST).leaves_boot_order);
            let (_, steps) = machine.request(FIRST, true, LONG);
            steps.expect_phases(&[WaitingForIo, Destroying]);
            steps.expect_removed();
            machine.expect_closed(&first);
            assert_eq!(machine.files.len(), 0);
            // Somebody else may use it now, and the VM does not touch it any more.
            let other = open_again(&first, false);
            Disk::lock(std::os::fd::AsFd::as_fd(&other), false).unwrap();
            machine.expect_devices(&[(FIRST, &name)]);
            wait_until("the guest is asked", || machine.state(FIRST).is_removing);
            // The next VM does not have its disk there.
            assert!(machine.state(FIRST).leaves_boot_order);
            assert_eq!(machine.refusal(FIRST), Refusal::Detached);
            let saved = machine.saved.borrow();
            let result = machine.handle().save(&saved, TIMEOUT, &|| false);
            assert!(result.is_err(), "a device without a file cannot be saved");
            // It is done already.
            let (_, steps) = machine.request(FIRST, true, LONG);
            steps.expect_phases(&[Destroying]);
            steps.expect_removed();
            let (_, steps) = machine.request(FIRST, false, LONG);
            steps.expect_phases(&[WaitingForGuest]);
            match last {
                Last::GivesBack => {
                    machine.give_back(FIRST);
                    steps.expect_phases(&[Destroying]);
                }
                Last::Reset => machine.reset(),
            }
            steps.expect_removed();
            machine.expect_devices(&[]);
            assert_eq!(machine.names.all().len(), 0);
            wait_until("the change ends", || machine.running_changes() == 0);

            // The port and the disk can be used again, also over a reset.
            drop(other);
            wait_until_unlocked(&first);
            let added = machine.try_add(FIRST, &first, "again", LONG).unwrap();
            added.expect_phases(&[Checking, WaitingForOs]);
            machine.reset();
            added.expect_phases(&[WaitingForGuest]);
            machine.expect_devices(&[(FIRST, "again")]);
            let (number, _) = machine.request_after_cancel(FIRST, added);
            assert_eq!(machine.handle().cancel_change(number), Cancel::Done);
            machine.end();
            wait_until_unlocked(&first);
        }
    }
}

impl TestMachine {
    /// Nobody waits for the addition any more, and somebody wants the device back.
    #[track_caller]
    fn request_after_cancel(&self, port: u8, added: Steps) -> (u64, Steps) {
        let last = self.handle().0.lock().hotplug.last_number_for_test();
        let mut numbers = (0..=last).rev();
        let is_done = |n| self.handle().cancel_change(n) == Cancel::Done;
        assert!(numbers.any(is_done));
        added.expect_end(Step::Canceled);
        self.request(port, false, LONG)
    }
}

/// The storage does not answer in time, or somebody loses the patience. All requests of the guest end as if
/// nobody had asked, and only what the guest was asked for before stays.
#[test]
fn a_disk_whose_io_does_not_end_works_as_before() {
    for was_asked in [false, true] {
        for is_canceled in [false, true] {
            println!("asked: {was_asked}, canceled: {is_canceled}");
            let host = FakeHost::new(DIRECT);
            let _unblock = unblock_at_the_end(&host);
            let (machine, file) = TestMachine::with_host(&host, DiskOptions::default());
            let handle = machine.handle();
            if was_asked {
                let (number, steps) = machine.request(FIRST, false, LONG);
                wait_until("the guest is asked", || machine.state(FIRST).is_removing);
                steps.expect_phases(&[JobPhase::WaitingForGuest]);
                assert_eq!(handle.cancel_change(number), Cancel::Done);
                steps.expect_end(Step::Canceled);
            }
            let mut driver = machine.driver();
            host.block();
            let first = driver.write();
            wait_until("the I/O", || host.lock().blocked == 1);
            let limit = if is_canceled { LONG } else { SHORT * 10 };
            let (number, steps) = machine.request(FIRST, true, limit);
            steps.expect_phases(&[JobPhase::WaitingForIo]);
            // The device takes no other request meanwhile.
            wait_until("it has begun", || {
                machine.running_changes() == 1 || !is_canceled
            });
            machine.wait_for_control();
            let second = driver.write();
            if is_canceled {
                steps.expect_nothing();
                assert_eq!(host.lock().blocked, 1);
                assert_eq!(handle.cancel_change(number), Cancel::Asked);
                steps.expect_end(Step::Canceled);
            } else {
                steps.expect_end(Step::Failed(Failure::IoNotFinished));
            }
            assert_eq!(handle.cancel_change(number), Cancel::Unknown);
            wait_until("the change ends", || machine.running_changes() == 0);
            wait_until("the other request begins", || host.lock().blocked == 2);
            assert!(is_locked(&file));
            host.unblock();
            for n in [first, second] {
                wait_until("the request ends", || driver.status(n).is_some());
                assert_eq!(driver.status(n), Some(OK));
            }
            assert_eq!(machine.state(FIRST).is_removing, was_asked);
            machine.reset();
            if was_asked {
                machine.expect_devices(&[]);
                wait_until_unlocked(&file);
            } else {
                machine.expect_devices(&[(FIRST, "first")]);
                let (_, steps) = machine.request(FIRST, true, LONG);
                steps.expect_phases(&[JobPhase::WaitingForIo, JobPhase::Destroying]);
                steps.expect_removed();
                machine.expect_closed(&file);
            }
            machine.end();
        }
    }
}

/// The guest resets the VM, and somebody takes the change back before the control thread has begun with
/// either. The VM ends first, and the next one still has the device.
#[test]
fn a_change_that_is_canceled_during_a_reset_leaves_the_device() {
    let host = FakeHost::new(DIRECT);
    let _unblock = unblock_at_the_end(&host);
    let (reach, is_reached) = channel();
    let (go_on, may_go_on) = channel::<()>();
    let options = DiskOptions::default();
    let (machine, file) = TestMachine::with_host_and(&host, options, |config| {
        let mut on_event = mem::replace(&mut config.on_event, Box::new(|_, _| {}));
        config.on_event = Box::new(move |count, event| {
            // This is on the control thread.
            if let Event::SleepIgnored { .. } = event {
                let _ = reach.send(());
                let _ = may_go_on.recv_timeout(TIMEOUT);
            }
            on_event(count, event);
        });
    });
    let handle = machine.handle();
    let mut driver = machine.driver();
    host.block();
    driver.write();
    wait_until("the I/O", || host.lock().blocked == 1);
    let (number, steps) = machine.request(FIRST, true, LONG);
    steps.expect_phases(&[JobPhase::WaitingForIo]);
    wait_until("it has begun", || machine.running_changes() == 1);
    machine.wait_for_control();
    let boot = handle.0.lock().statistics.count + 1;
    let vcpus = handle.0.lock().announced_vcpus().cloned().unwrap();
    thread::scope(|scope| {
        scope.spawn(|| vcpus.request_for_test(crate::bus::ConfigChange::IgnoredSleep(1)));
        is_reached.recv_timeout(TIMEOUT).unwrap();
        vcpus.send_reset_for_test();
        assert_eq!(handle.cancel_change(number), Cancel::Asked);
        go_on.send(()).unwrap();
    });
    // The next VM waits until nobody has anything of this one.
    drop(vcpus);
    // The I/O still goes on, so the device has never stopped.
    steps.expect_end(Step::Canceled);
    assert!(is_locked(&file));
    host.unblock();
    machine.wait_for_boot(boot);
    machine.expect_devices(&[(FIRST, "first")]);
    assert!(is_locked(&file));
    assert!(!machine.state(FIRST).is_removing);
    assert_eq!(machine.running_changes(), 0);
    let (_, steps) = machine.request(FIRST, true, LONG);
    steps.expect_phases(&[JobPhase::WaitingForIo, JobPhase::Destroying]);
    steps.expect_removed();
    machine.expect_closed(&file);
    machine.end();
}

/// Nothing begins while the operator has paused the VM, and the time does not count. But it can be taken
/// back, and a reset takes the device away.
#[test]
fn a_pause_holds_a_detach() {
    use JobPhase::*;
    for is_reset in [false, true] {
        let machine = TestMachine::new();
        let handle = machine.handle();
        handle.pause(TIMEOUT).unwrap();
        let (number, steps) = machine.request(FIRST, true, SHORT);
        steps.expect_phases(&[WaitingForResume]);
        assert_eq!(handle.cancel_change(number), Cancel::Done);
        steps.expect_end(Step::Canceled);
        let (_, steps) = machine.request(FIRST, true, SHORT);
        steps.expect_phases(&[WaitingForResume]);
        thread::sleep(SHORT * 2);
        steps.expect_nothing();
        assert_eq!(machine.running_changes(), 0);
        match is_reset {
            true => {
                let boot = handle.reset().unwrap();
                machine.wait_for_boot(boot);
            }
            false => {
                handle.resume(TIMEOUT).unwrap();
                steps.expect_phases(&[WaitingForIo]);
            }
        }
        steps.expect_phases(&[Destroying]);
        steps.expect_removed();
        machine.expect_closed(machine.first.as_ref().unwrap());
        machine.end();
    }
}

fn pauses() -> DiskOptions {
    DiskOptions {
        write_errors: WriteErrors::Pause,
        ..DiskOptions::default()
    }
}

/// The disk has paused the VM, and only the operator can end that. The guest gets an error for the write that
/// waits, and the VM runs again.
#[test]
fn a_disk_that_has_paused_the_vm_can_be_taken() {
    let host = FakeHost::new(DIRECT);
    let (machine, file) = TestMachine::with_host(&host, pauses());
    let handle = machine.handle();
    let mut driver = machine.driver();
    host.lock().full = true;
    let n = driver.write();
    wait_until("the VM pauses", || {
        handle.status().pause_reasons == PauseReasons::DISK_ERROR
    });
    let (listener, _) = Steps::new();
    let usual = handle.remove_device(FIRST, LONG, listener);
    assert!(matches!(usual, Err(NotRequested::HasFailedWrites)));
    assert_eq!(driver.status(n), None);
    let (_, steps) = machine.request(FIRST, true, LONG);
    steps.expect_phases(&[JobPhase::WaitingForIo, JobPhase::Destroying]);
    steps.expect_end(lost_one());
    machine.expect_closed(&file);
    wait_until("the guest learns it", || driver.status(n).is_some());
    assert_eq!(driver.status(n), Some(IO_ERROR));
    wait_until("the VM runs", || handle.status().pause_reasons.is_empty());
    machine.expect_lost_once();
    machine.give_back(FIRST);
    wait_until("the port is free", || machine.functions().is_empty());
    machine.expect_lost_once();
    machine.reset();
    machine.expect_lost_once();
    let handle = handle.clone();
    machine.end();
    assert_eq!(
        handle.failed_writes().removed,
        [PciSlot::behind_port(FIRST, 0)]
    );
}

fn lost_one() -> Step<Removed> {
    Step::Removed(Removed {
        flushed: Flushed::Done,
        lost: LostWrites {
            failed: 1,
            unknown: 0,
        },
    })
}

/// A check whose storage does not answer. Nobody has to wait for it, and whoever does can stop that. The port
/// is free, but the process still has the file, and can tell that.
#[test]
fn an_addition_whose_check_hangs_can_be_taken_back() {
    use JobPhase::*;
    let machine = TestMachine::with(false, |_| {});
    let handle = machine.handle();
    let files = [(); 3].map(|()| new_file());
    // Whoever passes a file to the VM can keep a duplicate, and with it everything that the VM sets.
    let kept = files.each_ref().map(|file| open_again(file, false));
    let duplicate = |index: usize| kept[index].try_clone().unwrap();
    let held = machine.files.hold_for_test();
    let (one, steps) = machine.add_hanging(SECOND, duplicate(0));
    assert_eq!(handle.cancel_change(one), Cancel::Done);
    steps.expect_end(Step::Canceled);
    assert_eq!(handle.cancel_change(one), Cancel::Unknown);

    // The same for a removal that waits for the file, which also takes the addition back.
    let (two, steps) = machine.add_hanging(SECOND, duplicate(1));
    let (removal, waits) = machine.request(SECOND, false, LONG);
    steps.expect_end(Step::Canceled);
    waits.expect_phases(&[Checking]);
    assert_eq!(machine.refusal(SECOND), Refusal::Removing);
    assert_eq!(handle.cancel_change(removal), Cancel::Done);
    waits.expect_end(Step::Canceled);

    let (three, steps) = machine.add_hanging(SECOND, duplicate(2));
    let (_, waits) = machine.request(SECOND, true, LONG);
    steps.expect_end(Step::Canceled);
    waits.expect_phases(&[Checking]);
    waits.expect_nothing();
    for number in [one, two, three] {
        assert!(handle.is_closing(number));
    }
    // No VM gets any of them, whatever happens.
    let boot = handle.reset().unwrap();
    machine.wait_for_boot(boot);
    drop(held);
    waits.expect_end(unused());
    assert!(!handle.is_closing(three));
    for number in [one, two] {
        wait_until("the file is closed", || !handle.is_closing(number));
    }
    // They were taken back before the VM could change or lock anything.
    files.iter().for_each(|file| machine.expect_closed(file));
    for file in &kept {
        // SAFETY: the call has no memory operand.
        let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
        assert_eq!(flags & libc::O_DIRECT, 0);
    }
    machine.expect_all_closed();
    machine.expect_devices(&[]);
    machine.end();
}

/// A device that no guest has seen is closed at once, also while the VM is paused.
#[test]
fn a_device_that_waits_for_the_guest_can_be_taken_back() {
    use JobPhase::*;
    for is_paused in [false, true] {
        let machine = TestMachine::with(false, |_| {});
        let handle = machine.handle();
        if is_paused {
            handle.pause(TIMEOUT).unwrap();
        }
        let waits = match is_paused {
            true => WaitingForResume,
            false => WaitingForOs,
        };
        for is_removal in [false, true] {
            let file = new_file();
            let (number, steps) = machine.add_numbered(SECOND, &file).unwrap();
            steps.expect_phases(&[Checking, waits]);
            if is_removal {
                let (_, removal) = machine.request(SECOND, false, LONG);
                steps.expect_end(Step::Canceled);
                removal.expect_phases(&[Destroying]);
                removal.expect_end(unused());
                machine.expect_closed(&file);
                assert!(!handle.is_closing(number));
            } else {
                assert_eq!(handle.cancel_change(number), Cancel::Done);
                steps.expect_end(Step::Canceled);
                wait_until("the file is closed", || !handle.is_closing(number));
                machine.expect_closed(&file);
            }
            machine.expect_all_closed();
        }
        machine.expect_devices(&[]);
        if is_paused {
            handle.resume(TIMEOUT).unwrap();
        }
        machine.end();
    }
}

/// The guest knows of these changes. So only the wait ends, and the guest can still do its part.
#[test]
fn a_change_that_the_guest_knows_goes_on_without_its_job() {
    let machine = TestMachine::with(false, |_| {});
    let handle = machine.handle();
    machine.allow_event();
    let file = new_file();
    let (number, steps) = machine.add_numbered(SECOND, &file).unwrap();
    steps.expect_phases(&[JobPhase::Checking, JobPhase::WaitingForGuest]);
    wait_until("the device is there", || machine.functions().len() == 1);
    assert_eq!(handle.cancel_change(number), Cancel::Done);
    steps.expect_end(Step::Canceled);
    assert!(!handle.is_closing(number));
    assert!(is_locked(&file));
    assert_eq!(machine.refusal(SECOND), Refusal::HasDevice);

    let (number, steps) = machine.request(SECOND, false, LONG);
    steps.expect_phases(&[JobPhase::WaitingForGuest]);
    wait_until("the guest is asked", || machine.state(SECOND).is_removing);
    assert_eq!(handle.cancel_change(number), Cancel::Done);
    steps.expect_end(Step::Canceled);
    assert!(is_locked(&file));
    let (number, steps) = machine.request(SECOND, false, LONG);
    steps.expect_phases(&[JobPhase::WaitingForGuest]);
    let held = machine.files.hold_for_test();
    machine.give_back(SECOND);
    steps.expect_phases(&[JobPhase::Destroying]);
    assert_eq!(handle.cancel_change(number), Cancel::TooLate);
    drop(held);
    steps.expect_removed();
    machine.expect_closed(&file);
    machine.end();
}

/// Somebody adds disks of a storage without answers, and takes them back each time. Only so many of their
/// files and threads are there at once, and everything else works.
#[test]
fn additions_that_are_taken_back_do_not_add_up() {
    const CHECKS: usize = 4;
    const PORTS: std::ops::Range<u8> = 10..10 + (MOST_UNSEEN - CHECKS) as u8;
    let machine = TestMachine::with(false, |config| {
        config.hotplug.ports.extend(PORTS.map(|port| (port, None)));
    });
    let handle = machine.handle();
    let add = |port| machine.add_numbered(port, &new_file());
    let mut closing = Vec::new();
    for port in PORTS {
        let (number, steps) = add(port).unwrap();
        steps.expect_phases(&[JobPhase::Checking, JobPhase::WaitingForOs]);
        closing.push(number);
    }
    wait_until("the checks are over", || {
        handle.0.lock().hotplug.has_no_check()
    });
    // Now no file can be closed, and no check ends.
    let held = machine.files.hold_for_test();
    for number in &closing {
        assert_eq!(handle.cancel_change(*number), Cancel::Done);
    }
    for _ in 0..CHECKS {
        let (number, _) = machine.add_hanging(SECOND, new_file());
        assert_eq!(handle.cancel_change(number), Cancel::Done);
        closing.push(number);
    }
    for round in 0..200 {
        let port = if round % 2 == 0 { SECOND } else { PORTS.start };
        let refused = add(port).map(|_| ());
        assert!(
            matches!(refused, Err(NotRequested::Port(Refusal::TooMany))),
            "{refused:?}"
        );
    }
    assert!(closing.iter().all(|number| handle.is_closing(*number)));
    let boot = handle.reset().unwrap();
    machine.wait_for_boot(boot);
    drop(held);
    for number in closing {
        wait_until("the file is closed", || !handle.is_closing(number));
    }
    machine.expect_all_closed();
    let (_, steps) = add(SECOND).unwrap();
    steps.expect_phases(&[JobPhase::Checking, JobPhase::WaitingForOs]);
    machine.end();
}

/// What can come at the same time as the decision that the device loses its files.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Other {
    Cancel,
    Reset,
    Failure,
    End,
    /// Somebody takes it back, and before the device can work again, the VM is reset.
    CancelAndReset,
    /// The same, and the VM fails.
    CancelAndFailure,
}

/// The state of a write that the disk has lost or will lose.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Write {
    None,
    /// It has paused the VM.
    Waits,
    /// The guest has reset the device after that, and the VM runs.
    Dropped,
}

/// Whoever is first with the lock of the machine decides. The result tells that, and whenever it is a
/// success, nobody has the file any more. No lost write is forgotten or counted twice.
#[test]
fn what_comes_first_decides_about_a_detach() {
    for point in [Point::MayDetach, Point::DetachDecided] {
        for other in [
            Other::Cancel,
            Other::Reset,
            Other::Failure,
            Other::End,
            Other::CancelAndReset,
            Other::CancelAndFailure,
        ] {
            for write in [Write::None, Write::Waits, Write::Dropped] {
                // The vCPUs of a VM that is paused cannot fail.
                let fails = matches!(other, Other::Failure | Other::CancelAndFailure);
                if !fails || write != Write::Waits {
                    decide(point, other, write);
                }
            }
        }
    }
}

fn decide(point: Point, other: Other, write: Write) {
    println!("{point:?}, {other:?}, {write:?}");
    let is_decided = point == Point::DetachDecided;
    let (reach, is_reached) = channel();
    let (go_on, may_go_on) = channel::<()>();
    let host = FakeHost::new(DIRECT);
    let file = new_file();
    let disk = host.disk_with_file(open_again(&file, false), pauses());
    let machine = TestMachine::with(false, |config| {
        config.failure_timeout = LONG;
        let hotplug = &mut config.hotplug;
        hotplug.ports[0].1 = Some(PortDevice {
            ready: ReadyDevice::from_disk(disk, &hotplug.files).unwrap(),
            name: hotplug.names.add(PciSlot::behind_port(FIRST, 0), "first"),
        });
        at_the_next(config, point, move || {
            let _ = reach.send(());
            let _ = may_go_on.recv_timeout(TIMEOUT);
        });
    });
    let handle = machine.handle().clone();
    // Nothing else has to do with the control thread.
    let random = &machine.guest.choice.random;
    *random.lock().unwrap() = Box::new(|| 1);
    let mut driver = machine.driver();
    if write != Write::None {
        host.lock().full = true;
        driver.write();
        wait_until("the VM pauses", || {
            handle.status().pause_reasons == PauseReasons::DISK_ERROR
        });
        if write == Write::Dropped {
            driver.reset(|change| machine.ask(change));
            let _ = handle.resume_from(PauseReasons::DISK_ERROR, TIMEOUT);
            wait_until("the VM runs", || handle.status().pause_reasons.is_empty());
        }
    }
    let (number, steps) = machine.request(FIRST, true, LONG);
    steps.expect_phases(&[JobPhase::WaitingForIo]);
    is_reached.recv_timeout(TIMEOUT).unwrap();
    let removed = match write {
        Write::None => Step::Removed(Removed {
            flushed: Flushed::Done,
            lost: LostWrites::default(),
        }),
        Write::Waits | Write::Dropped => lost_one(),
    };
    let is_canceled = matches!(
        other,
        Other::Cancel | Other::CancelAndReset | Other::CancelAndFailure
    );
    if is_canceled {
        let answer = handle.cancel_change(number);
        let expected = match is_decided {
            true => Cancel::TooLate,
            false => Cancel::Asked,
        };
        assert_eq!(answer, expected);
    }
    let works_as_before = is_canceled && !is_decided;
    match other {
        Other::Cancel => go_on.send(()).unwrap(),
        Other::Reset | Other::CancelAndReset => {
            let boot = handle.reset().unwrap();
            go_on.send(()).unwrap();
            machine.wait_for_boot(boot);
        }
        Other::Failure | Other::CancelAndFailure => {
            *random.lock().unwrap() = Box::new(|| panic!("a part of the test"));
            wait_until("the failure is known", || handle.0.lock().is_last());
            steps.expect_nothing();
            // If the clean-up after the VM was done before the machine ends the jobs, this would be a success
            // ([`a_disk_that_is_closed_before_the_failure_counts_is_a_success`]).
            let held = (!is_decided && !is_canceled).then(|| machine.files.hold_for_test());
            go_on.send(()).unwrap();
            if held.is_some() {
                wait_until("the VM has failed", || handle.state() == VmState::Failed);
            }
        }
        Other::End => {
            assert!(handle.end());
            steps.expect_end(Step::Ending);
            // Nobody may believe that the disk is free.
            assert!(is_locked(&file));
            go_on.send(()).unwrap();
            if write != Write::None {
                wait_until("the VM ends", || handle.state() == VmState::Ended);
                machine.expect_lost_once();
            }
            machine.expect_all_closed();
            machine.expect_closed(&file);
            if write != Write::None {
                machine.expect_lost_once();
            }
            return;
        }
    }
    let has_failed = matches!(other, Other::Failure | Other::CancelAndFailure);
    if has_failed {
        wait_until("the VM has failed", || handle.state() == VmState::Failed);
        random.clear_poison();
        *random.lock().unwrap() = Box::new(crate::device_state::random_numbers(7));
    }
    if works_as_before {
        steps.expect_end(Step::Canceled);
        wait_until("the change ends", || machine.running_changes() == 0);
        assert!(is_locked(&file));
        if has_failed {
            machine.reset();
        }
        // The next VM has it too.
        machine.expect_devices(&[(FIRST, "first")]);
        assert!(!machine.state(FIRST).is_removing);
        if other != Other::Cancel {
            // Nothing was lost with the device.
            assert!(is_locked(&file));
            assert_eq!(handle.failed_writes().removed, []);
        } else if write == Write::Waits {
            // The write is not lost.
            assert_eq!(handle.failed_writes().waiting.len(), 1);
            host.lock().full = false;
            handle
                .resume_from(PauseReasons::DISK_ERROR, TIMEOUT)
                .unwrap();
            wait_until("the write ends", || driver.status(0) == Some(OK));
            assert_eq!(handle.failed_writes(), FailedWrites::default());
        }
        machine.end();
        return;
    }
    if other == Other::Failure && !is_decided {
        assert_eq!(steps.expect_failure(), Failure::VmFailed);
    } else {
        steps.expect_phases(&[JobPhase::Destroying]);
        steps.expect_end(removed);
        machine.expect_closed(&file);
    }
    wait_until_unlocked(&file);
    wait_until("nothing goes on", || machine.running_changes() == 0);
    if !matches!(other, Other::Reset | Other::CancelAndReset) {
        machine.reset();
    }
    // No other VM has the device, and another one can come there.
    machine.expect_devices(&[]);
    match write {
        Write::None => assert_eq!(handle.failed_writes(), FailedWrites::default()),
        Write::Waits | Write::Dropped => machine.expect_lost_once(),
    }
    let added = machine.try_add(FIRST, &file, "next", LONG).unwrap();
    added.expect_phases(&[JobPhase::Checking, JobPhase::WaitingForOs]);
    machine.end();
}

/// A failure ends the devices of its VM, and then the machine ends the jobs. If the files of a detach are
/// closed between the two, the job has its result already, and it is true.
#[test]
fn a_disk_that_is_closed_before_the_failure_counts_is_a_success() {
    let file = new_file();
    let host = FakeHost::new(DIRECT);
    let _unblock = unblock_at_the_end(&host);
    let disk = host.disk_with_file(open_again(&file, false), DiskOptions::default());
    let (go_on, may_go_on) = channel::<()>();
    let run = move |mut machine: Machine| {
        let (sender, result) = channel();
        thread::spawn(move || {
            hook::set(Point::HasFailed, move || {
                let _ = may_go_on.recv_timeout(TIMEOUT);
            });
            sender.send(machine.run())
        });
        result
    };
    let change = |config: &mut Config| {
        config.failure_timeout = LONG;
        let hotplug = &mut config.hotplug;
        hotplug.ports[0].1 = Some(PortDevice {
            ready: ReadyDevice::from_disk(disk, &hotplug.files).unwrap(),
            name: hotplug.names.add(PciSlot::behind_port(FIRST, 0), "first"),
        });
    };
    let machine = TestMachine::made_with(None, change, Guest::new_machine, run);
    let handle = machine.handle();
    let mut driver = machine.driver();
    host.block();
    driver.write();
    wait_until("the I/O", || host.lock().blocked == 1);
    let (_, steps) = machine.request(FIRST, true, LONG);
    steps.expect_phases(&[JobPhase::WaitingForIo]);
    // Otherwise the VM ends before the control thread has begun, and the device has nothing to end.
    wait_until("the change has begun", || machine.running_changes() == 1);
    let random = &machine.guest.choice.random;
    *random.lock().unwrap() = Box::new(|| panic!("a part of the test"));
    wait_until("the failure is known", || handle.0.lock().is_last());
    steps.expect_phases(&[JobPhase::Destroying]);
    steps.expect_nothing();
    assert!(is_locked(&file));
    host.unblock();
    steps.expect_removed();
    machine.expect_closed(&file);
    assert_ne!(handle.state(), VmState::Failed);
    go_on.send(()).unwrap();
    wait_until("the VM has failed", || handle.state() == VmState::Failed);
    random.clear_poison();
    *random.lock().unwrap() = Box::new(crate::device_state::random_numbers(7));
    machine.reset();
    machine.expect_devices(&[]);
    machine.end();
}

/// The same for a VM whose end comes from its guest, and for a device that the guest gives back while its
/// I/O has to end.
#[test]
fn a_guest_can_give_back_what_the_host_wants() {
    let host = FakeHost::new(DIRECT);
    let _unblock = unblock_at_the_end(&host);
    for is_reset in [false, true] {
        let (machine, file) = TestMachine::with_host(&host, DiskOptions::default());
        let mut driver = machine.driver();
        host.block();
        driver.write();
        wait_until("the I/O", || host.lock().blocked == 1);
        let (number, steps) = machine.request(FIRST, true, LONG);
        steps.expect_phases(&[JobPhase::WaitingForIo]);
        match is_reset {
            false => machine.give_back(FIRST),
            true => _ = machine.handle().reset().unwrap(),
        }
        if !is_reset {
            steps.expect_phases(&[JobPhase::Destroying]);
            assert_eq!(machine.handle().cancel_change(number), Cancel::TooLate);
        }
        steps.expect_nothing();
        assert!(is_locked(&file));
        host.unblock();
        if is_reset {
            steps.expect_phases(&[JobPhase::Destroying]);
        }
        steps.expect_removed();
        machine.expect_closed(&file);
        wait_until("the device has gone", || {
            let state = machine.handle().0.lock();
            state.announced_vcpus().is_some()
        });
        machine.expect_devices(&[]);
        machine.end();
    }
}
