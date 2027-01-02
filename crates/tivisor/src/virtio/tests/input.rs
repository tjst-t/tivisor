//! Random requests of a driver that is nearly right: the RAM, the rings and the chains of
//! descriptors, as the specification describes them (S-Q6, and the split virtqueue of the virtio
//! standard).
//!
//! [`parse`] is a second implementation, which shares nothing with `virtqueue`. But the following is
//! the same code or the same value as in the product, so a mistake there stays hidden here:
//!
//! - How a guest address becomes an address of the host (`GuestMemory`, only for the accesses of the
//!   guest and for the comparison). The RAM has only one range here. `virtqueue/tests/random.rs`
//!   has several.
//! - The offsets of the registers of a device, which the helpers of `virtio/tests.rs` use.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::os::fd::AsRawFd;

use super::*;
use crate::input_tests::Case;
use crate::virtqueue::Random;

/// The RAM of the machines in `virtio/tests.rs`.
pub(super) const RAM_END: u64 = 64 << 20;
/// Headers and indirect tables.
const SMALL: Range<u64> = 0x20_0000..0x24_0000;
/// The same as address and length.
pub(super) const SMALL_PLACE: (u64, u64) = (SMALL.start, SMALL.end - SMALL.start);
/// Buffers for data.
const LARGE: Range<u64> = 0x24_0000..0x40_0000;

const NEXT: u16 = 1;
const WRITE: u16 = 2;
const INDIRECT: u16 = 4;
/// What a device must accept at most in an indirect table (S-Q6).
const MAX_TABLE: u64 = 1024;

const PAGE: u64 = 4096;

/// The RAM of the guest, and what it has to contain.
pub(super) struct Ram {
    memory: Arc<GuestMemory>,
    /// The others are zero.
    pages: BTreeMap<u64, Box<[u8; PAGE as usize]>>,
    /// Two bytes at each of these addresses can change at any time.
    unstable: Vec<u64>,
    /// What the device has written since the last look at the record of changed pages.
    written: BTreeSet<u64>,
}

/// Copies what is really in the RAM. Without optimization, this is much faster than the function
/// of the product. The caller must not compare what the device can write in the meantime.
#[track_caller]
pub(super) fn copy(memory: &GuestMemory, address: u64, data: &mut [u8]) {
    let (range, host) = memory.host_addresses().next().unwrap();
    let end = address.checked_add(data.len() as u64);
    assert!(range.start() <= address && end.is_some_and(|end| end <= range.end()));
    // SAFETY: the range is mapped as long as `memory` exists, and the place is in it. Nobody has
    // a reference to the RAM.
    unsafe {
        let from = (host as *const u8).add((address - range.start()) as usize);
        std::ptr::copy_nonoverlapping(from, data.as_mut_ptr(), data.len());
    }
}

impl Ram {
    pub(super) fn new(memory: &Arc<GuestMemory>) -> Self {
        let ranges = memory
            .host_addresses()
            .map(|(range, _)| (range.start(), range.end()));
        assert!(ranges.eq([(0, RAM_END)]));
        Self {
            memory: Arc::clone(memory),
            pages: BTreeMap::new(),
            unstable: Vec::new(),
            written: BTreeSet::new(),
        }
    }

    /// Forgets which pages the device has changed until now.
    pub(super) fn forget_changes(&mut self) {
        self.written.clear();
        self.memory.start_recording();
        self.memory.take_changed_pages();
    }

    /// The record must have all pages that the device has written, and no others, except for those
    /// with the places of `possible`.
    #[track_caller]
    pub(super) fn check_changes(&mut self, possible: &[(u64, u64)]) {
        let mut recorded = BTreeSet::new();
        for changed in self.memory.take_changed_pages() {
            recorded.extend(changed.addresses().map(|address| address / PAGE));
        }
        let written = std::mem::take(&mut self.written);
        let missing: Vec<_> = written.difference(&recorded).collect();
        assert!(missing.is_empty(), "no record of the pages {missing:x?}");
        let pages = |&(address, len): &(u64, u64)| match len {
            0 => 0..0,
            _ => address / PAGE..(address + len - 1) / PAGE + 1,
        };
        let mut possible: BTreeSet<_> = possible.iter().flat_map(pages).collect();
        possible.extend(self.unstable.iter().map(|address| address / PAGE));
        let others = recorded.difference(&written);
        let others: Vec<_> = others.filter(|page| !possible.contains(page)).collect();
        assert!(others.is_empty(), "the pages {others:x?} have not changed");
    }

    /// The device does not use any ring now.
    pub(super) fn forget_rings(&mut self) {
        self.unstable.clear();
    }

    pub(super) fn memory(&self) -> &GuestMemory {
        &self.memory
    }

    /// Whether all bytes are RAM. An address that overflows never is, and a length of 0 always is
    /// if the address does not overflow.
    pub(super) fn contains(address: u64, len: u64) -> bool {
        let end = address.checked_add(len);
        end.is_some_and(|end| len == 0 || end <= RAM_END)
    }

    pub(super) fn read(&self, address: u64, data: &mut [u8]) {
        let mut done = 0;
        while done < data.len() {
            let at = address + done as u64;
            let offset = (at % PAGE) as usize;
            let len = (data.len() - done).min(PAGE as usize - offset);
            let part = &mut data[done..][..len];
            match self.pages.get(&(at / PAGE)) {
                Some(page) => part.copy_from_slice(&page[offset..][..len]),
                None => part.fill(0),
            }
            done += len;
        }
    }

    pub(super) fn bytes<const N: usize>(&self, address: u64) -> [u8; N] {
        let mut data = [0; N];
        self.read(address, &mut data);
        data
    }

    /// The device has to write this.
    pub(super) fn expect(&mut self, address: u64, data: &[u8]) {
        if !data.is_empty() {
            let end = address + data.len() as u64;
            self.written.extend(address / PAGE..end.div_ceil(PAGE));
        }
        self.keep(address, data);
    }

    /// From now on, this is there.
    fn keep(&mut self, address: u64, data: &[u8]) {
        let mut done = 0;
        while done < data.len() {
            let at = address + done as u64;
            let offset = (at % PAGE) as usize;
            let len = (data.len() - done).min(PAGE as usize - offset);
            let page = self.pages.entry(at / PAGE);
            let page = page.or_insert_with(|| Box::new([0; PAGE as usize]));
            page[offset..][..len].copy_from_slice(&data[done..][..len]);
            done += len;
        }
    }

    /// The guest writes this.
    pub(super) fn write(&mut self, address: u64, data: &[u8]) {
        self.keep(address, data);
        self.memory.guest_write(address, data);
    }

    /// Accepts what is there now.
    pub(super) fn refresh(&mut self, address: u64, len: u64) {
        if len == 0 {
            return;
        }
        let mut data = vec![0; len as usize];
        copy(&self.memory, address, &mut data);
        self.keep(address, &data);
    }

    /// The guest changes two bytes at once, which the device may be reading.
    pub(super) fn change(&mut self, address: u64, value: u16) {
        self.keep(address, &value.to_le_bytes());
        self.memory.guest_store_u16(address, value);
    }

    /// The same for many places, which can be very long and overlap.
    pub(super) fn refresh_places(&mut self, places: &[(u64, u64)]) {
        let used = places.iter().filter(|(_, len)| *len > 0);
        let mut places: Vec<_> = used.map(|&(at, len)| (at, at + len)).collect();
        places.sort_unstable();
        let mut joined: Vec<(u64, u64)> = Vec::new();
        for (start, end) in places {
            match joined.last_mut() {
                Some(last) if start <= last.1 => last.1 = last.1.max(end),
                _ => joined.push((start, end)),
            }
        }
        for page in self.resident() {
            let (first, after) = (page * PAGE, (page + 1) * PAGE);
            let index = joined.partition_point(|&(_, end)| end <= first);
            for &(start, end) in joined[index..].iter().take_while(|place| place.0 < after) {
                let start = start.max(first);
                self.refresh(start, end.min(after) - start);
            }
        }
    }

    /// Accepts the whole RAM as it is.
    pub(super) fn refresh_all(&mut self) {
        for page in self.resident() {
            self.refresh(page * PAGE, PAGE);
        }
    }

    /// The numbers of the pages that anybody has ever used. The others are zero.
    fn resident(&self) -> Vec<u64> {
        let (file, placements) = self.memory.file();
        assert!(matches!(placements[..], [(_, 0)]));
        // Also finds what the host has moved to its swap space.
        let seek = |from: u64, what| {
            // SAFETY: the call has no memory operand.
            let to = unsafe { libc::lseek(file.as_raw_fd(), from as libc::off_t, what) };
            u64::try_from(to).ok()
        };
        let (mut pages, mut end) = (Vec::new(), 0);
        while let Some(start) = seek(end, libc::SEEK_DATA) {
            end = seek(start, libc::SEEK_HOLE).unwrap();
            pages.extend(start / PAGE..end.div_ceil(PAGE));
        }
        let error = io::Error::last_os_error();
        assert_eq!(error.raw_os_error(), Some(libc::ENXIO), "{error}");
        pages
    }

    /// Checks the pages with these bytes.
    #[track_caller]
    pub(super) fn check(&self, address: u64, len: u64) {
        if len > 0 {
            self.check_pages(address / PAGE..(address + len - 1) / PAGE + 1);
        }
    }

    /// Checks the whole RAM.
    #[track_caller]
    pub(super) fn check_all(&self) {
        let resident: BTreeSet<_> = self.resident().into_iter().collect();
        for (page, content) in &self.pages {
            let is_zero = content.iter().all(|&byte| byte == 0);
            assert!(is_zero || resident.contains(page), "page {page:#x} is lost");
        }
        self.check_pages(resident);
    }

    #[track_caller]
    fn check_pages(&self, pages: impl IntoIterator<Item = u64>) {
        for page in pages {
            let (mut is, mut expected) = ([0; PAGE as usize], [0; PAGE as usize]);
            copy(&self.memory, page * PAGE, &mut is);
            self.read(page * PAGE, &mut expected);
            for address in self.unstable.iter().filter(|a| *a / PAGE == page) {
                let place = (address % PAGE) as usize;
                expected[place..][..2].copy_from_slice(&is[place..][..2]);
            }
            if is != expected {
                let first = (0..PAGE as usize).find(|&i| is[i] != expected[i]).unwrap();
                let count = (0..PAGE as usize).filter(|&i| is[i] != expected[i]).count();
                panic!(
                    "{count} bytes of the page are wrong, the first at {:#x}: {:#x} instead of {:#x}",
                    page * PAGE + first as u64,
                    is[first],
                    expected[first]
                );
            }
        }
    }
}

/// A queue of the driver. Nothing in it is checked.
#[derive(Debug, Clone, Copy)]
pub(super) struct Ring {
    pub(super) size: u16,
    /// All three parts are in the [`QUEUE_RAM`] bytes from here.
    start: u64,
    descriptors: u64,
    available: u64,
    used: u64,
    /// What the driver has written.
    pub(super) next_available: u16,
    /// What the device has to write next.
    pub(super) next_used: u16,
}

/// The buffers of a request, with address and length. Overlaps are allowed.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Buffers {
    pub(super) readable: Vec<(u64, u64)>,
    pub(super) writable: Vec<(u64, u64)>,
}

fn total(parts: &[(u64, u64)]) -> u64 {
    parts.iter().map(|(_, len)| len).sum()
}

/// The address ranges of `len` bytes after the first `start` ones.
pub(super) fn part(parts: &[(u64, u64)], start: u64, len: u64) -> impl Iterator<Item = (u64, u64)> {
    let (mut skip, mut left) = (start, len);
    parts.iter().filter_map(move |&(address, len)| {
        let skipped = skip.min(len);
        skip -= skipped;
        let len = (len - skipped).min(left);
        left -= len;
        (len > 0).then_some((address + skipped, len))
    })
}

fn read_parts(parts: &[(u64, u64)], ram: &Ram, start: u64, len: u64) -> Vec<u8> {
    let mut data = vec![0; len as usize];
    let mut done = 0;
    for (address, len) in part(parts, start, len) {
        ram.read(address, &mut data[done..][..len as usize]);
        done += len as usize;
    }
    assert_eq!(done, data.len());
    data
}

impl Buffers {
    pub(super) fn readable_len(&self) -> u64 {
        total(&self.readable)
    }

    pub(super) fn writable_len(&self) -> u64 {
        total(&self.writable)
    }

    pub(super) fn read(&self, ram: &Ram, start: u64, len: u64) -> Vec<u8> {
        read_parts(&self.readable, ram, start, len)
    }

    /// What the device has written at the start.
    pub(super) fn read_written(&self, ram: &Ram, len: u64) -> Vec<u8> {
        read_parts(&self.writable, ram, 0, len)
    }

    /// The device has to write this.
    pub(super) fn expect(&self, ram: &mut Ram, start: u64, data: &[u8]) {
        let mut done = 0;
        for (address, len) in part(&self.writable, start, data.len() as u64) {
            ram.expect(address, &data[done..][..len as usize]);
            done += len as usize;
        }
        assert_eq!(done, data.len());
    }
}

pub(super) fn overlap(a: (u64, u64), b: (u64, u64)) -> bool {
    a.1 > 0 && b.1 > 0 && a.0 < b.0 + b.1 && b.0 < a.0 + a.1
}

/// The owners of places that overlap a place of another owner.
pub(super) fn find_overlaps(
    places: impl IntoIterator<Item = (u64, u64, usize)>,
) -> BTreeSet<usize> {
    let mut places: Vec<_> = places.into_iter().filter(|(_, len, _)| *len > 0).collect();
    places.sort_unstable();
    let mut found = BTreeSet::new();
    // The largest end until now, and the largest one of another owner than that.
    let mut ends: [(u64, usize); 2] = [(0, usize::MAX); 2];
    for &(start, len, owner) in &places {
        let end = start + len;
        if ends.iter().any(|&(e, other)| other != owner && start < e) {
            found.insert(owner);
        }
        if ends[0].1 == owner {
            ends[0].0 = ends[0].0.max(end);
        } else if end > ends[0].0 {
            ends = [(end, owner), ends[0]];
        } else if end > ends[1].0 {
            ends[1] = (end, owner);
        }
    }
    // For the one that begins first: the next one of somebody else.
    let mut next: [(u64, usize); 2] = [(u64::MAX, usize::MAX); 2];
    for &(start, len, owner) in places.iter().rev() {
        if next
            .iter()
            .any(|&(s, other)| other != owner && s < start + len)
        {
            found.insert(owner);
        }
        if next[0].1 == owner {
            next[0].0 = start;
        } else {
            next = [(start, owner), next[0]];
        }
    }
    found
}

#[test]
fn overlaps_are_found() {
    let mut random = Random(1);
    for _ in 0..2000 {
        let count = random.within(0..8);
        let place = |_| {
            let [start, len, owner] = [20, 6, 4].map(|end| random.within(0..end));
            (start, len, owner as usize)
        };
        let places: Vec<_> = (0..count).map(place).collect();
        let is_bad = |&&(start, len, owner): &&(u64, u64, usize)| {
            let others = places.iter().filter(|other| other.2 != owner);
            others.clone().any(|o| overlap((start, len), (o.0, o.1)))
        };
        let expected = places.iter().filter(is_bad).map(|place| place.2).collect();
        assert_eq!(find_overlaps(places.clone()), expected, "{places:?}");
    }
}

impl Ring {
    /// As the device sees it after `enable_queue`, which has cleared its RAM.
    pub(super) fn new(queue: &DriverQueue, ram: &mut Ram) -> Self {
        ram.keep(queue.ram, &[0; QUEUE_RAM as usize]);
        // Whether the device wants notifications, without and with event indexes.
        let event = queue.used() + 4 + u64::from(queue.size) * 8;
        ram.unstable.extend([queue.used(), event]);
        Self {
            size: queue.size,
            start: queue.ram,
            descriptors: queue.descriptors(),
            available: queue.available(),
            used: queue.used(),
            next_available: 0,
            next_used: 0,
        }
    }

    /// Where the first descriptor is.
    pub(super) fn descriptors(&self) -> u64 {
        self.descriptors
    }

    /// Where the device writes the requests that it has done.
    pub(super) fn used_place(&self) -> (u64, u64) {
        (self.used, 6 + 8 * u64::from(self.size))
    }

    pub(super) fn overlaps(&self, parts: &[(u64, u64)]) -> bool {
        let own = (self.start, QUEUE_RAM);
        parts.iter().any(|&part| overlap(part, own))
    }

    /// Whether the driver wants no interrupts, if it does not know event indexes.
    pub(super) fn set_available_flags(&self, ram: &mut Ram, flags: u16) {
        ram.write(self.available, &flags.to_le_bytes());
    }

    /// Writes the next entry, which the device does not see yet.
    pub(super) fn offer(&mut self, ram: &mut Ram, head: u16) {
        let slot = u64::from(self.next_available % self.size);
        ram.write(self.available + 4 + slot * 2, &head.to_le_bytes());
        self.next_available = self.next_available.wrapping_add(1);
    }

    /// Shows the device the entries before `next_available`.
    pub(super) fn publish(&self, ram: &mut Ram) {
        self.publish_index(ram, self.next_available);
    }

    pub(super) fn publish_index(&self, ram: &mut Ram, index: u16) {
        ram.change(self.available + 2, index);
    }

    /// Nobody knows what the device has written to the used ring since the last look at it.
    pub(super) fn refresh_used(&self, ram: &mut Ram) {
        let (address, len) = self.used_place();
        ram.refresh(address, len);
    }

    /// The index that the device has written.
    pub(super) fn used_index(&self, ram: &Ram) -> u16 {
        ram.memory.guest_load_u16(self.used + 2)
    }

    /// The head and the length of a used entry.
    pub(super) fn used_entry(&self, ram: &Ram, index: u16) -> (u32, u32) {
        let mut entry = [0; 8];
        let address = self.used + 4 + u64::from(index % self.size) * 8;
        ram.memory.read(address, &mut entry).unwrap();
        let entry = u64::from_le_bytes(entry);
        (entry as u32, (entry >> 32) as u32)
    }

    /// The device has returned a request.
    pub(super) fn expect_used(&mut self, ram: &mut Ram, head: u32, len: u32) {
        let entry = u64::from(head) | u64::from(len) << 32;
        let address = self.used + 4 + u64::from(self.next_used % self.size) * 8;
        ram.expect(address, &entry.to_le_bytes());
        self.next_used = self.next_used.wrapping_add(1);
        ram.expect(self.used + 2, &self.next_used.to_le_bytes());
    }

    pub(super) fn check(&self, ram: &Ram) {
        ram.check(self.start, QUEUE_RAM);
    }

    /// The head in an entry of the available ring.
    pub(super) fn available_entry(&self, ram: &Ram, index: u16) -> u16 {
        let slot = u64::from(index % self.size);
        u16::from_le_bytes(ram.bytes(self.available + 4 + slot * 2))
    }

    /// The buffers of a chain, or `None` if the device must refuse it and stop. `max_data` is the
    /// largest size that the device offers for the queue.
    pub(super) fn parse(&self, ram: &Ram, head: u16, max_data: u64) -> Option<Buffers> {
        let mut list = walk(ram, self.descriptors, self.size.into(), head)?;
        let first = list.iter().position(|d| d.flags & INDIRECT != 0);
        if let Some(first) = first {
            // It is the last one, and there is only one of it.
            if first + 1 != list.len() {
                return None;
            }
            let table = list.pop().unwrap();
            let entries = table.len / 16;
            if table.len == 0
                || !table.len.is_multiple_of(16)
                || entries > MAX_TABLE
                || !Ram::contains(table.address, table.len)
            {
                return None;
            }
            let inner = walk(ram, table.address, entries, 0)?;
            if inner.iter().any(|d| d.flags & INDIRECT != 0) {
                return None;
            }
            list.extend(inner);
        }
        if list.len() as u64 > max_data {
            return None;
        }
        let mut buffers = Buffers::default();
        for Descriptor {
            address,
            len,
            flags,
            ..
        } in list
        {
            if !Ram::contains(address, len) {
                return None;
            }
            if flags & WRITE != 0 {
                buffers.writable.push((address, len));
            } else if buffers.writable.is_empty() {
                buffers.readable.push((address, len));
            } else {
                return None;
            }
        }
        Some(buffers)
    }
}

#[derive(Debug, Clone, Copy)]
struct Descriptor {
    address: u64,
    len: u64,
    flags: u16,
    next: u16,
}

/// Follows a chain in one table. An indirect descriptor must not have a next one.
fn walk(ram: &Ram, table: u64, entries: u64, first: u16) -> Option<Vec<Descriptor>> {
    let mut list = Vec::new();
    let mut seen = BTreeSet::new();
    let mut index = first;
    loop {
        if u64::from(index) >= entries || !seen.insert(index) {
            return None;
        }
        let bytes = u128::from_le_bytes(ram.bytes(table + u64::from(index) * 16));
        let descriptor = Descriptor {
            address: bytes as u64,
            len: (bytes >> 64) as u32 as u64,
            flags: (bytes >> 96) as u16,
            next: (bytes >> 112) as u16,
        };
        list.push(descriptor);
        if descriptor.flags & NEXT == 0 {
            return Some(list);
        }
        if descriptor.flags & INDIRECT != 0 {
            return None;
        }
        index = descriptor.next;
    }
}

/// A buffer that the driver wants to offer.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Part {
    pub(super) address: u64,
    pub(super) len: u32,
    pub(super) write: bool,
}

/// Where the driver puts its things. Nothing in one step overlaps unless a mistake wants it.
pub(super) struct Places {
    small: u64,
    large: u64,
    /// The numbers of the descriptors in the ring that nothing uses.
    pub(super) free: Vec<u16>,
    /// What the device has to check before it uses it: the headers and the ranges of requests, and
    /// the indirect tables.
    pub(super) headers: Vec<(u64, u64)>,
    pub(super) tables: Vec<(u64, u64)>,
}

impl Places {
    pub(super) fn new() -> Self {
        Self {
            small: SMALL.start,
            large: LARGE.start,
            free: Vec::new(),
            headers: Vec::new(),
            tables: Vec::new(),
        }
    }

    fn take_number(&mut self, random: &mut Random) -> u16 {
        let index = random.within(0..self.free.len() as u64);
        self.free.swap_remove(index as usize)
    }

    /// For a header or a table.
    pub(super) fn small(&mut self, random: &mut Random, len: u64) -> u64 {
        Self::take(&mut self.small, &SMALL, random, len, 16)
    }

    /// For data, aligned as a good driver does it, or not.
    pub(super) fn large(&mut self, random: &mut Random, len: u64) -> u64 {
        let alignment = random.pick(&[1, 4, 512, 512, 4096, 4096]);
        Self::take(&mut self.large, &LARGE, random, len, alignment)
    }

    fn take(next: &mut u64, all: &Range<u64>, random: &mut Random, len: u64, align: u64) -> u64 {
        let gap = if align == 1 { random.within(0..600) } else { 0 };
        let mut start = (*next + gap).next_multiple_of(align);
        if start + len > all.end {
            start = all.start;
        }
        *next = start + len;
        start
    }
}

/// Cuts a buffer into parts that the device sees as one.
pub(super) fn cut(random: &mut Random, whole: Part, most: u64, parts: &mut Vec<Part>) {
    let count = random.within(1..most + 1);
    let mut left = whole;
    for _ in 1..count {
        if left.len < 2 {
            break;
        }
        let any = random.within(1..left.len.into()) as u32;
        // Most drivers only cut at the end of a sector or of a page.
        let len = match random.within(0..3) {
            0 => any,
            _ => (any & !511).max(1).min(left.len - 1),
        };
        parts.push(Part { len, ..left });
        left.address += u64::from(len);
        left.len -= len;
    }
    parts.push(left);
}

/// Makes one mistake in the buffers of a request, or chooses a value at a border. Returns its name.
pub(super) fn change_parts(
    random: &mut Random,
    ring: &Ring,
    parts: &mut Vec<Part>,
) -> &'static str {
    if parts.is_empty() {
        return "nothing";
    }
    let index = random.within(0..parts.len() as u64) as usize;
    let last = parts.len() - 1;
    let part = &mut parts[index];
    let len = u64::from(part.len);
    match random.within(0..13) {
        0 => {
            part.len = 0;
            "an empty buffer"
        }
        1 => {
            part.len = match random.within(0..5) {
                0 => u32::MAX,
                1 => RAM_END as u32,
                2 => part.len.wrapping_add(1),
                3 => part.len.wrapping_sub(1),
                _ => random.next() as u32,
            };
            "another length"
        }
        2 => {
            part.address = (RAM_END + random.within(0..3) - 1).saturating_sub(len);
            "the end of the RAM"
        }
        3 => {
            part.address = match random.within(0..6) {
                0 => 0xc000_0000,
                1 => 0xe000_8000,
                2 => 0xfee0_0000,
                3 => 1 << 32,
                4 => 1 << 63,
                _ => random.next(),
            };
            "no RAM"
        }
        4 => {
            part.address = 0u64
                .wrapping_sub(len)
                .wrapping_add(random.within(0..3))
                .wrapping_sub(1);
            "the end of all addresses"
        }
        5 => {
            parts.pop();
            "no last buffer"
        }
        6 => {
            parts.swap(index, last);
            "another order"
        }
        7 => {
            part.write = !part.write;
            "another direction"
        }
        8 | 9 => {
            // Around the most that the device accepts.
            if random.one_in(3) {
                const BIG: u64 = 60 << 20;
                let (address, len) = (RAM_END - BIG, BIG as u32);
                let big = Part {
                    address,
                    len,
                    ..*part
                };
                let count = random.pick(&[69, 69, 69, 70, 240]);
                parts.splice(index..index, std::iter::repeat_n(big, count));
                // Often about 4 GiB in all.
                let all: u64 = parts.iter().map(|part| u64::from(part.len)).sum();
                let wanted = (1u64 << 32) + random.within(0..4) - 2;
                let rest = (wanted + BIG).saturating_sub(all);
                parts[index].len = rest.min(BIG) as u32;
                return "many large buffers";
            }
            let mut part = *part;
            if random.one_in(2) {
                part.len = 0;
            }
            let count = random.pick(&[3, 62, 63, 64, 65, 200, 252, 253, 254, 255, 256, 257, 1024]);
            let count = (count as usize).saturating_sub(parts.len());
            parts.splice(index..index, std::iter::repeat_n(part, count));
            "many buffers"
        }
        10 => {
            let other = parts[random.within(0..last as u64 + 1) as usize];
            parts[index].address = other.address.wrapping_add(random.within(0..16));
            "the place of another buffer"
        }
        11 => {
            part.address = ring.start + random.within(0..QUEUE_RAM);
            "the place of the ring"
        }
        _ => {
            part.address = random.within(0..RAM_END);
            "any other place"
        }
    }
}

/// Writes a chain and returns its head. Takes the numbers of its descriptors from `places.free`, and
/// puts the others into an indirect table if there are not enough. `mistakes` are made in the
/// descriptors. Returns `None` if there is no place at all.
pub(super) fn write_chain(
    random: &mut Random,
    case: &Case,
    ram: &mut Ram,
    ring: &Ring,
    places: &mut Places,
    parts: &[Part],
    mistakes: u64,
) -> Option<u16> {
    if places.free.is_empty() {
        return None;
    }
    // How many are in the ring. The one for the table comes after them.
    let direct = match random.within(0..3) {
        _ if parts.len() > places.free.len() => random.within(0..places.free.len() as u64) as usize,
        0 => random.within(0..parts.len() as u64) as usize,
        1 => 0,
        _ => parts.len(),
    };
    let inside = parts.len() - direct;
    let mut descriptors = Vec::new();
    let count = direct + usize::from(inside > 0);
    let numbers: Vec<_> = (0..count).map(|_| places.take_number(random)).collect();
    let flag = |flag: u16, is_set: bool| if is_set { flag } else { 0 };
    for (i, &number) in numbers.iter().enumerate() {
        let next = numbers.get(i + 1);
        let more = flag(NEXT, next.is_some());
        let next = next.copied().unwrap_or(0);
        let place = ring.descriptors + u64::from(number) * 16;
        let Some(part) = parts[..direct].get(i) else {
            // The table. Some entries of it are not used.
            let entries = inside as u64 + random.within(0..4);
            let table = places.small(random, entries * 16);
            places.tables.push((table, entries * 16));
            // The first entry is always the first of the chain.
            let mut order: Vec<_> = (1..entries).collect();
            let mut inner = vec![0];
            inner.extend(
                (1..inside)
                    .map(|_| order.swap_remove(random.within(0..order.len() as u64) as usize)),
            );
            for (i, part) in parts[direct..].iter().enumerate() {
                let next = inner.get(i + 1);
                descriptors.push((
                    table + inner[i] * 16,
                    Descriptor {
                        address: part.address,
                        len: part.len.into(),
                        flags: flag(WRITE, part.write) | flag(NEXT, next.is_some()),
                        next: next.copied().unwrap_or(0) as u16,
                    },
                ));
            }
            // The device ignores WRITE here.
            let flags = INDIRECT | flag(WRITE, random.one_in(2));
            let len = entries * 16;
            descriptors.push((
                place,
                Descriptor {
                    address: table,
                    len,
                    flags,
                    next,
                },
            ));
            break;
        };
        descriptors.push((
            place,
            Descriptor {
                address: part.address,
                len: part.len.into(),
                flags: flag(WRITE, part.write) | more,
                next,
            },
        ));
    }
    for _ in 0..mistakes {
        let index = random.within(0..descriptors.len() as u64) as usize;
        let (place, descriptor) = &mut descriptors[index];
        let Descriptor {
            address,
            len,
            flags,
            next,
        } = descriptor;
        match random.within(0..6) {
            0 => *flags ^= random.pick(&[NEXT, WRITE, INDIRECT]),
            1 => *flags = random.next() as u16,
            2 => {
                *next = match random.within(0..4) {
                    0 => ring.size,
                    1 => ring.size - 1,
                    2 => random.next() as u16,
                    _ => random.within(0..ring.size.into()) as u16,
                };
            }
            3 => {
                let entries = *len / 16;
                *len = match random.within(0..6) {
                    0 => 0,
                    1 => *len + 8,
                    2 => entries.saturating_sub(1) * 16,
                    3 => MAX_TABLE * 16,
                    4 => (MAX_TABLE + 1) * 16,
                    _ => random.next() as u32 as u64,
                };
            }
            4 => *address = address.wrapping_add(random.pick(&[1, 8, 16, 1 << 32, 1 << 63])),
            // One more level, or a loop that begins somewhere else.
            _ => (*address, *flags) = (*place & !15, *flags | INDIRECT),
        }
        case.note(|| format!("a mistake in a descriptor: now {descriptor:x?}"));
    }
    for (
        place,
        Descriptor {
            address,
            len,
            flags,
            next,
        },
    ) in descriptors
    {
        let bytes = u128::from(address)
            | u128::from(len as u32) << 64
            | u128::from(flags) << 96
            | u128::from(next) << 112;
        ram.write(place, &bytes.to_le_bytes());
    }
    Some(numbers[0])
}
