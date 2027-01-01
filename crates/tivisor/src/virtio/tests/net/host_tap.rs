//! Real tap devices. `scripts/tap-tests.sh` creates them and runs these tests.
//!
//! What the test writes to `tap2` arrives at `tap1`, which the device has, and the other way
//! round. Both have an MTU of 9000. `tap3` and `tap4` are the same, but what goes to `tap4`
//! is slow.

use std::fs::OpenOptions;
use std::net::TcpListener;
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::fs::OpenOptionsExt;

use super::saved::{DriverQueues, Restored, save};
use super::socket::net_guest::{self, CLIENT, Guest, Prepared};
use super::socket::{Network, SavedGuest, add_nic};
use super::*;
use crate::device_files::{DeviceFiles, NotRegistered};
use crate::host::Host;
use crate::hotplug::{Cleaner, NewDevice, NotReady};
use crate::isolation::tests::alone;
use crate::isolation::{Isolation, Uses};
use crate::received;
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

/// As whoever starts a VM opens it.
pub(crate) fn open_tap(name: &str) -> OwnedFd {
    open(name, FLAGS)
}

/// The same. It fails if anybody has the tap.
pub(crate) fn open_now(name: &str) -> io::Result<OwnedFd> {
    try_open(name, FLAGS)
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
    let tap = Arc::new(open(theirs, FLAGS).into());
    let tap = HostTap::new(tap, || Ok::<_, NicError>(())).unwrap();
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

/// Another VM can still use the tap while the new one is prepared. So neither its header nor its
/// offloads change before the device continues.
#[test]
#[ignore = "run by scripts/tap-tests.sh"]
fn a_restore_changes_the_tap_only_when_the_device_continues() {
    const LEN: usize = 40_000;
    /// The length of the header without the number of buffers.
    static SHORT: libc::c_int = 10;
    let (old, network) = connected();
    let (machine, devices) = machine(&old);
    let mut driver = RealDriver::new(&machine, LARGE);
    connect(&mut driver, &network);
    let RealDriver {
        receive,
        transmit,
        free,
        ..
    } = driver;
    let queues = DriverQueues {
        receive,
        transmit,
        control: None,
    };
    let snapshot = save(machine, devices);

    // Values that no device uses, so that every change shows.
    let file = old.file().as_raw_fd();
    // SAFETY: the kernel only reads the number, and the other call has no memory operand.
    let results = unsafe {
        [
            libc::ioctl(file, libc::TUNSETVNETHDRSZ, &raw const SHORT),
            libc::ioctl(file, libc::TUNSETOFFLOAD, 0),
        ]
    };
    assert_eq!(results, [0; 2], "{}", io::Error::last_os_error());
    let copy = || old.file().try_clone().unwrap();
    let nic = Nic::for_restore(copy(), options(), OffloadLimit::new()).unwrap();
    // The first one ends before it continues.
    snapshot.restore(&nic).unwrap().machine.end();
    let Restored {
        machine, waiting, ..
    } = snapshot.restore(&nic).unwrap();

    let mut len: libc::c_int = 0;
    // SAFETY: the kernel only writes the number.
    let result = unsafe { libc::ioctl(file, libc::TUNGETVNETHDRSZ, &raw mut len) };
    assert_eq!((result, len), (0, SHORT));
    // The host still divides the segment, because no offload is set.
    let mut large = tcp_frame(LEN, 1000, 1);
    assert!(network.send(&mut large));
    let reader = Network(HostTap::without_changes(Arc::new(copy().into())).unwrap());
    let mut left = LEN;
    while left != 0 {
        let mut frame = None;
        wait_until("a segment", || {
            frame = reader.receive().filter(|frame| frame[22..24] == IP);
            frame.is_some()
        });
        let data = frame.unwrap().len() - SHORT as usize - 54;
        assert!(data <= 1000, "{data}");
        left -= data;
    }

    waiting.resume_for_test();
    let (device, queues) = (machine.first(), queues.moved_queues(&machine));
    let mut driver = RealDriver {
        device,
        receive: queues.receive,
        transmit: queues.transmit,
        free,
    };
    connect(&mut driver, &network);
    assert!(network.send(&mut large));
    let frame = driver.wait_for_frame();
    assert!(frame[HEADER + 54..] == large[HEADER + 54..]);
    driver.send(&large);
    assert!(network.wait_for_frame() == large);
}

/// A tap that was deleted, or never had an interface, is found before anything changes.
#[test]
#[ignore = "run by scripts/tap-tests.sh"]
fn a_restore_checks_the_tap() {
    let new = |file| Nic::for_restore(file, options(), OffloadLimit::new()).err();
    let mut options = OpenOptions::new();
    let options = options
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK);
    let file = options.open("/dev/net/tun").unwrap();
    assert!(matches!(new(file.into()), Some(NicError::NoInterface)));
    let error = new(open("tap1", FLAGS & !libc::IFF_VNET_HDR)).unwrap();
    assert!(
        error.to_string().contains("IFF_VNET_HDR is missing"),
        "{error}"
    );
    assert!(new(open("tap1", FLAGS)).is_none());
}

/// Linux moves again and again while it exchanges data with the host, and keeps its connections.
/// Neither side divides its data before or after the moves.
#[test]
#[ignore = "run by scripts/tap-tests.sh"]
fn linux_keeps_its_connections_with_the_host() {
    const CONNECTIONS: usize = 6;
    const MOVES: usize = 4;
    let listener = TcpListener::bind("10.0.0.1:5000").expect("use scripts/tap-tests.sh");
    let options = || NicOptions { mac: MAC, mtu: MTU };
    let first = Nic::new(open("tap0", FLAGS), options(), OffloadLimit::new()).unwrap();
    let guest = Guest::start(CLIENT, add_nic(&first));
    let mover = std::thread::spawn(move || {
        let (mut nic, mut guest) = (first, guest);
        let mut statistics = vec![];
        for _ in 0..MOVES {
            // It exists while the old VM still sends and receives.
            let file = nic.file().try_clone().unwrap();
            let new = Nic::for_restore(file, options(), OffloadLimit::new()).unwrap();
            let saved = SavedGuest::new(guest, &nic);
            statistics.push(nic.statistics());
            nic = new;
            let prepared = Prepared::new(CLIENT, add_nic(&nic));
            guest = saved.restore(Host::open().unwrap(), prepared);
        }
        (nic, guest, statistics)
    });
    let timeout = Duration::from_secs(600);
    for connection in 0..CONNECTIONS {
        listener.set_nonblocking(true).unwrap();
        let start = std::time::Instant::now();
        let stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(e) => assert_eq!(e.kind(), io::ErrorKind::WouldBlock, "{e}"),
            }
            assert!(start.elapsed() < timeout, "connection {connection}");
            std::thread::sleep(Duration::from_millis(1));
        };
        stream.set_nonblocking(false).unwrap();
        stream.set_read_timeout(Some(timeout)).unwrap();
        stream.set_write_timeout(Some(timeout)).unwrap();
        let result = net_guest::exchange(&stream);
        assert!(result.is_ok(), "connection {connection}: {result:?}");
    }
    let (nic, guest, mut statistics) = mover.join().unwrap();
    // It has started again since the last move.
    guest.wait_for_restart();
    guest.end(0);
    statistics.push(nic.statistics());
    println!("{statistics:?}");
    let sent: u64 = statistics.iter().map(|s| s.sent).sum();
    let received: u64 = statistics.iter().map(|s| s.received).sum();
    // As many frames as the data needs without large segments. The answers are included.
    let segments = (CONNECTIONS * net_guest::LEN / 1448) as u64;
    assert!(
        sent < segments / 2 && received < segments / 2,
        "{sent} {received} of {segments}"
    );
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
    assert!(matches!(new(file.into()), Some(NicError::NoInterface)));
    assert!(new(open("tap1", FLAGS)).is_none());
}

/// A network interface for a VM that runs already. The process has its restrictions, and the thread of
/// the check its list.
#[test]
#[ignore = "run by scripts/tap-tests.sh"]
fn a_new_tap_is_checked_in_a_restricted_process() {
    let test = "a_new_tap_is_checked_in_a_restricted_process";
    alone(module_path!(), test, || {
        // Somebody else may have opened it so that it blocks.
        let tap = open("tap1", FLAGS);
        // SAFETY: the call has no memory operand.
        let result = unsafe { libc::fcntl(tap.as_raw_fd(), libc::F_SETFL, libc::O_RDWR) };
        assert_eq!(result, 0);
        let is_blocking = || received::flags(tap.as_fd()).unwrap() & libc::O_NONBLOCK == 0;
        let [first, second, third] = [(); 3].map(|()| tap.try_clone().unwrap());
        let other = open("tap2", FLAGS);
        let uses = Uses {
            new_nics: true,
            ..Uses::default()
        };
        let isolation = Isolation::begin(&uses).unwrap();
        isolation.restrict(&mut Host::open().unwrap()).unwrap();

        let (cleaner, files) = (Cleaner::new().unwrap(), DeviceFiles::default());
        let check = |tap| {
            let (sender, results) = std::sync::mpsc::channel();
            let receiver = move |result| {
                sender.send(result).unwrap();
                None
            };
            let device = NewDevice::Nic {
                tap,
                options: options(),
                limit: OffloadLimit::new(),
            };
            cleaner
                .check(device, &files, Box::new(receiver), Box::new(|| {}))
                .unwrap();
            results.recv_timeout(Duration::from_secs(60)).unwrap()
        };
        assert!(is_blocking());
        let nic = check(first).unwrap();
        assert!(!is_blocking());
        let another = check(other).unwrap();
        assert_eq!(files.len(), 2);

        // The duplicate shares the flag, so a change would be seen here.
        let error = check(second).unwrap_err();
        assert!(
            matches!(&error, NotReady::Registration(NotRegistered::SameTap)),
            "{error}"
        );
        assert_eq!(files.len(), 2);
        drop((nic, another));
        assert_eq!(files.len(), 0);
        drop(check(third).unwrap());
    });
}

fn header_len(tap: &OwnedFd) -> libc::c_int {
    let mut len = 0;
    // SAFETY: the kernel only writes the number.
    let result = unsafe { libc::ioctl(tap.as_raw_fd(), libc::TUNGETVNETHDRSZ, &raw mut len) };
    assert_eq!(result, 0);
    len
}

fn set_flags(tap: &OwnedFd, flags: libc::c_int) {
    // SAFETY: the call has no memory operand.
    let result = unsafe { libc::fcntl(tap.as_raw_fd(), libc::F_SETFL, flags) };
    assert_eq!(result, 0);
}

/// Opened so that it blocks, and with another header than the one of the VMM.
fn open_unprepared(name: &str) -> OwnedFd {
    let tap = open(name, FLAGS);
    set_flags(&tap, libc::O_RDWR);
    let len: libc::c_int = 10;
    // SAFETY: the kernel only reads the number.
    let result = unsafe { libc::ioctl(tap.as_raw_fd(), libc::TUNSETVNETHDRSZ, &raw const len) };
    assert_eq!(result, 0);
    tap
}

fn new_device(tap: &OwnedFd) -> NewDevice {
    NewDevice::Nic {
        tap: tap.try_clone().unwrap(),
        options: options(),
        limit: OffloadLimit::new(),
    }
}

/// As for a disk: each look allows the next change, and not more.
#[test]
#[ignore = "run by scripts/tap-tests.sh"]
fn a_canceled_check_does_not_change_the_tap_any_more() {
    for looks_before in 0..3 {
        let files = DeviceFiles::default();
        let tap = open_unprepared("tap1");
        let has_flag = || received::flags(tap.as_fd()).unwrap() & libc::O_NONBLOCK != 0;
        let mut looks = 0;
        let result = new_device(&tap).check(&files, || {
            assert_eq!(files.len(), 1);
            looks += 1;
            assert_eq!(has_flag(), looks > 1);
            assert_eq!(header_len(&tap), 10);
            looks > looks_before
        });
        assert_eq!(looks, (looks_before + 1).min(2));
        assert_eq!(has_flag(), looks_before > 0);
        if looks_before == 2 {
            assert_eq!(header_len(&tap), HEADER as libc::c_int);
            drop(result.unwrap());
        } else {
            assert!(matches!(result, Err(NotReady::Canceled)));
            assert_eq!(header_len(&tap), 10);
        }
        assert_eq!(files.len(), 0);
    }
}

/// The thread may not set this flag, and the attempt would end the process.
#[test]
#[ignore = "run by scripts/tap-tests.sh"]
fn a_new_tap_never_sends_signals() {
    let files = DeviceFiles::default();
    let tap = open_unprepared("tap1");
    set_flags(&tap, libc::O_RDWR | libc::O_ASYNC);
    let error = new_device(&tap).check(&files, || false).unwrap_err();
    assert!(matches!(error, NotReady::SendsSignals), "{error}");
    let flags = received::flags(tap.as_fd()).unwrap();
    assert_eq!(flags & libc::O_NONBLOCK, 0);
    assert_eq!(header_len(&tap), 10);

    // Whoever has a duplicate adds the flag after the check.
    set_flags(&tap, libc::O_RDWR);
    let ready = new_device(&tap).check(&files, || {
        let flags = received::flags(tap.as_fd()).unwrap();
        if flags & libc::O_NONBLOCK == 0 {
            set_flags(&tap, flags | libc::O_ASYNC);
        }
        false
    });
    drop(ready.unwrap());
    let flags = received::flags(tap.as_fd()).unwrap();
    assert_eq!(flags & (libc::O_ASYNC | libc::O_NONBLOCK), libc::O_NONBLOCK);
}
