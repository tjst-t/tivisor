//! Random rings, compared with a second and much simpler implementation.
//!
//! `cargo test` runs a short version. The long one, with 10 million rings for each
//! test and a new seed every time:
//!
//! ```text
//! cargo test --release --config profile.release.debug-assertions=true \
//!     --config profile.release.overflow-checks=true -p tivisor \
//!     --lib virtqueue::tests::random -- --ignored --nocapture --test-threads=1
//! ```
//!
//! A failure prints the seed of its case. `TIVISOR_SEED=<seed> TIVISOR_CASES=1` with
//! the same command repeats it. The test with a second thread cannot repeat the exact
//! timing.

use std::collections::BTreeSet;
use std::ops::Range;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::*;

/// A small and fast generator (SplitMix64). All seeds are good.
pub(crate) struct Random(pub(crate) u64);

impl Random {
    pub(crate) fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// A number in a range that is not empty.
    pub(crate) fn within(&mut self, range: Range<u64>) -> u64 {
        range.start + self.next() % (range.end - range.start)
    }

    /// True once in `n` times.
    pub(crate) fn one_in(&mut self, n: u64) -> bool {
        self.within(0..n) == 0
    }

    pub(crate) fn pick<T: Copy>(&mut self, values: &[T]) -> T {
        values[self.within(0..values.len() as u64) as usize]
    }
}

// Runner.

pub(crate) fn variable(name: &str) -> Option<u64> {
    let value = std::env::var(name).ok()?;
    let parsed = match value.strip_prefix("0x") {
        Some(hex) => u64::from_str_radix(hex, 16),
        None => value.parse(),
    };
    Some(parsed.expect("not a number"))
}

pub(crate) fn new_seed() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    // Spread over all bits, so that runs do not share cases.
    Random(now.as_nanos() as u64).next()
}

/// Prints the seed if the case fails.
struct Case(u64);

impl Drop for Case {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("failed with TIVISOR_SEED={:#x}", self.0);
        }
    }
}

/// Runs `case` with the seeds `seed..seed + cases` on all CPUs. A case that takes more
/// than 30 seconds ends the process.
fn run_cases<T>(
    seed: u64,
    cases: u64,
    new: impl Fn() -> T + Sync,
    case: impl Fn(&mut T, u64) + Sync,
) {
    let seed = variable("TIVISOR_SEED").unwrap_or(seed);
    let cases = variable("TIVISOR_CASES").unwrap_or(cases);
    let threads = std::thread::available_parallelism().map_or(1, usize::from) as u64;
    let threads = threads.min(cases);
    println!("{cases} cases from TIVISOR_SEED={seed:#x} on {threads} threads");
    let current: Vec<_> = (0..threads).map(|_| AtomicU64::new(0)).collect();
    let running = AtomicU64::new(threads);
    std::thread::scope(|scope| {
        for (first, current) in (0u64..).zip(&current) {
            let (new, case, running) = (&new, &case, &running);
            scope.spawn(move || {
                struct End<'a>(&'a AtomicU64);
                impl Drop for End<'_> {
                    fn drop(&mut self) {
                        self.0.fetch_sub(1, Ordering::Relaxed);
                    }
                }
                let _end = End(running);
                let mut state = new();
                for number in (first..cases).step_by(threads as usize) {
                    current.store(number, Ordering::Relaxed);
                    let guard = Case(seed.wrapping_add(number));
                    case(&mut state, guard.0);
                }
                current.store(u64::MAX, Ordering::Relaxed);
            });
        }
        let mut last: Vec<_> = (0..threads).map(|_| (0, Instant::now())).collect();
        while running.load(Ordering::Relaxed) != 0 {
            std::thread::sleep(Duration::from_millis(20));
            for (current, last) in current.iter().zip(&mut last) {
                let number = current.load(Ordering::Relaxed);
                if number != last.0 {
                    *last = (number, Instant::now());
                } else if number != u64::MAX && last.1.elapsed() > Duration::from_secs(30) {
                    let seed = seed.wrapping_add(number);
                    eprintln!("no end with TIVISOR_SEED={seed:#x}");
                    std::process::abort();
                }
            }
        }
    });
}

// Random content.

const PAGE: u64 = 0x1000;
/// Two adjacent pages and one after a gap.
const PAGES: [u64; 3] = [0x1000, 0x2000, 0x5000];
const END: u64 = 0x6000;

fn small_ram() -> Arc<GuestMemory> {
    let ranges = PAGES.map(|page| AddressRange::new(page, PAGE).unwrap());
    Arc::new(GuestMemory::new(&ranges).unwrap())
}

fn is_ram(address: u64) -> bool {
    PAGES.contains(&(address & !(PAGE - 1)))
}

fn random_address(random: &mut Random) -> u64 {
    match random.within(0..64) {
        0 => random.next(),
        1 => u64::MAX - random.within(0..64),
        2 | 3 => random.pick(&[0x1000, 0x3000, 0x5000, 0x6000]) - random.within(0..32),
        4..8 => 0x2000 - random.within(0..32),
        _ => random.pick(&PAGES) + random.within(0..PAGE - 64),
    }
}

/// A descriptor that is good in most cases.
fn random_descriptor(random: &mut Random, entries: u64) -> [u8; 16] {
    let mut address = random_address(random);
    let len = match random.within(0..64) {
        0 => random.next() as u32,
        1 => 0,
        2 => random.within(0..0x3000) as u32,
        _ => random.within(1..64) as u32,
    };
    let mut len = len;
    let mut flags = random.pick(&[0, 0, WRITE, WRITE, NEXT, NEXT, NEXT, NEXT, NEXT | WRITE]);
    if random.one_in(6) {
        flags = INDIRECT | flags & WRITE;
        address &= !15;
        len = random.within(1..12) as u32 * 16;
    }
    if random.one_in(100) {
        flags = random.next() as u16;
    }
    let next = if random.one_in(60) {
        random.next() as u16
    } else {
        random.within(0..entries) as u16
    };
    let mut bytes = [0; 16];
    bytes[..8].copy_from_slice(&address.to_le_bytes());
    bytes[8..12].copy_from_slice(&len.to_le_bytes());
    bytes[12..14].copy_from_slice(&flags.to_le_bytes());
    bytes[14..].copy_from_slice(&next.to_le_bytes());
    bytes
}

// The second implementation. It works on a plain copy of RAM and prefers obvious code.

struct Model {
    /// Content of all addresses below `END`, also those that are not RAM.
    bytes: Vec<u8>,
    ring: RingAddresses,
    max_size: u16,
    event_index: bool,
    next_available: u16,
    next_used: u16,
    in_use: BTreeSet<u16>,
    next_number: u32,
    /// Numbers and heads.
    put_back: Vec<(u32, u16)>,
    ended: Vec<(u16, u32)>,
    changed: BTreeSet<u64>,
}

/// Addresses of all bytes of a request.
#[derive(Debug, Default, PartialEq)]
struct ModelRequest {
    head: u16,
    /// Its place in the order of the ring.
    number: u32,
    readable: Vec<u64>,
    writable: Vec<u64>,
}

impl Model {
    fn u16(&self, address: u64) -> u16 {
        let address = address as usize;
        u16::from_le_bytes([self.bytes[address], self.bytes[address + 1]])
    }

    fn write(&mut self, address: u64, data: &[u8]) {
        for (address, &byte) in (address..).zip(data) {
            self.write_byte(address, byte);
        }
    }

    fn write_byte(&mut self, address: u64, byte: u8) {
        self.bytes[address as usize] = byte;
        self.changed.insert(address & !(PAGE - 1));
    }

    fn all_ram(address: u64, len: u64) -> bool {
        let Some(end) = address.checked_add(len) else {
            return false;
        };
        len == 0 || (end <= END && (address..end).step_by(16).all(is_ram) && is_ram(end - 1))
    }

    fn ring_is_valid(&self) -> bool {
        let size = u64::from(self.ring.size);
        (0..=10).any(|shift| size == 1 << shift)
            && size <= u64::from(self.max_size)
            && self.ring.descriptors.is_multiple_of(16)
            && self.ring.available.is_multiple_of(2)
            && self.ring.used.is_multiple_of(4)
            && Self::all_ram(self.ring.descriptors, 16 * size)
            && Self::all_ram(self.ring.available, 6 + 2 * size)
            && Self::all_ram(self.ring.used, 6 + 8 * size)
    }

    /// The descriptors of a chain: address, length and flags.
    fn walk(&self, table: u64, entries: u64, first: u16) -> Option<Vec<(u64, u64, u16)>> {
        let mut list = Vec::new();
        let mut visited = BTreeSet::new();
        let mut index = first;
        loop {
            if u64::from(index) >= entries || !visited.insert(index) {
                return None;
            }
            let at = (table + u64::from(index) * 16) as usize;
            let bytes: [u8; 16] = self.bytes[at..at + 16].try_into().unwrap();
            let address = u64::from_le_bytes(bytes[..8].try_into().unwrap());
            let len = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
            let flags = u16::from_le_bytes([bytes[12], bytes[13]]);
            list.push((address, len.into(), flags));
            if flags & NEXT == 0 {
                return Some(list);
            }
            index = u16::from_le_bytes([bytes[14], bytes[15]]);
        }
    }

    fn request(&self, head: u16) -> Option<ModelRequest> {
        let mut list = self.walk(self.ring.descriptors, self.ring.size.into(), head)?;
        let mut tables = list.iter().filter(|d| d.2 & INDIRECT != 0);
        if let Some(&(table, len, flags)) = tables.next() {
            let valid = flags & NEXT == 0
                && len != 0
                && len % 16 == 0
                && len <= 1024 * 16
                && Self::all_ram(table, len)
                && tables.next().is_none();
            if !valid {
                return None;
            }
            list.pop();
            list.extend(self.walk(table, len / 16, 0)?);
            if list.iter().any(|d| d.2 & INDIRECT != 0) {
                return None;
            }
        }
        let is_written = |d: &(u64, u64, u16)| d.2 & WRITE != 0;
        let valid = list.is_sorted_by_key(is_written)
            && list.len() <= self.max_size.into()
            && list.iter().all(|d| Self::all_ram(d.0, d.1));
        valid.then(|| {
            let bytes = |written| {
                let list = list.iter().filter(move |d| is_written(d) == written);
                list.flat_map(|d| d.0..d.0.saturating_add(d.1)).collect()
            };
            ModelRequest {
                head,
                number: 0,
                readable: bytes(false),
                writable: bytes(true),
            }
        })
    }

    /// `Err` is a violation. `Ok(None)` means that there is no request.
    fn take(&mut self) -> Result<Option<ModelRequest>, ()> {
        if let Some(&(number, head)) = self.put_back.first() {
            let request = self.request(head).ok_or(())?;
            self.put_back.remove(0);
            return Ok(Some(ModelRequest { number, ..request }));
        }
        let next = u64::from(self.next_available % self.ring.size);
        let head = self.u16(self.ring.available + 4 + next * 2);
        let request = self.request(head).ok_or(())?;
        if !self.in_use.insert(head) {
            return Err(());
        }
        self.next_available = self.next_available.wrapping_add(1);
        let number = self.next_number;
        self.next_number += 1;
        Ok(Some(ModelRequest { number, ..request }))
    }

    fn put_back(&mut self, request: &ModelRequest) {
        self.put_back.push((request.number, request.head));
        self.put_back.sort_unstable();
        while self
            .put_back
            .last()
            .is_some_and(|l| l.0 + 1 == self.next_number)
        {
            let (_, head) = self.put_back.pop().unwrap();
            assert!(self.in_use.remove(&head));
            self.next_number -= 1;
            self.next_available = self.next_available.wrapping_sub(1);
        }
    }

    fn state(&self) -> QueueState {
        QueueState {
            position: Position {
                next_available: self.next_available,
                next_used: self.next_used,
            },
            put_back: self.put_back.iter().map(|&(_, head)| head).collect(),
            ended: self.ended.clone(),
        }
    }

    /// Compares what happens when a queue is restored in the state of the model.
    fn restore(&mut self, memory: &Arc<GuestMemory>) -> Option<Queue> {
        // The rings can overlap, so the index that was just written may not be there.
        let used = self.u16(self.ring.used + 2);
        let distance = i32::from(used.wrapping_sub(self.next_used) as i16).unsigned_abs();
        let ring = Ring::new(memory, self.max_size, &self.ring).unwrap();
        let queue = restore_and_use(ring, options(self.event_index), &self.state());
        if distance > self.ring.size.into() {
            assert!(queue.is_err());
            return None;
        }
        self.write(self.ring.used, &[0, 0]);
        assert_eq!(queue.is_ok(), self.available().is_ok(), "{queue:?}");
        for (number, (old, _)) in (0..).zip(&mut self.put_back) {
            *old = number;
        }
        self.next_number = self.put_back.len() as u32 + 1;
        queue.ok()
    }

    fn available(&self) -> Result<u16, ()> {
        let available = self.u16(self.ring.available + 2);
        let count = available.wrapping_sub(self.next_available);
        if count > self.ring.size {
            Err(())
        } else {
            Ok(available)
        }
    }

    fn complete(&mut self, list: &[(u16, u32)]) {
        for &(head, len) in list {
            let slot = u64::from(self.next_used % self.ring.size);
            let entry = self.ring.used + 4 + slot * 8;
            self.write(entry, &u32::from(head).to_le_bytes());
            self.write(entry + 4, &len.to_le_bytes());
            self.next_used = self.next_used.wrapping_add(1);
            assert!(self.in_use.remove(&head));
        }
        if !list.is_empty() {
            self.write(self.ring.used + 2, &self.next_used.to_le_bytes());
        }
    }

    fn needs_interrupt(&self, added: u16) -> bool {
        let size = u64::from(self.ring.size);
        if self.event_index {
            let wanted = self.u16(self.ring.available + 4 + 2 * size);
            (1..=added).any(|back| self.next_used.wrapping_sub(back) == wanted)
        } else {
            added != 0 && self.u16(self.ring.available) & 1 == 0
        }
    }

    fn pause_notifications(&mut self) {
        if !self.event_index {
            self.write(self.ring.used, &[1, 0]);
        }
    }

    fn resume_notifications(&mut self) {
        let size = u64::from(self.ring.size);
        if self.event_index {
            let event = self.next_available.to_le_bytes();
            self.write(self.ring.used + 4 + 8 * size, &event);
        } else {
            self.write(self.ring.used, &[0, 0]);
        }
    }
}

/// Number of cases in which something interesting happened.
#[derive(Default)]
struct Statistics {
    started: AtomicU64,
    requests: AtomicU64,
    completed: AtomicU64,
    violations: AtomicU64,
    restored: AtomicU64,
}

impl Statistics {
    fn count(counter: &AtomicU64) {
        counter.fetch_add(1, Ordering::Relaxed);
    }

    /// The test would be useless if one of these were rare.
    fn check(&self) {
        let values = [
            &self.started,
            &self.requests,
            &self.completed,
            &self.violations,
            &self.restored,
        ];
        let values = values.map(|v| v.load(Ordering::Relaxed));
        println!("started, requests, completed, violations, restored: {values:?}");
        if variable("TIVISOR_CASES").is_none() {
            assert!(values.iter().all(|&v| v > values[0] / 10), "{values:?}");
        }
    }
}

fn random_ring(random: &mut Random) -> (RingAddresses, u16) {
    let max_size = random.pick(&[1, 2, 4, 8, 16, 16, 16]);
    let mut size = random
        .within(1..u64::from(max_size) + 1)
        .next_power_of_two() as u16;
    if random.one_in(100) {
        size = random.next() as u16;
    }
    let mut part = |alignment: u64| match random.within(0..100) {
        0 => random_address(random),
        1..6 => 0x2000 - alignment * random.within(1..8),
        _ => random.pick(&PAGES) + random.within(0..0xe00 / alignment) * alignment,
    };
    let ring = RingAddresses {
        size,
        descriptors: part(16),
        available: part(2),
        used: part(4),
    };
    (ring, max_size)
}

/// One random ring: all results, the whole RAM and the record of changed pages must be
/// the same as in the model.
fn compare(memory: &Arc<GuestMemory>, seed: u64, statistics: &Statistics) {
    let random = &mut Random(seed);
    let (ring, max_size) = random_ring(random);
    let entries = u64::from(ring.size.clamp(1, 16));
    let mut bytes = vec![0; END as usize];
    for page in PAGES {
        for address in (page..page + PAGE).step_by(16) {
            let descriptor = random_descriptor(random, entries);
            bytes[address as usize..][..16].copy_from_slice(&descriptor);
        }
    }
    let start = random.pick(&[0, 0, 65_530, 65_535, 0x7fff]);
    let mut model = Model {
        bytes,
        ring,
        max_size,
        event_index: random.one_in(2),
        next_available: start,
        next_used: start,
        in_use: BTreeSet::new(),
        next_number: 0,
        put_back: Vec::new(),
        ended: Vec::new(),
        changed: BTreeSet::new(),
    };

    let scribble = |model: &mut Model, address: u64, data: &[u8]| {
        model.bytes[address as usize..][..data.len()].copy_from_slice(data);
    };
    if model.ring_is_valid() {
        // The rest of the available ring is good in most cases.
        for slot in 0..entries {
            let head = if random.one_in(200) {
                random.next()
            } else {
                slot
            };
            scribble(
                &mut model,
                ring.available + 4 + slot * 2,
                &(head as u16).to_le_bytes(),
            );
        }
        for index in 0..entries {
            let descriptor = random_descriptor(random, entries);
            scribble(&mut model, ring.descriptors + index * 16, &descriptor);
        }
        let ahead = random.within(0..entries + 1) as u16;
        let index = if random.one_in(100) {
            random.next() as u16
        } else {
            start.wrapping_add(ahead)
        };
        scribble(&mut model, ring.used + 2, &start.to_le_bytes());
        scribble(&mut model, ring.available + 2, &index.to_le_bytes());
        let event = start
            .wrapping_add(random.within(0..20) as u16)
            .wrapping_sub(3);
        scribble(
            &mut model,
            ring.available + 4 + entries * 2,
            &event.to_le_bytes(),
        );
    }
    for page in PAGES {
        memory.guest_write(page, &model.bytes[page as usize..][..PAGE as usize]);
    }
    memory.start_recording();
    let _ = memory.take_changed_pages();

    run_both(memory, random, &mut model, statistics);

    for page in PAGES {
        let mut content = [0; PAGE as usize];
        memory.read(page, &mut content).unwrap();
        assert!(
            content == model.bytes[page as usize..][..PAGE as usize],
            "RAM differs"
        );
    }
    assert!(
        changed(memory).into_iter().eq(model.changed),
        "record differs"
    );
}

fn run_both(
    memory: &Arc<GuestMemory>,
    random: &mut Random,
    model: &mut Model,
    statistics: &Statistics,
) {
    let ring = Ring::new(memory, model.max_size, &model.ring);
    assert_eq!(ring.is_ok(), model.ring_is_valid(), "{ring:?}");
    if ring.is_err() {
        return;
    }
    Statistics::count(&statistics.started);

    let Some(mut queue) = model.restore(memory) else {
        Statistics::count(&statistics.violations);
        return;
    };
    let mut seen = model.available().unwrap();
    let mut undecided = 0;
    let mut held: Vec<(Request, ModelRequest)> = Vec::new();
    for _ in 0..random.within(1..24) {
        match random.within(0..18) {
            0..8 => {
                let expected = if model.next_available == seen && model.put_back.is_empty() {
                    model.available().map(|available| seen = available)
                } else {
                    Ok(())
                };
                let expected = expected.and_then(|()| {
                    if model.next_available == seen && model.put_back.is_empty() {
                        Ok(None)
                    } else {
                        model.take()
                    }
                });
                match (take(&mut queue), expected) {
                    (Ok(Taken::Empty), Ok(None)) => {}
                    (Ok(Taken::Request(mut request)), Ok(Some(expected))) => {
                        Statistics::count(&statistics.requests);
                        process(random, &mut request, &expected, model);
                        held.push((request, expected));
                    }
                    (Err(_), Err(())) => {
                        Statistics::count(&statistics.violations);
                        // The guest can see the requests from before the violation.
                        assert_eq!(queue.needs_interrupt(), model.needs_interrupt(undecided));
                        break;
                    }
                    (result, expected) => panic!("{result:?} instead of {expected:?}"),
                }
            }
            8..11 => {
                let mut list = Vec::new();
                let mut completions = Vec::new();
                for _ in 0..random.within(0..held.len() as u64 + 1) {
                    let index = random.within(0..held.len() as u64) as usize;
                    let (request, expected) = held.swap_remove(index);
                    let len = random.within(0..expected.writable.len() as u64 + 1) as u32;
                    list.push((expected.head, len));
                    completions.push(done(request, len));
                }
                undecided += list.len() as u16;
                model.complete(&list);
                queue.complete(completions).unwrap();
                Statistics::count(&statistics.completed);
            }
            11 => {
                assert_eq!(queue.needs_interrupt(), model.needs_interrupt(undecided));
                undecided = 0;
            }
            12 => {
                queue.pause_notifications();
                model.pause_notifications();
            }
            13 => {
                model.resume_notifications();
                let result = queue.resume_notifications();
                let expected = model.available();
                assert_eq!(result.is_ok(), expected.is_ok(), "{result:?}");
                let Ok(available) = expected else {
                    assert_eq!(queue.needs_interrupt(), model.needs_interrupt(undecided));
                    break;
                };
                seen = available;
                let expected = available != model.next_available || !model.put_back.is_empty();
                assert_eq!(result, Ok(expected));
            }
            14 => {
                if !held.is_empty() {
                    let index = random.within(0..held.len() as u64) as usize;
                    let (request, expected) = held.swap_remove(index);
                    queue.put_back(request).unwrap();
                    model.put_back(&expected);
                }
            }
            15 => {
                if random.one_in(2) {
                    let count = model.ended.len() as u16;
                    undecided += count;
                    let ended = std::mem::take(&mut model.ended);
                    model.complete(&ended);
                    queue.complete_ended().unwrap();
                } else if let Some((request, expected)) = held.pop() {
                    queue.end_later(done(request, 0)).unwrap();
                    model.ended.push((expected.head, 0));
                }
            }
            16 => {
                assert_eq!(queue.needs_interrupt(), model.needs_interrupt(undecided));
                undecided = 0;
                assert_eq!(usize::from(queue.stop()), held.len());
                for (request, expected) in held.drain(..) {
                    assert_eq!(queue.state(), None);
                    queue.put_back(request).unwrap();
                    model.put_back(&expected);
                }
                assert_eq!(queue.state(), Some(model.state()));
                if random.one_in(2) {
                    queue.resume();
                    continue;
                }
                let Some(restored) = model.restore(memory) else {
                    Statistics::count(&statistics.violations);
                    break;
                };
                queue = restored;
                seen = model.available().unwrap();
                Statistics::count(&statistics.restored);
            }
            _ => {
                // The guest changes something.
                let address = random.pick(&PAGES) + random.within(0..PAGE / 16) * 16;
                let descriptor = random_descriptor(random, model.ring.size.into());
                memory.guest_write(address, &descriptor);
                model.bytes[address as usize..][..16].copy_from_slice(&descriptor);
            }
        }
    }
    for (_, expected) in &held {
        assert!(expected.writable.iter().all(|&address| is_ram(address)));
    }
}

/// Compares the buffers of a request and writes to some of them.
fn process(random: &mut Random, request: &mut Request, expected: &ModelRequest, model: &mut Model) {
    let (readable, writable) = (&expected.readable, &expected.writable);
    assert_eq!(request.readable_len(), readable.len() as u64);
    assert_eq!(request.writable_len(), writable.len() as u64);
    let mut data = vec![0; readable.len()];
    request.read(0, &mut data).unwrap();
    let content = readable
        .iter()
        .map(|&address| model.bytes[address as usize]);
    assert!(data.into_iter().eq(content), "readable part differs");

    // A device writes only a part.
    let start = random.within(0..writable.len() as u64 + 1);
    let len = random.within(0..65).min(writable.len() as u64 - start);
    let value = random.next() as u8;
    request.write(start, &vec![value; len as usize]).unwrap();
    for &address in &writable[start as usize..][..len as usize] {
        model.write_byte(address, value);
    }
    assert!(request.write(writable.len() as u64, &[0]).is_none());

    // What the kernel gets is exactly the same memory.
    let base: Vec<_> = request.memory_for_test().host_addresses().collect();
    let buffers = request
        .kernel_reads(0, readable.len() as u64, usize::MAX)
        .unwrap();
    let mut addresses = readable.iter();
    for range in buffers.ranges() {
        let host = range.iov_base as u64;
        let inside = base.iter().find(|(guest, start)| {
            host >= *start && host + range.iov_len as u64 <= start + guest.len()
        });
        let (guest, start) = inside.expect("outside RAM");
        let first = guest.start() + (host - start);
        let same = (first..).zip(addresses.by_ref().take(range.iov_len));
        assert!(same.into_iter().all(|(a, &b)| a == b));
    }
    assert!(addresses.next().is_none());
}

const SHORT: u64 = if cfg!(miri) { 60 } else { 20_000 };
const LONG: u64 = 10_000_000;

fn compare_random_rings(seed: u64, cases: u64) {
    let statistics = Statistics::default();
    run_cases(seed, cases, small_ram, |memory, seed| {
        compare(memory, seed, &statistics);
    });
    statistics.check();
}

#[test]
fn random_rings_behave_like_the_model() {
    compare_random_rings(1, SHORT);
}

#[test]
#[ignore = "takes minutes"]
fn random_rings_behave_like_the_model_long() {
    compare_random_rings(new_seed(), LONG);
}

// Rings that change while they are read. No result can be predicted, but everything
// must end, and every buffer must be RAM.

struct Changing {
    memory: Arc<GuestMemory>,
    stop: Arc<AtomicBool>,
    guest: Option<std::thread::JoinHandle<()>>,
}

/// Queues of this test have 8 entries at fixed places in the first page.
const CHANGING: RingAddresses = RingAddresses {
    size: 8,
    descriptors: 0x1000,
    available: 0x1100,
    used: 0x1200,
};

impl Changing {
    fn new() -> Self {
        let memory = small_ram();
        let stop = Arc::new(AtomicBool::new(false));
        let guest = std::thread::spawn({
            let (memory, stop) = (Arc::clone(&memory), Arc::clone(&stop));
            move || {
                let mut random = Random(0);
                while !stop.load(Ordering::Relaxed) {
                    // The ring, or a table that the ring may refer to.
                    let start = random.pick(&[0x1000, 0x1ff0 - 0x40, 0x5000]);
                    let address = start + random.within(0..8) * 16;
                    memory.guest_write(address, &random_descriptor(&mut random, 8));
                }
            }
        });
        Self {
            memory,
            stop,
            guest: Some(guest),
        }
    }
}

impl Drop for Changing {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let result = self.guest.take().map(std::thread::JoinHandle::join);
        assert!(matches!(result, Some(Ok(()))) || std::thread::panicking());
    }
}

fn use_changing_ring(state: &mut Changing, seed: u64, statistics: &Statistics) {
    let random = &mut Random(seed);
    let memory = &state.memory;
    for slot in 0..8 {
        memory.guest_store_u16(CHANGING.available + 4 + slot * 2, slot as u16);
    }
    let count = random.within(1..9) as u16;
    memory.guest_store_u16(CHANGING.available + 2, count);
    let ring = Ring::new(memory, 16, &CHANGING).unwrap();
    let options = options(random.one_in(2));
    let mut queue = Queue::start(ring, options.clone());
    Statistics::count(&statistics.started);
    let mut batch = Batch::new(u32::MAX);
    loop {
        match queue.take(&mut batch) {
            Ok(Taken::Request(mut request)) => {
                Statistics::count(&statistics.requests);
                let mut data = [0; 64];
                let len = request.readable_len().min(64);
                request.read(0, &mut data[..len as usize]).unwrap();
                let len = request.writable_len();
                let base: Vec<_> = memory.host_addresses().collect();
                let buffers = request.kernel_writes(0, len, usize::MAX).unwrap();
                assert_eq!(buffers.len(), len);
                for range in buffers.ranges() {
                    let start = range.iov_base as u64;
                    let end = start + range.iov_len as u64;
                    assert!(
                        base.iter()
                            .any(|(ram, host)| start >= *host && end <= host + ram.len())
                    );
                }
                if random.one_in(2) {
                    // The guest changes it before the queue takes it again.
                    if random.one_in(4) {
                        let done = request.finish(Written::Unknown, 0);
                        queue.end_later(done).unwrap();
                    } else {
                        queue.put_back(request).unwrap();
                    }
                    assert_eq!(queue.stop(), 0);
                    let ring = Ring::new(memory, 16, &CHANGING).unwrap();
                    let state = queue.state().unwrap();
                    queue = Queue::restore(ring, options.clone(), &state).unwrap();
                    Statistics::count(&statistics.restored);
                    continue;
                }
                let done = request.finish(Written::Unknown, 0);
                queue.complete([done]).unwrap();
                queue.complete_ended().unwrap();
                let _ = queue.needs_interrupt();
                Statistics::count(&statistics.completed);
            }
            Ok(Taken::Empty) => match queue.resume_notifications() {
                Ok(true) => {}
                Ok(false) => break,
                Err(_) => {
                    Statistics::count(&statistics.violations);
                    break;
                }
            },
            Ok(other) => panic!("{other:?}"),
            Err(_) => {
                Statistics::count(&statistics.violations);
                break;
            }
        }
    }
}

fn change_rings_while_they_are_read(seed: u64, cases: u64) {
    let statistics = Statistics::default();
    run_cases(seed, cases, Changing::new, |state, seed| {
        use_changing_ring(state, seed, &statistics);
    });
    statistics.check();
}

#[test]
#[cfg_attr(miri, ignore = "reads and writes numbers and bytes at the same place")]
fn rings_can_change_while_they_are_read() {
    change_rings_while_they_are_read(1, SHORT);
}

#[test]
#[ignore = "takes minutes"]
fn rings_can_change_while_they_are_read_long() {
    change_rings_while_they_are_read(new_seed(), LONG);
}
