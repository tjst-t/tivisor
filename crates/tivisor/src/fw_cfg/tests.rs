use super::*;
use crate::address_map::Region;
use crate::bus::{Bus, DeviceBus};
use crate::device_state::random_numbers;
use crate::dirty::ChangedPages;
use crate::range_map::AddressRange;

const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;

/// Two ranges of RAM that follow each other, and one above 4 GiB.
const RAM: [(u64, u64); 3] = [(0, 0x2_0000), (0x2_0000, 2 * MIB), (4 * GIB, 0x1000)];
/// Where the tests put their requests, if nothing else matters.
const REQUEST_AT: u64 = 0x1000;
const TARGET: u64 = 0x4000;

const NUMBER: u16 = 0x0005;
const SPECIFIC: u16 = 0x8001;
const FILE: u16 = KEY_FIRST_FILE;
const SMALL_FILE: u16 = FILE + 1;
const EMPTY_FILE: u16 = FILE + 2;

/// Bytes that are never 0 and do not repeat with a page.
fn content(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8 + 1).collect()
}

fn memory() -> Arc<GuestMemory> {
    let ranges = RAM.map(|(start, len)| AddressRange::new(start, len).unwrap());
    Arc::new(GuestMemory::new(&ranges).unwrap())
}

fn device() -> FwCfg {
    let mut items = Items::new();
    items.add(NUMBER, &3u16.to_le_bytes());
    items.add(SPECIFIC, b"specific");
    items.add_file("etc/large", &content(0x2345));
    items.add_file("small", b"content");
    items.add_file("empty", b"");
    FwCfg::new(memory(), items)
}

fn select(device: &FwCfg, key: u16) {
    assert_eq!(device.write(0, &key.to_le_bytes()), None);
}

fn read_bytes(device: &FwCfg, count: usize) -> Vec<u8> {
    let byte = |_| {
        let mut data = [0xff];
        assert_eq!(device.read(1, &mut data), None);
        data[0]
    };
    (0..count).map(byte).collect()
}

fn put_request(device: &FwCfg, at: u64, control: u32, length: u32, target: u64) {
    let mut request = [0; REQUEST];
    request[..4].copy_from_slice(&control.to_be_bytes());
    request[4..8].copy_from_slice(&length.to_be_bytes());
    request[8..].copy_from_slice(&target.to_be_bytes());
    device.memory.guest_write(at, &request);
}

fn start(device: &FwCfg, at: u64) {
    let [high, low] = [(at >> 32) as u32, at as u32];
    assert_eq!(device.write(4, &high.to_be_bytes()), None);
    assert_eq!(device.write(8, &low.to_be_bytes()), None);
}

/// Returns the control field after the request.
fn request_at(device: &FwCfg, at: u64, control: u32, length: u32, target: u64) -> u32 {
    put_request(device, at, control, length, target);
    start(device, at);
    let mut result = [0; 4];
    device.memory.read(at, &mut result).unwrap();
    u32::from_be_bytes(result)
}

fn request(device: &FwCfg, control: u32, length: u32, target: u64) -> u32 {
    request_at(device, REQUEST_AT, control, length, target)
}

fn selecting(key: u16) -> u32 {
    u32::from(key) << 16 | CONTROL_SELECT
}

fn ram(device: &FwCfg, address: u64, len: usize) -> Vec<u8> {
    let mut data = vec![0; len];
    device.memory.read(address, &mut data).unwrap();
    data
}

fn all_ram(device: &FwCfg) -> Vec<Vec<u8>> {
    let range = |(start, len)| ram(device, start, len as usize);
    RAM.map(range).into()
}

/// Reads an item in both ways.
fn read_item(device: &FwCfg, key: u16, len: usize) -> Vec<u8> {
    select(device, key);
    let bytes = read_bytes(device, len);
    device.memory.guest_write(TARGET, &vec![0xee; len + 1]);
    let result = request(device, selecting(key) | CONTROL_READ, len as u32, TARGET);
    assert_eq!(result, 0, "{key:#x}");
    let mut copied = ram(device, TARGET, len + 1);
    assert_eq!(copied.pop(), Some(0xee), "{key:#x}: too much was written");
    assert_eq!(bytes, copied, "{key:#x}");
    bytes
}

#[test]
fn bytes_and_dma_give_the_same_content() {
    let device = device();
    assert_eq!(read_item(&device, 0, 4), b"QEMU");
    assert_eq!(read_item(&device, 1, 4), [3, 0, 0, 0]);
    assert_eq!(read_item(&device, NUMBER, 2), [3, 0]);
    assert_eq!(read_item(&device, SPECIFIC, 8), b"specific");
    assert_eq!(read_item(&device, FILE, 0x2345), content(0x2345));
    assert_eq!(read_item(&device, SMALL_FILE, 7), b"content");
    assert_eq!(read_item(&device, EMPTY_FILE, 0), b"");
}

#[test]
fn the_directory_lists_the_files_in_their_order() {
    let mut expected = vec![0, 0, 0, 3];
    for (size, key, name) in [
        ([0, 0, 0x23, 0x45], 0x20, "etc/large"),
        ([0, 0, 0, 7], 0x21, "small"),
        ([0; 4], 0x22, "empty"),
    ] {
        expected.extend(size);
        expected.extend([0, key, 0, 0]);
        expected.extend(name.as_bytes());
        expected.extend(vec![0; 56 - name.len()]);
    }
    assert_eq!(expected.len(), 4 + 3 * 64);
    let device = device();
    assert_eq!(read_item(&device, 0x19, expected.len()), expected);

    let empty = FwCfg::new(memory(), Items::new());
    assert_eq!(read_item(&empty, 0x19, 6), [0; 6]);
}

#[test]
fn unknown_items_read_as_zero() {
    let device = device();
    for key in [
        2,
        0x18,
        0x1a,
        EMPTY_FILE,
        EMPTY_FILE + 1,
        0x3fff,
        0x8000,
        0xbfff,
    ] {
        assert_eq!(read_item(&device, key, 100), [0; 100], "{key:#x}");
    }
}

#[test]
fn everything_after_the_end_reads_as_zero() {
    let device = device();
    let expected = [b"content".as_slice(), &[0; 0x2100]].concat();
    assert_eq!(read_item(&device, SMALL_FILE, expected.len()), expected);
    // Neither way comes back to the content.
    assert_eq!(read_bytes(&device, 10), [0; 10]);
    for control in [CONTROL_READ, CONTROL_SKIP] {
        select(&device, SMALL_FILE);
        for _ in 0..3 {
            assert_eq!(request(&device, control, MAX_TRANSFER, 0x2_0000), 0);
        }
        assert_eq!(device.state().position, 7);
        assert_eq!(read_bytes(&device, 10), [0; 10]);
    }
}

#[test]
fn both_ways_and_skips_share_the_position() {
    let device = device();
    select(&device, SMALL_FILE);
    assert_eq!(read_bytes(&device, 1), b"c");
    assert_eq!(request(&device, CONTROL_READ, 2, TARGET), 0);
    assert_eq!(ram(&device, TARGET, 3), b"on\0");
    assert_eq!(request(&device, CONTROL_SKIP, 1, u64::MAX), 0);
    assert_eq!(read_bytes(&device, 1), b"e");
    // A request that only selects does not need a valid length.
    let result = request(&device, selecting(SPECIFIC), u32::MAX, u64::MAX);
    assert_eq!(result, 0);
    assert_eq!(read_bytes(&device, 2), b"sp");
    assert_eq!(request(&device, selecting(NUMBER) | CONTROL_SKIP, 1, 0), 0);
    assert_eq!((device.state().key, device.state().position), (NUMBER, 1));
    // Nothing at all is no mistake.
    assert_eq!(
        request(&device, 0xffff << 16 | 0xffe0, u32::MAX, u64::MAX),
        0
    );
    assert_eq!((device.state().key, device.state().position), (NUMBER, 1));
    // Selecting the same item begins again.
    select(&device, NUMBER);
    assert_eq!(read_bytes(&device, 1), [3]);
}

/// Reading comes before writing, and both before skipping. An error in the request itself has no
/// meaning.
#[test]
fn only_one_action_is_done() {
    let device = device();
    select(&device, SMALL_FILE);
    let all = CONTROL_READ | CONTROL_WRITE | CONTROL_SKIP | CONTROL_ERROR;
    assert_eq!(request(&device, all, 2, TARGET), 0);
    assert_eq!(ram(&device, TARGET, 3), b"co\0");
    let result = request(&device, CONTROL_WRITE | CONTROL_SKIP, 2, TARGET);
    assert_eq!(result, CONTROL_ERROR);
    assert_eq!(read_bytes(&device, 1), b"n");
}

#[test]
fn the_bit_for_writing_does_not_change_the_item() {
    let device = device();
    select(&device, SMALL_FILE | KEY_WRITE);
    assert_eq!(read_bytes(&device, 7), b"content");
    let control = selecting(SPECIFIC | KEY_WRITE) | CONTROL_READ;
    assert_eq!(request(&device, control, 8, TARGET), 0);
    assert_eq!(ram(&device, TARGET, 8), b"specific");
    assert_eq!(device.state().key, SPECIFIC);
}

#[test]
fn refused_requests_change_nothing_but_the_result() {
    let device = device();
    let low_end = RAM[1].0 + RAM[1].1;
    let high_end = RAM[2].0 + RAM[2].1;
    select(&device, FILE);
    read_bytes(&device, 3);
    device.memory.guest_write(TARGET, &[0xee; 64]);
    for (control, length, target) in [
        (CONTROL_READ, MAX_TRANSFER + 1, 0x2_0000),
        (CONTROL_READ, u32::MAX, 0x2_0000),
        (CONTROL_SKIP, MAX_TRANSFER + 1, 0),
        (CONTROL_WRITE, 0, TARGET),
        (CONTROL_WRITE, 8, TARGET),
        (CONTROL_WRITE, 8, u64::MAX),
        (CONTROL_READ, 1, low_end),
        (CONTROL_READ, 9, low_end - 8),
        (
            CONTROL_READ,
            MAX_TRANSFER,
            low_end - u64::from(MAX_TRANSFER) + 1,
        ),
        (CONTROL_READ, 1, 4 * GIB - 1),
        (CONTROL_READ, 8, 4 * GIB - 4),
        (CONTROL_READ, 0x1001, 4 * GIB),
        (CONTROL_READ, 1, high_end),
        (CONTROL_READ, 1, u64::MAX),
        (CONTROL_READ, 2, u64::MAX),
        (CONTROL_READ, MAX_TRANSFER, u64::MAX - 1),
    ] {
        put_request(&device, REQUEST_AT, control, length, target);
        let mut expected = all_ram(&device);
        expected[0][REQUEST_AT as usize..][..4].copy_from_slice(&[0, 0, 0, 1]);
        start(&device, REQUEST_AT);
        let what = format!("{control:#x} {length:#x} {target:#x}");
        assert!(all_ram(&device) == expected, "{what}");
        assert_eq!(device.state().position, 3, "{what}");
        assert_eq!(device.state().key, FILE, "{what}");
    }
    // The limits themselves are possible.
    for (length, target) in [
        (MAX_TRANSFER, low_end - u64::from(MAX_TRANSFER)),
        (0x1000, 4 * GIB),
        (0, u64::MAX),
    ] {
        assert_eq!(request(&device, CONTROL_READ, length, target), 0);
    }
}

/// There is no place for an answer then.
#[test]
fn requests_outside_ram_are_ignored() {
    let device = device();
    select(&device, SMALL_FILE);
    read_bytes(&device, 1);
    let low_end = RAM[1].0 + RAM[1].1;
    let control = selecting(NUMBER) | CONTROL_READ;
    let bytes = control.to_be_bytes();
    device.memory.guest_write(low_end - 15, &bytes);
    let before = all_ram(&device);
    for at in [low_end - 15, low_end, 4 * GIB - 8, u64::MAX, u64::MAX - 15] {
        start(&device, at);
        assert!(all_ram(&device) == before, "{at:#x}");
        assert_eq!(
            (device.state().key, device.state().position),
            (SMALL_FILE, 1)
        );
    }
}

#[test]
fn requests_can_be_anywhere_in_ram() {
    let device = device();
    let low_end = RAM[1].0 + RAM[1].1;
    let control = selecting(SMALL_FILE) | CONTROL_READ;
    // The third one crosses two ranges.
    for (at, target) in [
        (0, TARGET),
        (REQUEST_AT + 1, 4 * GIB + 0xff9),
        (0x2_0000 - 3, 0x2_0100),
        (low_end - 16, TARGET + 0x100),
        (4 * GIB, 4 * GIB + 0x10),
        (4 * GIB + 0xff0, 0x10),
    ] {
        assert_eq!(request_at(&device, at, control, 7, target), 0, "{at:#x}");
        assert_eq!(ram(&device, target, 7), b"content", "{at:#x}");
    }
    assert_eq!(request(&device, control, 7, 0x2_0000 - 3), 0);
    assert_eq!(ram(&device, 0x2_0000 - 3, 7), b"content");
    // The answer comes last, also if the content covers the request.
    assert_eq!(request(&device, control, 7, REQUEST_AT), 0);
    assert_eq!(ram(&device, REQUEST_AT, 7), b"\0\0\0\0ent");
}

/// The upper half counts only for one request.
#[test]
fn the_upper_half_of_the_address_is_optional() {
    let device = device();
    let low = |at: u32| assert_eq!(device.write(8, &at.to_be_bytes()), None);
    assert_eq!(request_at(&device, 4 * GIB, 0, 0, 0), 0);
    put_request(&device, 0, selecting(NUMBER), 0, 0);
    low(0);
    assert_eq!(device.state().key, NUMBER);
    assert_eq!(device.state().dma_high, 0);
    // Writing it does nothing else.
    put_request(&device, 0, selecting(FILE), 0, 0);
    assert_eq!(device.write(4, &[0; 4]), None);
    assert_eq!(device.state().key, NUMBER);
}

#[test]
fn accesses_of_other_widths_do_nothing() {
    let device = device();
    put_request(&device, 0, selecting(FILE) | CONTROL_READ, 7, TARGET);
    select(&device, SMALL_FILE);
    // Every register differs from what is written below.
    assert_eq!(device.write(4, &[0xff; 4]), None);
    let state = device.state();
    let before = all_ram(&device);
    let zeros = [0; 12];
    for offset in 0..12 {
        for len in 0..=12 - offset {
            let access = (offset as u64, len);
            if ![SELECTOR, DMA_HIGH, DMA_LOW].contains(&access) {
                assert_eq!(device.write(access.0, &zeros[..len]), None);
            }
            if access != DATA {
                let mut data = [0xff; 12];
                assert_eq!(device.read(access.0, &mut data[..len]), None);
                let expected = match offset {
                    0..4 => &[0xff; 12][..len],
                    _ => &b"QEMU CFG"[offset - 4..][..len],
                };
                assert_eq!(data[..len], *expected, "{access:?}");
            }
            assert_eq!(device.state(), state, "{access:?}");
        }
    }
    assert!(all_ram(&device) == before);
}

#[test]
fn the_guest_reaches_the_device_at_its_ports() {
    let (bus, mut editor) = DeviceBus::new(AddressMap::direct_boot(GIB, 46).unwrap());
    let mut items = Items::new();
    items.add_file("small", b"content");
    let device = FwCfg::attach(&mut editor, memory(), items).unwrap();
    assert_eq!(bus.port_write(0x510, &FILE.to_le_bytes()), None);
    let mut byte = [0xff];
    assert_eq!(bus.port_read(0x511, &mut byte), None);
    assert_eq!(byte, *b"c");
    for (port, expected) in [(0x514, b"QEMU"), (0x518, b" CFG")] {
        let mut data = [0xff; 4];
        assert_eq!(bus.port_read(port, &mut data), None);
        assert_eq!(data, *expected);
    }
    put_request(&device, 4 * GIB + 8, CONTROL_READ, 6, TARGET);
    assert_eq!(bus.port_write(0x514, &1u32.to_be_bytes()), None);
    assert_eq!(bus.port_write(0x518, &8u32.to_be_bytes()), None);
    assert_eq!(ram(&device, TARGET, 6), b"ontent");
}

#[test]
fn written_pages_are_recorded() {
    let device = device();
    let pages = || {
        let changed = device.memory.take_changed_pages();
        let pages = changed.iter().flat_map(ChangedPages::addresses);
        pages.collect::<Vec<_>>()
    };
    device.memory.start_recording();
    // The content ends in the third page, and zeros follow.
    let control = selecting(FILE) | CONTROL_READ;
    assert_eq!(request(&device, control, 0x4001, 0x1_e800), 0);
    let target = [0x1_e000, 0x1_f000, 0x2_0000, 0x2_1000, 0x2_2000];
    assert_eq!(pages(), [&[REQUEST_AT], target.as_slice()].concat());
    // Only the answer is written.
    let result = request(&device, CONTROL_WRITE, 0x1000, TARGET);
    assert_eq!((result, pages()), (CONTROL_ERROR, vec![REQUEST_AT]));
    start(&device, u64::MAX);
    assert_eq!(pages(), []);
}

/// Runs this for each number of a vCPU at the same time.
fn on_vcpus<T: Send>(count: u64, run: impl Fn(u64) -> T + Sync) -> Vec<T> {
    let start = std::sync::Barrier::new(count as usize);
    let run = |vcpu| {
        start.wait();
        run(vcpu)
    };
    std::thread::scope(|scope| {
        let run = &run;
        let vcpus: Vec<_> = (0..count).map(|i| scope.spawn(move || run(i))).collect();
        vcpus.into_iter().map(|vcpu| vcpu.join().unwrap()).collect()
    })
}

/// Each byte goes to exactly one vCPU.
#[test]
fn simultaneous_reads_of_bytes_share_none() {
    const VCPUS: usize = 4;
    let reads = if cfg!(miri) { 50 } else { 50_000 };
    let mut content = content(reads * VCPUS);
    let mut items = Items::new();
    items.add_file("bytes", &content);
    let device = FwCfg::new(memory(), items);
    select(&device, FILE);
    let mut found = on_vcpus(VCPUS as u64, |_| read_bytes(&device, reads)).concat();
    found.sort_unstable();
    content.sort_unstable();
    assert!(found == content);
}

/// Nobody can select another item between the two parts of a request.
#[test]
fn a_request_reads_the_item_that_it_selects() {
    let device = device();
    on_vcpus(4, |vcpu| {
        let at = REQUEST_AT + vcpu * 0x100;
        let (key, expected) = match vcpu % 2 {
            0 => (SMALL_FILE, b"content"),
            _ => (SPECIFIC, b"specifi"),
        };
        for _ in 0..if cfg!(miri) { 20 } else { 20_000 } {
            put_request(&device, at, selecting(key) | CONTROL_READ, 7, at + 0x80);
            device.handle_request(at);
            assert_eq!(ram(&device, at + 0x80, 7), expected);
        }
    });
}

/// The same with DMA, for numbers of 4 bytes.
#[test]
fn simultaneous_transfers_share_no_bytes() {
    const VCPUS: u64 = 4;
    let reads: u32 = if cfg!(miri) { 20 } else { 5000 };
    let numbers = 0..reads * VCPUS as u32;
    let content: Vec<u8> = numbers.clone().flat_map(u32::to_le_bytes).collect();
    let mut items = Items::new();
    items.add_file("numbers", &content);
    let device = FwCfg::new(memory(), items);
    select(&device, FILE);
    // The registers for the address are shared too, so this begins after them.
    let read = |vcpu: u64| {
        let at = REQUEST_AT + vcpu * 0x100;
        let mut found = Vec::new();
        for _ in 0..reads {
            put_request(&device, at, CONTROL_READ, 4, at + 0x80);
            device.handle_request(at);
            let bytes = ram(&device, at + 0x80, 4);
            found.push(u32::from_le_bytes(bytes.try_into().unwrap()));
        }
        found
    };
    let mut found = on_vcpus(VCPUS, read).concat();
    found.sort_unstable();
    assert!(found.into_iter().eq(numbers));
}

#[test]
fn a_state_continues_in_a_new_device() {
    let old = device();
    let initial = FwCfgState {
        key: 0,
        position: 0,
        dma_high: 0,
        loader_selected: false,
    };
    assert_eq!(old.state(), initial);
    select(&old, SMALL_FILE);
    read_bytes(&old, 3);
    assert_eq!(old.write(4, &1u32.to_be_bytes()), None);
    let state = old.state();
    let expected = FwCfgState {
        key: SMALL_FILE,
        position: 3,
        dma_high: 1,
        loader_selected: false,
    };
    assert_eq!(state, expected);

    let new = device();
    new.set_state(&state).unwrap();
    assert_eq!(new.state(), state);
    put_request(&new, 4 * GIB, CONTROL_READ, 2, TARGET);
    assert_eq!(new.write(8, &[0; 4]), None);
    assert_eq!(ram(&new, TARGET, 3), b"te\0");
    assert_eq!(read_bytes(&new, 3), b"nt\0");
}

#[test]
fn impossible_states_are_refused() {
    let device = device();
    select(&device, SMALL_FILE);
    let before = device.state();
    let state = |key, position| FwCfgState {
        key,
        position,
        dma_high: u32::MAX,
        loader_selected: true,
    };
    for (state, item) in [
        (state(SMALL_FILE, 8), "position"),
        (state(SMALL_FILE, u32::MAX), "position"),
        (state(EMPTY_FILE, 1), "position"),
        (state(0x3000, 1), "position"),
        (state(SMALL_FILE | KEY_WRITE, 0), "key of the selected item"),
    ] {
        let error = device.set_state(&state).unwrap_err();
        assert_eq!(error.item, item, "{state:?}");
        assert_eq!(device.state(), before);
    }
    for state in [state(SMALL_FILE, 7), state(0x3000, 0)] {
        device.set_state(&state).unwrap();
        assert_eq!(device.state(), state);
    }
}

/// The BARs were checked when the guest selected this file for the first time. Another check after a
/// restore could find them while the operating system changes them (S-F4).
#[test]
fn the_first_selection_of_the_loader_is_part_of_the_state() {
    let device = || {
        let mut items = Items::new();
        items.add_file(table_loader::FILE, b"commands");
        FwCfg::new(memory(), items)
    };
    let (old, before, after) = (device(), device(), device());
    before.set_state(&old.state()).unwrap();
    let selected = Some(ConfigChange::CheckBars);
    assert_eq!(old.write(0, &FILE.to_le_bytes()), selected);
    after.set_state(&old.state()).unwrap();
    assert_eq!(after.state(), old.state());
    assert_eq!(after.write(0, &FILE.to_le_bytes()), None);
    assert_eq!(before.write(0, &FILE.to_le_bytes()), selected);
}

/// A guest that has read a part of an item must not get the rest of another one.
#[test]
fn other_items_are_named() {
    let list = |files: &[(&str, &[u8])]| {
        let mut items = Items::new();
        items.add(NUMBER, &3u16.to_le_bytes());
        for (name, content) in files {
            items.add_file(name, content);
        }
        FwCfg::new(memory(), items)
    };
    let saved = list(&[("a", b"1"), ("b", b"2")]).checksums();
    assert_eq!(
        list(&[("a", b"1"), ("b", b"2")]).check_items(&saved),
        Ok(())
    );
    for (files, name) in [
        (&[("a", &b"1"[..]), ("b", b"3")][..], "b"),
        (&[("a", b"3"), ("b", b"3")], "a"),
        // With another size, the directory differs too.
        (&[("a", b"1"), ("b", b"22")], "b"),
        (&[("a", b"1"), ("b", b"2"), ("c", b"")], "c"),
        // Nothing here has the file that is missing.
        (&[("a", b"1")], "item 0x21"),
        // Only the directory differs.
        (&[("a", b"1"), ("c", b"2")], "item 0x19"),
    ] {
        let result = list(files).check_items(&saved);
        assert_eq!(result, Err(name.into()), "{files:?}");
    }
    let mut other = saved.clone();
    let number = other.iter_mut().find(|item| item.key == NUMBER);
    number.unwrap().checksum ^= 1;
    let result = list(&[("a", b"1"), ("b", b"2")]).check_items(&other);
    assert_eq!(result, Err("item 0x5".into()));
}

/// Every state that a guest can reach can also be restored.
#[test]
fn no_access_causes_a_panic() {
    let (device, other) = (device(), device());
    let mut random = random_numbers(1);
    let count = if cfg!(miri) { 500 } else { 100_000 };
    let mut answered = 0;
    for _ in 0..count {
        let number = random();
        let mut pick = |values: &[u64]| values[(random() % values.len() as u64) as usize];
        if number.is_multiple_of(4) {
            // A request that often makes sense, or a write to one of the halves of its address.
            let at = pick(&[0, REQUEST_AT, 0x1_fff8, 4 * GIB, 4 * GIB + 0xff1, u64::MAX]);
            let key = pick(&[0, 0x19, 0x20, 0x21, 0x22, 0x8001, number >> 32]) as u32;
            let mut length = pick(&[0, 1, 7, 0x1000, 0x1_0001, 1 << 31, u32::MAX.into()]);
            if number.is_multiple_of(1000) {
                length = pick(&[MAX_TRANSFER.into(), u64::from(MAX_TRANSFER) + 1]);
            }
            let target = pick(&[
                0,
                0x1_ffff,
                0x2_0000,
                4 * GIB,
                4 * GIB - 1,
                u64::MAX,
                number,
            ]);
            let control = key << 16 | (number >> 16) as u32 & 0x1f;
            if device.memory.segments(at, REQUEST as u64).is_some() {
                put_request(&device, at, control, length as u32, target);
                answered += 1;
            }
            start(&device, at);
        } else {
            let offset = number >> 8 & 0xf;
            let len = (number >> 16 & 0xf) as usize;
            // The bus passes only accesses inside the range.
            if offset + len as u64 <= PORTS.into() {
                let mut data = [random().to_le_bytes(); 2].concat();
                if number & 0x8000_0000 == 0 {
                    assert_eq!(device.read(offset, &mut data[..len]), None);
                } else {
                    assert_eq!(device.write(offset, &data[..len]), None);
                }
            }
        }
        other.set_state(&device.state()).unwrap();
    }
    assert!(answered > count / 10, "{answered}");
}

#[test]
fn impossible_items_are_refused() {
    let refused = |add: fn(&mut Items)| {
        let result = std::panic::catch_unwind(|| {
            let mut items = Items::new();
            items.add(NUMBER, &[]);
            items.add_file("name", &[]);
            add(&mut items);
        });
        result.is_err()
    };
    assert!(!refused(
        |items| items.add_file(&"n".repeat(55), &vec![0; MAX_ITEM])
    ));
    assert!(!refused(|items| items.add(0xbfff, &vec![0; MAX_ITEM])));
    assert!(refused(
        |items| items.add_file("other", &vec![0; MAX_ITEM + 1])
    ));
    assert!(refused(|items| items.add_file(&"n".repeat(56), &[])));
    assert!(refused(|items| items.add_file("", &[])));
    assert!(refused(|items| items.add_file("a\0b", &[])));
    assert!(refused(|items| items.add_file("name", &[])));
    assert!(refused(|items| items.add(NUMBER, &[])));
    assert!(refused(|items| items.add(KEY_SIGNATURE, &[])));
    assert!(refused(|items| items.add(KEY_FEATURES, &[])));
    assert!(refused(|items| items.add(KEY_DIRECTORY, &[])));
    assert!(refused(|items| items.add(KEY_FIRST_FILE, &[])));
    assert!(refused(|items| items.add(KEY_LAST_FILE, &[])));
    assert!(refused(|items| items.add(NUMBER + 1 + KEY_WRITE, &[])));
    // As many files as there are keys.
    let fill = |items: &mut Items, count: usize| {
        // The check for equal names would take too long here.
        items.files = vec![[0; FILE_ENTRY]; count];
        items.add_file("last", &[]);
    };
    let mut items = Items::new();
    fill(&mut items, 0x3fdf);
    assert!(items.items.contains_key(&KEY_LAST_FILE));
    assert!(items.finish()[&KEY_DIRECTORY].len() <= MAX_ITEM);
    let result = std::panic::catch_unwind(|| fill(&mut Items::new(), 0x3fe0));
    assert!(result.is_err());
}

fn e820_entries(map: &AddressMap) -> Vec<(u64, u64, u32)> {
    let table = e820(map);
    let entries = table.chunks(20).map(|entry| {
        let number = |at: usize| u64::from_le_bytes(entry[at..at + 8].try_into().unwrap());
        let kind = u32::from_le_bytes(entry[16..].try_into().unwrap());
        (number(0), number(8), kind)
    });
    entries.collect()
}

#[test]
fn e820_has_all_ram_without_gaps() {
    const KVM: (u64, u64, u32) = (0xfef0_0000, 0x4000, 2);
    const IOMMU: (u64, u64, u32) = (0xfd_0000_0000, 12 * GIB, 2);
    let entries = |ram_size| e820_entries(&AddressMap::direct_boot(ram_size, 46).unwrap());
    assert_eq!(entries(GIB), [(0, GIB, 1), KVM, IOMMU]);
    assert_eq!(
        entries(5 * GIB),
        [(0, 3 * GIB, 1), KVM, (4 * GIB, 2 * GIB, 1), IOMMU]
    );
    let below_hole = 1008 * GIB;
    assert_eq!(
        entries(3 * GIB + below_hole + GIB),
        [
            (0, 3 * GIB, 1),
            KVM,
            (4 * GIB, below_hole, 1),
            IOMMU,
            (1 << 40, GIB, 1),
        ]
    );
    // RAM that is not adjacent stays apart.
    let region = |start, len, kind| Region {
        range: AddressRange::new(start, len).unwrap(),
        kind,
    };
    let map = AddressMap::new([
        region(0, 0x1000, RegionKind::Ram),
        region(0x1000, 0x1000, RegionKind::LegacyRam),
        region(0x3000, 0x1000, RegionKind::Ram),
    ]);
    let entries = e820_entries(&map.unwrap());
    assert_eq!(entries[..2], [(0, 0x2000, 1), (0x3000, 0x1000, 1)]);
}

/// The firmware knows where its own image is. It must not use it as RAM.
#[test]
fn the_memory_map_does_not_list_the_image() {
    const GIB: u64 = 1 << 30;
    let map = |ram| AddressMap::uefi(ram, 46).unwrap();
    let kvm = (0xfef0_0000, 0x4000, 2);
    let iommu = (0xfd_0000_0000, 12 * GIB, 2);
    assert_eq!(e820_entries(&map(2 * GIB)), [(0, 2 * GIB, 1), kvm, iommu]);
    // Without a gap between the image and RAM.
    assert_eq!(
        e820_entries(&map(4 * GIB)),
        [(0, 3 * GIB, 1), kvm, (4 * GIB, GIB, 1), iommu]
    );
}

/// The device of a VM with firmware, and the key of the file with the commands.
fn device_with_loader() -> (FwCfg, u16) {
    let mut items = Items::new();
    for name in [
        "etc/table-loader2",
        "table-loader",
        "etc/table-loader",
        "last",
    ] {
        items.add_file(name, name.as_bytes());
    }
    (FwCfg::new(memory(), items), FILE + 2)
}

/// The first selection counts, whichever way the guest uses and whatever it does then.
#[test]
fn the_first_selection_of_the_commands_asks_for_a_check() {
    const CHECK: Option<ConfigChange> = Some(ConfigChange::CheckBars);
    let by_register = |device: &FwCfg, key: u16| device.write(0, &key.to_le_bytes());
    let by_dma = |action: u32, length: u32| {
        move |device: &FwCfg, key: u16| {
            put_request(device, REQUEST_AT, selecting(key) | action, length, TARGET);
            device.write(8, &(REQUEST_AT as u32).to_be_bytes())
        }
    };
    type Select<'a> = &'a dyn Fn(&FwCfg, u16) -> Option<ConfigChange>;
    let ways: [Select; 5] = [
        &by_register,
        &by_dma(0, 0),
        &by_dma(CONTROL_READ, 16),
        &by_dma(CONTROL_SKIP, 1),
        // Refused, but selected.
        &by_dma(CONTROL_READ, u32::MAX),
    ];
    for way in ways {
        for write in [0, KEY_WRITE] {
            let (device, loader) = device_with_loader();
            for key in [KEY_DIRECTORY, FILE, FILE + 1, FILE + 3, 0x3000] {
                for other in ways {
                    assert_eq!(other(&device, key), None, "{key:#x}");
                }
            }
            assert_eq!(way(&device, loader | write), CHECK);
            assert_eq!(device.state().key, loader);
            for again in ways {
                assert_eq!(again(&device, loader), None);
            }
        }
    }
    // The answer is there before the check begins.
    let (device, loader) = device_with_loader();
    assert_eq!(by_dma(CONTROL_READ, 16)(&device, loader), CHECK);
    assert_eq!(ram(&device, TARGET, 16), b"etc/table-loader");
    assert_eq!(ram(&device, REQUEST_AT, 4), [0; 4]);
}

/// The guest does not select an item if it only names it.
#[test]
fn a_request_that_does_not_select_asks_for_nothing() {
    let (device, loader) = device_with_loader();
    let control = selecting(loader) & !CONTROL_SELECT;
    assert_eq!(request(&device, control | CONTROL_READ, 4, TARGET), 0);
    // This one is not in RAM.
    assert_eq!(device.write(4, &u32::MAX.to_be_bytes()), None);
    assert_eq!(device.write(8, &[0; 4]), None);
}

/// The VM asks only once, whether it was saved before or after that.
#[test]
fn a_restored_device_knows_whether_it_has_asked() {
    let (old, loader) = device_with_loader();
    let select = |device: &FwCfg| device.write(0, &loader.to_le_bytes());
    let (new, _) = device_with_loader();
    new.set_state(&old.state()).unwrap();
    assert_eq!(select(&new), Some(ConfigChange::CheckBars));

    assert!(select(&old).is_some());
    let (new, _) = device_with_loader();
    new.set_state(&old.state()).unwrap();
    assert_eq!(read_bytes(&new, 3), b"etc");
    assert_eq!(request(&new, CONTROL_READ, 4, TARGET), 0);
    assert_eq!(select(&new), None);
}
