//! The device from which firmware reads the configuration of the VM (S-F3).
//!
//! The interface is described in "QEMU Firmware Configuration (fw_cfg) Device". The device has
//! items, each with a 16-bit key. The guest selects one and reads it from the beginning, byte
//! by byte or with DMA. Some items have fixed keys. The others are files: they have names, and
//! a directory tells their keys. Whoever creates the VM decides which items exist ([`Items`]).
//!
//! The guest cannot change any item. Its mistakes are answered as the interface defines it, or
//! ignored, and never logged (S-G3).

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::address_map::{AddressMap, RegionKind};
use crate::bus::{BusEditor, BusError, ConfigChange, Device};
use crate::device_state::InvalidState;
use crate::memory::GuestMemory;
use crate::saved::format::{crc32, record};
use crate::table_loader;

/// The first port. The data register is the next one.
const PORT: u16 = 0x510;
const PORTS: u8 = 12;

// What an access means depends on its offset and its width.
const SELECTOR: (u64, usize) = (0, 2);
const DATA: (u64, usize) = (1, 1);
/// The address of a DMA request is written here in big-endian order. The second half starts the
/// request.
const DMA: u64 = 4;
const DMA_HIGH: (u64, usize) = (DMA, 4);
const DMA_LOW: (u64, usize) = (DMA + 4, 4);
/// What the address registers read as. It shows that they exist.
const DMA_SIGNATURE: [u8; 8] = *b"QEMU CFG";

const KEY_SIGNATURE: u16 = 0x0000;
const KEY_FEATURES: u16 = 0x0001;
const KEY_DIRECTORY: u16 = 0x0019;
const KEY_FIRST_FILE: u16 = 0x0020;
const KEY_LAST_FILE: u16 = 0x3fff;
/// The guest sets this bit of a key when it wants to write. It does not belong to the number of
/// the item.
const KEY_WRITE: u16 = 1 << 14;

/// The registers for single bytes exist, and those for DMA.
const FEATURES: u32 = 1 << 0 | 1 << 1;

/// Size of an entry in the directory: size, key, two reserved bytes and the name.
const FILE_ENTRY: usize = 64;
/// Longest name of a file. A zero has to follow.
const MAX_NAME: usize = 55;

/// Size of a DMA request in RAM: control, length and address.
const REQUEST: usize = 16;

// Bits of the control field. The upper 16 bits are the key for `CONTROL_SELECT`.
const CONTROL_ERROR: u32 = 1 << 0;
const CONTROL_READ: u32 = 1 << 1;
const CONTROL_SKIP: u32 = 1 << 2;
const CONTROL_SELECT: u32 = 1 << 3;
const CONTROL_WRITE: u32 = 1 << 4;

/// The longest DMA transfer. Pauses and resets wait for the end of a transfer, and the guest
/// could ask for 4 GiB otherwise.
const MAX_TRANSFER: u32 = 1 << 20;

/// The largest possible item. The guest can always read a whole item with one request.
///
/// The directory is compared with this at compile time, and every item when it is added.
pub(crate) const MAX_ITEM: usize = MAX_TRANSFER as usize;
const _: () = {
    let files = (KEY_LAST_FILE - KEY_FIRST_FILE) as usize + 1;
    assert!(4 + files * FILE_ENTRY <= MAX_ITEM);
};

/// What the guest can read. The keys of the files follow from their order, so it belongs to the
/// machine definition (S-G5).
pub(crate) struct Items {
    items: BTreeMap<u16, Box<[u8]>>,
    /// The entries of the directory.
    files: Vec<[u8; FILE_ENTRY]>,
}

impl Items {
    /// Only what tells the guest about the device itself.
    pub(crate) fn new() -> Self {
        let mut items = Self {
            items: BTreeMap::new(),
            files: Vec::new(),
        };
        items.insert(KEY_SIGNATURE, b"QEMU");
        items.insert(KEY_FEATURES, &FEATURES.to_le_bytes());
        items
    }

    /// Adds an item with a fixed key. Numbers are in little-endian order.
    ///
    /// Panics if the key is in use or not possible, or if the item is larger than [`MAX_ITEM`].
    pub(crate) fn add(&mut self, key: u16, content: &[u8]) {
        let for_files = (KEY_FIRST_FILE..=KEY_LAST_FILE).contains(&key);
        assert!(
            key != KEY_DIRECTORY && !for_files && key & KEY_WRITE == 0,
            "no item can have the key {key:#x}"
        );
        self.insert(key, content);
    }

    /// Adds a file.
    ///
    /// Panics if the name is in use or not possible, or if the file is larger than [`MAX_ITEM`].
    pub(crate) fn add_file(&mut self, name: &str, content: &[u8]) {
        let mut field = [0; MAX_NAME + 1];
        assert!(
            !name.is_empty()
                && name.len() <= MAX_NAME
                && name.bytes().all(|b| b.is_ascii_graphic()),
            "no file can have the name {name:?}"
        );
        field[..name.len()].copy_from_slice(name.as_bytes());
        assert!(
            self.files.iter().all(|entry| entry[8..] != field),
            "two files have the name {name:?}"
        );
        let key = usize::from(KEY_FIRST_FILE) + self.files.len();
        assert!(key <= KEY_LAST_FILE.into(), "too many files");
        self.insert(key as u16, content);

        let mut entry = [0; FILE_ENTRY];
        entry[..4].copy_from_slice(&(content.len() as u32).to_be_bytes());
        entry[4..6].copy_from_slice(&(key as u16).to_be_bytes());
        entry[8..].copy_from_slice(&field);
        self.files.push(entry);
    }

    fn insert(&mut self, key: u16, content: &[u8]) {
        assert!(content.len() <= MAX_ITEM, "item {key:#x} is too large");
        match self.items.entry(key) {
            Entry::Vacant(place) => place.insert(content.into()),
            Entry::Occupied(_) => panic!("two items have the key {key:#x}"),
        };
    }

    /// The key of a file.
    fn key(&self, name: &str) -> Option<u16> {
        let is_name = |entry: &[u8; FILE_ENTRY]| {
            let end = 8 + name.len();
            entry[8..end] == *name.as_bytes() && entry[end] == 0
        };
        let entry = self.files.iter().find(|entry| is_name(entry))?;
        Some(u16::from_be_bytes([entry[4], entry[5]]))
    }

    /// All items, with the directory.
    pub(crate) fn finish(mut self) -> BTreeMap<u16, Box<[u8]>> {
        let count = (self.files.len() as u32).to_be_bytes();
        let directory = [&count, self.files.as_flattened()].concat();
        self.insert(KEY_DIRECTORY, &directory);
        self.items
    }
}

/// The name of the file with the content of [`e820`].
pub(crate) const E820: &str = "etc/e820";

/// The file [`E820`], which tells firmware where RAM is (S-F3, S-M2).
///
/// Each entry has the start, the length and the kind, in little-endian order. RAM begins at 0 and
/// has no gap between 640 KiB and 1 MiB. Firmware knows the devices of the machine, so only what
/// it cannot know is reserved here.
pub(crate) fn e820(map: &AddressMap) -> Vec<u8> {
    const RAM: u32 = 1;
    const RESERVED: u32 = 2;

    let mut entries: Vec<(u64, u64, u32)> = Vec::new();
    for region in map.regions() {
        let kind = match region.kind {
            RegionKind::Ram | RegionKind::LegacyRam => RAM,
            RegionKind::IdentityMap | RegionKind::Tss | RegionKind::HostReserved => RESERVED,
            // BARs could not be in a reserved window. The image is not RAM.
            RegionKind::PciWindow
            | RegionKind::PciConfig
            | RegionKind::IoApic
            | RegionKind::LocalApic
            | RegionKind::Tpm
            | RegionKind::Firmware
            | RegionKind::UefiVariables => continue,
        };
        let (start, end) = (region.range.start(), region.range.end());
        match entries.last_mut() {
            Some(last) if last.1 == start && last.2 == kind => last.1 = end,
            _ => entries.push((start, end, kind)),
        }
    }
    let mut table = Vec::new();
    for (start, end, kind) in entries {
        table.extend(start.to_le_bytes());
        table.extend((end - start).to_le_bytes());
        table.extend(kind.to_le_bytes());
    }
    table
}

/// The state of the device, for saving and restoring a VM. The items are not part of it. The
/// restored VM needs the same ones (`FwCfg::check_items`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FwCfgState {
    /// The key of the selected item, without the bit that asks for writing.
    pub key: u16,
    /// How many bytes of the item the guest has read or skipped. It is not more than the item has.
    pub position: u32,
    /// The upper half of the address of the next DMA request.
    pub dma_high: u32,
    /// Whether the guest has ever selected the file with the commands for the tables. Its BARs were
    /// checked then (S-F4), and this happens only once.
    pub loader_selected: bool,
}

record!(FwCfgState {
    key: u16,
    position: u32,
    dma_high: u32,
    loader_selected: bool,
});

/// Shows whether an item is the same in another VM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ItemChecksum {
    /// The key of the item.
    pub key: u16,
    /// The CRC-32 of its content.
    pub checksum: u32,
}

record!(ItemChecksum {
    key: u16,
    checksum: u32,
});

/// The registers, and what the guest does with them. After a reset, the item with the signature
/// is selected.
#[derive(Debug, Default)]
struct Registers {
    key: u16,
    position: u32,
    dma_high: u32,
}

impl Registers {
    fn select(&mut self, key: u16) {
        self.key = key & !KEY_WRITE;
        self.position = 0;
    }

    /// Moves the position and returns where it was. It stays at the end of the item, whose
    /// length is `item`, because everything after that reads as 0.
    fn advance(&mut self, len: u32, item: usize) -> usize {
        let before = self.position;
        let end = u32::try_from(item).unwrap_or(u32::MAX);
        self.position = before.saturating_add(len).min(end);
        before as usize
    }
}

/// The device of a VM.
pub(crate) struct FwCfg {
    items: BTreeMap<u16, Box<[u8]>>,
    memory: Arc<GuestMemory>,
    registers: Mutex<Registers>,
    /// The key of [`table_loader::FILE`].
    loader: Option<u16>,
    /// Whether the guest has selected it.
    loader_selected: AtomicBool,
}

impl fmt::Debug for FwCfg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FwCfg").finish_non_exhaustive()
    }
}

/// What a DMA request asks for could not be done.
struct Refused;

impl FwCfg {
    /// Creates the device and makes it available to the guest. `memory` must be the RAM of the
    /// VM.
    ///
    /// The result is needed only to save and restore the device.
    pub(crate) fn attach(
        editor: &mut BusEditor,
        memory: Arc<GuestMemory>,
        items: Items,
    ) -> Result<Arc<Self>, BusError> {
        let device = Arc::new(Self::new(memory, items));
        editor.add_ports(PORT, PORTS.into(), Arc::<Self>::clone(&device))?;
        Ok(device)
    }

    fn new(memory: Arc<GuestMemory>, items: Items) -> Self {
        Self {
            loader: items.key(table_loader::FILE),
            loader_selected: AtomicBool::new(false),
            items: items.finish(),
            memory,
            registers: Mutex::default(),
        }
    }

    /// Takes the state while all vCPUs are stopped.
    pub(crate) fn state(&self) -> FwCfgState {
        // Names all fields, so that none can be forgotten.
        let Registers {
            key,
            position,
            dma_high,
        } = *self.registers();
        FwCfgState {
            key,
            position,
            dma_high,
            loader_selected: self.loader_selected.load(Ordering::Relaxed),
        }
    }

    /// The checksums of all items, in the order of the keys.
    pub(crate) fn checksums(&self) -> Vec<ItemChecksum> {
        let items = self.items.iter();
        let items = items.map(|(&key, content)| ItemChecksum {
            key,
            checksum: crc32(content),
        });
        items.collect()
    }

    /// Fails if a guest that knows the items of `saved` would find another one here. The error is
    /// the name of the first item that differs.
    pub(crate) fn check_items(&self, saved: &[ItemChecksum]) -> Result<(), String> {
        let new = self.checksums();
        let lacks = |list: &[ItemChecksum], item: &&ItemChecksum| !list.contains(item);
        let changed = saved.iter().filter(|item| lacks(&new, item));
        let changed = changed.chain(new.iter().filter(|item| lacks(saved, item)));
        // The directory has the sizes of the files, so it often differs too, but says less.
        match changed
            .map(|item| item.key)
            .min_by_key(|&key| (key == KEY_DIRECTORY, key))
        {
            Some(key) => Err(self.name(key)),
            None => Ok(()),
        }
    }

    /// The name of an item for messages.
    fn name(&self, key: u16) -> String {
        let entries = self.item(KEY_DIRECTORY).get(4..).unwrap_or_default();
        let mut entries = entries.as_chunks::<FILE_ENTRY>().0.iter();
        match entries.find(|entry| entry[4..6] == key.to_be_bytes()) {
            Some(entry) => {
                let name = entry[8..].split(|&byte| byte == 0).next();
                String::from_utf8_lossy(name.unwrap_or_default()).into_owned()
            }
            None => format!("item {key:#x}"),
        }
    }

    /// Continues with a state, before any vCPU has run.
    pub(crate) fn set_state(&self, state: &FwCfgState) -> Result<(), InvalidState> {
        // Names all fields, so that none can be forgotten.
        let &FwCfgState {
            key,
            position,
            dma_high,
            loader_selected,
        } = state;
        InvalidState::check(
            "firmware configuration device",
            &[
                (key & KEY_WRITE == 0, "key of the selected item"),
                (position as usize <= self.item(key).len(), "position"),
            ],
        )?;
        *self.registers() = Registers {
            key,
            position,
            dma_high,
        };
        self.loader_selected
            .store(loader_selected, Ordering::Relaxed);
        Ok(())
    }

    fn registers(&self) -> MutexGuard<'_, Registers> {
        self.registers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// The content of an item. Unknown items are empty, so they read as 0.
    fn item(&self, key: u16) -> &[u8] {
        self.items.get(&key).map_or(&[], |item| item)
    }

    /// What to do after the guest has selected this key.
    ///
    /// The firmware selects the file with the commands for the ACPI tables for the first time right
    /// after it has given addresses to the BARs, or has failed to. Nothing else tells that this is
    /// over (S-F4).
    fn after_selection(&self, key: u16) -> Option<ConfigChange> {
        let is_first = self.loader == Some(key & !KEY_WRITE)
            && !self.loader_selected.swap(true, Ordering::Relaxed);
        is_first.then_some(ConfigChange::CheckBars)
    }

    /// Reads the next byte of the selected item.
    fn next_byte(&self) -> u8 {
        let mut registers = self.registers();
        let item = self.item(registers.key);
        let position = registers.advance(1, item.len());
        item.get(position).copied().unwrap_or(0)
    }

    /// Handles the DMA request at `address`. If that is not in RAM, there is no place for an
    /// answer, and nothing happens.
    fn handle_request(&self, address: u64) -> Option<ConfigChange> {
        let place = self.memory.segments(address, REQUEST as u64)?;
        // Read only once, because the guest can change it at any time (S-G4).
        let mut request = [0; REQUEST];
        self.memory.read_at(&place, 0, &mut request)?;
        let [c0, c1, c2, c3, l0, l1, l2, l3, target @ ..] = request;
        let control = u32::from_be_bytes([c0, c1, c2, c3]);
        let length = u32::from_be_bytes([l0, l1, l2, l3]);
        let result = match self.transfer(control, length, u64::from_be_bytes(target)) {
            Ok(()) => 0,
            Err(Refused) => CONTROL_ERROR,
        };
        // It cannot fail, because the place was checked.
        let _ = self.memory.write_at(&place, 0, &result.to_be_bytes());
        // Also if the transfer was refused, because the item is selected then too.
        let selects = control & CONTROL_SELECT != 0;
        selects.then(|| self.after_selection((control >> 16) as u16))?
    }

    /// Does what the request asks for. A refused transfer changes neither RAM nor the position.
    /// If the request also selects an item, that is done before.
    fn transfer(&self, control: u32, length: u32, target: u64) -> Result<(), Refused> {
        let mut registers = self.registers();
        if control & CONTROL_SELECT != 0 {
            registers.select((control >> 16) as u16);
        }
        if control & (CONTROL_READ | CONTROL_WRITE | CONTROL_SKIP) == 0 {
            return Ok(());
        }
        if length > MAX_TRANSFER {
            return Err(Refused);
        }
        let item = self.item(registers.key);
        if control & CONTROL_READ != 0 {
            let len = u64::from(length);
            let target = self.memory.segments(target, len).ok_or(Refused)?;
            let position = registers.advance(length, item.len());
            // Other vCPUs do not have to wait for the copy, because items never change.
            drop(registers);
            let content = item.get(position..).unwrap_or_default();
            let content = &content[..content.len().min(length as usize)];
            self.memory.write_at(&target, 0, content).ok_or(Refused)?;
            const ZEROS: [u8; 0x1000] = [0; 0x1000];
            let mut written = content.len() as u64;
            while written < len {
                let zeros = &ZEROS[..(len - written).min(0x1000) as usize];
                let result = self.memory.write_at(&target, written, zeros);
                result.ok_or(Refused)?;
                written += zeros.len() as u64;
            }
            Ok(())
        } else if control & CONTROL_WRITE != 0 {
            // No item can be written.
            Err(Refused)
        } else {
            registers.advance(length, item.len());
            Ok(())
        }
    }
}

impl Device for FwCfg {
    fn read(&self, offset: u64, data: &mut [u8]) -> Option<ConfigChange> {
        if (offset, data.len()) == DATA {
            data.fill(self.next_byte());
        } else if let Some(offset) = offset.checked_sub(DMA) {
            let signature = DMA_SIGNATURE.iter().skip(offset as usize);
            for (to, from) in data.iter_mut().zip(signature) {
                *to = *from;
            }
        }
        // The selector cannot be read.
        None
    }

    fn write(&self, offset: u64, data: &[u8]) -> Option<ConfigChange> {
        match ((offset, data.len()), data) {
            (SELECTOR, &[low, high]) => {
                let key = u16::from_le_bytes([low, high]);
                self.registers().select(key);
                return self.after_selection(key);
            }
            (DMA_HIGH, &[a, b, c, d]) => {
                self.registers().dma_high = u32::from_be_bytes([a, b, c, d]);
            }
            (DMA_LOW, &[a, b, c, d]) => {
                // Used only once, so a guest can leave it out for addresses below 4 GiB.
                let high = std::mem::take(&mut self.registers().dma_high);
                let low = u32::from_be_bytes([a, b, c, d]);
                return self.handle_request(u64::from(high) << 32 | u64::from(low));
            }
            // This includes the data register, which is read-only.
            _ => {}
        }
        None
    }
}

#[cfg(test)]
mod tests;
