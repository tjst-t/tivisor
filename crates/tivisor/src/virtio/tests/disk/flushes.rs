//! What a flush promises to the guest, also if it fails (S-J3).

use super::*;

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
        slot: SLOT,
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
    let host = FakeHost::new(DIRECT);
    let disk = host.disk(options());
    let (machine, _) = machine(&[&disk]);
    let _unblock = unblock_at_the_end(&host);
    let mut driver = Driver::new(machine.first(), FLUSH_FEATURE);
    host.block();
    driver.send(0, FLUSH, 0, &[]);
    wait_until("the flush", || host.lock().blocked == 1);
    host.lock().flush_errors.push_back(libc::EIO);
    let count = THREADS as u16;
    for n in 1..count {
        driver.send(n, FLUSH, 0, &[]);
    }
    host.unblock();
    for _ in 0..count {
        assert_eq!(driver.wait().1, IO_ERROR);
    }
    assert_eq!(host.calls(), [Call::Flush]);
}

/// The threads are not used up by flushes that wait for each other.
#[test]
fn slow_flushes_do_not_stop_other_io() {
    let host = FakeHost::new(DIRECT);
    let disk = host.disk(options());
    let (machine, _) = machine(&[&disk]);
    let _unblock = unblock_at_the_end(&host);
    let mut driver = Driver::new(machine.first(), FLUSH_FEATURE);
    host.block_flushes();
    let count = THREADS as u16 * 3;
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
    let host = FakeHost::new(DIRECT);
    let disk = host.disk(options());
    let (machine, _) = machine(&[&disk]);
    let _unblock = unblock_at_the_end(&host);
    let mut driver = Driver::new(machine.first(), 0);
    host.block();
    driver.send(0, FLUSH, 0, &[]);
    let count = THREADS as u16;
    for n in 1..count {
        driver.send(n, WRITE, 0, &[1; 512]);
    }
    driver.receive(count, READ, 0, 512);
    wait_until("all threads", || host.lock().blocked == THREADS);
    std::thread::sleep(WATCH);
    host.block_flushes();
    assert_eq!(driver.wait(), (count, OK, 513));
    host.unblock();
    for _ in 0..count {
        assert_eq!(driver.wait().1, OK);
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
            matches!(&event, Event::DiskError { slot: SLOT, error } if error.starts_with(text)),
            "{event:?}"
        );
    }
}
