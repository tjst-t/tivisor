//! Tests with a driver that follows the rules, except where a test breaks one.

mod random;
mod threads;

pub(crate) use random::{Random, new_seed, variable};

use std::collections::VecDeque;

use super::*;
use crate::dirty::ChangedPages;
use crate::range_map::AddressRange;

/// Two adjacent ranges for data, and one for rings after a gap.
const DATA: u64 = 0;
const BOUNDARY: u64 = 0x1_0000;
const DATA_END: u64 = 0x2_0000;
const RINGS: u64 = 0x4_0000;
const RINGS_END: u64 = 0x5_0000;

const NEXT: u16 = DESCRIPTOR_NEXT;
const WRITE: u16 = DESCRIPTOR_WRITE;
const INDIRECT: u16 = DESCRIPTOR_INDIRECT;

fn ram() -> Arc<GuestMemory> {
    let ranges = [(DATA, BOUNDARY), (BOUNDARY, DATA_END), (RINGS, RINGS_END)];
    let range = |(start, end)| AddressRange::new(start, end - start).unwrap();
    Arc::new(GuestMemory::new(&ranges.map(range)).unwrap())
}

fn addresses(size: u16) -> RingAddresses {
    RingAddresses {
        size,
        descriptors: RINGS,
        available: RINGS + 0x4000,
        used: RINGS + 0x6000,
    }
}

fn options(event_index: bool) -> QueueOptions {
    QueueOptions {
        event_index,
        max_request: 1 << 30,
        budget: budget(1 << 40),
    }
}

fn budget(limit: u64) -> Arc<DataBudget> {
    DataBudget::new(limit, || {})
}

/// A budget that counts how often it wakes the device.
fn counting_budget(limit: u64) -> (Arc<DataBudget>, Arc<AtomicU64>) {
    let count = Arc::new(AtomicU64::new(0));
    let wake = {
        let count = Arc::clone(&count);
        move || {
            count.fetch_add(1, Ordering::Relaxed);
        }
    };
    (DataBudget::new(limit, wake), count)
}

/// Bytes that a buffer in one range of RAM costs in addition to its data.
fn management() -> u64 {
    ram().segments(DATA, 1).unwrap().management_size()
}

fn changed(memory: &GuestMemory) -> Vec<u64> {
    let changed = memory.take_changed_pages();
    changed.iter().flat_map(ChangedPages::addresses).collect()
}

/// The guest's side of a queue.
#[derive(Clone)]
struct Driver {
    memory: Arc<GuestMemory>,
    ring: RingAddresses,
    next_available: u16,
}

impl Driver {
    fn new(size: u16) -> Self {
        Self {
            memory: ram(),
            ring: addresses(size),
            next_available: 0,
        }
    }

    fn descriptor_in(&self, table: u64, index: u16, value: (u64, u32, u16, u16)) {
        let (address, len, flags, next) = value;
        let mut bytes = [0; 16];
        bytes[..8].copy_from_slice(&address.to_le_bytes());
        bytes[8..12].copy_from_slice(&len.to_le_bytes());
        bytes[12..14].copy_from_slice(&flags.to_le_bytes());
        bytes[14..].copy_from_slice(&next.to_le_bytes());
        self.memory
            .guest_write(table + u64::from(index) * 16, &bytes);
    }

    fn descriptor(&self, index: u16, address: u64, len: u32, flags: u16, next: u16) {
        self.descriptor_in(self.ring.descriptors, index, (address, len, flags, next));
    }

    /// A chain that uses descriptors `0..n` of `table`.
    fn chain_in(&self, table: u64, buffers: &[(u64, u32, u16)]) {
        for (index, &(address, len, flags)) in (0u16..).zip(buffers) {
            let last = usize::from(index) + 1 == buffers.len();
            let next = if last { 0 } else { NEXT };
            self.descriptor_in(table, index, (address, len, flags | next, index + 1));
        }
    }

    fn chain(&self, buffers: &[(u64, u32, u16)]) {
        self.chain_in(self.ring.descriptors, buffers);
    }

    fn set_available(&mut self, index: u16) {
        self.next_available = index;
        self.memory.guest_store_u16(self.ring.available + 2, index);
    }

    fn offer(&mut self, head: u16) {
        let slot = u64::from(self.next_available % self.ring.size);
        self.memory
            .guest_store_u16(self.ring.available + 4 + slot * 2, head);
        self.set_available(self.next_available.wrapping_add(1));
    }

    fn set_no_interrupt(&self, flag: u16) {
        self.memory.guest_store_u16(self.ring.available, flag);
    }

    fn used_event_address(&self) -> u64 {
        self.ring.available + 4 + u64::from(self.ring.size) * 2
    }

    fn set_used_event(&self, index: u16) {
        self.memory
            .guest_store_u16(self.used_event_address(), index);
    }

    fn used_flags(&self) -> u16 {
        self.memory.guest_load_u16(self.ring.used)
    }

    fn used_index(&self) -> u16 {
        self.memory.guest_load_u16(self.ring.used + 2)
    }

    fn used_entry(&self, index: u16) -> (u32, u32) {
        let mut bytes = [0; 8];
        let slot = u64::from(index % self.ring.size);
        self.memory
            .read(self.ring.used + 4 + slot * 8, &mut bytes)
            .unwrap();
        let value = u64::from_le_bytes(bytes);
        (value as u32, (value >> 32) as u32)
    }

    fn available_event_address(&self) -> u64 {
        self.ring.used + 4 + u64::from(self.ring.size) * 8
    }

    fn available_event(&self) -> u16 {
        self.memory.guest_load_u16(self.available_event_address())
    }

    fn ring_for(&self, max_size: u16) -> Ring {
        Ring::new(&self.memory, max_size, &self.ring).unwrap()
    }

    fn start(&self, event_index: bool) -> Queue {
        Queue::start(self.ring_for(self.ring.size), options(event_index))
    }

    /// Starts a driver and a queue as if they had already processed `index` requests.
    fn start_at(&mut self, index: u16, event_index: bool) -> Queue {
        self.set_available(index);
        self.memory.guest_store_u16(self.ring.used + 2, index);
        let position = Position {
            next_available: index,
            next_used: index,
        };
        let ring = self.ring_for(self.ring.size);
        Queue::restore(ring, options(event_index), &at(position)).unwrap()
    }
}

/// Restores a queue and does what its first use does.
fn restore_and_use(
    ring: Ring,
    options: QueueOptions,
    state: &QueueState,
) -> Result<Queue, Violation> {
    let mut queue = Queue::restore(ring, options, state)?;
    queue.begin_access()?;
    Ok(queue)
}

/// The state of a queue without any requests.
fn at(position: Position) -> QueueState {
    QueueState {
        position,
        ..QueueState::default()
    }
}

fn take(queue: &mut Queue) -> Result<Taken, Violation> {
    queue.take(&mut Batch::new(1))
}

#[track_caller]
fn request(queue: &mut Queue) -> Request {
    match take(queue) {
        Ok(Taken::Request(request)) => request,
        other => panic!("no request: {other:?}"),
    }
}

fn done(request: Request, used_len: u32) -> Completion {
    request.finish(Written::Ranges(&[]), used_len)
}

/// Offers descriptor 0 and returns the violation. The queue must report it again and
/// must not write to the ring any more.
#[track_caller]
fn violation(mut driver: Driver) -> Violation {
    let mut queue = driver.start(false);
    driver.offer(0);
    let violation = take(&mut queue).expect_err("accepted");
    assert_eq!(take(&mut queue).unwrap_err(), violation);
    queue.pause_notifications();
    assert_eq!(queue.resume_notifications(), Err(violation));
    assert!(!queue.needs_interrupt());
    assert_eq!((driver.used_flags(), driver.used_index()), (0, 0));
    assert_eq!(queue.stop(), 0);
    violation
}

#[test]
fn request_reaches_the_device_and_returns() {
    let mut driver = Driver::new(8);
    let mut queue = driver.start(false);
    assert!(matches!(take(&mut queue), Ok(Taken::Empty)));

    driver.memory.guest_write(0x100, b"head");
    driver.memory.guest_write(0x200, b"er");
    driver.descriptor(5, 0x100, 4, NEXT, 2);
    driver.descriptor(2, 0x200, 2, NEXT, 7);
    driver.descriptor(7, 0x300, 3, NEXT | WRITE, 0);
    driver.descriptor(0, 0x400, 1, WRITE, 9);
    driver.offer(5);

    let request = request(&mut queue);
    assert_eq!((request.readable_len(), request.writable_len()), (6, 4));
    let mut header = [0; 6];
    request.read(0, &mut header).unwrap();
    assert_eq!(&header, b"header");
    assert!(request.read(1, &mut header).is_none());
    request.write(1, b"abc").unwrap();
    assert!(request.write(2, b"abc").is_none());
    assert_eq!(driver.used_index(), 0);
    queue.complete([done(request, 4)]).unwrap();

    assert_eq!(driver.used_index(), 1);
    assert_eq!(driver.used_entry(0), (5, 4));
    let mut data = [0; 3];
    driver.memory.read(0x300, &mut data).unwrap();
    assert_eq!(data, [0, b'a', b'b']);
    driver.memory.read(0x400, &mut data).unwrap();
    assert_eq!(data, [b'c', 0, 0]);
}

// Checks when the driver enables a queue (S-Q3).

#[test]
fn invalid_sizes_are_rejected() {
    let memory = ram();
    for (size, max_size) in [(0, 8), (3, 8), (16, 8), (0x8000, 1024), (1, 0)] {
        let result = Ring::new(&memory, max_size, &addresses(size));
        assert_eq!(result.unwrap_err(), Violation::QueueSize(size));
    }
    for size in [1, 2, 256, 1024] {
        Ring::new(&memory, 1024, &addresses(size)).unwrap();
    }
}

#[test]
fn misaligned_rings_are_rejected() {
    let memory = ram();
    let good = addresses(8);
    for offset in 1..=16 {
        for (alignment, address, ring) in [
            (16, good.descriptors + offset, {
                let descriptors = good.descriptors + offset;
                RingAddresses {
                    descriptors,
                    ..good
                }
            }),
            (2, good.available + offset, {
                let available = good.available + offset;
                RingAddresses { available, ..good }
            }),
            (4, good.used + offset, {
                let used = good.used + offset;
                RingAddresses { used, ..good }
            }),
        ] {
            let result = Ring::new(&memory, 8, &ring).map(drop);
            if offset % alignment == 0 {
                assert_eq!(result, Ok(()));
            } else {
                assert_eq!(result, Err(Violation::Misaligned(address)));
            }
        }
    }
}

#[test]
fn rings_outside_ram_are_rejected() {
    let memory = ram();
    let good = addresses(8);
    // The length includes the number at the end for suppressing notifications.
    for (len, set) in [
        (
            128,
            (|r, a| r.descriptors = a) as fn(&mut RingAddresses, u64),
        ),
        (22, |r, a| r.available = a),
        (70, |r, a| r.used = a),
    ] {
        let last_fit = (RINGS_END - len) & !15;
        for (address, fits) in [
            (last_fit, true),
            (BOUNDARY - 16, true),
            (last_fit + 16, false),
            (DATA_END, false),
            (RINGS - 16, false),
            (u64::MAX - 15, false),
        ] {
            let mut ring = good;
            set(&mut ring, address);
            let result = Ring::new(&memory, 8, &ring).map(drop);
            let error = Err(Violation::NotRam { address, len });
            assert_eq!(result, if fits { Ok(()) } else { error }, "{address:#x}");
        }
    }
}

// One test for each rule of S-Q6.

#[test]
fn available_index_too_far_is_rejected() {
    for start in [0, 65_533] {
        for (ahead, valid) in [(8, true), (9, false), (0x8000, false), (65_535, false)] {
            let mut driver = Driver::new(8);
            let mut queue = driver.start_at(start, true);
            let index = start.wrapping_add(ahead);
            driver.set_available(index);
            let expected = Violation::AvailableIndex { index, next: start };
            let mut other = driver.start_at(start, true);
            driver.set_available(index);
            if valid {
                assert_eq!(other.resume_notifications(), Ok(true));
                request(&mut queue);
            } else {
                assert_eq!(other.resume_notifications(), Err(expected));
                assert_eq!(take(&mut queue).unwrap_err(), expected);
            }
        }
    }
}

#[test]
fn first_descriptor_outside_the_table_is_rejected() {
    let mut driver = Driver::new(8);
    for head in [8, 65_535] {
        let mut queue = driver.start_at(0, false);
        driver.offer(head);
        let error = take(&mut queue).unwrap_err();
        assert_eq!(error, Violation::DescriptorIndex(head));
    }
}

#[test]
fn next_descriptor_outside_the_table_is_rejected() {
    let driver = Driver::new(8);
    driver.descriptor(0, 0, 1, NEXT, 8);
    assert_eq!(violation(driver), Violation::DescriptorIndex(8));

    // The indirect table has two entries, fewer than the queue.
    let driver = Driver::new(8);
    driver.descriptor(0, 0x1000, 32, INDIRECT, 0);
    driver.descriptor_in(0x1000, 0, (0, 1, NEXT, 2));
    assert_eq!(violation(driver), Violation::DescriptorIndex(2));
}

#[test]
fn loops_are_rejected() {
    for next in [0, 1, 7] {
        let driver = Driver::new(8);
        for index in 0..8 {
            let next = if index == 7 { next } else { index + 1 };
            driver.descriptor(index, 0, 1, NEXT, next);
        }
        assert_eq!(violation(driver), Violation::ChainTooLong);
    }
    let driver = Driver::new(8);
    driver.descriptor(0, 0x1000, 32, INDIRECT, 0);
    driver.descriptor_in(0x1000, 0, (0, 1, NEXT, 1));
    driver.descriptor_in(0x1000, 1, (0, 1, NEXT, 0));
    assert_eq!(violation(driver), Violation::ChainTooLong);
}

/// The chain in the ring is limited by the size that the driver chose, which can be
/// smaller than what the device offers.
#[test]
fn chain_in_the_ring_is_limited_by_the_queue() {
    let mut driver = Driver::new(4);
    driver.chain(&[(0, 1, 0); 4]);
    driver.descriptor(3, 0x1000, 16, INDIRECT, 0);
    driver.chain_in(0x1000, &[(0, 1, 0)]);
    let mut queue = Queue::start(driver.ring_for(256), options(false));
    driver.offer(0);
    assert_eq!(request(&mut queue).readable_len(), 4);

    // The fifth descriptor is rejected before it is looked at. It would also break
    // another rule.
    driver.descriptor(3, 0, 1, NEXT | WRITE, 0);
    let mut queue = Queue::start(driver.ring_for(256), options(false));
    assert_eq!(take(&mut queue).unwrap_err(), Violation::ChainTooLong);
}

#[test]
fn readable_after_writable_is_rejected() {
    let driver = Driver::new(8);
    driver.chain(&[(0, 1, 0), (0, 1, WRITE), (0, 1, 0)]);
    assert_eq!(violation(driver), Violation::ReadableAfterWritable);

    // Also across the start of an indirect table, and after an empty buffer.
    let driver = Driver::new(8);
    driver.chain(&[(0, 0, WRITE), (0x1000, 16, INDIRECT)]);
    driver.chain_in(0x1000, &[(0, 1, 0)]);
    assert_eq!(violation(driver), Violation::ReadableAfterWritable);
}

#[test]
fn indirect_tables_with_invalid_lengths_are_rejected() {
    for len in [0, 1, 15, 17, 1025 * 16, 1 << 31, u32::MAX] {
        let driver = Driver::new(8);
        driver.descriptor(0, 0x1000, len, INDIRECT, 0);
        assert_eq!(violation(driver), Violation::IndirectTableLength(len));
    }
}

#[test]
fn nested_indirect_tables_are_rejected() {
    let driver = Driver::new(8);
    driver.descriptor(0, 0x1000, 16, INDIRECT, 0);
    driver.descriptor_in(0x1000, 0, (0x2000, 16, INDIRECT, 0));
    assert_eq!(violation(driver), Violation::NestedIndirect);
}

#[test]
fn indirect_with_next_is_rejected() {
    let driver = Driver::new(8);
    driver.descriptor(0, 0x1000, 16, INDIRECT | NEXT, 1);
    assert_eq!(violation(driver), Violation::IndirectWithNext);
}

#[test]
fn buffers_outside_ram_are_rejected() {
    for (address, len) in [
        (DATA_END - 1, 2),
        (DATA_END, 1),
        (RINGS - 1, 2),
        (RINGS_END - 1, 2),
        (0, u32::MAX),
        (u64::MAX, 1),
        (u64::MAX, 2),
        (u64::MAX - 0xfff, 0x2000),
    ] {
        let expected = Violation::NotRam {
            address,
            len: len.into(),
        };
        for flags in [0, WRITE] {
            let driver = Driver::new(8);
            driver.chain(&[(0, 1, 0), (address, len, flags)]);
            assert_eq!(violation(driver), expected);
        }
    }
    for address in [DATA_END - 16, u64::MAX - 15] {
        let driver = Driver::new(8);
        driver.descriptor(0, address, 32, INDIRECT, 0);
        let expected = Violation::NotRam { address, len: 32 };
        assert_eq!(violation(driver), expected);
    }
}

#[test]
fn descriptor_in_use_is_rejected() {
    let mut driver = Driver::new(8);
    let mut queue = driver.start(false);
    driver.chain(&[(0, 1, 0)]);
    driver.offer(0);
    let first = request(&mut queue);
    queue.complete([done(first, 0)]).unwrap();
    driver.offer(0);
    let second = request(&mut queue);
    driver.offer(0);
    assert_eq!(take(&mut queue).unwrap_err(), Violation::HeadInUse(0));

    // The I/O of the device can still end, but the ring stays as it is. Only the first
    // request causes an interrupt, because the guest can see its result.
    assert_eq!(queue.stop(), 1);
    driver.memory.start_recording();
    let result = queue.complete([done(second, 0)]);
    let expected = CompleteError::Violation(Violation::HeadInUse(0));
    assert_eq!(result, Err(expected));
    assert_eq!(changed(&driver.memory), [], "wrote after the violation");
    assert!(queue.needs_interrupt());
    assert!(!queue.needs_interrupt());
    assert_eq!(queue.stop(), 0);
    assert_eq!(driver.used_index(), 1);
}

#[test]
fn long_requests_are_marked() {
    let mut driver = Driver::new(8);
    let mut options = options(false);
    options.max_request = 0x100;
    // Room for the longest request and the buffers of the other one, not for its data.
    options.budget = budget(0x100 + 4 * management());
    let mut queue = Queue::start(driver.ring_for(8), options);
    driver.chain(&[(0, 0x80, 0), (0, 0x80, WRITE)]);
    driver.offer(0);
    let longest = request(&mut queue);

    driver.descriptor(2, 0, 0x1000, NEXT, 3);
    driver.descriptor(3, 0x2000, 1, WRITE, 0);
    driver.offer(2);
    // Its data does not count, because it is not used.
    let Ok(Taken::TooLong(long)) = take(&mut queue) else {
        panic!("not marked");
    };
    long.write(0, &[1]).unwrap();
    queue.complete([done(long, 1), done(longest, 0)]).unwrap();
    assert_eq!(driver.used_entry(0), (2, 1));
    assert_eq!(driver.used_entry(1), (0, 0));
}

// What must be accepted.

/// Runs `count` requests of one descriptor each and checks every index.
fn run(driver: &mut Driver, queue: &mut Queue, count: u32) {
    let size = driver.ring.size;
    for head in 0..size {
        driver.descriptor(head, u64::from(head) * 4, 4, WRITE, 0);
    }
    for number in 0..count {
        let before = driver.next_available;
        let head = (number % u32::from(size)) as u16;
        driver.offer(head);
        let request = request(queue);
        request.write(0, &number.to_le_bytes()).unwrap();
        assert!(matches!(take(queue), Ok(Taken::Empty)));
        queue.complete([done(request, 4)]).unwrap();
        assert_eq!(driver.used_index(), before.wrapping_add(1));
        assert_eq!(driver.used_entry(before), (head.into(), 4));
        let mut data = [0; 4];
        driver.memory.read(u64::from(head) * 4, &mut data).unwrap();
        assert_eq!(u32::from_le_bytes(data), number);
    }
}

#[test]
fn indexes_wrap_at_every_queue_size() {
    for size in [1, 2, 4, 1024] {
        let mut driver = Driver::new(size);
        let mut queue = driver.start_at(65_530, false);
        run(&mut driver, &mut queue, 12);
        assert_eq!(driver.next_available, 6);
    }
    if !cfg!(miri) {
        for size in [1, 2, 1024] {
            let mut driver = Driver::new(size);
            let mut queue = driver.start(false);
            run(&mut driver, &mut queue, 66_000);
        }
    }
}

#[test]
fn full_queues_work_at_the_wrap() {
    for size in [1, 2, if cfg!(miri) { 16 } else { 1024 }] {
        let mut driver = Driver::new(size);
        let mut queue = driver.start_at(0u16.wrapping_sub(size / 2), true);
        let first = driver.next_available;
        for head in 0..size {
            driver.descriptor(head, 0, 1, 0, 0);
            driver.offer(head);
        }
        let mut batch = Batch::new(u32::MAX);
        let mut completions = Vec::new();
        for _ in 0..size {
            let Ok(Taken::Request(request)) = queue.take(&mut batch) else {
                panic!("no request");
            };
            completions.push(done(request, 0));
        }
        assert!(matches!(queue.take(&mut batch), Ok(Taken::Empty)));
        queue.complete(completions).unwrap();
        assert_eq!(driver.used_index(), first.wrapping_add(size));
        for number in 0..size {
            let entry = driver.used_entry(first.wrapping_add(number));
            assert_eq!(entry, (number.into(), 0));
        }
    }
}

/// As many buffers as the device offers, in one indirect table. The descriptor of the
/// table comes on top.
#[test]
fn indirect_table_can_have_all_segments() {
    for (max_size, before) in [(8, 0), (8, 3), (256, 0), (1024, 0), (1024, 1023)] {
        let mut driver = Driver::new(max_size);
        for extra in [0, 1] {
            let entries = max_size - before + extra;
            let mut chain = vec![(0, 1, 0); before.into()];
            chain.push((0x8000, u32::from(entries) * 16, INDIRECT));
            driver.chain(&chain);
            let mut table = vec![(0, 1, 0); (entries - 1).into()];
            table.push((0x100, 1, WRITE));
            driver.chain_in(0x8000, &table);
            let mut queue = driver.start_at(0, false);
            driver.offer(0);
            if extra == 0 {
                let request = request(&mut queue);
                assert_eq!(request.readable_len(), u64::from(max_size) - 1);
                assert_eq!(request.writable_len(), 1);
            } else if entries > MAX_QUEUE_SIZE {
                let len = u32::from(entries) * 16;
                let expected = Violation::IndirectTableLength(len);
                assert_eq!(take(&mut queue).unwrap_err(), expected);
            } else {
                assert_eq!(take(&mut queue).unwrap_err(), Violation::ChainTooLong);
            }
        }
    }
}

/// The limit for the buffers is what the device offers, also if the driver chose a
/// smaller queue.
#[test]
fn indirect_table_can_be_longer_than_the_queue() {
    for (entries, valid) in [(5, true), (8, true), (9, false)] {
        let mut driver = Driver::new(4);
        driver.descriptor(0, 0x8000, entries * 16, INDIRECT, 0);
        driver.chain_in(0x8000, &vec![(0, 1, 0); entries as usize]);
        let mut queue = Queue::start(driver.ring_for(8), options(false));
        driver.offer(0);
        if valid {
            assert_eq!(request(&mut queue).readable_len(), entries.into());
        } else {
            assert_eq!(take(&mut queue).unwrap_err(), Violation::ChainTooLong);
        }
    }
}

#[test]
fn indirect_table_can_follow_descriptors() {
    let mut driver = Driver::new(8);
    driver.memory.guest_write(0x100, b"abcdef");
    // WRITE has no meaning for the descriptor of the table.
    for flags in [INDIRECT, INDIRECT | WRITE] {
        driver.chain(&[(0x100, 2, 0), (0x102, 1, 0), (BOUNDARY - 16, 48, flags)]);
        // The table is in two ranges of RAM, and its entries are not in order.
        driver.descriptor_in(BOUNDARY - 16, 0, (0x103, 3, NEXT, 2));
        driver.descriptor_in(BOUNDARY - 16, 2, (0x200, 5, WRITE, 0));
        let mut queue = driver.start_at(0, false);
        driver.offer(0);
        let request = request(&mut queue);
        let mut data = [0; 6];
        request.read(0, &mut data).unwrap();
        assert_eq!(&data, b"abcdef");
        assert_eq!((request.readable_len(), request.writable_len()), (6, 5));
    }
}

#[test]
fn requests_and_rings_can_cross_ranges_of_ram() {
    let mut driver = Driver::new(4);
    // Descriptors 0 and 1 are before the boundary. In the used ring, it is between
    // the entries 1 and 2.
    driver.ring = RingAddresses {
        size: 4,
        descriptors: BOUNDARY - 32,
        available: RINGS,
        used: BOUNDARY + 0x100,
    };
    let mut other = driver.ring;
    other.descriptors = RINGS + 0x100;
    other.available = BOUNDARY - 6;
    for ring in [driver.ring, other] {
        driver.ring = ring;
        let mut queue = driver.start_at(65_534, true);
        for head in [3, 2, 1, 0] {
            let data = [head as u8 + 1; 8];
            driver.memory.guest_write(BOUNDARY - 0x1004, &[0; 8]);
            driver.memory.guest_write(BOUNDARY - 0x2004, &data);
            driver.descriptor(head, BOUNDARY - 0x2004, 8, NEXT, (head + 1) % 4);
            driver.descriptor((head + 1) % 4, BOUNDARY - 4, 8, WRITE, 0);
            driver.offer(head);
            let request = request(&mut queue);
            let mut copy = [0; 8];
            request.read(0, &mut copy).unwrap();
            assert_eq!(copy, data);
            request.write(0, &copy).unwrap();
            driver.memory.read(BOUNDARY - 4, &mut copy).unwrap();
            assert_eq!(copy, data);
            driver.memory.guest_write(BOUNDARY - 4, &[0; 8]);
            let used = driver.used_index();
            queue.complete([done(request, 8)]).unwrap();
            assert_eq!(driver.used_entry(used), (head.into(), 8));
        }
    }
}

#[test]
fn requests_can_end_in_any_order() {
    let mut driver = Driver::new(4);
    let mut queue = driver.start(false);
    for head in 0..4 {
        driver.descriptor(head, 0x100 * u64::from(head), 16, WRITE, 0);
        driver.offer(head);
    }
    let mut requests: Vec<_> = (0..4).map(|_| request(&mut queue)).collect();
    let last = requests.pop().unwrap();
    queue.complete([done(last, 13)]).unwrap();
    assert_eq!(driver.used_entry(0), (3, 13));
    // The descriptor can be used again while older requests are in progress.
    driver.offer(3);
    requests.insert(1, request(&mut queue));
    let completions = requests.into_iter().rev().map(|r| done(r, 1));
    queue.complete(completions).unwrap();
    assert_eq!(driver.used_index(), 5);
    let heads = [1, 2, 3, 4].map(|index| driver.used_entry(index).0);
    assert_eq!(heads, [2, 1, 3, 0]);
}

#[test]
fn empty_buffers_are_accepted() {
    let mut driver = Driver::new(4);
    let mut queue = driver.start(false);
    driver.chain(&[(u64::MAX, 0, 0), (0x100, 1, 0), (0, 0, WRITE)]);
    driver.offer(0);
    let mut request = request(&mut queue);
    assert_eq!((request.readable_len(), request.writable_len()), (1, 0));
    assert!(request.kernel_writes(0, 0, 8).unwrap().ranges().is_empty());
    assert!(request.kernel_writes(0, 1, 8).is_none());
    queue.complete([done(request, 0)]).unwrap();
}

// Limits, stop and restore.

#[test]
fn batch_limits_the_number_of_requests() {
    let mut driver = Driver::new(8);
    let mut queue = driver.start(false);
    for head in 0..3 {
        driver.descriptor(head, 0, 1, 0, 0);
        driver.offer(head);
    }
    let mut batch = Batch::new(2);
    let first = queue.take(&mut batch).unwrap();
    let second = queue.take(&mut batch).unwrap();
    assert!(matches!(first, Taken::Request(_)));
    assert!(matches!(second, Taken::Request(_)));
    assert!(matches!(queue.take(&mut batch), Ok(Taken::BatchLimit)));
    let mut batch = Batch::new(1);
    let third = queue.take(&mut batch).unwrap();
    assert!(matches!(third, Taken::Request(_)));
    assert!(matches!(queue.take(&mut batch), Ok(Taken::Empty)));
}

#[test]
fn budget_limits_the_data_in_progress() {
    let mut driver = Driver::new(8);
    let mut options = options(false);
    // The first two fit exactly.
    options.budget = budget(10_000 + 2 * management());
    let mut queue = Queue::start(driver.ring_for(8), options);
    for (head, len) in [(0, 6000), (1, 4000), (2, 1), (3, 50_000)] {
        driver.descriptor(head, 0, len, WRITE, 0);
        driver.offer(head);
    }
    let first = request(&mut queue);
    let second = request(&mut queue);
    assert!(matches!(take(&mut queue), Ok(Taken::DataLimit)));
    assert!(matches!(take(&mut queue), Ok(Taken::DataLimit)));
    // The data is free when the request is finished, even before it is returned.
    let second = done(second, 0);
    let third = request(&mut queue);
    // Longer than the budget, so it must be alone.
    assert!(matches!(take(&mut queue), Ok(Taken::DataLimit)));
    queue.complete([done(first, 0), second]).unwrap();
    assert!(matches!(take(&mut queue), Ok(Taken::DataLimit)));
    drop(third);
    assert_eq!(request(&mut queue).writable_len(), 50_000);
}

/// The driver offers these buffers, one request each, in a new queue.
fn queue_with(budget: &Arc<DataBudget>, lens: &[u32]) -> (Driver, Queue) {
    let mut driver = Driver::new(8);
    let mut options = options(false);
    options.budget = Arc::clone(budget);
    let queue = Queue::start(driver.ring_for(8), options);
    for (head, &len) in (0..).zip(lens) {
        driver.descriptor(head, 0, len, WRITE, 0);
        driver.offer(head);
    }
    (driver, queue)
}

/// Such a request needs nothing that the budget limits.
#[test]
fn empty_requests_are_accepted_without_room() {
    let budget = budget(1000);
    let (_first, mut first) = queue_with(&budget, &[5000, 0]);
    let (_second, mut second) = queue_with(&budget, &[10]);
    let (_third, mut third) = queue_with(&budget, &[0, 10]);
    let _held = request(&mut first);
    assert!(matches!(take(&mut second), Ok(Taken::DataLimit)));
    assert_eq!(request(&mut first).writable_len(), 0);
    assert_eq!(request(&mut third).writable_len(), 0);
    assert!(matches!(take(&mut third), Ok(Taken::DataLimit)));
}

/// The queues get room in the order in which they came, and each one is woken.
#[test]
fn queues_wait_in_a_line() {
    let (budget, wakes) = counting_budget(100_000);
    let woken = || wakes.swap(0, Ordering::Relaxed);
    let (_a, mut a) = queue_with(&budget, &[60_000, 1000]);
    let (_b, mut b) = queue_with(&budget, &[50_000]);
    let (_c, mut c) = queue_with(&budget, &[40_000]);
    let held = request(&mut a);
    for queue in [&mut b, &mut c, &mut a] {
        assert!(matches!(take(queue), Ok(Taken::DataLimit)));
    }
    assert_eq!(woken(), 0);
    drop(held);
    assert_eq!(woken(), 1);
    // There is room for these, but it is not their turn.
    assert!(matches!(take(&mut a), Ok(Taken::DataLimit)));
    assert!(matches!(take(&mut c), Ok(Taken::DataLimit)));
    let _b = request(&mut b);
    assert_eq!(woken(), 1, "there is room for the next queue");
    assert!(matches!(take(&mut a), Ok(Taken::DataLimit)));
    let _c = request(&mut c);
    assert_eq!(woken(), 1);
    let _a = request(&mut a);
    assert_eq!(woken(), 0);
}

/// A queue that no longer wants its turn must not hold up the others (S-Q4, S-Q5).
#[test]
fn queues_leave_the_line() {
    type Leave = fn(&Driver, &mut Option<Queue>);
    let ways: [(&str, Leave); 4] = [
        ("stop", |_, queue| {
            assert_eq!(queue.as_mut().unwrap().stop(), 0);
        }),
        ("reset", |_, queue| drop(queue.take())),
        // The next two change the request that waits. The queue notices it only when
        // it has its turn, which the test makes possible.
        ("violation", |driver, queue| {
            driver.descriptor(0, u64::MAX, 2, WRITE, 0);
            take(queue.as_mut().unwrap()).unwrap_err();
        }),
        ("shorter", |driver, queue| {
            driver.descriptor(0, 0, 0, WRITE, 0);
            request(queue.as_mut().unwrap());
        }),
    ];
    for (name, leave) in ways {
        let changes = matches!(name, "violation" | "shorter");
        let (budget, wakes) = counting_budget(100_000);
        let (_holder, mut holder) = queue_with(&budget, &[20_000, 40_000]);
        let (driver, first) = queue_with(&budget, &[50_000]);
        let (_last, mut last) = queue_with(&budget, &[30_000]);
        let small = request(&mut holder);
        let large = request(&mut holder);
        let mut first = Some(first);
        assert!(matches!(
            take(first.as_mut().unwrap()),
            Ok(Taken::DataLimit)
        ));
        assert!(matches!(take(&mut last), Ok(Taken::DataLimit)));
        if changes {
            drop(small);
        }
        wakes.store(0, Ordering::Relaxed);
        leave(&driver, &mut first);
        assert_eq!(wakes.load(Ordering::Relaxed), 1, "{name}");
        assert_eq!(request(&mut last).writable_len(), 30_000, "{name}");
        drop(large);
    }
}

/// A request that became longer while it waited keeps its place and gets its turn.
#[test]
fn waiting_requests_can_become_longer_than_the_limit() {
    let (budget, wakes) = counting_budget(50_000);
    let (_holder, mut holder) = queue_with(&budget, &[20_000, 20_000]);
    let (driver, mut first) = queue_with(&budget, &[25_000]);
    let (_last, mut last) = queue_with(&budget, &[1]);
    let held = [request(&mut holder), request(&mut holder)];
    assert!(matches!(take(&mut first), Ok(Taken::DataLimit)));
    assert!(matches!(take(&mut last), Ok(Taken::DataLimit)));
    driver.descriptor(0, 0, 60_000, WRITE, 0);
    let [one, two] = held;
    drop(one);
    assert!(matches!(take(&mut first), Ok(Taken::DataLimit)));
    assert!(matches!(take(&mut last), Ok(Taken::DataLimit)));
    wakes.store(0, Ordering::Relaxed);
    drop(two);
    assert_eq!(wakes.load(Ordering::Relaxed), 1);
    assert_eq!(request(&mut first).writable_len(), 60_000);
}

/// Many small buffers need more memory in the VMM than they have data. That memory
/// counts as well (S-Q6).
#[test]
fn budget_limits_the_memory_of_the_vmm() {
    const LIMIT: u64 = 1 << 20;
    let mut driver = Driver::new(1024);
    let entries = 1023;
    driver.chain_in(0x8000, &vec![(0, 1, WRITE); entries]);
    let mut options = options(false);
    options.budget = budget(LIMIT);
    let mut queue = Queue::start(driver.ring_for(1024), options);
    for head in 0..1024 {
        driver.descriptor(head, 0x8000, entries as u32 * 16, INDIRECT, 0);
        driver.offer(head);
    }
    let mut held = Vec::new();
    let mut batch = Batch::new(u32::MAX);
    while let Taken::Request(request) = queue.take(&mut batch).unwrap() {
        held.push(request);
    }
    let needed = |request: &mut Request| {
        let segments = request.memory_of_segments_for_test();
        let ranges = request.kernel_writes(0, entries as u64, usize::MAX);
        segments + size_of_val(ranges.unwrap().ranges()) as u64
    };
    let sum: u64 = held.iter_mut().map(needed).sum();
    println!("{} requests need {sum} bytes", held.len());
    assert!(!held.is_empty());
    assert!(sum <= LIMIT, "{sum} bytes in {} requests", held.len());
}

/// Two queues share a budget. One always has a small request in progress, and the
/// other waits for a large one.
#[test]
fn large_requests_are_not_overtaken_forever() {
    let budget = budget(100_000);
    let (mut small_driver, mut small) = queue_with(&budget, &[10_000; 8]);
    let (_large_driver, mut large) = queue_with(&budget, &[95_000]);
    let mut held = VecDeque::from([request(&mut small)]);
    for round in 0..1000 {
        if let Taken::Request(request) = take(&mut large).unwrap() {
            assert_eq!(request.writable_len(), 95_000);
            println!("taken in round {round}");
            return;
        }
        // The next small request starts before the last one ends.
        if let Taken::Request(request) = take(&mut small).unwrap() {
            held.push_back(request);
        }
        if let Some(request) = held.pop_front() {
            let head = request.origin().head;
            small.complete([done(request, 0)]).unwrap();
            small_driver.offer(head);
        }
    }
    panic!("the large request never started");
}

/// A request that has to wait is not read again until there is room for it.
#[test]
fn waiting_requests_are_not_read_again() {
    let mut driver = Driver::new(8);
    let mut options = options(false);
    options.budget = budget(50_000);
    let mut queue = Queue::start(driver.ring_for(8), options);
    for head in 0..2 {
        driver.descriptor(head, 0, 40_000, WRITE, 0);
        driver.offer(head);
    }
    let first = request(&mut queue);
    assert!(matches!(take(&mut queue), Ok(Taken::DataLimit)));
    // This would be noticed when the request is read.
    driver.descriptor(1, u64::MAX, 40_000, WRITE, 0);
    assert!(matches!(take(&mut queue), Ok(Taken::DataLimit)));
    drop(first);
    assert!(take(&mut queue).is_err());
}

/// Offers a request for each of these descriptors. The length is one more than the number.
fn offer_numbered(driver: &mut Driver, heads: impl IntoIterator<Item = u16>) {
    for head in heads {
        driver.descriptor(head, 0, u32::from(head) + 1, 0, 0);
        driver.offer(head);
    }
}

/// Takes everything from a queue. Returns the requests with their lengths.
fn take_numbered(queue: &mut Queue) -> Vec<(u64, Request)> {
    let mut all = Vec::new();
    while let Taken::Request(request) = take(queue).unwrap() {
        all.push((request.readable_len(), request));
    }
    all
}

#[test]
fn requests_can_be_put_back_in_any_order() {
    for order in [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ] {
        let mut driver = Driver::new(4);
        let mut queue = driver.start_at(65_535, false);
        offer_numbered(&mut driver, 0..3);
        let requests = take_numbered(&mut queue);
        let mut requests: Vec<_> = requests.into_iter().map(Some).collect();
        assert_eq!(queue.stop(), 3);
        driver.memory.start_recording();
        for index in order {
            assert_eq!(queue.state(), None);
            let (_, request) = requests[index].take().unwrap();
            queue.put_back(request).unwrap();
        }
        assert_eq!(changed(&driver.memory), [], "accessed the ring");
        // Nothing else has ended, so the ring has all of them.
        let state = at(Position {
            next_available: 65_535,
            next_used: 65_535,
        });
        assert_eq!(queue.state(), Some(state));
        queue.resume();
        assert_eq!(queue.resume_notifications(), Ok(true));
        let again = take_numbered(&mut queue);
        assert!(again.iter().map(|(len, _)| *len).eq([1, 2, 3]));
    }
}

#[test]
fn a_foreign_request_is_not_put_back() {
    let mut driver = Driver::new(4);
    let mut queue = driver.start(false);
    offer_numbered(&mut driver, 0..2);
    let foreign = request(&mut driver.start(false));
    let own = request(&mut queue);
    assert_eq!(queue.put_back(foreign), Err(CompleteError::UnknownRequest));
    assert_eq!(queue.stop(), 1);
    queue.put_back(own).unwrap();
    assert_eq!(queue.state(), Some(at(Position::default())));
}

/// Newer requests have ended already, and others end while the device may not access the
/// ring. A restored queue continues in the same way as the old one.
#[test]
fn stopped_queue_keeps_requests() {
    let mut driver = Driver::new(8);
    let mut queue = driver.start_at(65_534, false);
    offer_numbered(&mut driver, 0..6);
    let mut requests = take_numbered(&mut queue);
    let mut remove = |number: u64| {
        let index = requests.iter().position(|(len, _)| *len == number + 1);
        requests.remove(index.unwrap()).1
    };
    queue.complete([done(remove(3), 0)]).unwrap();
    driver.memory.start_recording();
    queue.end_later(done(remove(4), 0)).unwrap();
    queue.put_back(remove(2)).unwrap();
    queue.put_back(remove(5)).unwrap();
    queue.end_later(done(remove(1), 0)).unwrap();
    assert_eq!(queue.stop(), 1);
    queue.put_back(remove(0)).unwrap();
    assert_eq!(changed(&driver.memory), [], "accessed the ring");
    let state = QueueState {
        position: Position {
            next_available: 3,
            next_used: 65_535,
        },
        put_back: vec![0, 2],
        ended: vec![(4, 0), (1, 0)],
    };
    assert_eq!(queue.state().as_ref(), Some(&state));
    drop(queue);

    let mut queue = Queue::restore(driver.ring_for(8), options(false), &state).unwrap();
    // This does not change the ring before the device may do that.
    assert_eq!(driver.used_index(), 65_535);
    queue.complete_ended().unwrap();
    assert!(queue.needs_interrupt());
    assert_eq!(driver.used_index(), 1);
    assert_eq!([65_535, 0].map(|index| driver.used_entry(index).0), [4, 1]);
    queue.complete_ended().unwrap();
    assert!(!queue.needs_interrupt());

    // The driver uses free descriptors again. Old requests come first.
    offer_numbered(&mut driver, [4, 1]);
    let mut requests = take_numbered(&mut queue);
    assert!(requests.iter().map(|(len, _)| *len).eq([1, 3, 6, 5, 2]));
    // Restored requests never go back to the ring, where others may be now.
    requests.truncate(2);
    assert_eq!(queue.stop(), 5);
    for (_, request) in requests {
        queue.put_back(request).unwrap();
    }
    assert_eq!(queue.stop(), 3);
    assert_eq!(queue.position.next_available, 6);
    assert_eq!(
        queue.put_back.iter().map(|p| p.head).collect::<Vec<_>>(),
        [0, 2]
    );
}

/// What the queue knew about a request that it put back does not count any more.
#[test]
fn requests_that_were_put_back_are_checked_again() {
    let mut driver = Driver::new(4);
    let mut queue = driver.start(false);
    offer_numbered(&mut driver, 0..2);
    let [first, second] = [request(&mut queue), request(&mut queue)];
    queue.complete([done(second, 0)]).unwrap();
    let put_back = |queue: &mut Queue, request| {
        queue.put_back(request).unwrap();
        assert_eq!(queue.stop(), 0);
        assert_eq!(queue.state().unwrap().put_back, [0]);
        queue.resume();
    };
    put_back(&mut queue, first);
    driver.descriptor(0, 0, 7, WRITE, 0);
    let again = request(&mut queue);
    assert_eq!((again.readable_len(), again.writable_len()), (0, 7));
    put_back(&mut queue, again);
    driver.descriptor(0, 1 << 40, 7, 0, 0);
    let error = Violation::NotRam {
        address: 1 << 40,
        len: 7,
    };
    assert_eq!(take(&mut queue).unwrap_err(), error);
}

/// The guest offers the descriptors of a request that it still waits for.
#[test]
fn descriptors_of_kept_requests_are_in_use() {
    for end in [false, true] {
        let mut driver = Driver::new(4);
        let mut queue = driver.start(false);
        offer_numbered(&mut driver, 0..2);
        let [first, second] = [request(&mut queue), request(&mut queue)];
        queue.complete([done(second, 0)]).unwrap();
        if end {
            queue.end_later(done(first, 0)).unwrap();
        } else {
            queue.put_back(first).unwrap();
        }
        assert_eq!(queue.stop(), 0);
        let state = queue.state().unwrap();
        offer_numbered(&mut driver, [0]);
        let restored = Queue::restore(driver.ring_for(4), options(false), &state).unwrap();
        queue.resume();
        for mut queue in [queue, restored] {
            let first = (!end).then(|| request(&mut queue));
            assert_eq!(take(&mut queue).unwrap_err(), Violation::HeadInUse(0));
            // The end of the first one does not touch the ring any more.
            if let Some(first) = first {
                let error = queue.complete([done(first, 0)]).unwrap_err();
                assert_eq!(error, CompleteError::Violation(Violation::HeadInUse(0)));
            } else {
                assert_eq!(queue.complete_ended(), Err(Violation::HeadInUse(0)));
            }
            assert_eq!(driver.used_index(), 1);
        }
    }
}

#[test]
fn lists_are_checked_on_restore() {
    let mut driver = Driver::new(4);
    let position = |open: u16| Position {
        next_available: 2,
        next_used: 2u16.wrapping_sub(open),
    };
    driver.set_available(2);
    let restore = |open, put_back: &[u16], ended: &[u16]| {
        let next_used = position(open).next_used;
        driver
            .memory
            .guest_store_u16(driver.ring.used + 2, next_used);
        let state = QueueState {
            position: position(open),
            put_back: put_back.to_vec(),
            ended: ended.iter().map(|&head| (head, 1)).collect(),
        };
        let queue = Queue::restore(driver.ring_for(4), options(false), &state);
        queue.map(|mut queue| {
            let _ = queue.stop();
            assert_eq!(queue.state(), Some(state));
        })
    };
    for (put_back, ended) in [
        (&[][..], &[][..]),
        (&[3], &[]),
        (&[], &[3]),
        (&[3, 1], &[0, 2]),
        (&[3, 1, 0, 2], &[]),
        (&[], &[3, 1, 0, 2]),
    ] {
        let count = (put_back.len() + ended.len()) as u16;
        assert_eq!(restore(count, put_back, ended), Ok(()));
        for wrong in [count.wrapping_sub(1), count + 1] {
            let error = Violation::Position(position(wrong));
            assert_eq!(restore(wrong, put_back, ended), Err(error));
        }
    }
    let too_many = [0, 1, 2, 3, 0];
    let error = Violation::Position(position(5));
    assert_eq!(restore(5, &too_many, &[]), Err(error));
    for head in [4, 65_535] {
        let error = Violation::DescriptorIndex(head);
        assert_eq!(restore(2, &[0, head], &[]), Err(error));
        assert_eq!(restore(2, &[0], &[head]), Err(error));
    }
    let error = Violation::HeadInUse(1);
    assert_eq!(restore(2, &[1, 1], &[]), Err(error));
    assert_eq!(restore(2, &[], &[1, 1]), Err(error));
    assert_eq!(restore(2, &[1], &[1]), Err(error));
}

#[test]
fn stopped_queue_takes_nothing() {
    for event_index in [false, true] {
        let mut driver = Driver::new(4);
        let mut queue = driver.start(event_index);
        driver.descriptor(0, 0, 1, 0, 0);
        assert_eq!(queue.resume_notifications(), Ok(false));
        assert_eq!(queue.stop(), 0);
        driver.offer(0);
        driver.memory.start_recording();
        assert!(matches!(take(&mut queue), Ok(Taken::Stopped)));
        queue.pause_notifications();
        assert_eq!(queue.resume_notifications(), Ok(false));
        assert_eq!(changed(&driver.memory), [], "wrote after the stop");
        queue.resume();
        request(&mut queue);
    }
}

#[test]
fn indexes_are_checked_on_restore() {
    let mut driver = Driver::new(8);
    for saved in [0, 3, 65_533] {
        let position = Position {
            next_available: saved,
            next_used: saved,
        };
        for (available, used, valid) in [
            (0, 0, true),
            (8, 0, true),
            (9, 0, false),
            (65_535, 0, false),
            (0, 8, true),
            (0, 65_528, true),
            (0, 9, false),
            (0, 65_527, false),
        ] {
            driver.set_available(saved.wrapping_add(available));
            let used = saved.wrapping_add(used);
            driver.memory.guest_store_u16(driver.ring.used + 2, used);
            let result = restore_and_use(driver.ring_for(8), options(true), &at(position));
            assert_eq!(result.is_ok(), valid, "{saved} {available} {used}");
        }
    }
    let position = Position {
        next_available: 1,
        next_used: 0,
    };
    driver.set_available(1);
    driver.memory.guest_store_u16(driver.ring.used + 2, 0);
    let error = Queue::restore(driver.ring_for(8), options(true), &at(position)).unwrap_err();
    assert_eq!(error, Violation::Position(position));
}

/// The guest does not allow access to RAM when the queue is created, and uses the RAM for
/// something else until then.
#[test]
fn a_new_queue_waits_for_access_to_ram() {
    for restore in [false, true] {
        for valid in [false, true] {
            let mut driver = Driver::new(4);
            let memory = Arc::clone(&driver.memory);
            driver.descriptor(0, 0, 1, 0, 0);
            memory.guest_store_u16(driver.ring.used, 0x5555);
            memory.guest_store_u16(driver.ring.used + 2, 100);
            memory.guest_store_u16(driver.ring.available + 2, 200);
            memory.start_recording();
            let mut queue = if restore {
                let state = QueueState {
                    position: Position {
                        next_available: 1,
                        next_used: 0,
                    },
                    put_back: vec![],
                    ended: vec![(3, 7)],
                };
                Queue::restore(driver.ring_for(4), options(false), &state).unwrap()
            } else {
                driver.start(false)
            };
            queue.allow_access(false);
            queue.pause_notifications();
            assert!(matches!(take(&mut queue), Ok(Taken::Stopped)));
            assert_eq!(queue.resume_notifications(), Ok(false));
            assert_eq!(queue.complete_ended(), Ok(()));
            assert!(!queue.needs_interrupt());
            assert_eq!(changed(&memory), [], "accessed the ring");
            assert_eq!(driver.used_flags(), 0x5555);

            queue.allow_access(true);
            if !valid {
                let error = if restore {
                    Violation::Position(queue.position)
                } else {
                    Violation::AvailableIndex {
                        index: 200,
                        next: 0,
                    }
                };
                assert_eq!(take(&mut queue).unwrap_err(), error);
                continue;
            }
            memory.guest_store_u16(driver.ring.used + 2, 0);
            driver.set_available(u16::from(restore));
            driver.offer(0);
            assert_eq!(queue.complete_ended(), Ok(()));
            assert_eq!(driver.used_index(), u16::from(restore));
            request(&mut queue);
            assert_eq!(driver.used_flags(), 0);
        }
    }
}

/// The queue is saved again, or reset, before the guest has allowed access to RAM. The checks
/// that were postponed stay with the saved state, and end with the queue.
#[test]
fn a_queue_without_access_to_ram_can_be_saved_and_reset() {
    let state = QueueState {
        position: Position {
            next_available: 2,
            next_used: 0,
        },
        put_back: vec![2],
        ended: vec![(3, 7)],
    };
    for (valid, reset) in [(true, false), (false, false), (false, true)] {
        let mut driver = Driver::new(4);
        let memory = Arc::clone(&driver.memory);
        driver.descriptor(2, 0, 1, 0, 0);
        memory.guest_store_u16(driver.ring.used, 0x5555);
        let used = if valid { 0 } else { 100 };
        memory.guest_store_u16(driver.ring.used + 2, used);
        driver.set_available(2);
        memory.start_recording();
        let restore = || Queue::restore(driver.ring_for(4), options(false), &state).unwrap();
        for _ in 0..3 {
            let mut queue = restore();
            queue.allow_access(false);
            // It continues in the same VM and stops once more.
            for _ in 0..2 {
                assert!(matches!(take(&mut queue), Ok(Taken::Stopped)));
                assert_eq!(queue.stop(), 0);
                assert_eq!(queue.state().as_ref(), Some(&state));
                queue.resume();
            }
        }
        let mut queue = restore();
        if reset {
            queue.allow_access(false);
            drop(queue);
            assert_eq!(changed(&memory), [], "accessed the ring");
            // The driver starts again with the same RAM.
            memory.guest_store_u16(driver.ring.used + 2, 0);
            driver.set_available(0);
            let mut queue = driver.start(false);
            assert!(matches!(take(&mut queue), Ok(Taken::Empty)));
            assert_eq!((driver.used_flags(), driver.used_index()), (0, 0));
            continue;
        }
        assert_eq!(changed(&memory), [], "accessed the ring");
        if valid {
            assert_eq!(queue.complete_ended(), Ok(()));
            assert_eq!((driver.used_flags(), driver.used_index()), (0, 1));
            request(&mut queue);
        } else {
            let error = Violation::Position(state.position);
            assert_eq!(queue.complete_ended(), Err(error));
            assert_eq!(driver.used_index(), 100);
        }
    }
}

/// A device ends a request at once when it stops, although it may not access RAM.
#[test]
fn results_without_access_to_ram_wait() {
    let mut driver = Driver::new(4);
    let mut queue = driver.start(false);
    offer_numbered(&mut driver, 0..3);
    let requests = take_numbered(&mut queue);
    let done = requests.into_iter().map(|(_, request)| done(request, 0));
    assert_eq!(queue.stop(), 3);
    queue.allow_access(false);
    driver.memory.start_recording();
    queue.complete(done).unwrap();
    assert!(!queue.needs_interrupt());
    assert_eq!(changed(&driver.memory), [], "accessed the ring");
    assert_eq!(queue.state().unwrap().ended, [(0, 0), (1, 0), (2, 0)]);
    // The descriptors are not free yet.
    assert_eq!(queue.position.next_used, 0);
    assert!(queue.in_use[..3].iter().all(|&in_use| in_use));
    queue.allow_access(true);
    queue.complete_ended().unwrap();
    assert!(queue.needs_interrupt());
    assert_eq!(driver.used_index(), 3);
}

/// The I/O of a request failed, and the kernel may have written to a part of it.
#[test]
fn a_request_that_is_given_up_records_its_changes() {
    let (first, second) = (DATA, DATA + 0x2000);
    let part = 4..5;
    for (written, pages) in [
        (Written::Unknown, &[first, second][..]),
        (Written::Ranges(std::slice::from_ref(&part)), &[second]),
        (Written::Ranges(&[]), &[]),
    ] {
        let mut driver = Driver::new(4);
        driver.chain(&[(first, 4, WRITE), (second, 4, WRITE)]);
        driver.offer(0);
        let mut queue = driver.start(false);
        let mut request = request(&mut queue);
        driver.memory.start_recording();
        assert_eq!(request.kernel_writes(0, 8, 8).unwrap().len(), 8);
        let request = request.give_up(written);
        assert_eq!(changed(&driver.memory), pages);
        assert_eq!(queue.stop(), 1);
        queue.put_back_later(request).unwrap();
        assert_eq!(queue.state(), Some(at(Position::default())));
    }
}

#[test]
fn requests_of_another_queue_are_not_returned() {
    let mut driver = Driver::new(4);
    let mut old = driver.start(false);
    for head in 0..2 {
        driver.descriptor(head, 0, 1, WRITE, 0);
        driver.offer(head);
    }
    let stale = done(request(&mut old), 1);
    // After a reset, the driver uses the same descriptors.
    let mut queue = driver.start(false);
    let own = [done(request(&mut queue), 0), done(request(&mut queue), 0)];
    let [first, second] = own;
    let result = queue.complete([stale, first, second]);
    assert_eq!(result, Err(CompleteError::UnknownRequest));
    assert_eq!(driver.used_index(), 2);
    assert_eq!(
        (driver.used_entry(0), driver.used_entry(1)),
        ((0, 0), (1, 0))
    );
}

// Notifications.

#[test]
fn flags_suppress_notifications() {
    let mut driver = Driver::new(4);
    let mut queue = driver.start(false);
    driver.descriptor(0, 0, 1, 0, 0);
    queue.pause_notifications();
    assert_eq!(driver.used_flags(), 1);
    driver.offer(0);
    assert_eq!(queue.resume_notifications(), Ok(true));
    assert_eq!(driver.used_flags(), 0);
    let request = request(&mut queue);
    assert_eq!(queue.resume_notifications(), Ok(false));
    assert_eq!(driver.available_event(), 0, "the field is not negotiated");

    assert!(!queue.needs_interrupt());
    queue.complete([done(request, 0)]).unwrap();
    assert!(queue.needs_interrupt());
    assert!(!queue.needs_interrupt());

    for (flags, expected) in [(1, false), (0, true), (0xfffe, true), (0xffff, false)] {
        driver.set_no_interrupt(flags);
        driver.offer(0);
        let request = self::request(&mut queue);
        queue.complete([done(request, 0)]).unwrap();
        assert_eq!(queue.needs_interrupt(), expected);
    }
}

#[test]
fn event_index_suppresses_notifications() {
    let mut driver = Driver::new(4);
    driver.set_no_interrupt(1);
    driver.memory.guest_store_u16(driver.ring.used, 1);
    let mut queue = driver.start_at(65_535, true);
    driver.descriptor(0, 0, 1, 0, 0);
    assert_eq!(queue.resume_notifications(), Ok(false));
    assert_eq!(driver.used_flags(), 0);
    assert_eq!(driver.available_event(), 65_535);
    driver.offer(0);
    queue.pause_notifications();
    assert_eq!(queue.resume_notifications(), Ok(true));
    let request = request(&mut queue);
    assert_eq!(queue.resume_notifications(), Ok(false));
    assert_eq!(driver.available_event(), 0);
    assert_eq!(driver.used_flags(), 0);

    driver.set_used_event(65_535);
    queue.complete([done(request, 0)]).unwrap();
    assert!(queue.needs_interrupt(), "the flags must be ignored");
}

/// An interrupt is needed exactly if the entry that the guest names is among the new
/// ones.
#[test]
fn interrupt_is_sent_for_the_wanted_entry() {
    let mut driver = Driver::new(8);
    for head in 0..8 {
        driver.descriptor(head, 0, 1, 0, 0);
    }
    for start in [0u16, 65_530, 65_535] {
        for count in 1..=8 {
            for event in -10i16..20 {
                let mut queue = driver.start_at(start, true);
                let completions: Vec<_> = (0..count)
                    .map(|head| {
                        driver.offer(head);
                        done(request(&mut queue), 0)
                    })
                    .collect();
                driver.set_used_event(start.wrapping_add_signed(event));
                // In several steps, but with one decision.
                for completion in completions {
                    queue.complete([completion]).unwrap();
                }
                let wanted = (0..count as i16).contains(&event);
                assert_eq!(queue.needs_interrupt(), wanted, "{start} {count} {event}");
            }
        }
    }
}

// Changed pages (S-Q8).

#[test]
fn writes_of_the_device_are_recorded() {
    let mut driver = Driver::new(1024);
    driver.ring.used = RINGS + 0x5ffc;
    let used = driver.ring.used;
    let mut queue = driver.start(true);
    // The first use of the ring changes it.
    queue.begin_access().unwrap();
    driver.chain(&[
        (0x3000, 0x1000, 0),
        (0x5fff, 2, WRITE),
        (0x9000, 0x3000, WRITE),
    ]);
    driver.offer(0);
    driver.memory.start_recording();

    let request = request(&mut queue);
    assert_eq!(changed(&driver.memory), [], "reading changes nothing");
    request.write(1, &[1; 2]).unwrap();
    assert_eq!(changed(&driver.memory), [0x6000, 0x9000]);
    let status = request.writable_len() - 1;
    request.write(status, &[0]).unwrap();
    assert_eq!(changed(&driver.memory), [0xb000]);

    // The index is in the first page, the entry in the next.
    queue.complete([done(request, 0)]).unwrap();
    let first = used & !0xfff;
    assert_eq!(changed(&driver.memory), [first, first + 0x1000]);
    // The number for suppressing notifications is after 1024 entries.
    let _ = queue.resume_notifications().unwrap();
    assert_eq!(changed(&driver.memory), [first + 0x3000]);

    let mut queue = driver.start_at(0, false);
    queue.begin_access().unwrap();
    assert_eq!(changed(&driver.memory), [first], "flags at the start");
    queue.pause_notifications();
    assert_eq!(changed(&driver.memory), [first]);
    let _ = queue.resume_notifications().unwrap();
    assert_eq!(changed(&driver.memory), [first]);
}

/// How a device ends a request, and which pages must be recorded then.
type End = (fn(Request), &'static [u64]);

/// Pages of a request whose buffers were given to the kernel.
#[test]
fn writes_of_the_kernel_are_recorded() {
    const WHOLE: &[u64] = &[0x2000, 0x3000, 0x4000];
    let ends: [End; 5] = [
        (|r| drop(r.finish(Written::Unknown, 0)), WHOLE),
        (|r| drop(r.finish(Written::Ranges(&[]), 0)), &[]),
        (
            |r| drop(r.finish(Written::Ranges(&[0..1, 0x1fff..0x2000]), 1)),
            &[0x2000, 0x3000],
        ),
        // A range outside is cut.
        (
            |r| {
                let ranges = [0x2800..u64::MAX, u64::MAX - 1..u64::MAX];
                drop(r.finish(Written::Ranges(&ranges), 0));
            },
            &[0x4000],
        ),
        (drop, WHOLE),
    ];
    for (end, expected) in ends {
        let mut driver = Driver::new(4);
        let mut queue = driver.start(false);
        driver.chain(&[(0x1000, 0x1000, 0), (0x2000, 0x3000, WRITE)]);
        driver.offer(0);
        let mut request = request(&mut queue);
        driver.memory.start_recording();
        // The device splits the request in two system calls.
        let _ = request.kernel_reads(0, 0x1000, 8).unwrap();
        let _ = request.kernel_writes(0x2000, 0x1000, 8).unwrap();
        let _ = request.kernel_writes(0, 0x1000, 8).unwrap();
        assert_eq!(changed(&driver.memory), [], "recorded too early");
        end(request);
        assert_eq!(changed(&driver.memory), expected);
    }
}

#[test]
#[cfg_attr(miri, ignore = "Miri has no memfd")]
fn kernel_reads_and_writes_requests() {
    use std::os::fd::{AsRawFd, FromRawFd};
    // SAFETY: the name is a valid C string.
    let fd = unsafe { libc::memfd_create(c"test".as_ptr(), libc::MFD_CLOEXEC) };
    assert!(fd >= 0);
    // SAFETY: `fd` was just created and has no other owner.
    let file = unsafe { std::fs::File::from_raw_fd(fd) };

    let mut driver = Driver::new(8);
    let mut queue = driver.start(false);
    let data: Vec<u8> = (0..0x3000u32).map(|i| (i % 253) as u8).collect();
    let source = BOUNDARY - 0x1234;
    driver.memory.guest_write(source, &data);
    driver.chain(&[(source, 0x800, 0), (source + 0x800, 0x2800, 0)]);
    let target = BOUNDARY + 0x5000;
    driver.descriptor(4, target + 0x1000, 0x2000, WRITE | NEXT, 5);
    driver.descriptor(5, target, 0x1000, WRITE, 0);
    driver.offer(0);
    driver.offer(4);
    let write = request(&mut queue);
    let mut read = request(&mut queue);
    driver.memory.start_recording();

    let buffers = write.kernel_reads(0, 0x3000, 2).unwrap();
    assert_eq!((buffers.ranges().len(), buffers.len()), (2, 0x1234));
    let buffers = write.kernel_reads(0, 0x3000, 8).unwrap();
    assert_eq!((buffers.ranges().len(), buffers.len()), (3, 0x3000));
    let (ranges, count) = (buffers.ranges().as_ptr(), buffers.ranges().len() as i32);
    // SAFETY: the kernel only reads the buffers, and `buffers` borrows the request.
    let written = unsafe { libc::pwritev(file.as_raw_fd(), ranges, count, 0) };
    assert_eq!(written, 0x3000);

    let buffers: KernelBuffers<'_> = read.kernel_writes(0, 0x3000, 8).unwrap();
    let (ranges, count) = (buffers.ranges().as_ptr(), buffers.ranges().len() as i32);
    // SAFETY: the buffers are writable, and `buffers` borrows the request.
    let len = unsafe { libc::preadv(file.as_raw_fd(), ranges, count, 0) };
    assert_eq!(len, 0x3000);
    let completion = read.finish(Written::Unknown, 0x3000);
    let pages = [0x1_5000, 0x1_6000, 0x1_7000];
    assert_eq!(changed(&driver.memory), pages);
    queue.complete([completion, done(write, 0)]).unwrap();

    let mut copy = vec![0; 0x3000];
    driver
        .memory
        .read(target + 0x1000, &mut copy[..0x2000])
        .unwrap();
    driver.memory.read(target, &mut copy[0x2000..]).unwrap();
    assert!(copy == data);
}
