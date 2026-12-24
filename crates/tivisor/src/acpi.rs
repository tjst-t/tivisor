//! ACPI tables for guests without firmware (S-K3, S-A1).
//!
//! They describe only hardware that exists: the interrupt controllers and the power
//! management. The layouts come from the ACPI specification, chapter 5.2, and the
//! encoding of the DSDT from chapter 20.

use crate::address_map::{IOAPIC, LAPIC};
use crate::ioapic;
use crate::power::{
    PM1_CONTROL, PM1_CONTROL_LEN, PM1_EVENT, PM1_EVENT_LEN, SCI_INPUT, SLEEP_TYPE_S5,
};

/// Where the tables are. Guests search this range for the RSDP, on 16-byte
/// boundaries.
pub(crate) const START: u64 = 0xe_0000;

const OEM_ID: &[u8; 6] = b"TIVISR";
const OEM_TABLE_ID: &[u8; 8] = b"TIVISOR ";
const CREATOR_ID: &[u8; 4] = b"TIVI";
const HEADER_LEN: usize = 36;
const RSDP_LEN: usize = 36;

/// Builds the tables for vCPUs with these APIC IDs. The result belongs at [`START`]
/// and begins with the RSDP.
pub(crate) fn tables(apic_ids: &[u32]) -> Vec<u8> {
    let mut tables = vec![0; RSDP_LEN];
    // Returns the address of the table. The FACS needs the alignment.
    let mut add = |table: &[u8]| {
        tables.resize(tables.len().next_multiple_of(64), 0);
        let address = START as u32 + tables.len() as u32;
        tables.extend(table);
        address
    };
    let facs = add(&facs());
    let dsdt = add(&dsdt());
    let listed = [add(&fadt(facs, dsdt)), add(&madt(apic_ids))];
    let xsdt = add(&xsdt(&listed));
    tables[..RSDP_LEN].copy_from_slice(&rsdp(xsdt));
    tables
}

/// The byte that makes the sum of all bytes zero.
fn checksum(data: &[u8]) -> u8 {
    data.iter()
        .fold(0u8, |sum, b| sum.wrapping_add(*b))
        .wrapping_neg()
}

fn rsdp(xsdt: u32) -> [u8; RSDP_LEN] {
    let mut rsdp = [0; RSDP_LEN];
    let mut put = |offset: usize, data: &[u8]| {
        rsdp[offset..offset + data.len()].copy_from_slice(data);
    };
    put(0, b"RSD PTR ");
    put(9, OEM_ID);
    put(15, &[2]); // revision
    put(20, &(RSDP_LEN as u32).to_le_bytes());
    put(24, &u64::from(xsdt).to_le_bytes());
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
    table[9] = checksum(&table);
    table
}

fn xsdt(tables: &[u32]) -> Vec<u8> {
    let addresses: Vec<_> = tables.iter().map(|&t| u64::from(t).to_le_bytes()).collect();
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

/// The fixed hardware (S-A1, S-A2).
///
/// Registers that do not exist have the address 0: the SMI command port, because the
/// machine is always in ACPI mode, the PM timer and the general-purpose events.
fn fadt(facs: u32, dsdt: u32) -> Vec<u8> {
    const LEN: usize = 276;
    // Boot architecture flags: ISA devices such as COM1 can exist, but no VGA, no ASPM
    // and no RTC. The flag for a keyboard controller is not set either.
    const BOOT_ARCHITECTURE: u16 = 1 << 0 | 1 << 2 | 1 << 4 | 1 << 5;
    // WBINVD works, C1 works on all processors, and the fixed registers have no sleep
    // button and no RTC event. They have a power button, because bit 4 is not set.
    const FLAGS: u32 = 1 << 0 | 1 << 2 | 1 << 5 | 1 << 6;
    // Latencies above 100 and 1000 mean that C2 and C3 do not exist.
    const NO_C2: u16 = 101;
    const NO_C3: u16 = 1001;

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
    put(88, &[PM1_EVENT_LEN, PM1_CONTROL_LEN]);
    put(96, &NO_C2.to_le_bytes());
    put(98, &NO_C3.to_le_bytes());
    put(109, &BOOT_ARCHITECTURE.to_le_bytes());
    put(112, &FLAGS.to_le_bytes());
    put(131, &[3]); // minor version
    put(140, &u64::from(dsdt).to_le_bytes());
    put(148, &port_registers(PM1_EVENT, PM1_EVENT_LEN));
    put(172, &port_registers(PM1_CONTROL, PM1_CONTROL_LEN));
    table(b"FACP", 6, &fadt[HEADER_LEN..])
}

/// A generic address structure for registers that are accessed as 16-bit words.
fn port_registers(port: u16, len: u8) -> [u8; 12] {
    const IO_SPACE: u8 = 1;
    const WORD_ACCESS: u8 = 2;
    let mut address = [0; 12];
    address[..4].copy_from_slice(&[IO_SPACE, len * 8, 0, WORD_ACCESS]);
    address[4..6].copy_from_slice(&port.to_le_bytes());
    address
}

/// The AML code. It only defines `Name (_S5, Package {type, type, 0, 0})`, the values
/// that turn the power off. The other sleep states are not offered (S-A5).
fn dsdt() -> Vec<u8> {
    const NAME: u8 = 0x08;
    const PACKAGE: u8 = 0x12;
    const BYTE: u8 = 0x0a;
    const ZERO: u8 = 0x00;
    let mut code = vec![NAME];
    code.extend(b"_S5_");
    // The length counts itself and everything after it. The package has 4 elements.
    code.extend([PACKAGE, 8, 4]);
    code.extend([BYTE, SLEEP_TYPE_S5, BYTE, SLEEP_TYPE_S5, ZERO, ZERO]);
    // Revision 2 makes integers 64 bits wide.
    table(b"DSDT", 2, &code)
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
    fn the_xsdt_lists_the_fadt_and_the_madt() {
        let tables = listed_tables(&tables(&[0]));
        let signatures: Vec<_> = tables.iter().map(|t| &t[..4]).collect();
        assert_eq!(signatures, [b"FACP", b"APIC"]);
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
        let tables = tables(&[0]);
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
            (88, &[4, 2]),
            (96, &[101, 0, 0xe9, 3]),
            (109, &[0b11_0101, 0]),
            (112, &[0b110_0101, 0, 0, 0]),
            (148, &[1, 32, 0, 2, 0x00, 0x06, 0, 0, 0, 0, 0, 0]),
            (172, &[1, 16, 0, 2, 0x04, 0x06, 0, 0, 0, 0, 0, 0]),
        ] {
            let field = &mut rest[offset..offset + data.len()];
            assert_eq!(field, data, "offset {offset}");
            field.fill(0);
        }
        assert_eq!(rest, [0; 276]);
    }

    #[test]
    fn dsdt_offers_only_the_power_off_state() {
        let mut code = *b"\x08_S5_\x12\x08\x04\x0a?\x0a?\0\0";
        code[9] = SLEEP_TYPE_S5;
        code[11] = SLEEP_TYPE_S5;
        assert_eq!(dsdt()[36..], code);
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
