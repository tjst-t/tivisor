//! A driver and a device in two threads, and the start of the record of changed pages
//! during writes. They find missing barriers, because then a notification or a page
//! is lost once in a while. Another test has several devices that share a budget.
//!
//! Recording a write contains a full barrier too. A missing barrier in `Queue` is
//! therefore found only if the one in `WriteRecord::record` is missing as well.
//! Only the long version runs enough rounds to find one.
//!
//! `cargo test` runs a short version. The long one:
//!
//! ```text
//! cargo test --release -p tivisor --lib virtqueue::tests::threads -- \
//!     --ignored --nocapture --test-threads=1
//! ```

use std::collections::VecDeque;
use std::hint::spin_loop;
use std::sync::atomic::AtomicBool;
use std::thread;
use std::time::{Duration, Instant};

use super::random::Random;
use super::*;

/// Waits for `done` without entering the kernel, so that the other thread is likely to
/// be in the middle of something. Returns `false` after a long time.
fn spin_until(done: impl Fn() -> bool) -> bool {
    let limit = Duration::from_secs(if cfg!(miri) { 600 } else { 10 });
    let start = Instant::now();
    for turn in 1u32.. {
        if done() {
            return true;
        }
        spin_loop();
        if turn.is_multiple_of(256) {
            // For hosts with fewer CPUs than threads.
            thread::yield_now();
            if start.elapsed() > limit {
                break;
            }
        }
    }
    false
}

/// How much a test does. The time is not looked at before that, because this contains a
/// barrier on some CPUs.
#[derive(Clone, Copy)]
struct Amount {
    least: u64,
    /// The test goes on for this long. On a busy host, the least amount can take longer.
    time: Duration,
}

impl Amount {
    /// What Miri does in a short version, which is slow, and what others do.
    fn short(miri: u64, least: u64, time: Duration) -> Self {
        if cfg!(miri) {
            Self::exactly(miri)
        } else {
            Self { least, time }
        }
    }

    fn exactly(least: u64) -> Self {
        let time = Duration::ZERO;
        Self { least, time }
    }

    fn is_done(self, count: u64, start: Instant) -> bool {
        count >= self.least && start.elapsed() >= self.time
    }
}

/// A notification that is remembered until someone waits for it.
#[derive(Default)]
struct Signal {
    sent: AtomicBool,
    count: AtomicU64,
}

impl Signal {
    fn send(&self) {
        self.count.fetch_add(1, Ordering::Relaxed);
        self.sent.store(true, Ordering::Release);
    }

    fn wait(&self) -> bool {
        spin_until(|| self.sent.swap(false, Ordering::Acquire))
    }
}

#[derive(Default)]
struct Shared {
    to_device: Signal,
    to_driver: Signal,
    /// The driver has all its results.
    end: AtomicBool,
    /// A side waited too long.
    failed: AtomicBool,
}

fn answer(number: u64) -> u64 {
    number.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0x5555
}

/// Sends requests and checks that each one is answered exactly once. Descriptor `2 * n`
/// holds a number and `2 * n + 1` the place for the answer. Returns how many it has sent.
fn drive(mut driver: Driver, shared: &Shared, amount: Amount, event_index: bool, seed: u64) -> u64 {
    let start = Instant::now();
    let mut random = Random(seed);
    let memory = Arc::clone(&driver.memory);
    let size = driver.ring.size;
    let slots = size / 2;
    let place = |slot: u16| u64::from(slot) * 16;
    let mut free: VecDeque<u16> = (0..slots).collect();
    let mut expected: Vec<Option<u64>> = vec![None; slots.into()];
    for slot in 0..slots {
        driver.descriptor(slot * 2, place(slot), 8, NEXT, slot * 2 + 1);
        driver.descriptor(slot * 2 + 1, place(slot) + 8, 8, WRITE, 0);
    }
    let (mut sent, mut received) = (0, 0);
    let mut next_used = 0u16;
    // How many to send, once that is known.
    let mut count = u64::MAX;
    while received < count {
        if count == u64::MAX && amount.is_done(sent, start) {
            count = sent;
        }
        // Add some requests, and notify the device if it wants that.
        let burst = random.within(0..u64::from(slots) + 1).min(count - sent);
        let first = driver.next_available;
        for _ in 0..burst {
            let Some(slot) = free.pop_front() else { break };
            memory.guest_write(place(slot), &sent.to_le_bytes());
            expected[usize::from(slot)] = Some(sent);
            sent += 1;
            driver.offer(slot * 2);
        }
        let added = driver.next_available.wrapping_sub(first);
        if added != 0 {
            fence(Ordering::SeqCst);
            let wanted = if event_index {
                let last = driver.next_available.wrapping_sub(1);
                last.wrapping_sub(driver.available_event()) < added
            } else {
                driver.used_flags() & NO_NOTIFY == 0
            };
            if wanted {
                shared.to_device.send();
            }
        }

        // Ask for an interrupt at some later entry, and wait for it.
        let pending = sent - received;
        if pending != 0 && (free.is_empty() || sent == count || random.one_in(2)) {
            let ahead = random.within(0..pending) as u16;
            let event = next_used.wrapping_add(ahead);
            if event_index {
                driver.set_used_event(event);
            } else {
                driver.set_no_interrupt(0);
            }
            fence(Ordering::SeqCst);
            let ready = |used: u16| {
                let there = used.wrapping_sub(next_used);
                if event_index {
                    there > ahead
                } else {
                    there != 0
                }
            };
            while !ready(driver.used_index()) {
                if !shared.to_driver.wait() {
                    shared.failed.store(true, Ordering::Relaxed);
                    let used = driver.used_index();
                    panic!("no interrupt: sent {sent}, received {received}, {next_used} {used}");
                }
            }
            if !event_index {
                driver.set_no_interrupt(1);
            }
        }

        let used = driver.used_index();
        while next_used != used {
            let (head, len) = driver.used_entry(next_used);
            let slot = head as u16 / 2;
            let number = expected[usize::from(slot)].take();
            let number = number.expect("returned twice");
            let mut data = [0; 8];
            memory.read(place(slot) + 8, &mut data).unwrap();
            assert_eq!((len, u64::from_le_bytes(data)), (8, answer(number)));
            free.push_back(slot);
            next_used = next_used.wrapping_add(1);
            received += 1;
        }
    }
    shared.end.store(true, Ordering::Release);
    shared.to_device.send();
    sent
}

/// Answers requests in a random order until the driver has all of them.
fn serve(mut queue: Queue, shared: &Shared, seed: u64) {
    let mut random = Random(!seed);
    let mut held = Vec::new();
    loop {
        queue.pause_notifications();
        let mut batch = Batch::new(random.within(1..64) as u32);
        let empty = loop {
            match queue.take(&mut batch).unwrap() {
                Taken::Request(request) => {
                    let mut number = [0; 8];
                    request.read(0, &mut number).unwrap();
                    let answer = answer(u64::from_le_bytes(number));
                    request.write(0, &answer.to_le_bytes()).unwrap();
                    held.push(done(request, 8));
                }
                Taken::Empty => break true,
                Taken::BatchLimit => break false,
                other => panic!("{other:?}"),
            }
        };
        // Keep some for later, unless the device is going to sleep.
        let keep = if empty {
            0
        } else {
            random.within(0..held.len() as u64 + 1)
        };
        while held.len() as u64 > keep {
            let count = random.within(1..held.len() as u64 - keep + 1);
            let some =
                (0..count).map(|_| held.swap_remove(random.within(0..held.len() as u64) as usize));
            let some: Vec<_> = some.collect();
            queue.complete(some).unwrap();
            if queue.needs_interrupt() {
                shared.to_driver.send();
            }
        }
        if empty && !queue.resume_notifications().unwrap() {
            if !shared.to_device.wait() {
                // If the driver failed, it has reported the reason.
                assert!(shared.failed.load(Ordering::Relaxed), "no notification");
                return;
            }
            if shared.end.load(Ordering::Acquire) {
                return;
            }
        }
    }
}

fn exchange(size: u16, amount: Amount, event_index: bool, seed: u64) {
    let driver = Driver::new(size);
    if !event_index {
        driver.set_no_interrupt(1);
    }
    let queue = driver.start(event_index);
    let shared = Shared::default();
    let start = Instant::now();
    let count = thread::scope(|scope| {
        scope.spawn(|| serve(queue, &shared, seed));
        let driver = scope.spawn(|| drive(driver, &shared, amount, event_index, seed));
        driver.join().unwrap()
    });
    println!(
        "size {size}, EVENT_IDX {event_index}: {count} requests, {} notifications, {} interrupts, {:?}",
        shared.to_device.count.load(Ordering::Relaxed),
        shared.to_driver.count.load(Ordering::Relaxed),
        start.elapsed()
    );
}

/// Small queues are empty more often, so both sides sleep more often.
fn exchange_all(amount: Amount) {
    for (seed, size) in (0..).zip([2, 4, 16, 256]) {
        for event_index in [true, false] {
            exchange(size, amount, event_index, seed);
        }
    }
}

#[test]
fn no_request_is_lost_between_threads() {
    exchange_all(Amount::short(40, 500, Duration::from_secs(1)));
}

#[test]
#[ignore = "takes minutes"]
fn no_request_is_lost_between_threads_long() {
    exchange_all(Amount::exactly(12_000_000));
}

/// Limit of the budget that several queues share.
const LIMIT: u64 = 10_000;

/// What the threads of [`compete`] share.
struct Contest {
    budget: Arc<DataBudget>,
    /// One for each thread.
    wake: Arc<Vec<Signal>>,
    /// Data in progress, as the devices see it.
    used: AtomicU64,
}

/// Processes the requests of one queue. Now and then the queue is stopped or reset,
/// or its guest breaks a request, mostly while it waits for the budget. The other
/// queues must be woken each time.
fn compete(contest: &Contest, thread: usize, amount: Amount) {
    let begin = Instant::now();
    let mut random = Random(thread as u64);
    let mut driver = Driver::new(8);
    let start = |driver: &mut Driver| {
        driver.set_available(0);
        let mut options = options(true);
        options.budget = Arc::clone(&contest.budget);
        Queue::start(driver.ring_for(8), options)
    };
    let release = |request: Request| {
        let len = request.writable_len();
        contest.used.fetch_sub(len, Ordering::Relaxed);
        done(request, 0)
    };
    let mut queue = start(&mut driver);
    let mut held: Vec<Request> = Vec::new();
    let (mut taken, mut waits, mut resets) = (0, 0, 0);
    while !amount.is_done(taken, begin) {
        let mut reset = random.one_in(64);
        match take(&mut queue) {
            Ok(Taken::Request(request)) => {
                let len = request.writable_len();
                let before = contest.used.fetch_add(len, Ordering::Relaxed);
                assert!(before == 0 || before + len <= LIMIT, "{before} and {len}");
                held.push(request);
                taken += 1;
                if random.one_in(2) {
                    let index = random.within(0..held.len() as u64) as usize;
                    let some = release(held.swap_remove(index));
                    queue.complete([some]).unwrap();
                }
            }
            Ok(Taken::Empty) => {
                queue.complete(held.drain(..).map(release)).unwrap();
                for _ in 0..random.within(1..9) {
                    let len = match random.within(0..8) {
                        0 => LIMIT + 2000,
                        1 | 2 => random.within(LIMIT / 2..LIMIT),
                        _ => random.within(1..LIMIT / 20),
                    };
                    let head = driver.next_available % 8;
                    driver.descriptor(head, 0, len as u32, WRITE, 0);
                    driver.offer(head);
                }
            }
            Ok(Taken::DataLimit) => {
                waits += 1;
                match random.within(0..32) {
                    0 => reset = true,
                    1 => {
                        let _ = queue.stop();
                        thread::yield_now();
                        queue.resume();
                    }
                    2 => {
                        let head = queue.position.next_available % 8;
                        driver.descriptor(head, u64::MAX, 2, WRITE, 0);
                    }
                    _ => {
                        queue.complete(held.drain(..).map(release)).unwrap();
                        assert!(contest.wake[thread].wait(), "not woken");
                    }
                }
            }
            Ok(other) => panic!("{other:?}"),
            Err(_) => reset = true,
        }
        if reset {
            held.drain(..).for_each(|request| drop(release(request)));
            queue = start(&mut driver);
            resets += 1;
        }
    }
    held.drain(..).for_each(|request| drop(release(request)));
    println!("queue {thread}: {taken} requests, {waits} waits, {resets} resets");
}

fn compete_all(amount: Amount) {
    let threads = 4;
    let wake: Arc<Vec<Signal>> = Arc::new((0..threads).map(|_| Signal::default()).collect());
    let all = Arc::clone(&wake);
    let contest = Contest {
        budget: DataBudget::new(LIMIT, move || all.iter().for_each(Signal::send)),
        wake,
        used: AtomicU64::new(0),
    };
    thread::scope(|scope| {
        for thread in 0..threads {
            let contest = &contest;
            scope.spawn(move || compete(contest, thread, amount));
        }
    });
    assert_eq!(contest.used.load(Ordering::Relaxed), 0);
    assert!(contest.budget.is_unused());
}

#[test]
fn queues_that_share_a_budget_are_all_served() {
    compete_all(Amount::short(40, 1_000, Duration::from_secs(8)));
}

#[test]
#[ignore = "takes minutes"]
fn queues_that_share_a_budget_are_all_served_long() {
    compete_all(Amount::exactly(10_000_000));
}

/// Starts to record and copies a page while the other thread writes to it. Each round
/// does what a migration with one page does: the last copy must have the last value.
fn record_and_copy(rounds: u64) {
    const ADDRESS: u64 = 0x3000;
    let memory = ram();
    let segments = memory.segments(ADDRESS, 8).unwrap();
    let round = AtomicU64::new(0);
    let written = AtomicU64::new(0);
    let mut recorded = 0;
    thread::scope(|scope| {
        scope.spawn(|| {
            let mut random = Random(1);
            for number in 1..=rounds {
                assert!(spin_until(|| round.load(Ordering::Acquire) == number));
                for _ in 0..random.within(0..40) {
                    spin_loop();
                }
                let value = number.to_le_bytes();
                memory.write_at(&segments, 0, &value).unwrap();
                written.store(number, Ordering::Release);
            }
        });
        let mut random = Random(2);
        for number in 1..=rounds {
            round.store(number, Ordering::Release);
            for _ in 0..random.within(0..40) {
                spin_loop();
            }
            memory.start_recording();
            let mut copy = [0; 8];
            memory.read_at(&segments, 0, &mut copy).unwrap();
            let early = !changed(&memory).is_empty();
            if early {
                memory.read_at(&segments, 0, &mut copy).unwrap();
            }
            // The device stops. What is recorded now is copied again.
            assert!(spin_until(|| written.load(Ordering::Acquire) == number));
            if !changed(&memory).is_empty() {
                memory.read_at(&segments, 0, &mut copy).unwrap();
                recorded += 1;
            } else if early {
                recorded += 1;
            }
            assert_eq!(u64::from_le_bytes(copy), number, "a write is lost");
            memory.stop_recording();
        }
    });
    println!("{recorded} of {rounds} writes were recorded");
}

#[test]
fn no_write_is_lost_when_the_record_starts() {
    record_and_copy(if cfg!(miri) { 50 } else { 50_000 });
}

#[test]
#[ignore = "takes minutes"]
fn no_write_is_lost_when_the_record_starts_long() {
    record_and_copy(20_000_000);
}
