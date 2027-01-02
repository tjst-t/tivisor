//! The host takes the file of a disk back, although the guest still has the device (4.2 in
//! `07-hotplug.md`).

use super::*;
use crate::devices::Health;
use crate::hotplug::NotMade;

/// The registers of the ACPI code: the ports whose devices the guest shall give back, and the one with
/// which it does.
const EJECT: u16 = 0x644;
const REMOVE: u16 = 0x64c;

impl Test {
    pub(in crate::virtio::tests) fn detach(&self) -> Receiver<End> {
        self.begin(Wanted::Detach(TIMEOUT))
    }

    pub(in crate::virtio::tests) fn cancel(&self) {
        self.requests.canceled.lock().unwrap().insert(SLOT);
        self.machine.handle.look_at_device_changes();
    }

    /// As the ACPI code of the guest. Returns when the guest cannot find the device any more.
    fn give_back(&self) {
        self.ask_to_remove();
        assert!(!self.is_there());
    }

    fn ask_to_remove(&self) {
        let change = self
            .machine
            .bus()
            .port_write(REMOVE, &(1u32 << SLOT).to_le_bytes());
        assert!(change.is_some(), "there is no device");
        self.machine.finish(change);
    }

    /// Returns when the VM stops the device, if `by_vm`, and the host takes its file back, if `by_host`.
    #[track_caller]
    fn wait_for_stops(&self, by_vm: bool, by_host: bool) {
        let device = &self.machine.functions[0];
        wait_until("the device stops", || {
            device.stops_for_test() == (by_vm, by_host)
        });
    }

    /// Whether the guest is asked for the device.
    fn is_wanted(&self) -> bool {
        let mut data = [0; 4];
        assert_eq!(self.machine.bus().port_read(EJECT, &mut data), None);
        u32::from_le_bytes(data) & 1 << SLOT != 0
    }

    #[track_caller]
    pub(in crate::virtio::tests) fn check_detached(
        &self,
        result: &Receiver<End>,
        flushed: &Flushed,
        failed: u64,
        unknown: u64,
    ) {
        let end = result.recv_timeout(TIMEOUT).unwrap();
        let expected = Removed {
            flushed: flushed.clone(),
            lost: LostWrites { failed, unknown },
        };
        assert!(
            matches!(&end, End::Detached(removed) if *removed == expected),
            "{end:?}"
        );
        assert!(self.port.is_free.load(Ordering::SeqCst));
        assert!(self.is_there());
        assert!(self.is_wanted());
        assert!(self.machine.functions[0].detached_since().is_some());
        assert_eq!(*self.requests.detached.lock().unwrap(), [SLOT]);
    }

    /// The device works, and nobody has asked the guest for it.
    #[track_caller]
    pub(in crate::virtio::tests) fn check_not_made(&self, result: &Receiver<End>, reason: NotMade) {
        let end = result.recv_timeout(TIMEOUT).unwrap();
        assert!(
            matches!(&end, End::NotMade(r, Wanted::Detach(_)) if *r == reason),
            "{end:?}"
        );
        assert!(self.port.is_free.load(Ordering::SeqCst));
        assert!(self.is_there());
        assert!(!self.is_wanted());
        assert!(self.machine.functions[0].detached_since().is_none());
        assert!(self.requests.detached.lock().unwrap().is_empty());
    }
}

/// Every kind of request fails, and the queues go on.
#[track_caller]
fn everything_fails(driver: &mut Driver<'_>) {
    for round in 0..3 {
        driver.send(0, WRITE, 0, &[round; 512]);
        assert_eq!(driver.result(), (IO_ERROR, 1));
        driver.send(1, FLUSH, 0, &[]);
        assert_eq!(driver.result(), (IO_ERROR, 1));
        driver.receive(2, READ, 0, 512);
        assert_eq!(driver.result().0, IO_ERROR);
        driver.receive(3, GET_ID, 0, 20);
        assert_eq!(driver.result().0, IO_ERROR);
        assert_eq!(
            driver.content(2, 512),
            [0x55; 512],
            "the guest got something"
        );
    }
}

/// The host has a new user for the file, while the guest can do whatever it wants with the device.
#[test]
fn a_detached_disk_does_not_use_its_file() {
    for write_errors in [WriteErrors::Report, WriteErrors::Pause] {
        let host = FakeHost::new(DIRECT);
        let disk = host.disk(DiskOptions {
            write_errors,
            ..options()
        });
        let file = disk.file_for_test();
        let mut test = Test::with_disk(&disk);
        drop(disk);
        let device = test.machine.first();
        let mut driver = Driver::new(device, FLUSH_FEATURE);
        driver.send(0, WRITE, 0, &[1; 512]);
        assert_eq!(driver.result(), (OK, 1));
        host.calls();
        let result = test.detach();
        test.check_detached(&result, &Flushed::Done, 0, 0);
        assert_eq!(file.strong_count(), 0, "the file is open");
        assert_eq!(host.durable(), host.content());
        assert_eq!(host.calls(), [Call::Flush]);

        everything_fails(&mut driver);
        device.reset();
        everything_fails(&mut Driver::new(device, FLUSH_FEATURE));
        device.config_write(COMMAND, MEMORY);
        device.enable_pci();
        device.reset();
        everything_fails(&mut Driver::new(device, 0));
        assert_eq!(host.calls(), []);
        // These errors are what the operator wanted.
        assert_eq!(test.events(), []);
        test.check_lost(false);
        assert_eq!(test.machine.pausing.slots(), []);

        // It cannot be detached twice.
        let result = test.detach();
        let end = result.recv_timeout(TIMEOUT).unwrap();
        assert!(
            matches!(end, End::NotMade(NotMade::Refused(NotChanged::NoFile), _)),
            "{end:?}"
        );

        // The guest gives it back at last.
        let (change, result) = test.change(Wanted::Remove);
        *test.requests.by_guest.lock().unwrap() = Some(change);
        test.give_back();
        test.machine.functions.clear();
        test.check(&result, &Flushed::NotNeeded, 0, 0);
        assert!(!test.is_wanted());
        test.machine.end();
    }
}

/// What the kernel has already ends as usual. The rest has not begun and fails. Each request ends once.
#[test]
fn a_disk_is_detached_after_its_io() {
    for threads in THREAD_COUNTS {
        let host = FakeHost::new(DIRECT);
        let disk = host.disk(options_with(threads));
        let test = Test::with_disk(&disk);
        drop(disk);
        let _unblock = unblock_at_the_end(&host);
        let mut driver = Driver::new(test.machine.first(), FLUSH_FEATURE);
        host.block();
        for n in 0..Driver::COUNT {
            driver.send(n, WRITE, n.into(), &[1; 512]);
        }
        wait_until("the I/O", || host.lock().blocked == threads);
        let result = test.detach();
        test.is_not_over(&result);
        assert!(!test.is_wanted());
        assert_eq!(host.lock().blocked, threads);
        host.unblock();
        let ends: std::collections::BTreeMap<_, _> = (0..Driver::COUNT)
            .map(|_| {
                let (n, status, len) = driver.wait();
                assert_eq!(len, 1);
                (n, status)
            })
            .collect();
        assert_eq!(ends.len(), usize::from(Driver::COUNT));
        test.check_detached(&result, &Flushed::Done, 0, 0);
        let written = host.calls().len() - 1;
        let succeeded = ends.values().filter(|&&status| status == OK).count();
        assert_eq!(succeeded, written, "{ends:?}");
        assert!(written >= threads, "{written}");
        for (n, status) in ends {
            let start = usize::from(n) * 512;
            let is_written = host.content()[start..][..512] == [1; 512];
            assert_eq!(is_written, status == OK, "{n}");
        }
        everything_fails(&mut driver);
    }
}

/// Why nothing was taken back in the end.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Continues {
    TimedOut,
    Canceled,
}

/// The guest notices only that the disk was slow, also if it has used the registers in the meantime.
#[test]
fn a_disk_that_was_not_detached_works_as_before() {
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Guest {
        Waits,
        TurnsTheBusMasterOffAndOn,
        Resets,
    }
    let guests = [
        Guest::Waits,
        Guest::TurnsTheBusMasterOffAndOn,
        Guest::Resets,
    ];
    let cases = [Continues::TimedOut, Continues::Canceled]
        .into_iter()
        .flat_map(|reason| guests.map(|guest| (reason, guest)));
    for ((reason, guest), threads) in cases.flat_map(|case| THREAD_COUNTS.map(|n| (case, n))) {
        let host = FakeHost::new(DIRECT);
        let disk = host.disk(options_with(threads));
        let file = disk.file_for_test();
        let test = Test::with_disk(&disk);
        drop(disk);
        let _unblock = unblock_at_the_end(&host);
        let device = test.machine.first();
        let mut driver = Driver::new(device, FLUSH_FEATURE);
        host.block();
        for n in 0..Driver::COUNT {
            driver.send(n, WRITE, n.into(), &[1; 512]);
        }
        wait_until("the I/O", || host.lock().blocked == threads);
        let timeout = match reason {
            Continues::TimedOut => WATCH,
            Continues::Canceled => TIMEOUT,
        };
        let result = test.begin(Wanted::Detach(timeout));
        if reason == Continues::Canceled {
            test.is_not_over(&result);
        }
        std::thread::scope(|scope| {
            // It waits for the end of the I/O.
            let write = match guest {
                Guest::Waits => None,
                Guest::TurnsTheBusMasterOffAndOn => {
                    Some(scope.spawn(|| device.config_write(COMMAND, MEMORY)))
                }
                Guest::Resets => Some(scope.spawn(|| device.reset())),
            };
            match guest {
                Guest::Waits => {}
                Guest::TurnsTheBusMasterOffAndOn => device.wait_for_stop_during_io(),
                Guest::Resets => device.wait_for_reset_during_io(),
            }
            let expected = match reason {
                Continues::TimedOut => NotMade::TimedOut,
                Continues::Canceled => {
                    test.cancel();
                    NotMade::Canceled
                }
            };
            test.check_not_made(&result, expected);
            assert_eq!(host.lock().blocked, threads);
            host.unblock();
            if let Some(write) = write {
                write.join().unwrap();
            }
        });
        if guest == Guest::Resets {
            driver = Driver::new(device, FLUSH_FEATURE);
        } else {
            device.enable_pci();
            let mut done: Vec<_> = (0..Driver::COUNT).map(|_| driver.wait()).collect();
            done.sort_unstable();
            let expected: Vec<_> = (0..Driver::COUNT).map(|n| (n, OK, 1)).collect();
            assert_eq!(done, expected, "{reason:?} {guest:?}");
        }
        driver.send(0, WRITE, 9, &[3; 512]);
        assert_eq!(driver.result(), (OK, 1));
        assert_eq!(host.content()[9 * 512..][..512], [3; 512]);
        assert_ne!(file.strong_count(), 0);

        // The next attempt can succeed.
        let result = test.detach();
        test.check_detached(&result, &Flushed::Done, 0, 0);
        assert_eq!(file.strong_count(), 0);
        everything_fails(&mut driver);
    }
}

/// The last I/O ends when somebody takes the change back or when the time is over, and the control
/// thread learns of both at once. Only one of the two ways is taken, and the result tells which.
#[test]
fn the_io_ends_at_the_last_moment() {
    for reason in [Continues::Canceled, Continues::TimedOut] {
        let host = FakeHost::new(DIRECT);
        let disk = host.disk(options());
        let file = disk.file_for_test();
        let test = Test::with_disk(&disk);
        drop(disk);
        let _unblock = unblock_at_the_end(&host);
        let mut driver = Driver::new(test.machine.first(), FLUSH_FEATURE);
        host.block();
        driver.send(0, WRITE, 0, &[1; 512]);
        wait_until("the I/O", || host.lock().blocked == 1);
        let timeout = match reason {
            Continues::Canceled => TIMEOUT,
            // Long enough that the hook begins before.
            Continues::TimedOut => 4 * WATCH,
        };
        let result = test.begin(Wanted::Detach(timeout));
        test.is_not_over(&result);
        let device = Arc::clone(&test.machine.functions[0]);
        let for_control = Arc::clone(&host);
        let at_once: Box<dyn FnOnce() + Send> = Box::new(move || {
            for_control.unblock();
            wait_until("the end of the I/O", || device.oldest_io().is_none());
            if reason == Continues::TimedOut {
                std::thread::sleep(4 * WATCH);
            }
        });
        *test.requests.before_changes.lock().unwrap() = Some(at_once);
        if reason == Continues::Canceled {
            test.cancel();
        } else {
            test.machine.handle.look_at_device_changes();
        }
        assert_eq!(driver.result(), (OK, 1));
        if reason == Continues::Canceled {
            // Whoever has taken it back does not lose the disk.
            test.check_not_made(&result, NotMade::Canceled);
            driver.send(0, WRITE, 0, &[2; 512]);
            assert_eq!(driver.result(), (OK, 1));
            assert_ne!(file.strong_count(), 0);
        } else {
            test.check_detached(&result, &Flushed::Done, 0, 0);
            everything_fails(&mut driver);
            assert_eq!(file.strong_count(), 0);
        }
    }
}

/// Too late: the file is gone, and the device stays as it is.
#[test]
fn a_detached_disk_cannot_continue() {
    let host = FakeHost::new(DIRECT);
    let disk = host.disk(options());
    let test = Test::with_disk(&disk);
    drop(disk);
    let _unblock = unblock_at_the_end(&host);
    let mut driver = Driver::new(test.machine.first(), FLUSH_FEATURE);
    // The result is not there before the last flush.
    host.block_flushes();
    let result = test.begin(Wanted::Detach(WATCH));
    wait_until("the flush", || host.lock().blocked == 1);
    everything_fails(&mut driver);
    test.cancel();
    test.is_not_over(&result);
    everything_fails(&mut driver);
    host.unblock();
    test.check_detached(&result, &Flushed::Done, 0, 0);
}

/// The guest gives the disk back before the host could take the file, for example because somebody has
/// asked before. Then this is a usual removal. If the I/O ends at the same time, the file can also go first,
/// and the device right after it.
#[test]
fn the_guest_is_faster_than_the_io() {
    for ends_at_once in [false, true] {
        let mut limit = 3 * WATCH;
        while !the_guest_gives_the_disk_back(ends_at_once, limit) {
            println!("the host was too slow for {limit:?}");
            limit *= 2;
            assert!(limit < TIMEOUT, "the host is too slow");
        }
    }
}

/// Returns false if the time of the change was over before the guest could do it, which tells nothing.
fn the_guest_gives_the_disk_back(ends_at_once: bool, limit: Duration) -> bool {
    let host = FakeHost::new(DIRECT);
    let disk = host.disk(options());
    let file = disk.file_for_test();
    let mut test = Test::with_disk(&disk);
    drop(disk);
    let _unblock = unblock_at_the_end(&host);
    let mut driver = Driver::new(test.machine.first(), FLUSH_FEATURE);
    host.block();
    driver.send(0, WRITE, 0, &[1; 512]);
    wait_until("the I/O", || host.lock().blocked == 1);
    let mut by_guest = None;
    let result;
    if ends_at_once {
        result = test.detach();
        test.wait_for_stops(false, true);
        let (change, removed) = test.change(Wanted::Remove);
        *test.requests.by_guest.lock().unwrap() = Some(change);
        by_guest = Some(removed);
        // The control thread is busy until both have happened.
        let (go_on, wait) = channel::<()>();
        let act: Box<dyn FnOnce() + Send> = Box::new(move || {
            let _ = wait.recv_timeout(TIMEOUT);
        });
        *test.requests.before_changes.lock().unwrap() = Some(act);
        test.machine.handle.look_at_device_changes();
        let bus = test.machine.bus();
        let change = bus.port_write(REMOVE, &(1u32 << SLOT).to_le_bytes());
        let handle = test.machine.handle.clone();
        let request = std::thread::spawn(move || handle.request(change.unwrap()));
        std::thread::sleep(WATCH);
        host.unblock();
        let device = &test.machine.functions[0];
        wait_until("the end of the I/O", || device.oldest_io().is_none());
        go_on.send(()).unwrap();
        assert_eq!(request.join().unwrap(), Outcome::Done);
        assert!(!test.is_there());
    } else {
        let start = Instant::now();
        let is_too_late = || start.elapsed() >= limit;
        result = test.begin(Wanted::Detach(limit));
        let has_ended = || {
            let Ok(end) = result.try_recv() else {
                return false;
            };
            assert!(is_too_late(), "the change has ended too early: {end:?}");
            true
        };
        let mut is_over = false;
        wait_until("the change has begun", || {
            is_over = has_ended();
            is_over || test.machine.functions[0].stops_for_test() == (false, true)
        });
        if !is_over {
            std::thread::sleep(WATCH);
            is_over = has_ended();
        }
        if is_over {
            return false;
        }
        test.ask_to_remove();
        if test.is_there() {
            assert!(is_too_late(), "the guest cannot give the device back");
            return false;
        }
        // The time is over, but there is no device that could continue.
        std::thread::sleep(limit);
        test.is_not_over(&result);
        host.unblock();
    }
    test.machine.functions.clear();
    let end = result.recv_timeout(TIMEOUT).unwrap();
    let (removed, is_detached) = match &end {
        End::Detached(removed) if ends_at_once => (removed, true),
        End::Removed(removed) => (removed, false),
        _ => panic!("{end:?}"),
    };
    assert_eq!(removed.flushed, Flushed::Done);
    // Only a device that is still there needs another change.
    if let Some(result) = by_guest.filter(|_| is_detached) {
        test.check(&result, &Flushed::NotNeeded, 0, 0);
    }
    let detached = test.requests.detached.lock().unwrap().len();
    assert_eq!(detached, usize::from(is_detached));
    let unused = test.requests.by_guest.lock().unwrap().take();
    assert_eq!(unused.is_some(), ends_at_once && !is_detached);
    assert_eq!(file.strong_count(), 0);
    assert_eq!(host.durable(), host.content());
    test.machine.end();
    true
}

/// The guest gives the device back while the file is not closed yet. The two changes end separately, and
/// the port is free after both.
#[test]
fn the_guest_gives_a_detached_disk_back_during_the_flush() {
    let host = FakeHost::new(DIRECT);
    let disk = host.disk(options());
    let file = disk.file_for_test();
    let mut test = Test::with_disk(&disk);
    drop(disk);
    let _unblock = unblock_at_the_end(&host);
    Driver::new(test.machine.first(), FLUSH_FEATURE);
    host.block_flushes();
    let detached = test.detach();
    wait_until("the flush", || host.lock().blocked == 1);
    let (change, removed) = test.change(Wanted::Remove);
    *test.requests.by_guest.lock().unwrap() = Some(change);
    test.give_back();
    test.machine.functions.clear();
    test.check(&removed, &Flushed::NotNeeded, 0, 0);
    assert_ne!(file.strong_count(), 0);
    assert!(detached.recv_timeout(WATCH).is_err());
    host.unblock();
    let end = detached.recv_timeout(TIMEOUT).unwrap();
    assert!(matches!(end, End::Detached(_)), "{end:?}");
    assert_eq!(file.strong_count(), 0);
    test.machine.end();
}

/// The VM ends, or is reset, while the device waits for its I/O or after that. Nobody waits for the
/// guest then, and the file is closed.
#[test]
fn the_vm_ends_while_a_disk_is_detached() {
    for is_detached in [false, true] {
        let host = FakeHost::new(DIRECT);
        let disk = host.disk(options());
        let file = disk.file_for_test();
        let test = Test::with_disk(&disk);
        drop(disk);
        let _unblock = unblock_at_the_end(&host);
        let mut driver = Driver::new(test.machine.first(), FLUSH_FEATURE);
        if is_detached {
            host.block_flushes();
        } else {
            host.block();
        }
        driver.send(0, WRITE, 0, &[1; 512]);
        if is_detached {
            assert_eq!(driver.result(), (OK, 1));
        } else {
            wait_until("the I/O", || host.lock().blocked == 1);
        }
        let result = test.detach();
        if is_detached {
            wait_until("the flush", || host.lock().blocked == 1);
        } else {
            test.is_not_over(&result);
        }
        let Test { machine, port, .. } = test;
        let (_, _, io) = machine.end_with_io();
        assert_eq!(io.len(), usize::from(!is_detached));
        assert!(result.recv_timeout(WATCH).is_err());
        assert!(!port.is_free.load(Ordering::SeqCst));
        host.unblock();
        let end = result.recv_timeout(TIMEOUT).unwrap();
        let flushed = match &end {
            End::Detached(end) if is_detached => &end.flushed,
            End::Removed(end) if !is_detached => &end.flushed,
            _ => panic!("{end:?}"),
        };
        assert_eq!(*flushed, Flushed::Done);
        assert!(port.is_free.load(Ordering::SeqCst));
        assert_eq!(file.strong_count(), 0);
        assert_eq!(host.durable(), host.content());
    }
}

/// These writes would wait for the operator. Nobody can try them again without the file, so the guest
/// learns that they have failed, and nobody waits any more.
#[test]
fn writes_that_wait_for_the_operator_are_lost() {
    for threads in THREAD_COUNTS {
        let host = FakeHost::new(DIRECT);
        let disk = host.disk(DiskOptions {
            write_errors: WriteErrors::Pause,
            ..options_with(threads)
        });
        let test = Test::with_disk(&disk);
        let mut driver = Driver::new(test.machine.first(), FLUSH_FEATURE);
        host.lock().full = true;
        driver.send(0, WRITE, 0, &[1; 512]);
        wait_until("the failure", || disk.is_waiting());
        drop(disk);
        assert_eq!(test.machine.pausing.slots(), [HOTPLUG_SLOT]);
        assert_eq!(test.events().len(), 1);
        host.lock().full = false;
        host.calls();
        let result = test.detach();
        assert_eq!(driver.result(), (IO_ERROR, 1));
        test.check_detached(&result, &Flushed::Done, 1, 0);
        test.check_lost(true);
        assert_eq!(test.machine.pausing.slots(), []);
        assert_eq!(host.calls(), [Call::Flush], "the write was tried again");
        // The operator can do nothing for it, so nothing asks for that.
        let function = &test.machine.functions[0];
        let waits_for_nobody = || {
            assert_eq!(function.failed_io(), None);
            assert!(matches!(function.health(), Health::Works));
        };
        waits_for_nobody();
        everything_fails(&mut driver);
        waits_for_nobody();
        test.check_lost(true);
        assert_eq!(test.events(), []);
        assert_eq!(*test.port.events.lock().unwrap(), []);
    }
}

/// The file is closed all the same, and the result does not look like a success.
#[test]
fn a_detached_disk_reports_a_failed_flush() {
    let host = FakeHost::new(DIRECT);
    let disk = host.disk(options());
    let file = disk.file_for_test();
    let test = Test::with_disk(&disk);
    drop(disk);
    let mut driver = Driver::new(test.machine.first(), FLUSH_FEATURE);
    host.lock().flush_errors.push_back(libc::EIO);
    let result = test.detach();
    let end = result.recv_timeout(TIMEOUT).unwrap();
    let End::Detached(Removed {
        flushed: Flushed::Failed(error),
        ..
    }) = &end
    else {
        panic!("{end:?}");
    };
    assert!(error.contains("error"), "{error}");
    assert_eq!(file.strong_count(), 0);
    let events = test.port.events.lock().unwrap();
    let is_expected =
        |event: &Event| matches!(event, Event::DiskError { slot, .. } if *slot == HOTPLUG_SLOT);
    assert!(events.len() == 1 && is_expected(&events[0]), "{events:?}");
    everything_fails(&mut driver);
}

/// The limit for the events has delayed the last error of the disk. Whoever hears that the file is free has
/// that event already: nothing else wakes the control thread here, so it would come much later.
#[test]
fn a_delayed_error_comes_before_the_result() {
    for has_io in [false, true] {
        let host = FakeHost::new(DIRECT);
        let disk = host.disk(options());
        let test = Test::with_disk(&disk);
        drop(disk);
        let _unblock = unblock_at_the_end(&host);
        let mut driver = Driver::new(test.machine.first(), FLUSH_FEATURE);
        for count in [1, 0] {
            host.lock().errors.push_back(Some(libc::EIO));
            driver.send(0, WRITE, 0, &[1; 512]);
            assert_eq!(driver.result(), (IO_ERROR, 1));
            assert_eq!(test.events().len(), count, "there is a limit");
        }
        if has_io {
            host.block();
            driver.send(0, WRITE, 0, &[2; 512]);
            wait_until("the I/O", || host.lock().blocked == 1);
        }
        let result = test.detach();
        if has_io {
            test.is_not_over(&result);
            host.unblock();
        }
        test.check_detached(&result, &Flushed::Done, 0, 0);
        let events = Vec::from_iter(test.machine.events.lock().unwrap().try_iter());
        let is_expected =
            |event: &Event| matches!(event, Event::DiskError { slot, .. } if *slot == HOTPLUG_SLOT);
        assert!(
            events.len() == 1 && is_expected(&events[0]),
            "{has_io}: {events:?}"
        );
    }
}

/// Somebody stops all devices, for example to save the VM, while this one waits for its I/O. The end of
/// one never lets the device continue for the other.
#[test]
fn a_stop_and_a_detach_do_not_end_each_other() {
    for (stop_first, is_canceled) in [(false, false), (false, true), (true, false), (true, true)] {
        let host = FakeHost::new(DIRECT);
        let disk = host.disk(options());
        let test = Test::with_disk(&disk);
        drop(disk);
        let _unblock = unblock_at_the_end(&host);
        let mut driver = Driver::new(test.machine.first(), FLUSH_FEATURE);
        host.block();
        for n in 0..Driver::COUNT {
            driver.send(n, WRITE, n.into(), &[1; 512]);
        }
        wait_until("the I/O", || host.lock().blocked == 8);
        let (stopped, result) = std::thread::scope(|scope| {
            let devices = &test.machine.others;
            let stop = || scope.spawn(|| devices.lock().unwrap().stop(TIMEOUT));
            let (stop, result) = if stop_first {
                let stop = stop();
                test.wait_for_stops(true, false);
                (stop, test.detach())
            } else {
                let result = test.detach();
                test.wait_for_stops(false, true);
                (stop(), result)
            };
            // Otherwise the I/O could end before the second one has begun.
            test.wait_for_stops(true, true);
            test.is_not_over(&result);
            assert!(!stop.is_finished());
            if is_canceled {
                test.cancel();
                test.check_not_made(&result, NotMade::Canceled);
                assert!(!stop.is_finished());
            }
            host.unblock();
            (stop.join().unwrap().unwrap(), result)
        });
        if !is_canceled {
            test.check_detached(&result, &Flushed::Done, 0, 0);
        }
        // Nothing happens before the end of the stop.
        let used = driver.queue.used_index();
        assert!((8..Driver::COUNT).contains(&used), "{used}");
        std::thread::sleep(WATCH);
        assert_eq!(driver.queue.used_index(), used);
        drop(stopped);
        let mut failed = 0;
        for _ in 0..Driver::COUNT {
            failed += u16::from(driver.wait().1 != OK);
        }
        let expected = if is_canceled { 0 } else { Driver::COUNT - used };
        assert_eq!(failed, expected);
        driver.send(0, WRITE, 0, &[2; 512]);
        let status = if is_canceled { OK } else { IO_ERROR };
        assert_eq!(driver.result(), (status, 1));
    }
}

/// The same after the I/O: the disk has stopped, but nobody has decided yet whether it is detached. Neither
/// the guest nor the end of a pause of the VM lets it use its file.
#[test]
fn a_disk_that_has_stopped_for_the_host_begins_nothing() {
    let host = FakeHost::new(DIRECT);
    let test = Test::with_disk(&host.disk(options()));
    let device = test.machine.first();
    let mut driver = Driver::new(device, FLUSH_FEATURE);
    driver.send(0, WRITE, 0, &[1; 512]);
    assert_eq!(driver.result(), (OK, 1));
    let function = &test.machine.functions[0];
    for driver_is_new in [false, true] {
        let (stopped, io) = UnfinishedIo::begin(HOTPLUG_SLOT);
        function.begin_detach(stopped).unwrap();
        assert!(io.is_done());
        host.calls();
        if driver_is_new {
            device.reset();
            driver = Driver::new(device, FLUSH_FEATURE);
        }
        let used = driver.queue.used_index();
        driver.send(1, WRITE, 1, &[2; 512]);
        drop(test.machine.others.lock().unwrap().stop(TIMEOUT).unwrap());
        device.config_write(COMMAND, MEMORY);
        device.enable_pci();
        std::thread::sleep(WATCH);
        assert_eq!((host.calls(), driver.queue.used_index()), (vec![], used));

        function.cancel_detach(&mut SlowOperations::default());
        assert_eq!(driver.result(), (OK, 1));
        assert_eq!(host.content()[512..][..512], [2; 512]);
    }
}

/// The host gets the file only from a disk that has stopped for that and has no I/O. Until then, nothing
/// changes, whoever asks.
#[test]
fn the_file_stays_until_the_disk_has_stopped() {
    let host = FakeHost::new(DIRECT);
    let disk = host.disk(options());
    let file = disk.file_for_test();
    let test = Test::with_disk(&disk);
    drop(disk);
    let _unblock = unblock_at_the_end(&host);
    let mut driver = Driver::new(test.machine.first(), FLUSH_FEATURE);
    let function = &test.machine.functions[0];
    let stays = || {
        let left = function.detach(&mut SlowOperations::default());
        assert!(left.is_none());
        assert!(function.detached_since().is_none());
        assert_ne!(file.strong_count(), 0);
    };
    stays();
    host.block();
    driver.send(0, WRITE, 0, &[1; 512]);
    wait_until("the I/O", || host.lock().blocked == 1);
    let (stopped, io) = UnfinishedIo::begin(HOTPLUG_SLOT);
    function.begin_detach(stopped).unwrap();
    stays();
    host.unblock();
    assert_eq!(driver.result(), (OK, 1));
    wait_until("the disk stops", || io.is_done());
    function.cancel_detach(&mut SlowOperations::default());
    stays();
    driver.send(0, WRITE, 0, &[2; 512]);
    assert_eq!(driver.result(), (OK, 1));
    assert_eq!(host.content()[..512], [2; 512]);
}

/// Somebody who still has the disk changes its size. The guest does not hear of space that it cannot use.
#[test]
fn a_detached_disk_does_not_grow() {
    let host = FakeHost::new(DIRECT);
    let disk = host.disk(options());
    let test = Test::with_disk(&disk);
    let device = test.machine.first();
    let _driver = Driver::new(device, FLUSH_FEATURE);
    let capacity = || u64::from(device.read32(pci::CONFIG)) * 512;
    // Before that, it does.
    disk.set_size_for_test(disk.size() * 2);
    assert_eq!(capacity(), disk.size());
    // Nothing changes while it stops. If it continues, the guest learns it.
    let (stopped, _io) = UnfinishedIo::begin(HOTPLUG_SLOT);
    test.machine.functions[0].begin_detach(stopped).unwrap();
    let old = disk.size();
    disk.set_size_for_test(old * 2);
    assert_eq!(capacity(), old);
    test.machine.functions[0].cancel_detach(&mut SlowOperations::default());
    let before = disk.size();
    assert_eq!(capacity(), before);
    let result = test.detach();
    let function = &test.machine.functions[0];
    wait_until("the decision", || function.detached_since().is_some());
    disk.set_size_for_test(disk.size() * 2);
    assert_eq!(capacity(), before);
    test.is_not_over(&result);
    drop(disk);
    test.check_detached(&result, &Flushed::Done, 0, 0);
}

/// The guest has broken the queue while I/O was in flight. It needs a reset, but the host gets its file.
#[test]
fn a_disk_that_needs_a_reset_can_be_detached() {
    let host = FakeHost::new(DIRECT);
    let disk = host.disk(options());
    let file = disk.file_for_test();
    let test = Test::with_disk(&disk);
    drop(disk);
    let _unblock = unblock_at_the_end(&host);
    let device = test.machine.first();
    let mut driver = Driver::new(device, FLUSH_FEATURE);
    host.block();
    driver.send(0, WRITE, 0, &[1; 512]);
    wait_until("the I/O", || host.lock().blocked == 1);
    let result = test.detach();
    // More than the queue can have.
    let available = driver.queue.available() + 2;
    driver.queue.memory.guest_store_u16(available, 0x7000);
    device.notify(0);
    test.is_not_over(&result);
    host.unblock();
    test.check_detached(&result, &Flushed::Done, 0, 0);
    assert_eq!(file.strong_count(), 0);
    wait_until("the fault", || device.status() & 0x40 != 0);
    device.reset();
    everything_fails(&mut Driver::new(device, FLUSH_FEATURE));
}

/// The VMM has a defect that shows when an interrupt is sent. The device fails, but the host gets the file,
/// or the device can continue after a reset, and the control thread goes on.
#[test]
fn a_bug_does_not_keep_the_file() {
    for is_canceled in [false, true] {
        let host = FakeHost::new(DIRECT);
        let disk = host.disk(options());
        let file = disk.file_for_test();
        let test = Test::with_disk(&disk);
        drop(disk);
        let _unblock = unblock_at_the_end(&host);
        let device = test.machine.first();
        let mut driver = Driver::new(device, FLUSH_FEATURE);
        host.block();
        driver.send(0, WRITE, 0, &[1; 512]);
        wait_until("the I/O", || host.lock().blocked == 1);
        let result = test.detach();
        test.is_not_over(&result);
        let panics = &test.machine.logs[0].panic_in_send;
        panics.store(true, Ordering::SeqCst);
        if is_canceled {
            test.cancel();
            test.check_not_made(&result, NotMade::Canceled);
        }
        host.unblock();
        if !is_canceled {
            test.check_detached(&result, &Flushed::Done, 0, 0);
            assert_eq!(file.strong_count(), 0);
        }
        wait_until("the failure", || device.status() & 0x40 != 0);
        panics.store(false, Ordering::SeqCst);
        test.machine.update();
        device.reset();
        let mut driver = Driver::new(device, FLUSH_FEATURE);
        if is_canceled {
            driver.send(0, WRITE, 0, &[2; 512]);
            assert_eq!(driver.result(), (OK, 1));
        } else {
            everything_fails(&mut driver);
        }
    }
}
