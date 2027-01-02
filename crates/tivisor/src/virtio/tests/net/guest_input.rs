//! A guest whose two vCPUs execute random accesses, in a whole machine with real files, while the
//! operator pauses, resets, saves and restores it.
//!
//! The other tests with random input call the code of the devices. Here the accesses come from real
//! instructions: of every size, across the limits of pages and devices, with a prefix for many at
//! once, and as a part of an atomic change. KVM splits some of them. The guest has no ideas of its
//! own. It reads a list of accesses from a port of the test, does them, and asks for the next one.
//!
//! Nobody can say what each access does, because everything happens at the same time. This checks what
//! must always be true:
//!
//! - Nothing panics or waits forever, and every operation ends as it may.
//! - The machine ends only if the operator wants it, or if the guest turns it off or has made a vCPU
//!   unable to continue: it can send an INIT or an SMI to a vCPU (S-V5).
//! - An instruction for many accesses does each one once, also if the VM is paused or saved in between.
//! - Nothing changes the RAM whose addresses the guest has never told anybody, or the file of a disk
//!   that is for reading only.
//! - After a reset, a good driver can use all devices.
//!
//! A seed gives the lists, but not when the vCPUs, the devices and the operator do something. So a
//! failure can need many attempts until it happens again.

use std::fs::File;
use std::os::unix::fs::FileExt;
use std::sync::atomic::AtomicU64;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::JoinHandle;

use super::socket::{SocketTap, boot, pair};
use super::*;
use crate::blockers::IO_LIMIT;
use crate::bus;
use crate::clock::GuestTime;
use crate::control::ResetReason;
use crate::host::Host;
use crate::hotplug::ready_tests::{new_file, open_again};
use crate::input_tests::{Case, Length, Notes, Paths, Test, run};
use crate::linux::Kernel;
use crate::machine::{
    BootSource, Config, End, Machine, MachineError, MachineHandle, OperationError, SavedVm, VmState,
};
use crate::restore::ram_file;
use crate::save::{SaveError, SaveFiles};
use crate::saved::SavedState;
use crate::serial::SerialInput;
use crate::topology::Topology;
use crate::vcpu::ExitReason;
use crate::vcpu_threads::Failure;
use crate::virtio::blk::Disk;
use crate::virtio::net::HostTap;
use crate::virtio::{DiskOptions, WriteErrors};
use crate::vmgenid::OnRestore;

const MIB: u64 = 1 << 20;
const RAM: u64 = 32 * MIB;
const VCPUS: usize = 2;

const READ_ONLY_DISK: u8 = 3;
const DISK: u8 = 4;
const RNG: u8 = 5;
const NIC: u8 = 6;
const SLOTS: [u8; 4] = [READ_ONLY_DISK, DISK, RNG, NIC];
const PCI_CONFIG: u64 = 0xe000_0000;
/// Where the guest puts the BARs, 1 MiB apart.
const BARS: u64 = 0xc000_0000;

// The RAM of the guest. The kernel is at 16 MiB.
const QUEUES_START: u64 = 4 * MIB;
const QUEUE_SIZE: u64 = 0x8000;
const BUFFERS: u64 = 5 * MIB;
const BUFFERS_END: u64 = 6 * MIB;
/// Each vCPU has its list in its own 64 KiB.
const LISTS: u64 = 12 * MIB;
/// Nobody gets an address here, or one from which a length leads here.
const UNTOUCHED: std::ops::Range<u64> = 20 * MIB..24 * MIB;

/// For each vCPU, the port with the lists, the one for what the guest has read, and the one where the
/// guest sends each list back.
const PORTS: u16 = 0x740;
const PORTS_OF_VCPU: u16 = 16;
const REPORT_PORT: u16 = 4;
const RETURN_PORT: u16 = 8;
const ITEM: usize = 32;
const MOST_ITEMS: usize = 96;
const LIST: usize = MOST_ITEMS * ITEM;

const SECTOR: usize = 512;
const FLUSH_FEATURE: u64 = 1 << 9;

/// How often each of them has to happen in 100 cases.
const PATHS: [(&str, u64); 15] = [
    ("lists", 1000),
    ("starts of a device", 1000),
    ("requests for a device", 1000),
    ("pauses", 100),
    ("resets by the operator", 30),
    ("resets by the guest", 5),
    ("saves", 50),
    ("saves that were refused", 0),
    ("restores", 50),
    ("frames of the guest", 10),
    ("writes of the disk", 10),
    ("bytes on the serial port", 10),
    ("machines that the guest has turned off", 0),
    ("machines with a vCPU that cannot continue", 0),
    ("machines that a good driver has used", 50),
];

// R12 has the list of the vCPU, R13 the sum of all its words, R14 the first port of the vCPU and RBX
// the access that is next.
machine_code!(
    input_guest,
    "mov ecx, 0x1b",
    "rdmsr",
    "or eax, 0x400", // x2APIC mode
    "wrmsr",
    "xor edx, edx",
    "mov ecx, 0x80f",
    "mov eax, 0x1ff",
    "wrmsr",
    // The code for the other vCPU.
    "lea rsi, [rip + 20f]",
    "mov edi, 0x9000",
    "mov ecx, 0x100",
    "rep movsb",
    "lea rsi, [rip + 20f]",
    "lea rax, [rip + 22f]",
    "sub rax, rsi",
    "lea rcx, [rip + 30f]",
    "mov [rax + 0x9002], ecx",
    "sgdt [0x9f00]",
    "mov rax, cr3",
    "mov [0x9f10], eax",
    "xor edx, edx",
    "mov ecx, 0x830", // INIT and SIPI
    "mov eax, 0xc4500",
    "wrmsr",
    "mov eax, 0xc4609",
    "wrmsr",
    "jmp 30f",
    // It begins in real mode.
    ".code16",
    "20: cli",
    "xor eax, eax",
    "mov ds, ax",
    "lgdt [0x9f00]",
    "mov eax, 0x20", // PAE
    "mov cr4, eax",
    "mov eax, [0x9f10]",
    "mov cr3, eax",
    "mov ecx, 0xc0000080",
    "xor edx, edx",
    "mov eax, 0x100", // LME
    "wrmsr",
    "mov eax, 0x80000011",
    "mov cr0, eax",
    "22: .byte 0x66, 0xea", // jump to the code segment 0x10
    ".long 0",
    ".word 0x10",
    ".code64",
    "30: mov eax, 0x18",
    "mov ds, eax",
    "mov es, eax",
    "mov ss, eax",
    "mov eax, 1",
    "cpuid",
    "shr ebx, 24",
    "mov r12d, ebx",
    "shl ebx, 4",
    "lea r14d, [rbx + {PORTS}]",
    "shl r12d, 16",
    "add r12d, {LISTS}",
    "cld",
    "xor r13d, r13d",
    // The next list. The device begins one with the write, which tells it the sum of the last.
    "5: mov edx, r14d",
    "mov eax, r13d",
    "out dx, eax",
    "mov edi, r12d",
    "mov ecx, {LIST_WORDS}",
    "rep insd",
    "xor r13d, r13d",
    "mov ecx, {LIST_WORDS}",
    "8: add r13d, [r12 + rcx * 4 - 4]",
    "dec ecx",
    "jnz 8b",
    "lea edx, [r14 + 8]",
    "mov esi, r12d",
    "mov ecx, {LIST_WORDS}",
    "rep outsd",
    "mov ebx, r12d",
    "jmp 7f",
    "6: add ebx, 32",
    "7: mov rsi, [rbx + 8]",
    "mov r8, [rbx + 16]",
    "mov ecx, [rbx + 24]",
    "mov edx, esi",
    "mov rdi, rsi",
    "mov rax, r8",
    "mov r9d, [rbx]",
    // The code of each access has up to 16 bytes.
    "shl r9d, 4",
    "lea r10, [rip + 40f]",
    "add r10, r9",
    "jmp r10",
    ".balign 16",
    "40: jmp 5b",
    ".balign 16",
    "mov [rsi], al", // 1
    "jmp 6b",
    ".balign 16",
    "mov [rsi], ax",
    "jmp 6b",
    ".balign 16",
    "mov [rsi], eax",
    "jmp 6b",
    ".balign 16",
    "mov [rsi], rax",
    "jmp 6b",
    ".balign 16",
    "mov al, [rsi]", // 5
    "jmp 6b",
    ".balign 16",
    "mov ax, [rsi]",
    "jmp 6b",
    ".balign 16",
    "mov eax, [rsi]",
    "jmp 6b",
    ".balign 16",
    "mov rax, [rsi]",
    "jmp 6b",
    ".balign 16",
    "out dx, al", // 9
    "jmp 6b",
    ".balign 16",
    "out dx, ax",
    "jmp 6b",
    ".balign 16",
    "out dx, eax",
    "jmp 6b",
    ".balign 16",
    "in al, dx", // 12
    "jmp 6b",
    ".balign 16",
    "in ax, dx",
    "jmp 6b",
    ".balign 16",
    "in eax, dx",
    "jmp 6b",
    ".balign 16",
    "mov rsi, r8", // 15
    "rep outsb",
    "jmp 6b",
    ".balign 16",
    "mov rsi, r8",
    "rep outsd",
    "jmp 6b",
    ".balign 16",
    "mov rdi, r8",
    "rep insb",
    "jmp 6b",
    ".balign 16",
    "mov rdi, r8",
    "rep insd",
    "jmp 6b",
    ".balign 16",
    "mov rdi, r8", // 19
    "rep movsb",
    "jmp 6b",
    ".balign 16",
    "mov rdi, r8",
    "rep movsd",
    "jmp 6b",
    ".balign 16",
    "rep stosd", // 21
    "jmp 6b",
    ".balign 16",
    "lock xadd [rsi], eax", // 22
    "jmp 6b",
    ".balign 16",
    "lock bts dword ptr [rsi], 3",
    "jmp 6b",
    ".balign 16",
    "mov eax, [rsi]", // 24
    "lea edx, [r14 + 4]",
    "out dx, eax",
    "jmp 6b",
    ".balign 16",
    "25: pause", // 25
    "dec ecx",
    "jnz 25b",
    "jmp 6b",
    ".balign 16",
    "ud2"; // 26
    PORTS = PORTS as u32,
    LISTS = LISTS as u32,
    LIST_WORDS = (LIST / 4) as u32,
);

const fn of_size(first: u32, size: usize) -> u32 {
    first + size.trailing_zeros()
}

/// Something that a vCPU does.
#[derive(Debug, Clone, Copy)]
struct Item {
    /// The number of the code in [`input_guest`].
    code: u32,
    /// An address or a port.
    address: u64,
    /// What to write, or the other address.
    value: u64,
    count: u32,
}

impl Item {
    const LAST: u32 = 0;
    const FROM_RAM_TO_PORT: [u32; 2] = [15, 16];
    const FROM_PORT_TO_RAM: [u32; 2] = [17, 18];
    const COPY: [u32; 2] = [19, 20];
    const FILL: u32 = 21;
    const ATOMIC: [u32; 2] = [22, 23];
    const REPORT: u32 = 24;
    const WAIT: u32 = 25;
    const FAULT: u32 = 26;

    fn write(address: u64, size: usize, value: u64) -> Self {
        Self::new(of_size(1, size), address, value, 0)
    }

    fn read(address: u64, size: usize) -> Self {
        Self::new(of_size(5, size), address, 0, 0)
    }

    fn output(port: u16, size: usize, value: u64) -> Self {
        Self::new(of_size(9, size), port.into(), value, 0)
    }

    fn input(port: u16, size: usize) -> Self {
        Self::new(of_size(12, size), port.into(), 0, 0)
    }

    /// Tells the test these 4 bytes.
    fn report(address: u64) -> Self {
        Self::new(Self::REPORT, address, 0, 0)
    }

    fn wait(count: u32) -> Self {
        Self::new(Self::WAIT, 0, 0, count)
    }

    fn new(code: u32, address: u64, value: u64, count: u32) -> Self {
        Self {
            code,
            address,
            value,
            count,
        }
    }

    fn bytes(self) -> [u8; ITEM] {
        let mut bytes = [0; ITEM];
        bytes[..4].copy_from_slice(&self.code.to_le_bytes());
        bytes[8..16].copy_from_slice(&self.address.to_le_bytes());
        bytes[16..24].copy_from_slice(&self.value.to_le_bytes());
        bytes[24..28].copy_from_slice(&self.count.to_le_bytes());
        bytes
    }
}

fn bar(slot: u8) -> u64 {
    BARS + u64::from(slot) * MIB
}

fn config(slot: u8, register: u64) -> u64 {
    PCI_CONFIG | u64::from(slot) << 15 | register
}

/// The descriptors. The available ring is 0x4000 bytes after them, and the used ring 0x6000.
fn queue(slot: u8, number: u16) -> u64 {
    let index = u64::from(slot - SLOTS[0]) * 4 + u64::from(number);
    QUEUES_START + index * QUEUE_SIZE
}

fn queues_of(slot: u8) -> u16 {
    if slot == NIC { 3 } else { 1 }
}

/// What a good driver does before the first request.
fn start(slot: u8, size: u16) -> Vec<Item> {
    let bar = bar(slot);
    let command = u64::from(MEMORY | BUS_MASTER);
    let mut items = vec![
        Item::write(config(slot, COMMAND.into()), 2, 0),
        Item::write(config(slot, 0x10), 4, bar),
        Item::write(config(slot, 0x14), 4, 0),
        Item::write(config(slot, COMMAND.into()), 2, command),
    ];
    let mut write = |offset, size, value| items.push(Item::write(bar + offset, size, value));
    write(common::STATUS, 1, 0);
    write(common::STATUS, 1, u64::from(ACKNOWLEDGE | DRIVER));
    let features = match slot {
        READ_ONLY_DISK | DISK => VERSION_1 | FLUSH_FEATURE,
        NIC => VERSION_1 | CONTROL_QUEUE,
        _ => VERSION_1,
    };
    for half in 0..2 {
        write(common::DRIVER_FEATURE_SELECT, 4, half);
        let features = features >> (32 * half) & 0xffff_ffff;
        write(common::DRIVER_FEATURE, 4, features);
    }
    let status = ACKNOWLEDGE | DRIVER | FEATURES_OK;
    write(common::STATUS, 1, status.into());
    for number in 0..queues_of(slot) {
        let ram = queue(slot, number);
        write(common::QUEUE_SELECT, 2, number.into());
        write(common::QUEUE_SIZE, 2, size.into());
        write(common::QUEUE_VECTOR, 2, u64::from(number) + 1);
        write(common::QUEUE_DESCRIPTORS, 8, ram);
        write(common::QUEUE_AVAILABLE, 8, ram + 0x4000);
        write(common::QUEUE_USED, 8, ram + 0x6000);
        write(common::QUEUE_ENABLE, 2, 1);
    }
    for number in 0..queues_of(slot) {
        let ram = queue(slot, number);
        items.push(Item::write(ram + 0x4000, 4, 0));
        items.push(Item::write(ram + 0x6000, 4, 0));
    }
    items.push(Item::write(
        bar + common::STATUS,
        1,
        (status | DRIVER_OK).into(),
    ));
    items
}

fn describe(slot: u8, number: u16, index: u16, address: u64, len: u32, flags: u16) -> [Item; 2] {
    let entry = queue(slot, number) + u64::from(index) * 16;
    let next = u64::from(index + 1) << 48;
    let rest = u64::from(len) | u64::from(flags) << 32 | next;
    [
        Item::write(entry, 8, address),
        Item::write(entry + 8, 8, rest),
    ]
}

fn notify(slot: u8, number: u16) -> Item {
    let offset = pci::NOTIFY + u64::from(number) * pci::NOTIFY_MULTIPLIER;
    Item::write(bar(slot) + offset, 2, number.into())
}

/// Makes the lists of one vCPU.
struct Lists {
    random: Random,
    /// A new guest has to start the devices first. This has those that are left.
    unused: Vec<u8>,
    /// The indices of the available rings, as this vCPU thinks. The other one uses the same rings.
    offered: [[u16; 3]; 4],
    /// For the notes.
    what: String,
}

impl Lists {
    fn next(&mut self, paths: &Counts) -> Vec<Item> {
        let mut items = Vec::new();
        self.what.clear();
        while items.len() < 40 {
            let mut slot = self.random.pick(&SLOTS);
            let mut kind = self.random.within(0..100);
            if let Some(unused) = self.unused.pop() {
                (slot, kind) = (unused, 0);
            }
            let more = match kind {
                0..5 => {
                    paths.starts.fetch_add(1, Ordering::Relaxed);
                    self.start(slot)
                }
                5..50 => {
                    paths.requests.fetch_add(1, Ordering::Relaxed);
                    self.offer(slot)
                }
                50..67 => self.registers(slot),
                67..78 => self.configuration(slot),
                78..90 => self.ports(),
                90..99 => self.others(),
                _ => vec![Item::wait(self.random.within(1..2000) as u32)],
            };
            if items.len() + more.len() < MOST_ITEMS {
                items.extend(more);
            }
        }
        if self.random.one_in(25) {
            items.extend(self.last());
        }
        items
    }

    fn note(&mut self, text: std::fmt::Arguments<'_>) {
        use std::fmt::Write;
        let _ = write!(self.what, "{text}; ");
    }

    fn value(&mut self) -> u64 {
        let random = &mut self.random;
        match random.within(0..6) {
            0 => random.next(),
            1 => u64::MAX,
            2 => 1 << random.within(0..64),
            3 => (1 << random.within(0..64)) - 1,
            _ => random.within(0..0x100),
        }
    }

    /// For a device. With any length of [`Self::len`], it does not lead to [`UNTOUCHED`].
    fn address(&mut self) -> u64 {
        let random = &mut self.random;
        let small = random.within(0..0x1000);
        match random.within(0..10) {
            0..3 => BUFFERS + random.within(0..(BUFFERS_END - BUFFERS) / 16) * 16,
            3 => queue(random.pick(&SLOTS), 0) + random.within(0..0x100) * 16,
            4 => RAM - small,
            5 => RAM + small,
            6 => bar(random.pick(&SLOTS)) + random.within(0..0x1_0000),
            7 => random.pick(&[0xfee0_0000, 0xfec0_0000, PCI_CONFIG, 1 << 32, 1 << 63]),
            8 => u64::MAX - small,
            _ => BUFFERS + small,
        }
    }

    fn len(&mut self) -> u32 {
        let lengths = [
            0,
            1,
            12,
            16,
            511,
            512,
            513,
            0x1000,
            0x1_0000,
            MIB as u32,
            0x8000_0000,
            u32::MAX,
        ];
        self.random.pick(&lengths)
    }

    fn start(&mut self, slot: u8) -> Vec<Item> {
        let random = &mut self.random;
        let size = match slot {
            RNG => random.pick(&[8, 8, 8, 2, 1]),
            _ => random.pick(&[64, 64, 64, 16, 1, 256]),
        };
        let mut items = start(slot, size);
        self.offered[usize::from(slot - SLOTS[0])] = [0; 3];
        self.note(format_args!("starts {slot} with {size}"));
        if self.random.one_in(3) {
            let at = self.random.within(0..items.len() as u64) as usize;
            match self.random.within(0..4) {
                0 => {
                    items.remove(at);
                }
                1 => items.swap(at, 4),
                // The BAR, the command and the addresses of the rings are among them.
                2 => items[at].value = self.address() & !0xf,
                // A small address of a ring would be in the tables of the guest.
                _ if items[at].code != of_size(1, 8) => items[at].value = self.value(),
                _ => {}
            }
            self.note(format_args!("but {at} is {:x?}", items.get(at)));
        }
        items
    }

    fn buffer(&mut self) -> u64 {
        BUFFERS + self.random.within(0..(BUFFERS_END - BUFFERS) / 0x1000) * 0x1000
    }

    fn offer(&mut self, slot: u8) -> Vec<Item> {
        let number = self.random.within(0..queues_of(slot).into()) as u16;
        let mut items = Vec::new();
        for _ in 0..self.random.within(1..4) {
            let offered = &mut self.offered[usize::from(slot - SLOTS[0])][usize::from(number)];
            let index = *offered;
            *offered = index.wrapping_add(1);
            let size = if slot == RNG { 8 } else { 64 };
            let first = index % (size / 4) * 4;
            let header = self.buffer();
            let mut chain = match slot {
                READ_ONLY_DISK | DISK => {
                    let kind = self.random.pick(&[0, 0, 1, 1, 4, 8, 11, 13, 99]);
                    let sector = match self.random.within(0..8) {
                        0 => self.value(),
                        _ => self.random.within(0..DISK_SIZE / SECTOR as u64),
                    };
                    items.push(Item::write(header, 8, kind));
                    items.push(Item::write(header + 8, 8, sector));
                    let flags = if matches!(kind, 0 | 8) { WRITE } else { 0 };
                    let len = self.random.pick(&[512, 512, 1024, 4096]);
                    let data = self.buffer();
                    // As an address, it is outside of the RAM.
                    items.push(Item::write(data, 8, 0xa5a5_a5a5_a5a5_a5a5));
                    vec![
                        (header, 16, 0),
                        (data, len, flags),
                        (self.buffer(), 1, WRITE),
                    ]
                }
                RNG => vec![(self.buffer(), 64, WRITE)],
                _ if number == RECEIVE => vec![(self.buffer(), 2048, WRITE)],
                _ if number == TRANSMIT => {
                    items.push(Item::write(header, 8, 0));
                    items.push(Item::write(header + 8, 4, 0));
                    vec![(header, 12, 0), (self.buffer(), 60, 0)]
                }
                _ => {
                    let bytes = self.random.pick(&[0x0005, 0x0104, 0xffff]);
                    items.push(Item::write(header, 8, bytes));
                    vec![(header, 10, 0), (self.buffer(), 1, WRITE)]
                }
            };
            if self.random.one_in(4) {
                let at = self.random.within(0..chain.len() as u64) as usize;
                match self.random.within(0..3) {
                    0 => chain[at].0 = self.address(),
                    1 => chain[at].1 = self.len(),
                    _ => chain[at].2 ^= 1 << self.random.within(0..3),
                }
            }
            let last = chain.len() - 1;
            for (i, (address, len, mut flags)) in chain.into_iter().enumerate() {
                if i != last {
                    flags |= NEXT;
                }
                let index = first + i as u16;
                items.extend(describe(slot, number, index, address, len, flags));
            }
            let entry = queue(slot, number) + 0x4004 + u64::from(index % size) * 2;
            items.push(Item::write(entry, 2, first.into()));
        }
        let mut index = self.offered[usize::from(slot - SLOTS[0])][usize::from(number)];
        if self.random.one_in(100) {
            index = self.random.next() as u16;
        }
        items.push(Item::write(queue(slot, number) + 0x4002, 2, index.into()));
        items.push(notify(slot, number));
        self.note(format_args!("{slot} queue {number} has {index}"));
        items
    }

    /// An access to memory of a device. Nothing is aligned.
    fn access(&mut self, address: u64) -> Item {
        let size = self.random.pick(&[1, 2, 4, 8]);
        let buffer = self.buffer();
        let count = self.random.pick(&[1, 2, 3, 5, 8, 16, 16, 16, 300, 1030]);
        match self.random.within(0..14) {
            0..5 => Item::write(address, size, self.value()),
            5..9 => Item::read(address, size),
            9 => Item::new(Item::FILL, address, self.value(), count),
            10 => Item::new(self.random.pick(&Item::COPY), address, buffer, count),
            11 => Item::new(self.random.pick(&Item::COPY), buffer, address, count),
            _ => {
                let code = self.random.pick(&Item::ATOMIC);
                Item::new(code, address, self.value(), 0)
            }
        }
    }

    fn registers(&mut self, slot: u8) -> Vec<Item> {
        let random = &mut self.random;
        let mut items = Vec::new();
        for _ in 0..random.within(1..6) {
            let random = &mut self.random;
            let offset = match random.within(0..7) {
                0..3 => random.within(0..common::LEN + 4),
                3 => pci::NOTIFY + random.within(0..20),
                4 => pci::VECTOR_TABLE + random.within(0..0x50),
                5 => 0x1_0000 - random.within(0..9),
                _ => random.within(0..0x1_0000),
            };
            // A wrong address of a ring is below 4 KiB or not in the RAM. This keeps the tables of the
            // guest as they are.
            let item = self.access(bar(slot) + offset);
            self.note(format_args!("{slot}: {item:x?}"));
            items.push(item);
        }
        items
    }

    fn configuration(&mut self, slot: u8) -> Vec<Item> {
        let random = &mut self.random;
        let slot = if random.one_in(4) {
            random.within(0..32) as u8
        } else {
            slot
        };
        let register = match random.within(0..6) {
            0 => 0xffe + random.within(0..3),
            1 => random.within(0..0x1000),
            2 => 0x10 + random.within(0..0x18),
            3 => u64::from(COMMAND) + random.within(0..2),
            _ => random.within(0..0x100),
        };
        if random.one_in(2) {
            let bus = u64::from(random.one_in(8)) << 20;
            let item = self.access(config(slot, register) | bus);
            self.note(format_args!("config {item:x?}"));
            return vec![item];
        }
        let address = 0x8000_0000 | u64::from(slot) << 11 | register & 0xfc;
        let size = random.pick(&[1, 2, 4]);
        let port = 0xcfc + (register as u16 & 3);
        let is_read = random.one_in(2);
        let value = self.value();
        self.note(format_args!("ports {address:#x} {size} {value:#x}"));
        let data = match is_read {
            true => Item::input(port, size),
            false => Item::output(port, size, value),
        };
        vec![Item::output(0xcf8, 4, address), data]
    }

    fn ports(&mut self) -> Vec<Item> {
        let mut items = Vec::new();
        for _ in 0..self.random.within(1..6) {
            let random = &mut self.random;
            let small = random.within(0..8) as u16;
            let port = match random.within(0..10) {
                0..3 => 0x3f8 + small,
                3 => 0x70 + small % 2,
                4 => 0x600 + small * 2,
                5 => 0x620 + small % 4,
                6 => 0x640 + small * 2,
                7 => 0xcf8 + small,
                8 => random.pick(&[0x20, 0x21, 0x40, 0x43, 0x60, 0x61, 0x64, 0x80, 0xffff]),
                _ => random.next() as u16,
            };
            let size = random.pick(&[1, 2, 4]);
            // These turn the VM off or reset it, and the other ones belong to the test.
            let end = u32::from(port) + size as u32;
            let is_near = |first: u32, last: u32| end > first && u32::from(port) <= last;
            if is_near(0x604, 0x605) || is_near(0xcf9, 0xcf9) || is_near(0x64, 0x64) {
                items.push(Item::input(port, size));
                continue;
            }
            if is_near(PORTS.into(), u32::from(PORTS + PORTS_OF_VCPU * 2) - 1) {
                continue;
            }
            let count = random.pick(&[1, 2, 3, 5, 8, 17, 17, 17, 300, 1030]);
            let kind = random.within(0..10);
            let wide = usize::from(random.one_in(2));
            let is_safe = !is_near(0x601, 0x605) && !is_near(0xcf6, 0xcf9) && !is_near(0x61, 0x64);
            let item = match kind {
                0 if is_safe => {
                    let code = Item::FROM_RAM_TO_PORT[wide];
                    Item::new(code, port.into(), self.buffer(), count)
                }
                1 => {
                    let code = Item::FROM_PORT_TO_RAM[wide];
                    Item::new(code, port.into(), self.buffer(), count)
                }
                2..6 => Item::input(port, size),
                _ => Item::output(port, size, self.value()),
            };
            self.note(format_args!("{item:x?}"));
            items.push(item);
        }
        items
    }

    /// Everything else that has no RAM.
    fn others(&mut self) -> Vec<Item> {
        let random = &mut self.random;
        let small = random.within(0..0x1000);
        let address = match random.within(0..6) {
            0 => 0xfec0_0000 + small % 0x50,
            1 => 0xfee0_0000 + small,
            2 => RAM + small,
            3 => 0xffff_0000 + small,
            4 => 0xa_0000 + small,
            _ => BARS + random.within(0..0x1000_0000),
        };
        let item = self.access(address);
        self.note(format_args!("{item:x?}"));
        vec![item]
    }

    /// Probably the last thing that the VM does.
    fn last(&mut self) -> Vec<Item> {
        let resets = [
            Item::output(0xcf9, 1, 6),
            Item::output(0x64, 1, 0xfe),
            Item::new(Item::FAULT, 0, 0, 0),
        ];
        let item = match self.random.within(0..10) {
            0 => Item::output(0x604, 2, 1 << 13),
            _ => self.random.pick(&resets),
        };
        self.note(format_args!("the end: {item:x?}"));
        vec![item]
    }
}

/// What the guest has done. The test adds it to the paths at the end.
#[derive(Default)]
struct Counts {
    lists: AtomicU64,
    starts: AtomicU64,
    requests: AtomicU64,
    serial: AtomicU64,
    resets: AtomicU64,
}

/// What a vCPU gets now.
struct Line {
    lists: Lists,
    bytes: VecDeque<u8>,
    /// Of the words of the last list.
    sum: u32,
    /// What the guest has to send back.
    expected: VecDeque<u8>,
}

/// The device with the lists. All VMs of a case share it.
struct Script {
    lines: [Mutex<Line>; VCPUS],
    counts: Counts,
    /// The vCPUs do nothing but this. Only the first one does.
    orders: Mutex<Option<VecDeque<Vec<Item>>>>,
    reports: Mutex<Sender<u32>>,
    notes: Notes,
}

impl Script {
    /// `sum` is 0 if the vCPU has had no list yet.
    fn begin(&self, number: usize, sum: u32) {
        let mut line = self.lines[number].lock().unwrap();
        assert!(
            sum == 0 || sum == line.sum,
            "the list of vCPU {number} did not arrive as it was"
        );
        assert!(
            sum == 0 || line.expected.is_empty(),
            "vCPU {number} did not send the whole list back"
        );
        let items = match &mut *self.orders.lock().unwrap() {
            Some(orders) => {
                let order = (number == 0).then(|| orders.pop_front()).flatten();
                order.unwrap_or_else(|| vec![Item::wait(100)])
            }
            None => {
                self.counts.lists.fetch_add(1, Ordering::Relaxed);
                let items = line.lists.next(&self.counts);
                let what = std::mem::take(&mut line.lists.what);
                self.notes.note(|| format!("list: {what}"));
                items
            }
        };
        assert!(items.len() < MOST_ITEMS);
        line.bytes = items.into_iter().flat_map(Item::bytes).collect();
        // The rest ends the list.
        const { assert!(Item::LAST == 0) };
        line.bytes.resize(LIST, 0);
        line.expected = line.bytes.clone();
        let (words, _) = line.bytes.make_contiguous().as_chunks();
        let words = words.iter().map(|word| u32::from_le_bytes(*word));
        line.sum = words.fold(0, u32::wrapping_add);
    }
}

impl bus::Device for Script {
    fn read(&self, offset: u64, data: &mut [u8]) -> Option<ConfigChange> {
        let mut line = self.lines[(offset / u64::from(PORTS_OF_VCPU)) as usize]
            .lock()
            .unwrap();
        for byte in data {
            *byte = line.bytes.pop_front().unwrap_or(0);
        }
        None
    }

    fn write(&self, offset: u64, data: &[u8]) -> Option<ConfigChange> {
        let number = (offset / u64::from(PORTS_OF_VCPU)) as usize;
        let value = u32::from_le_bytes(data.try_into().expect("a write of another size"));
        match offset as u16 % PORTS_OF_VCPU {
            0 => self.begin(number, value),
            REPORT_PORT => {
                let _ = self.reports.lock().unwrap().send(value);
            }
            RETURN_PORT => {
                let mut line = self.lines[number].lock().unwrap();
                let expected: Vec<u8> = line.expected.drain(..data.len()).collect();
                assert_eq!(data, expected, "vCPU {number} sent something else back");
            }
            other => panic!("the guest has used the port {other} of the test"),
        }
        None
    }
}

const DISK_SIZE: u64 = 256 << 10;

/// What the disk for reading has in this sector.
fn pattern(sector: usize) -> u32 {
    0x5ec7_0000 | sector as u32
}

/// What stays when the VM moves.
struct Hosts {
    read_only: OwnedFd,
    disk: OwnedFd,
    script: Arc<Script>,
}

/// Counts what the guest sends.
struct Output(Arc<Script>);

impl io::Write for Output {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let count = data.len() as u64;
        self.0.counts.serial.fetch_add(count, Ordering::Relaxed);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

type Outcome = Result<End, MachineError>;

#[derive(Debug, PartialEq, Eq)]
enum Ended {
    Requested,
    PoweredOff,
    /// A vCPU cannot continue.
    Stuck,
}

/// After an INIT, the first vCPU begins at the end of the first 4 GiB, and this VM has no firmware there.
fn is_by_guest(failure: &Failure) -> bool {
    /// `KVM_INTERNAL_ERROR_EMULATION`
    const EMULATION: u32 = 1;
    let Failure::Abnormal(exit) = failure else {
        return false;
    };
    match exit.reason {
        ExitReason::SmiWithoutSmm => true,
        ExitReason::InternalError { suberror, .. } => {
            let registers = exit.registers.as_ref().unwrap();
            suberror == EMULATION && registers.general.rip == 0xfff0
        }
        _ => false,
    }
}

/// A machine that runs.
struct Running {
    handle: MachineHandle,
    thread: JoinHandle<Outcome>,
    /// The numbers of the VMs that have started.
    started: Receiver<u64>,
    /// The other end of the tap.
    network: HostTap,
    serial: SerialInput,
}

fn memory_file() -> File {
    // SAFETY: the name is a string that ends with 0.
    let file = unsafe { libc::memfd_create(c"saved".as_ptr(), libc::MFD_CLOEXEC) };
    assert!(file >= 0, "{}", io::Error::last_os_error());
    // SAFETY: it was just created and has no other owner.
    unsafe { File::from_raw_fd(file) }
}

impl Running {
    fn new(hosts: &Hosts, saved: Option<(SavedState, &File)>) -> Self {
        let disk = |file, read_only| {
            let options = DiskOptions {
                read_only,
                write_errors: WriteErrors::Report,
                discard: !read_only,
                ..DiskOptions::default()
            };
            Disk::receive(open_again(file, read_only), options).unwrap()
        };
        let (read_only, disk) = (disk(&hosts.read_only, true), disk(&hosts.disk, false));
        let [ours, theirs] = pair();
        let tap = Arc::new(SocketTap(HostTap::unchecked(Arc::clone(&ours))));
        let options = NicOptions { mac: MAC, mtu: MTU };
        let nic = Nic::with_tap(ours, tap, options, OffloadLimit::new()).unwrap();

        let boot = BootSource::Kernel(Kernel::new(boot::bzimage(input_guest())));
        let topology = Topology::one_package(VCPUS as u32);
        let mut config = Config::new(topology, RAM, boot, Duration::ZERO);
        config.serial = Box::new(Output(Arc::clone(&hosts.script)));
        let serial = config.serial_input.clone();
        let script = Arc::clone(&hosts.script);
        config.add_devices = Box::new(move |vm, root, editor| {
            editor.add_ports(
                PORTS,
                u32::from(PORTS_OF_VCPU) * VCPUS as u32,
                Arc::clone(&script) as _,
            )?;
            root.add(READ_ONLY_DISK, VirtioPci::disk(vm, &read_only)?)?;
            root.add(DISK, VirtioPci::disk(vm, &disk)?)?;
            root.add(RNG, VirtioPci::rng(vm)?)?;
            root.add(NIC, VirtioPci::nic(vm, &nic)?)?;
            Ok(())
        });
        let (sender, started) = channel();
        let script = Arc::clone(&hosts.script);
        config.on_event = Box::new(move |number, event| {
            if let Event::Started { .. } = event {
                let _ = sender.send(number);
            }
            if let Event::Reset(reason) = event {
                if reason != ResetReason::Operator {
                    script.counts.resets.fetch_add(1, Ordering::Relaxed);
                }
                // Each vCPU starts two of them.
                for (number, line) in script.lines.iter().enumerate() {
                    line.lock().unwrap().lists.unused = SLOTS[2 * number..][..2].into();
                }
            }
            script
                .notes
                .note(|| format!("event of VM {number}: {event:?}"));
        });
        let host = Host::open().unwrap();
        let machine = match saved {
            None => Machine::new(host, config),
            Some((state, ram)) => {
                let saved = SavedVm {
                    state,
                    ram,
                    generation_id: OnRestore::Keep,
                    waits: false,
                    time: GuestTime::Saved,
                };
                Machine::restore(host, config, saved, &|| false)
            }
        };
        let mut machine = machine.unwrap_or_else(|e| panic!("{e}"));
        let handle = machine.handle();
        let run = move || {
            let result = machine.run();
            machine.wait_until_unused(TIMEOUT).unwrap();
            result
        };
        let thread = std::thread::Builder::new().name("machine".into());
        let running = Self {
            handle,
            thread: thread.spawn(run).unwrap(),
            started,
            network: HostTap::unchecked(theirs),
            serial,
        };
        wait_until("the start", || {
            running.handle.has_started() || running.thread.is_finished()
        });
        running
    }

    /// Whether an operation has succeeded. It can only fail if the guest has turned the VM off.
    #[track_caller]
    fn accepts(&self, result: Result<(), OperationError>) -> bool {
        match result {
            Ok(()) => true,
            Err(OperationError::Ended | OperationError::ResumeInterrupted) => false,
            Err(OperationError::NotAllowed(VmState::Ended)) => false,
            Err(e) => panic!("{e:?}"),
        }
    }

    /// Nobody gets it if there is no room, or if the machine has ended.
    fn send(&self, mut frame: Vec<u8>) {
        let range = libc::iovec {
            iov_base: frame.as_mut_ptr().cast(),
            iov_len: frame.len(),
        };
        // SAFETY: the range is borrowed until this returns.
        let result = unsafe { self.network.send(&[range]) };
        if let Err(e) = result {
            assert!(is_harmless(&e), "{e}");
        }
    }

    fn receive(&self) -> Option<Vec<u8>> {
        let mut frame = vec![0; 1 << 16];
        let range = libc::iovec {
            iov_base: frame.as_mut_ptr().cast(),
            iov_len: frame.len(),
        };
        // SAFETY: the range is borrowed until this returns.
        match unsafe { self.network.receive(&[range]) } {
            // The machine has ended.
            Ok(0) => None,
            Ok(len) => {
                frame.truncate(len);
                Some(frame)
            }
            Err(e) => {
                assert!(is_harmless(&e), "{e}");
                None
            }
        }
    }

    /// The machine ends, for the only reasons that are allowed.
    fn end(self) -> Ended {
        self.handle.end();
        wait_until("the end", || self.thread.is_finished());
        let result = self.thread.join();
        let result = result.unwrap_or_else(|e| std::panic::resume_unwind(e));
        match result {
            Ok(End::Requested) => Ended::Requested,
            Ok(End::PoweredOff) => Ended::PoweredOff,
            Err(MachineError::Failed(failures)) if failures.iter().all(is_by_guest) => Ended::Stuck,
            Err(e) => panic!("the guest has broken the machine: {e}"),
        }
    }
}

/// There is no room or no frame, or the machine has ended.
fn is_harmless(error: &io::Error) -> bool {
    use io::ErrorKind::{BrokenPipe, ConnectionReset, WouldBlock};
    matches!(error.kind(), BrokenPipe | ConnectionReset | WouldBlock)
}

fn check_untouched(read: impl FnOnce(&mut [u8])) {
    let mut ram = vec![0xff; (UNTOUCHED.end - UNTOUCHED.start) as usize];
    read(&mut ram);
    let wrong = ram.iter().position(|&byte| byte != 0);
    assert_eq!(wrong, None, "something has written to another place");
}

/// Something that the operator does.
fn operate(
    random: &mut Random,
    case: &Case,
    paths: &Paths,
    hosts: &Hosts,
    running: Running,
) -> Running {
    std::thread::sleep(Duration::from_micros(random.within(0..20_000)));
    // So that the guest does something in between, also on a busy host.
    let lists = || hosts.script.counts.lists.load(Ordering::Relaxed);
    let (first, begin) = (lists(), Instant::now());
    while lists() < first + 2 && begin.elapsed() < Duration::from_millis(200) {
        std::thread::sleep(Duration::from_millis(1));
    }
    let handle = &running.handle;
    match random.within(0..12) {
        0..4 => {
            case.note(|| "a pause".into());
            if !running.accepts(handle.pause(TIMEOUT)) {
                return running;
            }
            paths.count("pauses");
            check_untouched(|data| {
                data.copy_from_slice(&handle.read_ram(UNTOUCHED.start, data.len()));
            });
            running.serial.send(b"while it is paused");
            handle.status();
            if random.one_in(4) {
                case.note(|| "a reset during the pause".into());
                match handle.reset() {
                    Ok(_) => paths.count("resets by the operator"),
                    Err(e) => assert_eq!(e, OperationError::Ended),
                }
            }
            running.accepts(handle.resume(TIMEOUT));
        }
        4 => {
            case.note(|| "a reset".into());
            match handle.reset() {
                Ok(_) => paths.count("resets by the operator"),
                Err(e) => assert!(
                    matches!(
                        e,
                        OperationError::Ended | OperationError::NotAllowed(VmState::Ended)
                    ),
                    "{e:?}"
                ),
            }
        }
        5..8 => return save(case, paths, hosts, running),
        8 => {
            let _ = handle.press_power_button();
            handle.status();
            handle.blockers(IO_LIMIT);
        }
        9 => {
            running.serial.send(&[random.next() as u8; 20]);
        }
        _ => {
            for _ in 0..random.within(1..20) {
                let frame = frame(random.pick(&[60, 1514]), 1);
                running.send(frame);
            }
            let mut received = 0;
            while running.receive().is_some() {
                received += 1;
            }
            paths.add("frames of the guest", received);
        }
    }
    running
}

/// Saves the VM, and continues in another one.
fn save(case: &Case, paths: &Paths, hosts: &Hosts, running: Running) -> Running {
    case.note(|| "a save".into());
    let (state, ram) = (memory_file(), memory_file());
    let files = SaveFiles {
        state: &state,
        ram: &ram,
    };
    match running.handle.save(&files, TIMEOUT, &|| false) {
        Ok(_) => {}
        // The guest can reset the devices all the time, or has turned the VM off.
        Err(
            SaveError::Blocked(_)
            | SaveError::Operation(
                OperationError::Ended | OperationError::NotAllowed(VmState::Ended),
            ),
        ) => {
            paths.count("saves that were refused");
            return running;
        }
        Err(e) => panic!("{e:?}"),
    }
    paths.count("saves");
    check_untouched(|data| ram_file::read(&ram, UNTOUCHED.start, data));
    let end = running.end();
    assert_eq!(end, Ended::Requested);
    let state = SavedState::read_from_file(&state).unwrap();
    case.note(|| "a restore".into());
    paths.count("restores");
    Running::new(hosts, Some((state, &ram)))
}

/// A driver without mistakes, which the first vCPU runs as the test tells it.
struct GoodDriver<'a> {
    script: &'a Script,
    reports: &'a Receiver<u32>,
}

impl GoodDriver<'_> {
    fn order(&self, items: Vec<Item>) {
        let mut orders = self.script.orders.lock().unwrap();
        orders.as_mut().unwrap().push_back(items);
    }

    fn read(&self, address: u64) -> u32 {
        self.order(vec![Item::report(address)]);
        let value = self.reports.recv_timeout(TIMEOUT);
        value.expect("the guest does nothing")
    }

    fn request(&self, slot: u8, number: u16, header: [u64; 2], chain: &[(u64, u32, u16)]) {
        let mut items = vec![
            Item::write(BUFFERS, 8, header[0]),
            Item::write(BUFFERS + 8, 8, header[1]),
        ];
        for (i, &(address, len, flags)) in chain.iter().enumerate() {
            let next = if i + 1 < chain.len() { NEXT } else { 0 };
            items.extend(describe(slot, number, i as u16, address, len, flags | next));
        }
        let ring = queue(slot, number) + 0x4000;
        items.push(Item::write(ring, 8, 1 << 16));
        items.push(notify(slot, number));
        self.order(items);
    }

    fn wait(&self, slot: u8, number: u16) {
        let used = queue(slot, number) + 0x6000;
        wait_until("the device", || self.read(used) >> 16 == 1);
    }

    fn check(&self, hosts: &Hosts, running: &Running) {
        let (data, status) = (BUFFERS + 0x1000, BUFFERS + 0x2000);
        for slot in SLOTS {
            self.order(start(slot, if slot == RNG { 8 } else { 64 }));
        }

        self.request(RNG, 0, [0; 2], &[(data, 64, WRITE)]);
        self.wait(RNG, 0);
        assert_ne!([0, 4, 8].map(|at| self.read(data + at)), [0; 3]);

        let chain = [(BUFFERS, 16, 0), (data, 512, WRITE), (status, 1, WRITE)];
        self.request(READ_ONLY_DISK, 0, [0, 3], &chain);
        self.wait(READ_ONLY_DISK, 0);
        assert_eq!(self.read(data), pattern(3));
        assert_eq!(self.read(data + 508), pattern(3));
        assert_eq!(self.read(status), 0);

        // It writes this sector with what was just read.
        let chain = [(BUFFERS, 16, 0), (data, 512, 0), (status, 1, WRITE)];
        self.request(DISK, 0, [1, 5], &chain);
        self.wait(DISK, 0);
        assert_eq!(self.read(status), 0);
        let mut sector = [0; SECTOR];
        let file = File::from(open_again(&hosts.disk, true));
        file.read_exact_at(&mut sector, 5 * SECTOR as u64).unwrap();
        assert_eq!(sector.as_chunks().0, [pattern(3).to_le_bytes(); SECTOR / 4]);

        while running.receive().is_some() {}
        self.request(NIC, TRANSMIT, [0; 2], &[(BUFFERS, 12, 0), (data, 100, 0)]);
        self.wait(NIC, TRANSMIT);
        let sent = running.receive().expect("no frame");
        assert_eq!(sent[HEADER..HEADER + 4], pattern(3).to_le_bytes());
        // Without room, there are others already.
        running.send(frame(100, 1));
        self.request(NIC, RECEIVE, [0; 2], &[(data, 2048, WRITE)]);
        self.wait(NIC, RECEIVE);
    }
}

fn run_case(case: &Case, paths: &Paths) {
    let files = [(); 2].map(|()| {
        let file = File::from(new_file());
        file.set_len(DISK_SIZE).unwrap();
        file
    });
    let content: Vec<u8> = (0..DISK_SIZE as usize / SECTOR)
        .flat_map(|sector| [pattern(sector).to_le_bytes(); SECTOR / 4])
        .flatten()
        .collect();
    files[0].write_all_at(&content, 0).unwrap();
    let (sender, reports) = channel();
    let lines = [0, 1].map(|number| {
        Mutex::new(Line {
            lists: Lists {
                random: case.random_of(1 << 32 | number),
                unused: SLOTS.into(),
                offered: [[0; 3]; 4],
                what: String::new(),
            },
            bytes: VecDeque::new(),
            sum: 0,
            expected: VecDeque::new(),
        })
    });
    let script = Arc::new(Script {
        lines,
        counts: Counts::default(),
        orders: Mutex::new(None),
        reports: Mutex::new(sender),
        notes: case.notes(),
    });
    let [read_only, disk] = files.map(OwnedFd::from);
    let hosts = Hosts {
        read_only,
        disk,
        script: Arc::clone(&script),
    };
    let mut running = Running::new(&hosts, None);
    for (_, mut random) in case.steps(8) {
        running = operate(&mut random, case, paths, &hosts, running);
    }

    case.note(|| "a good driver".into());
    *script.orders.lock().unwrap() = Some(VecDeque::new());
    let is_on = match running.handle.reset() {
        Ok(next) => {
            wait_until("the next VM", || {
                running.started.try_iter().any(|number| number >= next)
                    || running.thread.is_finished()
            });
            !running.thread.is_finished()
        }
        Err(OperationError::Ended | OperationError::NotAllowed(VmState::Ended)) => false,
        Err(e) => panic!("{e:?}"),
    };
    if is_on {
        let driver = GoodDriver {
            script: &script,
            reports: &reports,
        };
        driver.check(&hosts, &running);
        paths.count("machines that a good driver has used");
    }
    match running.end() {
        Ended::Requested => assert!(is_on, "nobody has ended this machine"),
        Ended::Stuck => paths.count("machines with a vCPU that cannot continue"),
        Ended::PoweredOff => paths.count("machines that the guest has turned off"),
    }

    let read = |file: &OwnedFd| {
        let mut content = vec![0; DISK_SIZE as usize];
        let file = File::from(open_again(file, true));
        file.read_exact_at(&mut content, 0).unwrap();
        content
    };
    assert!(
        read(&hosts.read_only) == content,
        "the disk for reading has changed"
    );
    if read(&hosts.disk)
        .iter()
        .enumerate()
        .any(|(at, &byte)| byte != 0 && at / SECTOR != 5)
    {
        paths.count("writes of the disk");
    }
    let counts = &script.counts;
    for (name, count) in [
        ("lists", &counts.lists),
        ("starts of a device", &counts.starts),
        ("requests for a device", &counts.requests),
        ("bytes on the serial port", &counts.serial),
        ("resets by the guest", &counts.resets),
    ] {
        paths.add(name, count.load(Ordering::Relaxed));
    }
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
#[cfg_attr(miri, ignore = "needs KVM")]
fn random_instructions_do_no_harm() {
    test("random_instructions_do_no_harm", Length::Short(24));
}

#[test]
#[ignore = "takes minutes"]
fn random_instructions_do_no_harm_long() {
    test("random_instructions_do_no_harm_long", Length::Long(90));
}
