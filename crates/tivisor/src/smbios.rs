//! SMBIOS tables, which tell the guest what kind of machine it has (S-A6).
//!
//! Tools for inventories and cloud-init read them. The layouts come from the "System Management
//! BIOS (SMBIOS) Reference Specification", DSP0134 of the DMTF. The tables follow version 3.0,
//! the first one with the only kind of entry point that is used here.
//!
//! The same VM always gets the same bytes, after a reset, after it was restored, and when it is
//! started again with the same CPUID. So nothing here may depend on the time or on the version of
//! TiVisor.

use std::fmt;

use crate::address_map::AddressMap;
use crate::saved::format::record;
use crate::topology::Topology;
use crate::vcpu::Vcpu;
use crate::vm::{Vm, VmError};

/// Where the entry point is without firmware. Guests search the 64 KiB from here for it, on
/// 16-byte boundaries. The structures follow it.
pub(crate) const START: u64 = 0xf_0000;
/// The end of the area that the memory map reserves for tables.
pub(crate) const END: u64 = 0x10_0000;

/// The names of the files from which firmware takes the entry point and the structures.
const ENTRY_POINT_FILE: &str = "etc/smbios/smbios-anchor";
const STRUCTURES_FILE: &str = "etc/smbios/smbios-tables";

const MANUFACTURER: &str = "TiVisor";
const PRODUCT: &str = "TiVisor VM";
/// The version and the date of what these tables say about the firmware. They belong to the machine
/// definition (S-G5) and not to the image, about which nothing is known. Linux turns some features
/// off if the date is too old or missing. With a date since 2023, it does not look for windows for
/// BARs in the E820 map, but takes those of ACPI as they are.
const FIRMWARE_VERSION: &str = "1";
const FIRMWARE_DATE: &str = "12/26/2026";

const ENTRY_POINT_LEN: usize = 24;
/// The offset of the checksum in the entry point.
const CHECKSUM: usize = 5;

const MIB: u64 = 1 << 20;
/// The largest memory device. Its size is a number of MiB with 31 bits, but tools may not expect
/// more than this.
const MAX_MEMORY_DEVICE: u64 = 2 << 40;

/// What tells a VM apart from others that are otherwise the same. The guest can read it.
///
/// It must stay the same for the whole life of a VM (S-A6). The guest can show it to all of its
/// users, so it must not contain secrets.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SystemIdentity {
    /// The UUID. Without one, the guest is told that there is none.
    pub uuid: Option<Uuid>,
    /// The serial number of the system.
    pub serial_number: Option<SerialNumber>,
}

record!(SystemIdentity {
    uuid: Option<Uuid>,
    serial_number: Option<SerialNumber>,
});

/// The UUID of a VM.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Uuid {
    /// In the order of the text.
    bytes: [u8; 16],
}

record!(Uuid { bytes: [u8; 16] } check |uuid: &Uuid| {
    if uuid.is_possible() { Ok(()) } else { Err("the UUID") }
});

impl Uuid {
    /// Reads the usual form, like `00112233-4455-6677-8899-aabbccddeeff`.
    ///
    /// `None` if the text has another form. All bits 0 and all bits 1 are not possible either,
    /// because they stand for "no UUID".
    pub fn parse(text: &str) -> Option<Self> {
        const LENGTHS: [usize; 5] = [8, 4, 4, 4, 12];
        let is_digit = |b: u8| b.is_ascii_hexdigit();
        let parts = || text.split('-');
        if !parts().map(str::len).eq(LENGTHS) || !parts().all(|p| p.bytes().all(is_digit)) {
            return None;
        }
        let number = u128::from_str_radix(&text.replace('-', ""), 16).ok()?;
        let uuid = Self {
            bytes: number.to_be_bytes(),
        };
        uuid.is_possible().then_some(uuid)
    }

    fn is_possible(&self) -> bool {
        self.bytes != [0; 16] && self.bytes != [0xff; 16]
    }

    /// The bytes as they are in the tables: the first three fields are in little-endian order.
    fn to_table(self) -> [u8; 16] {
        let mut bytes = self.bytes;
        for field in [0..4, 4..6, 6..8] {
            bytes[field].reverse();
        }
        bytes
    }
}

impl fmt::Display for Uuid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, byte) in self.bytes.iter().enumerate() {
            let dash = if [4, 6, 8, 10].contains(&i) { "-" } else { "" };
            write!(f, "{dash}{byte:02x}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for Uuid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Uuid({self})")
    }
}

/// The serial number of a VM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SerialNumber {
    text: Vec<u8>,
}

record!(SerialNumber {
    text: Vec<u8> [SerialNumber::MAX_LEN],
} check |number: &SerialNumber| {
    if number.is_possible() { Ok(()) } else { Err("the serial number") }
});

impl SerialNumber {
    /// The largest number of characters.
    pub const MAX_LEN: usize = 255;

    /// `None` if the text is empty or longer than [`Self::MAX_LEN`], if it contains anything but
    /// printable ASCII characters, or if it begins or ends with a space. Guests do not agree about
    /// what such a number is.
    pub fn new(text: &str) -> Option<Self> {
        let number = Self {
            text: text.as_bytes().to_vec(),
        };
        number.is_possible().then_some(number)
    }

    fn is_possible(&self) -> bool {
        let is_printable = |b: &u8| matches!(b, b' '..=b'~');
        let ends = [self.text.first(), self.text.last()];
        self.text.len() <= Self::MAX_LEN
            && self.text.iter().all(is_printable)
            && ends.iter().all(|end| end.is_some_and(|&b| b != b' '))
    }
}

/// The hardware of a VM, as far as the tables describe it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Hardware<'a> {
    pub(crate) identity: &'a SystemIdentity,
    pub(crate) topology: &'a Topology,
    /// EAX and EDX of the CPUID leaf 1.
    pub(crate) processor: [u32; 2],
    /// It also tells whether the VM has UEFI firmware.
    pub(crate) map: &'a AddressMap,
}

impl<'a> Hardware<'a> {
    /// That of a VM with these vCPUs. There must be at least one, and all have the same kind.
    pub(crate) fn of(
        vm: &'a Vm,
        vcpus: &[Vcpu],
        identity: &'a SystemIdentity,
    ) -> Result<Self, VmError> {
        Ok(Self {
            identity,
            topology: vm.topology(),
            processor: vcpus[0].processor_signature()?,
            map: vm.address_map(),
        })
    }
}

/// Builds what belongs at [`START`] in a VM without firmware.
pub(crate) fn tables(hardware: &Hardware) -> Vec<u8> {
    const BEFORE: usize = ENTRY_POINT_LEN.next_multiple_of(16);
    let structures = structures(hardware);
    let mut result = entry_point(START + BEFORE as u64, structures.len()).to_vec();
    result.resize(BEFORE, 0);
    result.extend(structures);
    result
}

/// The files from which UEFI firmware takes the tables: their names and contents, in the order in
/// which the configuration device should have them.
///
/// The firmware chooses the place and makes its own entry point. If the length in this one is not
/// that of the other file, it ignores both and says nothing.
pub(crate) fn firmware_files(hardware: &Hardware) -> [(&'static str, Vec<u8>); 2] {
    let structures = structures(hardware);
    [
        (ENTRY_POINT_FILE, entry_point(0, structures.len()).to_vec()),
        (STRUCTURES_FILE, structures),
    ]
}

/// The entry point for structures at `address` that have `len` bytes together.
fn entry_point(address: u64, len: usize) -> [u8; ENTRY_POINT_LEN] {
    let mut entry = [0; ENTRY_POINT_LEN];
    entry[..5].copy_from_slice(b"_SM3_");
    entry[6] = ENTRY_POINT_LEN as u8;
    // Version 3.0.0 of the specification, and the first format of this entry point.
    entry[7..11].copy_from_slice(&[3, 0, 0, 1]);
    entry[12..16].copy_from_slice(&(len as u32).to_le_bytes());
    entry[16..].copy_from_slice(&address.to_le_bytes());
    let sum = entry.iter().fold(0u8, |sum, b| sum.wrapping_add(*b));
    entry[CHECKSUM] = sum.wrapping_neg();
    entry
}

/// One structure. The fields are added in their order.
struct Structure {
    data: Vec<u8>,
    strings: Vec<u8>,
    string_count: u8,
}

impl Structure {
    fn new(kind: u8) -> Self {
        Self {
            // The length and the handle are not known yet.
            data: vec![kind, 0, 0, 0],
            strings: Vec::new(),
            string_count: 0,
        }
    }

    fn bytes(mut self, bytes: &[u8]) -> Self {
        self.data.extend(bytes);
        self
    }

    fn word(self, value: u16) -> Self {
        self.bytes(&value.to_le_bytes())
    }

    fn dword(self, value: u32) -> Self {
        self.bytes(&value.to_le_bytes())
    }

    fn qword(self, value: u64) -> Self {
        self.bytes(&value.to_le_bytes())
    }

    /// `text` must not be empty and must have no zero.
    fn string(mut self, text: &[u8]) -> Self {
        self.strings.extend(text);
        self.strings.push(0);
        self.string_count += 1;
        let number = self.string_count;
        self.bytes(&[number])
    }

    /// A field for a string that is not specified.
    fn no_string(self) -> Self {
        self.bytes(&[0])
    }
}

/// All structures, one after the other.
#[derive(Default)]
struct Structures {
    data: Vec<u8>,
    count: u16,
}

impl Structures {
    /// Returns the handle of the structure. Handles are the numbers from 0, so they are unique.
    fn add(&mut self, structure: Structure) -> u16 {
        let handle = self.count;
        self.count += 1;
        let start = self.data.len();
        self.data.extend(&structure.data);
        self.data[start + 1] = structure.data.len() as u8;
        self.data[start + 2..start + 4].copy_from_slice(&handle.to_le_bytes());
        self.data.extend(&structure.strings);
        // Two zeros end a structure. The first one is that of the last string, if there is one.
        let zeros = if structure.strings.is_empty() { 2 } else { 1 };
        self.data.resize(self.data.len() + zeros, 0);
        handle
    }
}

fn structures(hardware: &Hardware) -> Vec<u8> {
    let &Hardware {
        identity,
        topology,
        processor,
        map,
    } = hardware;
    let mut all = Structures::default();
    all.add(firmware(map));
    all.add(system(identity));
    all.add(chassis());
    for package in 0..topology.packages() {
        all.add(self::processor(package, topology, processor));
    }

    let ranges = map.ram_ranges();
    let ram = ranges.iter().map(|range| range.len()).sum();
    let devices = memory_devices(ram);
    let array = all.add(memory_array(ram, devices.len()));
    for (index, &size) in devices.iter().enumerate() {
        all.add(memory_device(index, size, array));
    }
    for range in &ranges {
        all.add(memory_range(range.start(), range.end(), array));
    }

    // System Boot Information: no errors.
    all.add(Structure::new(32).bytes(&[0; 7]));
    // End-of-Table
    all.add(Structure::new(127));
    all.data
}

/// Platform Firmware Information
fn firmware(map: &AddressMap) -> Structure {
    const PCI: u64 = 1 << 7;
    const ACPI: u8 = 1 << 0;
    const UEFI: u8 = 1 << 3;
    const VIRTUAL_MACHINE: u8 = 1 << 4;
    /// There is no such number.
    const NO_RELEASE: u8 = 0xff;

    // One less than the number of units of 64 KiB, so there is no value for "no ROM".
    let (rom_size, uefi) = match map.firmware() {
        Some(image) => ((image.len() >> 16) - 1, UEFI),
        None => (0, 0),
    };
    Structure::new(0)
        .string(MANUFACTURER.as_bytes())
        .string(FIRMWARE_VERSION.as_bytes())
        .word(0) // no segment, because there is no BIOS
        .string(FIRMWARE_DATE.as_bytes())
        .bytes(&[rom_size as u8])
        .qword(PCI)
        .bytes(&[ACPI, VIRTUAL_MACHINE | uefi])
        // The firmware and the embedded controller, each with a major and a minor number.
        .bytes(&[NO_RELEASE; 4])
}

/// System Information
fn system(identity: &SystemIdentity) -> Structure {
    const POWER_SWITCH: u8 = 6;

    let start = Structure::new(1)
        .string(MANUFACTURER.as_bytes())
        .string(PRODUCT.as_bytes())
        .no_string(); // version
    let start = match &identity.serial_number {
        Some(number) => start.string(&number.text),
        None => start.no_string(),
    };
    start
        .bytes(&identity.uuid.map_or([0; 16], Uuid::to_table))
        .bytes(&[POWER_SWITCH])
        .no_string() // SKU number
        .no_string() // family
}

/// System Enclosure or Chassis
fn chassis() -> Structure {
    const OTHER: u8 = 1;
    const SAFE: u8 = 3;
    const NO_SECURITY: u8 = 3;

    Structure::new(3)
        .string(MANUFACTURER.as_bytes())
        .bytes(&[OTHER])
        .no_string() // version
        .no_string() // serial number
        .no_string() // asset tag
        // When it started: the chassis, the power supply and the temperature.
        .bytes(&[SAFE, SAFE, SAFE, NO_SECURITY])
        .dword(0) // for the manufacturer
        .bytes(&[0, 0]) // unknown height, unknown number of power cords
        .bytes(&[0, 0]) // no contained elements, which have no size
        .no_string() // SKU number
}

/// Processor Information, for one package
fn processor(package: u32, topology: &Topology, [eax, edx]: [u32; 2]) -> Structure {
    const CENTRAL: u8 = 3;
    const OTHER: u8 = 1;
    const POPULATED_AND_ENABLED: u8 = 1 << 6 | 1;
    const NO_CACHE_INFORMATION: u16 = 0xffff;
    const IS_64_BIT: u16 = 1 << 2;
    const MULTI_CORE: u16 = 1 << 3;
    const MULTI_THREAD: u16 = 1 << 4;

    let threads = topology.threads_per_package();
    let cores = threads / topology.threads_per_core();
    let mut characteristics = IS_64_BIT;
    if cores > 1 {
        characteristics |= MULTI_CORE;
    }
    if topology.threads_per_core() > 1 {
        characteristics |= MULTI_THREAD;
    }
    // A topology has at most 255 vCPUs, so all numbers fit. The enabled cores follow the cores.
    let counts = [cores, cores, threads];
    Structure::new(4)
        .string(format!("CPU {package}").as_bytes())
        .bytes(&[CENTRAL, OTHER]) // the family
        .string(MANUFACTURER.as_bytes())
        .dword(eax)
        .dword(edx)
        .no_string() // version
        .bytes(&[0]) // unknown voltage
        .word(0) // unknown external clock
        .word(0) // unknown maximum speed
        .word(0) // unknown speed
        .bytes(&[POPULATED_AND_ENABLED, OTHER]) // the kind of the socket
        .word(NO_CACHE_INFORMATION) // L1
        .word(NO_CACHE_INFORMATION) // L2
        .word(NO_CACHE_INFORMATION) // L3
        .no_string() // serial number
        .no_string() // asset tag
        .no_string() // part number
        .bytes(&counts.map(|count| count as u8))
        .word(characteristics)
        .word(OTHER.into()) // the family again
        .bytes(
            counts
                .map(|count| (count as u16).to_le_bytes())
                .as_flattened(),
        )
}

/// How the RAM is divided into devices, in MiB.
///
/// Tables cannot describe a part of a MiB, except in a small device. So the sum can be less than
/// the RAM, which the memory array has exactly.
fn memory_devices(ram: u64) -> Vec<u32> {
    let mut rest = ram / MIB;
    let mut devices = Vec::new();
    while rest > 0 {
        let size = rest.min(MAX_MEMORY_DEVICE / MIB);
        devices.push(size as u32);
        rest -= size;
    }
    devices
}

/// There is no structure about errors.
const NO_ERROR_INFORMATION: u16 = 0xfffe;

/// Physical Memory Array
fn memory_array(ram: u64, devices: usize) -> Structure {
    const OTHER: u8 = 1;
    const SYSTEM_MEMORY: u8 = 3;
    const NO_ERROR_CORRECTION: u8 = 3;
    /// The size is in the other field.
    const EXTENDED: u32 = 0x8000_0000;

    let (kib, bytes) = match u32::try_from(ram >> 10) {
        Ok(kib) if kib < EXTENDED => (kib, 0),
        _ => (EXTENDED, ram),
    };
    Structure::new(16)
        .bytes(&[OTHER, SYSTEM_MEMORY, NO_ERROR_CORRECTION])
        .dword(kib)
        .word(NO_ERROR_INFORMATION)
        .word(devices as u16)
        .qword(bytes)
}

/// Memory Device. `mib` is its size.
fn memory_device(index: usize, mib: u32, array: u16) -> Structure {
    const BITS: u16 = 64;
    const OTHER: u8 = 1;
    const RAM: u8 = 7;
    const OTHER_DETAIL: u16 = 1 << 1;
    /// The size is in the other field.
    const EXTENDED: u16 = 0x7fff;

    let (size, extended_size) = match u16::try_from(mib) {
        Ok(size) if size < EXTENDED => (size, 0),
        _ => (EXTENDED, mib),
    };
    Structure::new(17)
        .word(array)
        .word(NO_ERROR_INFORMATION)
        .word(BITS) // with error correction
        .word(BITS) // without
        .word(size)
        .bytes(&[OTHER, 0]) // the form, and not in a set of devices
        .string(format!("RAM {index}").as_bytes())
        .no_string() // bank
        .bytes(&[RAM])
        .word(OTHER_DETAIL)
        .word(0) // unknown speed
        .string(MANUFACTURER.as_bytes())
        .no_string() // serial number
        .no_string() // asset tag
        .no_string() // part number
        .bytes(&[0]) // unknown rank
        .dword(extended_size)
        .word(0) // unknown configured speed
        .word(0) // unknown minimum voltage
        .word(0) // unknown maximum voltage
        .word(0) // unknown configured voltage
}

/// Memory Array Mapped Address. Both addresses are multiples of 4 KiB.
fn memory_range(start: u64, end: u64, array: u16) -> Structure {
    /// The addresses are in the other fields.
    const EXTENDED: u32 = 0xffff_ffff;

    // The end is the last KiB or the last byte.
    let (first, last, extended) = match u32::try_from((end >> 10) - 1) {
        Ok(last) if last < EXTENDED => ((start >> 10) as u32, last, [0, 0]),
        _ => (EXTENDED, EXTENDED, [start, end - 1]),
    };
    Structure::new(19)
        .dword(first)
        .dword(last)
        .word(array)
        .bytes(&[1]) // devices in a row
        .qword(extended[0])
        .qword(extended[1])
}

#[cfg(test)]
mod tests;
