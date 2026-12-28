//! What a flush promises to the guest, also if it fails (S-J3).

use super::*;
use crate::devices::{NotFlushed, NotStopped, StoppedDevices};
use crate::limit::Limit;

const LOST: &str = "an earlier flush of the disk has failed: ";

/// The host reports a lost write only once. Neither the guest nor a reset can end this.
#[test]
fn nothing_is_durable_after_a_failed_flush() {
    let host = FakeHost::new(DIRECT);
    let disk = host.disk(DiskOptions::default());
    let error = io::Error::from_raw_os_error(libc::EIO).to_string();
    let (first, _) = machine(&[&disk]);
    let mut driver = Driver::new(first.first(), FLUSH_FEATURE);
    assert_eq!(disk.flush_error(), None);
    host.lock().flush_errors.push_back(libc::EIO);
    driver.send(0, FLUSH, 0, &[]);
    assert_eq!(driver.result(), (IO_ERROR, 1));
    assert_eq!(disk.flush_error(), Some(&*error));
    assert_eq!(host.calls(), [Call::Flush]);
    // A guest that knows flushes learns the problem from them.
    driver.send(0, WRITE, 0, &[1; 512]);
    assert_eq!(driver.result(), (OK, 1));
    drop(driver);

    let check = |machine: &Machine| {
        for features in [FLUSH_FEATURE, 0] {
            host.calls();
            let mut driver = Driver::new(machine.first(), features);
            driver.send(0, FLUSH, 0, &[]);
            assert_eq!(driver.result(), (IO_ERROR, 1));
            assert_eq!(host.calls(), []);
            driver.receive(0, READ, 0, 512);
            assert_eq!(driver.result(), (OK, 513));
            // Without flushes, the end of a write is the promise.
            let expected = if features == 0 { IO_ERROR } else { OK };
            driver.send(0, WRITE, 0, &[2; 512]);
            assert_eq!(driver.result(), (expected, 1));
            driver.send(0, WRITE_ZEROES, 0, &ranges(&[(0, 1, 0)]));
            assert_eq!(driver.result(), (expected, 1));
            assert_eq!(host.calls().len(), if features == 0 { 1 } else { 3 });
            assert!(!disk.is_waiting());
            driver.device.reset();
        }
    };
    first.first().reset();
    check(&first);
    first.end();
    // After a reset of the VM, the operator learns it again.
    let (second, _) = machine(&[&disk]);
    check(&second);
    let event = second.next_event();
    let expected = Event::DiskError {
        slot: SLOT.into(),
        error: format!("{LOST}{error}"),
    };
    assert_eq!(event, expected);
    // Another disk is not affected.
    let other = host.disk(DiskOptions::default());
    assert_eq!(other.flush_error(), None);
}

/// Only one of them can get the error from the host.
#[test]
fn flushes_at_the_same_time_share_a_failure() {
    for threads in THREAD_COUNTS {
        let host = FakeHost::new(DIRECT);
        let disk = host.disk(options_with(threads));
        let (machine, _) = machine(&[&disk]);
        let _unblock = unblock_at_the_end(&host);
        let mut driver = Driver::new(machine.first(), FLUSH_FEATURE);
        host.block();
        driver.send(0, FLUSH, 0, &[]);
        wait_until("the flush", || host.lock().blocked == 1);
        host.lock().flush_errors.push_back(libc::EIO);
        let count = threads as u16;
        for n in 1..count {
            driver.send(n, FLUSH, 0, &[]);
        }
        host.unblock();
        for _ in 0..count {
            assert_eq!(driver.wait().1, IO_ERROR);
        }
        assert_eq!(host.calls(), [Call::Flush]);
    }
}

/// The threads are not used up by flushes that wait for each other.
#[test]
fn slow_flushes_do_not_stop_other_io() {
    for threads in THREAD_COUNTS {
        let host = FakeHost::new(DIRECT);
        let disk = host.disk(options_with(threads));
        let (machine, _) = machine(&[&disk]);
        let _unblock = unblock_at_the_end(&host);
        let mut driver = Driver::new(machine.first(), FLUSH_FEATURE);
        host.block_flushes();
        let count = threads as u16 + 16;
        for n in 0..count {
            driver.send(n, FLUSH, 0, &[]);
        }
        driver.receive(count, READ, 0, 512);
        assert_eq!(driver.wait(), (count, OK, 513));
        host.unblock();
        let mut ends: Vec<_> = (0..count).map(|_| driver.wait()).collect();
        ends.sort_unstable();
        let expected = (0..count).map(|n| (n, OK, 1));
        assert_eq!(ends, expected.collect::<Vec<_>>());
    }
}

/// The result of a flush that runs already says nothing about later writes.
#[test]
fn a_flush_covers_all_writes_before_it() {
    let host = FakeHost::new(DIRECT);
    let disk = host.disk(options());
    let (machine, _) = machine(&[&disk]);
    let _unblock = unblock_at_the_end(&host);
    let mut driver = Driver::new(machine.first(), FLUSH_FEATURE);
    for turn in 1..20_u8 {
        host.block_flushes();
        driver.send(0, FLUSH, 0, &[]);
        wait_until("the flush", || host.lock().blocked == 1);
        driver.send(1, WRITE, 0, &[turn; 512]);
        assert_eq!(driver.wait(), (1, OK, 1));
        driver.send(2, FLUSH, 0, &[]);
        host.unblock();
        let mut ends = [driver.wait(), driver.wait()];
        assert_eq!(host.durable()[..512], [turn; 512]);
        ends.sort_unstable();
        assert_eq!(ends, [(0, OK, 1), (2, OK, 1)]);
    }
}

/// Repeating the zeros and the flush could hide that other data is lost.
#[test]
fn a_failed_flush_for_zeros_is_a_failed_flush() {
    let host = FakeHost::new(DIRECT);
    let disk = host.disk(DiskOptions::default());
    let (machine, _) = machine(&[&disk]);
    let mut driver = Driver::new(machine.first(), 0);
    host.lock().flush_errors.push_back(libc::ENOSPC);
    driver.send(0, WRITE_ZEROES, 0, &ranges(&[(0, 1, 0)]));
    assert_eq!(driver.result(), (IO_ERROR, 1));
    assert!(!disk.is_waiting());
    assert!(!disk.retry());
    assert!(disk.flush_error().is_some());
    assert_eq!(host.calls(), [Call::Zero(0, 512, false), Call::Flush]);
    driver.send(0, WRITE, 0, &[1; 512]);
    assert_eq!(driver.result(), (IO_ERROR, 1));
    assert_eq!(host.calls(), []);
}

/// The flush that runs already can get the error for a write that ends now.
#[test]
fn a_durable_write_shares_the_failure_of_a_flush() {
    for (error, status) in [(None, OK), (Some(libc::EIO), IO_ERROR)] {
        let host = FakeHost::new(DIRECT);
        let disk = host.disk(DiskOptions::default());
        let (machine, _) = machine(&[&disk]);
        let _unblock = unblock_at_the_end(&host);
        // The guest does not know flushes, but uses them.
        let mut driver = Driver::new(machine.first(), 0);
        host.block_flushes();
        driver.send(0, FLUSH, 0, &[]);
        wait_until("the flush", || host.lock().blocked == 1);
        host.lock().flush_errors.extend(error);
        driver.send(1, WRITE, 0, &[1; 512]);
        let write = Call::Write(0, 512);
        wait_until("the write", || host.lock().calls.contains(&write));
        std::thread::sleep(WATCH);
        assert_eq!(driver.queue.used_index(), 0);
        host.unblock();
        let mut ends = [driver.wait(), driver.wait()];
        ends.sort_unstable();
        assert_eq!(ends, [(0, status, 1), (1, status, 1)]);
        assert!(!disk.is_waiting());
    }
}

/// The flush can also fail while the host still writes. Then the write sees no flush at its end.
#[test]
fn a_durable_write_shares_the_failure_of_a_flush_that_has_ended() {
    for (error, status) in [(None, OK), (Some(libc::EIO), IO_ERROR)] {
        let host = FakeHost::new(DIRECT);
        let disk = host.disk(DiskOptions::default());
        let (machine, _) = machine(&[&disk]);
        let _unblock = unblock_at_the_end(&host);
        let mut driver = Driver::new(machine.first(), 0);
        host.block_only(|call| call != Call::Flush);
        driver.send(0, WRITE, 0, &[1; 512]);
        wait_until("the write", || host.lock().blocked == 1);
        host.lock().flush_errors.extend(error);
        driver.send(1, FLUSH, 0, &[]);
        assert_eq!(driver.wait(), (1, status, 1));
        host.unblock();
        assert_eq!(driver.wait(), (0, status, 1));
    }
}

/// Nothing else tells the device that it can continue: no request ends, and the guest sends no
/// notification.
#[test]
fn threads_that_do_not_wait_for_a_flush_take_other_requests() {
    for threads in THREAD_COUNTS {
        let host = FakeHost::new(DIRECT);
        let disk = host.disk(options_with(threads));
        let (machine, _) = machine(&[&disk]);
        let _unblock = unblock_at_the_end(&host);
        let mut driver = Driver::new(machine.first(), 0);
        host.block();
        driver.send(0, FLUSH, 0, &[]);
        let count = threads as u16;
        for n in 1..count {
            driver.send(n, WRITE, 0, &[1; 512]);
        }
        driver.receive(count, READ, 0, 512);
        wait_until("all threads", || host.lock().blocked == threads);
        std::thread::sleep(WATCH);
        host.block_flushes();
        assert_eq!(driver.wait(), (count, OK, 513));
        host.unblock();
        for _ in 0..count {
            assert_eq!(driver.wait().1, OK);
        }
    }
}

/// The error of a lost write can reach any flush, but only one. Then the guest must not hear of
/// a success for a write that is lost, whichever request got the error.
#[test]
fn no_lost_write_is_a_success_without_flushes() {
    const WRITES: usize = 24;
    for write_errors in [WriteErrors::Report, WriteErrors::Wait] {
        let mut failures = 0;
        for round in 0..60 {
            let host = FakeHost::new(DIRECT);
            let disk = host.disk(DiskOptions {
                write_errors,
                ..DiskOptions::default()
            });
            let (machine, _) = machine(&[&disk]);
            let mut driver = Driver::new(machine.first(), 0);
            host.lock().loses = Some(round % WRITES + 1);
            for n in 0..WRITES as u16 {
                driver.send(n, WRITE, n.into(), &[0xc5; 512]);
            }
            for _ in 0..WRITES {
                let (n, status, _) = driver.wait();
                let is_durable = host.durable()[usize::from(n) * 512..][..512] == [0xc5; 512];
                assert!(status == IO_ERROR || is_durable, "request {n} is lost");
                failures += usize::from(status == IO_ERROR);
            }
            assert!(disk.flush_error().is_some());
            assert!(!disk.is_waiting());
        }
        assert!(failures >= 60);
    }
}

/// A flush has nothing to do, and an error would be about the writes of somebody else.
#[test]
fn a_disk_that_is_read_only_needs_no_flush() {
    let host = FakeHost::new(DIRECT);
    let disk = host.disk(DiskOptions {
        read_only: true,
        ..DiskOptions::default()
    });
    let (machine, _) = machine(&[&disk]);
    host.lock().flush_errors.push_back(libc::EIO);
    for features in [0, FLUSH_FEATURE] {
        let mut driver = Driver::new(machine.first(), features);
        driver.send(0, FLUSH, 0, &[]);
        assert_eq!(driver.result(), (OK, 1));
        driver.device.reset();
    }
    assert_eq!(host.calls(), []);
    assert_eq!(disk.flush_error(), None);
}

/// Such a guest never asks for a flush, so nothing else would tell the operator again.
#[test]
fn a_write_that_cannot_be_durable_is_reported() {
    let host = FakeHost::new(DIRECT);
    let disk = host.disk(DiskOptions::default());
    host.lock().flush_errors.push_back(libc::EIO);
    for text in ["cannot flush the disk: ", LOST] {
        // Another VM, so the limit for events starts again.
        let (machine, _) = machine(&[&disk]);
        let mut driver = Driver::new(machine.first(), 0);
        driver.send(0, WRITE, 0, &[1; 512]);
        assert_eq!(driver.result(), (IO_ERROR, 1));
        let event = machine.next_event();
        assert!(
            matches!(&event, Event::DiskError { slot: PCI_SLOT, error } if error.starts_with(text)),
            "{event:?}"
        );
    }
}

/// The flush of whoever saves the VM, up to a limit.
fn flush(stopped: &StoppedDevices, limit: Duration) -> Result<(), NotFlushed> {
    stopped.flush(&Limit::new(limit))
}

/// Begins a flush that the host does not end, and gives up. The devices continue.
#[track_caller]
fn give_up_a_flush(host: &FakeHost, devices: &mut Devices) -> Instant {
    let stopped = devices.stop(TIMEOUT).unwrap();
    host.block_flushes();
    let result = flush(&stopped, SHORT);
    // The thread of the disk can be later than the limit.
    wait_until("the flush", || host.lock().blocked == 1);
    unfinished(result)
}

/// When the flush of the only disk began.
#[track_caller]
fn unfinished(result: Result<(), NotFlushed>) -> Instant {
    match result {
        Err(NotFlushed::NotStopped(NotStopped::Unfinished(list))) => {
            assert_eq!(list.len(), 1);
            assert_eq!(list[0].slot, SLOT.into());
            list[0].since.unwrap()
        }
        other => panic!("{other:?}"),
    }
}

/// A limit for what must fail. The result does not depend on it.
const SHORT: Duration = Duration::from_millis(20);

/// Before a save succeeds, what the guest believes to be written has to survive a power failure.
/// Each disk is flushed while the others are.
#[test]
fn a_save_flushes_all_disks_together() {
    let hosts = [(); 4].map(|()| FakeHost::new(DIRECT));
    let _unblock = hosts.each_ref().map(unblock_at_the_end);
    let read_only = DiskOptions {
        read_only: true,
        ..options()
    };
    let disks = [options(), options(), read_only, options()];
    let disks: Vec<_> = hosts.iter().zip(disks).map(|(h, o)| h.disk(o)).collect();
    let (machine, mut devices) = machine(&disks.iter().collect::<Vec<_>>());
    // The guest never uses the second disk, but another VM can have.
    let mut drivers = [SLOT, SLOT + 2, SLOT + 3].map(|slot| {
        let mut driver = Driver::new(machine.device(slot), FLUSH_FEATURE);
        driver.receive(0, READ, 0, 512);
        assert_eq!(driver.wait(), (0, OK, 513));
        driver
    });
    // This one has failed before. From now on, its host would say that all is well.
    hosts[3].lock().flush_errors.push_back(libc::EIO);
    drivers[2].send(0, FLUSH, 0, &[]);
    assert_eq!(drivers[2].wait(), (0, IO_ERROR, 1));
    assert_eq!(hosts[3].calls(), [Call::Read(0, 512), Call::Flush]);
    let driver = &mut drivers[0];
    driver.send(0, WRITE, 0, &[7; 512]);
    assert_eq!(driver.wait(), (0, OK, 1));
    assert!(hosts[0].durable() != hosts[0].content());
    let [first, second, read_only, failed] = &hosts;
    [first, second].iter().for_each(|host| host.block());
    let stopped = devices.stop(TIMEOUT).unwrap();
    std::thread::scope(|scope| {
        let result = scope.spawn(|| flush(&stopped, TIMEOUT));
        wait_until("both flushes", || {
            [first, second].iter().all(|host| host.lock().blocked == 1)
        });
        first.unblock();
        wait_until("the first flush", || first.lock().blocked == 0);
        std::thread::sleep(WATCH);
        assert!(!result.is_finished(), "the second disk is not flushed yet");
        second.unblock();
        assert_eq!(result.join().unwrap(), Ok(()));
    });
    assert_eq!(first.durable()[..512], [7; 512]);
    assert_eq!(first.calls().last(), Some(&Call::Flush));
    assert_eq!(second.calls(), [Call::Flush]);
    assert_eq!(read_only.calls(), [Call::Read(0, 512)]);
    assert_eq!(failed.calls(), []);
}

/// The guest can break its driver at any time. What it has written before that still counts.
#[test]
fn a_save_flushes_a_failed_device() {
    let host = FakeHost::new(DIRECT);
    let (machine, mut devices) = machine(&[&host.disk(options())]);
    let mut driver = Driver::new(machine.first(), FLUSH_FEATURE);
    driver.send(0, WRITE, 0, &[7; 512]);
    assert_eq!(driver.wait(), (0, OK, 1));
    // A descriptor that the queue does not have.
    driver.queue.offer(256);
    driver.device.notify(0);
    wait_until("the failure", || driver.device.status() & NEEDS_RESET != 0);
    let stopped = devices.stop(TIMEOUT).unwrap();
    assert_eq!(flush(&stopped, TIMEOUT), Ok(()));
    assert_eq!(host.durable()[..512], [7; 512]);
}

/// The save ends at once, although the host still flushes the other disk. The disk remembers the
/// failure, and the next save has it instead of failing again.
#[test]
fn a_failed_flush_for_a_save_is_a_failed_flush() {
    let hosts = [(); 2].map(|()| FakeHost::new(DIRECT));
    let _unblock = hosts.each_ref().map(unblock_at_the_end);
    let disks = hosts.each_ref().map(|host| host.disk(options()));
    let (machine, mut devices) = machine(&disks.each_ref());
    let mut driver = Driver::new(machine.device(SLOT + 1), FLUSH_FEATURE);
    hosts[0].block_flushes();
    hosts[1].lock().flush_errors.push_back(libc::EIO);
    let error = io::Error::from_raw_os_error(libc::EIO).to_string();
    let stopped = devices.stop(TIMEOUT).unwrap();
    let failure = NotFlushed::Failed {
        slot: (SLOT + 1).into(),
        error: error.clone(),
    };
    assert_eq!(flush(&stopped, TIMEOUT), Err(failure));
    assert_eq!(disks[1].flush_error(), Some(&*error));
    drop(stopped);
    let event = Event::DiskError {
        slot: (SLOT + 1).into(),
        error: format!("cannot flush the disk: {error}"),
    };
    assert_eq!(machine.next_event(), event);
    driver.send(0, WRITE, 0, &[1; 512]);
    assert_eq!(driver.result(), (OK, 1));
    driver.send(0, FLUSH, 0, &[]);
    assert_eq!(driver.result(), (IO_ERROR, 1));
    assert_eq!(hosts[1].calls(), [Call::Flush, Call::Write(0, 512)]);
    hosts[0].unblock();
    let stopped = devices.stop(TIMEOUT).unwrap();
    assert_eq!(flush(&stopped, TIMEOUT), Ok(()));
    assert_eq!(hosts[1].calls(), []);
}

/// The host cannot cancel a flush. The guest continues meanwhile, and only its own flushes wait.
/// The result of the old flush says nothing about what was written since then.
#[test]
fn the_guest_works_during_a_flush_that_a_save_has_given_up() {
    for (features, error) in [
        (FLUSH_FEATURE, None),
        (FLUSH_FEATURE, Some(libc::EIO)),
        (0, None),
        (0, Some(libc::EIO)),
    ] {
        let host = FakeHost::new(DIRECT);
        let _unblock = unblock_at_the_end(&host);
        let disk = host.disk(options());
        let (machine, mut devices) = machine(&[&disk]);
        let mut driver = Driver::new(machine.first(), features);
        let since = give_up_a_flush(&host, &mut devices);
        driver.receive(0, READ, 0, 512);
        assert_eq!(driver.wait(), (0, OK, 513));
        driver.send(1, WRITE, 1, &[9; 512]);
        if features != 0 {
            assert_eq!(driver.wait(), (1, OK, 1));
        }
        let count = driver.queue.used_index();
        driver.send(2, FLUSH, 0, &[]);
        driver.receive(3, READ, 0, 512);
        assert_eq!(driver.wait(), (3, OK, 513));
        std::thread::sleep(WATCH);
        assert_eq!(driver.queue.used_index(), count + 1);

        // Another save waits for the same flush, and does not begin a second one.
        match devices.stop(SHORT) {
            Err(NotStopped::Unfinished(list)) => {
                assert!(list.len() == 1 && list[0].since == Some(since), "{list:?}");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(host.lock().blocked, 1);
        host.lock().flush_errors.extend(error);
        host.unblock();
        let status = if error.is_some() { IO_ERROR } else { OK };
        if features == 0 {
            let mut ends = [driver.wait(), driver.wait()];
            ends.sort_unstable();
            assert_eq!(ends, [(1, status, 1), (2, status, 1)]);
        } else {
            assert_eq!(driver.wait(), (2, status, 1));
        }
        assert_eq!(disk.flush_error().is_some(), error.is_some());
        let is_durable = host.durable()[512..1024] == [9; 512];
        assert_eq!(is_durable, error.is_none());
        let flushes = host.calls().iter().filter(|&&c| c == Call::Flush).count();
        assert!(if error.is_some() {
            flushes == 1
        } else {
            (2..=3).contains(&flushes)
        });

        // The next save has nothing to wait for.
        let stopped = devices.stop(TIMEOUT).unwrap();
        assert_eq!(flush(&stopped, TIMEOUT), Ok(()));
        let expected = if error.is_some() { 0 } else { 1 };
        assert_eq!(host.calls().len(), expected);
    }
}

/// The flush does not use the RAM of the guest. The next driver waits for it only with its flushes.
#[test]
fn a_reset_does_not_wait_for_a_flush_that_a_save_has_given_up() {
    let host = FakeHost::new(DIRECT);
    let _unblock = unblock_at_the_end(&host);
    let (machine, mut devices) = machine(&[&host.disk(options())]);
    drop(Driver::new(machine.first(), 0));
    give_up_a_flush(&host, &mut devices);
    machine.first().reset();
    let mut driver = Driver::new(machine.first(), FLUSH_FEATURE);
    // This waits for the end of all I/O.
    machine.first().config_write(COMMAND, MEMORY);
    machine.first().enable_pci();
    driver.send(0, WRITE, 0, &[1; 512]);
    assert_eq!(driver.wait(), (0, OK, 1));
    driver.send(1, FLUSH, 0, &[]);
    assert_eq!(host.calls(), [Call::Write(0, 512)]);
    host.unblock();
    assert_eq!(driver.wait(), (1, OK, 1));
    assert_eq!(host.calls(), [Call::Flush; 2]);
}

/// Nothing waits for the host at the end of the VM. The file and its lock stay until the flush has
/// ended, as with a request of the guest.
#[test]
fn the_vm_can_end_during_a_flush_for_a_save() {
    let host = FakeHost::new(DIRECT);
    let _unblock = unblock_at_the_end(&host);
    let disk = host.disk(options());
    let file = disk.file_for_test();
    let (machine, mut devices) = machine(&[&disk]);
    let log = Arc::downgrade(&machine.logs[0]);
    drop(disk);
    host.block_flushes();
    let stopped = devices.stop(TIMEOUT).unwrap();
    std::thread::scope(|scope| {
        let result = scope.spawn(|| flush(&stopped, SHORT));
        wait_until("the flush", || host.lock().blocked == 1);
        machine.end();
        assert!(result.join().unwrap().is_err());
    });
    assert_eq!(
        flush(&stopped, TIMEOUT),
        Err(NotFlushed::NotStopped(NotStopped::Ended))
    );
    drop(stopped);
    assert!(file.upgrade().is_some());
    assert!(log.upgrade().is_some(), "the next VM could use the file");
    host.unblock();
    wait_until("the end of the VM", || log.upgrade().is_none());
    assert!(file.upgrade().is_none());
}

/// A flush of the guest that waits for one that a save has given up does not use the RAM either. It
/// goes back to its queue, and the guest gets no result for it. A failure of the old flush is not
/// forgotten: it is also the result of whatever the guest asks for later.
#[test]
fn nobody_waits_for_requests_that_wait_for_a_flush() {
    for error in [None, Some(libc::EIO)] {
        for resets in [false, true] {
            for features in [FLUSH_FEATURE, 0] {
                println!("{error:?} {resets} {features}");
                let host = FakeHost::new(DIRECT);
                let _unblock = unblock_at_the_end(&host);
                let disk = host.disk(options());
                let (machine, mut devices) = machine(&[&disk]);
                let mut driver = Driver::new(machine.first(), features);
                give_up_a_flush(&host, &mut devices);
                driver.send(0, FLUSH, 0, &[]);
                driver.send(1, WRITE, 0, &[1; 512]);
                // The write of this guest is durable, so it waits too.
                let waiting = if features == 0 { 2 } else { 1 };
                if features != 0 {
                    assert_eq!(driver.wait(), (1, OK, 1));
                }
                let used = driver.queue.used_index();
                wait_until("the write", || {
                    host.lock().calls.contains(&Call::Write(0, 512))
                });
                let io = machine.functions[0].io_for_test();
                assert!(io.has_io());

                // These return after the end of all I/O.
                if resets {
                    machine.first().reset();
                } else {
                    machine.first().config_write(COMMAND, MEMORY);
                }
                assert!(!io.has_io());
                assert_eq!(host.lock().blocked, 1);
                assert_eq!(driver.queue.used_index(), used);
                assert_eq!(driver.status(0), 0xaa);
                if features == 0 {
                    assert_eq!(driver.status(1), 0xaa);
                }

                // The requests that went back begin again, but not those from before a reset.
                if resets {
                    driver = Driver::new(machine.first(), features);
                    driver.send(0, FLUSH, 0, &[]);
                    driver.send(1, WRITE, 0, &[1; 512]);
                    if features != 0 {
                        assert_eq!(driver.wait(), (1, OK, 1));
                    }
                } else {
                    machine.first().enable_pci();
                }
                host.lock().flush_errors.extend(error);
                host.unblock();
                let status = if error.is_some() { IO_ERROR } else { OK };
                for _ in 0..waiting {
                    assert_eq!(driver.wait().1, status);
                }
                assert_eq!(disk.flush_error().is_some(), error.is_some());
                let flushes = host.calls().iter().filter(|&&c| c == Call::Flush).count();
                assert!(if error.is_some() {
                    flushes == 1
                } else {
                    flushes > 1
                });
                let is_durable = host.durable()[..512] == [1; 512];
                assert_eq!(is_durable, error.is_none());
            }
        }
    }
}

/// Any number of requests can wait for the flush, because they need no thread. None may stay, and none
/// may be lost.
#[test]
fn all_requests_that_wait_for_a_flush_go_back() {
    const COUNT: u16 = Driver::COUNT;
    for threads in THREAD_COUNTS {
        for what in ["reset", "bus master", "end"] {
            let host = FakeHost::new(DIRECT);
            let _unblock = unblock_at_the_end(&host);
            let (machine, mut devices) = machine(&[&host.disk(options_with(threads))]);
            // Without flushes, each write needs one.
            let mut driver = Driver::new(machine.first(), 0);
            give_up_a_flush(&host, &mut devices);
            for n in 0..COUNT {
                driver.send(n, WRITE, n.into(), &[n as u8 + 1; 512]);
            }
            let device = &machine.functions[0];
            wait_until("the writes", || {
                device.waiting_for_flush_for_test() == usize::from(COUNT)
            });
            let (sender, left) = mpsc::channel();
            let (for_act, io) = (Arc::clone(&host), device.io_for_test().clone());
            device.after_giving_up_for_test(move |backend| {
                let left = (backend.waiting_for_flush(), io.io_count_for_test());
                sender.send(left).unwrap();
                // After a failure, nobody can wait forever.
                for_act.unblock();
            });
            let mut work = HostWork::without_control();
            match what {
                "reset" => machine.first().reset(),
                "bus master" => machine.first().config_write(COMMAND, MEMORY),
                _ => {
                    let io = work.wait_for_io(SLOT.into());
                    device.vm_ended(&mut work.operations, io);
                }
            }
            assert_eq!(left.recv_timeout(TIMEOUT), Ok((0, 0)), "{threads} {what}");
            assert_eq!(driver.queue.used_index(), 0, "{threads} {what}");
            if what == "bus master" {
                machine.first().enable_pci();
                let mut ends: Vec<_> = (0..COUNT).map(|_| driver.wait()).collect();
                ends.sort_unstable();
                let expected = (0..COUNT).map(|n| (n, OK, 1));
                assert_eq!(ends, expected.collect::<Vec<_>>());
            }
        }
    }
}

/// Requests can begin to wait for the flush after somebody has begun to wait for them.
#[test]
fn a_request_goes_back_if_somebody_waits_already() {
    let host = FakeHost::new(DIRECT);
    let _unblock = unblock_at_the_end(&host);
    let (machine, mut devices) = machine(&[&host.disk(options())]);
    let mut driver = Driver::new(machine.first(), 0);
    give_up_a_flush(&host, &mut devices);
    host.block();
    driver.send(0, WRITE, 0, &[1; 512]);
    wait_until("the write", || host.lock().blocked == 2);
    std::thread::scope(|scope| {
        let turn_off = scope.spawn(|| machine.first().config_write(COMMAND, MEMORY));
        wait_until("the bus master", || {
            machine.functions[0].io_for_test().is_waited_for()
        });
        host.block_flushes();
        turn_off.join().unwrap();
    });
    assert_eq!(host.lock().blocked, 1);
    assert_eq!(driver.queue.used_index(), 0);
    machine.first().enable_pci();
    host.unblock();
    assert_eq!(driver.wait(), (0, OK, 1));
}

/// The same if a request needs the flush only when the others were put back already. Its thread has
/// to find that somebody waits, or the request would stay until the host has ended the flush.
#[test]
fn a_request_goes_back_if_it_is_later_than_the_others() {
    for what in ["reset", "bus master", "end"] {
        let host = FakeHost::new(DIRECT);
        let _unblock = unblock_at_the_end(&host);
        let (machine, mut devices) = machine(&[&host.disk(options())]);
        let mut driver = Driver::new(machine.first(), 0);
        give_up_a_flush(&host, &mut devices);
        host.block();
        // It is durable, so it needs the flush after it was written.
        driver.send(0, WRITE, 0, &[1; 512]);
        wait_until("the write", || host.lock().blocked == 2);
        let device = &machine.functions[0];
        let (sender, stays) = mpsc::channel();
        let (for_act, io) = (Arc::clone(&host), device.io_for_test().clone());
        device.after_giving_up_for_test(move |backend| {
            for_act.block_flushes();
            wait_until("the request", || {
                !io.has_io() || backend.waiting_for_flush() == 1
            });
            sender.send(io.has_io()).unwrap();
            // After a failure, nobody can wait forever.
            for_act.unblock();
        });
        let mut work = HostWork::without_control();
        match what {
            "reset" => machine.first().reset(),
            "bus master" => machine.first().config_write(COMMAND, MEMORY),
            _ => {
                let io = work.wait_for_io(SLOT.into());
                device.vm_ended(&mut work.operations, io);
            }
        }
        assert!(!stays.recv_timeout(TIMEOUT).unwrap(), "{what}");
        assert_eq!(driver.queue.used_index(), 0, "{what}");
    }
}

/// Whoever creates the next VM has to wait, and tells the operator for which device.
#[test]
fn the_end_of_the_vm_counts_a_flush_for_a_save_as_unfinished() {
    let host = FakeHost::new(DIRECT);
    let _unblock = unblock_at_the_end(&host);
    let (machine, mut devices) = machine(&[&host.disk(options())]);
    let mut driver = Driver::new(machine.first(), FLUSH_FEATURE);
    give_up_a_flush(&host, &mut devices);
    driver.send(0, FLUSH, 0, &[]);
    let mut work = HostWork::without_control();
    let device = &machine.functions[0];
    let io = work.wait_for_io(SLOT.into());
    // Before that, its thread would put it back itself.
    wait_until("the request", || device.waiting_for_flush_for_test() == 1);
    assert!(device.io_for_test().has_io());
    device.vm_ended(&mut work.operations, io);
    // Only the flush is left, and no request of the guest.
    assert!(!device.io_for_test().has_io());
    assert!(!work.io[0].is_done());

    // No other work begins, because nobody would know about it.
    let for_stop = Arc::clone(&host);
    let unblock = move || for_stop.unblock();
    // The stop comes first, so that it has to wait for the flush.
    device.io_for_test().before_next_look_for_test(unblock);
    let stopping = devices.stop(TIMEOUT);
    wait_until("the end of the flush", || work.io[0].is_done());
    let ended = Err(NotFlushed::NotStopped(NotStopped::Ended));
    assert_eq!(flush(&stopping.unwrap(), TIMEOUT), ended);
    assert_eq!(host.calls(), [Call::Flush]);
}
