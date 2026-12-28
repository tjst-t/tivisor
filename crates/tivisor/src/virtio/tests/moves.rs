//! Devices that are saved and continue in another VM (S-Q9). As in the tests for stops, the
//! test is also the only vCPU.

use super::super::registers::DEVICE;
use super::stops::{Guest, RUNNING, assert_quiet, assert_quiet_during, two_devices};
use super::*;
use crate::device_state::InvalidState;
use crate::devices::NotStopped;
use crate::pci::{DeviceNotRestored, DeviceState, PciFunction, PciNotSaved};
use crate::virtqueue::Random;

/// A VM that was created from saved data.
pub(super) struct Moved {
    pub(super) machine: Machine,
    pub(super) devices: Devices,
    /// The devices wait for this.
    pub(super) restored: RestoredDevices,
    pub(super) state: Arc<DiskState>,
}

/// Stops the devices, takes their state and ends the VM.
fn save(machine: Machine, mut devices: Devices) -> Saved {
    let stopped = devices.stop(TIMEOUT).unwrap();
    let saved = Saved::of(&machine);
    machine.end();
    // Otherwise the devices could write to the RAM of the old VM.
    drop(stopped);
    saved
}

/// Creates the devices of [`two_devices`] again. `change` can change the disk before.
fn restore_with(saved: &Saved, change: impl FnOnce(&DiskState)) -> Result<Moved, PciNotRestored> {
    let (disk, state) = Disk::device();
    change(&state);
    let devices = [disk, rng()].map(|(description, create)| -> Build {
        Box::new(move |host, thread| VirtioPci::new(host, thread, &description, create))
    });
    let (machine, devices, restored) = Machine::build_from(devices, Some(saved))?;
    Ok(Moved {
        machine,
        devices,
        restored: restored.unwrap(),
        state,
    })
}

pub(super) fn restore(saved: &Saved) -> Moved {
    let moved = restore_with(saved, |_| {}).unwrap();
    // Nothing is lost or added.
    assert!(Saved::of(&moved.machine) == *saved, "{:#?}", saved.pci);
    moved
}

/// The state of the disk.
fn disk(saved: &mut Saved) -> &mut VirtioState {
    let mut functions = saved.pci.functions.iter_mut();
    let function = functions
        .find(|function| function.slot == SLOT.into())
        .unwrap();
    match &mut function.device {
        DeviceState::Virtio(state) => state,
        other => panic!("{other:?}"),
    }
}

/// All that the driver can read. This also changes what is read, for example the ISR status.
fn registers(device: Device) -> Vec<u32> {
    let mut all: Vec<_> = (0..64).map(|i| device.config_read(i * 4)).collect();
    let mut add = |offset: u64, count: u64| {
        all.extend((0..count).map(|i| device.read32(offset + i * 4)));
    };
    add(0, common::LEN / 4);
    for select in 0..3 {
        device.write32(common::DEVICE_FEATURE_SELECT, select);
        device.write32(common::DRIVER_FEATURE_SELECT, select);
        device.write16(common::QUEUE_SELECT, select as u16);
        add(0, common::LEN / 4);
    }
    add(pci::CONFIG, 16);
    add(pci::VECTOR_TABLE, 3 * 4);
    add(pci::PENDING_BITS, 2);
    all.push(device.read8(pci::ISR).into());
    all
}

/// Each step of a driver, also those that change only what the next one means. RAM access is
/// allowed last, so that the device waits with its start.
const STEPS: [fn(Device); 28] = [
    |d| d.config_write(COMMAND, MEMORY),
    |d| d.enable_msix(),
    |d| d.write32(pci::VECTOR_TABLE + 12, 1),
    |d| d.write16(common::CONFIG_VECTOR, 0),
    |d| d.set_status(ACKNOWLEDGE),
    |d| d.set_status(ACKNOWLEDGE | DRIVER),
    |d| d.write32(common::DEVICE_FEATURE_SELECT, 1),
    |d| d.write32(common::DRIVER_FEATURE, 0b10),
    |d| d.write32(common::DRIVER_FEATURE_SELECT, 1),
    |d| d.write32(common::DRIVER_FEATURE, 1),
    // One feature needs another one, so it is refused at first.
    |d| d.write32(common::DRIVER_FEATURE_SELECT, 0),
    |d| d.write32(common::DRIVER_FEATURE, 0b01),
    |d| d.set_status(ACKNOWLEDGE | DRIVER | FEATURES_OK),
    |d| d.write32(common::DRIVER_FEATURE, 0b11),
    |d| d.set_status(ACKNOWLEDGE | DRIVER | FEATURES_OK),
    |d| assert_eq!(d.read8(common::GENERATION), 0),
    |d| assert_eq!(d.status(), ACKNOWLEDGE | DRIVER | FEATURES_OK),
    |d| {
        d.enable_queue(1, 16);
    },
    |d| d.write16(common::QUEUE_SELECT, 7),
    |d| d.write16(common::QUEUE_SELECT, 0),
    |d| d.write16(common::QUEUE_SIZE, 8),
    |d| d.write16(common::QUEUE_VECTOR, 1),
    |d| {
        d.write32(
            common::QUEUE_DESCRIPTORS,
            d.queue(0, 8).descriptors() as u32,
        )
    },
    |d| d.write32(common::QUEUE_AVAILABLE, d.queue(0, 8).available() as u32),
    |d| d.write32(common::QUEUE_USED, d.queue(0, 8).used() as u32),
    |d| d.write16(common::QUEUE_ENABLE, 1),
    |d| d.set_status(RUNNING),
    |d| d.enable_pci(),
];

#[test]
fn a_driver_can_continue_after_each_of_its_steps() {
    // What the driver finds without a move.
    let expected = |count: usize| {
        let (machine, ..) = two_devices();
        STEPS[..count].iter().for_each(|step| step(machine.first()));
        registers(machine.first())
    };
    let all = expected(STEPS.len());
    for count in 0..=STEPS.len() {
        println!("after {count} steps");
        let (machine, state, devices) = two_devices();
        STEPS[..count].iter().for_each(|step| step(machine.first()));
        assert_eq!(
            state.features.lock().unwrap().is_some(),
            count == STEPS.len()
        );
        let mut saved = save(machine, devices);
        assert_eq!(disk(&mut saved).running, count == STEPS.len());

        // Reading changes something, so this VM does nothing else.
        let first = restore(&saved);
        assert_eq!(registers(first.machine.first()), expected(count));

        let Moved {
            machine,
            restored,
            state,
            ..
        } = restore(&saved);
        let device = machine.first();
        restored.resume_for_test();
        let running = state.features.lock().unwrap().is_some();
        assert_eq!(running, count == STEPS.len());
        let messages = if running { vec![0x41, 0x42] } else { vec![] };
        assert_eq!(device.messages(), messages);
        STEPS[count..].iter().for_each(|step| step(device));
        assert_eq!(registers(device), all);
        let features = VERSION_1 | 0b11;
        assert_eq!(*state.features.lock().unwrap(), Some(features));
        for (index, size) in [(0, 8), (1, 16)] {
            let mut queue = device.queue(index, size);
            queue.offer_buffer(3, 64);
            device.notify(index);
            wait_until("the request", || state.in_flight() == 1);
            state.finish_one();
            assert_eq!(queue.wait_for_used(), (3, 4));
            wait_until("the interrupt", || {
                device.messages() == [0x41 + u32::from(index)]
            });
        }
    }
}

/// What the disk has to save in some moves. In the others, it depends on the threads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Left {
    Nothing,
    PutBack,
    Ended,
}

/// Moves a VM whose guest uses both devices. Requests wait for a limit, are in flight, have
/// failed or were not taken when the devices stop, and the guest can forbid access to RAM.
fn move_often(moves: usize) {
    let random = &mut Random(3);
    let (mut machine, mut state, mut devices) = two_devices();
    let mut other = machine.device(SLOT + 1).start();
    let mut finished = 0;
    let mut kinds = [0; 4];
    let first = Guest::new(machine.first());
    let mut parts = first.into_parts();
    for round in 0..moves {
        let mut guest = Guest::from_parts(machine.first(), parts);
        // On a busy host, the threads may never leave one of these.
        let left = [Left::Nothing, Left::PutBack, Left::Ended];
        let left = left.get(round % 50).copied();
        if let Some(left) = left {
            wait_until("all requests", || {
                for _ in 0..state.in_flight() {
                    state.finish_one();
                    finished += 1;
                }
                guest.collect();
                guest.returned == guest.offered
            });
            if left != Left::Nothing {
                guest.offer(2);
                wait_until("the requests", || state.in_flight() == 2);
            }
        } else {
            state.limited.store(random.one_in(2), Ordering::SeqCst);
            guest.offer(random.within(0..5) as usize);
        }
        other.offer_buffer(0, 64);
        machine.device(SLOT + 1).notify(0);
        (0..random.within(0..10)).for_each(|_| std::thread::yield_now());
        let forbids = left.map_or_else(|| random.one_in(4), |left| left == Left::Ended);
        let stopped = std::thread::scope(|scope| {
            let stop = scope.spawn(|| {
                if forbids {
                    machine.first().config_write(COMMAND, MEMORY);
                }
                devices.stop(TIMEOUT).unwrap()
            });
            if left == Some(Left::Ended) {
                // Before that, the requests could still return to the guest.
                machine.first().wait_for_stop_during_io();
            }
            wait_until("the stop", || {
                if state.in_flight() > 0 {
                    let fails = match left {
                        None => random.one_in(4),
                        // The second one ends, so the first one cannot go back to the ring.
                        Some(left) => left == Left::PutBack && state.in_flight() == 2,
                    };
                    if fails {
                        state.fail_one();
                    } else {
                        state.finish_one();
                        finished += 1;
                    }
                }
                stop.is_finished()
            });
            stop.join().unwrap()
        });
        parts = guest.into_parts();
        let mut saved = Saved::of(&machine);
        machine.end();
        drop(stopped);
        let queue = disk(&mut saved).rings[0].clone().unwrap();
        let is_expected = match left {
            None => true,
            Some(Left::Nothing) => queue.put_back.is_empty() && queue.ended.is_empty(),
            Some(Left::PutBack) => queue.put_back.len() == 1,
            Some(Left::Ended) => queue.ended.len() == 2,
        };
        assert!(is_expected, "{left:?}: {queue:?}");
        kinds[0] += usize::from(queue.put_back.is_empty() && queue.ended.is_empty());
        kinds[1] += usize::from(!queue.put_back.is_empty());
        kinds[2] += usize::from(!queue.ended.is_empty());
        kinds[3] += usize::from(!queue.position.next_available.is_multiple_of(8));

        let moved = restore(&saved);
        (machine, state, devices) = (moved.machine, moved.state, moved.devices);
        moved.restored.resume_for_test();
        let device = machine.first();
        if forbids {
            assert_eq!(device.messages(), []);
            device.enable_pci();
        }
        let messages = device.messages();
        assert!(!messages.is_empty() && messages.iter().all(|&data| data == 0x41));
        let mut guest = Guest::from_parts(device, parts);
        guest.collect();
        parts = guest.into_parts();
        other = other.moved(&machine);
        assert_eq!(other.wait_for_used(), (0, 64));
    }
    println!("nothing left, put back, ended, not at the beginning of the ring: {kinds:?}");
    // Two moves that follow each other have different places in the ring.
    assert!(!kinds.contains(&0), "{kinds:?}");
    let mut guest = Guest::from_parts(machine.first(), parts);
    guest.device.notify(0);
    wait_until("all requests", || {
        for _ in 0..state.in_flight() {
            state.finish_one();
            finished += 1;
        }
        guest.collect();
        guest.returned == guest.offered
    });
    assert_eq!(finished, guest.offered, "a request ended twice");
    // The device keeps nothing back.
    std::thread::sleep(WATCH);
    assert_eq!(state.in_flight(), 0);
    let expected = guest.offered % (1 << 16);
    assert_eq!(usize::from(guest.queue.used_index()), expected);
}

#[test]
fn moves_lose_and_repeat_no_request() {
    move_often(1000);
}

/// The guest gets what ended before, and the device tries the others again.
#[test]
fn requests_that_were_put_back_begin_again_in_the_new_vm() {
    let (machine, state, devices) = two_devices();
    let mut queue = machine.first().start();
    (0..4).for_each(|head| queue.offer_buffer(head, 64));
    machine.first().notify(0);
    wait_until("the requests", || state.in_flight() == 4);
    for _ in 0..2 {
        state.fail_one();
        state.finish_one();
    }
    let mut saved = save(machine, devices);
    let ring = disk(&mut saved).rings[0].clone().unwrap();
    assert_eq!(
        (&ring.put_back[..], &ring.ended[..]),
        (&[0, 2][..], &[][..])
    );
    let moved = restore(&saved);
    queue = queue.moved(&moved.machine);
    assert_quiet(&moved.machine);
    assert_eq!(moved.state.in_flight(), 0);
    moved.restored.resume_for_test();
    wait_until("the next attempts", || moved.state.in_flight() == 2);
    (0..2).for_each(|_| moved.state.finish_one());
    let ends = [(); 4].map(|()| queue.wait_for_used());
    assert_eq!(ends, [(1, 4), (3, 4), (0, 4), (2, 4)]);
}

/// Interrupts can be lost with the old VM, so the driver gets one for each queue, once.
#[test]
fn each_queue_gets_one_interrupt_after_a_move() {
    for msix in [true, false] {
        let (machine, _, devices) = two_devices();
        let device = machine.first();
        device.enable_pci();
        if msix {
            device.enable_msix();
        }
        device.negotiate(VERSION_1);
        // The driver wants no interrupts for requests. This one comes anyway.
        let queue = device.enable_queue(1, 8);
        machine.memory.guest_store_u16(queue.available(), 1);
        // This queue has a vector, but it is not enabled.
        device.write16(common::QUEUE_SELECT, 0);
        device.write16(common::QUEUE_VECTOR, 1);
        device.set_status(RUNNING);
        machine.device(SLOT + 1).start();
        // Read before, so that only the device can set it.
        device.read8(pci::ISR);
        if msix {
            device.write32(pci::VECTOR_TABLE + 2 * 16 + 12, 1);
        }
        let Moved {
            machine,
            mut devices,
            restored,
            ..
        } = restore(&save(machine, devices));
        let device = machine.first();
        let all = |device: Device| {
            let pending = device.read32(pci::PENDING_BITS);
            (device.messages(), pending, device.read8(pci::ISR))
        };
        assert_eq!(all(device), (vec![], 0, 0));
        restored.resume_for_test();
        if msix {
            assert_eq!(all(device), (vec![], 0b100, 0));
            device.write32(pci::VECTOR_TABLE + 2 * 16 + 12, 0);
            assert_eq!(all(device), (vec![0x42], 0, 0));
        } else {
            assert_eq!(all(device), (vec![], 0, 1));
        }
        assert_eq!(machine.device(SLOT + 1).messages(), [0x41]);
        // Not after another stop.
        drop(devices.stop(TIMEOUT).unwrap());
        assert_eq!(all(device), (vec![], 0, 0));
        assert_eq!(machine.device(SLOT + 1).messages(), []);
    }
}

/// The driver has not read the ISR status yet, so it must find the same in the new VM.
#[test]
fn the_isr_status_moves_too() {
    for isr in 1..=3 {
        let (machine, state, devices) = two_devices();
        let device = machine.first();
        device.enable_pci();
        device.negotiate(VERSION_1);
        let mut queue = device.enable_queue(0, 8);
        device.set_status(RUNNING);
        if isr & 1 != 0 {
            queue.offer_buffer(0, 64);
            device.notify(0);
            wait_until("the request", || state.in_flight() == 1);
            state.finish_one();
            queue.wait_for_used();
        }
        if isr & 2 != 0 {
            machine.functions[0].change_config(|config| config[0] = 7);
        }
        // The stop waits until the device has set the status.
        let mut saved = save(machine, devices);
        assert_eq!(disk(&mut saved).registers.isr, isr);
        let moved = restore(&saved);
        let device = moved.machine.first();
        assert_eq!(device.read8(pci::ISR), isr);
        // Reading has cleared it.
        assert_eq!(device.read8(pci::ISR), 0);
        moved.restored.resume_for_test();
        assert_eq!(device.read8(pci::ISR), 1);
    }
}

/// The driver has masked a vector, and the device has to send its interrupt later.
#[test]
fn pending_interrupts_move_too() {
    let (machine, _, devices) = two_devices();
    let device = machine.first();
    device.start();
    device.write32(pci::VECTOR_TABLE + 12, 1);
    machine.functions[0].change_config(|config| config[0] = 7);
    assert_eq!(device.read32(pci::PENDING_BITS), 0b001);
    assert_eq!(device.messages(), []);
    let moved = restore(&save(machine, devices));
    let device = moved.machine.first();
    assert_eq!(device.read32(pci::PENDING_BITS), 0b001);
    moved.restored.resume_for_test();
    // Only the queue gets an interrupt because of the move.
    assert_eq!(device.messages(), [0x41]);
    device.write32(pci::VECTOR_TABLE + 12, 0);
    assert_eq!(device.messages(), [0x40]);
    assert_eq!(device.read32(pci::PENDING_BITS), 0);
}

/// An error after the restore of the devices ends the new VM. The old one can still use the
/// same disk, so the new devices must have done nothing.
#[test]
fn devices_wait_until_they_are_told_to_continue() {
    let (machine, state, devices) = two_devices();
    // The requests stay in the ring. This is before the start, because a turn that has begun
    // would still take them.
    state.held.store(true, Ordering::SeqCst);
    let mut guest = Guest::new(machine.first());
    guest.offer(2);
    let parts = guest.into_parts();
    let saved = save(machine, devices);
    for resume in [false, true] {
        let mut moved = restore(&saved);
        let device = moved.machine.first();
        device.notify(0);
        assert_quiet(&moved.machine);
        assert_eq!(moved.state.turns.load(Ordering::SeqCst), 0);
        let error = moved.devices.stop(TIMEOUT).err();
        assert_eq!(error, Some(NotStopped::InUse));
        if resume {
            moved.restored.resume_for_test();
            let mut guest = Guest::from_parts(device, parts);
            wait_until("the requests", || moved.state.in_flight() == 2);
            guest.finish(&moved.state);
            break;
        }
        drop(moved.restored);
        device.notify(0);
        assert_quiet(&moved.machine);
        assert_eq!(moved.state.turns.load(Ordering::SeqCst), 0);
        // The end of the VM needs no resume.
        moved.machine.end();
    }
}

/// The new VM may be saved again before its devices have checked the indexes in RAM.
#[test]
fn a_vm_can_be_saved_again_at_once() {
    let (machine, state, devices) = two_devices();
    let mut guest = Guest::new(machine.first());
    guest.offer(3);
    wait_until("the requests", || state.in_flight() == 3);
    // The last request ends, so the others cannot go back to the ring.
    (0..2).for_each(|_| state.fail_one());
    state.finish_one();
    let mut parts = guest.into_parts();
    let mut saved = save(machine, devices);
    for bus_master in [true, false, false, true] {
        let moved = restore_with(&saved, |state| state.held.store(true, Ordering::SeqCst));
        let moved = moved.unwrap();
        let command = if bus_master { BUS_MASTER } else { 0 };
        moved
            .machine
            .first()
            .config_write(COMMAND, MEMORY | command);
        moved.restored.resume_for_test();
        parts = Guest::from_parts(moved.machine.first(), parts).into_parts();
        saved = save(moved.machine, moved.devices);
        assert_eq!(disk(&mut saved).rings[0].as_ref().unwrap().put_back, [0, 1]);
    }
    let moved = restore(&saved);
    moved.restored.resume_for_test();
    wait_until("the requests", || moved.state.in_flight() == 2);
    let mut guest = Guest::from_parts(moved.machine.first(), parts);
    (0..2).for_each(|_| moved.state.finish_one());
    wait_until("the results", || {
        guest.collect();
        guest.returned == 3
    });
}

/// The driver may have read the configuration in parts. It must see that a part has changed.
#[test]
fn the_generation_of_the_configuration_moves_too() {
    for read in [false, true] {
        let (machine, _, devices) = two_devices();
        machine.first().start();
        machine.first().read8(common::GENERATION);
        machine.functions[0].change_config(|config| config[0] = 7);
        if read {
            assert_eq!(machine.first().read8(common::GENERATION), 1);
        }
        let moved = restore(&save(machine, devices));
        let device = moved.machine.first();
        let change = |value| moved.machine.functions[0].change_config(|c| c[1] = value);
        change(8);
        assert_eq!(device.read_bytes(pci::CONFIG), [7, 1, 2, 3]);
        assert_eq!(device.messages(), []);
        moved.restored.resume_for_test();
        assert_eq!(device.read_bytes(pci::CONFIG), [7, 8, 2, 3]);
        assert_eq!(device.read8(common::GENERATION), 1 + u8::from(read));
        assert_eq!(device.messages(), [0x41, 0x40]);
        // Registers survive a reset, as in the old VM.
        device.reset();
        assert_eq!(device.read_bytes(pci::CONFIG), [7, 8, 2, 3]);
    }
}

/// A new version of the device can have more features, but the guest must not see them.
#[test]
fn a_guest_sees_only_the_features_that_it_had() {
    let (machine, _, devices) = two_devices();
    machine.first().start();
    let mut saved = save(machine, devices);
    let old = VERSION_1 | INDIRECT_DESCRIPTORS | 0b10;
    disk(&mut saved).registers.offered_features = old;
    let moved = restore(&saved);
    moved.restored.resume_for_test();
    let device = moved.machine.first();
    for _ in 0..2 {
        let halves = [0, 1].map(|half| {
            device.write32(common::DEVICE_FEATURE_SELECT, half);
            u64::from(device.read32(common::DEVICE_FEATURE))
        });
        assert_eq!(halves[0] | halves[1] << 32, old);
        device.reset();
    }
    device.set_status(ACKNOWLEDGE | DRIVER);
    device.choose_features(VERSION_1 | 0b11);
    device.set_status(ACKNOWLEDGE | DRIVER | FEATURES_OK);
    assert_eq!(device.status(), ACKNOWLEDGE | DRIVER);
}

/// The guest could otherwise prevent that its VM moves (S-Q5).
#[test]
fn a_device_that_has_failed_moves_too() {
    let (machine, _, devices) = two_devices();
    let mut queue = machine.first().start();
    let mut other = machine.device(SLOT + 1).start();
    queue.offer(100);
    machine.first().notify(0);
    wait_until("the failure", || {
        machine.first().status() == RUNNING | NEEDS_RESET
    });
    failure(&machine);
    let mut saved = save(machine, devices);
    let state = disk(&mut saved);
    assert!(!state.running);
    assert_eq!(state.rings, [None, None]);
    // Twice, because the new VM is not different from the first one.
    for _ in 0..2 {
        let moved = restore(&saved);
        let device = moved.machine.first();
        queue = queue.moved(&moved.machine);
        let error = failure(&moved.machine);
        assert!(error.contains("before the VM was saved"), "{error}");
        moved.restored.resume_for_test();
        // The interrupt about the failure was sent before.
        assert_eq!(device.messages(), []);
        queue.offer_buffer(1, 64);
        other = other.moved(&moved.machine);
        // The other device works meanwhile.
        assert_quiet_during(&moved.machine, &[SLOT], || {
            device.notify(0);
            moved.machine.device(SLOT + 1).messages();
            moved.machine.device(SLOT + 1).read_random(&mut other);
        });
        assert_eq!(device.status(), RUNNING | NEEDS_RESET);
        assert_eq!(moved.state.turns.load(Ordering::SeqCst), 0);
        saved = save(moved.machine, moved.devices);
    }
    let moved = restore(&saved);
    moved.restored.resume_for_test();
    let device = moved.machine.first();
    device.reset();
    let mut guest = Guest::new(device);
    guest.offer(1);
    wait_until("the request", || moved.state.in_flight() == 1);
    guest.finish(&moved.state);
}

/// The guest can write the indexes at any time, also right before the VM is saved.
#[test]
fn wrong_indexes_in_ram_stop_only_their_device() {
    const SIZE: u16 = 8;
    let (machine, state, devices) = two_devices();
    let mut guest = Guest::new(machine.first());
    for _ in 0..3 {
        guest.offer(3);
        wait_until("the requests", || state.in_flight() == 3);
        (0..3).for_each(|_| state.finish_one());
        wait_until("the results", || {
            guest.collect();
            guest.returned == guest.offered
        });
    }
    guest.offer(3);
    wait_until("the requests", || state.in_flight() == 3);
    (0..2).for_each(|_| state.fail_one());
    state.finish_one();
    let mut other = machine.device(SLOT + 1).start();
    let [available, used] = [guest.queue.available() + 2, guest.queue.used() + 2];
    let parts = guest.into_parts();
    let mut saved = save(machine, devices);
    let position = disk(&mut saved).rings[0].as_ref().unwrap().position;
    assert_eq!((position.next_available, position.next_used), (12, 10));

    let random = &mut Random(4);
    let mut kinds = [0; 2];
    for round in 0..500 {
        let mut near = |index: u16| match random.within(0..4) {
            0 => random.next() as u16,
            1 => index,
            _ => index
                .wrapping_add(random.within(0..24) as u16)
                .wrapping_sub(12),
        };
        let (new_available, new_used) = (near(12), near(10));
        let moved = restore_with(&saved, |state| {
            state.immediate.store(true, Ordering::SeqCst)
        });
        let moved = moved.unwrap();
        let machine = &moved.machine;
        machine.memory.guest_store_u16(available, new_available);
        machine.memory.guest_store_u16(used, new_used);
        moved.restored.resume_for_test();
        let far = new_used.wrapping_sub(10).min(10u16.wrapping_sub(new_used)) > SIZE;
        let device = machine.first();
        if far || new_available.wrapping_sub(12) > SIZE {
            kinds[0] += 1;
            // Only the first work of the device finds this.
            failure(machine);
            assert_eq!(device.status(), RUNNING | NEEDS_RESET);
        } else if new_available == 12 {
            kinds[1] += 1;
            wait_until("the requests", || machine.memory.guest_load_u16(used) == 12);
            assert_eq!(device.status(), RUNNING, "round {round}");
        }
        other = other.moved(machine);
        machine.device(SLOT + 1).messages();
        // In each VM, it is the first request.
        (other.next_available, other.next_used) = (0, 0);
        machine.device(SLOT + 1).read_random(&mut other);
    }
    println!("failed, continued: {kinds:?}");
    // The numbers are the same each time.
    assert!(kinds.iter().all(|&count| count >= 50));
    drop(parts);
}

/// The lists of the queue belong to the saved data, but the position that they must fit also
/// follows from what the guest did. So this is no error of the restore either.
#[test]
fn wrong_positions_stop_only_their_device() {
    let (machine, _, devices) = two_devices();
    machine.first().start();
    machine.device(SLOT + 1).start();
    let saved = save(machine, devices);
    let wrong: [fn(&mut QueueState); 4] = [
        |queue| queue.position.next_available = 9,
        |queue| queue.position.next_available = 1,
        |queue| queue.put_back.push(0),
        |queue| {
            queue.position.next_available = 2;
            queue.ended = vec![(1, 0)];
            queue.put_back = vec![1];
        },
    ];
    for change in wrong {
        let mut saved = saved.clone();
        change(disk(&mut saved).rings[0].as_mut().unwrap());
        let moved = restore_with(&saved, |_| {}).unwrap();
        let device = moved.machine.first();
        assert_eq!(device.status(), RUNNING | NEEDS_RESET);
        failure(&moved.machine);
        assert_eq!(device.messages(), []);
        moved.restored.resume_for_test();
        assert_eq!(device.messages(), [0x40]);
        let mut queue = moved.machine.device(SLOT + 1).queue(0, 8);
        moved.machine.device(SLOT + 1).messages();
        moved.machine.device(SLOT + 1).read_random(&mut queue);
        device.reset();
        let mut guest = Guest::new(device);
        guest.offer(1);
        wait_until("the request", || moved.state.in_flight() == 1);
        guest.finish(&moved.state);
    }
}

fn saved_while_running() -> Saved {
    let (machine, _, devices) = two_devices();
    machine.first().start_with(VERSION_1 | 0b11, 8);
    machine.device(SLOT + 1).start();
    save(machine, devices)
}

#[track_caller]
fn restore_error(saved: &Saved, change: impl FnOnce(&DiskState)) -> DeviceNotRestored {
    match restore_with(saved, change).map(|_| ()) {
        Err(PciNotRestored::Device {
            slot: PCI_SLOT,
            error,
        }) => error,
        other => panic!("{other:?}"),
    }
}

#[test]
fn impossible_states_are_errors() {
    fn stop(state: &mut VirtioState) {
        state.running = false;
        state.rings.fill(None);
    }
    type Change = fn(&mut VirtioState);
    let cases: [(&str, Change); 26] = [
        ("the offered features", |s| {
            s.registers.offered_features |= 1 << 40
        }),
        ("the offered features", |s| {
            s.registers.offered_features &= !VERSION_1
        }),
        ("the status", |s| s.registers.status |= 0x20),
        ("the status", |s| s.registers.status &= !FEATURES_OK),
        ("a vector", |s| s.registers.config_vector = 3),
        ("a vector", |s| s.registers.queues[1].vector = 0xfffe),
        ("the number of queues", |s| s.registers.queues.truncate(1)),
        ("the largest size of a queue", |s| {
            s.registers.queues[1].max_size = 128
        }),
        ("the ISR status", |s| s.registers.isr = 4),
        ("the size of the device configuration", |s| {
            s.registers.config.truncate(63)
        }),
        ("the size or the addresses of a queue", |s| {
            s.registers.queues[0].size = 0
        }),
        ("the size or the addresses of a queue", |s| {
            s.registers.queues[0].size = 7
        }),
        ("the size or the addresses of a queue", |s| {
            s.registers.queues[0].size = 512
        }),
        ("the size or the addresses of a queue", |s| {
            s.registers.queues[0].descriptors = !15
        }),
        ("the size or the addresses of a queue", |s| {
            s.registers.queues[0].used += 1
        }),
        ("the size or the addresses of a queue", |s| {
            // The second queue has no addresses, but nobody could use address 0 by mistake.
            s.registers.queues[1].available = 1 << 40;
            s.registers.queues[1].enabled = true;
        }),
        ("the features of the driver", |s| {
            s.registers.driver_features = VERSION_1 | 0b01
        }),
        ("the features of the driver", |s| {
            s.registers.driver_features |= 1 << 40
        }),
        ("the features of the driver", |s| {
            s.registers.offered_features &= !0b01
        }),
        ("a queue before the features", |s| {
            stop(s);
            s.registers.status = ACKNOWLEDGE | DRIVER;
        }),
        ("a device that must not run", |s| {
            s.registers.status |= NEEDS_RESET
        }),
        ("a device that must not run", |s| {
            s.registers.status &= !DRIVER_OK
        }),
        ("the positions of the queues", |s| s.running = false),
        ("the positions of the queues", |s| s.rings[0] = None),
        ("the positions of the queues", |s| {
            s.rings[1] = Some(QueueState::default())
        }),
        ("the positions of the queues", |s| s.rings.truncate(1)),
    ];
    let saved = saved_while_running();
    for (number, (item, change)) in cases.into_iter().enumerate() {
        let mut saved = saved.clone();
        change(disk(&mut saved));
        let device = DEVICE;
        let expected = DeviceNotRestored::Invalid(InvalidState { device, item });
        assert_eq!(restore_error(&saved, |_| {}), expected, "{number}");
    }

    let mut wrong = saved.clone();
    disk(&mut wrong).vectors.truncate(2);
    let error = restore_error(&wrong, |_| {});
    assert!(matches!(error, DeviceNotRestored::Vectors(_)), "{error:?}");

    // The kind of the state has to fit the device, in both directions.
    let device_of = |saved: &Saved, slot| {
        let mut functions = saved.pci.functions.iter();
        functions.position(|f| f.slot == slot).unwrap()
    };
    let (bridge, disk) = (device_of(&saved, 0.into()), device_of(&saved, SLOT.into()));
    for (from, to) in [(bridge, disk), (disk, bridge)] {
        let mut wrong = saved.clone();
        wrong.pci.functions[to].device = saved.pci.functions[from].device.clone();
        let error = restore_with(&wrong, |_| {}).map(|_| ()).unwrap_err();
        let slot = saved.pci.functions[to].slot;
        let error_of_device = DeviceNotRestored::OtherKind;
        let expected = PciNotRestored::Device {
            slot,
            error: error_of_device,
        };
        assert_eq!(error, expected);
    }
}

#[test]
fn a_host_that_cannot_continue_a_device_ends_the_restore() {
    let saved = saved_while_running();
    let changes: [fn(&DiskState); 3] = [
        |state| state.refuse_start.store(true, Ordering::SeqCst),
        |state| state.panic_in("start"),
        |state| state.panic_in("set_state"),
    ];
    for change in changes {
        let error = restore_error(&saved, change);
        assert!(matches!(error, DeviceNotRestored::Host(_)), "{error:?}");
    }
}

#[test]
fn only_stopped_devices_have_a_state() {
    let (machine, state, mut devices) = two_devices();
    let error = machine.handle.pci_state();
    assert_eq!(error, Err(PciNotSaved::NotStopped { slot: SLOT.into() }));
    let stopped = devices.stop(TIMEOUT).unwrap();
    assert!(machine.handle.pci_state().is_ok());
    // The control thread does not know about this reset yet.
    let change = machine.functions[0].bar_write(pci::BAR, common::STATUS, &[0]);
    let error = machine.handle.pci_state();
    assert_eq!(error, Err(PciNotSaved::Changing));
    machine.finish(change);
    assert!(machine.handle.pci_state().is_ok());
    state.panic_in("state");
    let error = machine.handle.pci_state();
    assert_eq!(error, Err(PciNotSaved::Bug { slot: SLOT.into() }));
    drop(stopped);

    let (disk, state) = Disk::device();
    state.has_no_state.store(true, Ordering::SeqCst);
    let (machine, mut devices) = Machine::with_devices([rng(), disk]);
    let _stopped = devices.stop(TIMEOUT).unwrap();
    let error = machine.handle.pci_state();
    assert_eq!(
        error,
        Err(PciNotSaved::NotSaveable {
            slot: (SLOT + 1).into()
        })
    );
}

/// Whatever the data is, the restore succeeds or returns an error, and the other device works.
#[test]
fn random_states_do_no_harm() {
    let random = &mut Random(5);
    let original = saved_while_running();
    let mut restored = 0;
    for _ in 0..2000 {
        let mut saved = original.clone();
        for _ in 0..=random.within(0..3) {
            change_randomly(disk(&mut saved), random);
        }
        let new = restore_with(&saved, |state| {
            state.immediate.store(true, Ordering::SeqCst)
        });
        let Ok(moved) = new else {
            continue;
        };
        restored += 1;
        moved.restored.resume_for_test();
        let mut queue = moved.machine.device(SLOT + 1).queue(0, 8);
        moved.machine.device(SLOT + 1).messages();
        moved.machine.device(SLOT + 1).read_random(&mut queue);
        moved.machine.first().reset();
    }
    println!("{restored} of 2000 were possible");
    // The numbers are the same each time.
    assert!((200..1800).contains(&restored));
}

fn change_randomly(state: &mut VirtioState, random: &mut Random) {
    let value = match random.within(0..5) {
        0 => 0,
        1 => u64::MAX,
        2 => 1 << random.within(0..64),
        3 => random.within(0..20),
        _ => random.next(),
    };
    let queue = random.within(0..2) as usize;
    let registers = &mut state.registers;
    match random.within(0..24) {
        0 => registers.offered_features ^= value,
        1 => registers.driver_features ^= value,
        2 => registers.device_feature_select = value as u32,
        3 => registers.driver_feature_select = value as u32,
        4 => registers.status = value as u8,
        5 => registers.config_vector = value as u16,
        6 => registers.queue_select = value as u16,
        7 => registers.isr = value as u8,
        8 => registers.config.resize(value as usize % 200, 1),
        9 => registers.generation = value as u8,
        10 => registers.queues[queue].size = value as u16,
        11 => registers.queues[queue].vector = value as u16,
        12 => registers.queues[queue].descriptors = value,
        13 => registers.queues[queue].available = value,
        14 => registers.queues[queue].used = value,
        15 => registers.queues[queue].enabled ^= true,
        16 => state.running ^= true,
        17 => state.rings[queue] = None,
        18 => state.vectors[queue].address = value,
        19 => state.vectors[queue].pending ^= true,
        _ => {
            let ring = state.rings[queue].get_or_insert_default();
            match random.within(0..4) {
                0 => ring.position.next_available = value as u16,
                1 => ring.position.next_used = value as u16,
                2 => {
                    let count = random.within(0..10) as u16;
                    ring.put_back = (0..count).map(|i| i ^ value as u16).collect();
                    ring.position.next_available = ring.position.next_used.wrapping_add(count);
                }
                _ => ring.ended.push((value as u16, value as u32)),
            }
        }
    }
}

#[track_caller]
fn failure(machine: &Machine) -> String {
    match machine.events.lock().unwrap().recv_timeout(TIMEOUT) {
        Ok(Event::DeviceFailed {
            slot: PCI_SLOT,
            error,
        }) => error,
        other => panic!("{other:?}"),
    }
}
