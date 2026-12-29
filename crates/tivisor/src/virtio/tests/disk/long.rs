//! Requests that are much longer than the RAM of the guest, because all of their parts are the
//! same RAM. Nobody waits for their end.

use super::saved::Snapshot;
use super::*;
use crate::blockers::{Code, DeviceFacts, Facts};
use crate::machine::VmState;

/// A host that does everything at once, except for the first call.
#[derive(Default)]
pub(super) struct Endless {
    /// The length of each call.
    pub(super) calls: Mutex<Vec<u64>>,
    pub(super) open: AtomicBool,
    /// The number of a call that does not end until this changes.
    held: AtomicUsize,
}

impl Endless {
    fn call(&self, len: u64) {
        let number = {
            let mut calls = self.calls.lock().unwrap();
            calls.push(len);
            calls.len()
        };
        // Longer than one wait of a test, so that a slow test shows what it waited for.
        let start = Instant::now();
        while !self.open.load(Ordering::SeqCst) || self.held.load(Ordering::SeqCst) == number {
            assert!(start.elapsed() < TIMEOUT * 10, "nobody ends the call");
            std::thread::sleep(Duration::from_micros(100));
        }
    }

    pub(super) fn calls(&self) -> usize {
        self.calls.lock().unwrap().len()
    }

    pub(super) fn sum(&self) -> u64 {
        self.calls.lock().unwrap().iter().sum()
    }
}

impl Storage for Endless {
    unsafe fn read(&self, _: BorrowedFd, ranges: &[libc::iovec], _: u64) -> io::Result<usize> {
        let len = ranges.iter().map(|r| r.iov_len).sum();
        self.call(len as u64);
        Ok(len)
    }
    unsafe fn write(
        &self,
        file: BorrowedFd,
        ranges: &[libc::iovec],
        position: u64,
    ) -> io::Result<usize> {
        // SAFETY: nothing uses the ranges.
        unsafe { self.read(file, ranges, position) }
    }
    fn flush(&self, _: BorrowedFd) -> io::Result<()> {
        Ok(())
    }
    fn zero(&self, _: BorrowedFd, _: u64, _: u64, _: bool) -> io::Result<bool> {
        Ok(false)
    }
    fn discard(&self, _: BorrowedFd, _: u64, len: u64) -> io::Result<bool> {
        self.call(len);
        Ok(true)
    }
    fn loses_discarded(&self) -> bool {
        true
    }
}

const SIZE: u64 = 8 << 30;
/// Most descriptors for data.
const PARTS: u64 = 254;
/// A part of the RAM after the header and the status.
const START: u64 = 0x22_0000;
const PART: u64 = 0x1e_0000;

pub(super) fn endless() -> (Arc<Endless>, Disk) {
    let storage = Arc::new(Endless::default());
    let file = File::open("/dev/null").unwrap().into();
    let options = DiskOptions {
        discard: true,
        ..options()
    };
    let for_disk = Arc::clone(&storage) as _;
    let disk = Disk::with_storage(file, for_disk, SIZE, DIRECT, options).unwrap();
    (storage, disk)
}

/// The requests that need many calls: the kind, and whether the memory is aligned.
const LONG: [(u32, bool); 6] = [
    (READ, true),
    (READ, false),
    (WRITE, true),
    (WRITE, false),
    (DISCARD, true),
    (WRITE_ZEROES, true),
];

/// Offers one of these requests. Returns how much of it the used length covers.
fn offer(driver: &mut Driver, kind: u32, aligned: bool) -> u32 {
    if matches!(kind, DISCARD | WRITE_ZEROES) {
        let count = if kind == DISCARD { 16 } else { 1 };
        driver.send(0, kind, 0, &ranges(&vec![(0, 64 << 11, 0); count]));
        return 0;
    }
    offer_parts(driver, kind, aligned, &[PART; PARTS as usize])
}

/// Offers a request with parts of these lengths, which all begin at the same address.
fn offer_parts(driver: &mut Driver, kind: u32, aligned: bool, lens: &[u64]) -> u32 {
    let is_read = kind == READ;
    let mut parts = vec![(Driver::header(0), 16, false)];
    parts.extend(lens.iter().map(|&len| (START, len, is_read)));
    if !aligned {
        // The first sector is in two parts.
        parts[1] = (START + 1, 511, is_read);
        parts[2] = (START, 1, is_read);
    }
    parts.push((Driver::status_at(0), 1, true));
    let len: u64 = parts.iter().map(|part| part.1).sum::<u64>() - 17;
    assert!(len.is_multiple_of(512));
    driver.write_header(0, kind, 0);
    driver.offer(0, &parts);
    driver.device.notify(0);
    if is_read { len as u32 } else { 0 }
}

fn tracker(machine: &Machine) -> IoTracker {
    machine.functions[0].io_for_test().clone()
}

/// Each time, the device does not much more than what it needs for small requests.
#[test]
fn a_stop_and_a_reset_do_not_wait_for_long_requests() {
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Act {
        Stop,
        Reset,
        BusMaster,
        End,
    }
    for (kind, aligned) in LONG {
        for act in [Act::Stop, Act::Reset, Act::BusMaster, Act::End] {
            println!("{kind} {aligned} {act:?}");
            let (host, disk) = endless();
            let for_guard = Arc::clone(&host);
            let _open = OnDrop(move || for_guard.open.store(true, Ordering::SeqCst));
            let (machine, mut devices) = machine(&[&disk]);
            let tracker = tracker(&machine);
            let mut driver = Driver::new(machine.first(), FLUSH_FEATURE);
            let len = offer(&mut driver, kind, aligned);
            wait_until("the first call", || host.calls() == 1);
            let since = tracker.oldest_io();
            assert!(!tracker.wants_end());
            // The host needs no RAM for a DISCARD, so one call can be longer.
            let limit = if kind == DISCARD { 64 << 20 } else { 8 << 20 };
            let open = || {
                wait_until("the wait", || tracker.wants_end());
                // A wait changes nothing about how long the host has needed.
                assert!(since.is_some() && tracker.oldest_io() == since);
                host.open.store(true, Ordering::SeqCst);
            };
            if act == Act::End {
                drop(driver);
                let (_, memory) = machine.end();
                open();
                wait_until("the RAM", || Arc::strong_count(&memory) == 1);
                assert!(host.sum() <= limit);
                continue;
            }
            let stopped = std::thread::scope(|scope| {
                let machine = &machine;
                let devices = &mut devices;
                let thread = scope.spawn(move || {
                    let device = machine.first();
                    match act {
                        Act::Stop => return Some(devices.stop(TIMEOUT).unwrap()),
                        Act::Reset => device.reset(),
                        _ => device.config_write(COMMAND, MEMORY),
                    }
                    None
                });
                open();
                thread.join().unwrap()
            });
            let sum = host.sum();
            assert!(sum <= limit, "{sum}");
            assert_eq!(driver.queue.used_index(), 0);
            assert!(!tracker.wants_end() || stopped.is_some());
            if act == Act::Reset {
                // The request is gone.
                driver = Driver::new(machine.first(), FLUSH_FEATURE);
                driver.send(0, FLUSH, 0, &[]);
                assert_eq!(driver.result(), (OK, 1));
                assert_eq!(host.sum(), sum);
                continue;
            }
            // All of it is done again.
            drop(stopped);
            machine.first().config_write(COMMAND, MEMORY | BUS_MASTER);
            assert_eq!(driver.result(), (OK, len + 1));
            assert!(host.sum() > sum + (64 << 20) - (8 << 20));
        }
    }
}

/// Some of its blocks can still be discarded, so a restore must not compare them (S-J9).
#[test]
fn a_write_that_goes_back_is_not_remembered() {
    for kind in [WRITE, WRITE_ZEROES] {
        let (host, disk) = endless();
        let for_guard = Arc::clone(&host);
        let _open = OnDrop(move || for_guard.open.store(true, Ordering::SeqCst));
        let (machine, mut devices) = machine(&[&disk]);
        let tracker = tracker(&machine);
        let mut driver = Driver::new(machine.first(), FLUSH_FEATURE);
        offer(&mut driver, kind, true);
        wait_until("the first call", || host.calls() == 1);
        let stopped = std::thread::scope(|scope| {
            let devices = &mut devices;
            let thread = scope.spawn(move || devices.stop(TIMEOUT).unwrap());
            wait_until("the wait", || tracker.wants_end());
            host.open.store(true, Ordering::SeqCst);
            thread.join().unwrap()
        });
        assert_eq!(driver.queue.used_index(), 0);
        let content = |machine| Snapshot::of(machine).disk().content.clone();
        assert_eq!(content(&machine).recent, [], "{kind}");
        // It is written completely after the stop.
        drop(stopped);
        assert_eq!(driver.result(), (OK, 1));
        let _stopped = devices.stop(TIMEOUT).unwrap();
        assert_eq!(content(&machine).recent.len(), 1, "{kind}");
    }
}

/// Whether the I/O of the machine prevents a save at this time.
fn prevents_a_save(machine: &Machine, limit: Duration, now: Instant) -> bool {
    let facts = Facts {
        state: VmState::Running,
        state_since: None,
        busy_since: None,
        variables_have_failed: false,
        machine_is_not_saveable: false,
        tsc_is_unknown: false,
        devices: vec![DeviceFacts {
            slot: SLOT.into(),
            is_saveable: true,
            oldest_io: tracker(machine).oldest_io(),
            failed_io: None,
        }],
    };
    let blockers = facts.blockers(limit, now);
    blockers.iter().any(|b| b.code == Code::IoNotFinished)
}

/// The guest could otherwise prevent a save with requests that are long but make progress, although
/// the device can stop soon. A call that does not end still prevents it.
#[test]
fn a_long_request_counts_from_the_last_time_when_it_could_go_back() {
    for (kind, aligned) in LONG {
        println!("{kind} {aligned}");
        let (host, disk) = endless();
        let for_guard = Arc::clone(&host);
        let _open = OnDrop(move || {
            for_guard.held.store(0, Ordering::SeqCst);
            for_guard.open.store(true, Ordering::SeqCst);
        });
        let (machine, _) = machine(&[&disk]);
        let oldest = || tracker(&machine).oldest_io();
        let mut driver = Driver::new(machine.first(), FLUSH_FEATURE);
        let len = offer(&mut driver, kind, aligned);
        wait_until("the first call", || host.calls() == 1);
        let mut since = oldest().unwrap();
        for number in [2, 6, 9] {
            let before = Instant::now();
            host.held.store(number, Ordering::SeqCst);
            host.open.store(true, Ordering::SeqCst);
            wait_until("a later call", || host.calls() == number);
            let calls = host.calls.lock().unwrap().clone();
            // The request does not go back before that.
            if calls[..number - 1].iter().sum::<u64>() < 4 << 20 {
                assert_eq!(oldest(), Some(since), "{number}");
                continue;
            }
            // All of the request has taken longer than this limit, but not the last call.
            let now = Instant::now();
            let limit = now - before;
            assert!(!prevents_a_save(&machine, limit, now), "{number}");
            since = oldest().unwrap();
            assert!(since > before);
            // It stays the same while the host works, and the call is late at some time.
            std::thread::sleep(WATCH);
            assert_eq!(oldest(), Some(since));
            assert!(prevents_a_save(&machine, WATCH, Instant::now()));
        }
        host.held.store(0, Ordering::SeqCst);
        assert_eq!(driver.result(), (OK, len + 1));
        assert_eq!(oldest(), None);
    }
}

#[test]
fn one_call_transfers_a_limited_length() {
    for (kind, aligned) in LONG {
        let (host, disk) = endless();
        host.open.store(true, Ordering::SeqCst);
        let (machine, _) = machine(&[&disk]);
        let mut driver = Driver::new(machine.first(), FLUSH_FEATURE);
        let len = offer(&mut driver, kind, aligned);
        assert_eq!(driver.result(), (OK, len + 1));
        let calls = host.calls.lock().unwrap();
        let expected = match kind {
            DISCARD => 16 * (64 << 20),
            WRITE_ZEROES => 64 << 20,
            _ if aligned => PARTS * PART,
            _ => (PARTS - 2) * PART + 512,
        };
        assert_eq!(calls.iter().sum::<u64>(), expected);
        // The host needs no RAM for a DISCARD.
        let limit = if kind == DISCARD { 64 << 20 } else { 4 << 20 };
        assert!(calls.iter().all(|&len| len <= limit));
    }
}

/// The disk is much larger than the limit, so nothing else is wrong with these.
#[test]
fn a_range_that_is_longer_than_the_limit_is_an_error() {
    const LIMIT: u32 = 64 << 11;
    let (host, disk) = endless();
    host.open.store(true, Ordering::SeqCst);
    let (machine, _) = machine(&[&disk]);
    let mut driver = Driver::new(machine.first(), FLUSH_FEATURE);
    for kind in [DISCARD, WRITE_ZEROES] {
        for count in [LIMIT + 1, LIMIT + 8, 2 * LIMIT] {
            driver.send(0, kind, 0, &ranges(&[(0, count, 0)]));
            assert_eq!(driver.result(), (IO_ERROR, 1), "{kind} {count}");
        }
    }
    // The others of the request are not used either.
    driver.send(0, DISCARD, 0, &ranges(&[(0, 8, 0), (8, LIMIT + 8, 0)]));
    assert_eq!(driver.result(), (IO_ERROR, 1));
    assert_eq!(host.calls(), 0);
    for kind in [DISCARD, WRITE_ZEROES] {
        driver.send(0, kind, 0, &ranges(&[(0, LIMIT, 0)]));
        assert_eq!(driver.result(), (OK, 1), "{kind}");
        assert_eq!(host.sum(), 64 << 20);
        host.calls.lock().unwrap().clear();
    }
}

/// Otherwise the guest could wait forever, because each stop makes the request begin again.
#[test]
fn a_request_up_to_4_mib_ends_in_every_stop() {
    const LEN: u64 = 4 << 20;
    for (kind, aligned) in LONG {
        println!("{kind} {aligned}");
        let (host, disk) = endless();
        let for_guard = Arc::clone(&host);
        let _open = OnDrop(move || for_guard.open.store(true, Ordering::SeqCst));
        let (machine, mut devices) = machine(&[&disk]);
        let tracker = tracker(&machine);
        let mut driver = Driver::new(machine.first(), FLUSH_FEATURE);
        let len = match kind {
            DISCARD => {
                driver.send(0, kind, 0, &ranges(&[(0, 512, 0); 16]));
                0
            }
            WRITE_ZEROES => {
                driver.send(0, kind, 0, &ranges(&[(0, 8192, 0)]));
                0
            }
            _ if aligned => offer_parts(&mut driver, kind, true, &[PART, PART, LEN - 2 * PART]),
            _ => offer_parts(
                &mut driver,
                kind,
                false,
                &[0, 0, PART, PART, LEN - 2 * PART - 512],
            ),
        };
        wait_until("the first call", || host.calls() == 1);
        std::thread::scope(|scope| {
            let devices = &mut devices;
            let thread = scope.spawn(move || drop(devices.stop(TIMEOUT).unwrap()));
            wait_until("the wait", || tracker.wants_end());
            host.open.store(true, Ordering::SeqCst);
            thread.join().unwrap();
        });
        assert_eq!(driver.result(), (OK, len + 1));
        // Nothing was done twice.
        assert_eq!(host.sum(), LEN);
    }
}

/// Its queues are gone, but the stop still waits for its I/O.
#[test]
fn a_stop_does_not_wait_for_long_requests_of_a_failed_device() {
    let (host, disk) = endless();
    let for_guard = Arc::clone(&host);
    let _open = OnDrop(move || for_guard.open.store(true, Ordering::SeqCst));
    let (machine, mut devices) = machine(&[&disk]);
    let tracker = tracker(&machine);
    let mut driver = Driver::new(machine.first(), FLUSH_FEATURE);
    offer(&mut driver, READ, true);
    wait_until("the first call", || host.calls() == 1);
    // A descriptor that the queue does not have.
    driver.queue.offer(256);
    driver.device.notify(0);
    wait_until("the failure", || driver.device.status() & NEEDS_RESET != 0);
    std::thread::scope(|scope| {
        let devices = &mut devices;
        let thread = scope.spawn(move || drop(devices.stop(TIMEOUT).unwrap()));
        wait_until("the wait", || tracker.wants_end());
        host.open.store(true, Ordering::SeqCst);
        thread.join().unwrap();
    });
    assert!(host.sum() <= 8 << 20);
}
