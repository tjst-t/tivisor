//! Random accesses to all registers.
//!
//! `cargo test` runs a short version. The long one, with 100 machines and a new seed every
//! time:
//!
//! ```text
//! cargo test --release --config profile.release.debug-assertions=true -p tivisor \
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
    let steps = random.within(0..5);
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
        if random.one_in(2) {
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

/// Two vCPUs use the same device at the same time. In the end it must work again, and the
/// other device must never have stopped.
fn run(seed: u64, accesses: u32) {
    println!("seed {seed:#x}");
    let (disk, state) = Disk::device();
    state.immediate.store(true, Ordering::SeqCst);
    let machine = &Machine::new([disk, rng(), rng()]);
    let place = machine.device(SLOT + 1);
    // The other vCPUs cannot move a BAR to this address by accident.
    let quiet = Device {
        bar: machine.device(SLOT + 2).bar & !0xffff_ffff | 0x5a5a_0000,
        ..machine.device(SLOT + 2)
    };
    quiet.move_bar();
    std::thread::scope(|scope| {
        for vcpu in 0..2 {
            scope.spawn(move || {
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
                        if i % 64 == 0 {
                            begin(&device, &mut random);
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
    let device = place;
    device.move_bar();
    device.enable_pci();
    device.reset();
    device.messages();
    device.config_write(device.msix(), 0);
    let mut queue = device.start();
    device.read_random(&mut queue);
}

#[test]
fn random_accesses_do_no_harm() {
    run(1, 3000);
}

#[test]
#[ignore = "takes minutes"]
fn many_random_accesses_do_no_harm() {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let seed = Random(now.as_nanos() as u64).next();
    for i in 0..100 {
        run(seed.wrapping_add(i * 2), 100_000);
    }
}
