//! Random frames, buffers and commands for a network interface, compared with a model that follows
//! S-N1 to S-N5.
//!
//! The device thread does nothing here. The test does its work instead, so that the order is always
//! the same. The tap is a fake one ([`FakeTap`]). In some steps, another vCPU changes the headers and
//! the commands at the same time. Then the tap may get what the old or the new bytes say, but nothing
//! that the device has to refuse.
//!
//! Where a buffer of one queue is a part of another queue or of another buffer, nobody can say what
//! follows. Then the test only checks that the device works again after a reset.

use super::control::{offloads, set_offloads};
use super::*;
use crate::input_tests::{Case, Length, Paths, Test, run};
use crate::virtio::tests::input::{
    Buffers, Part, Places, Ram, Ring, SMALL_PLACE, change_parts, cut, overlap, write_chain,
};

const GUEST_TSO6: u64 = 1 << 8;
const HOST_TSO6: u64 = 1 << 12;
const CONTROL_OFFLOADS: u64 = 1 << 2;
const GUEST_ANNOUNCE: u64 = 1 << 21;
const EVENT_INDEX_FEATURE: u64 = 1 << 29;
const INDIRECT_FEATURE: u64 = 1 << 28;

const NEEDS_CHECKSUM: u8 = 1;
const CHECKSUM_IS_VALID: u8 = 2;

/// An Ethernet header, and one with a VLAN tag.
const MIN_FRAME: usize = 14;
const LINK_HEADER: usize = 18;
/// The longest packet with its Ethernet header.
const MAX_FRAME: usize = 65535 + LINK_HEADER;
/// Of a frame from the guest (D-39).
const MAX_SEGMENTS: usize = 2048;

/// What the device offers.
const MAX_QUEUES: [u16; 3] = [256, 256, 64];
/// The device accepts a longer buffer for frames only if it has no other one (S-Q6), so it can drop
/// frames that would fit.
const LONG_BUFFER: u64 = 1 << 18;
/// The device can refuse a command with more bytes than this, with those for the result.
const LONG_COMMAND: u64 = 1 << 16;

/// How often each of them has to happen in 100 cases.
const PATHS: [(&str, u64); 24] = [
    ("the device starts", 100),
    ("a frame is sent", 300),
    ("a large frame is sent", 30),
    ("a frame of the guest is dropped", 200),
    ("a frame waits for room in the tap", 20),
    ("a frame is dropped because the tap has an error", 10),
    ("a frame is dropped because there is no link", 10),
    ("a frame is received", 200),
    ("a frame is received in several buffers", 30),
    ("a large frame is received", 10),
    ("a frame for the guest is wrong", 50),
    ("a frame does not fit into the buffers", 10),
    ("a frame waits for more buffers", 20),
    ("a command succeeds", 30),
    ("a command changes the offloads", 10),
    ("a command fails", 50),
    ("the device stops because of a transmit queue", 20),
    ("the device stops because of a receive queue", 15),
    ("the device stops because of a control queue", 10),
    ("buffers overlap", 50),
    ("everything was compared exactly", 2000),
    ("the record of changes was compared exactly", 300),
    ("a change of a request in progress", 2000),
    ("a request was sent while it changed", 50),
];

/// What a header means, or what has to arrive on the other side.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Header {
    /// Where the checksum starts, and its place from there.
    checksum: Option<(u16, u16)>,
    /// The kind and the length of the segments.
    segments: Option<(u8, u16)>,
    is_valid: bool,
}

fn field(header: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([header[at], header[at + 1]])
}

impl Header {
    /// What the receiver finds in a header that the device has written.
    fn read(header: &[u8]) -> Self {
        assert_eq!(header[0] & !(NEEDS_CHECKSUM | CHECKSUM_IS_VALID), 0);
        let checksum = header[0] & NEEDS_CHECKSUM != 0;
        Self {
            checksum: checksum.then(|| (field(header, 6), field(header, 8))),
            segments: (header[1] != 0).then(|| (header[1], field(header, 4))),
            is_valid: header[0] & CHECKSUM_IS_VALID != 0,
        }
    }

    /// Checks the header of a frame whose length is `len` without it. `None` if the device has to
    /// drop the frame (S-N2).
    fn check(header: &[u8], len: usize, allowed: Offloads) -> Option<Self> {
        if !(MIN_FRAME..=MAX_FRAME).contains(&len) {
            return None;
        }
        let mut result = Self::default();
        if header[0] & NEEDS_CHECKSUM != 0 {
            let (start, offset) = (field(header, 6), field(header, 8));
            let end = u64::from(start) + u64::from(offset) + 2;
            if !allowed.checksum || end > len as u64 {
                return None;
            }
            result.checksum = Some((start, offset));
        }
        match header[1] {
            0 => {}
            kind => {
                let size = field(header, 4);
                let is_allowed = kind == 1 && allowed.tcp4 || kind == 4 && allowed.tcp6;
                if !is_allowed || result.checksum.is_none() || size == 0 || size == 0xffff {
                    return None;
                }
                result.segments = Some((kind, size));
            }
        }
        Some(result)
    }

    /// The same for a frame of the guest, whose segments have a limit.
    fn check_sent(header: &[u8], len: usize, allowed: Offloads) -> Option<Self> {
        let result = Self::check(header, len, allowed)?;
        let count = result
            .segments
            .map_or(1, |(_, size)| len.div_ceil(size.into()));
        (count <= MAX_SEGMENTS).then_some(result)
    }

    /// The same for a frame for the guest.
    fn check_received(frame: &[u8], allowed: Offloads) -> Option<Self> {
        let len = frame.len().checked_sub(HEADER)?;
        let mut result = Self::check(frame, len, allowed)?;
        result.is_valid = allowed.checksum && frame[0] & CHECKSUM_IS_VALID != 0;
        let fits = len <= usize::from(MTU) + LINK_HEADER || result.segments.is_some();
        fits.then_some(result)
    }
}

/// A chain that the driver has offered.
struct Offered {
    head: u16,
    /// The descriptors in the ring, which the driver can use again afterwards.
    numbers: Vec<u16>,
    /// `None` if the device must refuse it and stop.
    buffers: Option<Buffers>,
    /// The device may have seen it.
    is_known: bool,
}

/// What the device has to do with a queue now.
#[derive(Default)]
struct Expected {
    /// The lengths for the next chains.
    used: Vec<u32>,
    /// The device has to stop after them.
    must_stop: bool,
    /// The device can stop also before, because it may already look at a later chain.
    may_stop: bool,
}

struct Queue {
    ring: Ring,
    free: Vec<u16>,
    offered: VecDeque<Offered>,
}

struct Guest<'a> {
    case: &'a Case,
    paths: &'a Paths,
    device: Device<'a>,
    nic: &'a Nic,
    tap: &'a FakeTap,
    limit: &'a OffloadLimit,
    ram: Ram,
    queues: Vec<Queue>,
    places: Places,
    features: u64,
    /// What the frames for the guest may leave to it.
    received_offloads: u64,
    /// Whether the device has dropped a frame for the guest since it last had no buffers.
    has_dropped: bool,
    has_link: bool,
    /// Frames that the network has sent, and that the device has not returned yet.
    pending: VecDeque<Vec<u8>>,
    /// One queue has a place that another one uses.
    is_uncertain: bool,
    /// The next check finds frames in the statistics that the guest never had.
    drops_old_frames: bool,
    statistics: [u64; 4],
}

const RUNS: u8 = ACKNOWLEDGE | DRIVER | FEATURES_OK | DRIVER_OK;

impl<'a> Guest<'a> {
    fn settle(&self) {
        // The number of changes in a second is not what this is about.
        self.limit.clear_for_test();
        self.device.machine.functions[0].run_for_test();
    }

    /// A reset waits for a command in progress, with the help of the device thread. That does nothing
    /// here, so the command ends before.
    fn reset(&self) {
        let io = self.device.machine.functions[0].io_for_test();
        while io.io_count_for_test() > 0 {
            std::thread::yield_now();
        }
        self.device.reset();
    }

    fn needs_reset(&self) -> bool {
        self.device.status() & NEEDS_RESET != 0
    }

    /// Resets the device, and starts it with other features and queues.
    fn start(&mut self, random: &mut Random) {
        self.device.enable_pci();
        self.reset();
        // Another thread can have finished a command until now.
        if let Some(queue) = self.queues.get(usize::from(CONTROL)) {
            queue.ring.refresh_used(&mut self.ram);
            for offered in &queue.offered {
                for &(address, len) in offered.buffers.iter().flat_map(|b| &b.writable) {
                    self.ram.refresh(address, len);
                }
            }
        }
        // Nobody reads this one.
        self.tap.network().incoming.push_back(frame(100, 99));
        {
            let mut network = self.tap.network();
            (network.room, network.refuses) = (usize::MAX, None);
            network.outgoing.clear();
        }
        let mut features = 0;
        let mut choose = |feature, needed: u64, often| {
            if features & needed == needed && !random.one_in(often) {
                features |= feature;
            }
        };
        choose(HOST_CHECKSUM, 0, 4);
        choose(HOST_TSO4, HOST_CHECKSUM, 4);
        choose(HOST_TSO6, HOST_CHECKSUM, 4);
        choose(GUEST_CHECKSUM, 0, 4);
        choose(GUEST_TSO4, GUEST_CHECKSUM, 4);
        choose(GUEST_TSO6, GUEST_CHECKSUM, 4);
        choose(MERGEABLE, 0, 3);
        choose(CONTROL_QUEUE, 0, 8);
        choose(CONTROL_OFFLOADS, CONTROL_QUEUE, 4);
        choose(GUEST_ANNOUNCE, CONTROL_QUEUE, 2);
        choose(EVENT_INDEX_FEATURE, 0, 2);
        choose(INDIRECT_FEATURE, 0, 3);
        self.features = features;
        self.received_offloads = features & (GUEST_CHECKSUM | GUEST_TSO4 | GUEST_TSO6);
        self.has_dropped = false;

        let device = self.device;
        device.enable_msix();
        device.write16(common::CONFIG_VECTOR, 0);
        device.negotiate(VERSION_1 | features);
        self.ram.forget_rings();
        let count = if features & CONTROL_QUEUE != 0 { 3 } else { 2 };
        let sizes: Vec<_> = (0..count)
            .map(|i| MAX_QUEUES[i] >> random.pick(&[0, 1, 2, 3, 4, 6]).min(5))
            .collect();
        self.case
            .note(|| format!("starts with {sizes:?} descriptors, features {features:#x}"));
        self.queues = (0..)
            .zip(&sizes)
            .map(|(index, &size)| Queue {
                ring: Ring::new(&device.enable_queue(index, size), &mut self.ram),
                free: (0..size).collect(),
                offered: VecDeque::new(),
            })
            .collect();
        let reads = self.tap.network().reads;
        device.set_status(RUNS);
        // Until the tap has the offloads, and the old frames are gone.
        self.nic.set_link(true);
        while self.tap.network().reads == reads {
            self.settle();
            std::thread::yield_now();
        }
        self.pending.clear();
        self.nic.set_link(self.has_link);
        self.settle();
        assert_eq!(device.status(), RUNS);
        self.is_uncertain = false;
        self.count_from_now();
        self.paths.count("the device starts");
    }

    fn count_from_now(&mut self) {
        let now = self.nic.statistics();
        self.statistics = [
            now.sent,
            now.dropped_sent,
            now.received,
            now.dropped_received,
        ];
    }

    /// Offers a chain with these buffers, after some mistakes. `false` if there is no place.
    fn offer(
        &mut self,
        random: &mut Random,
        index: u16,
        mut parts: Vec<Part>,
        text: impl FnOnce() -> String,
    ) -> bool {
        let mistakes = random.pick(&[0, 0, 0, 0, 0, 0, 1, 2]);
        let queue = &mut self.queues[usize::from(index)];
        let mut in_descriptors = 0;
        let mut changes = Vec::new();
        for _ in 0..mistakes {
            if random.one_in(2) {
                in_descriptors += 1;
            } else {
                changes.push(change_parts(random, &queue.ring, &mut parts));
            }
        }
        if parts.is_empty() {
            return false;
        }
        self.case.note(|| {
            let few = &parts[..parts.len().min(6)];
            let (text, count) = (text(), parts.len());
            format!("queue {index}: {text}, changes {changes:?}, {count} buffers: {few:x?}")
        });
        let before = queue.free.clone();
        self.places.free = std::mem::take(&mut queue.free);
        let (case, ram, places) = (self.case, &mut self.ram, &mut self.places);
        let head = write_chain(
            random,
            case,
            ram,
            &queue.ring,
            places,
            &parts,
            in_descriptors,
        );
        queue.free = std::mem::take(&mut self.places.free);
        let Some(mut head) = head else {
            return false;
        };
        let numbers = before
            .iter()
            .filter(|n| !queue.free.contains(n))
            .copied()
            .collect();
        if random.one_in(200) {
            head = random.pick(&[queue.ring.size, u16::MAX, head ^ 1]);
            // Another head can be in use, or not.
            self.is_uncertain |= head < queue.ring.size;
        }
        queue.ring.offer(&mut self.ram, head);
        queue.offered.push_back(Offered {
            head,
            numbers,
            buffers: None,
            is_known: false,
        });
        true
    }

    /// Finds the buffers of all chains. A chain with a mistake can have descriptors that the driver
    /// has changed since.
    fn look_at_chains(&mut self) {
        let mut all = Vec::new();
        for (index, queue) in self.queues.iter_mut().enumerate() {
            for offered in &mut queue.offered {
                let max_data = MAX_QUEUES[index].into();
                let buffers = queue.ring.parse(&self.ram, offered.head, max_data);
                // The device may have looked at it already.
                self.is_uncertain |= offered.is_known && offered.buffers != buffers;
                if let Some(buffers) = &buffers {
                    let len = buffers.readable_len() + buffers.writable_len();
                    let is_long = len > LONG_BUFFER;
                    self.is_uncertain |= index == usize::from(RECEIVE) && is_long;
                    let parts = [(&buffers.readable, false), (&buffers.writable, true)];
                    for (parts, write) in parts {
                        let parts = parts.iter().filter(|(_, len)| *len > 0);
                        all.extend(parts.map(|&(a, len)| (a, a + len, write, offered.is_known)));
                    }
                }
                offered.buffers = buffers;
                offered.is_known = true;
            }
        }
        let is_special = |&(start, end, ..): &(u64, u64, bool, bool)| {
            let part = (start, end - start);
            overlap(part, SMALL_PLACE) || self.queues.iter().any(|q| q.ring.overlaps(&[part]))
        };
        self.is_uncertain |= all.iter().any(is_special);
        // Two parts at one place are only fine if both are new, and only for reading.
        all.sort_unstable();
        let [mut end_of_all, mut end_of_bad] = [0; 2];
        for (start, end, write, is_known) in all {
            let is_bad = write || is_known;
            self.is_uncertain |= start < end_of_bad || is_bad && start < end_of_all;
            end_of_all = end_of_all.max(end);
            if is_bad {
                end_of_bad = end_of_bad.max(end);
            }
        }
    }

    /// The driver sends some frames.
    fn transmit(&mut self, random: &mut Random) {
        {
            let mut network = self.tap.network();
            network.room = random.pick(&[usize::MAX, usize::MAX, usize::MAX, 0, 1, 2]);
            let refuses = random.one_in(8);
            network.refuses =
                refuses.then(|| random.pick(&[libc::EIO, libc::EINVAL, libc::ENOMEM]));
        }
        for _ in 0..random.within(0..6) {
            let mut content = random_frame(random);
            if random.one_in(30) {
                content.truncate(random.pick(&[0, 1, 11, 12]));
            }
            let len = content.len() as u32;
            let whole = Part {
                address: self.places.large(random, len.into()),
                len,
                write: false,
            };
            self.ram.write(whole.address, &content);
            let mut parts = Vec::new();
            let pieces = random.pick(&[1, 2, 2, 5, 40]);
            cut(random, whole, pieces, &mut parts);
            let header = content[..content.len().min(HEADER)].to_vec();
            let text = || format!("a frame with {len} bytes, header {header:x?}");
            if !self.offer(random, TRANSMIT, parts, text) {
                break;
            }
        }
        self.publish(TRANSMIT);
        self.check(random);
    }

    fn publish(&mut self, index: u16) {
        self.queues[usize::from(index)].ring.publish(&mut self.ram);
    }

    /// The driver offers buffers for frames.
    fn add_buffers(&mut self, random: &mut Random) {
        let kind = random.within(0..4);
        let in_many_pieces = random.one_in(10);
        for _ in 0..random.within(1..30) {
            let len = match kind {
                // What Linux uses.
                0 => 1526,
                1 => random.pick(&[12, 13, 64, 1526, 1530, 1531]),
                _ if in_many_pieces => random.pick(&[500, 1000, 28_000]),
                2 => random.within(12..4096),
                _ => random.pick(&[65_565, 65_562, 65_566, 1526]),
            };
            let len = if random.one_in(300) {
                random.within(0..12)
            } else {
                len
            };
            let whole = Part {
                address: self.places.large(random, len),
                len: len as u32,
                write: true,
            };
            let mut parts = Vec::new();
            if in_many_pieces {
                // With gaps, because the device puts neighbours together.
                let count = random.within(200..250);
                let len = len.div_ceil(2 * count);
                parts.extend((0..count).map(|i| Part {
                    address: whole.address + 2 * i * len,
                    len: len as u32,
                    write: true,
                }));
            } else {
                let pieces = random.pick(&[1, 1, 2, 5]);
                cut(random, whole, pieces, &mut parts);
            }
            if !self.offer(random, RECEIVE, parts, || {
                format!("a place for {len} bytes")
            }) {
                break;
            }
            if kind == 3 && random.one_in(3) {
                break;
            }
        }
        self.publish(RECEIVE);
        self.check(random);
    }

    /// The driver sends frames and a command, and changes them while the device reads them.
    fn race(&mut self, random: &mut Random) {
        if !self.has_link || self.queues.iter().any(|queue| !queue.offered.is_empty()) {
            return;
        }
        // The earlier ones can be from a driver with other features.
        self.tap.network().offloads.clear();
        let mut headers = Vec::new();
        for _ in 0..random.within(1..12) {
            let content = random_frame(random);
            let len = content.len() as u32;
            let address = self.places.large(random, len.into()).next_multiple_of(2);
            self.ram.write(address, &content);
            headers.push((address, HEADER as u64));
            let whole = Part {
                address,
                len,
                write: false,
            };
            if !self.offer_good(random, TRANSMIT, vec![whole]) {
                break;
            }
        }
        self.publish(TRANSMIT);
        if self.queues.len() > usize::from(CONTROL) {
            let known = self.features & (GUEST_CHECKSUM | GUEST_TSO4 | GUEST_TSO6);
            let command = set_offloads(random.next() & known);
            let [address, result] = [16, 1].map(|len| {
                let place = self.places.large(random, len + 1);
                place.next_multiple_of(2)
            });
            self.ram.write(address, &command);
            headers.push((address, command.len() as u64));
            let parts = [(address, command.len() as u32, false), (result, 1, true)];
            let parts = parts.map(|(address, len, write)| Part {
                address,
                len,
                write,
            });
            self.offer_good(random, CONTROL, parts.into());
            self.publish(CONTROL);
        }
        let ends: Vec<_> = self.queues.iter().map(|q| q.ring.next_available).collect();
        let is_done = |ram: &Ram| {
            let receives = usize::from(RECEIVE);
            let mut queues = self.queues.iter().zip(&ends).enumerate();
            queues.all(|(i, (q, end))| i == receives || q.ring.used_index(ram) == *end)
        };
        let is_over = AtomicBool::new(false);
        let memory = self.ram.memory();
        let mut other = Random(random.next());
        std::thread::scope(|scope| {
            let end = OnDrop(|| is_over.store(true, Ordering::SeqCst));
            let (paths, is_over) = (self.paths, &is_over);
            let change = move || {
                let random = &mut other;
                while !is_over.load(Ordering::SeqCst) {
                    let (start, len) = random.pick(&headers);
                    let address = start + random.within(0..len / 2) * 2;
                    let old = memory.guest_load_u16(address);
                    let new = match random.within(0..3) {
                        0 => old ^ 1 << random.within(0..16),
                        1 => u16::MAX,
                        _ => random.next() as u16,
                    };
                    memory.guest_store_u16(address, new);
                    for _ in 0..random.within(0..40) {
                        std::hint::spin_loop();
                    }
                    memory.guest_store_u16(address, old);
                    paths.count("a change of a request in progress");
                }
            };
            let builder = std::thread::Builder::new().name("other vcpu".into());
            builder.spawn_scoped(scope, change).unwrap();
            while !is_done(&self.ram) {
                self.settle();
                assert!(!self.needs_reset(), "the device has stopped");
                std::thread::yield_now();
            }
            drop(end);
        });

        let allowed = self.sent_offloads();
        let mut network = self.tap.network();
        for frame in network.outgoing.drain(..) {
            let (header, content) = frame.split_at(HEADER);
            let header = Header::check_sent(header, content.len(), allowed);
            assert!(
                header.is_some(),
                "the host got a wrong frame: {:x?}",
                &frame[..HEADER]
            );
            self.paths.count("a request was sent while it changed");
        }
        for now in &network.offloads {
            let may = offloads(self.features);
            let is_allowed = (may.checksum || !now.checksum)
                && (may.tcp4 || !now.tcp4)
                && (may.tcp6 || !now.tcp6)
                && (now.checksum || !now.tcp4 && !now.tcp6);
            assert!(is_allowed, "the host got wrong offloads: {now:?}");
        }
        network.offloads.clear();
        drop(network);
        self.accept_everything(random);
    }

    fn offer_good(&mut self, random: &mut Random, index: u16, parts: Vec<Part>) -> bool {
        let queue = &mut self.queues[usize::from(index)];
        self.places.free = std::mem::take(&mut queue.free);
        let (ram, places) = (&mut self.ram, &mut self.places);
        let head = write_chain(random, self.case, ram, &queue.ring, places, &parts, 0);
        queue.free = std::mem::take(&mut self.places.free);
        if let Some(head) = head {
            queue.ring.offer(&mut self.ram, head);
        }
        head.is_some()
    }

    /// What the guest may leave to the host in its frames.
    fn sent_offloads(&self) -> Offloads {
        Offloads {
            checksum: self.features & HOST_CHECKSUM != 0,
            tcp4: self.features & HOST_TSO4 != 0,
            tcp6: self.features & HOST_TSO6 != 0,
        }
    }

    /// The network sends frames to the guest.
    fn arrive(&mut self, random: &mut Random) {
        for _ in 0..random.within(1..5) {
            let frame = random_frame(random);
            self.case.note(|| {
                let (len, header) = (frame.len(), &frame[..HEADER]);
                format!("a frame with {len} bytes arrives, header {header:x?}")
            });
            self.tap.network().incoming.push_back(frame.clone());
            self.pending.push_back(frame);
        }
        self.check(random);
    }

    /// The driver sends a command.
    fn command(&mut self, random: &mut Random) {
        if self.queues.len() < 3 || !self.has_link {
            return;
        }
        let known = GUEST_CHECKSUM | GUEST_TSO4 | GUEST_TSO6;
        let bits = match random.within(0..8) {
            0 => random.next(),
            1 => 1 << random.within(0..64),
            2 => self.received_offloads ^ 1 << random.within(0..64),
            _ => random.next() & known & self.features,
        };
        let mut command = match random.within(0..8) {
            0 | 1 => vec![3, 0],
            2 => vec![random.within(0..7) as u8, random.within(0..3) as u8],
            _ => set_offloads(bits),
        };
        match random.within(0..16) {
            0 => command.truncate(random.within(0..command.len() as u64) as usize),
            1 => command.push(random.next() as u8),
            2 => command.resize(70_000, 0),
            _ => {}
        }
        let whole = Part {
            address: self.places.large(random, command.len() as u64),
            len: command.len() as u32,
            write: false,
        };
        self.ram.write(whole.address, &command);
        let mut parts = Vec::new();
        cut(random, whole, 3, &mut parts);
        let result = Part {
            address: self.places.large(random, 1),
            len: 1,
            write: true,
        };
        parts.push(result);
        let start = command[..command.len().min(10)].to_vec();
        if self.offer(random, CONTROL, parts, || format!("a command {start:x?}")) {
            self.publish(CONTROL);
            self.check(random);
        }
    }

    /// The possible results of all commands, each with the offloads after it.
    fn expect_commands(&mut self) -> (Vec<(Vec<u8>, u64)>, Expected) {
        let mut results = Vec::new();
        let mut expected = Expected::default();
        for offered in self
            .queues
            .get(usize::from(CONTROL))
            .iter()
            .flat_map(|q| &q.offered)
        {
            let buffers = offered.buffers.as_ref();
            let Some(result) = buffers.and_then(|buffers| self.expect_command(buffers)) else {
                expected.must_stop = true;
                break;
            };
            results.push(result);
            expected.used.push(1);
        }
        // During a change, the device can follow the old or the new setting. That makes a difference
        // only if something is allowed that was not before.
        let mut before = self.received_offloads;
        let is_clear = results.iter().all(|(results, bits)| {
            let is_less = bits & !before == 0;
            before = *bits;
            results.len() == 1 && is_less
        });
        self.is_uncertain |= !is_clear && !self.pending.is_empty();
        (results, expected)
    }

    /// The result of a command, and the offloads after it. `None` if the device has to stop. There
    /// can be two possible results.
    fn expect_command(&self, buffers: &Buffers) -> Option<(Vec<u8>, u64)> {
        if buffers.writable_len() == 0 {
            return None;
        }
        let len = buffers.readable_len();
        let unchanged = self.received_offloads;
        let error = (vec![control::ERROR], unchanged);
        if len < 2 {
            return Some(error);
        }
        let start = buffers.read(&self.ram, 0, len.min(10));
        // Nobody says whether more bytes than the command needs are an error. That is also true for a very
        // long place for the result, because the length of all requests has a limit.
        let is_long = len + buffers.writable_len() > LONG_COMMAND;
        let results = |is_longer: bool| match is_longer || is_long {
            false => vec![control::OK],
            true => vec![control::OK, control::ERROR],
        };
        Some(match start[..2] {
            [3, 0] if self.features & GUEST_ANNOUNCE != 0 => (results(len > 2), unchanged),
            [5, 0] if self.features & CONTROL_OFFLOADS != 0 && len >= 10 => {
                let bits = u64::from_le_bytes(start[2..].try_into().unwrap());
                let possible = self.features & (GUEST_CHECKSUM | GUEST_TSO4 | GUEST_TSO6);
                let has_segments = bits & (GUEST_TSO4 | GUEST_TSO6) != 0;
                if bits & !possible != 0 || has_segments && bits & GUEST_CHECKSUM == 0 {
                    return Some(error);
                }
                (results(len > 10), bits)
            }
            _ => error,
        })
    }

    /// The administrator changes the link.
    fn change_link(&mut self, random: &mut Random) {
        self.has_link = !self.has_link;
        self.nic.set_link(self.has_link);
        self.case
            .note(|| format!("the link is {}", if self.has_link { "up" } else { "down" }));
        if self.has_link {
            // What has arrived meanwhile was not for this guest.
            self.drops_old_frames = true;
            self.pending.clear();
        }
        self.check(random);
    }

    /// Lets the device do what it can do now, and compares that with the model.
    fn check(&mut self, random: &mut Random) {
        self.look_at_chains();
        let commands = self.expect_commands();
        if self.is_uncertain {
            for _ in 0..3 {
                self.settle();
            }
            self.paths.count("buffers overlap");
            return self.accept_everything(random);
        }
        self.paths.count("everything was compared exactly");
        self.ram.forget_changes();
        let (commands, controlled) = commands;
        let mut expected = vec![Expected::default(), Expected::default()];
        if self.queues.len() > 2 {
            expected.push(controlled);
        }
        let (sent, frames) = self.expect_sent();
        expected[usize::from(TRANSMIT)] = sent;
        let mut changed = commands
            .iter()
            .filter(|(results, _)| results[0] == control::OK);
        let after = changed
            .next_back()
            .map_or(self.received_offloads, |(_, bits)| *bits);
        let (received, delivered, left) = self.expect_received(after);
        expected[usize::from(RECEIVE)] = received;

        // A change of the offloads needs another thread.
        loop {
            self.settle();
            let are_done = self.queues.iter().zip(&expected).all(|(queue, expected)| {
                let used = queue.ring.used_index(&self.ram);
                let count = used.wrapping_sub(queue.ring.next_used);
                usize::from(count) >= expected.used.len() && !expected.must_stop
            });
            if are_done || self.needs_reset() {
                break;
            }
            std::thread::yield_now();
        }
        let has_stopped = self.needs_reset();
        let text = || {
            let counts: Vec<_> = expected.iter().map(|e| e.used.len()).collect();
            format!("expected {counts:?} requests")
        };
        self.case.note(text);
        if !has_stopped {
            assert!(
                !expected.iter().any(|e| e.must_stop),
                "the device must stop"
            );
        } else {
            let may_stop = |e: &Expected| e.must_stop || e.may_stop;
            assert!(expected.iter().any(may_stop), "the device has stopped");
            for (index, expected) in expected.iter().enumerate() {
                if expected.must_stop {
                    self.paths.count(match index as u16 {
                        RECEIVE => "the device stops because of a receive queue",
                        TRANSMIT => "the device stops because of a transmit queue",
                        _ => "the device stops because of a control queue",
                    });
                }
            }
        }

        // The device can have written a frame to them that it has dropped afterwards.
        let can_write = !self.pending.is_empty();
        let given = self.queues[usize::from(RECEIVE)].offered.iter();
        let given = given.flat_map(|o| &o.buffers).flat_map(|b| &b.writable);
        let given: Vec<(u64, u64)> = given.copied().collect();
        for offered in self.queues[usize::from(RECEIVE)]
            .offered
            .iter()
            .filter(|_| can_write)
        {
            for &(address, len) in offered.buffers.iter().flat_map(|b| &b.writable) {
                self.ram.refresh(address, len);
            }
        }
        let mut done = Vec::new();
        for (queue, expected) in self.queues.iter_mut().zip(&expected) {
            let used = queue.ring.used_index(&self.ram);
            let count = usize::from(used.wrapping_sub(queue.ring.next_used));
            assert!(
                count <= expected.used.len(),
                "{count} requests were returned"
            );
            if !has_stopped {
                assert_eq!(count, expected.used.len());
            }
            let mut finished = Vec::new();
            for &expected in &expected.used[..count] {
                let (head, len) = queue.ring.used_entry(&self.ram, queue.ring.next_used);
                let offered = queue.offered.pop_front().unwrap();
                assert_eq!((head, len), (offered.head.into(), expected));
                queue.ring.expect_used(&mut self.ram, head, len);
                queue.free.extend(&offered.numbers);
                finished.push(offered);
            }
            done.push(finished);
        }

        // The results of the commands.
        for (offered, (results, bits)) in done.get(2).into_iter().flatten().zip(commands) {
            let buffers = offered.buffers.as_ref().unwrap();
            let (address, _) = *buffers.writable.iter().find(|(_, len)| *len > 0).unwrap();
            let mut result = [0];
            self.ram.memory().read(address, &mut result).unwrap();
            assert!(results.contains(&result[0]), "{result:?} of {results:?}");
            self.ram.expect(address, &result);
            if result[0] == control::OK {
                self.paths.count("a command succeeds");
                if bits != self.received_offloads {
                    self.paths.count("a command changes the offloads");
                    assert_eq!(self.tap.network().offloads.last(), Some(&offloads(bits)));
                }
                self.received_offloads = bits;
            } else {
                self.paths.count("a command fails");
            }
        }

        // The frames of the guest.
        let outgoing = std::mem::take(&mut self.tap.network().outgoing);
        let mut outgoing = outgoing.iter();
        let mut counts = [0; 4];
        for (_, frame) in done[usize::from(TRANSMIT)].iter().zip(&frames) {
            counts[usize::from(frame.is_none())] += 1;
            let Some((header, content)) = frame else {
                continue;
            };
            let sent = outgoing.next().expect("the frame was sent");
            assert_eq!(Header::read(sent), *header);
            assert!(
                field(sent, 2) as usize <= content.len(),
                "the length of the headers"
            );
            assert!(
                sent[HEADER..] == content[..],
                "the content of the frame is wrong"
            );
        }
        assert!(outgoing.next().is_none(), "nobody has sent this frame");

        // The frames for the guest.
        let mut buffers = done[usize::from(RECEIVE)].iter();
        for (header, content, count) in delivered {
            let parts: Vec<_> = buffers.by_ref().take(count).collect();
            if parts.is_empty() && has_stopped {
                break;
            }
            // The guest never sees a part of a frame.
            assert_eq!(parts.len(), count);
            let mut received = Vec::new();
            for offered in parts {
                let buffers = offered.buffers.as_ref().unwrap();
                let left = content.len() + HEADER - received.len();
                let len = buffers.writable_len().min(left as u64);
                let data = buffers.read_written(&self.ram, len);
                buffers.expect(&mut self.ram, 0, &data);
                received.extend(data);
            }
            assert_eq!(Header::read(&received), header);
            assert_eq!(
                usize::from(field(&received, 10)),
                count,
                "the number of buffers"
            );
            assert!(
                received[HEADER..] == content[..],
                "the content of the frame is wrong"
            );
            counts[2] += 1;
        }
        if !has_stopped {
            counts[3] = (self.pending.len() - left.len()) as u64 - counts[2];
        }
        let before = self.statistics;
        self.count_from_now();
        if std::mem::take(&mut self.drops_old_frames) || has_stopped {
            counts[3] = self.statistics[3] - before[3];
        }
        for (i, count) in counts.into_iter().enumerate() {
            assert_eq!(self.statistics[i] - before[i], count, "statistics {i}");
        }

        if self.case.is_only_one() {
            self.ram.check_all();
        } else {
            for queue in &self.queues {
                queue.ring.check(&self.ram);
            }
        }
        // As above, and the index of a used ring without a new entry. If the device had a buffer when
        // it dropped a frame, it can record that later, with the next frame.
        let unfinished = &self.queues[usize::from(RECEIVE)].offered;
        let unfinished = unfinished.iter().flat_map(|o| &o.buffers);
        let mut possible: Vec<_> = self.queues.iter().map(|q| q.ring.used_place()).collect();
        possible.extend(unfinished.flat_map(|b| &b.writable).filter(|_| can_write));
        self.has_dropped |= counts[3] > 0 || has_stopped;
        if self.has_dropped {
            possible.extend(given);
        } else {
            self.paths
                .count("the record of changes was compared exactly");
        }
        if self.queues[usize::from(RECEIVE)].offered.is_empty() {
            self.has_dropped = false;
        }
        self.ram.check_changes(&possible);
        if has_stopped {
            self.start(random);
        } else {
            self.pending = left;
        }
    }

    /// The frames that the guest has offered: what has to arrive, or `None` if the device drops it.
    #[expect(clippy::type_complexity, reason = "only used once")]
    fn expect_sent(&self) -> (Expected, Vec<Option<(Header, Vec<u8>)>>) {
        let mut expected = Expected::default();
        let mut frames = Vec::new();
        let network = self.tap.network();
        let (mut room, refuses) = (network.room, network.refuses.is_some());
        drop(network);
        let allowed = self.sent_offloads();
        for offered in &self.queues[usize::from(TRANSMIT)].offered {
            let Some(buffers) = &offered.buffers else {
                expected.must_stop = true;
                break;
            };
            let all = buffers.readable_len();
            // A driver must not offer a place to write here, and the device counts that, too.
            let is_long = all + buffers.writable_len() > (HEADER + MAX_FRAME) as u64;
            let frame = (all >= HEADER as u64 && !is_long)
                .then(|| buffers.read(&self.ram, 0, all))
                .and_then(|frame| {
                    let (header, content) = frame.split_at(HEADER);
                    let header = Header::check_sent(header, content.len(), allowed)?;
                    Some((header, content.to_vec()))
                });
            let path = match &frame {
                None => "a frame of the guest is dropped",
                Some(_) if !self.has_link => "a frame is dropped because there is no link",
                Some(_) if refuses => "a frame is dropped because the tap has an error",
                Some(_) if room == 0 => {
                    self.paths.count("a frame waits for room in the tap");
                    break;
                }
                Some((header, _)) if header.segments.is_some() => "a large frame is sent",
                Some(_) => "a frame is sent",
            };
            self.paths.count(path);
            let is_sent = frame.is_some() && self.has_link && !refuses;
            if is_sent {
                room -= 1;
            }
            frames.push(frame.filter(|_| is_sent));
            expected.used.push(0);
        }
        (expected, frames)
    }

    /// The frames that the guest gets with the number of their buffers, and those that are left.
    #[expect(clippy::type_complexity, reason = "only used once")]
    fn expect_received(
        &self,
        allowed: u64,
    ) -> (Expected, Vec<(Header, Vec<u8>, usize)>, VecDeque<Vec<u8>>) {
        let queue = &self.queues[usize::from(RECEIVE)];
        let mut expected = Expected::default();
        let mut delivered = Vec::new();
        let mut pending = self.pending.clone();
        // A buffer without a place for the header is as bad as a wrong chain.
        let lens: Vec<_> = queue
            .offered
            .iter()
            .map(|o| o.buffers.as_ref().map(Buffers::writable_len))
            .map(|len| len.filter(|len| *len >= HEADER as u64))
            .collect();
        if !self.has_link {
            return (expected, delivered, pending);
        }
        expected.may_stop = lens.contains(&None);
        let mergeable = self.features & MERGEABLE != 0;
        let mut buffers = &lens[..];
        // Without any buffer, the frames stay where they are. With a wrong one, the device stops
        // as soon as it looks for a buffer, which needs no frame.
        while let Some(first) = buffers.first() {
            if first.is_none() {
                expected.must_stop = true;
                break;
            }
            let Some(frame) = pending.front() else {
                break;
            };
            let allowed = offloads(allowed);
            let Some(header) = Header::check_received(frame, allowed) else {
                self.paths.count("a frame for the guest is wrong");
                pending.pop_front();
                continue;
            };
            let mut left = frame.len() as u64;
            let mut used = Vec::new();
            let most = if mergeable { buffers.len() } else { 1 };
            for len in &buffers[..most] {
                let Some(len) = len else {
                    expected.must_stop = true;
                    break;
                };
                let now = left.min(*len);
                used.push(now as u32);
                left -= now;
                if left == 0 {
                    break;
                }
            }
            if expected.must_stop {
                break;
            }
            if left > 0 {
                if mergeable && buffers.len() < usize::from(queue.ring.size) {
                    self.paths.count("a frame waits for more buffers");
                    break;
                }
                self.paths.count("a frame does not fit into the buffers");
                pending.pop_front();
                continue;
            }
            self.paths.count("a frame is received");
            if used.len() > 1 {
                self.paths.count("a frame is received in several buffers");
            }
            if header.segments.is_some() {
                self.paths.count("a large frame is received");
            }
            let content = frame[HEADER..].to_vec();
            delivered.push((header, content, used.len()));
            buffers = &buffers[used.len()..];
            expected.used.extend(used);
            pending.pop_front();
        }
        (expected, delivered, pending)
    }

    fn accept_everything(&mut self, random: &mut Random) {
        self.reset();
        self.ram.refresh_all();
        self.start(random);
    }
}

/// A frame with a header that is nearly right.
fn random_frame(random: &mut Random) -> Vec<u8> {
    let is_large = random.one_in(3);
    let len = match random.within(0..5) {
        0 => random.pick(&[13, 14, 15, 60, 1514, 1517, 1518, 1519]),
        1 if is_large => random.pick(&[65_549, 65_552, 65_553, 65_554]),
        _ if is_large => random.within(14..9000),
        _ => random.within(14..1519),
    };
    // Faster than `frame`, and no part of a page is like another one.
    let mut content = vec![0; HEADER];
    let first = random.next() as u32 as usize;
    while content.len() < HEADER + len as usize {
        let word = (first + content.len()).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        content.extend(word.to_be_bytes());
    }
    content.truncate(HEADER + len as usize);
    let header = &mut content[..HEADER];
    let (start, offset) = match random.within(0..6) {
        // The end of the frame, and beyond.
        0 => (34, (len.saturating_sub(37) + random.within(0..3)) as u16),
        1 => (random.next() as u16, random.next() as u16),
        _ => (34, 16),
    };
    let size = match random.within(0..6) {
        0 => random.pick(&[0, 1, 0xfffe, 0xffff]),
        1 => (len / 2048).max(1) as u16,
        2 => len.div_ceil(2048) as u16,
        _ => 1448,
    };
    let needs_checksum = is_large || random.one_in(4);
    header[0] = u8::from(needs_checksum) * NEEDS_CHECKSUM;
    if is_large {
        header[1] = random.pick(&[1, 1, 1, 4, 4, 4, 2, 3, 5, 0x81]);
    }
    if random.one_in(6) {
        header[0] ^= 1 << random.within(0..8);
    }
    for (at, value) in [(2, 54), (4, size), (6, start), (8, offset)] {
        // Without the flags, they mean nothing.
        if needs_checksum || random.one_in(4) {
            header[at..at + 2].copy_from_slice(&value.to_le_bytes());
        }
    }
    if random.one_in(10) {
        header[2..4].copy_from_slice(&(random.next() as u16).to_le_bytes());
        header[10..12].copy_from_slice(&(random.next() as u16).to_le_bytes());
    }
    content
}

fn run_case(case: &Case, paths: &Paths) {
    let limit = OffloadLimit::new();
    let (nic, tap) = nic_with(limit.clone());
    let (machine, devices) = machine(&nic);
    let blocked = machine.functions[0].block_thread_for_test();
    let mut guest = Guest {
        case,
        paths,
        device: machine.first(),
        nic: &nic,
        tap: &tap,
        limit: &limit,
        ram: Ram::new(&machine.memory),
        queues: Vec::new(),
        places: Places::new(),
        features: 0,
        received_offloads: 0,
        has_dropped: false,
        has_link: true,
        pending: VecDeque::new(),
        is_uncertain: false,
        drops_old_frames: false,
        statistics: [0; 4],
    };
    guest.start(&mut case.random());
    for (step, mut random) in case.steps(60) {
        case.note(|| format!("step {step}"));
        let random = &mut random;
        match random.within(0..40) {
            0 => guest.start(random),
            1 => guest.change_link(random),
            2..15 => guest.transmit(random),
            15..25 => guest.add_buffers(random),
            25..34 => guest.arrive(random),
            34 => guest.race(random),
            _ => guest.command(random),
        }
        if !guest.has_link && guest.pending.len() > 2 {
            guest.change_link(random);
        }
    }
    guest.reset();
    guest.ram.check_all();
    drop(guest);
    drop(blocked);

    // A good driver finds a good interface.
    nic.set_link(true);
    limit.clear_for_test();
    {
        let mut network = tap.network();
        (network.room, network.refuses) = (usize::MAX, None);
        network.incoming.clear();
        network.outgoing.clear();
    }
    let mut driver = Driver::new(&machine, &tap, LARGE);
    driver.send(0, &frame(100, 1), &[]);
    assert_eq!(driver.sent(), [0]);
    assert_eq!(driver.outgoing(), [frame(100, 1)]);
    driver.offer(0..40, 2000);
    driver.arrive([large_frame(5000, 2)]);
    assert_eq!(driver.received_frame(), Some(large_frame(5000, 2)));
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
fn random_frames_and_buffers_follow_the_specification() {
    test(
        "random_frames_and_buffers_follow_the_specification",
        Length::Short(200),
    );
}

#[test]
#[ignore = "takes minutes"]
fn random_frames_and_buffers_follow_the_specification_long() {
    test(
        "random_frames_and_buffers_follow_the_specification_long",
        Length::Long(150),
    );
}
