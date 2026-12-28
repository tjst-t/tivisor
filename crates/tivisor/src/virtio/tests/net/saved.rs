//! A network interface that is saved and continues in another VM (S-Q9, S-N7).

use super::control::{COMMANDS, OK, offloads, set_offloads};
use super::*;
use crate::device_state::InvalidState;
use crate::pci::{DeviceNotRestored, DeviceState};
use crate::virtio::net::NicState;

const TSO6: u64 = 1 << 8;
const ALL_BITS: u64 = GUEST_CHECKSUM | GUEST_TSO4 | TSO6;

/// The RAM with the frames, which [`Saved`] does not have.
const FRAMES_LEN: usize = 0x20_0000;

/// What is left of a VM with one interface.
#[derive(Clone)]
pub(super) struct Snapshot {
    saved: Saved,
    frames: Vec<u8>,
}

/// The queues of a driver, without its VM.
pub(super) struct DriverQueues {
    pub(super) receive: DriverQueue,
    pub(super) transmit: DriverQueue,
    pub(super) control: Option<DriverQueue>,
}

impl DriverQueues {
    fn of(driver: Driver<'_>) -> Self {
        Self {
            receive: driver.receive,
            transmit: driver.transmit,
            control: driver.control,
        }
    }

    pub(super) fn moved_queues(self, machine: &Machine) -> Self {
        Self {
            receive: self.receive.moved(machine),
            transmit: self.transmit.moved(machine),
            control: self.control.map(|queue| queue.moved(machine)),
        }
    }

    fn moved<'a>(self, machine: &'a Machine, tap: &'a FakeTap) -> Driver<'a> {
        let queues = self.moved_queues(machine);
        Driver {
            device: machine.first(),
            receive: queues.receive,
            transmit: queues.transmit,
            control: queues.control,
            tap,
        }
    }
}

/// A new VM whose interface waits.
pub(super) struct Restored {
    pub(super) machine: Machine,
    pub(super) devices: Devices,
    pub(super) waiting: RestoredDevices,
}

impl Snapshot {
    /// The devices must be stopped.
    fn of(machine: &Machine) -> Self {
        let mut frames = vec![0; FRAMES_LEN];
        machine.memory.read(FRAMES, &mut frames).unwrap();
        Self {
            saved: Saved::of(machine),
            frames,
        }
    }

    fn device(&mut self) -> &mut VirtioState {
        let function = self.saved.pci.functions.last_mut().unwrap();
        match &mut function.device {
            DeviceState::Virtio(state) => state,
            other => panic!("{other:?}"),
        }
    }

    fn nic(&mut self) -> &mut NicState {
        match &mut self.device().backend {
            BackendState::Nic(state) => state,
            other => panic!("{other:?}"),
        }
    }

    pub(super) fn restore(&self, nic: &Nic) -> Result<Restored, PciNotRestored> {
        let thread = DeviceThread::with_nics([nic]).unwrap();
        let (machine, devices, waiting) =
            Machine::build_on(&thread, [build(nic)], Some(&self.saved))?;
        machine.memory.write(FRAMES, &self.frames).unwrap();
        Ok(Restored {
            machine,
            devices,
            waiting: waiting.unwrap(),
        })
    }

    #[track_caller]
    fn error(&self, nic: &Nic) -> DeviceNotRestored {
        match self.restore(nic).map(|_| ()) {
            Err(PciNotRestored::Device {
                slot: PCI_SLOT,
                error,
            }) => error,
            other => panic!("{other:?}"),
        }
    }
}

pub(super) fn save(machine: Machine, mut devices: Devices) -> Snapshot {
    let stopped = devices.stop(TIMEOUT).unwrap();
    let snapshot = Snapshot::of(&machine);
    machine.end();
    drop(stopped);
    snapshot
}

fn nic_of(options: NicOptions) -> (Nic, Arc<FakeTap>) {
    let tap = Arc::new(FakeTap::default());
    tap.network().room = usize::MAX;
    let limit = OffloadLimit::new();
    let nic = Nic::with_tap(event(), Arc::<FakeTap>::clone(&tap), options, limit).unwrap();
    (nic, tap)
}

fn saved(bits: u64) -> NicState {
    NicState {
        checksum: bits & GUEST_CHECKSUM != 0,
        tcp4: bits & GUEST_TSO4 != 0,
        tcp6: bits & TSO6 != 0,
        queue_pairs: 1,
    }
}

/// Nobody has used the tap, except to ask whether it is one.
#[track_caller]
fn assert_unused(tap: &FakeTap) {
    let network = tap.network();
    assert_eq!((network.offloads.len(), network.reads), (0, 0));
    assert_eq!(network.outgoing, Vec::<Vec<u8>>::new());
}

/// Waits until the device has begun its work, which it does with a read of the tap.
fn wait_for_begin(driver: &Driver<'_>) {
    wait_until("the start", || {
        driver.settle();
        driver.tap.network().reads > 0
    });
}

/// Which kinds of frames the guest gets.
#[track_caller]
fn assert_receives(driver: &mut Driver<'_>, bits: u64) {
    let large = large_frame(5000, 1);
    let mut needs_checksum = frame(60, 2);
    needs_checksum[0] = 1;
    driver.arrive([large.clone(), needs_checksum.clone(), frame(60, 3)]);
    if bits & GUEST_TSO4 != 0 {
        assert_eq!(driver.received_frame(), Some(large), "{bits:#x}");
    }
    if bits & GUEST_CHECKSUM != 0 {
        assert_eq!(driver.received_frame(), Some(needs_checksum), "{bits:#x}");
    }
    assert_eq!(driver.received_frame(), Some(frame(60, 3)), "{bits:#x}");
}

/// The tap of the new host gets what the guest has last chosen, and not what its features allow.
#[test]
fn the_new_tap_gets_the_last_offloads_of_the_driver() {
    for bits in [
        ALL_BITS,
        0,
        GUEST_CHECKSUM,
        GUEST_CHECKSUM | GUEST_TSO4,
        GUEST_CHECKSUM | TSO6,
    ] {
        let (nic, tap) = nic();
        let (machine, devices) = machine(&nic);
        let mut driver = Driver::new(&machine, &tap, COMMANDS);
        assert_eq!(driver.execute(&set_offloads(bits)), OK);
        let queues = DriverQueues::of(driver);
        let mut snapshot = save(machine, devices);
        assert_eq!(*snapshot.nic(), saved(bits));

        let (nic, tap) = self::nic();
        let Restored {
            machine,
            waiting,
            devices,
        } = snapshot.restore(&nic).unwrap();
        std::thread::sleep(WATCH);
        assert_unused(&tap);
        // The next save has the same, although the device has not begun.
        assert!(Snapshot::of(&machine).saved == snapshot.saved);
        waiting.resume_for_test();
        let mut driver = queues.moved(&machine, &tap);
        wait_for_begin(&driver);
        assert_eq!(tap.network().offloads, [offloads(bits)]);
        driver.offer(0..80, 1000);
        assert_receives(&mut driver, bits);
        // The guest can still change them, and what it has already is no change.
        assert_eq!(driver.execute(&set_offloads(bits)), OK);
        assert_eq!(tap.network().offloads.len(), 1);
        let other = bits ^ ALL_BITS;
        let other = if other & GUEST_CHECKSUM == 0 {
            0
        } else {
            other
        };
        assert_eq!(driver.execute(&set_offloads(other)), OK);
        assert_eq!(tap.network().offloads.last(), Some(&offloads(other)));
        let mut again = save(machine, devices);
        assert_eq!(*again.nic(), saved(other));
    }
}

/// Neither a reset of the device nor one of the VM keeps them.
#[test]
fn after_a_reset_the_offloads_are_those_of_the_features() {
    let (nic, tap) = nic();
    let (machine, devices) = machine(&nic);
    let mut driver = Driver::new(&machine, &tap, COMMANDS);
    assert_eq!(driver.execute(&set_offloads(0)), OK);
    let snapshot = save(machine, devices);

    let (nic, tap) = self::nic();
    let restored = snapshot.restore(&nic).unwrap();
    restored.waiting.resume_for_test();
    let last = |tap: &FakeTap| tap.network().offloads.last().copied();
    wait_until("the change", || last(&tap) == Some(offloads(0)));
    restored.machine.first().reset();
    let driver = Driver::new(&restored.machine, &tap, COMMANDS);
    assert_eq!(last(&tap), Some(offloads(ALL_BITS)));
    driver.reset();
    let mut again = save(restored.machine, restored.devices);
    // The driver has not chosen anything yet.
    assert_eq!(*again.nic(), saved(0));

    // The next VM with the same interface.
    let restored = snapshot.restore(&nic).unwrap();
    restored.waiting.resume_for_test();
    wait_until("the change", || last(&tap) == Some(offloads(0)));
    restored.machine.end();
    let (machine, _) = self::machine(&nic);
    Driver::new(&machine, &tap, COMMANDS);
    assert_eq!(last(&tap), Some(offloads(ALL_BITS)));
}

/// The command ends while the device stops. The guest gets the result, so the state must have the
/// new offloads although the device has not looked at the result yet.
#[test]
fn a_command_that_ends_during_the_stop_counts() {
    for (error, expected) in [(None, 0), (Some(libc::EIO), ALL_BITS)] {
        let (nic, tap) = nic();
        let (machine, mut devices) = machine(&nic);
        let mut driver = Driver::new(&machine, &tap, COMMANDS);
        let before = tap.network().offloads.len();
        tap.network().refuses_offloads = error;
        let busy = tap.busy.lock().unwrap();
        driver.command(0, &set_offloads(0));
        driver.command(1, &set_offloads(GUEST_CHECKSUM));
        wait_until("the change", || tap.network().offloads.len() > before);
        let stopped = std::thread::scope(|scope| {
            let busy = busy;
            let stop = scope.spawn(|| devices.stop(TIMEOUT).unwrap());
            wait_until("the stop", || {
                machine.functions[0].io_for_test().wants_end()
            });
            drop(busy);
            stop.join().unwrap()
        });
        let result = u8::from(error.is_some());
        assert_eq!(driver.result(), (0, result));
        assert!(!driver.has_result());
        let queues = DriverQueues::of(driver);
        let mut snapshot = Snapshot::of(&machine);
        machine.end();
        drop(stopped);
        assert_eq!(*snapshot.nic(), saved(expected));

        // The other command has only waited, so it begins in the new VM, after the first change.
        let (nic, tap) = self::nic();
        let restored = snapshot.restore(&nic).unwrap();
        restored.waiting.resume_for_test();
        let mut driver = queues.moved(&restored.machine, &tap);
        assert_eq!(driver.result(), (1, OK));
        let expected = [offloads(expected), offloads(GUEST_CHECKSUM)];
        assert_eq!(tap.network().offloads, expected);
    }
}

/// The start of the device still waits for the limit when the VM is saved.
#[test]
fn a_start_that_has_not_reached_the_tap_continues_in_the_new_vm() {
    let limit = OffloadLimit::new();
    let (nic, tap) = nic_with(limit.clone());
    let (machine, devices) = machine(&nic);
    // However slow this test is, it ends before that.
    limit.exhaust_for_test(Duration::from_secs(24 * 60 * 60));
    Driver::start(machine.first(), &tap, COMMANDS & !TSO6, 256);
    let mut snapshot = save(machine, devices);
    assert_unused(&tap);
    let bits = GUEST_CHECKSUM | GUEST_TSO4;
    assert_eq!(*snapshot.nic(), saved(bits));
    let (nic, tap) = self::nic();
    let restored = snapshot.restore(&nic).unwrap();
    restored.waiting.resume_for_test();
    wait_until("the change", || tap.network().offloads == [offloads(bits)]);
}

/// The host says only now that it does not have them. The restore was successful already, so this
/// is a failure of the device.
#[test]
fn offloads_that_the_new_host_refuses_stop_the_device() {
    let (nic, tap) = nic();
    let (machine, devices) = machine(&nic);
    let mut driver = Driver::new(&machine, &tap, COMMANDS);
    // The device would send one frame and receive another.
    tap.network().room = 0;
    driver.send(0, &frame(60, 1), &[]);
    driver.offer(0..3, 1000);
    let snapshot = save(machine, devices);
    let (nic, tap) = self::nic();
    tap.network().refuses_offloads = Some(libc::EINVAL);
    tap.network().incoming.push_back(frame(60, 2));
    let restored = snapshot.restore(&nic).unwrap();
    restored.waiting.resume_for_test();
    let error = failure(&restored.machine);
    assert!(error.contains("the host returned an error"), "{error}");
    assert_ne!(restored.machine.first().status() & NEEDS_RESET, 0);
    restored.machine.functions[0].run_for_test();
    let network = tap.network();
    assert_eq!((network.reads, network.incoming.len()), (0, 1));
    assert_eq!(network.outgoing, Vec::<Vec<u8>>::new());
    // It has tried, and only once.
    assert_eq!(network.offloads, [offloads(ALL_BITS)]);
}

/// The device had failed before the save. It has failed in the new VM too, and works after a reset.
#[test]
fn a_device_that_has_failed_can_move() {
    let (nic, tap) = nic();
    let (machine, devices) = machine(&nic);
    tap.network().refuses_offloads = Some(libc::EINVAL);
    let driver = Driver::start(machine.first(), &tap, COMMANDS, 256);
    failure(&machine);
    driver.settle();
    let mut snapshot = save(machine, devices);
    assert!(!snapshot.device().running);
    assert_eq!(*snapshot.nic(), saved(ALL_BITS));

    let (nic, tap) = self::nic();
    let restored = snapshot.restore(&nic).unwrap();
    restored.waiting.resume_for_test();
    let device = restored.machine.first();
    assert_ne!(device.status() & NEEDS_RESET, 0);
    restored.machine.functions[0].run_for_test();
    assert_unused(&tap);
    device.reset();
    let mut driver = Driver::new(&restored.machine, &tap, LARGE);
    driver.offer(0..8, 2000);
    assert_receives(&mut driver, LARGE);
}

/// The interface has been in use here, and then another VM has changed its tap.
#[test]
fn a_restore_does_not_trust_old_settings() {
    let (nic, tap) = nic();
    let (machine, devices) = machine(&nic);
    Driver::new(&machine, &tap, COMMANDS);
    let snapshot = save(machine, devices);
    assert_eq!(tap.network().offloads.len(), 1);
    let restored = snapshot.restore(&nic).unwrap();
    restored.waiting.resume_for_test();
    wait_until("the offloads", || tap.network().offloads.len() == 2);
}

/// Somebody ends the new VM before it continues. The old one can go on with the same tap.
#[test]
fn a_restore_that_is_given_up_does_not_use_the_tap() {
    let (nic, tap) = nic();
    let (machine, devices) = machine(&nic);
    let mut driver = Driver::new(&machine, &tap, COMMANDS);
    tap.network().room = 0;
    driver.send(0, &frame(60, 1), &[]);
    let snapshot = save(machine, devices);
    let (nic, tap) = self::nic();
    let Restored {
        machine,
        devices,
        waiting,
    } = snapshot.restore(&nic).unwrap();
    machine.end();
    drop((waiting, devices));
    // Its thread has ended too, so nothing can come later.
    wait_until("the end", || Arc::strong_count(&tap) == 2);
    assert_unused(&tap);
}

/// The cable of the saved VM decides, whatever the interface of the new host had.
#[test]
fn the_link_is_that_of_the_saved_vm() {
    for (was_up, is_up) in [(false, true), (false, false), (true, false), (true, true)] {
        let (nic, tap) = nic();
        let (machine, devices) = machine(&nic);
        let driver = Driver::new(&machine, &tap, LARGE);
        nic.set_link(was_up);
        let queues = DriverQueues::of(driver);
        let mut snapshot = save(machine, devices);
        assert!(!snapshot.device().config_changed);

        let (nic, tap) = self::nic();
        nic.set_link(is_up);
        let restored = snapshot.restore(&nic).unwrap();
        assert_eq!(nic.has_link(), was_up);
        restored.waiting.resume_for_test();
        let mut driver = queues.moved(&restored.machine, &tap);
        let device = driver.device;
        let status = || device.read16(pci::CONFIG + 6);
        assert_eq!(status(), u16::from(was_up));
        // The guest knows it already.
        assert!(!device.messages().contains(&0x40));
        if !was_up {
            driver.send(0, &frame(60, 1), &[]);
            // The device begins with it when the tap has its offloads.
            let mut sent = Vec::new();
            wait_until("the end of the frame", || {
                driver.settle();
                sent.extend(driver.sent());
                !sent.is_empty()
            });
            assert_eq!(sent, [0]);
            assert_eq!(driver.outgoing(), Vec::<Vec<u8>>::new());
            tap.network().incoming.push_back(frame(60, 1));
            driver.offer([0], 2000);
            assert_eq!((driver.received(), tap.network().reads), (None, 0));
            nic.set_link(true);
            assert_eq!(status(), 1);
            assert!(device.messages().contains(&0x40), "no interrupt");
        } else {
            wait_for_begin(&driver);
            driver.offer([0], 2000);
        }
        driver.settle();
        driver.arrive([frame(60, 2)]);
        assert_eq!(driver.received_frame(), Some(frame(60, 2)));
        driver.send(1, &frame(60, 3), &[]);
        assert_eq!(driver.sent(), [1]);
        assert_eq!(driver.outgoing(), [frame(60, 3)]);

        // It belongs to the interface again, so the next VM has it too.
        nic.set_link(false);
        restored.machine.end();
        let (machine, _) = self::machine(&nic);
        let device = machine.first();
        device.enable_pci();
        assert_eq!(device.read16(pci::CONFIG + 6), 0);
    }
}

/// The operator pulls the cable after the VM has stopped for the save, or before the restored VM
/// continues. The guest learns it in both cases.
#[test]
fn the_link_can_change_during_a_save_and_a_restore() {
    for during_save in [true, false] {
        let (nic, tap) = nic();
        let (machine, mut devices) = machine(&nic);
        Driver::new(&machine, &tap, 0);
        let stopped = devices.stop(TIMEOUT).unwrap();
        if during_save {
            nic.set_link(false);
        }
        let mut snapshot = Snapshot::of(&machine);
        assert_eq!(snapshot.device().config_changed, during_save);
        machine.end();
        drop(stopped);
        let (nic, _tap) = self::nic();
        let restored = snapshot.restore(&nic).unwrap();
        assert_eq!(nic.has_link(), !during_save);
        nic.set_link(false);
        restored.machine.first().messages();
        restored.waiting.resume_for_test();
        assert!(!nic.has_link());
        let device = restored.machine.first();
        assert!(device.messages().contains(&0x40), "no interrupt");
        assert_eq!(device.read16(pci::CONFIG + 6), 0);
    }
}

/// A change by the operator is newer than the saved link, also if it comes before the failures of
/// the device have a receiver.
#[test]
fn a_change_after_the_state_is_set_is_kept() {
    let (nic, _tap) = nic();
    let mut registers = {
        let (machine, devices) = machine(&nic);
        let mut snapshot = save(machine, devices);
        snapshot.device().registers.clone()
    };
    registers.config[6] = 0;
    let link = nic.restored_link(&registers);
    assert!(
        nic.has_link(),
        "a restore that can still fail has changed it"
    );
    nic.restore_link(link);
    assert!(!nic.has_link());
    nic.set_link(true);
    let link = nic.restored_link(&registers);
    nic.set_link(false);
    nic.set_link(true);
    nic.restore_link(link);
    assert!(nic.has_link());
}

/// The operator changes the link while the restore is between the state of the interface and that of
/// the whole VM. That is newer than the saved link, also if the link looks the same afterwards.
#[test]
fn a_change_in_the_middle_of_a_restore_is_kept() {
    for [saved_up, was_up, wanted] in COMBINATIONS {
        let snapshot = with_next_device(saved_up);
        let (nic, _tap) = nic();
        nic.set_link(was_up);
        let operator = nic.clone();
        let restored = snapshot.restore_with_next(&nic, move || {
            operator.set_link(!wanted);
            operator.set_link(wanted);
        });
        assert_link(restored, &nic, wanted);
    }
}

/// The operator changes the link just before the interface gets the saved one. By the time that the
/// device lets the change happen, the link can already be as the operator wants it.
#[test]
fn a_change_that_meets_the_end_of_a_restore_is_kept() {
    for [saved_up, was_up, wanted] in COMBINATIONS {
        if wanted == was_up {
            // There is nothing to change, and the restore comes afterwards.
            continue;
        }
        let snapshot = with_next_device(saved_up);
        let (nic, _tap) = nic();
        nic.set_link(was_up);
        let (compared, has_compared) = mpsc::channel();
        let (restored, is_restored) = mpsc::channel();
        nic.before_next_change_of_link_for_test(move || {
            compared.send(()).unwrap();
            is_restored.recv_timeout(TIMEOUT).unwrap();
        });
        let operator = nic.clone();
        let (thread, operator_thread) = mpsc::channel();
        let new = snapshot.restore_with_next(&nic, move || {
            let change = std::thread::spawn(move || operator.set_link(wanted));
            has_compared.recv_timeout(TIMEOUT).unwrap();
            thread.send(change).unwrap();
        });
        assert_eq!(nic.has_link(), saved_up);
        restored.send(()).unwrap();
        operator_thread.recv().unwrap().join().unwrap();
        assert_link(new, &nic, wanted);
    }
}

/// The saved link, the one of the interface before the restore, and what the operator wants.
const COMBINATIONS: [[bool; 3]; 8] = [
    [false, false, false],
    [false, false, true],
    [false, true, false],
    [false, true, true],
    [true, false, false],
    [true, false, true],
    [true, true, false],
    [true, true, true],
];

/// A VM with an interface, and with another device in the next slot.
fn with_next_device(is_up: bool) -> Snapshot {
    let (nic, _tap) = nic();
    nic.set_link(is_up);
    let thread = DeviceThread::with_nics([&nic]).unwrap();
    let devices = [build(&nic), next_device(|| {})];
    let (machine, devices, _) = Machine::build_on(&thread, devices, None).unwrap();
    machine.first().enable_pci();
    save(machine, devices)
}

/// Calls `act` when it gets its saved state.
fn next_device(act: impl FnOnce() + Send + 'static) -> Build {
    let ((description, create), state) = Disk::device();
    *state.on_set_state.lock().unwrap() = Some(Box::new(act));
    Box::new(move |host, thread| VirtioPci::new(host, thread, &description, create))
}

impl Snapshot {
    /// Restores a VM of [`with_next_device`]. `act` runs when the interface has its state and the
    /// other device has not.
    fn restore_with_next(&self, nic: &Nic, act: impl FnOnce() + Send + 'static) -> Restored {
        let (sender, has_run) = mpsc::channel();
        let act = move || {
            act();
            sender.send(()).unwrap();
        };
        let thread = DeviceThread::with_nics([nic]).unwrap();
        let devices = [build(nic), next_device(act)];
        let result = Machine::build_on(&thread, devices, Some(&self.saved));
        let (machine, devices, waiting) = result.unwrap();
        has_run.try_recv().unwrap();
        Restored {
            machine,
            devices,
            waiting: waiting.unwrap(),
        }
    }
}

/// The interface and the guest have the same link.
#[track_caller]
fn assert_link(restored: Restored, nic: &Nic, is_up: bool) {
    assert_eq!(nic.has_link(), is_up);
    restored.waiting.resume_for_test();
    let device = restored.machine.first();
    assert_eq!(device.read16(pci::CONFIG + 6), u16::from(is_up));
    // The next change works too.
    nic.set_link(!is_up);
    assert_eq!(nic.has_link(), !is_up);
    assert_eq!(device.read16(pci::CONFIG + 6), u16::from(!is_up));
}

/// A frame that the device has read is lost, like one that the network loses. Everything of the
/// guest moves.
#[test]
fn only_the_frame_in_the_buffer_is_lost() {
    let (nic, tap) = nic();
    let (machine, mut devices) = machine(&nic);
    let mut driver = Driver::new(&machine, &tap, LARGE);
    driver.offer(0..3, 1000);
    driver.arrive([large_frame(5000, 1), frame(60, 2)]);
    tap.network().room = 0;
    driver.send(0, &frame(60, 3), &[]);
    driver.send(1, &frame(60, 4), &[]);
    assert_eq!(tap.network().incoming.len(), 1);
    let stopped = devices.stop(TIMEOUT).unwrap();
    let mut snapshot = Snapshot::of(&machine);
    for ring in &snapshot.device().rings[..2] {
        let ring = ring.as_ref().unwrap();
        assert_eq!(ring.position.next_available, 0);
        assert_eq!((&ring.put_back[..], &ring.ended[..]), (&[][..], &[][..]));
    }

    let (other, new_tap) = self::nic();
    // This one has arrived before the new VM has continued.
    new_tap.network().incoming.push_back(frame(60, 5));
    let restored = snapshot.restore(&other).unwrap();
    restored.waiting.resume_for_test();
    let queues = DriverQueues {
        receive: restored.machine.first().queue(RECEIVE, 256),
        transmit: restored.machine.first().queue(TRANSMIT, 256),
        control: None,
    };
    let mut new = queues.moved(&restored.machine, &new_tap);
    new.receive.next_available = driver.receive.next_available;
    new.transmit.next_available = driver.transmit.next_available;
    wait_for_begin(&new);
    assert_eq!(new.received(), None);
    wait_until("the frames of the guest", || new.outgoing_len() == 2);
    new.settle();
    assert_eq!(new.sent(), [0, 1]);
    assert_eq!(new.outgoing(), [frame(60, 3), frame(60, 4)]);
    new.arrive([frame(60, 6)]);
    assert_eq!(new.received_frame(), Some(frame(60, 6)));
    assert_eq!(new.received(), None);

    // If the save fails, the old VM continues, and it has not lost anything.
    tap.network().room = usize::MAX;
    drop(stopped);
    driver.settle();
    driver.offer(3..10, 1000);
    assert_eq!(driver.received_frame(), Some(large_frame(5000, 1)));
    assert_eq!(driver.received_frame(), Some(frame(60, 2)));
    assert_eq!(driver.sent(), [0, 1]);
    assert_eq!(driver.outgoing(), [frame(60, 3), frame(60, 4)]);
}

/// The error names what differs, and comes before anybody uses the tap.
#[test]
fn another_interface_is_refused() {
    let (nic, tap) = nic();
    let (machine, devices) = machine(&nic);
    nic.set_link(false);
    Driver::start(machine.first(), &tap, COMMANDS, 256);
    let mut snapshot = save(machine, devices);
    let options = NicOptions { mac: MAC, mtu: MTU };
    let other_mac = NicOptions {
        mac: [0x52, 0x54, 0, 1, 2, 0xff],
        ..options.clone()
    };
    let other_mtu = NicOptions {
        mtu: 9000,
        ..options.clone()
    };
    for (options, expected) in [
        (
            other_mac,
            "the MAC address of the network interface differs: it was 52:54:00:01:02:03 when the \
             VM was saved, and is 52:54:00:01:02:ff now",
        ),
        (
            other_mtu,
            "the MTU of the network interface differs: it was 1500 when the VM was saved, and is \
             9000 now",
        ),
    ] {
        let (nic, tap) = nic_of(options);
        assert_eq!(snapshot.error(&nic).to_string(), expected);
        assert_unused(&tap);
        assert!(nic.has_link(), "the restore has changed the link");
    }

    // A tap that cannot be used, for example because it was deleted.
    let (nic, tap) = nic_of(options.clone());
    tap.network().is_gone = true;
    let error = snapshot.error(&nic).to_string();
    let expected = "cannot use the network interface: the tap has no interface, or it was deleted";
    assert_eq!(error, expected);
    assert_eq!(tap.network().checks, 1);
    assert_unused(&tap);
    assert!(nic.has_link());

    // A later version could offer a feature that this one does not have.
    let (nic, tap) = nic_of(options);
    let mut newer = snapshot.clone();
    newer.device().registers.offered_features |= 1 << 22;
    let error = newer.error(&nic).to_string();
    let expected = "the set of features of the network interface differs: it was 0x";
    assert!(error.starts_with(expected), "{error}");
    // The other way round, the guest keeps what it knows.
    let registers = &mut snapshot.device().registers;
    registers.offered_features &= !HOST_TSO4;
    let restored = snapshot.restore(&nic).unwrap();
    std::thread::sleep(WATCH);
    assert_unused(&tap);
    let device = restored.machine.first();
    device.write32(common::DEVICE_FEATURE_SELECT, 0);
    assert_eq!(device.read32(common::DEVICE_FEATURE) & HOST_TSO4 as u32, 0);
}

/// Another device of the VM ends the restore, after the state of the interface was good.
#[test]
fn a_restore_that_fails_later_changes_nothing() {
    let (nic, _tap) = nic();
    let (rng_description, _) = rng();
    let both = |nic: &Nic| {
        let (_, create) = rng();
        let description = rng_description.clone();
        let rng: Build =
            Box::new(move |host, thread| VirtioPci::new(host, thread, &description, create));
        [build(nic), rng]
    };
    let thread = DeviceThread::with_nics([&nic]).unwrap();
    let (machine, mut devices, _) = Machine::build_on(&thread, both(&nic), None).unwrap();
    nic.set_link(false);
    let stopped = devices.stop(TIMEOUT).unwrap();
    let mut saved = Saved::of(&machine);
    machine.end();
    drop(stopped);
    let DeviceState::Virtio(state) = &mut saved.pci.functions.last_mut().unwrap().device else {
        panic!("it is a virtio device");
    };
    state.registers.isr = 0xff;
    let (nic, tap) = self::nic();
    let thread = DeviceThread::with_nics([&nic]).unwrap();
    let result = Machine::build_on(&thread, both(&nic), Some(&saved)).map(|_| ());
    assert!(
        matches!(result, Err(PciNotRestored::Device { slot, .. }) if slot == (SLOT + 1).into()),
        "{result:?}"
    );
    assert!(nic.has_link());
    assert_unused(&tap);
}

/// Data from anywhere, with values that no interface has.
#[test]
fn impossible_states_of_an_interface_are_errors() {
    type Change = fn(&mut Snapshot);
    let (nic, tap) = nic();
    let (machine, devices) = machine(&nic);
    Driver::new(&machine, &tap, COMMANDS & !TSO6);
    let snapshot = save(machine, devices);
    let (nic, tap) = self::nic();
    let (size, link) = (
        "the size of the device configuration",
        "the status of the link",
    );
    let (pairs, offloads) = ("the number of pairs of queues", "the offloads");
    let cases: [(&str, Change); 13] = [
        (size, |s| s.device().registers.config.clear()),
        (size, |s| s.device().registers.config.truncate(11)),
        (size, |s| s.device().registers.config.push(0)),
        // The guest would have to answer an announcement, which nobody has asked for.
        (link, |s| s.device().registers.config[6] = 3),
        (link, |s| s.device().registers.config[7] = 1),
        (pairs, |s| s.device().registers.config[8] = 2),
        (pairs, |s| s.device().registers.config[8] = 0),
        (pairs, |s| s.nic().queue_pairs = 0),
        (pairs, |s| s.nic().queue_pairs = 2),
        (pairs, |s| s.nic().queue_pairs = u16::MAX),
        // More than the driver has chosen, and segments without checksums.
        (offloads, |s| s.nic().tcp6 = true),
        (offloads, |s| s.nic().checksum = false),
        (offloads, |s| s.device().registers.driver_features = 0),
    ];
    for (number, (item, change)) in cases.into_iter().enumerate() {
        let mut wrong = snapshot.clone();
        change(&mut wrong);
        let expected = InvalidState {
            device: "network interface",
            item,
        };
        let error = wrong.error(&nic);
        assert_eq!(error, DeviceNotRestored::Invalid(expected), "{number}");
    }

    // The state of another kind of device.
    let disk = crate::virtio::DiskState {
        id: vec![],
        flush_error: None,
        content: Default::default(),
    };
    for state in [BackendState::Empty, BackendState::Disk(disk)] {
        let mut wrong = snapshot.clone();
        wrong.device().backend = state;
        assert_eq!(wrong.error(&nic), DeviceNotRestored::OtherKind);
    }
    let (machine, mut devices) = Machine::with_devices([rng()]);
    let _stopped = devices.stop(TIMEOUT).unwrap();
    let rng_state = Snapshot::of(&machine);
    let expected = PciNotRestored::OtherDevice {
        slot: SLOT.into(),
        item: crate::pci_state::DeviceItem::Device,
        saved: 0x1044,
        device: 0x1041,
    };
    assert_eq!(rng_state.restore(&nic).map(|_| ()).unwrap_err(), expected);
    assert_eq!(tap.network().checks, 0);
    assert_unused(&tap);
    assert!(snapshot.restore(&nic).is_ok());
}

/// Whatever the state is, the restore succeeds or returns an error, and a guest that starts the
/// device again can use it.
#[test]
fn random_states_of_an_interface_do_no_harm() {
    let (nic, tap) = nic();
    let (machine, devices) = machine(&nic);
    let mut driver = Driver::new(&machine, &tap, COMMANDS);
    driver.offer(0..20, 1000);
    let original = save(machine, devices);
    let random = &mut Random(85);
    let mut restored = 0;
    for _ in 0..1000 {
        let mut snapshot = original.clone();
        for _ in 0..=random.within(0..3) {
            let value = random.next();
            match random.within(0..6) {
                0 => snapshot.nic().checksum ^= true,
                1 => snapshot.nic().tcp4 ^= true,
                2 => snapshot.nic().tcp6 ^= true,
                3 if random.one_in(4) => snapshot.nic().queue_pairs = value as u16,
                4 => snapshot.device().registers.driver_features ^= 1 << (value % 64),
                5 => {
                    let ring = random.within(0..3) as usize;
                    let ring = snapshot.device().rings[ring].get_or_insert_default();
                    ring.position.next_available = value as u16 % 40;
                }
                _ => {
                    let config = &mut snapshot.device().registers.config;
                    let at = value as usize % config.len();
                    config[at] ^= 1 << (value >> 32 & 7);
                }
            }
        }
        let (nic, tap) = self::nic();
        let Ok(moved) = snapshot.restore(&nic) else {
            assert_unused(&tap);
            continue;
        };
        restored += 1;
        moved.waiting.resume_for_test();
        moved.machine.first().reset();
        nic.set_link(true);
        let mut driver = Driver::new(&moved.machine, &tap, 0);
        driver.offer([0], 2000);
        driver.arrive([frame(60, 1)]);
        assert_eq!(driver.received_frame(), Some(frame(60, 1)));
    }
    println!("{restored} of 1000 were possible");
    // The numbers are the same each time.
    assert!((100..900).contains(&restored));
}

/// The guest sends, receives and changes its offloads all the time. All that it has sent leaves
/// once and in its order. Of what arrives, only a frame in the buffer can be lost.
#[test]
fn moves_lose_and_repeat_nothing_of_the_guest() {
    const COUNT: u16 = 32;
    let random = &mut Random(0x85);
    let (nic, mut tap) = nic();
    let (mut machine, mut devices) = machine(&nic);
    let driver = Driver::new(&machine, &tap, COMMANDS | HOST_CHECKSUM | HOST_TSO4);
    let mut queues = DriverQueues::of(driver);
    let mut bits = ALL_BITS;
    // The heads that the driver may use, and the seeds of the frames that have not left yet.
    let mut free: VecDeque<u16> = (0..COUNT).collect();
    let mut expected = VecDeque::new();
    let mut offered = 0_u16;
    let (mut seed, mut number, mut last) = (0_u8, 0_u32, 0_u32);
    let (mut held, mut received, mut lost, mut arrived) = (0, 0, 0, 0);
    for round in 0..100 {
        let mut driver = queues.moved(&machine, &tap);
        for _ in 0..random.within(5..40) {
            match random.within(0..10) {
                0..4 => {
                    if let Some(head) = free.pop_front() {
                        seed = seed.wrapping_add(1);
                        driver.send(head, &frame(60, seed), &[]);
                        expected.push_back(seed);
                    }
                }
                4..7 => {
                    // Its number is in the content.
                    number += 1;
                    let len = random.within(60..3000) as usize;
                    let mut frame = frame(len, 0);
                    if len > 1500 && bits & GUEST_TSO4 != 0 {
                        frame = large_frame(len, 0);
                    } else {
                        frame.truncate(HEADER + 1000);
                    }
                    frame[HEADER..][..4].copy_from_slice(&number.to_le_bytes());
                    arrived += 1;
                    driver.arrive([frame]);
                }
                7 => {
                    if offered < 128 {
                        // Few, so that frames have to wait for more.
                        let count = random.within(1..4) as u16;
                        let first = driver.receive.next_available;
                        driver.offer((first..first + count).map(|i| i % 256), 1000);
                        offered += count;
                    }
                }
                8 => {
                    let new = [0, GUEST_CHECKSUM, GUEST_CHECKSUM | GUEST_TSO4, ALL_BITS];
                    let new = new[random.within(0..4) as usize];
                    if random.one_in(4) {
                        // The result can come in the next VM, so this one waits for it.
                        assert_eq!(driver.execute(&set_offloads(new)), OK);
                        bits = new;
                    }
                }
                _ => {
                    let room = &mut tap.network().room;
                    *room = if random.one_in(2) { 0 } else { usize::MAX };
                }
            }
            for head in driver.sent() {
                free.push_back(head as u16);
            }
            while let Some((frame, lens)) = driver.received() {
                offered -= lens.len() as u16;
                let new = u32::from_le_bytes(frame[HEADER..][..4].try_into().unwrap());
                assert!(new > last, "{new} after {last}");
                (last, received) = (new, received + 1);
            }
        }
        held += usize::from(!expected.is_empty() && tap.network().room == 0);
        let check_outgoing = |driver: &Driver<'_>, expected: &mut VecDeque<u8>| {
            for sent in driver.outgoing() {
                assert_eq!(Some(sent), expected.pop_front().map(|seed| frame(60, seed)));
            }
        };
        let stopped = devices.stop(TIMEOUT).unwrap();
        check_outgoing(&driver, &mut expected);
        queues = DriverQueues::of(driver);
        let mut snapshot = Snapshot::of(&machine);
        assert_eq!(*snapshot.nic(), saved(bits), "{round}");
        machine.end();
        drop(stopped);
        let left = tap.network().incoming.len();
        let (nic, new_tap) = self::nic();
        let waiting;
        Restored {
            machine,
            devices,
            waiting,
        } = snapshot.restore(&nic).unwrap();
        assert_unused(&new_tap);
        // The network was not connected to the new tap before, so what was in the old one is lost.
        lost += left;
        tap = new_tap;
        waiting.resume_for_test();
        wait_until("the start", || {
            machine.functions[0].run_for_test();
            tap.network().reads > 0
        });
        assert_eq!(tap.network().offloads, [offloads(bits)], "{round}");
    }
    let mut driver = queues.moved(&machine, &tap);
    driver.settle();
    for seed in expected {
        assert_eq!(tap.network().outgoing.remove(0), frame(60, seed));
    }
    assert!(tap.network().outgoing.is_empty());
    free.extend(driver.sent().into_iter().map(|head| head as u16));
    assert_eq!(free.len(), COUNT.into());
    println!("{held} saves with frames that wait, {received} of {arrived} received, {lost} lost");
    assert!(held > 5 && received > 100);
    let missing = arrived - received - lost - tap.network().incoming.len();
    println!("{missing} were not in a tap");
    // At most the one in the buffer at each move.
    assert!(missing <= 100, "{missing}");
}
