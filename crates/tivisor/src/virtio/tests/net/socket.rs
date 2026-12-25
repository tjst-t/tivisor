//! Network interfaces whose tap is one end of a pair of sockets. As with a tap, each call
//! reads or writes one frame with its header, and the device thread waits for the file.

use super::*;
use crate::virtio::net::HostTap;

#[path = "../../../../tests/common/boot.rs"]
mod boot;
#[path = "../../../../tests/common/linux_events.rs"]
mod linux_events;
#[path = "../../../../tests/common/net_guest.rs"]
mod net_guest;
#[path = "../../../../tests/common/remote.rs"]
mod remote;
#[path = "../../../../tests/common/stuck.rs"]
mod stuck;
#[path = "../../../../tests/common/wait.rs"]
mod wait;
use net_guest::{CLIENT, Guest, SERVER};

/// Only the operations of a tap that a socket does not have are missing.
struct SocketTap(HostTap);

impl Tap for SocketTap {
    unsafe fn receive(&self, ranges: &[libc::iovec]) -> io::Result<usize> {
        // SAFETY: the caller guarantees the same.
        unsafe { self.0.receive(ranges) }
    }

    unsafe fn send(&self, ranges: &[libc::iovec]) -> io::Result<usize> {
        // SAFETY: the caller guarantees the same.
        unsafe { self.0.send(ranges) }
    }

    fn set_offloads(&self, _: Offloads) -> io::Result<()> {
        Ok(())
    }
}

fn pair() -> [Arc<OwnedFd>; 2] {
    let mut files = [0; 2];
    // Unlike with datagrams, a full socket reports each time that there is room again.
    let kind = libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK;
    // SAFETY: the kernel writes only the two numbers.
    let result = unsafe { libc::socketpair(libc::AF_UNIX, kind, 0, files.as_mut_ptr()) };
    assert_eq!(result, 0);
    // SAFETY: both were just created and have no other owner.
    files.map(|file| Arc::new(unsafe { OwnedFd::from_raw_fd(file) }))
}

fn nic_of(file: Arc<OwnedFd>, last: u8) -> Nic {
    let mac = [0x52, 0x54, 0, 1, 2, last];
    let options = NicOptions { mac, mtu: MTU };
    let tap = Arc::new(SocketTap(HostTap(Arc::clone(&file))));
    Nic::with_tap(file, tap, options, OffloadLimit::new()).unwrap()
}

/// The other end, for a test that takes the place of the network.
pub(super) struct Network(pub(super) HostTap);

impl Network {
    pub(super) fn send(&self, frame: &mut [u8]) -> bool {
        let range = libc::iovec {
            iov_base: frame.as_mut_ptr().cast(),
            iov_len: frame.len(),
        };
        // SAFETY: the range is borrowed until this returns.
        match unsafe { self.0.send(&[range]) } {
            Ok(len) => {
                assert_eq!(len, frame.len());
                true
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => false,
            Err(e) => panic!("{e}"),
        }
    }

    pub(super) fn receive(&self) -> Option<Vec<u8>> {
        let mut frame = vec![0; 1 << 17];
        let range = libc::iovec {
            iov_base: frame.as_mut_ptr().cast(),
            iov_len: frame.len(),
        };
        // SAFETY: the range is borrowed until this returns.
        match unsafe { self.0.receive(&[range]) } {
            Ok(len) => {
                frame.truncate(len);
                Some(frame)
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => None,
            Err(e) => panic!("{e}"),
        }
    }
}

/// Nobody but the device thread does the work here, and only what the guest does sends a signal.
#[test]
fn the_thread_waits_for_frames_and_for_room() {
    let [ours, theirs] = pair();
    let nic = nic_of(ours, 1);
    let network = Network(HostTap(theirs));
    let (machine, _) = machine(&nic);
    let device = machine.first();
    device.enable_pci();
    device.enable_msix();
    device.negotiate(VERSION_1 | LARGE);
    let mut receive = device.enable_queue(RECEIVE, 256);
    let mut transmit = device.enable_queue(TRANSMIT, 256);
    device.set_status(ACKNOWLEDGE | DRIVER | FEATURES_OK | DRIVER_OK);

    for round in 0..20 {
        for head in 0..4 {
            receive.descriptor(head, FRAMES + u64::from(head) * PIECE, 4096, WRITE);
            receive.offer(head);
        }
        device.notify(RECEIVE);
        // Until this has looked, a frame could be one from before the start.
        if round == 0 {
            machine.functions[0].run_for_test();
        }
        for head in 0..4 {
            assert!(network.send(&mut frame(60, head)));
            let (used, len) = receive.wait_for_used();
            assert_eq!((used, len), (head.into(), 72));
            let mut content = [0; 72];
            let address = FRAMES + u64::from(head) * PIECE;
            machine.memory.read(address, &mut content).unwrap();
            assert_eq!(content[HEADER..], frame(60, head)[HEADER..]);
        }

        // More than the socket has room for. The device continues when somebody reads them.
        let large = large_frame(60_000, round);
        machine.memory.guest_write(SENT_FRAMES, &large);
        for head in 0..40 {
            transmit.descriptor(head, SENT_FRAMES, large.len() as u32, 0);
            transmit.offer(head);
        }
        device.notify(TRANSMIT);
        wait_until("the first frame", || {
            transmit.used_index() != transmit.next_used
        });
        for _ in 0..40 {
            let mut received = None;
            wait_until("a frame", || {
                received = network.receive();
                received.is_some()
            });
            assert!(received.unwrap() == large);
        }
        for head in 0..40 {
            assert_eq!(transmit.wait_for_used(), (head, 0));
        }
    }
    let statistics = nic.statistics();
    assert_eq!(
        (statistics.dropped_sent, statistics.dropped_received),
        (0, 0)
    );
    assert_eq!((statistics.sent, statistics.received), (800, 80));
}

/// The thread could not read its frames.
#[test]
fn a_thread_accepts_only_its_own_interfaces_and_each_only_once() {
    let [first, second] = pair().map(|file| nic_of(file, 1));
    let thread = DeviceThread::with_nics([&first]).unwrap();
    let map = AddressMap::direct_boot(4 << 20, 46).unwrap();
    let memory = Arc::new(GuestMemory::new(&map.ram_ranges()).unwrap());
    let add = |nic| build(nic)(Arc::new(Log::default()).host(&memory), &thread);
    let error = add(&second).unwrap_err();
    assert!(
        error.to_string().contains("without this network interface"),
        "{error}"
    );
    let _device = add(&first).unwrap();
    assert_eq!(
        add(&first).unwrap_err().kind(),
        io::ErrorKind::AlreadyExists
    );
}

/// Another VM may get the interface as soon as nobody waits for the old one any more.
#[test]
fn after_the_end_of_a_vm_its_interface_is_free() {
    // The threads need a moment to end, so one attempt would not show much.
    for _ in 0..60 {
        let [ours, _theirs] = pair();
        let nic = nic_of(ours, 1);
        let file = nic.file_for_test();
        let (_events, mut machine) =
            super::super::machine::machine(Box::new(move |vm, root, _| {
                let thread = DeviceThread::with_nics([&nic])?;
                root.add(SLOT, VirtioPci::nic(vm, &thread, &nic)?)?;
                Ok(())
            }));
        machine.wait_until_unused(TIMEOUT).unwrap();
        // This has the last reference that is not one of a VM.
        drop(machine);
        assert!(file.upgrade().is_none(), "the file is still in use");
    }
}

/// Two guests with a cable between them. The driver sends large segments that the other one
/// gets as they are, and it starts again many times.
#[test]
fn linux_guests_exchange_data() {
    const RESTARTS: usize = 2;
    let [server, client] = pair();
    let nics = [nic_of(server, 1), nic_of(client, 2)];
    let guests = [(SERVER, &nics[0]), (CLIENT, &nics[1])].map(|(role, nic)| {
        let nic = nic.clone();
        let add_devices = Box::new(move |vm: &_, root: &mut PciRoot, _: &mut _| {
            let thread = DeviceThread::with_nics([&nic])?;
            root.add(SLOT, VirtioPci::nic(vm, &thread, &nic)?)?;
            Ok(())
        });
        Guest::start(role, add_devices)
    });
    for _ in 0..RESTARTS {
        // One of them at a time, although both work.
        guests.iter().for_each(Guest::wait_for_restart);
    }
    guests.into_iter().for_each(|guest| guest.end(RESTARTS));
    for nic in nics {
        let statistics = nic.statistics();
        println!("{statistics:?}");
        // As many frames as the data needs without large segments. The answers are included,
        // and the guests may have continued after the last restart that this waits for.
        let segments = (2 * RESTARTS * net_guest::LEN / 1448) as u64;
        assert!(statistics.sent < segments / 2, "{statistics:?}");
    }
}
