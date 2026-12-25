//! A network interface with a fake tap. The test takes the place of the driver and of the
//! network.

mod control;
mod host_tap;
mod socket;
mod start;

use std::collections::VecDeque;
use std::os::fd::FromRawFd;

use super::*;
use crate::dirty::ChangedPages;
use crate::pci_state::PciNotSaved;
use crate::virtio::net::{Offloads, Tap, check_received, is_large};
use crate::virtqueue::Random;

const RECEIVE: u16 = 0;
const TRANSMIT: u16 = 1;
const CONTROL: u16 = 2;
const HEADER: usize = 12;

const MAC: [u8; 6] = [0x52, 0x54, 0, 1, 2, 3];
const MTU: u16 = 1500;

const GUEST_CHECKSUM: u64 = 1 << 1;
const GUEST_TSO4: u64 = 1 << 7;
const HOST_CHECKSUM: u64 = 1 << 0;
const HOST_TSO4: u64 = 1 << 11;
const MERGEABLE: u64 = 1 << 15;
const CONTROL_QUEUE: u64 = 1 << 17;
/// Everything that lets the frames be as long as possible.
const LARGE: u64 = GUEST_CHECKSUM | GUEST_TSO4 | HOST_CHECKSUM | HOST_TSO4 | MERGEABLE;

/// RAM for the frames, after the rings.
const FRAMES: u64 = 0x20_0000;
/// Each descriptor has a buffer of up to 4 KiB, first those of the receive queue.
const PIECE: u64 = 0x1000;
const SENT_FRAMES: u64 = 0x30_0000;

const NEXT: u16 = 1;
const WRITE: u16 = 2;

/// The network behind the tap.
#[derive(Default)]
struct FakeTap {
    network: Mutex<FakeNetwork>,
    /// There is always one more frame, which is not for the guest.
    is_flooded: AtomicBool,
    /// Whoever has this keeps the host busy with the next setting.
    busy: Mutex<()>,
}

#[derive(Default)]
struct FakeNetwork {
    incoming: VecDeque<Vec<u8>>,
    outgoing: Vec<Vec<u8>>,
    /// How many the guest has tried to send since the last read, and the most there were between
    /// two reads.
    sent_since_read: usize,
    most_sent: usize,
    /// How many frames the tap still accepts before it is full.
    room: usize,
    /// The error for the next frames of the guest.
    refuses: Option<libc::c_int>,
    /// The errors for the next reads. With 0, the read has none.
    read_errors: VecDeque<libc::c_int>,
    /// A read with an error has written something to all of its buffers before.
    errors_come_late: bool,
    /// Frames that were read, and calls that found none.
    reads: usize,
    /// All settings, in their order.
    offloads: Vec<Offloads>,
    /// The host does not finish the settings from this one on.
    unfinished_from: Option<usize>,
    /// The error for the next settings, when they are finished.
    refuses_offloads: Option<libc::c_int>,
    /// The next settings do not return, because of a bug.
    panics: bool,
}

impl FakeTap {
    fn network(&self) -> std::sync::MutexGuard<'_, FakeNetwork> {
        self.network.lock().unwrap()
    }
}

impl Tap for FakeTap {
    unsafe fn receive(&self, ranges: &[libc::iovec]) -> io::Result<usize> {
        assert!((1..=1024).contains(&ranges.len()), "{}", ranges.len());
        let mut network = self.network();
        network.reads += 1;
        network.sent_since_read = 0;
        let error = network.read_errors.pop_front().unwrap_or(0);
        if error != 0 {
            for range in ranges.iter().filter(|_| network.errors_come_late) {
                // SAFETY: the caller guarantees that the range is valid for writes.
                unsafe { range.iov_base.cast::<u8>().write_bytes(0xff, range.iov_len) };
            }
            return Err(io::Error::from_raw_os_error(error));
        }
        let frame = network.incoming.pop_front().or_else(|| {
            let is_flooded = self.is_flooded.load(Ordering::SeqCst);
            is_flooded.then(|| frame(13, 0))
        });
        let frame = frame.ok_or(io::ErrorKind::WouldBlock)?;
        let mut left = &frame[..];
        for range in ranges {
            let len = range.iov_len.min(left.len());
            // SAFETY: the caller guarantees that the range is valid for writes.
            unsafe { std::ptr::copy_nonoverlapping(left.as_ptr(), range.iov_base.cast(), len) };
            left = &left[len..];
        }
        Ok(frame.len() - left.len())
    }

    unsafe fn send(&self, ranges: &[libc::iovec]) -> io::Result<usize> {
        assert!((1..=1024).contains(&ranges.len()), "{}", ranges.len());
        let mut network = self.network();
        network.sent_since_read += 1;
        network.most_sent = network.most_sent.max(network.sent_since_read);
        if let Some(error) = network.refuses {
            return Err(io::Error::from_raw_os_error(error));
        }
        network.room = network
            .room
            .checked_sub(1)
            .ok_or(io::ErrorKind::WouldBlock)?;
        let mut frame = Vec::new();
        for range in ranges {
            let start = frame.len();
            frame.resize(start + range.iov_len, 0);
            let to = frame[start..].as_mut_ptr();
            // SAFETY: the caller guarantees that the range is valid for reads.
            unsafe { std::ptr::copy_nonoverlapping(range.iov_base.cast(), to, range.iov_len) };
        }
        let len = frame.len();
        network.outgoing.push(frame);
        Ok(len)
    }

    fn set_offloads(&self, offloads: Offloads) -> io::Result<()> {
        let mut network = self.network();
        let index = network.offloads.len();
        network.offloads.push(offloads);
        while network.unfinished_from.is_some_and(|from| index >= from) {
            drop(network);
            std::thread::sleep(Duration::from_micros(100));
            network = self.network();
        }
        let (error, panics) = (network.refuses_offloads, network.panics);
        drop(network);
        drop(self.busy.lock().unwrap());
        assert!(!panics, "expected in a test");
        error.map_or(Ok(()), |error| Err(io::Error::from_raw_os_error(error)))
    }
}

/// A file that the device thread can wait for.
fn event() -> Arc<OwnedFd> {
    // SAFETY: the call has no memory operand.
    let file = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    assert!(file >= 0);
    // SAFETY: `file` was just created and has no other owner.
    Arc::new(unsafe { OwnedFd::from_raw_fd(file) })
}

fn nic() -> (Nic, Arc<FakeTap>) {
    nic_with(OffloadLimit::new())
}

fn nic_with(limit: OffloadLimit) -> (Nic, Arc<FakeTap>) {
    let tap = Arc::new(FakeTap::default());
    tap.network().room = usize::MAX;
    let options = NicOptions { mac: MAC, mtu: MTU };
    let nic = Nic::with_tap(event(), Arc::<FakeTap>::clone(&tap), options, limit).unwrap();
    (nic, tap)
}

fn machine(nic: &Nic) -> (Machine, Devices) {
    machine_with([nic])
}

fn machine_with<const N: usize>(nics: [&Nic; N]) -> (Machine, Devices) {
    let thread = DeviceThread::with_nics(nics).unwrap();
    let (machine, devices, _) = Machine::build_on(&thread, nics.map(build), None).unwrap();
    (machine, devices)
}

fn build(nic: &Nic) -> Build {
    let nic = nic.clone();
    Box::new(move |host, thread| {
        nic.connect(|description, create| VirtioPci::new(host, thread, description, create))
    })
}

/// A frame with an empty header, whose content depends on `seed`.
fn frame(len: usize, seed: u8) -> Vec<u8> {
    let mut frame = vec![0; HEADER];
    let content = (0..len).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed));
    frame.extend(content);
    frame
}

/// The same with a header for a TCP segment that the receiver divides.
fn large_frame(len: usize, seed: u8) -> Vec<u8> {
    let mut frame = frame(len, seed);
    // Checksum at 34 + 16, 54 bytes of headers and segments of 1448 bytes, for IPv4.
    frame[..HEADER].copy_from_slice(&[1, 1, 54, 0, 0xa8, 5, 34, 0, 16, 0, 0, 0]);
    frame
}

/// The driver.
struct Driver<'a> {
    device: Device<'a>,
    receive: DriverQueue,
    transmit: DriverQueue,
    control: Option<DriverQueue>,
    tap: &'a FakeTap,
}

impl<'a> Driver<'a> {
    fn new(machine: &'a Machine, tap: &'a FakeTap, features: u64) -> Self {
        Self::with_size(machine, tap, features, 256)
    }

    fn with_size(machine: &'a Machine, tap: &'a FakeTap, features: u64, size: u16) -> Self {
        Self::of(machine.first(), tap, features, size)
    }

    fn of(device: Device<'a>, tap: &'a FakeTap, features: u64, size: u16) -> Self {
        let reads = tap.network().reads;
        let driver = Self::start(device, tap, features, size);
        // The device drops the old frames when the tap has its offloads.
        wait_until("the start", || {
            driver.settle();
            tap.network().reads > reads
        });
        driver
    }

    /// The same, but does not wait until the device has begun its work.
    fn start(device: Device<'a>, tap: &'a FakeTap, features: u64, size: u16) -> Self {
        device.enable_pci();
        device.enable_msix();
        device.write16(common::CONFIG_VECTOR, 0);
        device.negotiate(VERSION_1 | features);
        let receive = device.enable_queue(RECEIVE, size);
        let transmit = device.enable_queue(TRANSMIT, size);
        let control = features & CONTROL_QUEUE != 0;
        let control = control.then(|| device.enable_queue(CONTROL, 64));
        device.set_status(ACKNOWLEDGE | DRIVER | FEATURES_OK | DRIVER_OK);
        Self {
            device,
            receive,
            transmit,
            control,
            tap,
        }
    }

    fn memory(&self) -> &GuestMemory {
        &self.device.machine.memory
    }

    /// Returns after the device has done everything that it can do now. This does the work of
    /// the device thread, so that the test does not have to wait for it.
    fn settle(&self) {
        let index = usize::from(self.device.slot - SLOT);
        self.device.machine.functions[index].run_for_test();
    }

    fn buffer(head: u16) -> u64 {
        FRAMES + u64::from(head) * PIECE
    }

    /// Offers buffers for frames, one for each head.
    fn offer(&mut self, heads: impl IntoIterator<Item = u16>, len: u32) {
        for head in heads {
            self.receive
                .descriptor(head, Self::buffer(head), len, WRITE);
            self.receive.offer(head);
        }
        self.settle();
    }

    /// Frames arrive in the tap.
    fn arrive(&self, frames: impl IntoIterator<Item = Vec<u8>>) {
        self.tap.network().incoming.extend(frames);
        self.settle();
    }

    /// The next frame with its header, and the lengths of its buffers. `None` if there is none.
    fn received(&mut self) -> Option<(Vec<u8>, Vec<u32>)> {
        if self.receive.used_index() == self.receive.next_used {
            return None;
        }
        let mut frame = Vec::new();
        let mut lens = Vec::new();
        loop {
            let (head, len) = self.receive.wait_for_used();
            let start = frame.len();
            frame.resize(start + len as usize, 0);
            let address = Self::buffer(head as u16);
            self.memory().read(address, &mut frame[start..]).unwrap();
            lens.push(len);
            if lens.len() == usize::from(u16::from_le_bytes([frame[10], frame[11]])) {
                // The test compares it with what the tap had.
                frame[10..12].fill(0);
                return Some((frame, lens));
            }
            assert_ne!(
                self.receive.used_index(),
                self.receive.next_used,
                "only a part of a frame is there"
            );
        }
    }

    fn received_frame(&mut self) -> Option<Vec<u8>> {
        self.received().map(|(frame, _)| frame)
    }

    /// Writes a chain for the transmit queue. The content is divided at the given lengths.
    fn prepare(&self, head: u16, content: &[u8], pieces: &[usize]) {
        let address = SENT_FRAMES + u64::from(head) * PIECE;
        self.memory().guest_write(address, content);
        let mut at = 0;
        let ends = pieces.iter().map(|len| Some(*len)).chain([None]);
        for (index, len) in (head..).zip(ends) {
            let len = len.unwrap_or(content.len() - at);
            let is_last = at + len == content.len();
            let mut bytes = [0; 16];
            bytes[..8].copy_from_slice(&(address + at as u64).to_le_bytes());
            bytes[8..12].copy_from_slice(&(len as u32).to_le_bytes());
            bytes[12..14].copy_from_slice(&(if is_last { 0 } else { NEXT }).to_le_bytes());
            bytes[14..].copy_from_slice(&(index + 1).to_le_bytes());
            let descriptor = self.transmit.descriptors() + u64::from(index) * 16;
            self.memory().guest_write(descriptor, &bytes);
            at += len;
            if is_last {
                break;
            }
        }
    }

    fn send(&mut self, head: u16, content: &[u8], pieces: &[usize]) {
        self.prepare(head, content, pieces);
        self.transmit.offer(head);
        self.settle();
    }

    /// The heads that the transmit queue has returned.
    fn sent(&mut self) -> Vec<u32> {
        let mut heads = Vec::new();
        while self.transmit.used_index() != self.transmit.next_used {
            let (head, len) = self.transmit.wait_for_used();
            assert_eq!(len, 0);
            heads.push(head);
        }
        heads
    }

    fn outgoing(&self) -> Vec<Vec<u8>> {
        std::mem::take(&mut self.tap.network().outgoing)
    }

    fn reset(self) {
        self.device.reset();
    }
}

#[test]
fn the_driver_sees_the_address_the_link_and_the_mtu() {
    let (nic, _) = nic();
    let (machine, _) = machine(&nic);
    let device = machine.first();
    assert_eq!(device.config_read(0), 0x1041_1af4);
    assert_eq!(device.config_read(8) >> 8, 0x02_0000);
    device.enable_pci();
    let config: [u8; 8] = device.read_bytes(pci::CONFIG);
    assert_eq!(config, [0x52, 0x54, 0, 1, 2, 3, 1, 0]);
    assert_eq!(device.read_bytes(pci::CONFIG + 8), [1, 0, 0xdc, 5]);
    device.write32(common::DEVICE_FEATURE_SELECT, 0);
    let expected = [0, 1, 2, 3, 5, 7, 8, 11, 12, 15, 16, 17, 21, 28, 29];
    let expected = expected.iter().fold(0, |all, bit| all | 1 << bit);
    assert_eq!(device.read32(common::DEVICE_FEATURE), expected);
}

#[test]
fn features_need_others() {
    let (nic, _) = nic();
    let (machine, _) = machine(&nic);
    let device = machine.first();
    device.enable_pci();
    for (features, expected) in [
        (0, true),
        (1 << 0 | 1 << 11 | 1 << 12, true),
        (1 << 11, false),
        (1 << 12, false),
        // The checksum of the wrong direction.
        (1 << 1 | 1 << 11, false),
        (1 << 1 | 1 << 7 | 1 << 8, true),
        (1 << 7, false),
        (1 << 8, false),
        (1 << 0 | 1 << 7, false),
        (1 << 2, false),
        (1 << 21, false),
        (1 << 17, true),
        (1 << 2 | 1 << 17 | 1 << 21, true),
    ] {
        device.reset();
        device.set_status(ACKNOWLEDGE | DRIVER);
        device.choose_features(VERSION_1 | features);
        device.set_status(ACKNOWLEDGE | DRIVER | FEATURES_OK);
        let accepted = device.status() & FEATURES_OK != 0;
        assert_eq!(accepted, expected, "{features:#x}");
    }
}

#[test]
fn wrong_options_are_refused() {
    for (mac, mtu, is_possible) in [
        (MAC, 68, true),
        (MAC, u16::MAX, true),
        (MAC, 67, false),
        ([0; 6], 1500, false),
        ([0xff; 6], 1500, false),
        ([0x01, 0, 0, 0, 0, 1], 1500, false),
    ] {
        let options = NicOptions { mac, mtu };
        let limit = OffloadLimit::new();
        let result = Nic::with_tap(event(), Arc::new(FakeTap::default()), options, limit);
        assert_eq!(result.is_ok(), is_possible, "{mac:x?} {mtu}");
    }
}

#[test]
fn a_frame_is_sent_however_it_is_divided() {
    let (nic, tap) = nic();
    let (machine, _) = machine(&nic);
    let mut driver = Driver::new(&machine, &tap, LARGE);
    let small = frame(100, 1);
    for pieces in [&[][..], &[12], &[5], &[12, 14, 1], &[0, 3, 3, 30, 0]] {
        driver.send(0, &small, pieces);
        assert_eq!(driver.sent(), [0]);
        assert_eq!(driver.outgoing(), [&small[..]], "{pieces:?}");
    }
    let large = large_frame(65535 + 14, 2);
    driver.send(3, &large, &[12, 54, 30000]);
    assert_eq!(driver.sent(), [3]);
    assert_eq!(driver.outgoing(), [large]);
    let statistics = nic.statistics();
    assert_eq!((statistics.sent, statistics.dropped_sent), (6, 0));
    // One interrupt of the queue, whose vector is 2, for each frame.
    assert!(machine.first().messages().iter().all(|&data| data == 0x42));
}

#[test]
fn a_wrong_frame_does_not_stop_the_others() {
    let (nic, tap) = nic();
    let (machine, _) = machine(&nic);
    // Without offloads.
    let mut driver = Driver::new(&machine, &tap, 0);
    let good = frame(60, 1);
    let mut needs_checksum = good.clone();
    needs_checksum[0] = 1;
    let wrong = [
        vec![],
        vec![0; 11],
        vec![0; 12],
        frame(13, 0),
        frame(65535 + 19, 0),
        needs_checksum,
        large_frame(3000, 0),
    ];
    for (count, wrong) in (1..).zip(wrong) {
        driver.send(0, &wrong, &[]);
        driver.send(20, &good, &[]);
        assert_eq!(driver.sent(), [0, 20]);
        assert_eq!(driver.outgoing(), [&good[..]]);
        assert_eq!(nic.statistics().dropped_sent, count);
    }
    // Neither does an error of the host, or a flag that nobody knows.
    for error in [libc::EIO, libc::EINVAL, libc::ENOMEM, libc::EFAULT] {
        tap.network().refuses = Some(error);
        driver.send(0, &good, &[]);
        assert_eq!(driver.sent(), [0]);
    }
    tap.network().refuses = None;
    let mut flags = good.clone();
    flags[0] = 0xfe;
    driver.send(0, &flags, &[]);
    assert_eq!(driver.sent(), [0]);
    assert_eq!(driver.outgoing(), [good]);
    let statistics = nic.statistics();
    assert_eq!((statistics.sent, statistics.dropped_sent), (8, 11));
}

/// The host creates all segments of a frame in one call, on the thread of all devices.
#[test]
fn a_frame_with_too_many_segments_is_dropped() {
    let (nic, tap) = nic();
    let (machine, _) = machine(&nic);
    let mut driver = Driver::new(&machine, &tap, LARGE);
    let mut frame = large_frame(4000, 1);
    for (segment_len, is_sent) in [(1, false), (2, true), (0, false), (0xffff, false)] {
        frame[4..6].copy_from_slice(&u16::to_le_bytes(segment_len));
        let before = nic.statistics().dropped_sent;
        driver.send(0, &frame, &[]);
        assert_eq!(driver.sent(), [0]);
        let expected = if is_sent { vec![frame.clone()] } else { vec![] };
        assert_eq!(driver.outgoing(), expected, "{segment_len}");
        let dropped = nic.statistics().dropped_sent - before;
        assert_eq!(dropped, u64::from(!is_sent));
    }
}

/// The others have their turn in between, and nothing is lost.
#[test]
fn the_segments_of_one_turn_have_a_limit() {
    check_segments_of_a_turn(None);
}

/// The host can have divided a frame before it refuses it.
#[test]
fn the_segments_of_refused_frames_count_too() {
    check_segments_of_a_turn(Some(libc::EIO));
}

fn check_segments_of_a_turn(refuses: Option<libc::c_int>) {
    const COUNT: u16 = 9;
    let (nic, tap) = nic();
    tap.network().refuses = refuses;
    let (machine, mut devices) = machine(&nic);
    let mut driver = Driver::new(&machine, &tap, LARGE);
    // So that the device thread does not work on them too.
    let stopped = devices.stop(TIMEOUT).unwrap();
    // 1500 segments, so 2 of them are possible in one turn, and 3 are not.
    let frames: Vec<_> = (0..COUNT)
        .map(|index| {
            let mut frame = large_frame(3000, index as u8);
            frame[4..6].copy_from_slice(&2u16.to_le_bytes());
            frame
        })
        .collect();
    for (head, frame) in (0..).zip(&frames) {
        driver.prepare(head, frame, &[]);
        driver.transmit.offer(head);
    }
    // Then each turn also looks for a frame of the network.
    driver.offer([0], 2000);
    drop(stopped);
    // The rest follows by itself.
    wait_until("all frames", || driver.transmit.used_index() == COUNT);
    assert_eq!(driver.sent(), (0..COUNT.into()).collect::<Vec<_>>());
    let expected = if refuses.is_none() { frames } else { vec![] };
    assert_eq!(driver.outgoing(), expected);
    // Two turns can follow each other without a look, because each begins with another queue.
    let most = tap.network().most_sent;
    assert!((2..=4).contains(&most), "{most}");
}

#[test]
fn a_full_tap_delays_the_frames_in_their_order() {
    let (nic, tap) = nic();
    let (machine, _) = machine(&nic);
    let mut driver = Driver::new(&machine, &tap, 0);
    tap.network().room = 1;
    let frames: Vec<_> = (0..4).map(|i| frame(60, i)).collect();
    for (head, frame) in (0..).zip(&frames) {
        driver.send(head, frame, &[]);
    }
    assert_eq!(driver.sent(), [0]);
    tap.network().room = 2;
    driver.settle();
    assert_eq!(driver.sent(), [1, 2]);
    // The other queue works.
    driver.offer([0], 2000);
    driver.arrive([frame(60, 9)]);
    assert_eq!(driver.received_frame(), Some(frame(60, 9)));
    // The guest changes the last one while it waits. The device checks it again.
    tap.network().room = 9;
    driver.settle();
    assert_eq!(driver.sent(), [3]);
    assert_eq!(driver.outgoing(), frames);
}

#[test]
fn without_the_feature_a_frame_has_one_buffer() {
    let (nic, tap) = nic();
    let (machine, _) = machine(&nic);
    let mut driver = Driver::new(&machine, &tap, 0);
    // Exactly enough for the longest frame, more, and less.
    let longest = 1500 + 18;
    for (len, frame_len) in [
        (longest + 12, longest),
        (longest + 12, 14),
        (4096, longest),
        (1000, 988),
    ] {
        driver.offer([0], len as u32);
        driver.arrive([frame(frame_len, 7)]);
        let expected = (frame(frame_len, 7), vec![(frame_len + 12) as u32]);
        assert_eq!(driver.received(), Some(expected), "{len} {frame_len}");
    }
    // This one never fits. The device keeps the buffer for the next frame.
    driver.offer([0, 1], 1000);
    driver.arrive([frame(989, 1), frame(988, 2), frame(longest + 1, 3)]);
    assert_eq!(driver.received_frame(), Some(frame(988, 2)));
    assert_eq!(driver.received_frame(), None);
    driver.arrive([frame(60, 4)]);
    assert_eq!(driver.received_frame(), Some(frame(60, 4)));
    let statistics = nic.statistics();
    assert_eq!((statistics.received, statistics.dropped_received), (6, 2));
}

#[test]
fn a_frame_fills_several_buffers() {
    let (nic, tap) = nic();
    let (machine, _) = machine(&nic);
    let mut driver = Driver::new(&machine, &tap, LARGE);
    // First with fewer buffers than the longest frame needs, and then with enough.
    for count in [5, 80] {
        driver.offer(0..count, 1000);
        for (len, expected) in [
            (988, vec![1000]),
            (989, vec![1000, 1]),
            (1500 + 18, vec![1000, 530]),
        ] {
            driver.arrive([frame(len, 5)]);
            assert_eq!(driver.received(), Some((frame(len, 5), expected)), "{len}");
        }
        // The rest, so that the next round begins without buffers.
        for _ in 5..count {
            driver.arrive([frame(60, 0)]);
            assert_eq!(driver.received_frame(), Some(frame(60, 0)));
        }
    }
    driver.offer(100..117, 4096);
    let longest = large_frame(65535 + 18, 6);
    driver.arrive([longest.clone()]);
    let (received, lens) = driver.received().unwrap();
    assert!(received == longest);
    assert_eq!(lens, [&[4096; 16][..], &[29]].concat());
}

#[test]
fn a_frame_waits_for_buffers() {
    let (nic, tap) = nic();
    let (machine, _) = machine(&nic);
    let mut driver = Driver::new(&machine, &tap, LARGE);
    // Without a buffer, the device does not even look.
    let reads = tap.network().reads;
    driver.arrive([large_frame(5000, 1), frame(60, 2)]);
    assert_eq!(tap.network().reads, reads);
    for head in 0..4 {
        driver.offer([head], 1000);
        assert_eq!(driver.received(), None);
    }
    assert_eq!(tap.network().incoming.len(), 1);
    driver.offer([4], 1000);
    assert_eq!(driver.received(), None);
    driver.offer([5], 1000);
    let (received, lens) = driver.received().unwrap_or_default();
    // 5012 bytes need 6 buffers.
    assert_eq!(received, large_frame(5000, 1));
    assert_eq!(lens, [1000, 1000, 1000, 1000, 1000, 12]);
    assert_eq!(driver.received(), None);
    driver.offer([6], 1000);
    assert_eq!(driver.received_frame(), Some(frame(60, 2)));
}

#[test]
fn a_frame_that_never_fits_is_dropped() {
    let (nic, tap) = nic();
    let (machine, _) = machine(&nic);
    let mut driver = Driver::with_size(&machine, &tap, LARGE, 4);
    driver.offer(0..4, 1000);
    driver.arrive([large_frame(3989, 1), large_frame(3988, 2)]);
    assert_eq!(driver.received_frame(), Some(large_frame(3988, 2)));
    assert_eq!(nic.statistics().dropped_received, 1);
    driver.offer(0..4, 1000);
    driver.arrive([large_frame(60000, 3), frame(60, 4)]);
    assert_eq!(driver.received_frame(), Some(frame(60, 4)));
}

/// The limit for the buffers of the queue ends the wait like a full queue does.
#[test]
fn a_frame_does_not_wait_for_buffers_that_are_too_large_together() {
    let (nic, tap) = nic();
    let (machine, _) = machine(&nic);
    let mut driver = Driver::new(&machine, &tap, LARGE);
    driver.offer([0], 1000);
    // The next one alone is longer than the limit.
    driver
        .receive
        .descriptor(1, Driver::buffer(1), 0x10_0001, WRITE);
    driver.receive.offer(1);
    driver.arrive([frame(1400, 1), frame(60, 2), large_frame(2000, 3)]);
    assert_eq!(driver.received_frame(), Some(frame(60, 2)));
    // Now it is the only one.
    let expected = (large_frame(2000, 3), vec![2012]);
    assert_eq!(driver.received(), Some(expected));
}

#[test]
fn frames_from_the_host_are_checked() {
    let (nic, tap) = nic();
    let (machine, _) = machine(&nic);
    let mut driver = Driver::new(&machine, &tap, MERGEABLE);
    let mut needs_checksum = frame(60, 1);
    needs_checksum[0] = 1;
    let mut is_checked = frame(60, 1);
    is_checked[0] = 2;
    let wrong = [
        vec![],
        vec![0; 5],
        vec![0; 12],
        frame(13, 0),
        needs_checksum,
        large_frame(1000, 0),
        frame(1519, 0),
        frame(65535 + 18, 0),
        frame(65535 + 19, 0),
        frame(70_000, 0),
    ];
    // With few buffers, and with enough.
    for (round, buffers) in (1..).zip([1..2, 2..10]) {
        driver.offer(buffers, 1000);
        driver.arrive(wrong.clone());
        assert_eq!(driver.received(), None);
        assert_eq!(nic.statistics().dropped_received, round * 10);
        driver.arrive([is_checked.clone()]);
        assert_eq!(driver.received_frame(), Some(frame(60, 1)));
    }
}

/// The dropped frame has changed more of the buffer than the next one does.
#[test]
fn all_changes_of_the_ram_are_recorded() {
    check_changes(|network| {
        let mut wrong = frame(1518, 0xff);
        wrong[1] = 1;
        network.incoming.push_back(wrong);
    });
}

/// Nobody knows how much the kernel has written before the error.
#[test]
fn changes_by_a_failed_read_are_recorded() {
    check_changes(|network| {
        network.errors_come_late = true;
        network.read_errors.push_back(libc::EFAULT);
    });
}

/// `add_dropped` adds a frame that the guest does not get.
#[track_caller]
fn check_changes(add_dropped: impl FnOnce(&mut FakeNetwork)) {
    let (nic, tap) = nic();
    let (machine, _) = machine(&nic);
    let mut driver = Driver::new(&machine, &tap, 0);
    // The end of the longest frame is on the second page.
    let address = FRAMES + PIECE - 1000;
    driver.receive.descriptor(0, address, 2000, WRITE);
    driver.receive.offer(0);
    driver.settle();
    machine.memory.start_recording();
    {
        // Both at once, so that the device does not run in between.
        let mut network = tap.network();
        add_dropped(&mut network);
        network.incoming.push_back(frame(60, 1));
    }
    driver.settle();
    assert_eq!(driver.receive.wait_for_used(), (0, 72));
    assert_eq!(nic.statistics().dropped_received, 1);
    let changed = machine.memory.take_changed_pages();
    let changed: Vec<_> = changed.iter().flat_map(ChangedPages::addresses).collect();
    let mut content = [0];
    machine.memory.read(address + 1500, &mut content).unwrap();
    assert_ne!(
        content,
        [0],
        "the test needs a frame that was read directly"
    );
    for page in [FRAMES, FRAMES + PIECE, driver.receive.used()] {
        assert!(changed.contains(&page), "{page:#x} in {changed:x?}");
    }
}

#[test]
fn a_buffer_without_room_for_the_header_stops_the_device() {
    for features in [0, MERGEABLE] {
        let (nic, tap) = nic();
        let (machine, _) = machine(&nic);
        let mut driver = Driver::new(&machine, &tap, features);
        if features == MERGEABLE {
            driver.offer([0], 12);
            assert_eq!(driver.device.status() & NEEDS_RESET, 0);
        }
        driver.offer([1], 11);
        assert_ne!(driver.device.status() & NEEDS_RESET, 0);
        // It works again after a reset.
        driver.reset();
        let mut driver = Driver::new(&machine, &tap, features);
        driver.offer([0], 2000);
        driver.arrive([frame(60, 1)]);
        assert_eq!(driver.received_frame(), Some(frame(60, 1)));
    }
}

#[test]
fn a_tap_that_is_gone_stops_the_device() {
    for error in [libc::EBADFD, libc::EBADF, libc::ENODEV, libc::ENXIO] {
        let (nic, tap) = nic();
        let (machine, _) = machine(&nic);
        let mut driver = Driver::new(&machine, &tap, 0);
        driver.offer([0], 2000);
        tap.network().read_errors.push_back(error);
        driver.settle();
        assert_ne!(driver.device.status() & NEEDS_RESET, 0);
        let error = failure(&machine);
        assert!(error.contains("the host returned an error"), "{error}");
    }
}

/// The error of one frame says nothing about the next ones.
#[test]
fn a_frame_that_cannot_be_read_is_dropped() {
    const LIMIT: usize = 64;
    let (nic, tap) = nic();
    let (machine, _) = machine(&nic);
    let mut dropped = 0;
    // The device uses a buffer of its own if the guest has offered too few.
    for features in [0, LARGE] {
        let mut driver = Driver::new(&machine, &tap, features);
        for round in 0..3 {
            // Those of the last round do not count, because a frame has come since.
            let errors = [libc::EIO, libc::EINVAL, libc::ENOMEM, libc::EFAULT];
            let errors = errors.into_iter().cycle().take(LIMIT - 1);
            tap.network().read_errors.extend(errors);
            driver.offer([round], 2000);
            assert_eq!(driver.received(), None);
            driver.arrive([frame(60, 1)]);
            assert_eq!(driver.received_frame(), Some(frame(60, 1)));
            dropped += LIMIT as u64 - 1;
            assert_eq!(nic.statistics().dropped_received, dropped);
        }
        // The same if the tap is never empty between the errors.
        driver.offer([3, 4], 2000);
        assert_eq!(driver.received(), None);
        for _ in 0..2 {
            let errors = [libc::EIO; LIMIT - 1].into_iter().chain([0]);
            tap.network().read_errors.extend(errors);
        }
        driver.arrive([frame(60, 2), frame(60, 3)]);
        assert_eq!(driver.received_frame(), Some(frame(60, 2)));
        assert_eq!(driver.received_frame(), Some(frame(60, 3)));
        dropped += 2 * (LIMIT as u64 - 1);
        assert_eq!(nic.statistics().dropped_received, dropped);
        assert_eq!(driver.device.status() & NEEDS_RESET, 0);
        driver.reset();
    }
    // Neither do those that have no frame between them, if the tap was empty in the meantime.
    let mut driver = Driver::new(&machine, &tap, 0);
    driver.offer([0], 2000);
    for _ in 0..3 {
        let errors = [libc::EIO; LIMIT - 1];
        tap.network().read_errors.extend(errors);
        driver.settle();
    }
    assert_eq!(driver.device.status() & NEEDS_RESET, 0);

    driver.reset();

    // Without a limit, the device would only be busy with this. The next driver has a new one.
    // The errors are there from its start, so the tap is never empty in between.
    for _ in 0..2 {
        let reads = tap.network().reads;
        tap.network().read_errors.extend([libc::EIO; 10 * LIMIT]);
        let mut driver = Driver::new(&machine, &tap, 0);
        driver.offer([0], 2000);
        assert_ne!(driver.device.status() & NEEDS_RESET, 0);
        assert_eq!(tap.network().reads - reads, LIMIT);
        driver.reset();
        tap.network().read_errors.clear();
    }
    assert!(failure(&machine).contains("the host returned an error"));
    let mut driver = Driver::new(&machine, &tap, 0);
    driver.offer([0], 2000);
    tap.network().read_errors.push_back(libc::EIO);
    driver.arrive([frame(60, 1)]);
    assert_eq!(driver.received_frame(), Some(frame(60, 1)));
}

#[test]
fn after_a_reset_everything_is_new() {
    let (nic, tap) = nic();
    let (machine, _) = machine(&nic);
    tap.network().incoming.push_back(frame(60, 0));
    for round in 0..3 {
        // The next driver chooses something else.
        let mut driver = Driver::new(&machine, &tap, LARGE);
        assert!(tap.network().incoming.is_empty(), "an old frame is left");
        driver.offer(0..3, 1000);
        assert_eq!(driver.received(), None);
        // One frame waits for buffers, one is in the tap, and one of the guest waits for room.
        driver.arrive([large_frame(5000, 1), frame(60, 2)]);
        tap.network().room = 0;
        driver.send(0, &frame(60, 3), &[]);
        assert_eq!(driver.sent(), []);
        driver.reset();
        tap.network().room = usize::MAX;

        let mut driver = Driver::new(&machine, &tap, 0);
        driver.offer([0], 2000);
        assert_eq!(driver.received(), None);
        assert_eq!(driver.outgoing(), Vec::<Vec<u8>>::new());
        driver.arrive([frame(60, round)]);
        assert_eq!(driver.received_frame(), Some(frame(60, round)));
        driver.send(0, &frame(60, round), &[]);
        assert_eq!(driver.sent(), [0]);
        assert_eq!(driver.outgoing(), [frame(60, round)]);
        driver.reset();
    }
}

#[test]
fn the_tap_has_the_offloads_that_the_driver_has_chosen() {
    let limit = OffloadLimit::new();
    let (nic, tap) = nic_with(limit.clone());
    let (machine, _) = machine(&nic);
    let set = |checksum, tcp4, tcp6| Offloads {
        checksum,
        tcp4,
        tcp6,
    };
    let all = GUEST_CHECKSUM | GUEST_TSO4 | 1 << 8;
    // Those of the other direction have no effect. The last column says whether the host is
    // asked at all.
    for (features, expected, is_new) in [
        (all, set(true, true, true), true),
        (all, set(true, true, true), false),
        (GUEST_CHECKSUM, set(true, false, false), true),
        (HOST_CHECKSUM | HOST_TSO4, set(false, false, false), true),
        (0, set(false, false, false), false),
        (GUEST_CHECKSUM | GUEST_TSO4, set(true, true, false), true),
        (GUEST_CHECKSUM | 1 << 8, set(true, false, true), true),
    ] {
        let before = tap.network().offloads.len();
        // More changes than the limit allows at once would only take longer.
        limit.clear_for_test();
        Driver::new(&machine, &tap, features).reset();
        let network = tap.network();
        assert_eq!(network.offloads.last(), Some(&expected));
        assert_eq!(network.offloads.len() - before, usize::from(is_new));
    }
}

#[test]
fn a_stop_returns_what_waits_and_loses_nothing() {
    let (nic, tap) = nic();
    let (machine, mut devices) = machine(&nic);
    let mut driver = Driver::new(&machine, &tap, LARGE);
    driver.offer(0..3, 1000);
    driver.arrive([large_frame(5000, 1)]);
    tap.network().room = 0;
    driver.send(0, &frame(60, 2), &[]);
    driver.send(1, &frame(60, 3), &[]);

    let stopped = devices.stop(TIMEOUT).unwrap();
    for state in &machine.functions[0].queue_states()[..2] {
        // All requests are still in the ring.
        let state = state.as_ref().unwrap();
        assert_eq!(state.position.next_available, 0);
        assert_eq!((&state.put_back[..], &state.ended[..]), (&[][..], &[][..]));
    }
    // Nothing happens until it continues.
    tap.network().room = usize::MAX;
    let reads = tap.network().reads;
    driver.offer(3..7, 1000);
    std::thread::sleep(WATCH);
    assert_eq!(tap.network().reads, reads);
    assert_eq!((driver.received(), driver.sent()), (None, vec![]));
    assert!(driver.outgoing().is_empty());

    drop(stopped);
    driver.settle();
    assert_eq!(driver.received_frame(), Some(large_frame(5000, 1)));
    assert_eq!(driver.sent(), [0, 1]);
    assert_eq!(driver.outgoing(), [frame(60, 2), frame(60, 3)]);
}

#[test]
fn the_link_can_be_down() {
    let (nic, tap) = nic();
    let (machine, _) = machine(&nic);
    let mut driver = Driver::new(&machine, &tap, LARGE);
    let device = driver.device;
    let status = || device.read16(pci::CONFIG + 6);
    driver.offer(0..3, 1000);
    driver.arrive([large_frame(5000, 1)]);
    tap.network().room = 0;
    driver.send(0, &frame(60, 2), &[]);
    assert_eq!(driver.sent(), []);
    device.messages();

    assert!(nic.has_link());
    nic.set_link(true);
    assert_eq!((status(), device.messages()), (1, vec![]));
    for round in 0..2 {
        nic.set_link(false);
        driver.settle();
        assert!(!nic.has_link());
        assert_eq!(status(), 0);
        assert!(device.messages().contains(&0x40), "no interrupt");
        // The frame that has waited, and all others, are dropped.
        tap.network().room = usize::MAX;
        driver.send(1, &frame(60, 3), &[]);
        let expected: &[u32] = if round == 0 { &[0, 1] } else { &[1] };
        assert_eq!(driver.sent(), expected);
        assert!(driver.outgoing().is_empty());
        let reads = tap.network().reads;
        driver.arrive([frame(60, 4)]);
        assert_eq!(tap.network().reads, reads);

        nic.set_link(true);
        driver.settle();
        assert_eq!(status(), 1);
        assert!(device.messages().contains(&0x40), "no interrupt");
        assert_eq!(driver.received(), None, "an old frame");
        driver.arrive([frame(60, 5)]);
        assert_eq!(driver.received_frame(), Some(frame(60, 5)));
        driver.send(2, &frame(60, 6), &[]);
        assert_eq!(driver.sent(), [2]);
        assert_eq!(driver.outgoing(), [frame(60, 6)]);
    }
}

/// The device has not run in the meantime, so it never sees that the link was down.
#[test]
fn what_arrives_while_the_link_is_down_for_a_moment_is_dropped() {
    let (nic, tap) = nic();
    let (machine, _) = machine(&nic);
    let mut driver = Driver::new(&machine, &tap, 0);
    driver.offer([0], 2000);
    for round in 0..200 {
        nic.set_link(false);
        tap.network().incoming.push_back(frame(60, 1));
        nic.set_link(true);
        driver.settle();
        assert_eq!(driver.received(), None, "{round}");
        assert!(tap.network().incoming.is_empty());
        assert_eq!(nic.statistics().dropped_received, round + 1);
    }
    driver.arrive([frame(60, 2)]);
    assert_eq!(driver.received_frame(), Some(frame(60, 2)));
}

/// The device has read the frame already, so it is not in the tap any more.
#[test]
fn a_frame_that_waits_for_buffers_is_dropped_with_the_link() {
    let (nic, tap) = nic();
    let (machine, _) = machine(&nic);
    let mut driver = Driver::new(&machine, &tap, LARGE);
    driver.offer(0..3, 1000);
    driver.arrive([large_frame(5000, 1)]);
    assert!(tap.network().incoming.is_empty());
    nic.set_link(false);
    driver.settle();
    nic.set_link(true);
    driver.settle();
    // More than enough for it.
    driver.offer(3..80, 1000);
    assert_eq!(driver.received(), None);
    driver.arrive([frame(60, 2)]);
    assert_eq!(driver.received_frame(), Some(frame(60, 2)));
}

/// The driver sends no notification, and nothing happens in the tap.
#[test]
fn a_change_of_the_link_wakes_the_device() {
    let (nic, tap) = nic();
    let (machine, _) = machine(&nic);
    let mut driver = Driver::new(&machine, &tap, 0);
    tap.network().room = 0;
    driver.send(0, &frame(60, 1), &[]);
    assert_eq!(driver.sent(), []);
    nic.set_link(false);
    assert_eq!(driver.transmit.wait_for_used(), (0, 0));
}

/// The cable belongs to the operator, so neither a reset nor another VM connects it.
#[test]
fn a_new_device_has_the_old_link() {
    let (nic, tap) = nic();
    nic.set_link(false);
    for _ in 0..2 {
        let (machine, _) = machine(&nic);
        for _ in 0..2 {
            // Without a link, the test cannot see the start.
            let mut driver = Driver::start(machine.first(), &tap, 0, 256);
            assert_eq!(driver.device.read16(pci::CONFIG + 6), 0);
            driver.offer([0], 2000);
            driver.arrive([frame(60, 0)]);
            assert_eq!(driver.received(), None);
            driver.reset();
        }
        nic.set_link(true);
        let mut driver = Driver::new(&machine, &tap, 0);
        driver.offer([0], 2000);
        driver.arrive([frame(60, 1)]);
        assert_eq!(driver.received_frame(), Some(frame(60, 1)));
        nic.set_link(false);
    }
}

/// The state of the device is not in what is saved, so a restored VM would lose frames and
/// settings without notice.
#[test]
fn a_vm_with_an_interface_cannot_be_saved() {
    let (nic, _tap) = nic();
    let (machine, mut devices) = machine(&nic);
    let _stopped = devices.stop(TIMEOUT).unwrap();
    let error = machine.handle.pci_state();
    assert_eq!(error, Err(PciNotSaved::NotSaveable { slot: SLOT }));
}

/// The old VM may still use the same tap, so nothing may change there.
#[test]
fn a_restore_with_an_interface_is_refused_before_it_changes_the_tap() {
    let (other, mut devices) = Machine::with_devices([rng()]);
    let device = other.first();
    device.enable_pci();
    device.negotiate(VERSION_1);
    device.enable_queue(0, 8);
    device.set_status(ACKNOWLEDGE | DRIVER | FEATURES_OK | DRIVER_OK);
    let _stopped = devices.stop(TIMEOUT).unwrap();
    let saved = Saved::of(&other);

    let (nic, tap) = nic();
    let thread = DeviceThread::with_nics([&nic]).unwrap();
    let Err(error) = Machine::build_on(&thread, [build(&nic)], Some(&saved)) else {
        panic!("the state is not the one of an interface");
    };
    assert_eq!(error, PciNotRestored::NotSaveable { slot: SLOT });
    assert!(tap.network().offloads.is_empty());
    assert_eq!(tap.network().reads, 0);
}

/// While nobody can stop the frames of the network, the guest can still send.
#[test]
fn a_flood_does_not_stop_the_other_queue() {
    let (nic, tap) = nic();
    let (machine, _) = machine(&nic);
    let mut driver = Driver::new(&machine, &tap, 0);
    driver.offer([0], 2000);
    // Otherwise the end could wait forever for the device.
    let _end = OnDrop(|| tap.is_flooded.store(false, Ordering::SeqCst));
    tap.is_flooded.store(true, Ordering::SeqCst);
    driver.device.notify(RECEIVE);
    wait_until("the flood", || nic.statistics().dropped_received > 1000);
    for head in 0..10 {
        driver.prepare(head, &frame(60, 1), &[]);
        driver.transmit.offer(head);
        driver.device.notify(TRANSMIT);
        assert_eq!(driver.transmit.wait_for_used(), (head.into(), 0));
    }
}

/// One system call cannot take all pieces of the buffers.
#[test]
fn buffers_can_have_more_pieces_than_a_system_call() {
    const PIECES: u16 = 256;
    let (nic, tap) = nic();
    let (machine, _) = machine(&nic);
    let mut driver = Driver::new(&machine, &tap, LARGE);
    for index in 0..PIECES {
        let is_last = index == PIECES - 1;
        let mut bytes = [0; 16];
        let address = Driver::buffer(0) + u64::from(index) * 16;
        bytes[..8].copy_from_slice(&address.to_le_bytes());
        bytes[8] = 16;
        bytes[12] = (if is_last { WRITE } else { WRITE | NEXT }) as u8;
        bytes[14..].copy_from_slice(&(index + 1).to_le_bytes());
        let descriptor = driver.receive.descriptors() + u64::from(index) * 16;
        driver.memory().guest_write(descriptor, &bytes);
    }
    // The same RAM each time, without the first 16 bytes of the one before. The longest frame
    // needs 17 of them.
    (0..24).for_each(|head| driver.receive.offer(head));
    driver.arrive([frame(60, 1)]);
    assert_eq!(driver.received_frame(), Some(frame(60, 1)));
    driver.arrive([large_frame(5000, 2)]);
    assert_eq!(driver.receive.wait_for_used(), (1, 4080));
    assert_eq!(driver.receive.wait_for_used(), (2, 12 + 5000 - 4080));
    driver.arrive([frame(1500, 3)]);
    assert_eq!(driver.receive.wait_for_used(), (3, 12 + 1500));
    let mut content = vec![0; 1500];
    let address = Driver::buffer(0) + 3 * 16 + 12;
    driver.memory().read(address, &mut content).unwrap();
    assert_eq!(content, frame(1500, 3)[12..]);
}

/// Whether a guest gets a frame, if each of its buffers has `len` bytes.
fn must_arrive(frame: &[u8], features: u64, size: u16, len: u32) -> bool {
    let offloads = Offloads {
        checksum: features & GUEST_CHECKSUM != 0,
        tcp4: features & GUEST_TSO4 != 0,
        tcp6: false,
    };
    let Some(header) = frame.first_chunk() else {
        return false;
    };
    let checked = check_received(header, frame.len() - HEADER, offloads);
    let Some(checked) = checked else {
        return false;
    };
    // All buffers of the queue together.
    let count = if features & MERGEABLE != 0 { size } else { 1 };
    let room = usize::from(count) * len as usize;
    frame.len() <= room && (frame.len() <= HEADER + 1518 || is_large(&checked))
}

/// Random frames, buffers and stops. The guest gets the frames unchanged and in their order, and
/// all that it can get. In the end nothing is stuck.
fn run(seed: u64, rounds: u32) {
    println!("seed {seed:#x}");
    let random = &mut Random(seed);
    let limit = OffloadLimit::new();
    let (nic, tap) = nic_with(limit.clone());
    let (machine, mut devices) = machine(&nic);
    for _ in 0..rounds {
        limit.clear_for_test();
        let mergeable = random.one_in(2);
        let mut features = if mergeable { MERGEABLE } else { 0 };
        if random.one_in(2) {
            features |= LARGE & !MERGEABLE;
        }
        if random.one_in(2) {
            features |= EVENT_INDEX;
        }
        let size = 1 << random.within(2..9);
        let mut driver = Driver::with_size(&machine, &tap, features, size);
        let mut free: Vec<_> = (0..size).collect();
        let mut expected = VecDeque::new();
        let len = [12, 60, 1000, 1530, 4096][random.within(0..5) as usize];
        let (mut offered, mut sent) = (0, Vec::new());
        for _ in 0..random.within(0..60) {
            match random.within(0..5) {
                0 => {
                    let count = free.len().min(random.within(1..20) as usize);
                    let heads = free.split_off(free.len() - count);
                    driver.offer(heads, len);
                    offered += count;
                }
                1 | 2 => {
                    let len = match random.within(0..4) {
                        0 => random.within(0..70_000),
                        1 => random.within(1400..1600),
                        _ => random.within(0..200),
                    } as usize;
                    let mut frame = if random.one_in(2) {
                        large_frame(len.max(60), random.next() as u8)
                    } else {
                        frame(len, random.next() as u8)
                    };
                    if random.one_in(4) {
                        let at = random.within(0..12) as usize;
                        frame[at] = random.next() as u8;
                    }
                    expected.push_back(frame.clone());
                    driver.arrive([frame]);
                }
                3 => {
                    let frame = frame(60, random.next() as u8);
                    tap.network().room = random.within(0..3) as usize;
                    if sent.len() < size.into() {
                        driver.send(sent.len() as u16, &frame, &[]);
                        sent.push(frame);
                    }
                }
                _ => {
                    let _stopped = devices.stop(TIMEOUT).unwrap();
                    let states = machine.functions[0].queue_states();
                    for state in states.iter().flatten() {
                        assert_eq!(state.ended, []);
                    }
                }
            }
            driver.settle();
            while let Some((received, lens)) = driver.received() {
                // Whatever was before it was dropped.
                loop {
                    let next: Vec<u8> = expected.pop_front().expect("the frame is unknown");
                    if must_arrive(&next, features, size, len) {
                        // The header is checked elsewhere.
                        assert!(next[12..] == received[12..]);
                        break;
                    }
                }
                offered -= lens.len();
                assert!(mergeable || lens.len() == 1);
            }
        }
        assert_eq!(driver.device.status() & NEEDS_RESET, 0);
        assert!(offered <= size.into());
        // One can wait in the device.
        let left = tap.network().incoming.len() + 1;
        while expected.len() > left {
            let next: Vec<u8> = expected.pop_front().unwrap();
            assert!(!must_arrive(&next, features, size, len), "a frame is lost");
        }
        tap.network().room = usize::MAX;
        driver.settle();
        assert_eq!(driver.sent().len(), sent.len());
        assert_eq!(driver.outgoing(), sent);
        driver.reset();

        // The device still works.
        limit.clear_for_test();
        let mut driver = Driver::with_size(&machine, &tap, features, size);
        driver.offer([0], 4096);
        driver.arrive([frame(1000, 1)]);
        assert_eq!(driver.received_frame(), Some(frame(1000, 1)));
        driver.reset();
    }
    let statistics = nic.statistics();
    println!("{statistics:?}");
    assert!(statistics.received > u64::from(rounds) && statistics.dropped_received > 0);
}

#[test]
fn random_frames_and_buffers() {
    run(0x33, 60);
}

/// As in the module `random`.
#[test]
#[ignore = "takes minutes"]
fn random_frames_and_buffers_long() {
    let time = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let seed = time.unwrap().as_nanos() as u64;
    (0..20).for_each(|i| run(seed + i, 500));
}

#[track_caller]
fn failure(machine: &Machine) -> String {
    match machine.events.lock().unwrap().recv_timeout(TIMEOUT) {
        Ok(Event::DeviceFailed { slot: SLOT, error }) => error,
        other => panic!("{other:?}"),
    }
}
