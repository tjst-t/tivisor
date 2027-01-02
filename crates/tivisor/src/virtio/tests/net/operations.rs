//! Random accesses of several vCPUs to an entropy device, two disks and a network interface, while
//! the threads of the devices work, the host is slow or returns errors, and the operator stops,
//! continues, saves and restores the VM.
//!
//! Nobody can say what the devices do with each request here, because everything happens at the same
//! time. The other tests with random input know that. This one checks what must always be true:
//!
//! - Nothing panics, and no access, reset or stop waits forever.
//! - The devices write only to their rings and to the buffers that are for that. All mistakes of this
//!   driver in an address are outside of the RAM, so it always knows which bytes may change.
//! - Stopped devices do nothing at all, and a restored one has the same state as the saved one.
//! - In the end, a good driver can use all devices.
//! - In every second case, one of the disks has a good driver of its own all the time ([`Steady`]). Each of
//!   its requests ends exactly once with the right data, also if the devices stop or the VM moves before.
//!
//! A seed gives the same accesses of each thread, but not the same order of the threads. So a failure
//! can need many attempts until it happens again. The notes have the order of this time.

use std::sync::RwLock;
use std::sync::atomic::AtomicU16;

use super::*;
use crate::devices::NotStopped;
use crate::input_tests::{Case, Length, Paths, Test, run};
use crate::virtio::blk::Alignment;
use crate::virtio::tests::disk::{Call, FakeHost, unblock_at_the_end};
use crate::virtio::tests::input::copy;
use crate::virtio::{DiskOptions, WriteErrors};

const RNG: u8 = SLOT;
const DISK: u8 = SLOT + 1;
const OTHER_DISK: u8 = SLOT + 2;
const NIC: u8 = SLOT + 3;
const SLOTS: [u8; 4] = [RNG, DISK, OTHER_DISK, NIC];

/// Wrong values for the address of a used ring are never larger.
const LOW: u64 = 0x2000;
/// What the devices may only read.
const SOURCES: u64 = 0x50_0000;
/// What they may write.
const TARGETS: u64 = 0x60_0000;
/// For each device, in both.
const PART: u64 = 0x4_0000;
const END: u64 = TARGETS + 4 * PART;
/// The descriptors of one queue have their places in these parts in turn.
const PLACES: u64 = 32;
const PLACE: u64 = PART / 4 / PLACES;

const DESCRIPTORS: u16 = 64;
const INDIRECT: u16 = 4;
/// The kinds of requests for a disk: most are reads and writes. The place of a header has one of them.
const KINDS: [u32; 11] = [0, 1, 1, 0, 1, 4, 8, 11, 1, 13, 99];
const FLUSH_FEATURE: u64 = 1 << 9;
const PCI_CONFIG: u64 = 0xe000_0000;

/// How often each of them has to happen in 100 cases.
const PATHS: [(&str, u64); 13] = [
    ("resets", 1000),
    ("changes of the command register", 1000),
    ("moves of a BAR", 300),
    ("requests for a disk that the host has seen", 1000),
    ("frames of the guest", 100),
    ("reads of the tap", 1000),
    ("random numbers", 100),
    ("stops", 400),
    ("stops that took too long", 5),
    ("restores", 50),
    ("checks without the bus master", 30),
    ("requests of the good driver", 5000),
    ("requests of the good driver that move with the VM", 50),
];

fn queue_ram(slot: u8, queue: u64) -> u64 {
    QUEUES + (u64::from(slot - SLOT) * 4 + queue) * QUEUE_RAM
}

fn part_of(slot: u8) -> u64 {
    u64::from(slot - SLOT) * PART
}

/// The VM, which a restore replaces.
struct Vm {
    machine: Machine,
    devices: Devices,
    nic: Nic,
    tap: Arc<FakeTap>,
}

/// What stays the same after a restore.
struct Hosts {
    disks: [Arc<FakeHost>; 2],
    options: [DiskOptions; 2],
}

impl Hosts {
    fn builds(&self, nic: &Nic) -> Vec<Build> {
        let (description, create) = rng();
        let mut builds: Vec<Build> = vec![Box::new(move |host| {
            VirtioPci::new(host, &description, create)
        })];
        for (host, options) in self.disks.iter().zip(&self.options) {
            let disk = host.disk(options.clone());
            builds.push(Box::new(move |host| {
                disk.connect(|description, create| VirtioPci::new(host, description, create))
            }));
        }
        builds.push(build(nic));
        builds
    }
}

fn read_config(machine: &Machine, slot: u8, register: u64, data: &mut [u8]) {
    let address = PCI_CONFIG | u64::from(slot) << 15 | register;
    machine.finish(machine.bus().mmio_read(address, data));
}

fn write_config(machine: &Machine, slot: u8, register: u64, data: &[u8]) {
    let address = PCI_CONFIG | u64::from(slot) << 15 | register;
    machine.finish(machine.bus().mmio_write(address, data));
}

/// Where the BAR is at the moment. Another thread can move it at once.
fn bar(machine: &Machine, slot: u8) -> u64 {
    let [low, high] = [0x10, 0x14].map(|register| {
        let mut value = [0; 4];
        read_config(machine, slot, register, &mut value);
        u32::from_le_bytes(value)
    });
    u64::from(high) << 32 | u64::from(low & !0xf)
}

fn write_register(machine: &Machine, slot: u8, offset: u64, data: &[u8]) {
    let address = bar(machine, slot).wrapping_add(offset);
    machine.finish(machine.bus().mmio_write(address, data));
}

/// A value without a meaning. As an address, it is in [`LOW`] or outside of the RAM.
fn value(random: &mut Random) -> u32 {
    match random.within(0..4) {
        0 => 1 << random.within(0..8),
        1 => random.next() as u32 | 0x8000_0000,
        2 => u32::MAX,
        _ => random.within(0..0x100) as u32,
    }
}

/// A vCPU that uses the devices.
struct Vcpu<'a> {
    case: &'a Case,
    paths: &'a Paths,
    machine: &'a Machine,
    /// Where the BARs were at the beginning.
    bars: [u64; 4],
    rings: &'a Rings,
    /// The devices that it uses.
    slots: &'a [u8],
}

/// What the vCPUs know about the queues. Without a lock, so that they make mistakes together.
#[derive(Default)]
struct Rings {
    /// The indices of the available rings.
    offered: [[AtomicU16; 3]; 4],
    /// How many chains were written.
    chains: AtomicU16,
}

impl Rings {
    fn offered(&self, slot: u8, queue: u64) -> &AtomicU16 {
        &self.offered[usize::from(slot - SLOT)][queue as usize]
    }
}

impl Vcpu<'_> {
    fn act(&mut self, random: &mut Random) {
        let slot = random.pick(self.slots);
        let machine = self.machine;
        match random.within(0..100) {
            0 => {
                self.case.note(|| format!("slot {slot}: a reset"));
                self.paths.count("resets");
                write_register(machine, slot, common::STATUS, &[0]);
            }
            10..20 => self.start(random, slot),
            1 => {
                let status = match random.one_in(2) {
                    true => random.next() as u8,
                    false => 1 << random.within(0..8),
                };
                self.case
                    .note(|| format!("slot {slot}: status {status:#x}"));
                write_register(machine, slot, common::STATUS, &[status]);
            }
            2..5 => {
                let command = random.pick(&[0, MEMORY, BUS_MASTER, MEMORY | BUS_MASTER, 0xffff]);
                self.case
                    .note(|| format!("slot {slot}: command {command:#x}"));
                self.paths.count("changes of the command register");
                write_config(machine, slot, COMMAND.into(), &command.to_le_bytes()[..2]);
                if random.one_in(2) {
                    let command = MEMORY | BUS_MASTER;
                    write_config(machine, slot, COMMAND.into(), &command.to_le_bytes());
                }
            }
            5 => {
                // Also to the place of another one.
                let bar = self.bars[usize::from(random.pick(self.slots) - SLOT)]
                    + random.pick(&[0, 0, 0x10_0000]);
                let bar = if random.one_in(8) {
                    u64::from(value(random))
                } else {
                    bar
                };
                if self.hides_another(bar) {
                    return;
                }
                self.case.note(|| format!("slot {slot}: BAR {bar:#x}"));
                self.paths.count("moves of a BAR");
                let [low, high] = [bar as u32, (bar >> 32) as u32];
                write_config(machine, slot, 0x10, &low.to_le_bytes());
                write_config(machine, slot, 0x14, &high.to_le_bytes());
            }
            6 => {
                let register = random.within(0..0x100) & !3;
                let value = value(random);
                let is_bar = (0x10..0x18).contains(&register);
                if is_bar && self.slots.len() < SLOTS.len() {
                    return;
                }
                self.case
                    .note(|| format!("slot {slot}: config {register:#x} {value:#x}"));
                let len = random.pick(&[1, 2, 4]);
                write_config(machine, slot, register, &value.to_le_bytes()[..len]);
            }
            7 => {
                let vector = random.within(0..5);
                let offset = pci::VECTOR_TABLE + vector * 16 + random.within(0..4) * 4;
                let value = random.pick(&[0, 1, 0xfee0_0000, 0x40]);
                write_register(machine, slot, offset, &u32::to_le_bytes(value));
            }
            8 => {
                let offset = random.within(0..common::QUEUE_DESCRIPTORS);
                let value = value(random);
                self.case
                    .note(|| format!("slot {slot}: register {offset:#x} {value:#x}"));
                let len = random.pick(&[1, 2, 4]);
                write_register(machine, slot, offset, &value.to_le_bytes()[..len]);
            }
            20..26 => {
                let address = bar(machine, slot);
                let offset = random.within(0..0x40) & !3;
                let mut data = [0; 4];
                machine.finish(
                    machine
                        .bus()
                        .mmio_read(address.wrapping_add(offset), &mut data),
                );
            }
            _ => self.offer(random, slot),
        }
    }

    /// Whether a BAR there would take the accesses of the good driver.
    fn hides_another(&self, bar: u64) -> bool {
        const LEN: u64 = 0x10_0000;
        let others = SLOTS.iter().zip(self.bars);
        let mut others = others.filter(|(slot, _)| !self.slots.contains(slot));
        others.any(|(_, other)| bar < other + LEN && other < bar + LEN)
    }

    /// Without the bus master bit, no device uses the RAM or sends a message, whatever it is asked for.
    fn check_bus_master(&mut self, random: &mut Random) {
        let machine = self.machine;
        for slot in SLOTS {
            self.start(random, slot);
            write_config(machine, slot, COMMAND.into(), &MEMORY.to_le_bytes());
        }
        for _ in 0..8 {
            let slot = random.pick(&SLOTS);
            self.offer(random, slot);
        }
        let messages = || -> Vec<_> {
            let logs = machine.logs.iter();
            logs.map(|log| log.messages.lock().unwrap().len()).collect()
        };
        let before = (snapshot(&machine.memory), messages());
        for function in &machine.functions {
            function.run_for_test();
        }
        std::thread::sleep(Duration::from_micros(random.within(0..500)));
        assert_eq!(messages(), before.1, "a message without the bus master bit");
        let ram = snapshot(&machine.memory);
        assert!(
            ram == before.0,
            "a device uses the RAM without the bus master bit"
        );
        for slot in SLOTS {
            let command = MEMORY | BUS_MASTER;
            write_config(machine, slot, COMMAND.into(), &command.to_le_bytes());
        }
    }

    /// What a driver does, without a look at the answers.
    fn start(&mut self, random: &mut Random, slot: u8) {
        self.case.note(|| format!("slot {slot}: a start"));
        self.paths.count("resets");
        let machine = self.machine;
        let here = self.bars[usize::from(slot - SLOT)];
        if bar(machine, slot) != here {
            write_config(machine, slot, 0x10, &(here as u32).to_le_bytes());
            write_config(machine, slot, 0x14, &((here >> 32) as u32).to_le_bytes());
        }
        let command = MEMORY | BUS_MASTER;
        write_config(machine, slot, COMMAND.into(), &command.to_le_bytes());
        let write = |offset, data: &[u8]| write_register(machine, slot, offset, data);
        write(common::STATUS, &[0]);
        write(common::STATUS, &[ACKNOWLEDGE | DRIVER]);
        let features = VERSION_1 | random.next() & random.pick(&[0, 0xffff_ffff]);
        for half in 0..2u32 {
            write(common::DRIVER_FEATURE_SELECT, &half.to_le_bytes());
            let features = (features >> (32 * half)) as u32;
            write(common::DRIVER_FEATURE, &features.to_le_bytes());
        }
        write(common::STATUS, &[ACKNOWLEDGE | DRIVER | FEATURES_OK]);
        let count = match slot {
            NIC => 3,
            _ => 1,
        };
        for queue in 0..count {
            let size = match random.one_in(20) {
                true => random.pick(&[8, 2, 1]),
                false if slot == RNG => 8,
                false => DESCRIPTORS,
            };
            let ram = queue_ram(slot, queue);
            write(common::QUEUE_SELECT, &(queue as u16).to_le_bytes());
            write(common::QUEUE_SIZE, &size.to_le_bytes());
            write(common::QUEUE_VECTOR, &(queue as u16 + 1).to_le_bytes());
            for (field, address) in [
                (common::QUEUE_DESCRIPTORS, ram),
                (common::QUEUE_AVAILABLE, ram + 0x4000),
                (common::QUEUE_USED, ram + 0x6000),
            ] {
                write(field, &(address as u32).to_le_bytes());
                write(field + 4, &0u32.to_le_bytes());
            }
            // The device begins at 0.
            self.rings.offered(slot, queue).store(0, Ordering::Relaxed);
            machine.memory.guest_write(ram + 0x4000, &[0; 4]);
            write(common::QUEUE_ENABLE, &[1, 0]);
        }
        let status = ACKNOWLEDGE | DRIVER | FEATURES_OK | DRIVER_OK;
        write(common::STATUS, &[status]);
    }

    /// Writes some chains. The other vCPU can do the same with the same queue.
    fn offer(&mut self, random: &mut Random, slot: u8) {
        let queue = if slot == NIC { random.within(0..3) } else { 0 };
        let ram = queue_ram(slot, queue);
        let memory = &self.machine.memory;
        let size = if slot == RNG { 8 } else { DESCRIPTORS };
        let offered = self.rings.offered(slot, queue);
        for _ in 0..random.within(1..5) {
            // The number of a descriptor says what it is for: even ones are for reading, odd ones for
            // writing. So a device that sees half of a change writes to no other place either.
            let first = self.rings.chains.fetch_add(1, Ordering::Relaxed) % (size / 4) * 4;
            let mut chain = match (slot, queue) {
                (DISK | OTHER_DISK, _) => {
                    let data = match KINDS[usize::from(first / 4) % KINDS.len()] {
                        0 | 8 => 1,
                        _ => 2,
                    };
                    vec![(first, 16), (first + data, 512), (first + 3, 1)]
                }
                (RNG, _) => vec![(first + 1, 512)],
                (NIC, 0) => vec![(first + 1, PLACE as u32), (first + 3, 1000)],
                (NIC, 1) => vec![(first, 12), (first + 2, 60)],
                _ => vec![(first, 10), (first + 1, 1)],
            };
            let is_table = random.one_in(20);
            if is_table {
                chain = vec![(14 % size, random.pick(&[16, 32, 48, 17]))];
            }
            for (number, len) in &mut chain {
                if random.one_in(100) {
                    *number = random.within(0..size.into()) as u16;
                }
                if random.one_in(50) {
                    *len = random.pick(&[16, 512, 1, 12, 1526, PLACE as u32, 0]);
                }
            }
            for (i, &(number, len)) in chain.iter().enumerate() {
                let next = chain.get(i + 1).map(|(next, _)| *next);
                self.write_descriptor(random, slot, queue, number, len, next, is_table);
            }
            let index = offered.fetch_add(1, Ordering::Relaxed);
            let entry = ram + 0x4004 + u64::from(index % size) * 2;
            memory.guest_write(entry, &chain[0].0.to_le_bytes());
        }
        let index = match random.one_in(300) {
            true => random.next() as u16,
            false => offered.load(Ordering::Relaxed),
        };
        let flags = u16::from(random.one_in(8));
        memory.guest_write(ram + 0x4000, &flags.to_le_bytes());
        memory.guest_write(ram + 0x4002, &index.to_le_bytes());
        self.case
            .note(|| format!("slot {slot} queue {queue}: {index} requests"));
        let offset = pci::NOTIFY + queue * pci::NOTIFY_MULTIPLIER;
        write_register(self.machine, slot, offset, &(queue as u16).to_le_bytes());
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "each is a part of the descriptor"
    )]
    fn write_descriptor(
        &self,
        random: &mut Random,
        slot: u8,
        queue: u64,
        number: u16,
        mut len: u32,
        next: Option<u16>,
        is_table: bool,
    ) {
        let place = part_of(slot) + queue * PART / 4 + u64::from(number) / 2 % PLACES * PLACE;
        let is_target = number % 2 == 1;
        let (mut address, mut flags) = match is_target {
            true => (TARGETS + place, WRITE),
            false => (SOURCES + place, 0),
        };
        if is_table {
            flags |= INDIRECT;
        }
        if random.one_in(300) {
            address |= random.pick(&[1 << 32, 1 << 63, 0xc000_0000]);
        }
        if random.one_in(400) {
            len = random.pick(&[u32::MAX, 0x8000_0000]);
            // This would reach what it must not.
            address |= 1 << 40;
        }
        if next.is_some() {
            flags |= NEXT;
        }
        let rest = u64::from(len) | u64::from(flags) << 32 | u64::from(next.unwrap_or(0)) << 48;
        let entry = queue_ram(slot, queue) + u64::from(number) * 16;
        let memory = &self.machine.memory;
        memory.guest_write(entry, &address.to_le_bytes());
        memory.guest_write(entry + 8, &rest.to_le_bytes());
    }
}

/// A request of [`Steady`].
#[derive(Debug, Clone, Copy)]
struct Order {
    number: u64,
    sector: u64,
    is_write: bool,
}

/// A good driver for [`OTHER_DISK`]. Nobody else uses this disk, and it has no errors.
struct Steady {
    ring: u64,
    next_available: u16,
    next_used: u16,
    next_number: u64,
    /// For each place with three descriptors.
    orders: [Option<Order>; Self::ORDERS],
    /// For each sector, the last write that has ended, and how many have.
    last: [(u64, usize); Self::SECTORS],
    /// What the host was asked for, in its order.
    calls: Vec<Call>,
}

impl Steady {
    const ORDERS: usize = 16;
    const SECTORS: usize = 24;
    const RING: u16 = 64;
    const LEN: u64 = 512;

    fn new(machine: &Machine, hosts: &Hosts) -> Self {
        let device = machine.device(OTHER_DISK);
        let queue = device.start_with(VERSION_1 | FLUSH_FEATURE, Self::RING);
        // The content is that of the number 0.
        let mut medium = hosts.disks[1].lock();
        for sector in 0..Self::SECTORS as u64 {
            let place = (sector * Self::LEN) as usize;
            medium.content[place..][..Self::LEN as usize].copy_from_slice(&content(0, sector));
        }
        Self {
            ring: queue.ram,
            next_available: 0,
            next_used: 0,
            next_number: 1,
            orders: [None; Self::ORDERS],
            last: [(0, 0); Self::SECTORS],
            calls: Vec::new(),
        }
    }

    /// The header, the data and the status.
    fn places(index: usize) -> [u64; 3] {
        let start = TARGETS + part_of(OTHER_DISK) + index as u64 * 0x400;
        [start, start + 0x100, start + 0x300]
    }

    fn open(&self) -> usize {
        self.orders.iter().flatten().count()
    }

    fn act(&mut self, random: &mut Random, paths: &Paths, machine: &Machine) {
        self.collect(paths, machine);
        for _ in 0..random.within(0..6) {
            self.offer(random, &machine.memory);
        }
        let index = self.ring + 0x4002;
        machine.memory.guest_store_u16(index, self.next_available);
        write_register(machine, OTHER_DISK, pci::NOTIFY, &[0, 0]);
    }

    fn offer(&mut self, random: &mut Random, memory: &GuestMemory) {
        let Some(index) = self.orders.iter().position(Option::is_none) else {
            return;
        };
        let sector = random.within(0..Self::SECTORS as u64);
        // So it is clear what each request finds.
        if self
            .orders
            .iter()
            .flatten()
            .any(|order| order.sector == sector)
        {
            return;
        }
        let order = Order {
            number: self.next_number,
            sector,
            is_write: random.one_in(2),
        };
        self.next_number += 1;
        let [header, data, status] = Self::places(index);
        let mut bytes = [0; 16];
        bytes[0] = order.is_write.into();
        bytes[8..].copy_from_slice(&sector.to_le_bytes());
        memory.guest_write(header, &bytes);
        let before = match order.is_write {
            true => content(order.number, sector),
            false => vec![0xee; Self::LEN as usize],
        };
        memory.guest_write(data, &before);
        memory.guest_write(status, &[0xff]);
        let flags = if order.is_write { NEXT } else { NEXT | WRITE };
        let first = index as u16 * 3;
        for (i, (address, len, flags)) in [
            (header, 16, NEXT),
            (data, Self::LEN, flags),
            (status, 1, WRITE),
        ]
        .into_iter()
        .enumerate()
        {
            let number = first + i as u16;
            let rest = len | u64::from(flags) << 32 | u64::from(number + 1) << 48;
            let entry = self.ring + u64::from(number) * 16;
            memory.guest_write(entry, &address.to_le_bytes());
            memory.guest_write(entry + 8, &rest.to_le_bytes());
        }
        let slot = u64::from(self.next_available % Self::RING);
        memory.guest_store_u16(self.ring + 0x4004 + slot * 2, first);
        self.next_available = self.next_available.wrapping_add(1);
        self.orders[index] = Some(order);
    }

    /// Each request ends once, with the right data.
    fn collect(&mut self, paths: &Paths, machine: &Machine) {
        let memory = &machine.memory;
        let used = self.ring + 0x6000;
        while memory.guest_load_u16(used + 2) != self.next_used {
            let mut entry = [0; 8];
            let slot = u64::from(self.next_used % Self::RING);
            memory.read(used + 4 + slot * 8, &mut entry).unwrap();
            self.next_used = self.next_used.wrapping_add(1);
            let entry = u64::from_le_bytes(entry);
            let (head, len) = (entry as u32, entry >> 32);
            let index = head as usize / 3;
            let order = self.orders.get_mut(index).and_then(Option::take);
            let order = order.filter(|_| head % 3 == 0);
            let order = order.expect("the disk has returned something that it did not have");
            let [_, data, status] = Self::places(index);
            let (mut is, mut result) = (vec![0; Self::LEN as usize], [0xff]);
            memory.read(data, &mut is).unwrap();
            memory.read(status, &mut result).unwrap();
            assert_eq!(result, [0], "{order:?}");
            let last = &mut self.last[order.sector as usize];
            if order.is_write {
                *last = (order.number, last.1 + 1);
                assert_eq!(len, 1);
            } else {
                assert_eq!(len, Self::LEN + 1);
            }
            assert!(
                is == content(last.0, order.sector),
                "{order:?} has found other data"
            );
            paths.count("requests of the good driver");
        }
    }

    /// The host has done each write once, and those that have not ended at most once.
    fn check(&mut self, hosts: &Hosts) {
        let host = &hosts.disks[1];
        let content_now = host.content();
        self.calls.extend(host.calls());
        for sector in 0..Self::SECTORS as u64 {
            let (last, count) = self.last[sector as usize];
            let open = self
                .orders
                .iter()
                .flatten()
                .find(|order| order.sector == sector);
            let open = open.filter(|order| order.is_write);
            let write = Call::Write(sector * Self::LEN, Self::LEN);
            let done = self.calls.iter().filter(|call| **call == write).count();
            let most = count + usize::from(open.is_some());
            assert!(
                (count..=most).contains(&done),
                "{done} of {count} writes of {sector}"
            );
            let number = match open {
                Some(order) if done > count => order.number,
                _ => last,
            };
            let place = (sector * Self::LEN) as usize;
            let is = &content_now[place..][..Self::LEN as usize];
            assert!(
                is == content(number, sector),
                "sector {sector} is not from write {number}"
            );
        }
    }

    /// Waits for everything that is still open.
    fn finish(&mut self, paths: &Paths, machine: &Machine, hosts: &Hosts) {
        wait_until("the requests of the good driver", || {
            self.collect(paths, machine);
            self.open() == 0
        });
        self.check(hosts);
    }
}

/// What this request writes to this sector.
fn content(number: u64, sector: u64) -> Vec<u8> {
    let word = (number << 8 | sector).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    word.to_le_bytes().repeat(Steady::LEN as usize / 8)
}

/// The requests that the devices can find, written once.
fn sources(random: &mut Random) -> Vec<u8> {
    let mut all = Vec::new();
    for slot in SLOTS {
        for queue in 0..4 {
            for number in 0..PLACES {
                let mut place = vec![random.next() as u8; PLACE as usize];
                if number % 8 == 7 {
                    // An indirect table.
                    let target = TARGETS + part_of(slot) + queue * PART / 4;
                    let entries = [
                        (SOURCES + part_of(slot) + queue * PART / 4, 16, NEXT, 1u16),
                        (target + PLACE, 512, NEXT | WRITE, 2),
                        (target + 3 * PLACE, 1, WRITE, 0),
                    ];
                    for (at, (address, len, flags, next)) in entries.into_iter().enumerate() {
                        let entry = &mut place[at * 16..][..16];
                        entry[..8].copy_from_slice(&u64::to_le_bytes(address));
                        entry[8..12].copy_from_slice(&u32::to_le_bytes(len));
                        entry[12..14].copy_from_slice(&flags.to_le_bytes());
                        entry[14..].copy_from_slice(&next.to_le_bytes());
                    }
                } else if slot == DISK || slot == OTHER_DISK {
                    let kind = KINDS[number as usize / 2 % KINDS.len()];
                    place[..4].copy_from_slice(&kind.to_le_bytes());
                    place[4..8].fill(0);
                    let sector = random.within(0..40);
                    place[8..16].copy_from_slice(&sector.to_le_bytes());
                } else if queue == 2 {
                    let bits = random.pick(&[0, GUEST_CHECKSUM, GUEST_CHECKSUM | GUEST_TSO4]);
                    place[..2].copy_from_slice(&[5, 0]);
                    place[2..10].copy_from_slice(&bits.to_le_bytes());
                } else {
                    place[..HEADER].fill(0);
                    place[0] = u8::from(random.one_in(3));
                }
                all.extend(place);
            }
        }
    }
    all
}

/// Everything that the vCPUs and the devices may change. The rest stays as it is.
fn snapshot(memory: &GuestMemory) -> Vec<u8> {
    let mut ram = vec![0; END as usize];
    copy(memory, 0, &mut ram);
    ram
}

fn check_ram(memory: &GuestMemory, sources: &[u8]) {
    let ram = snapshot(memory);
    for (start, end) in [(LOW, QUEUES), (queue_ram(NIC + 1, 0), SOURCES)] {
        let wrong = (start..end).find(|&at| ram[at as usize] != 0);
        assert_eq!(wrong, None, "a device has written to another place");
    }
    let is = &ram[SOURCES as usize..][..sources.len()];
    let wrong = (0..sources.len()).find(|&at| is[at] != sources[at]);
    assert_eq!(
        wrong, None,
        "a device has written to a buffer that it may only read"
    );
    let mut after = vec![0; 0x10_0000];
    copy(memory, END, &mut after);
    assert!(
        after.iter().all(|&byte| byte == 0),
        "a device has written behind the buffers"
    );
}

/// The host is slow sometimes, and has errors.
fn disturb(random: &mut Random, hosts: &Hosts, tap: &FakeTap, nic: &Nic, is_steady: bool) {
    let number = random.within(0..2) as usize;
    let host = &hosts.disks[number];
    let has_errors = number == 0 || !is_steady;
    match random.within(0..12) {
        0..3 => host.block(),
        3 => host.block_flushes(),
        4 if has_errors => {
            let errors = [Some(libc::EIO), Some(libc::ENOSPC), None];
            host.lock().errors.extend(errors);
        }
        5 if has_errors => host.lock().flush_errors.extend([libc::EIO]),
        6 => tap.network().room = random.pick(&[0, 1, 100]),
        7 => {
            let refuses = random.one_in(2).then_some(libc::EIO);
            tap.network().refuses = refuses;
        }
        8 => tap.network().read_errors.extend([libc::EIO, 0]),
        9 => nic.set_link(random.one_in(2)),
        _ => {
            let mut network = tap.network();
            if network.incoming.len() < 20 {
                let len = random.pick(&[60, 1514, 5000]);
                let frame = match len {
                    5000 => large_frame(len, 1),
                    _ => frame(len, 2),
                };
                network.incoming.extend([frame]);
            }
        }
    }
    std::thread::sleep(Duration::from_micros(random.within(0..300)));
    host.unblock();
    if tap.network().room == 0 {
        tap.network().room = 100;
    }
}

/// Looks whether stopped devices do anything.
fn assert_nothing_happens(random: &mut Random, machine: &Machine, tap: &FakeTap, hosts: &Hosts) {
    let look = || {
        let messages = machine
            .logs
            .iter()
            .map(|log| log.messages.lock().unwrap().len());
        let messages: Vec<_> = messages.collect();
        let calls: Vec<_> = hosts
            .disks
            .iter()
            .map(|host| host.lock().calls.len())
            .collect();
        let (sent, reads) = {
            let network = tap.network();
            (network.outgoing.len(), network.reads)
        };
        (messages, calls, sent, reads)
    };
    let (before, ram) = (look(), snapshot(&machine.memory));
    // The guest does not do that, but the host can still send signals.
    for function in &machine.functions {
        function.run_for_test();
    }
    std::thread::sleep(Duration::from_micros(random.within(0..500)));
    assert_eq!(look(), before, "a stopped device has done something");
    assert!(
        snapshot(&machine.memory) == ram,
        "a stopped device has changed the RAM"
    );
}

/// The VM continues in another one.
fn restore(hosts: &Hosts, vm: Vm) -> Vm {
    let Vm {
        machine,
        mut devices,
        nic,
        tap,
    } = vm;
    let stopped = std::thread::scope(|scope| {
        scope.spawn(|| {
            // The stop has begun then, mostly. So requests that wait for a thread move with the VM.
            std::thread::sleep(Duration::from_millis(2));
            hosts.disks[1].unblock();
        });
        devices.stop(TIMEOUT).unwrap()
    });
    let saved = Saved::of(&machine);
    let ram = snapshot(&machine.memory);
    let (_, _, io) = machine.end_with_io();
    assert!(io.is_empty(), "{io:?}");
    drop((stopped, devices, nic, tap));

    let (nic, tap) = self::nic();
    let (machine, devices, waiting) =
        Machine::build_from(hosts.builds(&nic), Some(&saved)).unwrap();
    machine.memory.write(0, &ram).unwrap();
    assert!(
        Saved::of(&machine).pci == saved.pci,
        "the state is another one"
    );
    waiting.unwrap().resume_for_test();
    Vm {
        machine,
        devices,
        nic,
        tap,
    }
}

/// Lets several threads use one VM for a while.
fn disturb_all(
    case: &Case,
    paths: &Paths,
    round: u64,
    vm: &mut Vm,
    hosts: &Hosts,
    bars: [u64; 4],
    (rings, steady): (&Rings, Option<&mut Steady>),
) {
    let random_of = |thread| case.random_of(round << 8 | thread);
    let Vm {
        machine,
        devices,
        nic,
        tap,
    } = vm;
    let (machine, nic, tap) = (&*machine, &*nic, &**tap);
    let (is_steady, slots) = (steady.is_some(), slots(steady.is_some()));
    // The vCPUs, and whoever stops them.
    let pause = RwLock::new(());
    let is_over = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let end = OnDrop(|| is_over.store(true, Ordering::SeqCst));
        let name = |name: String| std::thread::Builder::new().name(name);
        let host = || {
            let mut random = random_of(1);
            while !is_over.load(Ordering::SeqCst) {
                disturb(&mut random, hosts, tap, nic, is_steady);
            }
        };
        name("host".into()).spawn_scoped(scope, host).unwrap();
        if let Some(steady) = steady {
            let (pause, is_over) = (&pause, &is_over);
            let act = move || {
                let mut random = random_of(5);
                while !is_over.load(Ordering::SeqCst) {
                    {
                        let _running = pause.read().unwrap();
                        steady.act(&mut random, paths, machine);
                    }
                    std::thread::sleep(Duration::from_micros(random.within(0..100)));
                }
            };
            name("good".into()).spawn_scoped(scope, act).unwrap();
        }
        let vcpus = [2, 3].map(|thread| {
            let pause = &pause;
            let act = move || {
                let mut random = random_of(thread);
                let mut vcpu = Vcpu {
                    case,
                    paths,
                    machine,
                    bars,
                    rings,
                    slots,
                };
                for _ in 0..120 {
                    let _running = pause.read().unwrap();
                    vcpu.act(&mut random);
                }
            };
            name(format!("vcpu{}", thread - 2))
                .spawn_scoped(scope, act)
                .unwrap()
        });
        let mut random = random_of(4);
        while !vcpus.iter().all(|vcpu| vcpu.is_finished()) {
            std::thread::sleep(Duration::from_micros(random.within(0..3000)));
            let _paused = pause.write().unwrap();
            case.note(|| "a stop".into());
            let limit = random.pick(&[TIMEOUT, TIMEOUT, Duration::from_micros(50)]);
            match devices.stop(limit) {
                Ok(stopped) => {
                    paths.count("stops");
                    assert_nothing_happens(&mut random, machine, tap, hosts);
                    case.note(|| "the devices continue".into());
                    drop(stopped);
                }
                Err(NotStopped::Unfinished(_)) => {
                    paths.count("stops that took too long");
                    assert_ne!(limit, TIMEOUT);
                }
                Err(other) => panic!("{other:?}"),
            }
        }
        for vcpu in vcpus {
            vcpu.join().unwrap();
        }
        drop(end);
    });
}

/// The devices for the bad drivers.
fn slots(is_steady: bool) -> &'static [u8] {
    match is_steady {
        true => &[RNG, DISK, NIC],
        false => &SLOTS,
    }
}

fn run_case(case: &Case, paths: &Paths) {
    let random = &mut case.random();
    let hosts = [512, 4].map(|memory| {
        FakeHost::new(Alignment {
            memory,
            offset: 512,
        })
    });
    let _unblock = [&hosts[0], &hosts[1]].map(unblock_at_the_end);
    let options = [false, true].map(|discard| DiskOptions {
        write_errors: WriteErrors::Report,
        discard,
        ..DiskOptions::default()
    });
    let hosts = Hosts {
        disks: hosts,
        options,
    };
    let (nic, tap) = nic();
    let (machine, devices, _) = Machine::build_from(hosts.builds(&nic), None).unwrap();
    let bars = SLOTS.map(|slot| bar(&machine, slot));
    let sources = sources(random);
    machine.memory.write(SOURCES, &sources).unwrap();
    let mut vm = Vm {
        machine,
        devices,
        nic,
        tap,
    };
    let rings = Rings::default();
    let is_steady = random.one_in(2);
    let mut steady = is_steady.then(|| Steady::new(&vm.machine, &hosts));
    for (round, mut random) in case.steps(6) {
        case.note(|| format!("step {round}"));
        let good = steady.as_mut();
        disturb_all(case, paths, round, &mut vm, &hosts, bars, (&rings, good));
        check_ram(&vm.machine.memory, &sources);
        let moves = random.one_in(3);
        if let Some(steady) = &mut steady {
            if moves {
                // More than the threads of the disk can do at once. All of them have to end.
                hosts.disks[1].block();
                for _ in 0..20 {
                    steady.act(&mut random, paths, &vm.machine);
                }
            } else {
                steady.finish(paths, &vm.machine, &hosts);
            }
        }
        for host in &hosts.disks[..if is_steady { 1 } else { 2 }] {
            let calls = host.calls().len() as u64;
            paths.add("requests for a disk that the host has seen", calls);
            let mut medium = host.lock();
            medium.errors.clear();
            medium.flush_errors.clear();
        }
        {
            let mut network = vm.tap.network();
            let sent = network.outgoing.drain(..).count() as u64;
            paths.add("frames of the guest", sent);
            paths.add("reads of the tap", network.reads as u64);
            network.offloads.clear();
            network.refuses = None;
            network.read_errors.clear();
        }
        for log in &vm.machine.logs {
            log.messages.lock().unwrap().clear();
        }
        let targets = TARGETS + part_of(RNG);
        let mut numbers = vec![0; PART as usize];
        vm.machine.memory.read(targets, &mut numbers).unwrap();
        if numbers.iter().any(|&byte| byte != 0) {
            paths.count("random numbers");
        }
        if !is_steady && random.one_in(2) {
            case.note(|| "no bus master".into());
            let mut vcpu = Vcpu {
                case,
                paths,
                machine: &vm.machine,
                bars,
                rings: &rings,
                slots: slots(is_steady),
            };
            vcpu.check_bus_master(&mut random);
            paths.count("checks without the bus master");
        }
        if moves {
            case.note(|| "the VM moves".into());
            paths.count("restores");
            vm = restore(&hosts, vm);
            if let Some(steady) = &mut steady {
                steady.collect(paths, &vm.machine);
                let open = steady.open() as u64;
                paths.add("requests of the good driver that move with the VM", open);
            }
        }
    }
    if let Some(mut steady) = steady {
        steady.finish(paths, &vm.machine, &hosts);
    }
    check_devices(case, vm, bars, &hosts);
}

/// A good driver finds good devices.
fn check_devices(case: &Case, vm: Vm, bars: [u64; 4], hosts: &Hosts) {
    let Vm {
        machine,
        mut devices,
        nic,
        tap,
    } = vm;
    for slot in SLOTS {
        write_config(&machine, slot, COMMAND.into(), &[0, 0]);
    }
    for (slot, bar) in SLOTS.into_iter().zip(bars) {
        write_config(&machine, slot, 0x10, &(bar as u32).to_le_bytes());
        write_config(&machine, slot, 0x14, &((bar >> 32) as u32).to_le_bytes());
    }
    for slot in SLOTS {
        let device = machine.device(slot);
        device.enable_pci();
        device.reset();
        // The mask of all vectors, too.
        device.config_write(device.msix(), 0);
        device.messages();
    }
    let note = |slot| case.note(|| format!("slot {slot}: a good driver"));
    note(RNG);
    let device = machine.device(RNG);
    let mut queue = device.start();
    assert_ne!(device.read_random(&mut queue), [0; 64]);

    for (slot, host) in [(DISK, &hosts.disks[0]), (OTHER_DISK, &hosts.disks[1])] {
        note(slot);
        let device = machine.device(slot);
        // Without it, each write needs a flush. After one has failed, all of them do (S-J4).
        let mut queue = device.start_with(VERSION_1 | FLUSH_FEATURE, 8);
        let [header, data, status] = [0, 0x200, 0x400].map(|at| TARGETS + part_of(slot) + at);
        let mut content = [0; 16];
        content[..4].copy_from_slice(&1u32.to_le_bytes());
        content[8..].copy_from_slice(&3u64.to_le_bytes());
        machine.memory.guest_write(header, &content);
        machine.memory.guest_write(data, &[0xa5; 512]);
        machine.memory.guest_write(status, &[0xff]);
        let table = queue.descriptors();
        for (i, (address, len, flags)) in
            [(header, 16, NEXT), (data, 512, NEXT), (status, 1, WRITE)]
                .into_iter()
                .enumerate()
        {
            queue.descriptor(i as u16, address, len, flags);
            let next = table + i as u64 * 16 + 14;
            machine
                .memory
                .guest_write(next, &(i as u16 + 1).to_le_bytes());
        }
        queue.offer(0);
        device.notify(0);
        assert_eq!(queue.wait_for_used(), (0, 1));
        let mut result = [0xff];
        machine.memory.read(status, &mut result).unwrap();
        assert_eq!(result, [0]);
        assert!(
            host.content()[3 * 512..4 * 512]
                .iter()
                .all(|&byte| byte == 0xa5)
        );
        assert!(host.calls().contains(&Call::Write(3 * 512, 512)));
    }

    note(NIC);
    nic.set_link(true);
    {
        let mut network = tap.network();
        network.room = usize::MAX;
        network.incoming.clear();
        network.outgoing.clear();
    }
    let mut driver = Driver::of(machine.device(NIC), &tap, LARGE, 256);
    driver.send(0, &frame(100, 1), &[]);
    wait_until("the frame of the guest", || driver.outgoing_len() == 1);
    assert_eq!(driver.sent(), [0]);
    driver.offer(0..40, 2000);
    driver.arrive([large_frame(5000, 2)]);
    wait_until("the frame", || {
        driver.receive.used_index() != driver.receive.next_used
    });
    assert_eq!(driver.received_frame(), Some(large_frame(5000, 2)));

    drop(devices.stop(TIMEOUT).unwrap());
    let (_, _, io) = machine.end_with_io();
    assert!(io.is_empty(), "{io:?}");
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
fn random_accesses_during_stops_do_no_harm() {
    test("random_accesses_during_stops_do_no_harm", Length::Short(30));
}

#[test]
#[ignore = "takes minutes"]
fn random_accesses_during_stops_do_no_harm_long() {
    test(
        "random_accesses_during_stops_do_no_harm_long",
        Length::Long(150),
    );
}
