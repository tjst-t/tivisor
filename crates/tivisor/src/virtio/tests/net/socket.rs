//! Network interfaces whose tap is one end of a pair of sockets. As with a tap, each call
//! reads or writes one frame with its header, and the device thread waits for the file.

use std::fs::File;
use std::os::fd::AsRawFd;
use std::process::Command;
use std::time::Instant;

use super::*;
pub(super) use crate::boot;
use crate::clock::GuestTime;
use crate::efi;
use crate::host::Host;
use crate::isolation::{Isolation, Uses};
use crate::machine::{AddDevices, Machine, SavedVm};
use crate::save::SaveFiles;
use crate::saved::SavedState;
use crate::stuck;
use crate::uefi;
use crate::virtio::net::HostTap;
use crate::virtio::thread::{DeviceThread, Work};
use crate::vmgenid::OnRestore;

#[path = "../../../../tests/common/linux_events.rs"]
mod linux_events;
#[path = "../../../../tests/common/net_guest.rs"]
pub(super) mod net_guest;
#[path = "../../../../tests/common/remote.rs"]
mod remote;
#[path = "../../../../tests/common/wait.rs"]
pub(super) mod wait;
use net_guest::{CLIENT, Guest, Prepared, SECOND_CLIENT, SERVER};

/// Only the operations of a tap that a socket does not have are missing. They are called
/// nevertheless, so that a thread that may not call them ends the process.
pub(super) struct SocketTap(pub(super) HostTap);

impl Tap for SocketTap {
    unsafe fn receive(&self, ranges: &[libc::iovec]) -> io::Result<usize> {
        // SAFETY: the caller guarantees the same.
        unsafe { self.0.receive(ranges) }
    }

    unsafe fn send(&self, ranges: &[libc::iovec]) -> io::Result<usize> {
        // SAFETY: the caller guarantees the same.
        unsafe { self.0.send(ranges) }
    }

    fn check(&self) -> Result<(), NicError> {
        assert!(matches!(self.0.check(), Err(NicError::NotATap)));
        Ok(())
    }

    fn set_offloads(&self, offloads: Offloads) -> io::Result<()> {
        assert!(self.0.set_offloads(offloads).is_err());
        // The one before it has failed already.
        // SAFETY: the call has no memory operand.
        let result = unsafe { libc::ioctl(self.0.file.as_raw_fd(), libc::TUNSETOFFLOAD, 0) };
        assert_eq!(result, -1);
        Ok(())
    }

    fn needs_header_len(&self) -> bool {
        self.0.needs_header_len()
    }
}

pub(super) fn pair() -> [Arc<DeviceFile>; 2] {
    let mut files = [0; 2];
    // Unlike with datagrams, a full socket reports each time that there is room again.
    let kind = libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK;
    // SAFETY: the kernel writes only the two numbers.
    let result = unsafe { libc::socketpair(libc::AF_UNIX, kind, 0, files.as_mut_ptr()) };
    assert_eq!(result, 0);
    // SAFETY: both were just created and have no other owner.
    files.map(|file| Arc::new(unsafe { OwnedFd::from_raw_fd(file) }.into()))
}

fn nic_of(file: Arc<DeviceFile>, last: u8) -> Nic {
    let mac = [0x52, 0x54, 0, 1, 2, last];
    let options = NicOptions { mac, mtu: MTU };
    let tap = Arc::new(SocketTap(HostTap::unchecked(Arc::clone(&file))));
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
    let network = Network(HostTap::unchecked(theirs));
    let (machine, _) = machine(&nic);
    let device = machine.first();
    device.enable_pci();
    device.enable_msix();
    device.negotiate(VERSION_1 | LARGE);
    let mut receive = device.enable_queue(RECEIVE, 256);
    let mut transmit = device.enable_queue(TRANSMIT, 256);
    // The device drops this one, which shows that it has begun.
    assert!(network.send(&mut frame(60, 0)));
    device.set_status(ACKNOWLEDGE | DRIVER | FEATURES_OK | DRIVER_OK);

    for round in 0..20 {
        for head in 0..4 {
            receive.descriptor(head, FRAMES + u64::from(head) * PIECE, 4096, WRITE);
            receive.offer(head);
        }
        device.notify(RECEIVE);
        // Until the device has looked for them, a frame could be one from before the start.
        if round == 0 {
            wait_until("the start", || nic.statistics().dropped_received == 1);
            // The last turn has ended, and this one leaves nothing in the socket.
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
        (0, 1)
    );
    assert_eq!((statistics.sent, statistics.received), (800, 80));
}

/// Two devices would take the frames from each other.
#[test]
fn a_vm_accepts_each_interface_only_once() {
    let limit = OffloadLimit::new();
    let [first, second] = [limit.clone(), limit].map(|limit| nic_with(limit).0);
    let interfaces = Interfaces::default();
    interfaces.add(&first).unwrap();
    interfaces.add(&second).unwrap();
    for nic in [first.clone(), second] {
        let error = interfaces.add(&nic).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
    }
    // The next VM, after a reset.
    Interfaces::default().add(&first).unwrap();
}

/// More interfaces must not allow more changes of the offloads.
#[test]
fn all_interfaces_of_a_vm_have_the_same_limit() {
    let limit = OffloadLimit::new();
    let nics = [limit.clone(), limit, OffloadLimit::new()].map(|limit| nic_with(limit).0);
    let interfaces = Interfaces::default();
    interfaces.add(&nics[0]).unwrap();
    interfaces.add(&nics[1]).unwrap();
    let error = interfaces.add(&nics[2]).unwrap_err().to_string();
    assert!(error.contains("must have the same limit"), "{error}");
}

/// The operator can remove interfaces and add others as often as he wants.
#[test]
fn a_closed_interface_leaves_nothing() {
    let interfaces = Interfaces::default();
    for _ in 0..3 {
        // Each one has its own limit.
        let nic = nic_with(OffloadLimit::new()).0;
        interfaces.add(&nic).unwrap();
        assert_eq!(interfaces.len(), 1);
    }
}

/// What the thread does for a device that leaves the frames in its tap.
struct Counting(AtomicUsize);

impl Work for Counting {
    fn run(&self) -> bool {
        self.0.fetch_add(1, Ordering::SeqCst);
        false
    }
}

/// While the guest offers no buffers, the frames stay in the tap. The thread must sleep then.
#[test]
fn frames_that_stay_in_the_tap_do_not_keep_the_thread_busy() {
    const FRAMES: usize = 5;
    let [ours, theirs] = pair();
    let nic = nic_of(ours, 1);
    let network = Network(HostTap::unchecked(theirs));
    let device = Arc::new(Counting(AtomicUsize::new(0)));
    let (signal, tap) = (Signal::new().unwrap(), Arc::clone(nic.file()));
    let _thread = DeviceThread::start(Arc::clone(&device) as _, signal, Some(tap), None);
    let runs = || device.0.load(Ordering::SeqCst);
    // There is room for frames at once.
    wait_until("the first event", || runs() > 0);
    for _ in 0..FRAMES {
        let before = runs();
        assert!(network.send(&mut frame(60, 1)));
        wait_until("the event of a frame", || runs() > before);
    }
    std::thread::sleep(2 * WATCH);
    // The kernel can report the same frame twice, but not again and again.
    assert!(runs() <= 4 * (FRAMES + 1), "{}", runs());
}

/// Whoever waits for the end of the VM looks for its RAM, which the devices keep.
#[test]
fn the_thread_closes_the_taps_before_it_drops_the_devices() {
    struct Last(Weak<DeviceFile>, Arc<AtomicBool>);

    impl Work for Last {
        fn run(&self) -> bool {
            false
        }
    }

    impl Drop for Last {
        fn drop(&mut self) {
            self.1.store(self.0.strong_count() == 0, Ordering::SeqCst);
        }
    }

    let [ours, _theirs] = pair();
    let nic = nic_of(ours, 1);
    let is_closed = Arc::new(AtomicBool::new(false));
    let last = Last(nic.file_for_test(), Arc::clone(&is_closed));
    let (signal, tap) = (Signal::new().unwrap(), Arc::clone(nic.file()));
    let thread = DeviceThread::start(Arc::new(last), signal, Some(tap), None).unwrap();
    drop(nic);
    drop(thread);
    assert!(is_closed.load(Ordering::SeqCst));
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
                root.add(SLOT, VirtioPci::nic(vm, &nic)?)?;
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
            root.add(SLOT, VirtioPci::nic(vm, &nic)?)?;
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

pub(super) fn add_nic(nic: &Nic) -> AddDevices {
    let nic = nic.clone();
    Box::new(move |vm, root, _| {
        root.add(SLOT, VirtioPci::nic(vm, &nic)?)?;
        Ok(())
    })
}

/// Saves a guest that exchanges data.
pub(super) struct SavedGuest {
    state: File,
    ram: File,
}

impl SavedGuest {
    /// Waits until the interface has sent many frames, and saves the guest in the middle of that.
    pub(super) fn new(guest: Guest, nic: &Nic) -> Self {
        /// Less than the half of one connection.
        const SENT: u64 = 300;
        let start = Instant::now();
        while nic.statistics().sent < SENT {
            let is_late = start.elapsed() > Duration::from_secs(600);
            assert!(guest.is_running() && !is_late, "{}", guest.text());
            std::thread::sleep(Duration::from_millis(1));
        }
        let create = || {
            // SAFETY: the name is a valid string.
            let fd = unsafe { libc::memfd_create(c"saved".as_ptr(), libc::MFD_CLOEXEC) };
            assert!(fd >= 0, "{}", io::Error::last_os_error());
            // SAFETY: it was just created and has no other owner.
            unsafe { File::from_raw_fd(fd) }
        };
        let (state, ram) = (create(), create());
        guest.save(&SaveFiles {
            state: &state,
            ram: &ram,
        });
        Self { state, ram }
    }

    /// Continues it with another interface.
    pub(super) fn restore(&self, host: Host, prepared: Prepared) -> Guest {
        let saved = SavedVm {
            state: SavedState::read_from_file(&self.state).unwrap(),
            ram: &self.ram,
            generation_id: OnRestore::New,
            waits: false,
            time: GuestTime::Saved,
        };
        prepared.run(|config| {
            let result = Machine::restore(host, config, saved, &|| false);
            result.unwrap_or_else(|e| panic!("{e}"))
        })
    }
}

/// One of two guests moves again and again while they exchange data, and keeps its connection.
/// Everything that the restored VMs do is also allowed with the restrictions of the process. One
/// system call too few would end it.
#[test]
fn linux_keeps_its_connections_with_restrictions_in_another_process() {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args([
        "--exact",
        "virtio::tests::net::socket::linux_keeps_its_connections_with_restrictions",
        "--ignored",
        "--nocapture",
    ]);
    command.env(OTHER_PROCESS, "1");
    let output = command.output().unwrap();
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    let (out, err) = (text(&output.stdout), text(&output.stderr));
    assert!(output.status.success(), "{}\n{out}\n{err}", output.status);
    assert!(out.contains("the VMs have ended"), "{out}\n{err}");
}

/// Set only for the next test.
const OTHER_PROCESS: &str = "TIVISOR_TEST_RESTORE_NIC";

#[test]
#[ignore = "only for another test"]
fn linux_keeps_its_connections_with_restrictions() {
    const MOVES: usize = 4;
    if std::env::var_os(OTHER_PROCESS).is_none() {
        return;
    }
    let [server_file, client_file] = pair();
    let server_nic = nic_of(server_file, 1);
    let server = Guest::start(SERVER, add_nic(&server_nic));
    let mut nic = nic_of(Arc::clone(&client_file), 2);
    let mut client = Guest::start(CLIENT, add_nic(&nic));
    let mut sent = 0;
    for _ in 0..MOVES {
        let saved = SavedGuest::new(client, &nic);
        sent += nic.statistics().sent;
        nic = nic_of(Arc::clone(&client_file), 2);
        let prepared = Prepared::new(CLIENT, add_nic(&nic));
        // The machine creates all its threads from here.
        let restore = std::thread::spawn(move || {
            let uses = Uses {
                nics: true,
                restore: true,
                ..Uses::default()
            };
            let isolation = Isolation::begin(&uses).unwrap();
            let mut host = Host::open().unwrap();
            isolation.restrict(&mut host).unwrap();
            let error = File::open("/dev/null").unwrap_err();
            assert_eq!(error.raw_os_error(), Some(libc::EACCES));
            saved.restore(host, prepared)
        });
        client = restore.join().unwrap();
    }
    // The connection from the last move, and all of a new boot. The other guest has got the right
    // data too, or it would not have started again.
    for _ in 0..2 {
        client.wait_for_restart();
        server.wait_for_restart();
    }
    client.end(1);
    server.end(2);
    sent += nic.statistics().sent;
    // As in the test above. The large segments are still in use after the moves.
    let segments = (4 * net_guest::LEN / 1448) as u64;
    assert!(sent < segments / 2, "{sent} of {segments}");
    println!("the VMs have ended, {sent} frames");
}

/// As above, for a guest that UEFI firmware has started from a disk. The interface is in the slot in
/// which the commands put it. After the moves, the guest starts again with the saved firmware.
#[test]
fn linux_from_firmware_keeps_its_connections() {
    use crate::firmware::Firmware;
    use crate::machine::BootSource;

    const MOVES: usize = 3;
    const DISK_SLOT: u8 = 2;
    const NIC_SLOT: u8 = 30;
    let [server_file, client_file] = pair();
    let server_nic = nic_of(server_file, 1);
    let server = Guest::start(SERVER, add_nic(&server_nic));
    let disk = uefi::disk(|path| {
        let line = net_guest::command_line(SECOND_CLIENT);
        efi::create_linux_disk(path, &boot::kernel(), &net_guest::initramfs(), &line);
    });
    let add_devices = |nic: &Nic| -> AddDevices {
        let (nic, disk) = (nic.clone(), disk.clone());
        Box::new(move |vm, root, _| {
            root.add(DISK_SLOT, VirtioPci::disk(vm, &disk)?)?;
            root.add(NIC_SLOT, VirtioPci::nic(vm, &nic)?)?;
            Ok(())
        })
    };
    let firmware = BootSource::Firmware(Firmware {
        image: uefi::firmware().into(),
        boot_order: vec![DISK_SLOT.into()],
        variables: None,
        info: Arc::default(),
    });
    let mut nic = nic_of(Arc::clone(&client_file), 2);
    let mut client = Prepared::with_boot(firmware, add_devices(&nic))
        .run(|config| Machine::new(Host::open().unwrap(), config).unwrap());
    for _ in 0..MOVES {
        let saved = SavedGuest::new(client, &nic);
        nic = nic_of(Arc::clone(&client_file), 2);
        let prepared = Prepared::with_boot(
            BootSource::SavedFirmware { variables: None },
            add_devices(&nic),
        );
        client = saved.restore(Host::open().unwrap(), prepared);
    }
    for _ in 0..2 {
        client.wait_for_restart();
        server.wait_for_restart();
    }
    client.end(1);
    server.end(2);
}

/// The firmware boots only from disks. It leaves the network alone, also when no disk works.
#[test]
fn firmware_does_not_use_the_network() {
    use crate::firmware::Firmware;
    use crate::host::Host;
    use crate::machine::{BootSource, Config, Machine};
    use crate::pci::PciFunction;
    use crate::topology::Topology;

    const NIC_SLOT: u8 = 30;
    // With an order, the firmware leaves out the interface anyway.
    for boot_order in [vec![], vec![2.into()]] {
        let [ours, theirs] = pair();
        let nic = nic_of(ours, 1);
        let network = Network(HostTap::unchecked(theirs));
        let disk = uefi::empty_disk();
        let boot = BootSource::Firmware(Firmware {
            image: uefi::firmware().into(),
            boot_order,
            variables: None,
            info: Arc::default(),
        });
        let topology = Topology::one_package(2);
        let mut config = Config::new(topology, 256 << 20, boot, Duration::ZERO);
        let (sender, devices) = std::sync::mpsc::channel();
        let own = nic.clone();
        config.add_devices = Box::new(move |vm, root, _| {
            root.add(2, VirtioPci::disk(vm, &disk)?)?;
            let device = VirtioPci::nic(vm, &own)?;
            sender.send(Arc::clone(&device))?;
            root.add(NIC_SLOT, device)?;
            Ok(())
        });
        let guest = uefi::Running::new(config, |config| {
            Machine::new(Host::open().unwrap(), config).unwrap()
        });
        guest.wait_for(uefi::NO_BOOT_OPTION, 1);
        let output = guest.output.text();
        assert!(!output.contains("Pci(0x1E,0x0)"), "{output}");
        assert!(!output.contains("PXE"), "{output}");
        // The guest can use it later.
        let device = devices.recv().unwrap();
        let mut bars = device.decoding().bars.into_iter().flatten();
        assert!(bars.next().unwrap().1.is_some());
        drop((bars, device));
        assert_eq!(nic.statistics().sent, 0);
        assert!(network.receive().is_none());
        guest.end();
    }
}
