//! Random requests to a disk, compared with a model that follows S-J2 and S-J3.
//!
//! In most steps, there is one request at a time. Then the status, the length, the content of the disk,
//! the RAM of the request, the record of changed pages, and the ranges for which the host was asked
//! must be as in the model. The device may ask for a range in several parts.
//!
//! In the others, many requests are there at once. The same is true for each of them, unless it
//! shares a place in the RAM or on the disk with another one, which then can come first or later.
//! Sometimes the guest also changes the requests while the device reads them. Then the device may do
//! what the old or the new bytes say, but must not go beyond the disk and the buffers.
//!
//! The host is a fake one ([`FakeHost`]), which also panics if the disk uses it in a wrong way. The
//! model has its own list of the kinds, the statuses and the limits below.

use std::collections::BTreeSet;
use std::ops::Range;

use super::*;
use crate::input_tests::{Case, Length, Paths, Test, run};
use crate::virtio::tests::input::{
    Buffers, Part, Places, Ram, Ring, SMALL_PLACE, change_parts, cut, find_overlaps, overlap, part,
    write_chain,
};

const CAPACITY: u64 = SECTORS * 512;
/// What the device offers.
const MAX_QUEUE: u64 = 256;
/// 64 MiB in sectors.
const MAX_RANGE: u32 = 0x2_0000;
const MAX_DISCARD_RANGES: u64 = 16;
const KINDS: [u32; 6] = [READ, WRITE, FLUSH, GET_ID, DISCARD, WRITE_ZEROES];

const EVENT_INDEX_FEATURE: u64 = 1 << 29;
const INDIRECT_FEATURE: u64 = 1 << 28;

/// How often each of them has to happen in 100 cases. That is about a third of what happens.
const PATHS: [(&str, u64); 31] = [
    ("requests that were compared exactly", 900),
    ("READ succeeds", 120),
    ("WRITE succeeds", 90),
    ("FLUSH succeeds", 70),
    ("GET_ID succeeds", 70),
    ("DISCARD succeeds", 20),
    ("WRITE_ZEROES succeeds", 50),
    ("READ fails", 30),
    ("WRITE fails", 20),
    ("DISCARD fails", 50),
    ("WRITE_ZEROES fails", 10),
    ("an unknown kind is unsupported", 100),
    ("a flag is unsupported", 2),
    ("a change of a read-only disk fails", 40),
    ("the header is too short", 25),
    ("more than 4 GiB", 3),
    ("the chain is refused", 90),
    ("the index of the available ring is refused", 15),
    ("no place for the status", 15),
    ("a request uses the ring as a buffer", 6),
    ("the host does only a part at a time", 15),
    ("the host cannot use the memory directly", 150),
    ("an indirect table", 150),
    ("the other device works after a failure", 30),
    ("many requests at once", 200),
    ("one of many requests was compared exactly", 400),
    ("all of many requests end", 100),
    ("the device stops with many requests", 15),
    ("a request is offered twice", 20),
    ("requests that change while the device reads them", 50),
    ("a change of a request in progress", 5000),
];

struct Properties {
    read_only: bool,
    discard: bool,
    block: u64,
    id: String,
    /// The host can make a range zero, and discard one.
    can_zero: bool,
}

/// What the host is asked to do with a range.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Work {
    Read,
    Write,
    Zero { unmap: bool },
    Discard,
}

type Calls = Vec<(Work, Range<u64>)>;

fn works(calls: &[Call]) -> Calls {
    let works = calls.iter().filter_map(|call| {
        let (work, start, len) = match *call {
            Call::Read(start, len) => (Work::Read, start, len),
            Call::Write(start, len) => (Work::Write, start, len),
            Call::Zero(start, len, unmap) => (Work::Zero { unmap }, start, len),
            Call::Discard(start, len) => (Work::Discard, start, len),
            Call::Flush => return None,
        };
        Some((work, start..start + len))
    });
    works.collect()
}

/// The same ranges without overlaps, each as long as possible.
fn join(mut calls: Calls) -> Calls {
    calls.retain(|(_, range)| !range.is_empty());
    calls.sort_by_key(|(work, range)| (*work, range.start));
    let mut joined: Calls = Vec::new();
    for (work, range) in calls {
        match joined.last_mut() {
            Some((last, before)) if *last == work && range.start <= before.end => {
                before.end = before.end.max(range.end);
            }
            _ => joined.push((work, range)),
        }
    }
    joined
}

/// Each call must be a part of something that a request wants.
#[track_caller]
fn check_parts(calls: &Calls, wanted: &Calls) {
    for (work, range) in calls {
        let fits = wanted
            .iter()
            .any(|(w, all)| w == work && all.start <= range.start && range.end <= all.end);
        assert!(fits, "{work:?} {range:x?} is not a part of {wanted:x?}");
    }
}

/// What the device has to answer.
struct Answer {
    /// Any of these. There can be two reasons to refuse a request, and the specification does not
    /// say which one comes first.
    statuses: Vec<u8>,
    /// What the device writes before the status after a success.
    data: Vec<u8>,
    /// What changes on the disk after a success.
    change: Option<(u64, Vec<u8>)>,
    /// What the host has to be asked for. After a failure, it may also be only a part.
    calls: Calls,
    /// The name in [`PATHS`], if it is a special one.
    path: Option<&'static str>,
}

impl Answer {
    fn refuse(statuses: &[u8], path: impl Into<Option<&'static str>>) -> Self {
        Self {
            statuses: statuses.to_vec(),
            data: Vec::new(),
            change: None,
            calls: Vec::new(),
            path: path.into(),
        }
    }

    fn success() -> Self {
        Self::refuse(&[OK], None)
    }
}

/// What the device can write for a request, in any order with others.
fn places_to_write(buffers: &Buffers, answer: &Answer) -> Vec<(u64, u64)> {
    let status = part(&buffers.writable, buffers.writable_len() - 1, 1);
    let data = part(&buffers.writable, 0, answer.data.len() as u64);
    data.chain(status).collect()
}

/// The disk as it has to be.
struct Model {
    properties: Properties,
    content: Vec<u8>,
}

impl Model {
    /// The bytes that a request means, if it may (S-J2).
    fn extent(&self, sector: u64, len: u64) -> Option<Range<u64>> {
        let start = u128::from(sector) * 512;
        let end = start + u128::from(len);
        let block = u128::from(self.properties.block);
        let fits = end <= CAPACITY.into() && start.is_multiple_of(block);
        (fits && len.is_multiple_of(self.properties.block)).then_some(start as u64..end as u64)
    }

    /// `None` if the device must stop.
    fn answer(&self, ram: &Ram, request: &Buffers) -> Option<Answer> {
        // The last byte is the status.
        let space = request.writable_len().checked_sub(1)?;
        let readable = request.readable_len();
        if readable + request.writable_len() > u32::MAX.into() {
            return Some(Answer::refuse(&[IO_ERROR], "more than 4 GiB"));
        }
        let Some(data_len) = readable.checked_sub(16) else {
            return Some(Answer::refuse(&[IO_ERROR], "the header is too short"));
        };
        let header = request.read(ram, 0, 16);
        let kind = u32::from_le_bytes(header[..4].try_into().unwrap());
        let sector = u64::from_le_bytes(header[8..].try_into().unwrap());
        let Properties {
            read_only,
            discard,
            ref id,
            can_zero,
            ..
        } = self.properties;
        let invalid = || Some(Answer::refuse(&[IO_ERROR], None));
        let content = |range: &Range<u64>| &self.content[range.start as usize..range.end as usize];
        match kind {
            READ => {
                let Some(extent) = self.extent(sector, space) else {
                    return invalid();
                };
                Some(Answer {
                    data: content(&extent).to_vec(),
                    calls: vec![(Work::Read, extent)],
                    ..Answer::success()
                })
            }
            WRITE if read_only => {
                let path = "a change of a read-only disk fails";
                Some(Answer::refuse(&[IO_ERROR], path))
            }
            WRITE => {
                let Some(extent) = self.extent(sector, data_len) else {
                    return invalid();
                };
                Some(Answer {
                    change: Some((extent.start, request.read(ram, 16, data_len))),
                    calls: vec![(Work::Write, extent)],
                    ..Answer::success()
                })
            }
            FLUSH => Some(Answer::success()),
            GET_ID => {
                let mut data = id.as_bytes().to_vec();
                data.resize(20, 0);
                data.truncate(space.min(20) as usize);
                Some(Answer {
                    data,
                    ..Answer::success()
                })
            }
            DISCARD | WRITE_ZEROES => {
                let (most, flags) = match kind {
                    DISCARD => (MAX_DISCARD_RANGES, 0),
                    _ => (1, 1),
                };
                // The device does not offer them then.
                if kind == DISCARD && !discard && !read_only {
                    return Some(Answer::refuse(&[UNSUPPORTED], None));
                }
                if read_only {
                    let statuses = [IO_ERROR, UNSUPPORTED];
                    let path = "a change of a read-only disk fails";
                    return Some(Answer::refuse(&statuses, path));
                }
                // Another reason to refuse a request can be in one of the first ranges.
                let len = (data_len / 16).min(most + 1) * 16;
                let data = request.read(ram, 16, len);
                if !data_len.is_multiple_of(16) || data_len / 16 > most {
                    let is_unknown = |range: &[u8]| {
                        let found = u32::from_le_bytes(range[12..].try_into().unwrap());
                        found & !flags != 0
                    };
                    let statuses = match data.chunks(16).any(is_unknown) {
                        true => &[IO_ERROR, UNSUPPORTED][..],
                        false => &[IO_ERROR],
                    };
                    return Some(Answer::refuse(statuses, None));
                }
                let mut unmap = false;
                let (mut extents, mut statuses) = (Vec::new(), Vec::new());
                for range in data.chunks(16) {
                    let sector = u64::from_le_bytes(range[..8].try_into().unwrap());
                    let count = u32::from_le_bytes(range[8..12].try_into().unwrap());
                    let found = u32::from_le_bytes(range[12..].try_into().unwrap());
                    if found & !flags != 0 {
                        statuses.push(UNSUPPORTED);
                    }
                    // Without DISCARD, the guest must not be able to give up space.
                    unmap = found & 1 != 0 && discard;
                    match self.extent(sector, u64::from(count) * 512) {
                        Some(extent) if count <= MAX_RANGE => extents.push(extent),
                        _ => statuses.push(IO_ERROR),
                    }
                }
                if !statuses.is_empty() {
                    let has_flag = statuses.contains(&UNSUPPORTED);
                    let path = has_flag.then_some("a flag is unsupported");
                    return Some(Answer::refuse(&statuses, path));
                }
                // The host refuses a length of 0.
                extents.retain(|extent| !extent.is_empty());
                if kind == DISCARD {
                    let status = match can_zero || extents.is_empty() {
                        true => OK,
                        false => UNSUPPORTED,
                    };
                    return Some(Answer {
                        statuses: vec![status],
                        calls: extents.into_iter().map(|e| (Work::Discard, e)).collect(),
                        ..Answer::success()
                    });
                }
                let first = extents.first().cloned();
                let change = first.map(|e| (e.start, vec![0; (e.end - e.start) as usize]));
                // If the host cannot do that, the device writes zeros.
                let zero = Work::Zero { unmap };
                let works = [Some(zero), (!can_zero).then_some(Work::Write)];
                let works = works.into_iter().flatten();
                let calls = works.flat_map(|work| extents.iter().map(move |e| (work, e.clone())));
                Some(Answer {
                    change,
                    calls: calls.collect(),
                    ..Answer::success()
                })
            }
            _ => {
                let path = "an unknown kind is unsupported";
                Some(Answer::refuse(&[UNSUPPORTED], path))
            }
        }
    }
}

/// The device says how many bytes it has written from the start without a gap. After a failure, it may
/// say less. `last` is the place of the status.
#[track_caller]
fn check_len(len: u32, answer: &Answer, status: u8, last: u64) {
    let written = if status == OK {
        answer.data.len() as u64
    } else {
        0
    };
    let without_gap = written + u64::from(written == last);
    let len = u64::from(len);
    assert!(len <= without_gap, "{len} of {without_gap} bytes");
    assert!(status != OK || len == without_gap, "{len} of {without_gap}");
}

/// What a change of several requests does to the disk.
struct Change<'a> {
    owner: usize,
    place: Range<usize>,
    data: &'a [u8],
}

fn name(kind: u32) -> Option<&'static str> {
    Some(match kind {
        READ => "READ",
        WRITE => "WRITE",
        FLUSH => "FLUSH",
        GET_ID => "GET_ID",
        DISCARD => "DISCARD",
        WRITE_ZEROES => "WRITE_ZEROES",
        _ => return None,
    })
}

/// A sector at a border, or where a request overflows.
fn border(random: &mut Random) -> u64 {
    let near = random.pick(&[0, SECTORS, 1 << 55, 1 << 32, 1 << 63, 0]);
    near.wrapping_add(random.within(0..19)).wrapping_sub(9)
}

/// Writes the buffers of a request that is nearly right. Returns them, and says what it is.
fn request(
    random: &mut Random,
    ram: &mut Ram,
    places: &mut Places,
    block: u64,
    mistakes: &mut u64,
) -> (Vec<Part>, String) {
    let [has_other_kind, has_other_sector, has_other_len] =
        [3; 3].map(|n| wants_mistake(random, mistakes, n));
    let mut kind = random.pick(&[
        READ,
        READ,
        WRITE,
        WRITE,
        FLUSH,
        GET_ID,
        DISCARD,
        WRITE_ZEROES,
    ]);
    if has_other_kind {
        kind = match random.within(0..3) {
            0 => random.next() as u32,
            1 => random.pick(&KINDS) | 1 << random.within(0..32),
            _ => random.within(0..16) as u32,
        };
    }
    let blocks = CAPACITY / block;
    let first = random.within(0..blocks);
    let mut count = random.within(0..blocks - first + 1);
    if !random.one_in(20) {
        count = count.min(random.pick(&[0, 1, 1, 2, 4, 8, 16]));
    }
    let mut sector = first * block / 512;
    if has_other_sector {
        sector = border(random);
    }

    let mut data = Vec::new();
    let mut len = count * block;
    let is_write = matches!(kind, WRITE | DISCARD | WRITE_ZEROES);
    match kind {
        DISCARD | WRITE_ZEROES => {
            let most = if kind == DISCARD { 16 } else { 1 };
            let mut ranges = match random.within(0..4) {
                0 => random.within(0..most + 1),
                _ => 1,
            };
            if has_other_len && random.one_in(2) {
                ranges = most + 1;
            }
            for i in 0..ranges {
                let (mut count, mut flags) = ((count * block / 512) as u32, 0);
                if kind == WRITE_ZEROES {
                    flags = random.within(0..2) as u32;
                }
                let mut sector = sector;
                if i > 0 {
                    sector = random.within(0..blocks) * block / 512;
                    count = count.min((SECTORS - sector) as u32);
                }
                if has_other_len && (i + 1 == ranges || random.one_in(4)) {
                    match random.within(0..5) {
                        0 => count = random.pick(&[1, MAX_RANGE, MAX_RANGE + 1, u32::MAX]),
                        1 | 2 => flags ^= 1 << random.within(0..32),
                        _ => sector = border(random),
                    }
                }
                data.extend(sector.to_le_bytes());
                data.extend(count.to_le_bytes());
                data.extend(flags.to_le_bytes());
            }
            if has_other_len && random.one_in(4) {
                data.extend([0; 7]);
            }
        }
        GET_ID => len = random.pick(&[0, 1, 19, 20, 20, 20, 21, 512]),
        FLUSH => len = 0,
        _ => {
            if has_other_len {
                len = match random.within(0..4) {
                    0 => len + 1,
                    1 => len.saturating_sub(1),
                    2 => len + 512,
                    _ => CAPACITY - sector.saturating_mul(512).min(CAPACITY) + block,
                };
            }
            if kind == WRITE {
                let first = random.next();
                data = (0..len)
                    .map(|i| (first >> (i % 57)) as u8 ^ (i / 64) as u8)
                    .collect();
            }
        }
    }

    let mut header = kind.to_le_bytes().to_vec();
    // The priority, which nobody has to understand.
    header.extend((random.next() as u32 * u32::from(random.one_in(4))).to_le_bytes());
    header.extend(sector.to_le_bytes());
    if wants_mistake(random, mistakes, 8) {
        header.truncate(random.pick(&[0, 1, 8, 15]));
        data.clear();
    }
    let mut parts = Vec::new();
    // Sometimes more pieces than a queue has descriptors.
    let most = random.pick(&[1, 1, 2, 3, 6, 40]);
    let write = false;
    if random.one_in(6) && is_write {
        header.extend(&data);
        data.clear();
    }
    let address = places.small(random, header.len() as u64);
    ram.write(address, &header);
    places.headers.push((address, header.len() as u64));
    let len_of_header = header.len() as u32;
    let whole = Part {
        address,
        len: len_of_header,
        write,
    };
    let pieces = random.pick(&[1, 1, 1, 2, 3]);
    cut(random, whole, pieces, &mut parts);
    if is_write {
        if !data.is_empty() {
            let address = places.large(random, data.len() as u64);
            ram.write(address, &data);
            if kind != WRITE {
                places.headers.push((address, data.len() as u64));
            }
            let whole = Part {
                address,
                len: data.len() as u32,
                write,
            };
            cut(random, whole, most, &mut parts);
        }
        len = 0;
    }
    // The status, with the data before it or alone.
    let write = true;
    let is_together = random.one_in(4);
    let in_len = len + u64::from(is_together);
    if in_len > 0 {
        let address = places.large(random, in_len);
        let whole = Part {
            address,
            len: in_len as u32,
            write,
        };
        cut(random, whole, most, &mut parts);
    }
    if !is_together {
        let address = places.large(random, 1);
        parts.push(Part {
            address,
            len: 1,
            write,
        });
    }
    let name = name(kind).map_or_else(|| format!("kind {kind:#x}"), str::to_string);
    (
        parts,
        format!("{name} sector {sector:#x}, {len} bytes to write"),
    )
}

/// Whether to use one of the mistakes here.
fn wants_mistake(random: &mut Random, mistakes: &mut u64, once_in: u64) -> bool {
    let wants = *mistakes > 0 && random.one_in(once_in);
    *mistakes -= u64::from(wants);
    wants
}

/// The driver and everything that it can see.
struct Guest<'a> {
    case: &'a Case,
    paths: &'a Paths,
    device: Device<'a>,
    /// The entropy device next to the disk.
    other: Device<'a>,
    host: &'a FakeHost,
    model: Model,
    ram: Ram,
    ring: Ring,
    places: Places,
    knows_flush: bool,
    knows_events: bool,
    direct: bool,
}

const RUNS: u8 = ACKNOWLEDGE | DRIVER | FEATURES_OK | DRIVER_OK;

impl Guest<'_> {
    /// Resets the device and starts it again, perhaps in another way.
    fn start(&mut self, random: &mut Random) {
        self.device.reset();
        let optional = [FLUSH_FEATURE, EVENT_INDEX_FEATURE, INDIRECT_FEATURE];
        let wanted = optional.map(|feature| feature * u64::from(!random.one_in(3)));
        let features: u64 = wanted.iter().sum();
        let size = 1 << random.within(0..9);
        self.case
            .note(|| format!("starts with {size} descriptors, features {features:#x}"));
        self.ram.forget_rings();
        self.ring = Ring::new(
            &self.device.start_with(VERSION_1 | features, size),
            &mut self.ram,
        );
        self.knows_flush = features & FLUSH_FEATURE != 0;
        self.knows_events = features & EVENT_INDEX_FEATURE != 0;
        self.device.messages();
    }

    /// Writes a request and returns its head. `None` if the queue is full.
    fn write_request(&mut self, random: &mut Random, with_good_chain: bool) -> Option<u16> {
        // Every second request is good.
        let mut mistakes = random.pick(&[0, 0, 0, 1, 1, 2]);
        let block = self.model.properties.block;
        let (ram, ring) = (&mut self.ram, &self.ring);
        let (mut parts, text) = request(random, ram, &mut self.places, block, &mut mistakes);
        if with_good_chain {
            mistakes = 0;
        }
        let mut in_descriptors = 0;
        let mut changes = Vec::new();
        for _ in 0..mistakes {
            if random.one_in(3) {
                in_descriptors += 1;
            } else {
                changes.push(change_parts(random, ring, &mut parts));
            }
        }
        self.case.note(|| {
            let few = &parts[..parts.len().min(6)];
            let count = parts.len();
            format!("{text}, changes {changes:?}, {count} buffers: {few:x?}")
        });
        if parts.is_empty() {
            return None;
        }
        let places = &mut self.places;
        write_chain(random, self.case, ram, ring, places, &parts, in_descriptors)
    }

    fn needs_reset(&self) -> bool {
        self.device.status() & NEEDS_RESET != 0
    }

    /// Waits without a limit. The end of the case would be too late then.
    fn wait(&self, mut is_done: impl FnMut() -> bool) {
        for turn in 0.. {
            if is_done() {
                return;
            }
            match turn {
                0..50 => std::thread::yield_now(),
                _ => std::thread::sleep(Duration::from_micros(20)),
            }
        }
    }

    /// The device has stopped because of the driver. It tells so, has done nothing, and works again
    /// after a reset.
    fn expect_failure(&mut self, random: &mut Random) {
        let used = || self.ring.used_index(&self.ram);
        self.wait(|| self.needs_reset() || used() != self.ring.next_used);
        assert_eq!(
            used(),
            self.ring.next_used,
            "the device has accepted the request"
        );
        assert_eq!(self.device.status(), RUNS | NEEDS_RESET);
        // An interrupt for the configuration.
        self.wait(|| self.device.messages().contains(&0x40));
        assert_eq!(self.ring.used_index(&self.ram), self.ring.next_used);
        assert_eq!(self.host.calls(), []);
        self.ring.check(&self.ram);
        self.use_other(random);
        self.start(random);
    }

    fn use_other(&mut self, random: &mut Random) {
        if random.one_in(4) {
            self.other.enable_pci();
            self.other.reset();
            let mut queue = self.other.start();
            self.other.read_random(&mut queue);
            self.other.reset();
            self.ram.refresh(queue.ram, QUEUE_RAM);
            self.paths.count("the other device works after a failure");
        }
    }

    /// One request, and nothing else meanwhile.
    fn one(&mut self, random: &mut Random) {
        self.places.free = (0..self.ring.size).collect();
        let Some(head) = self.write_request(random, false) else {
            return;
        };
        let head = match random.within(0..100) {
            0 => self.ring.size,
            1 => random.next() as u16,
            _ => head,
        };
        let wants_interrupts = !random.one_in(4);
        self.ring
            .set_available_flags(&mut self.ram, u16::from(!wants_interrupts));
        self.ring.offer(&mut self.ram, head);
        if random.one_in(50) {
            let most = u64::from(self.ring.size) + 1;
            let ahead = match random.one_in(2) {
                true => most,
                false => most + random.within(0..0x1_0000 - most),
            };
            self.case.note(|| format!("the index is {ahead} ahead"));
            let index = self.ring.next_used.wrapping_add(ahead as u16);
            self.ring.publish_index(&mut self.ram, index);
            self.device.notify(0);
            self.paths
                .count("the index of the available ring is refused");
            return self.expect_failure(random);
        }
        self.host.calls();
        self.ram.forget_changes();

        let buffers = self.ring.parse(&self.ram, head, MAX_QUEUE);
        if let Some(buffers) = &buffers
            && (self.ring.overlaps(&buffers.writable) || self.ring.overlaps(&buffers.readable))
        {
            return self.use_ring(random);
        }
        let answer = buffers.as_ref().map(|b| self.model.answer(&self.ram, b));
        self.ring.publish(&mut self.ram);
        self.device.notify(0);
        let (Some(buffers), Some(answer)) = (buffers, answer) else {
            self.paths.count("the chain is refused");
            return self.expect_failure(random);
        };
        let Some(answer) = answer else {
            self.paths.count("no place for the status");
            return self.expect_failure(random);
        };

        let expected = self.ring.next_used.wrapping_add(1);
        self.wait(|| self.ring.used_index(&self.ram) != self.ring.next_used || self.needs_reset());
        assert_eq!(self.device.status(), RUNS, "the device has stopped");
        assert_eq!(self.ring.used_index(&self.ram), expected);
        let (used, len) = self.ring.used_entry(&self.ram, self.ring.next_used);
        assert_eq!(used, head.into());
        let mut status = [0];
        let last = buffers.writable_len() - 1;
        let (place, _) = part(&buffers.writable, last, 1).next().unwrap();
        self.ram.memory().read(place, &mut status).unwrap();
        let [status] = status;
        let header = buffers.read(&self.ram, 0, buffers.readable_len().min(4));
        self.case.note(|| format!("status {status}, {len} bytes"));
        assert!(
            answer.statuses.contains(&status),
            "{status} of {:?}",
            answer.statuses
        );

        // What the host had to do.
        let calls = works(&self.host.calls());
        check_parts(&calls, &answer.calls);
        if status == OK {
            assert_eq!(join(calls), join(answer.calls.clone()));
            buffers.expect(&mut self.ram, 0, &answer.data);
            if let Some((start, data)) = &answer.change {
                self.model.content[*start as usize..][..data.len()].copy_from_slice(data);
            }
        }
        buffers.expect(&mut self.ram, last, &[status]);
        check_len(len, &answer, status, last);
        self.ring.expect_used(&mut self.ram, used, len);
        self.check(&buffers);
        self.ram.check_changes(&[]);

        let content = self.host.content();
        assert!(
            content == self.model.content,
            "the content of the disk is wrong"
        );
        let kind: Result<[u8; 4], _> = header.try_into();
        let kind = kind.map(u32::from_le_bytes).ok().and_then(name);
        let is_flush = kind == Some("FLUSH") && answer.path.is_none();
        let read_only = self.model.properties.read_only;
        if status == OK && (is_flush || answer.change.is_some() && !self.knows_flush) && !read_only
        {
            assert!(self.host.durable() == self.model.content, "not durable");
        }

        if wants_interrupts && !self.knows_events {
            self.wait(|| self.device.messages().contains(&0x41));
        }
        self.count(&answer, kind, status);
        if buffers.readable.iter().chain(&buffers.writable).count() > usize::from(self.ring.size) {
            self.paths.count("an indirect table");
        }
    }

    fn count(&self, answer: &Answer, kind: Option<&str>, status: u8) {
        self.paths.count("requests that were compared exactly");
        if let Some(path) = answer.path {
            self.paths.count(path);
        } else if let Some(kind) = kind
            && (status == OK || kind != "FLUSH")
        {
            let result = if status == OK { "succeeds" } else { "fails" };
            self.paths.count(&format!("{kind} {result}"));
        }
        let long = answer.calls.iter().any(|(_, c)| c.end - c.start > 8192);
        if long && self.host.lock().longest < 8192 {
            self.paths.count("the host does only a part at a time");
        }
        if !self.direct && !answer.calls.is_empty() {
            self.paths.count("the host cannot use the memory directly");
        }
    }

    /// Checks the RAM that the last request could change.
    fn check(&mut self, buffers: &Buffers) {
        if self.case.is_only_one() {
            return self.ram.check_all();
        }
        self.ring.check(&self.ram);
        let all = buffers.writable.iter().chain(&buffers.readable);
        for &(address, len) in all.filter(|(_, len)| *len <= 2 * CAPACITY) {
            self.ram.check(address, len);
        }
    }

    /// The request can change what the device reads next, or read what the device changes at any time.
    /// So nobody can say what follows, but the device must be usable after a reset.
    fn use_ring(&mut self, random: &mut Random) {
        self.ring.publish(&mut self.ram);
        self.device.notify(0);
        let end = Instant::now() + Duration::from_millis(2);
        self.wait(|| {
            self.ring.used_index(&self.ram) != self.ring.next_used
                || self.needs_reset()
                || Instant::now() > end
        });
        self.paths.count("a request uses the ring as a buffer");
        self.accept_everything(random);
    }

    fn accept_everything(&mut self, random: &mut Random) {
        self.device.reset();
        self.check_limits();
        self.accept_content();
        self.ram.refresh_all();
        self.start(random);
    }

    /// Nobody knows what the device was asked for. But it was never beyond the end of the disk, or a
    /// change of a disk for reading.
    fn check_limits(&self) {
        let read_only = self.model.properties.read_only;
        for (work, range) in works(&self.host.calls()) {
            assert!(range.end <= CAPACITY, "{work:?} {range:x?} is too far");
            assert!(work == Work::Read || !read_only, "{work:?} {range:x?}");
        }
    }

    /// The disk can have changed anywhere, if it may at all.
    fn accept_content(&mut self) {
        let content = self.host.content();
        if self.model.properties.read_only {
            assert!(content == self.model.content, "the disk has changed");
        }
        self.model.content = content;
    }

    /// Many requests at once.
    fn many(&mut self, random: &mut Random) {
        self.places.free = (0..self.ring.size).collect();
        self.places.headers.clear();
        self.places.tables.clear();
        let first = self.ring.next_available;
        let most = u64::from(self.ring.size).min(random.pick(&[2, 8, 40]));
        // Whether the device still has the first one when it finds the second one is not certain.
        let offers_twice = random.one_in(8);
        // One bad chain is enough to stop the device.
        let with_good_chains = !random.one_in(3);
        while u64::from(self.ring.next_available.wrapping_sub(first)) < most {
            let Some(head) = self.write_request(random, with_good_chains) else {
                break;
            };
            self.ring.offer(&mut self.ram, head);
            let count = self.ring.next_available.wrapping_sub(first);
            if offers_twice && u64::from(count) < most && random.one_in(4) {
                self.ring.offer(&mut self.ram, head);
            }
        }
        let count = self.ring.next_available.wrapping_sub(first);
        if count == 0 {
            return;
        }
        // As the device finds them if nothing changes meanwhile.
        let requests: Vec<_> = (0..count)
            .map(|i| {
                let head = self.ring.available_entry(&self.ram, first.wrapping_add(i));
                let buffers = self.ring.parse(&self.ram, head, MAX_QUEUE);
                let answer = buffers
                    .as_ref()
                    .and_then(|b| self.model.answer(&self.ram, b));
                (head, buffers, answer)
            })
            .collect();
        // The guest can change only what the requests mean, or also where their buffers are.
        let scribbles = random.one_in(3);
        let only_headers = random.one_in(2);
        // What the device can write for each request. If the guest changes what it means, that is any
        // of its buffers.
        let mut written = Vec::new();
        for (owner, (_, buffers, answer)) in requests.iter().enumerate() {
            let (Some(buffers), Some(answer)) = (buffers, answer) else {
                continue;
            };
            let places = match scribbles {
                true => buffers.writable.clone(),
                false => places_to_write(buffers, answer),
            };
            written.extend(places.into_iter().map(|(at, len)| (at, len, owner)));
        }
        let places: Vec<_> = written.iter().map(|&(at, len, _)| (at, len)).collect();
        // One can change what another one reads or means.
        let read = requests
            .iter()
            .filter_map(|(_, buffers, _)| buffers.as_ref());
        let read: Vec<_> = read.flat_map(|b| b.readable.iter().copied()).collect();
        let changes_requests = self.ring.overlaps(&read)
            || self.ring.overlaps(&places)
            || places
                .iter()
                .any(|&to| overlap(to, SMALL_PLACE) || read.iter().any(|&from| overlap(to, from)));
        self.host.calls();
        self.ram.forget_changes();
        self.ring.publish(&mut self.ram);
        self.device.notify(0);
        let end = first.wrapping_add(count);
        if scribbles {
            self.scribble(random, end, only_headers);
            self.paths
                .count("requests that change while the device reads them");
        }
        if offers_twice {
            self.paths.count("a request is offered twice");
        }
        self.paths.count("many requests at once");
        let is_certain = !changes_requests && !offers_twice && (!scribbles || only_headers);
        let limit = Instant::now() + Duration::from_millis(2);
        self.wait(|| {
            self.ring.used_index(&self.ram) == end
                || self.needs_reset()
                || !is_certain && Instant::now() > limit
        });
        if !is_certain {
            return self.accept_everything(random);
        }

        let has_stopped = self.needs_reset();
        let must_stop = requests.iter().any(|(.., answer)| answer.is_none());
        assert_eq!(has_stopped, must_stop);
        if has_stopped {
            // No more I/O from then on.
            self.device.reset();
            self.paths.count("the device stops with many requests");
        } else {
            self.paths.count("all of many requests end");
        }
        // What it means for the other ones is not known, so accept what is there.
        let shares_ram = find_overlaps(written.iter().copied());
        self.ram.refresh_places(&places);
        let used = self.ring.used_index(&self.ram).wrapping_sub(first);
        assert!(used <= count, "{used} of {count}");
        let mut left: Vec<_> = (0..requests.len()).collect();
        let mut done = Vec::new();
        for i in 0..used {
            let (head, len) = self.ring.used_entry(&self.ram, first.wrapping_add(i));
            let is_it = |&index: &usize| u32::from(requests[index].0) == head;
            let found = left.iter().position(is_it);
            let index = left.swap_remove(found.expect("only what was offered is returned"));
            self.ring.expect_used(&mut self.ram, head, len);
            done.push((index, len));
        }
        if scribbles {
            self.check_changed_requests(&requests, &done, &shares_ram);
        } else {
            self.check_requests(&requests, &done, &shares_ram);
        }
        self.ring.check(&self.ram);
        for (_, buffers, _) in &requests {
            self.check(buffers.as_ref().unwrap_or(&Buffers::default()));
        }
        self.ram.check_changes(&places);
        if has_stopped {
            self.start(random);
        } else {
            self.device.messages();
        }
    }

    /// Nobody has changed the requests, so the only question is what they do to each other.
    /// `done` has their indices and lengths.
    fn check_requests(
        &mut self,
        requests: &[Request],
        done: &[(usize, u32)],
        shares_ram: &BTreeSet<usize>,
    ) {
        let answers = || {
            (0..)
                .zip(requests)
                .filter_map(|(i, r)| Some((i, r.2.as_ref()?)))
        };
        let changes: Vec<_> = answers()
            .filter_map(|(owner, answer)| {
                let (start, data) = answer.change.as_ref()?;
                let start = *start as usize;
                Some(Change {
                    owner,
                    place: start..start + data.len(),
                    data,
                })
            })
            .collect();
        let has_rival = |owner: usize, place: &Range<usize>| {
            let others = changes.iter().filter(|change| change.owner != owner);
            let mut places = others.map(|change| &change.place);
            places.any(|other| other.start < place.end && place.start < other.end)
        };

        let calls = works(&self.host.calls());
        let wanted = answers().flat_map(|(_, answer)| answer.calls.iter().cloned());
        check_parts(&calls, &wanted.collect());
        let calls = join(calls);
        for &(index, len) in done {
            let (_, Some(buffers), Some(answer)) = &requests[index] else {
                panic!("the device has done a request that it must refuse");
            };
            if shares_ram.contains(&index) {
                continue;
            }
            let (status, last) = self.status(buffers);
            assert!(answer.statuses.contains(&status), "{status:?}");
            buffers.expect(&mut self.ram, last, &[status]);
            check_len(len, answer, status, last);
            if status != OK {
                continue;
            }
            check_parts(&join(answer.calls.clone()), &calls);
            let extent = answer.calls.first();
            let extent = extent.map_or(0..0, |(_, e)| e.start as usize..e.end as usize);
            if !answer.data.is_empty() && has_rival(index, &extent) {
                continue;
            }
            buffers.expect(&mut self.ram, 0, &answer.data);
            self.paths
                .count("one of many requests was compared exactly");
        }

        let (content, durable) = (self.host.content(), self.host.durable());
        let mut expected = self.model.content.clone();
        for Change { owner, place, data } in &changes {
            let is = &content[place.clone()];
            if has_rival(*owner, place) {
                expected[place.clone()].copy_from_slice(is);
            } else if done.iter().any(|(index, _)| index == owner) {
                expected[place.clone()].copy_from_slice(data);
                let is_durable = durable[place.clone()] == **data;
                assert!(self.knows_flush || is_durable, "not durable");
            } else {
                // The device has stopped before or after it, or in the middle.
                for (at, (&is, &new)) in place.clone().zip(is.iter().zip(*data)) {
                    if is == new {
                        expected[at] = new;
                    }
                }
            }
        }
        assert!(content == expected, "the content of the disk is wrong");
        self.model.content = content;
    }

    /// The guest has changed what the requests mean. Each one still has a status, and the device has
    /// not written anything that is longer than its buffers.
    fn check_changed_requests(
        &mut self,
        requests: &[Request],
        done: &[(usize, u32)],
        shares_ram: &BTreeSet<usize>,
    ) {
        for &(index, len) in done {
            let (_, Some(buffers), Some(_)) = &requests[index] else {
                panic!("the device has done a request that it must refuse");
            };
            assert!(u64::from(len) <= buffers.writable_len(), "{len}");
            if !shares_ram.contains(&index) {
                let (status, _) = self.status(buffers);
                assert!([OK, IO_ERROR, UNSUPPORTED].contains(&status), "{status}");
            }
        }
        self.check_limits();
        self.accept_content();
    }

    /// The status of a request, and its place among the bytes to write.
    fn status(&self, buffers: &Buffers) -> (u8, u64) {
        let last = buffers.writable_len() - 1;
        let (place, _) = part(&buffers.writable, last, 1).next().unwrap();
        let mut status = [0];
        self.ram.memory().read(place, &mut status).unwrap();
        (status[0], last)
    }

    /// Changes what the device reads at this moment, two bytes at a time, until it has reached `end`.
    /// Often the old bytes come back at once. So whoever reads them twice finds something else.
    fn scribble(&mut self, random: &mut Random, end: u16, only_headers: bool) {
        for turn in 0..3000 {
            if self.ring.used_index(&self.ram) == end || turn % 32 == 0 && self.needs_reset() {
                break;
            }
            let (address, value) = match random.within(0..3) {
                // The length, the flags or the next one of a descriptor in the ring.
                0 if !only_headers => {
                    let index = random.within(0..self.ring.size.into());
                    let field = random.pick(&[8, 10, 12, 14]);
                    (
                        self.ring.descriptors() + index * 16 + field,
                        random.within(0..0x1000),
                    )
                }
                1 if !only_headers && !self.places.tables.is_empty() => {
                    let (table, len) = random.pick(&self.places.tables);
                    (table + random.within(0..len / 2) * 2, random.next())
                }
                _ => {
                    let (header, len) = random.pick(&self.places.headers);
                    let odd = header % 2;
                    let (header, len) = (header + odd, len.saturating_sub(odd));
                    if len < 2 {
                        continue;
                    }
                    let value = match random.within(0..4) {
                        0 => u64::from(u16::MAX),
                        1 => random.next(),
                        _ => random.within(0..20),
                    };
                    // The kind, the sector, or the ranges after them.
                    let place = match random.within(0..4) {
                        0 => random.within(0..len / 2),
                        1 => 0,
                        _ => random.within(4..8),
                    };
                    (header + place.min(len / 2 - 1) * 2, value)
                }
            };
            let old = u16::from_le_bytes(self.ram.bytes(address));
            self.ram.change(address, value as u16);
            self.paths.count("a change of a request in progress");
            if !random.one_in(4) {
                for _ in 0..random.within(0..40) {
                    std::hint::spin_loop();
                }
                self.ram.change(address, old);
            }
        }
    }
}

/// The head, the buffers and the answer.
type Request = (u16, Option<Buffers>, Option<Answer>);

fn run_case(case: &Case, paths: &Paths) {
    let random = &mut case.random();
    let block = random.pick(&[512, 512, 512, 4096]);
    let read_only = random.one_in(5);
    let options = DiskOptions {
        read_only,
        logical_block: block,
        discard: !read_only && random.one_in(2),
        id: "abcdefghijklmnopqrst"[..random.within(0..21) as usize].into(),
        ..options()
    };
    let alignment = Alignment {
        memory: random.pick(&[4, 512, 4096]),
        offset: random.pick(&[512, block]),
    };
    let host = FakeHost::new(alignment);
    let can_zero = !random.one_in(4);
    {
        let mut medium = host.lock();
        medium.can_zero = can_zero;
        medium.longest = random.pick(&[usize::MAX, usize::MAX, 4096, 5000, 8191]);
    }
    let disk = host.disk(options.clone());
    case.note(|| format!("{options:?}, {alignment:?}, can zero: {can_zero}"));
    let for_device = disk.clone();
    let build_disk: Build = Box::new(move |host| {
        for_device.connect(|description, create| VirtioPci::new(host, description, create))
    });
    let (description, create) = rng();
    let build_rng: Build = Box::new(move |host| VirtioPci::new(host, &description, create));
    let (machine, devices) = Machine::build([build_disk, build_rng]);
    let mut ram = Ram::new(&machine.memory);
    let device = machine.first();
    let first = device.start_with(VERSION_1, 1);
    let ring = Ring::new(&first, &mut ram);
    let mut guest = Guest {
        case,
        paths,
        device,
        other: machine.device(SLOT + 1),
        host: &host,
        model: Model {
            properties: Properties {
                read_only,
                discard: options.discard,
                block: block.into(),
                id: options.id,
                can_zero,
            },
            content: host.content(),
        },
        ram,
        ring,
        places: Places::new(),
        knows_flush: false,
        knows_events: false,
        direct: alignment.memory == 4,
    };
    guest.start(random);
    for (step, mut random) in case.steps(40) {
        case.note(|| format!("step {step}"));
        match random.within(0..10) {
            0 | 1 => guest.many(&mut random),
            _ => guest.one(&mut random),
        }
    }
    // Everything has ended, and a good driver finds a good disk.
    guest.device.reset();
    guest.ram.check_all();
    drop(guest);
    let mut driver = Driver::new(machine.first(), FLUSH_FEATURE);
    driver.receive(0, READ, 0, 4096);
    assert_eq!(driver.result(), (OK, 4097));
    assert_eq!(driver.content(0, 4096), host.content()[..4096]);
    drop(devices);
    machine.end();
}

fn test(name: &'static str, length: Length) {
    let test = Test {
        module: module_path!(),
        name,
        length,
        max_mib: 1 << 10,
    };
    let paths = Paths::new(&PATHS);
    run(&test, &paths, || (), |(), case| run_case(case, &paths));
}

#[test]
#[cfg_attr(miri, ignore = "needs other processes")]
fn random_requests_do_what_the_specification_says() {
    test(
        "random_requests_do_what_the_specification_says",
        Length::Short(300),
    );
}

#[test]
#[ignore = "takes minutes"]
fn random_requests_do_what_the_specification_says_long() {
    test(
        "random_requests_do_what_the_specification_says_long",
        Length::Long(150),
    );
}
