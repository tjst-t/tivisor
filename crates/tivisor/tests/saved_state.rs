//! Saved states from outside: what is written can be read, and whatever is read cannot do harm
//! (S-G4). This does not need KVM.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::fs::File;
use std::io::{self, Read, Seek};
use std::os::fd::FromRawFd;

use tivisor::address_map::{AddressMap, Region, RegionKind};
use tivisor::pci::{BarPlacement, DeviceState, PciBarState, PciSlot};
use tivisor::power::GeneralEventState;
use tivisor::range_map::AddressRange;
use tivisor::rtc::Time;
use tivisor::saved::{
    Configuration, Contents, CpuidEntry, DeviceKind, DeviceSlot, FirmwareState, FormatError,
    ItemChecksum, ItemError, MachineVersion, SavedBy, SavedId, SavedState, SavedStateError,
    VariablesState,
};
use tivisor::topology::Topology;
use tivisor::vcpu_state::{LapicState, Msr};
use tivisor::virtio::{
    BackendState, DiskContent, DiskState, RecordedBlock, VirtioState, WrittenBlocks,
};

#[path = "common/saved_state.rs"]
mod example;

use example::{entry, uefi_contents, uefi_variables_contents};

/// Counts what each thread has allocated.
struct Counting;

thread_local! {
    static USED: Cell<usize> = const { Cell::new(0) };
    static PEAK: Cell<usize> = const { Cell::new(0) };
}

fn count(added: usize, removed: usize) {
    // Memory from another thread can be released here, so the count can get below 0.
    let used = USED.get().wrapping_add(added);
    if used < usize::MAX / 2 {
        PEAK.set(PEAK.get().max(used));
    }
    USED.set(used.wrapping_sub(removed));
}

// SAFETY: everything is passed on to the allocator of the system.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count(layout.size(), 0);
        // SAFETY: the caller guarantees the same.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, memory: *mut u8, layout: Layout) {
        count(0, layout.size());
        // SAFETY: the caller guarantees the same.
        unsafe { System.dealloc(memory, layout) }
    }

    unsafe fn realloc(&self, memory: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        // The old and the new memory can exist at the same time.
        count(size, layout.size());
        // SAFETY: the caller guarantees the same.
        unsafe { System.realloc(memory, layout, size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// The result of `call`, and how much memory it needed at the same time.
fn with_peak<T>(call: impl FnOnce() -> T) -> (T, usize) {
    let before = USED.get();
    PEAK.set(before);
    let result = call();
    (result, PEAK.get().wrapping_sub(before))
}

/// Reads data as from a file, and checks the limit for the memory.
fn read(data: &[u8]) -> Result<SavedState, FormatError> {
    let (result, peak) = with_peak(|| SavedState::read_from(data));
    let limit = 3 * data.len() + (1 << 20);
    assert!(peak <= limit, "{peak} bytes for {} bytes", data.len());
    result.map_err(|e| match e {
        SavedStateError::Format { error, .. } => error,
        SavedStateError::Io(e) => panic!("{e}"),
    })
}

/// The CRC-32 as the document describes it. The table has the result for each byte, because this
/// runs very often.
fn checksum(data: &[u8]) -> u32 {
    const TABLE: [u32; 256] = {
        let mut table = [0; 256];
        let mut byte = 0;
        while byte < 256 {
            let mut value = byte as u32;
            let mut bit = 0;
            while bit < 8 {
                let carry = value & 1;
                value >>= 1;
                if carry == 1 {
                    value ^= 0xedb8_8320;
                }
                bit += 1;
            }
            table[byte] = value;
            byte += 1;
        }
        table
    };
    let add = |value: u32, byte: &u8| value >> 8 ^ TABLE[usize::from(value as u8 ^ byte)];
    !data.iter().fold(u32::MAX, add)
}

/// Makes the length in the header and the checksum correct.
fn repair(data: &mut [u8]) {
    let len = data.len();
    data[32..40].copy_from_slice(&(len as u64).to_le_bytes());
    let value = checksum(&data[..len - 4]);
    data[len - 4..].copy_from_slice(&value.to_le_bytes());
}

fn state(vcpus: u32, leaves: u32, ram: u64) -> SavedState {
    SavedState {
        id: SavedId::random().unwrap(),
        machine: MachineVersion::DirectBoot3,
        contents: example::contents(vcpus, leaves, ram),
    }
}

/// Where the content of each section is, by its number.
fn section(data: &[u8], number: u16) -> std::ops::Range<usize> {
    let mut at = 40;
    loop {
        let len = u32::from_le_bytes(data[at + 4..at + 8].try_into().unwrap()) as usize;
        let content = at + 8..at + 8 + len;
        if data[at..at + 2] == number.to_le_bytes() {
            return content;
        }
        at = content.end;
    }
}

/// Makes the length of a section correct after a change of the length of the file.
fn repair_section(data: &mut [u8], content: std::ops::Range<usize>) {
    let len = (content.len() as u32).to_le_bytes();
    data[content.start - 4..content.start].copy_from_slice(&len);
}

fn small() -> Vec<u8> {
    state(2, 2, 8 << 30).to_bytes().unwrap()
}

/// A file in memory.
fn memory_file() -> File {
    // SAFETY: the name is a valid C string, and the result is checked.
    let fd = unsafe { libc::memfd_create(c"test".as_ptr(), libc::MFD_CLOEXEC) };
    assert!(fd >= 0, "{}", io::Error::last_os_error());
    // SAFETY: nothing else owns the new descriptor.
    unsafe { File::from_raw_fd(fd) }
}

#[test]
fn what_is_written_is_read() {
    let gib = 1 << 30;
    for state in [
        state(1, 1, 2 << 20),
        state(2, 3, 8 * gib),
        // RAM on both sides of the hole at 1 TiB.
        state(4, 5, 1100 * gib),
        // The largest configuration.
        state(255, 256, gib),
    ] {
        let data = state.to_bytes().unwrap();
        assert_eq!(read(&data).unwrap(), state);
        assert_eq!(SavedState::from_bytes(&data).unwrap(), state);

        let mut file = memory_file();
        state.write_to(&file).unwrap();
        file.rewind().unwrap();
        assert_eq!(SavedState::read_from(&file).unwrap(), state);
    }
}

/// The input of the IOAPIC waits for an EOI, which any of the vCPUs can execute.
#[test]
fn the_interrupt_can_be_in_the_lapic_of_any_vcpu() {
    let vcpus = 3;
    for owner in 0..vcpus {
        let mut state = state(vcpus, 1, 2 << 20);
        for vcpu in &mut state.contents.vcpus {
            if vcpu.id != owner {
                vcpu.lapic = without_interrupt(&vcpu.lapic);
            }
        }
        let data = state.to_bytes().unwrap();
        assert_eq!(read(&data).unwrap(), state, "vCPU {owner}");
    }
}

/// The LAPIC without the interrupt for which the IOAPIC of the example waits.
fn without_interrupt(lapic: &LapicState) -> LapicState {
    let mut registers = lapic.as_bytes().to_owned();
    registers[0x110..0x114].fill(0);
    registers[0x210..0x214].fill(0);
    LapicState::from_bytes(registers)
}

/// This is the document as code, so that the format cannot change by accident.
#[test]
fn the_configuration_has_the_documented_bytes() {
    let state = state(2, 1, 2 << 20);
    let regions = [
        (0, 0xa_0000, 1),
        (0xa_0000, 0x6_0000, 2),
        (0x10_0000, 0x10_0000, 1),
        (0xc000_0000, 0x2000_0000, 3),
        (0xe000_0000, 0x1000_0000, 4),
        (0xfec0_0000, 0x1000, 5),
        (0xfed4_0000, 0x6000, 6),
        (0xfee0_0000, 0x10_0000, 7),
        (0xfef0_0000, 0x1000, 8),
        (0xfef0_1000, 0x3000, 9),
        (0xfd_0000_0000, 0x3_0000_0000, 10),
        (0x3000_0000_0000, 0xfff_ffff_0000, 3),
    ];

    let mut content = Vec::new();
    let u32s = |out: &mut Vec<u8>, values: &[u32]| {
        out.extend(values.iter().flat_map(|value| value.to_le_bytes()));
    };
    u32s(&mut content, &[1, 2, 1]);
    u32s(&mut content, &[2]);
    for _ in 0..2 {
        u32s(&mut content, &[1]);
        let registers = [0x1111_1111, 0x2222_2222, 0x3333_3333, 0x4444_4444];
        u32s(&mut content, &[0, 1, 1]);
        u32s(&mut content, &registers);
    }
    u32s(&mut content, &[regions.len() as u32]);
    for (start, len, kind) in regions {
        content.extend(u64::to_le_bytes(start));
        content.extend(u64::to_le_bytes(len));
        content.push(kind);
    }
    u32s(&mut content, &[3]);
    content.extend([1, 1, 0, 30, 3, 0, 31, 2, 0]);
    // The first three fields of the UUID are not little-endian here.
    content.push(1);
    content.extend([0xd1, 0xd2, 0xd3, 0xd4, 0xd5, 0xd6, 0xd7, 0xd8]);
    content.extend([0xd9, 0xda, 0xdb, 0xdc, 0xdd, 0xde, 0xdf, 0xe0]);
    content.push(1);
    u32s(&mut content, &[5]);
    content.extend(b"S/N 1");

    let mut data = b"TVSTATE\0".to_vec();
    data.extend([4, 0, 0, 0, 1, 0, 3, 0]);
    let id = state.id.to_string();
    data.extend((0..16).map(|i| u8::from_str_radix(&id[2 * i..2 * i + 2], 16).unwrap()));
    data.extend([0; 8]);
    data.extend([10, 0, 1, 0]);
    u32s(&mut data, &[4 + 13, 13]);
    data.extend(b"tivisor 1.2.3");
    data.extend([1, 0, 4, 0]);
    u32s(&mut data, &[content.len() as u32]);
    data.extend(content);
    let written = state.to_bytes().unwrap();
    assert_eq!(written[..32], data[..32]);
    assert_eq!(written[40..data.len()], data[40..]);
}

/// The example, with a root port in slot 5 and two functions behind it.
fn with_root_port() -> SavedState {
    let mut state = state(1, 1, 2 << 20);
    example::add_root_port(&mut state.contents);
    state
}

/// A version of TiVisor that does not know root ports refuses such data, because every root port is
/// in the list with a kind that this version does not know.
#[test]
fn root_ports_have_the_documented_bytes() {
    let state = with_root_port();
    let data = state.to_bytes().unwrap();
    assert_eq!(read(&data).unwrap(), state);
    let configuration = &data[section(&data, 1)];
    // The number of devices, then the place and the kind of each.
    let devices = [
        &[4, 0, 0, 0][..],
        &[1, 1, 0],
        &[5, 4, 0],
        &[0x85, 0, 3, 0],
        &[0x85, 1, 2, 0],
    ];
    let end = configuration.len() - (1 + 16 + 1 + 4 + 5);
    let devices = devices.concat();
    assert_eq!(configuration[end - devices.len()..end], devices);
    // The states of the functions have the same places.
    let pci = &data[section(&data, 8)];
    let port = [&[5, 0, 0x10, 0, 0][..], &[0xb1; 4096]].concat();
    let at = pci.windows(port.len()).position(|part| part == port);
    let after = &pci[at.unwrap() + port.len()..];
    // It has no BARs, and nothing besides its registers.
    assert_eq!(after[..10], [0, 0, 0, 0, 0, 0, 1, 0, 0x85, 0]);
}

/// The same for the ports for hotplug, whose states have six values each.
#[test]
fn ports_for_hotplug_have_the_documented_bytes() {
    let mut state = state(1, 1, 2 << 20);
    example::add_hotplug_ports(&mut state.contents);
    let data = state.to_bytes().unwrap();
    assert_eq!(read(&data).unwrap(), state);
    let configuration = &data[section(&data, 1)];
    let devices = [
        &[8, 0, 0, 0][..],
        &[1, 1, 0],
        &[5, 5, 0],
        &[6, 5, 0],
        &[0x86, 0, 3, 0],
        &[7, 5, 0],
        &[0x87, 0, 2, 0],
        &[8, 5, 0],
        &[0x88, 0, 2, 0],
    ];
    let end = configuration.len() - (1 + 16 + 1 + 4 + 5);
    let devices = devices.concat();
    assert_eq!(configuration[end - devices.len()..end], devices);
    // Behind the registers and the six BARs, which the port does not have.
    let pci = section(&data, 8);
    let place = |slot: u8| {
        let port = [&[slot, 0, 0x10, 0, 0][..], &[0xb2; 4096]].concat();
        let content = &data[pci.clone()];
        let at = content.windows(port.len()).position(|part| part == port);
        pci.start + at.unwrap() + port.len() + 6
    };
    for (slot, values) in [
        (5, [0, 0, 0, 0, 1, 1]),
        (6, [1, 1, 1, 0, 0, 1]),
        (7, [0, 0, 1, 0, 0, 1]),
        (8, [0, 0, 1, 1, 1, 1]),
    ] {
        assert_eq!(data[place(slot) - 6..][..6], [0; 6]);
        assert_eq!(data[place(slot)..][..2], [3, 0], "{slot}");
        assert_eq!(data[place(slot) + 2..][..6], values, "{slot}");
    }
    // The last value is the same for the whole VM.
    let change = |changes: &[(u8, usize, u8)]| {
        let mut data = data.clone();
        for &(slot, value, new) in changes {
            data[place(slot) + 2 + value] = new;
        }
        repair(&mut data);
        read(&data)
    };
    for slot in 5..=8 {
        let old: [u8; 6] = data[place(slot) + 2..][..6].try_into().unwrap();
        for value in 0..5 {
            let mut new = old;
            new[value] = 1 - old[value];
            // From 7.1 of the document. Only the first port is empty.
            let [check, eject, removing, kept, ..] = new.map(|value| value == 1);
            let is_possible = if slot == 5 {
                !(check || eject || removing || kept)
            } else {
                removing || !(eject || kept)
            };
            let result = change(&[(slot, value, new[value])]);
            assert_eq!(result.is_ok(), is_possible, "{slot} {new:?}");
            change(&[(slot, value, 2)]).unwrap_err();
        }
        let error = change(&[(slot, 5, 0)]).unwrap_err();
        assert!(error.to_string().contains("ports for hotplug"), "{error}");
    }
    // The guest has the event enabled in this example, so it was ready.
    change(&[5, 6, 7, 8].map(|slot| (slot, 5, 0))).unwrap_err();
    let mut events = |status, enable, was_ready| {
        for function in &mut state.contents.pci.functions {
            if let DeviceState::HotplugPort(port) = &mut function.device {
                port.guest_was_ready = was_ready;
            }
        }
        state.contents.power.general = GeneralEventState { status, enable };
        state.to_bytes().is_ok()
    };
    for (status, enable) in [(0, 0), (2, 0), (0, 2), (2, 2), (3, 3)] {
        assert!(events(status, enable, true));
        assert_eq!(events(status, enable, false), enable & 2 == 0);
    }
    assert!(!events(4, 0, true) && !events(0, 4, true));
}

/// Collects bytes. The names are those of the document.
#[derive(Default)]
struct Bytes(Vec<u8>);

impl Bytes {
    fn u8s(&mut self, values: &[u8]) -> &mut Self {
        self.0.extend(values);
        self
    }
    fn u16s(&mut self, values: &[u16]) -> &mut Self {
        self.0.extend(values.iter().flat_map(|v| v.to_le_bytes()));
        self
    }
    fn u32s(&mut self, values: &[u32]) -> &mut Self {
        self.0.extend(values.iter().flat_map(|v| v.to_le_bytes()));
        self
    }
    fn u64s(&mut self, values: &[u64]) -> &mut Self {
        self.0.extend(values.iter().flat_map(|v| v.to_le_bytes()));
        self
    }
    /// A struct of the KVM API as it is in memory.
    fn kvm<T: Copy>(&mut self, value: &T) -> &mut Self {
        let start = (&raw const *value).cast::<u8>();
        // SAFETY: the callers use structs without implicit padding, so all bytes are initialized.
        self.u8s(unsafe { std::slice::from_raw_parts(start, size_of::<T>()) })
    }
}

/// The document as code for all other sections. All values of the example that are next to each
/// other are different, so this also finds two items that were exchanged.
#[test]
fn the_other_sections_have_the_documented_bytes() {
    let state = state(2, 1, 2 << 20);
    let data = state.to_bytes().unwrap();
    let expect = |number, bytes: &Bytes| {
        assert_eq!(data[section(&data, number)], bytes.0, "section {number}");
    };

    let mut vcpus = Bytes::default();
    vcpus.u32s(&[2]);
    for (id, vcpu) in (0..).zip(&state.contents.vcpus) {
        vcpus.u32s(&[id, 3]).kvm(&vcpu.general).kvm(&vcpu.special);
        vcpus.u32s(&[3]).u8s(&[0x51, 0x52, 0x53]);
        vcpus.u64s(&[0x5455_5657_5859_5a5b]).kvm(&vcpu.debug);
        vcpus.u8s(vcpu.lapic.as_bytes());
        vcpus.u32s(&[2]);
        vcpus.u32s(&[0x6061_6263]).u64s(&[0x6465_6667_6869_6a6b]);
        vcpus.u32s(&[0x6c6d_6e6f]).u64s(&[0x7071_7273_7475_7677]);
        vcpus.u64s(&[0x7879_7a7b_7c7d_7e7f]).kvm(&vcpu.events);
        vcpus.u8s(&[1, 0]);
    }
    expect(2, &vcpus);

    let mut clocks = Bytes::default();
    clocks.u64s(&[0x0102_0304_0506_0708]);
    clocks.u32s(&[2]);
    clocks.u64s(&[0x1112_1314_1516_1700, 0x1112_1314_1516_1701]);
    clocks.u32s(&[0x2122_2324, 0x3132_3334]).u8s(&[1]);
    clocks.u64s(&[0x0142_4344_4546_4748, 0x5152_5354_5556_5758]);
    clocks.u64s(&[0x0182_8384_8586_8788]);
    clocks.u32s(&[2]);
    clocks.u64s(&[0x6162_6364_6566_6700, 0x6162_6364_6566_6701]);
    clocks.u8s(&[0]).u64s(&[0x7172_7374_7576_7778]);
    expect(3, &clocks);

    let mut ioapic = Bytes::default();
    ioapic.u8s(&[0x18, 0x0a]);
    for pin in 0..24 {
        if pin == 4 {
            ioapic.u64s(&[0x0200_0000_0001_8031]).u8s(&[1, 1]);
            ioapic.u64s(&[0xfee0_2000]).u32s(&[0xc031]);
        } else {
            ioapic.u64s(&[0x1_0000]).u8s(&[0, 0]);
        }
    }
    expect(4, &ioapic);

    let mut rtc = Bytes::default();
    rtc.u8s(&[0x71, 0x26, 0x82, 2]);
    rtc.u8s(&(-0x0102_0304_i64).to_le_bytes());
    rtc.u8s(&(-0x0506_0708_090a_i128).to_le_bytes());
    rtc.u8s(&state.contents.rtc.memory);
    rtc.u8s(&0x0b0c_0d0e_0f10_1112_i128.to_le_bytes());
    expect(5, &rtc);

    let mut power = Bytes::default();
    power.u16s(&[0x100, 0x520, 0x1402, 1, 0]);
    expect(6, &power);

    let mut serial = Bytes::default();
    serial.u8s(&[0x0c, 0x0d, 0x0e, 1, 2, 0x91, 0x1b, 0x92, 0]);
    serial.u8s(&[3, 0, 0, 0, 0xa1, 0xa2, 0xa3, 1]);
    expect(7, &serial);

    let mut pci = Bytes::default();
    pci.u32s(&[0x8000_f8a4]).u8s(&[6]).u32s(&[4]);
    // The host bridge: slot, registers, no BARs, nothing else.
    pci.u8s(&[0]).u32s(&[3]).u8s(&[0x81, 0x82, 0x83]);
    pci.u8s(&[0; 6]).u16s(&[1]);
    for slot in [1, 30, 31] {
        pci.u8s(&[slot]).u32s(&[2]).u8s(&[0x91, 0x92]);
        pci.u8s(&[0, 0, 0, 0, 1]).u64s(&[0x4000]).u8s(&[2, 0]);
        pci.u16s(&[2]);
        pci.u64s(&[0x0102_0304_0506_0708, 0x1112_1314_1516_1718]);
        pci.u32s(&[0x2122_2324, 0x3132_3334]);
        pci.u8s(&[0x41]).u16s(&[0x4243, 0x4445]);
        pci.u32s(&[2]);
        for (first, enabled) in [(0x46, 1), (0x47, 0)] {
            pci.u16s(&[0x100 + first, 0x200 + first, 0x300 + first]);
            let first = u64::from(first);
            pci.u64s(&[0x400 + first, 0x500 + first, 0x600 + first]);
            pci.u8s(&[enabled]);
        }
        pci.u8s(&[0x48]).u32s(&[4]).u8s(&[0x49, 0x4a, 0x4b, 0x4c]);
        pci.u8s(&[0x4d, 1]);
        // Whether the driver does not know the configuration yet.
        pci.u8s(&[u8::from(slot == 31)]);
        // Whether it runs, and what the queues have besides the RAM.
        pci.u8s(&[1]).u32s(&[2]);
        pci.u8s(&[1]).u16s(&[0x5152, 0x5354]);
        pci.u32s(&[2]).u16s(&[0x5556, 0x5758]);
        pci.u32s(&[1]).u16s(&[0x5960]).u32s(&[0x6162_6364]);
        pci.u8s(&[0]);
        // The vectors.
        pci.u32s(&[2]);
        pci.u64s(&[0x7172_7374_7576_7778])
            .u32s(&[0x797a_7b7c])
            .u8s(&[1, 0]);
        pci.u64s(&[1]).u32s(&[2]).u8s(&[0, 1]);
        // The state of the kind of device: nothing, that of a network interface or of a disk.
        match slot {
            1 => pci.u16s(&[1]),
            30 => pci.u16s(&[3]).u8s(&[1, 0, 1]).u16s(&[0x0708]),
            _ => {
                pci.u16s(&[2]).u32s(&[3]).u8s(b"def");
                pci.u8s(&[1]).u32s(&[0x0102_0304]);
                // The last writes, those before the last flushes, and the recorded blocks.
                pci.u32s(&[2]).u64s(&[0x0506, 0x0708, 9, 9]);
                pci.u32s(&[1]).u64s(&[9, 9]);
                pci.u32s(&[4, 2]);
                pci.u64s(&[0x0708]).u32s(&[0x0a0b_0c0d]);
                pci.u64s(&[0]).u32s(&[0x0e0f_1011])
            }
        };
    }
    expect(8, &pci);

    let mut nothing = Bytes::default();
    nothing.u8s(&[0]);
    expect(9, &nothing);
}

fn uefi_state(vcpus: u32, ram: u64) -> SavedState {
    SavedState {
        id: SavedId::random().unwrap(),
        machine: MachineVersion::Uefi1,
        contents: uefi_contents(vcpus, 3, ram),
    }
}

/// As above, for what only a VM with firmware has.
#[test]
fn the_firmware_has_the_documented_bytes() {
    for state in [uefi_state(1, 256 << 20), uefi_state(255, 40 << 30)] {
        let data = state.to_bytes().unwrap();
        assert_eq!(data[12..16], [2, 0, 1, 0]);
        let content = &data[section(&data, 9)];
        let firmware = state.contents.firmware.as_ref().unwrap();
        assert_eq!(content[0], 1);
        let (image, rest) = content[1..].split_at(4 << 20);
        assert!(image == &*firmware.image.0);
        let mut expected = Bytes::default();
        expected.u32s(&[1]).u8s(&[2]);
        expected.u32s(&[2]);
        expected.u16s(&[5]).u32s(&[0x0102_0304]);
        expected.u16s(&[0x20]).u32s(&[0x0506_0708]);
        expected.u16s(&[0x1112]).u32s(&[0x1314_1516, 0x1718_191a]);
        expected.u8s(&[1]);
        assert_eq!(rest, expected.0);
        assert_eq!(read(&data).unwrap(), state);
        assert_eq!(SavedState::from_bytes(&data).unwrap(), state);
    }
}

fn variables_state() -> SavedState {
    SavedState {
        id: SavedId::random().unwrap(),
        machine: MachineVersion::UefiVariables1,
        contents: uefi_variables_contents(2, 3, 256 << 20),
    }
}

/// As above, for a VM whose UEFI variables are kept by another process.
#[test]
fn the_variables_have_the_documented_bytes() {
    let state = variables_state();
    let data = state.to_bytes().unwrap();
    assert_eq!(data[8..16], [4, 0, 0, 0, 3, 0, 1, 0]);
    let content = &data[section(&data, 11)];
    // It is the last one.
    assert_eq!(section(&data, 11).end + 4, data.len());
    let info = &state.contents.variables.as_ref().unwrap().image_info;
    assert!(info.starts_with(b"tivisor-firmware-info 1\nkind variables\n"));
    let mut expected = Bytes::default();
    expected.u32s(&[info.len() as u32]).u8s(info);
    expected.u32s(&[0x2122_2324]).u64s(&[0x2526_2728_292a_2b2c]);
    expected.u16s(&[0x11]).u8s(&[2, 1]);
    let store: Vec<u8> = (0x31..=0x40).collect();
    expected.u8s(&store);
    expected.u64s(&[0x4142_4344_4546_4748, 0x494a_4b4c_4d4e_4f50]);
    let hash = tivisor_common::sha256::sha256(b"the variables");
    expected.u32s(&[33]).u8s(&[1]).u8s(&hash);
    expected.u32s(&[3]).u8s(&[0x51, 0x52, 0x53]);
    assert_eq!(content, expected.0);
    assert_eq!(SavedState::from_bytes(&data).unwrap(), state);

    // The state can have secrets of the guest.
    let debug = format!("{:?}", state.contents.variables);
    assert!(debug.contains("3 bytes"), "{debug}");
    let secrets = [81, 82, 83].map(|byte| format!("{byte}, "));
    assert!(!debug.contains(&secrets.concat()[..10]), "{debug}");

    let phase = section(&data, 11).start + 4 + info.len() + 4 + 8 + 2;
    // Each one takes long, because the image is large.
    for value in [0, 1, 2, 3, 4, 5, 255] {
        let mut data = data.clone();
        data[phase] = value;
        repair(&mut data);
        assert_eq!(read(&data).is_ok(), value < 4, "{value}");
    }
}

/// The section belongs to one machine, and each item has a limit.
#[test]
fn impossible_variables_are_neither_written_nor_read() {
    let valid = variables_state();
    let wrong = |change: &dyn Fn(&mut SavedState), name, text: &str| {
        let mut state = valid.clone();
        change(&mut state);
        let error = state.to_bytes().unwrap_err();
        assert!(
            matches!(error, FormatError::Section { section, .. } if section == name),
            "{error}"
        );
        assert!(error.to_string().contains(text), "{error}");
    };
    let presence = "whether another process keeps them";
    wrong(&|s| s.contents.variables = None, "variables", presence);
    let mut other = uefi_state(2, 256 << 20);
    other.contents.variables = valid.contents.variables.clone();
    let error = other.to_bytes().unwrap_err().to_string();
    assert!(error.contains(presence), "{error}");
    let mut other = state(1, 1, 2 << 20);
    other.contents.variables = valid.contents.variables.clone();
    let error = other.to_bytes().unwrap_err().to_string();
    assert!(error.contains(presence), "{error}");
    // Each of the two machines has its own address ranges.
    let layout = "the address ranges for this type of machine";
    let no_device = |s: &mut SavedState| s.machine = MachineVersion::Uefi1;
    wrong(&no_device, "configuration", layout);
    let uefi = |s: &mut SavedState| {
        s.contents.configuration.addresses = AddressMap::uefi(256 << 20, 39).unwrap();
    };
    wrong(&uefi, "configuration", layout);

    let variables = |change: &dyn Fn(&mut VariablesState), text| {
        let change = |s: &mut SavedState| change(s.contents.variables.as_mut().unwrap());
        wrong(&change, "variables", text);
    };
    variables(&|v| v.image_info = vec![b'a'; 4097], "4096 are the limit");
    variables(
        &|v| v.state = vec![0; (1 << 20) + 1],
        "1048576 are the limit",
    );
    variables(&|v| v.state.clear(), "the state of the process");
    variables(&|v| v.generation.hash.pop().map_or((), drop), "the hash");
    variables(&|v| v.generation.hash[0] = b'A', "the hash");
    variables(&|v| v.device.status = 1, "status");
    // The firmware has read its tables without a request for the variables.
    variables(&|v| v.device.was_used = false, "has not used them");
    let mut state = valid.clone();
    state.contents.variables.as_mut().unwrap().device.was_used = false;
    let firmware = state.contents.firmware.as_mut().unwrap();
    firmware.device.loader_selected = false;
    assert_eq!(read(&state.to_bytes().unwrap()).unwrap(), state);

    // The section is missing, or is in the data of another machine.
    let data = valid.to_bytes().unwrap();
    let content = section(&data, 11);
    let mut without = data.clone();
    without.drain(content.start - 8..content.end);
    repair(&mut without);
    let error = read(&without).unwrap_err().to_string();
    assert!(error.contains(presence), "{error}");
    let mut other = uefi_state(2, 256 << 20).to_bytes().unwrap();
    let end = other.len() - 4;
    other.splice(
        end..end,
        data[content.start - 8..content.end].iter().copied(),
    );
    repair(&mut other);
    let error = read(&other).unwrap_err().to_string();
    assert!(error.contains(presence), "{error}");
}

/// What is wrong is found before anything is created from it, in both directions.
#[test]
fn an_impossible_firmware_is_neither_written_nor_read() {
    let valid = uefi_state(2, 256 << 20);
    let wrong = |change: &dyn Fn(&mut SavedState), name, text: &str| {
        let mut state = valid.clone();
        change(&mut state);
        let error = state.to_bytes().unwrap_err();
        assert!(
            matches!(error, FormatError::Section { section, .. } if section == name),
            "{error}"
        );
        assert!(error.to_string().contains(text), "{error}");
    };
    let firmware = |change: &dyn Fn(&mut FirmwareState), text| {
        let change = |s: &mut SavedState| change(s.contents.firmware.as_mut().unwrap());
        wrong(&change, "firmware", text);
    };
    let size = "the size of the image";
    firmware(&|f| f.image.0 = [0; 1].into(), size);
    firmware(&|f| f.image.0 = vec![0; (4 << 20) + 1].into(), size);
    let order = "the slots from which the firmware boots";
    for slots in [&[0][..], &[31], &[2, 3, 2]] {
        firmware(
            &|f| f.boot_order = slots.iter().map(|&slot: &u8| slot.into()).collect(),
            order,
        );
    }
    firmware(&|f| f.boot_order = vec![1.into(); 281], "280 are the limit");
    let items = "the order of the items";
    firmware(&|f| f.items.reverse(), items);
    firmware(&|f| f.items[1].key = 5, items);
    let many = |f: &mut FirmwareState| {
        f.items = (0..65)
            .map(|key| ItemChecksum { key, checksum: 0 })
            .collect();
    };
    firmware(&many, "64 are the limit");

    // The firmware and the type of the machine belong together.
    let presence = "whether there is firmware";
    wrong(&|s| s.contents.firmware = None, "firmware", presence);
    let mut state = state(1, 1, 2 << 20);
    state.contents.firmware = valid.contents.firmware.clone();
    let error = state.to_bytes().unwrap_err().to_string();
    assert!(error.contains(presence), "{error}");
    let layout = "the address ranges for this type of machine";
    let configuration = "configuration";
    let other_machine = |s: &mut SavedState| s.machine = MachineVersion::DirectBoot3;
    wrong(&other_machine, configuration, layout);
    // Every vCPU must know the width of the addresses with which the layout was made.
    let leaf = |s: &mut SavedState, vcpu: usize, change: &dyn Fn(&mut CpuidEntry)| {
        let cpuid = &mut s.contents.configuration.vcpus[vcpu].cpuid;
        let leaf = cpuid.iter_mut().find(|leaf| leaf.function == 0x8000_0008);
        change(leaf.unwrap());
    };
    for vcpu in 0..2 {
        for eax in [40 << 16 | 0x302e, 0x3027, 39 << 16 | 0x3026] {
            wrong(&|s| leaf(s, vcpu, &|l| l.eax = eax), configuration, layout);
        }
        wrong(
            &|s| leaf(s, vcpu, &|l| l.function = 1),
            configuration,
            layout,
        );
    }
    let other_layout = |s: &mut SavedState| {
        s.contents.configuration.addresses = AddressMap::uefi(256 << 20, 40).unwrap();
    };
    wrong(&other_layout, configuration, layout);
    let direct = |s: &mut SavedState| {
        s.contents.configuration.addresses = AddressMap::direct_boot(256 << 20, 39).unwrap();
    };
    wrong(&direct, configuration, layout);

    // The bridge has its state, but it is no device of the configuration.
    let slots = "the slots of the devices";
    wrong(&|s| drop(s.contents.pci.functions.pop()), "pci", slots);
    let listed = |s: &mut SavedState| {
        let mut device = s.contents.configuration.devices[1];
        device.slot = 31.into();
        s.contents.configuration.devices.push(device);
    };
    wrong(&listed, "pci", slots);

    // Shorter and longer data. The place of the image is not a number in them.
    let data = valid.to_bytes().unwrap();
    let content = section(&data, 9);
    let end = content.end;
    for (len, error) in [
        (1 << 20, ItemError::Truncated),
        (content.len() - 1, ItemError::Truncated),
        (content.len() + 1, ItemError::ExtraData),
    ] {
        let mut data = data.clone();
        data.splice(content.start + len.min(content.len())..end, []);
        if len > content.len() {
            data.insert(end, 0);
        }
        repair_section(&mut data, content.start..content.start + len);
        repair(&mut data);
        let section = "firmware";
        assert_eq!(read(&data), Err(FormatError::Section { section, error }));
    }
}

/// As the test with random damage below, but nothing is in the image, which can have any content.
#[test]
fn damaged_firmware_data_are_refused_or_read_again() {
    read_damaged_firmware(&uefi_state(1, 256 << 20).to_bytes().unwrap());
    read_damaged_firmware(&variables_state().to_bytes().unwrap());
}

fn read_damaged_firmware(valid: &[u8]) {
    let image = section(valid, 9).start + 1;
    let image = image..image + (4 << 20);
    let places: Vec<_> = (0..valid.len() - 4)
        .filter(|at| !image.contains(at))
        .collect();
    let mut random = Random(0x1234_5678_9abc_def1);
    let mut accepted = 0;
    // Each one takes long, because the image is large.
    for _ in 0..50 {
        let mut data = valid.to_vec();
        for _ in 0..=random.below(3) {
            data[places[random.below(places.len())]] = random.next() as u8;
        }
        repair(&mut data);
        if let Ok(state) = read(&data) {
            accepted += 1;
            assert!(state.to_bytes().unwrap() == data);
        }
    }
    println!("{accepted}");
    assert!(accepted > 3, "{accepted}");
}

/// The other values of what is a number in the data.
#[test]
fn all_codes_are_as_documented() {
    let write = |change: &dyn Fn(&mut Contents)| {
        let mut state = state(1, 1, 2 << 20);
        change(&mut state.contents);
        let data = state.to_bytes().unwrap();
        assert_eq!(read(&data).unwrap(), state);
        data
    };
    let time = |time: Time| {
        let data = write(&|c| {
            c.rtc.b = if time == Time::Running { 2 } else { 0x82 };
            c.rtc.time = time;
        });
        data[section(&data, 5)][3..12].to_vec()
    };
    // After it comes the difference to the host.
    assert_eq!(time(Time::Running)[..2], [1, 0xf6]);
    assert_eq!(time(Time::Stopped(5)), [2, 5, 0, 0, 0, 0, 0, 0, 0]);
    let bytes = [1, 2, 3, 4, 5, 6, 7, 8];
    assert_eq!(time(Time::Written(bytes)), [3, 1, 2, 3, 4, 5, 6, 7, 8]);

    for (placement, code) in [
        (BarPlacement::Disabled, 1),
        (BarPlacement::Visible, 2),
        (BarPlacement::Hidden, 3),
        (BarPlacement::Failed, 4),
    ] {
        let data = write(&|c| {
            let size = 0x1000;
            c.pci.functions[0].bars[0] = Some(PciBarState { size, placement });
        });
        // After the ports, the number of functions, the slot and three registers.
        let bar = section(&data, 8).start + 9 + 1 + 4 + 3;
        assert_eq!(data[bar..bar + 10], [1, 0, 0x10, 0, 0, 0, 0, 0, 0, code]);
    }
}

/// Data with one more are refused, see below.
#[test]
fn the_longest_stop_is_as_documented() {
    let mut state = state(1, 1, 2 << 20);
    state.contents.clocks.stopped = (1 << 62) - 1;
    assert_eq!(read(&state.to_bytes().unwrap()).unwrap(), state);
}

/// Every section refuses what its device or a vCPU can never have, in both directions.
#[test]
fn impossible_states_are_neither_written_nor_read() {
    let valid = state(2, 1, 2 << 20);
    let wrong = |name, change: &dyn Fn(&mut Contents), text: &str| {
        let mut state = valid.clone();
        change(&mut state.contents);
        let error = state.to_bytes().unwrap_err();
        assert!(
            matches!(error, FormatError::Section { section, .. } if section == name),
            "{error}"
        );
        assert!(error.to_string().contains(text), "{error}");
    };
    wrong("vcpus", &|c| c.vcpus[1].mp_state = 9, "MP state");
    wrong("vcpus", &|c| c.vcpus[1].events.flags = 0, "events");
    wrong(
        "vcpus",
        &|c| c.vcpus[1].special.cr8 = 6,
        "the CR8 contradicts the LAPIC",
    );
    wrong("vcpus", &|c| c.vcpus[0].id = 1, "the IDs of the vCPUs");
    wrong("vcpus", &|c| c.vcpus.reverse(), "the IDs of the vCPUs");
    wrong("vcpus", &|c| drop(c.vcpus.pop()), "the IDs of the vCPUs");
    let too_many = "65536 are the limit";
    wrong("vcpus", &|c| c.vcpus[0].xsave = vec![0; 65_537], too_many);
    let msr = Msr { index: 1, value: 1 };
    wrong(
        "vcpus",
        &|c| c.vcpus[0].msrs = vec![msr; 1025],
        "1024 are the limit",
    );
    let tsc = "the number of TSCs";
    wrong("clocks", &|c| c.clocks.tsc.truncate(1), tsc);
    wrong("clocks", &|c| c.clocks.tsc_offsets.push(0), tsc);
    wrong("clocks", &|c| c.clocks.kvmclock = 1 << 63, "kvmclock");
    wrong(
        "clocks",
        &|c| c.clocks.pm_timer = 1 << 63,
        "power management timer",
    );
    wrong(
        "clocks",
        &|c| c.clocks.stopped = 1 << 62,
        "time that the guest was stopped",
    );
    wrong(
        "clocks",
        &|c| c.clocks.tsc_was_scaled = false,
        "TSC frequency of the host",
    );
    wrong("ioapic", &|c| c.ioapic.id = 16, "ID");
    wrong("ioapic", &|c| c.ioapic.pins[3].entry |= 1 << 14, "3");
    // No vCPU has the interrupt any more, so its end would never come.
    let lapic = without_interrupt(&valid.contents.vcpus[0].lapic);
    let nobody = |c: &mut Contents| c.vcpus.iter_mut().for_each(|v| v.lapic = lapic);
    wrong("ioapic", &nobody, "4");
    wrong(
        "rtc",
        &|c| c.rtc.time = Time::Running,
        "time of the real-time clock",
    );
    wrong(
        "rtc",
        &|c| c.rtc.memory[0] = 1,
        "memory of the real-time clock",
    );
    wrong(
        "power",
        &|c| c.power.pm1.control |= 1,
        "control of the power management",
    );
    wrong(
        "power",
        &|c| c.power.general.enable = 4,
        "general-purpose events",
    );
    // These belong to the ports for hotplug, which this VM does not have.
    for change in [(|c| c.power.general.enable = 2) as fn(&mut Contents), |c| {
        c.power.general.status = 2
    }] {
        wrong("power", &change, "the event for hotplug");
    }
    wrong(
        "serial",
        &|c| c.serial.interrupt_enable = 0x10,
        "interrupt enable register of the serial port",
    );
    wrong(
        "serial",
        &|c| c.serial.trigger = 4,
        "trigger level of the serial port",
    );
    wrong(
        "serial",
        &|c| (c.serial.fifo_enabled, c.serial.trigger) = (false, 0),
        "number of received bytes of the serial port",
    );
    let slots = "the slots of the devices";
    wrong("pci", &|c| drop(c.pci.functions.pop()), slots);
    wrong("pci", &|c| drop(c.pci.functions.remove(0)), slots);
    wrong("pci", &|c| c.pci.functions[1].slot = 2.into(), slots);
    wrong("pci", &|c| c.pci.functions.swap(1, 2), slots);
    // Not in the PCI section, because the configuration comes first.
    wrong("pci", &|c| c.configuration.devices.truncate(1), slots);
    let registers = |c: &mut Contents| c.pci.functions[0].registers = vec![0; 4097];
    wrong("pci", &registers, "4096 are the limit");
    let device = |c: &mut Contents, change: &dyn Fn(&mut VirtioState)| {
        let DeviceState::Virtio(device) = &mut c.pci.functions[1].device else {
            unreachable!("the example has it");
        };
        change(device);
    };
    let rings = |v: &mut VirtioState| v.rings = vec![None; 128];
    wrong("pci", &|c| device(c, &rings), "127 are the limit");
    let queues = |v: &mut VirtioState| {
        let queue = v.registers.queues[0].clone();
        v.registers.queues = vec![queue; 128];
    };
    wrong("pci", &|c| device(c, &queues), "127 are the limit");
    let vectors = |v: &mut VirtioState| v.vectors = vec![v.vectors[0]; 129];
    wrong("pci", &|c| device(c, &vectors), "128 are the limit");
    let config = |v: &mut VirtioState| v.registers.config = vec![0; 4097];
    wrong("pci", &|c| device(c, &config), "4096 are the limit");
    let requests = |v: &mut VirtioState| {
        v.rings[0].as_mut().unwrap().put_back = vec![0; 32_769];
    };
    wrong("pci", &|c| device(c, &requests), "32768 are the limit");
    let ended = |v: &mut VirtioState| {
        v.rings[0].as_mut().unwrap().ended = vec![(0, 0); 32_769];
    };
    wrong("pci", &|c| device(c, &ended), "32768 are the limit");

    let id = |v: &mut VirtioState| {
        let (id, flush_error) = (vec![1; 21], None);
        v.backend = BackendState::Disk(DiskState {
            id,
            flush_error,
            content: Box::default(),
        });
    };
    wrong("pci", &|c| device(c, &id), "20 are the limit");
    let content = |change: &dyn Fn(&mut DiskContent), text: &str| {
        let change = |c: &mut Contents| {
            let DeviceState::Virtio(VirtioState {
                backend: BackendState::Disk(disk),
                ..
            }) = &mut c.pci.functions[3].device
            else {
                unreachable!("the example has it");
            };
            change(&mut disk.content);
        };
        wrong("pci", &change, text);
    };
    let write = |last| WrittenBlocks { first: 0, last };
    let block = |block| RecordedBlock { block, checksum: 0 };
    content(&|c| c.recent = (0..129).map(write).collect(), "128 are the");
    content(&|c| c.flushed = (0..9).map(write).collect(), "8 are the");
    content(&|c| c.blocks = (0..364).map(block).collect(), "363 are the");
    let writes = "the remembered writes to a disk";
    content(&|c| c.recent[0].first = c.recent[0].last + 1, writes);
    content(&|c| c.recent[1].last = c.recent[0].last, writes);
    content(&|c| c.flushed = vec![write(1), write(1)], writes);
    content(
        &|c| c.blocks[1] = c.blocks[0],
        "the recorded blocks of a disk",
    );
    let number = "the number of the recorded blocks of a disk";
    content(&|c| c.chosen = 1, number);
    content(&|c| c.chosen = 364, number);

    // The same checks in data. The offsets are in the content of the section.
    let data = valid.to_bytes().unwrap();
    for (number, at, value) in [
        (2, 4, 1),     // The ID of the first vCPU.
        (2, 8, 9),     // Its MP state.
        (3, 7, 0x80),  // kvmclock.
        (3, 36, 0),    // Whether the TSC was scaled.
        (4, 1, 16),    // The ID of the IOAPIC.
        (4, 42, 0x32), // The entry of the input 4, which may be anything.
        (5, 3, 1),     // The time runs.
        (5, 3, 4),
        (6, 5, 0xff), // The control register.
        (7, 2, 0x10), // The interrupt enable register.
        (8, 9, 1),    // The slot of the host bridge.
        (8, 23, 3),   // The kind of its state.
    ] {
        let mut data = data.clone();
        let place = section(&data, number).start + at;
        assert_ne!(data[place], value, "{number} {at}");
        data[place] = value;
        repair(&mut data);
        let result = read(&data);
        let is_allowed = (number, at) == (4, 42);
        assert_eq!(result.is_ok(), is_allowed, "{number} {at}: {result:?}");
        if let Err(error) = result {
            assert!(matches!(error, FormatError::Section { .. }), "{error}");
        }
    }
}

/// The table of the document has the sections of the code, and a chapter for each.
#[test]
fn the_document_lists_the_sections() {
    let path = "../../docs/spec/01-vm-execution/04-saved-state.md";
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(path);
    let text = std::fs::read_to_string(path).unwrap();
    let table = text.split_once("### 2.3").unwrap().1;
    let table = table.split_once("\n## 3.").unwrap().0;
    let rows = table.lines().filter_map(|line| {
        let mut cells = line.split('|').skip(1).map(str::trim);
        let kind: u16 = cells.next()?.parse().ok()?;
        let version: u16 = cells.next()?.parse().ok()?;
        let name = cells.next()?.strip_prefix('`')?.strip_suffix('`')?;
        Some((kind, version, name))
    });
    let mut rows: Vec<_> = rows.collect();

    // Only some machines have the last one.
    assert_eq!(rows.pop(), Some((11, 1, "variables")));
    assert_eq!(text.matches("（種類 11、版 1）").count(), 1);
    // The numbers and versions are in the data, and the names are in the errors. The table has the
    // order of the numbers, but the last section is the first one in the data.
    rows.rotate_right(1);
    let mut rows = rows.into_iter();
    let data = small();
    let mut at = 40;
    while at < data.len() - 4 {
        let number = |at: usize| u16::from_le_bytes([data[at], data[at + 1]]);
        let (kind, version) = (number(at), number(at + 2));
        let end = section(&data, kind).end;
        let mut without = data.clone();
        without.drain(at..end);
        repair(&mut without);
        let Err(FormatError::MissingSection(name)) = read(&without) else {
            panic!("section {kind} can be missing");
        };
        assert_eq!(rows.next(), Some((kind, version, name)));
        let title = format!("（種類 {kind}、版 {version}）");
        assert_eq!(text.matches(&title).count(), 1, "{title}");
        at = end;
    }
    assert_eq!(rows.next(), None);
    let version = format!("形式の版。いまは {} |", data[8]);
    assert!(text.contains(&version), "{version}");
}

/// Data of a later version show which one it was, whatever that version has changed after it.
#[test]
fn data_that_are_refused_show_who_saved_them() {
    let message = |data: &[u8]| SavedState::read_from(data).unwrap_err().to_string();
    let end = ". The VM was saved by tivisor 1.2.3";
    let small = small();
    // This place, and these bytes, never change.
    assert_eq!(small[40..52], [10, 0, 1, 0, 17, 0, 0, 0, 13, 0, 0, 0]);
    assert_eq!(&small[52..65], b"tivisor 1.2.3");

    let configuration = section(&small, 1).start;
    for (at, value) in [
        // The version of the format, the machine, the first section and its version, and an item.
        (8, 5),
        (12, 9),
        (14, 9),
        (configuration - 8, 99),
        (configuration - 6, 99),
        (section(&small, 7).start + 3, 99),
    ] {
        let mut data = small.clone();
        data[at] = value;
        repair(&mut data);
        let error = message(&data);
        assert!(error.ends_with(end), "{at}: {error}");
    }
    // A later version of the format can have its length anywhere, and anything after the text.
    let mut later = small[..65].to_vec();
    later[8] = 5;
    later[32..40].fill(0xff);
    assert!(message(&later).ends_with(end));

    // Nothing is said about the program if the data are damaged or no saved state.
    let mut damaged = small.clone();
    *damaged.last_mut().unwrap() ^= 1;
    let mut other = later.clone();
    other[0] = 0;
    for data in [&damaged, &other, &small[..60].to_vec()] {
        let error = message(data);
        assert!(!error.contains("saved by"), "{error}");
    }
    // The text could change what a terminal shows, or is not there.
    for (at, value) in [
        (40, 1),
        (42, 2),
        (48, 0),
        (48, 14),
        (48, 200),
        (51, 255),
        (52, 27),
        (52, 10),
    ] {
        let mut data = later.clone();
        data[at] = value;
        let error = message(&data);
        assert!(
            error.contains("version 5") && !error.contains("saved by"),
            "{at}: {error}"
        );
        let mut data = small.clone();
        data[at] = value;
        repair(&mut data);
        assert!(!message(&data).contains("saved by"), "{at}");
    }

    let longest = "9".repeat(SavedBy::MAX_LEN);
    for text in [&*longest, "tivisor 0.3.0-rc.1+a_b~c"] {
        assert_eq!(SavedBy::new(text).unwrap().to_string(), text);
    }
    for text in ["", &*format!("{longest}9"), "a\n", "a\u{1b}[2J", "\"", "é"] {
        assert_eq!(SavedBy::new(text), None, "{text:?}");
    }
}

#[test]
fn other_versions_are_named() {
    let changed = |at: usize, value: u16| {
        let mut data = small();
        data[at..at + 2].copy_from_slice(&value.to_le_bytes());
        repair(&mut data);
        read(&data).unwrap_err()
    };
    let error = changed(8, 1);
    assert_eq!(
        error,
        FormatError::Version {
            found: 1,
            supported: 4
        }
    );
    assert!(error.to_string().contains("version 1"), "{error}");
    // Older ones have other ACPI tables, and newer ones are unknown.
    for version in [1, 2, 4] {
        let error = changed(14, version);
        assert_eq!(error, FormatError::Machine { kind: 1, version });
        let version = format!("version {version} of machine type 1");
        assert!(error.to_string().contains(&version), "{error}");
    }
    let error = changed(section(&small(), 1).start - 6, 5);
    assert_eq!(
        error,
        FormatError::SectionVersion {
            section: "configuration",
            found: 5,
            supported: 4
        }
    );
    assert!(error.to_string().contains("version 5"), "{error}");

    // Another version can have its checksum and its length anywhere.
    let mut data = small();
    data[8] = 5;
    data[32..40].fill(0xff);
    assert!(matches!(read(&data), Err(FormatError::Version { .. })));
    data[0] = 0;
    assert_eq!(read(&data), Err(FormatError::NotSavedState));
}

#[test]
fn an_impossible_configuration_is_neither_written_nor_read() {
    let wrong = |change: &dyn Fn(&mut Configuration), item| {
        let mut state = state(2, 1, 8 << 30);
        change(&mut state.contents.configuration);
        let section = "configuration";
        let error = ItemError::Value(item);
        let error = FormatError::Section { section, error };
        assert_eq!(state.to_bytes(), Err(error));
    };
    wrong(&|c| drop(c.vcpus.pop()), "the number of vCPUs");
    wrong(
        &|c| c.topology = Topology::one_package(0),
        "the topology of the vCPUs",
    );
    wrong(
        &|c| c.addresses = AddressMap::new([]).unwrap(),
        "there is no RAM",
    );
    wrong(&|c| c.vcpus[1].cpuid.clear(), "there is no CPUID");
    let twice = "a CPUID leaf exists twice";
    wrong(&|c| c.vcpus[1].cpuid.push(entry(0)), twice);
    // The flags and the values make no difference.
    let other = CpuidEntry {
        flags: 0,
        eax: 0,
        ..entry(0)
    };
    wrong(&|c| c.vcpus[0].cpuid.insert(0, other), twice);
    // Layouts of no machine: without the IOAPIC, with two TPMs, and with too much RAM.
    let layout = "the address ranges for this type of machine";
    let region = |start, len, kind| {
        let range = AddressRange::new(start, len).unwrap();
        Region { range, kind }
    };
    let is_fixed = |kind| {
        use RegionKind::{HostReserved, IdentityMap, LocalApic, Tss};
        matches!(kind, HostReserved | IdentityMap | LocalApic | Tss)
    };
    let change = |c: &mut Configuration, change: &dyn Fn(&mut Vec<Region>)| {
        let mut regions: Vec<_> = c.addresses.regions().collect();
        regions.retain(|r| !is_fixed(r.kind));
        change(&mut regions);
        c.addresses = AddressMap::new(regions).unwrap();
    };
    wrong(
        &|c| change(c, &|r| r.retain(|r| r.kind != RegionKind::IoApic)),
        layout,
    );
    wrong(
        &|c| change(c, &|r| r.push(region(0xfed5_0000, 0x1000, RegionKind::Tpm))),
        layout,
    );
    wrong(
        &|c| change(c, &|r| r.push(region(1 << 50, 1 << 50, RegionKind::Ram))),
        layout,
    );
    let device = "the slot of a device";
    wrong(&|c| c.devices[0].slot = 0.into(), device);
    wrong(&|c| c.devices[1].slot = 32.into(), device);
    wrong(&|c| c.devices[1].slot = 1.into(), device);
    wrong(&|c| c.devices.reverse(), device);
    // Only a root port can have something behind it. That has the numbers from 0, without gaps.
    let behind = PciSlot::behind_port;
    let is = |c: &mut Configuration, list: &[(PciSlot, DeviceKind)]| {
        let list = list.iter().map(|&(slot, kind)| DeviceSlot { slot, kind });
        c.devices = list.collect();
    };
    let port = (PciSlot::from(5), DeviceKind::RootPort);
    let hotplug = (PciSlot::from(5), DeviceKind::HotplugPort);
    let disk = |slot| (slot, DeviceKind::VirtioDisk);
    for list in [
        &[disk(behind(5, 0))][..],
        &[disk(5.into()), disk(behind(5, 0))],
        &[port, disk(behind(5, 1))],
        &[port, disk(behind(5, 0)), disk(behind(5, 2))],
        &[port, disk(behind(5, 0)), disk(behind(5, 0))],
        &[port, disk(behind(5, 1)), disk(behind(5, 0))],
        &[port, disk(behind(6, 0))],
        &[port, disk(6.into()), disk(behind(5, 0))],
        &[port, (behind(5, 0), DeviceKind::RootPort)],
        &[port, (behind(5, 0), DeviceKind::HotplugPort)],
        &[hotplug, (behind(5, 0), DeviceKind::HotplugPort)],
        &[hotplug, disk(behind(5, 1))],
        &[hotplug, port],
        &[port, disk(5.into())],
        &[(0.into(), DeviceKind::RootPort)],
        &[port, disk(behind(5, 8))],
    ] {
        wrong(&|c| is(c, list), device);
    }

    // Where the values are in the section.
    let data = state(1, 1, 2 << 20).to_bytes().unwrap();
    let content = section(&data, 1);
    let cores = content.start + 4;
    let regions = content.start + 12 + 4 + 4 + 28 + 4;
    let count = usize::from(data[regions - 4]);
    let devices = regions + 17 * count + 4;
    let identity = devices + 9;
    assert_eq!(content.end, identity + 1 + 16 + 1 + 4 + 5);
    let read_with = |change: &dyn Fn(&mut Vec<u8>)| {
        let mut data = data.clone();
        change(&mut data);
        repair(&mut data);
        match read(&data).unwrap_err() {
            FormatError::Section { error, .. } => error,
            other => panic!("{other}"),
        }
    };
    let value = |item| ItemError::Value(item);
    // 256 vCPUs, and a number of them that overflows.
    assert_eq!(
        read_with(&|d| d[cores..cores + 4].copy_from_slice(&256_u32.to_le_bytes())),
        value("the topology of the vCPUs")
    );
    assert_eq!(
        read_with(
            &|d| d[content.start..][..12].copy_from_slice(&[0, 0, 1, 0, 0, 0, 1, 0, 1, 0, 0, 0])
        ),
        value("the topology of the vCPUs")
    );
    assert_eq!(read_with(&|d| d[cores] = 2), value("the number of vCPUs"));
    let ranges = value("the address ranges");
    // Overlap, not aligned, no length, end after 2^64.
    assert_eq!(read_with(&|d| d[regions + 17] = 1), ranges);
    assert_eq!(read_with(&|d| d[regions + 8 + 1] = 0xf0), ranges);
    assert_eq!(read_with(&|d| d[regions + 8..regions + 16].fill(0)), ranges);
    assert_eq!(
        read_with(&|d| d[regions + 8..regions + 16].fill(255)),
        ranges
    );
    // The order.
    assert_eq!(
        read_with(&|d| d[regions..regions + 34].rotate_left(17)),
        ranges
    );
    // A second region of a kind that has a fixed place.
    assert_eq!(read_with(&|d| d[regions + 16] = 9), ranges);
    // Without one of the regions that every VM has. The last one is the window for BARs.
    for kind in 7..=10 {
        assert_eq!(
            read_with(&|d| {
                let starts = (0..count).map(|i| regions + 17 * i);
                let start = starts.into_iter().find(|&at| d[at + 16] == kind).unwrap();
                d.drain(start..start + 17);
                d[regions - 4] -= 1;
                repair_section(d, content.start..content.end - 17);
            }),
            ranges
        );
    }
    // RAM at the place of the IOAPIC, and at the place of the memory for the tables.
    for index in [5, 1] {
        assert_eq!(
            read_with(&|d| d[regions + 17 * index + 16] = 1),
            value(layout)
        );
    }
    // The image of firmware and the device for the UEFI variables, which this type of machine does not
    // have, and an unknown use.
    for kind in [11, 12] {
        assert_eq!(read_with(&|d| d[regions + 16] = kind), value(layout));
    }
    assert_eq!(
        read_with(&|d| d[regions + 16] = 13),
        value("the use of an address range")
    );
    assert_eq!(read_with(&|d| d[devices + 3] = 1), value(device));
    // A place behind a port, for each kind of device, but there is no port. The second byte is 0,
    // so that the function has a possible number.
    for kind in [1, 2, 3, 4, 5] {
        let error = read_with(&|d| {
            d.splice(devices..devices + 3, [0x81, 0, kind, 0]);
            repair_section(d, content.start..content.end + 1);
        });
        assert_eq!(error, value(device), "{kind}");
    }
    // Without the second byte, everything after it is moved. This is refused, too.
    assert_eq!(
        read_with(&|d| d[devices] |= 0x80),
        value("the kind of a device")
    );
    assert_eq!(
        read_with(&|d| d[devices + 1] = 6),
        value("the kind of a device")
    );
    // Values that mean that there is no UUID.
    let uuid = identity + 1..identity + 17;
    for byte in [0, 255] {
        let error = read_with(&|d| d[uuid.clone()].fill(byte));
        assert_eq!(error, value("the UUID"));
    }
    // A control character, not ASCII, spaces at the ends, and an empty serial number.
    let serial = identity + 18 + 4;
    let wrong = value("the serial number");
    for (at, byte) in [
        (2, b'\n'),
        (2, 0),
        (2, 0x7f),
        (2, 0xe9),
        (0, b' '),
        (4, b' '),
    ] {
        let error = read_with(&|d| d[serial + at] = byte);
        assert_eq!(error, wrong, "{at}, {byte}");
    }
    let read_with_len = |len: usize| {
        read_with(&|d| {
            d[serial - 4..serial].copy_from_slice(&(len as u32).to_le_bytes());
            d.splice(serial..serial + 5, vec![b'x'; len]);
            repair_section(d, content.start..serial + len);
        })
    };
    assert_eq!(read_with_len(0), wrong);
    assert_eq!(
        read_with_len(256),
        ItemError::TooMany {
            count: 256,
            max: 255
        }
    );
}

/// The length in the header is only a claim.
#[test]
fn wrong_lengths_need_no_memory() {
    let data = small();
    for len in [0, 43, (64 << 20) + 1, 1 << 40, u64::MAX] {
        let mut data = data.clone();
        data[32..40].copy_from_slice(&len.to_le_bytes());
        assert_eq!(read(&data), Err(FormatError::Length(len)));
        assert_eq!(SavedState::from_bytes(&data), Err(FormatError::Length(len)));
    }
    for (len, error) in [
        (64 << 20, FormatError::Truncated),
        (data.len() as u64 + 1, FormatError::Truncated),
        (data.len() as u64 - 1, FormatError::ExtraData),
        (44, FormatError::ExtraData),
    ] {
        let mut data = data.clone();
        data[32..40].copy_from_slice(&len.to_le_bytes());
        assert_eq!(read(&data), Err(error.clone()), "{len}");
        assert_eq!(SavedState::from_bytes(&data), Err(error), "{len}");
    }
}

#[test]
fn an_error_of_the_file_is_reported() {
    struct Broken<'a>(&'a [u8]);
    impl Read for Broken<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            match self.0.read(buffer)? {
                0 => Err(io::Error::from_raw_os_error(libc::EIO)),
                len => Ok(len),
            }
        }
    }
    let data = small();
    for len in [0, 39, 40, 100, data.len()] {
        let result = SavedState::read_from(Broken(&data[..len]));
        assert!(matches!(result, Err(SavedStateError::Io(_))), "{len}");
    }
    // Only for reading.
    let null = File::open("/dev/null").unwrap();
    let error = state(1, 1, 2 << 20).write_to(&null).unwrap_err();
    assert!(matches!(error, SavedStateError::Io(_)), "{error}");
}

#[test]
fn nothing_is_left_of_an_old_file() {
    let mut file = memory_file();
    state(4, 9, 2 << 20).write_to(&file).unwrap();
    // The position is at the end now, or anywhere else.
    file.seek(io::SeekFrom::Start(7)).unwrap();
    let state = state(1, 1, 2 << 20);
    state.write_to(&file).unwrap();
    file.rewind().unwrap();
    assert_eq!(SavedState::read_from(&file).unwrap(), state);
}

/// The same random numbers in every run.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, end: usize) -> usize {
        (self.next() % end as u64) as usize
    }
}

/// Reads `total` damaged states and random data.
///
/// The checksum hides everything behind it from damaged data, so most cases have a correct one.
/// These may be valid. Then what was read must give the same data again.
fn read_damaged(valid: &[u8], total: usize) {
    let mut random = Random(0x9e37_79b9_7f4a_7c15);
    let cases = Cell::new(0);
    let mut accepted = 0;
    let mut check = |data: &[u8]| {
        cases.set(cases.get() + 1);
        if let Ok(state) = read(data) {
            accepted += 1;
            assert_eq!(state.to_bytes().unwrap(), data);
        }
    };

    // Every position once, and each time another value.
    for at in 0..valid.len() {
        let mut data = valid.to_vec();
        data[at] ^= 1 + random.below(255) as u8;
        assert!(SavedState::from_bytes(&data).is_err(), "{at}");
        check(&data);
        repair(&mut data);
        check(&data);
    }
    // Every length.
    for len in 0..valid.len() {
        let mut data = valid[..len].to_vec();
        assert!(SavedState::from_bytes(&data).is_err(), "{len}");
        check(&data);
        if len >= 44 {
            repair(&mut data);
            check(&data);
        }
    }
    while cases.get() < total {
        let mut data = match cases.get() % 5 {
            // One byte.
            0 => {
                let mut data = valid.to_vec();
                let at = random.below(valid.len());
                data[at] = random.next() as u8;
                data
            }
            // Several numbers, which often are extreme.
            1 => {
                let mut data = valid.to_vec();
                for _ in 0..1 + random.below(4) {
                    let at = 40 + random.below(valid.len() - 48);
                    let value = [0, 1, 0xff, 0x7fff_ffff, u32::MAX, random.next() as u32];
                    let value = value[random.below(6)].to_le_bytes();
                    data[at..at + 4].copy_from_slice(&value);
                }
                data
            }
            // A piece is missing or there twice.
            2 => {
                let at = 40 + random.below(valid.len() - 40);
                let len = random.below(valid.len() - at);
                let piece = &valid[at..at + len];
                match random.below(2) {
                    0 => [&valid[..at], &valid[at + len..]].concat(),
                    _ => [&valid[..at], piece, &valid[at..]].concat(),
                }
            }
            // One section has random data instead, and the others are correct.
            3 => {
                let content = section(valid, [1, 2, 3, 4, 5, 6, 7, 8, 10][random.below(9)]);
                let keep = random.below(content.len() + 1);
                let mut data = valid[..content.start + keep].to_vec();
                for _ in 0..random.below(300) {
                    data.push(random.next() as u8 & [0xff, 1][random.below(2)]);
                }
                let new = content.start..data.len();
                data.extend(&valid[content.end..]);
                repair_section(&mut data, new);
                data
            }
            // Random data after a correct header, partly with a correct section header.
            _ => {
                let content = section(valid, 1).start;
                let start = [0, 40, content - 8, content, content + 12][random.below(5)];
                let mut data = valid[..start].to_vec();
                for _ in 0..random.below(300) {
                    data.push(random.next() as u8 & [0xff, 1][random.below(2)]);
                }
                if start >= content {
                    let len = data.len().saturating_sub(content + 4) as u32;
                    data[content - 4..content].copy_from_slice(&len.to_le_bytes());
                }
                data
            }
        };
        if data.len() >= 44 && random.below(8) != 0 {
            repair(&mut data);
        }
        check(&data);
    }
    println!("{accepted} of {} were accepted", cases.get());
    // Many items can have any value, so this is not rare.
    let refused = cases.get() - accepted;
    assert!(accepted > total / 100 && refused > total / 4, "{accepted}");
}

#[test]
fn damaged_states_are_harmless() {
    read_damaged(&state(1, 1, 8 << 30).to_bytes().unwrap(), 20_000);
    read_damaged(&with_root_port().to_bytes().unwrap(), 20_000);
}

#[test]
#[ignore = "takes minutes"]
fn damaged_states_are_harmless_long() {
    read_damaged(&small(), 1_000_000);
}
