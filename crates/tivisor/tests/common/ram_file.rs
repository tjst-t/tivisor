//! The file with the RAM of a saved VM (`docs/spec/01-vm-execution/04-saved-state.md`).

#![allow(dead_code, reason = "no test file uses everything")]

use std::fs::File;
use std::os::unix::fs::FileExt;

/// Where the file has these bytes of the guest.
fn place(file: &File, address: u64, len: usize) -> u64 {
    let mut header = [0; 4096];
    file.read_exact_at(&mut header, 0).unwrap();
    // The ranges: address, length, place in the file.
    let mut ranges = header[40..].as_chunks::<8>().0.as_chunks::<3>().0.iter();
    let place = ranges.find_map(|range| {
        let [start, range_len, place] = range.map(u64::from_le_bytes);
        let is_inside = start <= address && address + len as u64 <= start + range_len;
        is_inside.then(|| place + address - start)
    });
    place.unwrap()
}

/// Reads from this address of the guest.
pub fn read(file: &File, address: u64, data: &mut [u8]) {
    let place = place(file, address, data.len());
    file.read_exact_at(data, place).unwrap();
}

/// As if the guest had written this before the save.
pub fn write(file: &File, address: u64, data: &[u8]) {
    let place = place(file, address, data.len());
    file.write_all_at(data, place).unwrap();
}
