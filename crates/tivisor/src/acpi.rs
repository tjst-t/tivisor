//! ACPI tables for guests without firmware (S-K3, S-A1).
//!
//! Only the tables that describe existing hardware are present: the interrupt
//! controllers. Linux needs them even with one vCPU, because it does not use the
//! LAPIC timer of a machine that describes no LAPIC. The layouts come from the ACPI
//! specification, chapter 5.2.

use crate::address_map::{IOAPIC, LAPIC};
use crate::ioapic;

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
    let xsdt_offset = RSDP_LEN.next_multiple_of(16);
    let madt_offset = (xsdt_offset + HEADER_LEN + size_of::<u64>()).next_multiple_of(16);
    let address = |offset: usize| (START + offset as u64).to_le_bytes();

    let mut tables = rsdp(address(xsdt_offset));
    tables.resize(xsdt_offset, 0);
    tables.extend(table(b"XSDT", 1, &address(madt_offset)));
    tables.resize(madt_offset, 0);
    tables.extend(madt(apic_ids));
    tables
}

/// The byte that makes the sum of all bytes zero.
fn checksum(data: &[u8]) -> u8 {
    data.iter()
        .fold(0u8, |sum, b| sum.wrapping_add(*b))
        .wrapping_neg()
}

fn rsdp(xsdt: [u8; 8]) -> Vec<u8> {
    let mut rsdp = Vec::with_capacity(RSDP_LEN);
    rsdp.extend(b"RSD PTR ");
    rsdp.push(0); // checksum of the first 20 bytes
    rsdp.extend(OEM_ID);
    rsdp.push(2); // revision
    rsdp.extend([0; 4]); // no RSDT
    rsdp.extend((RSDP_LEN as u32).to_le_bytes());
    rsdp.extend(xsdt);
    rsdp.extend([0; 4]); // checksum of everything, reserved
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
    // The only IOAPIC. Its first input has GSI 0. ISA interrupt n is input n and has
    // the default polarity and trigger, so no input needs an override. There is no PIT,
    // which would be at input 2 instead of 0.
    content.extend([1, 12, ioapic::RESET_ID, 0]);
    content.extend((IOAPIC.start() as u32).to_le_bytes());
    content.extend(0u32.to_le_bytes());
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

    #[test]
    fn madt_is_reachable_from_the_rsdp() {
        let tables = tables(&[0]);
        assert_eq!(tables[..8], *b"RSD PTR ");
        assert_eq!(sum(&tables[..20]), 0);
        assert_eq!(sum(&tables[..36]), 0);
        let xsdt = table_at(&tables, &tables[24..32]);
        assert_eq!(xsdt[..4], *b"XSDT");
        assert_eq!(xsdt.len(), 44, "one entry");
        let madt = table_at(&tables, &xsdt[36..]);
        assert_eq!(madt[..4], *b"APIC");
        assert_eq!(madt[36..44], [0, 0, 0xe0, 0xfe, 0, 0, 0, 0]);
        assert_eq!(madt[44..52], [0, 8, 0, 0, 1, 0, 0, 0]);
        assert_eq!(madt[52..64], [1, 12, 0, 0, 0, 0, 0xc0, 0xfe, 0, 0, 0, 0]);
        assert_eq!(madt[64..], [4, 6, 0xff, 0, 0, 1]);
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
