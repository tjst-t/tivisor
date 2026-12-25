//! Random accesses to all registers.
//!
//! `cargo test` runs a short version. The long one, with 100 machines and a new seed every
//! time:
//!
//! ```text
//! cargo test --release --config profile.release.debug-assertions=true \
//!     --config profile.release.overflow-checks=true -p tivisor \
//!     --lib virtio::tests::random -- --ignored --nocapture
//! ```

use std::time::{SystemTime, UNIX_EPOCH};

use super::*;
use crate::virtqueue::Random;

/// One access of a vCPU that knows where the registers are, but not what they do.
fn access(device: &Device, random: &mut Random) {
    // Mostly small and valid values, so that the device gets into all of its states.
    let value = match random.within(0..6) {
        0 => random.next(),
        1 => 0,
        2 => 1,
        3 => random.within(0..0x100),
        4 => 1 << random.within(0..64),
        _ => 0x10_0000 + random.within(0..0x100) * 0x100,
    };
    let len = [1, 2, 4, 8, 3, 7][random.within(0..6) as usize];
    let data = &value.to_le_bytes()[..len];
    let (bus, machine) = (device.machine.bus(), device.machine);
    let write = !random.one_in(4);
    let aligned = |offset: u64| offset / len as u64 * len as u64;
    let address = match random.within(0..8) {
        // The whole configuration space. Accesses may cross its end.
        0 => device.config_address(random.within(0..0x1000) as u16),
        // The header would hide the device most of the time.
        1 | 2 => device.config_address(aligned(random.within(0x40..0x100)) as u16),
        3 => device.bar + random.within(0..0x1_0000 - 8),
        4 => device.bar + 0x1000 * random.within(0..9) + aligned(random.within(0..0x40)),
        _ => device.bar + aligned(random.within(0..common::LEN)),
    };
    let change = if write {
        bus.mmio_write(address, data)
    } else {
        bus.mmio_read(address, &mut [0xff; 8][..len])
    };
    machine.finish(change);
}

/// Leads the device to a random step of its start.
fn begin(device: &Device, random: &mut Random) {
    let steps = random.within(0..8).min(4);
    device.config_write_bytes(COMMAND, &[(MEMORY | BUS_MASTER) as u8]);
    if steps > 0 {
        device.set_status(0);
        device.set_status(ACKNOWLEDGE | DRIVER);
        device.choose_features(VERSION_1 | random.next() & EVENT_INDEX);
    }
    if steps > 1 {
        device.set_status(ACKNOWLEDGE | DRIVER | FEATURES_OK);
    }
    if steps > 2 {
        // Sometimes with rings that make no sense.
        let mut queue = device.enable_queue(0, 8);
        if !random.one_in(3) {
            (0..4).for_each(|head| queue.offer_buffer(head, 64));
        } else {
            let garbage: Vec<_> = (0..0x1000)
                .flat_map(|_| random.next().to_le_bytes())
                .collect();
            queue.memory.guest_write(queue.ram, &garbage);
        }
    }
    if steps > 3 {
        device.set_status(ACKNOWLEDGE | DRIVER | FEATURES_OK | DRIVER_OK);
        device.notify(0);
    }
}

/// Moves the BARs of all devices back to their places, and resets the devices.
fn reset_all(places: &[Device]) {
    // All of them first. As long as another BAR covers the place of a device, a reset would
    // reach the wrong one.
    places.iter().for_each(Device::move_bar);
    for device in places {
        device.enable_pci();
        device.reset();
    }
}

/// Two vCPUs use the same devices at the same time, while the I/O of the disk needs some time
/// and the host refuses some ioeventfds. In the end the devices must work again, and the last
/// one must never have stopped.
///
/// Returns how often a vCPU used the disk during its I/O. On a busy host, this can be 0.
fn run(seed: u64, accesses: u32) -> usize {
    println!("seed {seed:#x}");
    let (disk, state) = Disk::device();
    let state = &state;
    let machine = &Machine::new([disk, rng(), rng()]);
    let places = [SLOT, SLOT + 1].map(|slot| machine.device(slot));
    // The other vCPUs cannot move a BAR to this address by accident.
    let quiet = Device {
        bar: machine.device(SLOT + 2).bar & !0xffff_ffff | 0x5a5a_0000,
        ..machine.device(SLOT + 2)
    };
    quiet.move_bar();
    let running = &AtomicUsize::new(2);
    // How often a vCPU changed a register while the disk had I/O in flight.
    let busy = &AtomicUsize::new(0);
    std::thread::scope(|scope| {
        // The kernel.
        scope.spawn(move || {
            let mut random = Random(seed ^ 0x5555);
            while running.load(Ordering::SeqCst) > 0 {
                state.immediate.store(random.one_in(4), Ordering::SeqCst);
                for log in &machine.logs[..2] {
                    let left = random.within(0..4) as usize;
                    log.ioeventfds_left.store(left, Ordering::SeqCst);
                }
                for _ in 0..random.within(0..100) {
                    std::thread::yield_now();
                }
                if state.in_flight() > 0 {
                    state.finish_one();
                }
            }
        });
        for vcpu in 0..2 {
            scope.spawn(move || {
                let _end = OnDrop(|| {
                    running.fetch_sub(1, Ordering::SeqCst);
                });
                let mut random = Random(seed.wrapping_add(vcpu));
                for i in 0..accesses {
                    // The disk and the first entropy device, whose BARs can move.
                    for slot in [SLOT, SLOT + 1] {
                        let mut device = Device {
                            machine,
                            slot,
                            bar: 0,
                        };
                        let [low, high] = [0x10, 0x14].map(|r| device.config_read(r));
                        device.bar = u64::from(high) << 32 | u64::from(low & !0xf);
                        // Most accesses to the disk should find it with I/O.
                        let interval = if slot == SLOT { 8 } else { 64 };
                        if i % interval == 0 {
                            begin(&device, &mut random);
                        }
                        if slot == SLOT && state.in_flight() > 0 {
                            busy.fetch_add(1, Ordering::SeqCst);
                            // A reset or a stop, which has to wait then.
                            match random.within(0..8) {
                                0 => device.set_status(0),
                                1 => device.config_write_bytes(COMMAND, &[MEMORY as u8]),
                                _ => {}
                            }
                        }
                        access(&device, &mut random);
                    }
                }
            });
        }
        scope.spawn(move || {
            let mut queue = quiet.start();
            for _ in 0..100 {
                quiet.read_random(&mut queue);
            }
        });
    });
    let busy = busy.load(Ordering::SeqCst);
    println!("{busy} accesses during I/O");
    for log in &machine.logs {
        assert_eq!(log.duplicates.load(Ordering::SeqCst), 0);
        log.ioeventfds_left.store(usize::MAX, Ordering::SeqCst);
    }
    let ended = &AtomicBool::new(false);
    std::thread::scope(|scope| {
        let _end = OnDrop(|| ended.store(true, Ordering::SeqCst));
        // Until the reset, the disk can begin some of the last requests.
        scope.spawn(|| {
            while !ended.load(Ordering::SeqCst) {
                if state.in_flight() > 0 {
                    state.finish_one();
                }
                std::thread::yield_now();
            }
        });
        reset_all(&places);
    });
    for device in places {
        device.messages();
        device.config_write(device.msix(), 0);
        let mut queue = device.start();
        if device.slot != SLOT {
            device.read_random(&mut queue);
            continue;
        }
        state.immediate.store(false, Ordering::SeqCst);
        queue.offer_buffer(0, 64);
        device.notify(0);
        wait_until("the request", || state.in_flight() == 1);
        state.finish_one();
        assert_eq!(queue.wait_for_used(), (0, 4));
        wait_until("an interrupt", || device.messages() == [0x41]);
    }
    busy
}

/// The BAR of a device can be anywhere, also where another one belongs.
#[test]
fn devices_whose_bars_overlap_are_all_reset() {
    let machine = Machine::new([rng(), rng()]);
    let places = [SLOT, SLOT + 1].map(|slot| machine.device(slot));
    let running = ACKNOWLEDGE | DRIVER | FEATURES_OK | DRIVER_OK;
    for (failed, other) in [(places[0], places[1]), (places[1], places[0])] {
        let mut queue = failed.start();
        // This descriptor does not exist.
        queue.offer(100);
        failed.notify(0);
        wait_until("NEEDS_RESET", || failed.status() == running | NEEDS_RESET);
        // The other device takes its place.
        failed.config_write(COMMAND, 0);
        let moved = Device {
            bar: failed.bar,
            ..other
        };
        moved.move_bar();
        moved.enable_pci();
        assert_eq!(moved.status(), 0);

        reset_all(&places);
        for device in places {
            assert_eq!(device.status(), 0);
            device.messages();
            device.read_random(&mut device.start());
        }
        reset_all(&places);
    }
}

#[test]
fn random_accesses_do_no_harm() {
    assert!((0..20).any(|i| run(1 + i * 2, 3000) > 0));
}

#[test]
#[ignore = "takes minutes"]
fn many_random_accesses_do_no_harm() {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let seed = Random(now.as_nanos() as u64).next();
    let runs = (0..100).map(|i| run(seed.wrapping_add(i * 2), 100_000));
    let busy: usize = runs.sum();
    println!("{busy} accesses during I/O in all runs");
    // Typically some hundred in each run.
    assert!(busy > 1000);
}
