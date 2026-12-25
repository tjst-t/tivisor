//! ACPI tables (S-K3, S-A1).
//!
//! Without firmware, the VMM puts them into RAM ([`tables`]). Firmware wants to choose the place
//! itself, so it gets files instead ([`firmware_files`]).
//!
//! They describe only hardware that exists: the interrupt controllers, the power
//! management, the real-time clock, the PCI root and the VM Generation ID. The layouts
//! come from the ACPI specification, chapter 5.2, and the encoding of the DSDT from
//! chapter 20. The MCFG is defined in the PCI Firmware Specification.

use std::ops::Range;

use crate::address_map::{AddressMap, IOAPIC, LAPIC, PCI_CONFIG, RegionKind};
use crate::aml::{self, Window};
use crate::ioapic;
use crate::pci::{CONFIG_PORTS, CONFIG_PORTS_LEN, RESET_PORT, RESET_VALUE};
use crate::pm_timer;
use crate::power::{
    EVENT_BLOCK, EVENT_BLOCK_LEN, GeneralEvent, PM_TIMER, PM1_CONTROL, PM1_CONTROL_LEN, PM1_EVENT,
    PM1_EVENT_LEN, SCI_INPUT, SLEEP_TYPE_S5,
};
use crate::range_map::AddressRange;
use crate::rtc;
use crate::table_loader::{self, Commands};
use crate::vmgenid;

/// Where the tables are without firmware. Guests search this range for the RSDP, on 16-byte
/// boundaries.
pub(crate) const START: u64 = 0xe_0000;

const OEM_ID: &[u8; 6] = b"TIVISR";
const OEM_TABLE_ID: &[u8; 8] = b"TIVISOR ";
const CREATOR_ID: &[u8; 4] = b"TIVI";
const HEADER_LEN: usize = 36;
/// The checksum in the header.
const CHECKSUM: usize = 9;
const RSDP_LEN: usize = 36;
/// Every table begins at a multiple of this. The FACS needs it.
const ALIGNMENT: usize = 64;

/// The name of the file with the tables for firmware.
const TABLES_FILE: &str = "etc/acpi/tables";

/// Buses that MMCONFIG has room for. Each needs 1 MiB.
const PCI_BUSES: AddressRange = AddressRange::constant(0, PCI_CONFIG.len() >> 20);

/// Builds the tables for vCPUs with these APIC IDs and this layout. The result belongs
/// at [`START`] and begins with the RSDP. `has_generation_id` tells whether the VM has a VM
/// Generation ID.
pub(crate) fn tables(apic_ids: &[u32], map: &AddressMap, has_generation_id: bool) -> Vec<u8> {
    const BEFORE: usize = RSDP_LEN.next_multiple_of(ALIGNMENT);
    let start = START + BEFORE as u64;
    let tables = Tables::new(apic_ids, map, has_generation_id);
    let mut result = rsdp(start + tables.xsdt as u64).to_vec();
    result.resize(BEFORE, 0);
    result.extend(tables.at(start));
    result
}

/// The files from which UEFI firmware takes the tables: their names and contents, in the order in
/// which the configuration device should have them. `map` must be [`AddressMap::uefi`], because the
/// windows for BARs come from it.
///
/// There is no RSDP, because the firmware makes its own one, and a new XSDT. A VM Generation ID is
/// not described, because it has no place in these VMs yet.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "used when a VM can start from firmware")
)]
pub(crate) fn firmware_files(apic_ids: &[u32], map: &AddressMap) -> [(&'static str, Vec<u8>); 2] {
    let tables = Tables::new(apic_ids, map, false);
    let mut commands = Commands::default();
    commands.load(TABLES_FILE, ALIGNMENT as u32);
    for &(offset, width) in &tables.pointers {
        commands.add_address(TABLES_FILE, offset as u32, width as u8, TABLES_FILE);
    }
    // After the addresses, which are part of the sums.
    for Range { start, end } in &tables.without_checksum {
        let (start, len) = (*start as u32, (end - start) as u32);
        commands.set_checksum(TABLES_FILE, start + CHECKSUM as u32, start, len);
    }
    [
        (TABLES_FILE, tables.content),
        (table_loader::FILE, commands.finish()),
    ]
}

/// All tables except the RSDP, before it is known where they will be.
struct Tables {
    content: Vec<u8>,
    /// The offsets and widths of the fields that point to a table. They contain its offset
    /// instead of its address.
    pointers: Vec<(usize, usize)>,
    /// The tables with such fields. Their checksums are still zero.
    without_checksum: Vec<Range<usize>>,
    /// The offset of the XSDT.
    xsdt: usize,
}

impl Tables {
    fn new(apic_ids: &[u32], map: &AddressMap, has_generation_id: bool) -> Self {
        let mut tables = Self {
            content: Vec::new(),
            pointers: Vec::new(),
            without_checksum: Vec::new(),
            xsdt: 0,
        };
        let facs = tables.add(&facs(), &[]);
        let dsdt = tables.add(&dsdt(map, has_generation_id), &[]);
        let fadt = fadt(facs as u32, dsdt as u32, apic_ids.len());
        let listed = [
            tables.add(&fadt, &FADT_POINTERS),
            tables.add(&madt(apic_ids), &[]),
            tables.add(&mcfg(), &[]),
        ];
        let entries: [_; 3] = std::array::from_fn(|i| (HEADER_LEN + i * 8, 8));
        tables.xsdt = tables.add(&xsdt(&listed), &entries);
        tables
    }

    /// Adds a table and returns its offset. `pointers` are the fields that contain offsets of
    /// other tables.
    fn add(&mut self, table: &[u8], pointers: &[(usize, usize)]) -> usize {
        let start = self.content.len().next_multiple_of(ALIGNMENT);
        self.content.resize(start, 0);
        self.content.extend(table);
        if !pointers.is_empty() {
            let pointers = pointers
                .iter()
                .map(|&(offset, width)| (start + offset, width));
            self.pointers.extend(pointers);
            self.content[start + CHECKSUM] = 0;
            self.without_checksum.push(start..self.content.len());
        }
        start
    }

    /// The tables for this address. This does the same as the commands for firmware.
    fn at(self, start: u64) -> Vec<u8> {
        let mut content = self.content;
        for (offset, width) in self.pointers {
            let field = &mut content[offset..offset + width];
            let mut target = [0; 8];
            target[..width].copy_from_slice(field);
            let target = start + u64::from_le_bytes(target);
            field.copy_from_slice(&target.to_le_bytes()[..width]);
        }
        for table in self.without_checksum {
            let table = &mut content[table];
            table[CHECKSUM] = checksum(table);
        }
        content
    }
}

/// The byte that makes the sum of all bytes zero.
fn checksum(data: &[u8]) -> u8 {
    data.iter()
        .fold(0u8, |sum, b| sum.wrapping_add(*b))
        .wrapping_neg()
}

fn rsdp(xsdt: u64) -> [u8; RSDP_LEN] {
    let mut rsdp = [0; RSDP_LEN];
    let mut put = |offset: usize, data: &[u8]| {
        rsdp[offset..offset + data.len()].copy_from_slice(data);
    };
    put(0, b"RSD PTR ");
    put(9, OEM_ID);
    put(15, &[2]); // revision
    put(20, &(RSDP_LEN as u32).to_le_bytes());
    put(24, &xsdt.to_le_bytes());
    rsdp[8] = checksum(&rsdp[..20]);
    rsdp[32] = checksum(&rsdp);
    rsdp
}

/// A table with the common header.
fn table(signature: &[u8; 4], revision: u8, content: &[u8]) -> Vec<u8> {
    let mut table = Vec::with_capacity(HEADER_LEN + content.len());
    table.extend(signature);
    table.extend(((HEADER_LEN + content.len()) as u32).to_le_bytes());
    table.extend([revision, 0]); // revision, checksum
    table.extend(OEM_ID);
    table.extend(OEM_TABLE_ID);
    table.extend(1u32.to_le_bytes());
    table.extend(CREATOR_ID);
    table.extend(1u32.to_le_bytes());
    table.extend(content);
    table[CHECKSUM] = checksum(&table);
    table
}

fn xsdt(tables: &[usize]) -> Vec<u8> {
    let addresses: Vec<_> = tables.iter().map(|&t| (t as u64).to_le_bytes()).collect();
    table(b"XSDT", 1, addresses.as_flattened())
}

/// Memory that the guest shares with firmware. It has no checksum, because the guest
/// can write to it.
fn facs() -> [u8; 64] {
    let mut facs = [0; 64];
    facs[..4].copy_from_slice(b"FACS");
    facs[4] = 64; // length
    facs[32] = 2; // version
    facs
}

/// The offsets and widths of the addresses in the FADT: of the FACS, and two of the DSDT.
/// Because of the short ones, all tables have to be below 4 GiB.
const FADT_POINTERS: [(usize, usize); 3] = [(36, 4), (40, 4), (140, 8)];

/// The fixed hardware (S-A1, S-A2).
///
/// Registers that do not exist have the address 0, such as the SMI command port, because the
/// machine is always in ACPI mode.
fn fadt(facs: u32, dsdt: u32, vcpus: usize) -> Vec<u8> {
    const LEN: usize = 276;
    // Boot architecture flags: ISA devices such as COM1 can exist, but no VGA. The
    // flag for a keyboard controller is not set either. The guest must not control ASPM
    // (bit 4), because the host manages the only links that are real.
    const BOOT_ARCHITECTURE: u16 = 1 << 0 | 1 << 2 | 1 << 4;
    // WBINVD works, C1 works on all processors, and the fixed registers have no sleep
    // button and no RTC event. They have a power button, because bit 4 is not set. The PM
    // timer has 32 bits instead of 24 (bit 8), and there is a reset register (bit 10).
    const FLAGS: u32 = 1 << 0 | 1 << 2 | 1 << 5 | 1 << 6 | 1 << 8 | 1 << 10;
    // FORCE_APIC_CLUSTER_MODEL: more than 8 vCPUs do not fit into the flat model.
    const CLUSTER_MODEL: u32 = 1 << 18;
    // Latencies above 100 and 1000 mean that C2 and C3 do not exist.
    const NO_C2: u16 = 101;
    const NO_C3: u16 = 1001;
    // Sizes of the accesses to registers.
    const BYTE_ACCESS: u8 = 1;
    const WORD_ACCESS: u8 = 2;
    const DWORD_ACCESS: u8 = 3;

    // The offsets include the header, as in the specification.
    let mut fadt = [0; LEN];
    let mut put = |offset: usize, data: &[u8]| {
        fadt[offset..offset + data.len()].copy_from_slice(data);
    };
    put(36, &facs.to_le_bytes());
    put(40, &dsdt.to_le_bytes());
    put(46, &u16::from(SCI_INPUT).to_le_bytes());
    put(56, &u32::from(PM1_EVENT).to_le_bytes());
    put(64, &u32::from(PM1_CONTROL).to_le_bytes());
    put(76, &u32::from(PM_TIMER).to_le_bytes());
    put(80, &u32::from(EVENT_BLOCK).to_le_bytes());
    put(88, &[PM1_EVENT_LEN, PM1_CONTROL_LEN]);
    put(91, &[pm_timer::LEN, EVENT_BLOCK_LEN]);
    put(96, &NO_C2.to_le_bytes());
    put(98, &NO_C3.to_le_bytes());
    put(108, &[rtc::CENTURY]);
    put(109, &BOOT_ARCHITECTURE.to_le_bytes());
    let cluster_model = if vcpus > 8 { CLUSTER_MODEL } else { 0 };
    put(112, &(FLAGS | cluster_model).to_le_bytes());
    put(116, &port_registers(RESET_PORT, 1, BYTE_ACCESS));
    put(128, &[RESET_VALUE]);
    put(131, &[3]); // minor version
    put(140, &u64::from(dsdt).to_le_bytes());
    put(148, &port_registers(PM1_EVENT, PM1_EVENT_LEN, WORD_ACCESS));
    let control = port_registers(PM1_CONTROL, PM1_CONTROL_LEN, WORD_ACCESS);
    put(172, &control);
    put(208, &port_registers(PM_TIMER, pm_timer::LEN, DWORD_ACCESS));
    put(
        220,
        &port_registers(EVENT_BLOCK, EVENT_BLOCK_LEN, BYTE_ACCESS),
    );
    table(b"FACP", 6, &fadt[HEADER_LEN..])
}

/// A generic address structure for `len` bytes of registers.
fn port_registers(port: u16, len: u8, access_size: u8) -> [u8; 12] {
    const IO_SPACE: u8 = 1;
    let mut address = [0; 12];
    address[..4].copy_from_slice(&[IO_SPACE, len * 8, 0, access_size]);
    address[4..6].copy_from_slice(&port.to_le_bytes());
    address
}

/// The AML code: the values that turn the power off, the PCI root, the real-time clock and
/// the VM Generation ID. The other sleep states are not offered (S-A5).
fn dsdt(map: &AddressMap, has_generation_id: bool) -> Vec<u8> {
    const PCI_EXPRESS_ROOT: u16 = 0x0a08;
    const PCI_ROOT: u16 = 0x0a03;
    const RESERVED_RESOURCES: u16 = 0x0c02;
    const REAL_TIME_CLOCK: u16 = 0x0b00;

    let sleep_type = || aml::integer(SLEEP_TYPE_S5.into());
    let s5 = aml::package([sleep_type(), sleep_type(), aml::integer(0), aml::integer(0)]);

    // The root uses the configuration ports itself and passes the windows on. Exactly
    // the addresses in the windows can hold BARs (S-E4).
    let windows = map.pci_windows();
    let mut resources = vec![
        aml::window(Window::Buses, PCI_BUSES),
        aml::ports(CONFIG_PORTS, CONFIG_PORTS_LEN),
        aml::window(Window::Ports, windows.ports),
    ];
    let memory = windows.memory_32.into_iter().chain(windows.memory_64);
    // Not marked as prefetchable, because only prefetchable BARs could then be there.
    resources.extend(memory.map(|range| aml::window(Window::Memory, range)));
    let root = aml::device(
        b"PCI0",
        &[
            aml::name(b"_HID", &aml::pnp_id(PCI_EXPRESS_ROOT)),
            aml::name(b"_CID", &aml::pnp_id(PCI_ROOT)),
            aml::name(b"_UID", &aml::integer(0)),
            aml::name(b"_CRS", &aml::resources(&resources)),
        ],
    );
    // The PCI Firmware Specification wants MMCONFIG to be reserved outside the root. The
    // addresses that nothing may use have no other device to belong to (S-A3).
    let unusable = map.regions().filter(|r| r.kind == RegionKind::HostReserved);
    let reserved = [PCI_CONFIG].into_iter().chain(unusable.map(|r| r.range));
    let reserved: Vec<_> = reserved.map(aml::fixed_memory).collect();
    let reserved = aml::device(
        b"RES0",
        &[
            aml::name(b"_HID", &aml::pnp_id(RESERVED_RESOURCES)),
            aml::name(b"_UID", &aml::integer(1)),
            aml::name(b"_CRS", &aml::resources(&reserved)),
        ],
    );
    // Without an interrupt here, guests know that there are no alarms. If the clock were
    // missing, Linux would assume interrupt 8.
    let clock = [aml::ports(rtc::PORT, rtc::PORTS)];
    let clock = aml::device(
        b"RTC0",
        &[
            aml::name(b"_HID", &aml::pnp_id(REAL_TIME_CLOCK)),
            aml::name(b"_CRS", &aml::resources(&clock)),
        ],
    );
    let mut devices = vec![root, reserved, clock];
    let mut events = Vec::new();
    if has_generation_id {
        devices.push(generation_id());
        events.push(aml::scope(
            b"_GPE",
            &[aml::method(
                &event_method(GeneralEvent::GenerationId),
                &[aml::notify(b"_SB_", GENERATION_ID, vmgenid::CHANGED)],
            )],
        ));
    }
    let code = [
        aml::name(b"_S5_", &s5),
        aml::scope(b"_SB_", &devices),
        events.concat(),
    ];
    // Revision 2 makes integers 64 bits wide.
    table(b"DSDT", 2, &code.concat())
}

const GENERATION_ID: &[u8; 4] = b"VGEN";

/// Tells where the VM Generation ID is (S-A7).
fn generation_id() -> Vec<u8> {
    let address = vmgenid::ADDRESS;
    let [low, high] = [address & 0xffff_ffff, address >> 32].map(aml::integer);
    aml::device(
        GENERATION_ID,
        &[
            aml::name(b"_HID", &aml::string("VMGENCTR")),
            // Its specification wants both.
            aml::name(b"_CID", &aml::string("VM_Gen_Counter")),
            aml::name(b"_DDN", &aml::string("VM_Gen_Counter")),
            aml::name(b"ADDR", &aml::package([low, high])),
        ],
    )
}

/// The name of the method that the guest runs after an event. With an `E`, the guest clears
/// the event before it runs the method. If the event happens again meanwhile, the method
/// therefore runs again. With an `L`, the guest would clear the second one unseen.
fn event_method(event: GeneralEvent) -> [u8; 4] {
    const DIGITS: &[u8; 16] = b"0123456789ABCDEF";
    let number = usize::from(event as u8);
    [b'_', b'E', DIGITS[number >> 4], DIGITS[number & 0xf]]
}

/// The position of MMCONFIG and the buses in it (S-E1).
fn mcfg() -> Vec<u8> {
    let mut content = vec![0; 8]; // reserved
    content.extend(PCI_CONFIG.start().to_le_bytes());
    let last_bus = (PCI_BUSES.end() - 1) as u8;
    content.extend([0, 0, PCI_BUSES.start() as u8, last_bus]); // segment 0
    content.extend([0; 4]); // reserved
    table(b"MCFG", 1, &content)
}

/// The interrupt controllers. It must match the hardware (S-A3).
fn madt(apic_ids: &[u32]) -> Vec<u8> {
    const ENABLED: u32 = 1;
    let mut content = Vec::new();
    content.extend((LAPIC.start() as u32).to_le_bytes());
    content.extend(0u32.to_le_bytes()); // flags: there is no 8259 PIC
    for (uid, &id) in (0u32..).zip(apic_ids) {
        // The short form has 8 bits, and 255 means all processors.
        match (u8::try_from(uid), u8::try_from(id)) {
            (Ok(uid @ ..=254), Ok(id @ ..=254)) => {
                content.extend([0, 8, uid, id]);
                content.extend(ENABLED.to_le_bytes());
            }
            _ => {
                content.extend([9, 16, 0, 0]);
                content.extend(id.to_le_bytes());
                content.extend(ENABLED.to_le_bytes());
                content.extend(uid.to_le_bytes());
            }
        }
    }
    // The only IOAPIC. Its first input has GSI 0, and ISA interrupt n is input n. There
    // is no PIT, which would be at input 2 instead of 0.
    content.extend([1, 12, ioapic::RESET_ID, 0]);
    content.extend((IOAPIC.start() as u32).to_le_bytes());
    content.extend(0u32.to_le_bytes());
    // The SCI is active low and level-triggered. The other ISA interrupts have the
    // default polarity and trigger, so they need no override.
    content.extend([2, 10, 0, SCI_INPUT]);
    content.extend(u32::from(SCI_INPUT).to_le_bytes());
    content.extend(0b1111u16.to_le_bytes());
    // LINT1 is the NMI input of every LAPIC, with the default polarity and trigger.
    content.extend([4, 6, 0xff, 0, 0, 1]);
    table(b"APIC", 5, &content)
}

#[cfg(test)]
mod tests {
    use super::*;

    mod firmware;

    fn sum(data: &[u8]) -> u8 {
        data.iter().fold(0, |sum, b| sum.wrapping_add(*b))
    }

    /// The table at a guest physical address, after checking its length and sum.
    fn table_at(tables: &[u8], address: &[u8]) -> Vec<u8> {
        let address = u64::from_le_bytes(address.try_into().unwrap());
        let table = &tables[(address - START) as usize..];
        let len = u32::from_le_bytes(table[4..8].try_into().unwrap());
        let table = &table[..len as usize];
        assert_eq!(sum(table), 0);
        table.to_vec()
    }

    fn map() -> AddressMap {
        AddressMap::direct_boot(2 << 20, 46).unwrap()
    }

    fn number(data: &[u8]) -> u64 {
        let mut bytes = [0; 8];
        bytes[..data.len()].copy_from_slice(data);
        u64::from_le_bytes(bytes)
    }

    /// The tables that the XSDT lists, found in the way a guest finds them.
    fn listed_tables(tables: &[u8]) -> Vec<Vec<u8>> {
        assert_eq!(tables[..8], *b"RSD PTR ");
        assert_eq!(tables[15], 2);
        assert_eq!(number(&tables[20..24]), 36);
        assert_eq!(sum(&tables[..20]), 0);
        assert_eq!(sum(&tables[..36]), 0);
        let xsdt = table_at(tables, &tables[24..32]);
        assert_eq!(xsdt[..4], *b"XSDT");
        let entries = xsdt[36..].chunks(8);
        entries.map(|entry| table_at(tables, entry)).collect()
    }

    #[test]
    fn the_xsdt_lists_all_tables() {
        let tables = listed_tables(&tables(&[0], &map(), true));
        let signatures: Vec<_> = tables.iter().map(|t| &t[..4]).collect();
        assert_eq!(signatures, [b"FACP", b"APIC", b"MCFG"]);
    }

    #[test]
    fn madt_describes_the_interrupt_controllers() {
        let madt = madt(&[0]);
        assert_eq!(sum(&madt), 0);
        assert_eq!(madt[36..44], [0, 0, 0xe0, 0xfe, 0, 0, 0, 0]);
        assert_eq!(madt[44..52], [0, 8, 0, 0, 1, 0, 0, 0]);
        assert_eq!(madt[52..64], [1, 12, 0, 0, 0, 0, 0xc0, 0xfe, 0, 0, 0, 0]);
        assert_eq!(madt[64..74], [2, 10, 0, 9, 9, 0, 0, 0, 0x0f, 0]);
        assert_eq!(madt[74..], [4, 6, 0xff, 0, 0, 1]);
    }

    #[test]
    fn fadt_describes_the_power_management() {
        let tables = tables(&[0], &map(), true);
        let fadt = &listed_tables(&tables)[0];
        assert_eq!((fadt.len(), fadt[8], fadt[131]), (276, 6, 3));

        let facs = number(&fadt[36..40]);
        assert_eq!(facs % 64, 0);
        let facs = &tables[(facs - START) as usize..][..64];
        assert_eq!(facs[..8], *b"FACS\x40\0\0\0");
        assert_eq!(facs[32], 2);

        assert_eq!(number(&fadt[40..44]), number(&fadt[140..148]));
        let dsdt = table_at(&tables, &fadt[140..148]);
        assert_eq!(dsdt[..4], *b"DSDT");

        // Everything else that is not zero.
        let mut rest = fadt.clone();
        rest[..44].fill(0);
        rest[131] = 0;
        rest[140..148].fill(0);
        for (offset, data) in [
            (46, &[9, 0][..]),
            (56, &[0x00, 0x06, 0, 0]),
            (64, &[0x04, 0x06, 0, 0]),
            (76, &[0x08, 0x06, 0, 0]),
            (80, &[0x20, 0x06, 0, 0]),
            (88, &[4, 2, 0, 4, 4]),
            (96, &[101, 0, 0xe9, 3]),
            (108, &[0x32]),
            (109, &[0b1_0101, 0]),
            (112, &[0b110_0101, 0b101, 0, 0]),
            (116, &[1, 8, 0, 1, 0xf9, 0x0c, 0, 0, 0, 0, 0, 0]),
            (128, &[0x0f]),
            (148, &[1, 32, 0, 2, 0x00, 0x06, 0, 0, 0, 0, 0, 0]),
            (172, &[1, 16, 0, 2, 0x04, 0x06, 0, 0, 0, 0, 0, 0]),
            (208, &[1, 32, 0, 3, 0x08, 0x06, 0, 0, 0, 0, 0, 0]),
            (220, &[1, 32, 0, 1, 0x20, 0x06, 0, 0, 0, 0, 0, 0]),
        ] {
            let field = &mut rest[offset..offset + data.len()];
            assert_eq!(field, data, "offset {offset}");
            field.fill(0);
        }
        assert_eq!(rest, [0; 276]);
    }

    #[test]
    fn more_than_8_vcpus_need_the_cluster_model() {
        let flags = |vcpus| {
            let ids: Vec<_> = (0..vcpus).collect();
            number(&listed_tables(&tables(&ids, &map(), true))[0][112..116])
        };
        assert_eq!(flags(8), 0x565);
        assert_eq!(flags(9), 0x4_0565);
    }

    #[test]
    fn madt_lists_every_vcpu() {
        let ids: Vec<_> = (0..255).collect();
        let madt = madt(&ids);
        assert_eq!(sum(&madt), 0);
        let entries = madt[44..].chunks(8).take(255);
        for (id, entry) in entries.enumerate() {
            let id = id as u8;
            assert_eq!(entry, [0, 8, id, id, 1, 0, 0, 0]);
        }
        assert_eq!(madt[44 + 255 * 8], 1, "the IOAPIC follows");
    }

    #[test]
    fn mcfg_describes_mmconfig() {
        let mcfg = mcfg();
        assert_eq!(sum(&mcfg), 0);
        assert_eq!((mcfg.len(), mcfg[8]), (60, 1));
        assert_eq!(mcfg[36..44], [0; 8]);
        assert_eq!(number(&mcfg[44..52]), 0xe000_0000);
        assert_eq!(mcfg[52..], [0, 0, 0, 0xff, 0, 0, 0, 0]);
    }

    #[test]
    fn dsdt_describes_the_power_off_state_and_the_devices() {
        let dsdt = dsdt(&map(), false);
        assert_eq!(sum(&dsdt), 0);
        let code = [
            &b"\x08_S5_\x12\x06\x04\0\0\0\0"[..],
            b"\x10\x46\x12\\_SB_",
            b"\x5b\x82\x4c\x09PCI0",
            b"\x08_HID\x0c\x41\xd0\x0a\x08",
            b"\x08_CID\x0c\x41\xd0\x0a\x03",
            b"\x08_UID\x00",
            b"\x08_CRS\x11\x46\x07\x0a\x72",
            // Buses 0 to 0xFF.
            b"\x88\x0d\0\x02\x0c\0\0\0\0\0\xff\0\0\0\0\x01",
            b"\x47\x01\xf8\x0c\xf8\x0c\x01\x08",
            // Ports 0x1000 to 0xFFFF.
            b"\x88\x0d\0\x01\x0c\x03\0\0\0\x10\xff\xff\0\0\0\xf0",
            // Memory from 0xC0000000 to 0xDFFFFFFF.
            b"\x87\x17\0\0\x0c\x01\0\0\0\0\0\0\0\xc0",
            b"\xff\xff\xff\xdf\0\0\0\0\0\0\0\x20",
            // Memory from 0x300000000000 to 0x3FFFFFFEFFFF.
            b"\x8a\x2b\0\0\x0c\x01\0\0\0\0\0\0\0\0",
            b"\0\0\0\0\0\x30\0\0\xff\xff\xfe\xff\xff\x3f\0\0",
            b"\0\0\0\0\0\0\0\0\0\0\xff\xff\xff\x0f\0\0",
            b"\x79\0",
            b"\x5b\x82\x4b\x05RES0",
            b"\x08_HID\x0c\x41\xd0\x0c\x02",
            b"\x08_UID\x01",
            b"\x08_CRS\x11\x3f\x0a\x3c",
            b"\x86\x09\0\x01\0\0\0\xe0\0\0\0\x10",
            // 12 GiB from 0xFD00000000.
            b"\x8a\x2b\0\0\x0d\x01\0\0\0\0\0\0\0\0",
            b"\0\0\0\0\xfd\0\0\0\xff\xff\xff\xff\xff\0\0\0",
            b"\0\0\0\0\0\0\0\0\0\0\0\0\x03\0\0\0",
            b"\x79\0",
            b"\x5b\x82\x22RTC0",
            b"\x08_HID\x0c\x41\xd0\x0b\x00",
            b"\x08_CRS\x11\x0d\x0a\x0a",
            b"\x47\x01\x70\x00\x70\x00\x01\x02",
            b"\x79\0",
        ];
        assert_eq!(dsdt[36..], code.concat());
    }

    #[test]
    fn dsdt_describes_the_generation_id() {
        let (without, with) = (dsdt(&map(), false), dsdt(&map(), true));
        assert_eq!(sum(&with), 0);
        let device = [
            &b"\x5b\x82\x4d\x04VGEN"[..],
            b"\x08_HID\x0dVMGENCTR\0",
            b"\x08_CID\x0dVM_Gen_Counter\0",
            b"\x08_DDN\x0dVM_Gen_Counter\0",
            b"\x08ADDR\x12\x08\x02\x0c\x10\xf0\x0d\0\0",
        ];
        let device = device.concat();
        let events = b"\x10\x1a\\_GPE\x14\x13_E00\0\x86\\\x2e_SB_VGEN\x0a\x80";
        assert_eq!(with.len(), without.len() + device.len() + events.len());
        let (before, end) = with.split_at(with.len() - events.len());
        assert_eq!(end, events);
        // The new device is the last one of the scope.
        assert_eq!(before[before.len() - device.len()..], device);
    }

    #[test]
    fn large_apic_ids_use_the_x2apic_form() {
        let madt = madt(&[254, 255]);
        assert_eq!(madt[44..52], [0, 8, 0, 254, 1, 0, 0, 0]);
        assert_eq!(
            madt[52..68],
            [9, 16, 0, 0, 255, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0]
        );
    }
}
