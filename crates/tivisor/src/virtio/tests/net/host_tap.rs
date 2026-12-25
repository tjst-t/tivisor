//! Real tap devices. `scripts/tap-tests.sh` creates them and runs these tests.
//!
//! What the test writes to `tap2` arrives at `tap1`, which the device has, and the other way
//! round. Both have an MTU of 9000. `tap3` and `tap4` are the same, but what goes to `tap4`
//! is slow.

use std::fs::OpenOptions;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;

use super::socket::Network;
use super::*;
use crate::virtio::net::HostTap;

const LARGE_MTU: u16 = 9000;
/// Marks the frames of the tests, because the host sends some too.
const ETHERTYPE: [u8; 2] = [0x88, 0xb5];
const IP: [u8; 2] = [8, 0];

/// Opens an existing tap.
fn open(name: &str, flags: libc::c_int) -> OwnedFd {
    let mut file = None;
    // The threads of the last test need a moment to close it.
    wait_until("the tap", || {
        let result = try_open(name, flags);
        if let Err(e) = &result {
            assert_eq!(
                e.raw_os_error(),
                Some(libc::EBUSY),
                "{e}, use scripts/tap-tests.sh"
            );
        }
        file = result.ok();
        file.is_some()
    });
    file.unwrap()
}

fn try_open(name: &str, flags: libc::c_int) -> io::Result<OwnedFd> {
    let mut options = OpenOptions::new();
    let options = options
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK);
    let file = options.open("/dev/net/tun")?;
    // SAFETY: all bytes of this structure can be zero.
    let mut request: libc::ifreq = unsafe { std::mem::zeroed() };
    for (to, from) in request.ifr_name.iter_mut().zip(name.bytes()) {
        *to = from as libc::c_char;
    }
    request.ifr_ifru.ifru_flags = flags as libc::c_short;
    // SAFETY: the kernel uses only the structure.
    let result = unsafe { libc::ioctl(file.as_raw_fd(), libc::TUNSETIFF, &raw mut request) };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(file.into())
}

const FLAGS: libc::c_int = libc::IFF_TAP | libc::IFF_NO_PI | libc::IFF_VNET_HDR;

fn options() -> NicOptions {
    NicOptions {
        mac: MAC,
        mtu: LARGE_MTU,
    }
}

/// The device has `tap1`, and the test has `tap2`.
fn connected() -> (Nic, Network) {
    connected_by(["tap1", "tap2"])
}

fn connected_by([ours, theirs]: [&str; 2]) -> (Nic, Network) {
    let nic = Nic::new(open(ours, FLAGS), options(), OffloadLimit::new()).unwrap();
    let tap = HostTap::new(Arc::new(open(theirs, FLAGS))).unwrap();
    (nic, Network(tap))
}

/// A frame of a protocol that the host does not know.
fn test_frame(len: usize, seed: u8) -> Vec<u8> {
    let mut frame = frame(len, seed);
    frame[HEADER..][..6].fill(0xff);
    frame[HEADER + 6..][..6].copy_from_slice(&[0x52, 0x54, 0, 9, 9, seed & 0x7f]);
    frame[HEADER + 12..][..2].copy_from_slice(&ETHERTYPE);
    frame
}

/// The sum that IP and TCP use, without the last inversion.
fn sum(data: &[u8], start: u32) -> u16 {
    let words = data
        .chunks(2)
        .map(|word| u32::from(word[0]) << 8 | word.get(1).map_or(0, |&b| b.into()));
    let mut sum = words.sum::<u32>() + start;
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    sum as u16
}

/// A TCP segment for IPv4 with `len` bytes of data, whose checksum and division are left to
/// others if `segment` is not 0.
fn tcp_frame(len: usize, segment: u16, seed: u8) -> Vec<u8> {
    let mut frame = test_frame(54 + len, seed);
    frame[HEADER + 12..][..2].copy_from_slice(&IP);
    let ip = &mut frame[HEADER + 14..];
    ip[..40].fill(0);
    ip[0] = 0x45;
    ip[2..4].copy_from_slice(&((40 + len) as u16).to_be_bytes());
    ip[8] = 64;
    ip[9] = 6;
    ip[12..20].copy_from_slice(&[10, 9, 0, 1, 10, 9, 0, 2]);
    let check = !sum(&ip[..20], 0);
    ip[10..12].copy_from_slice(&check.to_be_bytes());
    let (header, tcp) = ip.split_at_mut(20);
    tcp[..4].copy_from_slice(&[0, 80, 0, 80]);
    tcp[12] = 5 << 4;
    tcp[13] = 0x10; // ACK
    let pseudo = sum(&header[12..], 6 + 20 + len as u32);
    if segment == 0 {
        let check = !sum(tcp, pseudo.into());
        tcp[16..18].copy_from_slice(&check.to_be_bytes());
    } else {
        tcp[16..18].copy_from_slice(&pseudo.to_be_bytes());
        let [low, high] = segment.to_le_bytes();
        frame[..10].copy_from_slice(&[1, 1, 54, 0, low, high, 34, 0, 16, 0]);
    }
    frame
}

/// Whether the checksum of TCP is complete and right.
fn is_complete(frame: &[u8]) -> bool {
    let ip = &frame[HEADER + 14..];
    let len = usize::from(u16::from_be_bytes([ip[2], ip[3]]));
    let pseudo = sum(&ip[12..20], 6 + len as u32 - 20);
    frame[0] & 1 == 0 && sum(&ip[20..len], pseudo.into()) == 0xffff
}

fn is_of_test(frame: &[u8]) -> bool {
    frame.len() >= HEADER + 14
        && [ETHERTYPE, IP]
            .iter()
            .any(|kind| frame[HEADER + 12..][..2] == *kind)
}

/// The driver without a [`FakeTap`]. The device thread does all of the work.
struct RealDriver<'a> {
    device: Device<'a>,
    receive: DriverQueue,
    transmit: DriverQueue,
    free: Vec<u16>,
}

impl<'a> RealDriver<'a> {
    fn new(machine: &'a Machine, features: u64) -> Self {
        let device = machine.first();
        device.enable_pci();
        device.enable_msix();
        device.negotiate(VERSION_1 | features);
        let receive = device.enable_queue(RECEIVE, 256);
        let transmit = device.enable_queue(TRANSMIT, 256);
        device.set_status(ACKNOWLEDGE | DRIVER | FEATURES_OK | DRIVER_OK);
        let mut driver = Self {
            device,
            receive,
            transmit,
            free: (0..200).collect(),
        };
        driver.offer(100);
        driver
    }

    fn offer(&mut self, count: usize) {
        for head in self.free.drain(..count) {
            self.receive
                .descriptor(head, Driver::buffer(head), PIECE as u32, WRITE);
            self.receive.offer(head);
        }
        self.device.notify(RECEIVE);
    }

    /// The next frame that is from the test. Offers its buffers again.
    fn received(&mut self) -> Option<Vec<u8>> {
        while self.receive.used_index() != self.receive.next_used {
            let mut frame = Vec::new();
            let mut left = 1;
            while left != 0 {
                let (head, len) = self.receive.wait_for_used();
                let start = frame.len();
                frame.resize(start + len as usize, 0);
                let address = Driver::buffer(head as u16);
                self.device
                    .machine
                    .memory
                    .read(address, &mut frame[start..])
                    .unwrap();
                if start == 0 {
                    left = u16::from_le_bytes([frame[10], frame[11]]);
                    frame[10..12].fill(0);
                }
                left -= 1;
                self.free.push(head as u16);
                self.offer(1);
            }
            if is_of_test(&frame) {
                return Some(frame);
            }
        }
        None
    }

    fn wait_for_frame(&mut self) -> Vec<u8> {
        let mut frame = None;
        wait_until("a frame for the guest", || {
            frame = self.received();
            frame.is_some()
        });
        frame.unwrap()
    }

    fn send(&mut self, frame: &[u8]) {
        let memory = &self.device.machine.memory;
        memory.guest_write(SENT_FRAMES, frame);
        self.transmit
            .descriptor(0, SENT_FRAMES, frame.len() as u32, 0);
        self.transmit.offer(0);
        self.device.notify(TRANSMIT);
        assert_eq!(self.transmit.wait_for_used(), (0, 0));
    }
}

impl Network {
    fn wait_for_frame(&self) -> Vec<u8> {
        let mut frame = None;
        wait_until("a frame from the guest", || {
            frame = self.receive().filter(|frame| is_of_test(frame));
            frame.is_some()
        });
        frame.unwrap()
    }
}

/// Sends frames until one arrives, and then receives all of them. Before that, the device can
/// drop those from before its start, and the host those from before the start of the tap.
fn connect(driver: &mut RealDriver<'_>, network: &Network) {
    let mut last = 0;
    wait_until("the connection", || {
        last += 1;
        assert!(network.send(&mut test_frame(60, last)));
        std::thread::sleep(Duration::from_millis(10));
        driver.received().is_some()
    });
    let mut end = test_frame(61, 0);
    assert!(network.send(&mut end));
    while driver.wait_for_frame() != end {}
}

#[test]
#[ignore = "run by scripts/tap-tests.sh"]
fn frames_pass_through_a_real_tap() {
    let (nic, network) = connected();
    for features in [MERGEABLE, LARGE, MERGEABLE] {
        let (machine, _) = machine(&nic);
        for round in 0..3 {
            let mut driver = RealDriver::new(&machine, features);
            connect(&mut driver, &network);
            for len in [60, 1514, 4084, 4085, 9014] {
                let mut frame = test_frame(len, round);
                assert!(network.send(&mut frame));
                assert_eq!(driver.wait_for_frame(), frame, "{len}");
                driver.send(&frame);
                assert_eq!(network.wait_for_frame(), frame, "{len}");
            }
            driver.device.reset();
        }
    }
    let statistics = nic.statistics();
    assert_eq!(statistics.dropped_sent, 0, "{statistics:?}");
}

/// The host does what the guest cannot do, and nothing else.
#[test]
#[ignore = "run by scripts/tap-tests.sh"]
fn the_host_divides_segments_for_a_guest_that_cannot() {
    const LEN: usize = 40_000;
    let (nic, network) = connected();
    let (machine, _) = machine(&nic);
    for (features, segments, is_partial) in [
        (LARGE, 1, true),
        (MERGEABLE | GUEST_CHECKSUM, LEN.div_ceil(1000), true),
        (MERGEABLE, LEN.div_ceil(1000), false),
        (LARGE, 1, true),
    ] {
        let mut driver = RealDriver::new(&machine, features);
        connect(&mut driver, &network);
        let mut large = tcp_frame(LEN, 1000, 1);
        assert!(network.send(&mut large));
        let mut data = Vec::<u8>::new();
        for index in 0..segments {
            let frame = driver.wait_for_frame();
            assert_eq!(frame[HEADER + 12..][..2], IP, "{features:#x} {index}");
            if !is_partial {
                assert!(is_complete(&frame), "{features:#x} {index}");
            }
            data.extend(&frame[HEADER + 54..]);
        }
        assert!(data == large[HEADER + 54..], "{features:#x}");

        if features == LARGE {
            driver.send(&large);
            assert!(network.wait_for_frame() == large);
        }
        driver.device.reset();
    }
}

/// A frame that does not fit is dropped as a whole. The guest never sees a part of it.
#[test]
#[ignore = "run by scripts/tap-tests.sh"]
fn a_frame_that_does_not_fit_is_never_cut() {
    let (nic, network) = connected();
    let (machine, _) = machine(&nic);
    // One buffer of 4096 bytes for each frame.
    let mut driver = RealDriver::new(&machine, 0);
    connect(&mut driver, &network);
    for round in 0..50 {
        let before = nic.statistics().dropped_received;
        for len in [4085, 9014, 5000] {
            assert!(network.send(&mut test_frame(len, round)));
        }
        let mut fits = test_frame(4084, round);
        assert!(network.send(&mut fits));
        assert_eq!(driver.wait_for_frame(), fits);
        assert!(nic.statistics().dropped_received >= before + 3);
    }
}

/// The device gives the frames of the guest back only when the host has taken them.
#[test]
#[ignore = "run by scripts/tap-tests.sh"]
fn a_full_tap_has_room_again_later() {
    let (nic, network) = connected_by(["tap3", "tap4"]);
    // The tap is full when this many bytes have not left the host.
    let size: libc::c_int = 1;
    // SAFETY: the kernel only reads the number.
    let result =
        unsafe { libc::ioctl(nic.file().as_raw_fd(), libc::TUNSETSNDBUF, &raw const size) };
    assert_eq!(result, 0, "{}", io::Error::last_os_error());
    let (machine, _) = machine(&nic);
    let mut driver = RealDriver::new(&machine, MERGEABLE);
    connect(&mut driver, &network);
    let frame = test_frame(9014, 1);
    machine.memory.guest_write(SENT_FRAMES, &frame);
    let mut waited = 0;
    for _ in 0..20 {
        for head in 0..32 {
            let len = frame.len() as u32;
            driver.transmit.descriptor(head, SENT_FRAMES, len, 0);
            driver.transmit.offer(head);
        }
        driver.device.notify(TRANSMIT);
        // If this thread has to wait for a CPU here, the round shows nothing.
        let used = driver
            .transmit
            .used_index()
            .wrapping_sub(driver.transmit.next_used);
        waited += usize::from(used < 31);
        for _ in 0..32 {
            assert_eq!(network.wait_for_frame(), frame);
        }
        for head in 0..32 {
            assert_eq!(driver.transmit.wait_for_used(), (head, 0));
        }
    }
    println!(
        "the tap was full in {waited} of 20 rounds, {:?}",
        nic.statistics()
    );
    assert_ne!(waited, 0, "the test shows nothing");
}

#[test]
#[ignore = "run by scripts/tap-tests.sh"]
fn a_tap_with_the_wrong_flags_is_refused() {
    let new = |file| Nic::new(file, options(), OffloadLimit::new()).err();
    let error = new(open("tap1", FLAGS & !libc::IFF_VNET_HDR));
    let error = error.unwrap().to_string();
    assert!(error.contains("IFF_VNET_HDR is missing"), "{error}");
    // Without an interface.
    let mut options = OpenOptions::new();
    let options = options
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK);
    let file = options.open("/dev/net/tun").unwrap();
    assert!(matches!(new(file.into()), Some(NicError::NotATap)));
    assert!(new(open("tap1", FLAGS)).is_none());
}
