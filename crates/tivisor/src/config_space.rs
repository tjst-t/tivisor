//! The configuration space of a PCI function and the rules for writing to it (S-E2,
//! S-E3).

use crate::bus::{ConfigChange, Space};
use crate::range_map::AddressRange;

/// Size of the space of a conventional PCI function. The devices on bus 0 look like those, but not the
/// root ports (S-E1).
const CONVENTIONAL_SIZE: usize = 256;

/// Size of the space of a PCI Express function. The part after the first 256 bytes has capabilities
/// of its own. Zeros mean that there are none.
const EXPRESS_SIZE: usize = 4096;

const VENDOR_ID: usize = 0x00;
const DEVICE_ID: usize = 0x02;
pub(crate) const COMMAND: usize = 0x04;
pub(crate) const STATUS: usize = 0x06;
const REVISION: usize = 0x08;
const CLASS: usize = 0x09;
pub(crate) const HEADER_TYPE: usize = 0x0e;
/// The first register of the BARs.
pub(crate) const BARS: usize = 0x10;
const SUBSYSTEM_VENDOR_ID: usize = 0x2c;
const SUBSYSTEM_ID: usize = 0x2e;
pub(crate) const CAPABILITIES: usize = 0x34;
const INTERRUPT_LINE: usize = 0x3c;
const HEADER_SIZE: usize = 0x40;

// Registers that only a bridge has.
const PRIMARY_BUS: usize = 0x18;
const SECONDARY_BUS: usize = 0x19;
const SUBORDINATE_BUS: usize = 0x1a;
/// The first of the registers for the windows of memory.
pub(crate) const BRIDGE_WINDOWS: usize = 0x20;
const BRIDGE_CONTROL: usize = 0x3e;

// Bits of the command register.
const PORTS_ENABLE: u16 = 1 << 0;
const MEMORY_ENABLE: u16 = 1 << 1;
const BUS_MASTER: u16 = 1 << 2;
/// What to do after parity errors and other errors. There are none, but a bridge keeps the bits.
const ERROR_BITS: u16 = 1 << 6 | 1 << 8;
/// The bits that every function has.
const COMMAND_BITS: u16 = PORTS_ENABLE | MEMORY_ENABLE | BUS_MASTER;

/// Bit of the status register: the function has a list of capabilities.
pub(crate) const HAS_CAPABILITIES: u8 = 1 << 4;

/// Value of the header type: a bridge.
const BRIDGE: u8 = 1;
/// Bit of the header type: the device has more functions.
pub(crate) const MULTIFUNCTION: u8 = 1 << 7;

/// ID of the capability that every PCI Express function has.
pub(crate) const EXPRESS_CAPABILITY: u8 = 0x10;

/// Number of registers for BARs. A 64-bit BAR needs two of them.
pub(crate) const BAR_COUNT: usize = 6;

/// What a BAR contains and where it can be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BarKind {
    /// Memory below 4 GiB.
    Memory32,
    /// Memory anywhere.
    Memory64 {
        /// Whether reads have no side effects.
        prefetchable: bool,
    },
    /// I/O ports.
    Ports,
}

/// The fixed properties of a BAR.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bar {
    /// Its kind.
    pub kind: BarKind,
    /// Its size, a power of two.
    pub size: u64,
}

impl Bar {
    pub(crate) fn space(self) -> Space {
        match self.kind {
            BarKind::Memory32 | BarKind::Memory64 { .. } => Space::Memory,
            BarKind::Ports => Space::Ports,
        }
    }

    /// Checks the size.
    fn is_valid(self) -> bool {
        let sizes = match self.kind {
            BarKind::Memory32 => 1 << 4..=1 << 31,
            BarKind::Memory64 { .. } => 1 << 4..=1 << 63,
            BarKind::Ports => 1 << 2..=1 << 8,
        };
        self.size.is_power_of_two() && sizes.contains(&self.size)
    }
}

/// The addresses that a bridge passes on to the functions behind it. A BAR of any kind of memory can
/// be in each of the windows (S-E3).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BridgeWindows {
    /// The window below 4 GiB, for BARs that are not prefetchable.
    pub memory_32: Option<AddressRange>,
    /// The window for prefetchable BARs.
    pub memory_64: Option<AddressRange>,
}

impl BridgeWindows {
    /// Each window is a multiple of this.
    pub(crate) const UNIT: u64 = 1 << 20;

    /// What the registers from [`BRIDGE_WINDOWS`] say. A window whose limit is below its base does
    /// not exist.
    pub(crate) fn of_registers([memory, prefetchable, base, limit]: [u32; 4]) -> Self {
        let window = |register: u32, base_high: u32, limit_high: u32| {
            let address =
                |low: u32, high: u32| u64::from(high) << 32 | u64::from(low & 0xfff0) << 16;
            let start = address(register, base_high);
            // Without the last address of all, so that the end does not overflow.
            let end = (address(register >> 16, limit_high) | 0xf_ffff).saturating_add(1);
            AddressRange::new(start, end.checked_sub(start)?).ok()
        };
        Self {
            memory_32: window(memory, 0, 0),
            memory_64: window(prefetchable, base, limit),
        }
    }

    /// The other direction. The windows must be multiples of [`Self::UNIT`], and the first must be
    /// below 4 GiB.
    fn registers(self) -> [u32; 4] {
        // The base of a closed window is above its limit.
        let ends = |window: Option<AddressRange>| {
            window.map_or((Self::UNIT, 0), |w| (w.start(), w.end() - 1))
        };
        let low = |(start, last): (u64, u64)| {
            let bits = |address: u64| (address >> 16) as u32 & 0xfff0;
            bits(last) << 16 | bits(start)
        };
        let (memory, prefetchable) = (ends(self.memory_32), ends(self.memory_64));
        let high = |address: u64| (address >> 32) as u32;
        [
            low(memory),
            low(prefetchable) | Self::HAS_64_BITS,
            high(prefetchable.0),
            high(prefetchable.1),
        ]
    }

    /// Bit of the base and of the limit of the prefetchable window: it has the upper registers.
    const HAS_64_BITS: u32 = 0x0001_0001;

    /// The windows, in no particular order.
    pub(crate) fn iter(self) -> impl Iterator<Item = AddressRange> {
        self.memory_32.into_iter().chain(self.memory_64)
    }
}

/// What a PCI Express function is. This must agree with its place, or some guests do not use it
/// (S-E1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExpressKind {
    /// A device behind a root port.
    Endpoint,
    /// A port on bus 0.
    RootPort {
        /// The number of the port. No other port may have it.
        number: u8,
    },
    /// A port on bus 0 behind which devices come and go while the VM runs. It has a slot, which is
    /// empty at first (`ConfigSpace::set_present`).
    HotplugPort {
        /// The number of the port, and of its slot. No other port may have it.
        number: u8,
    },
}

/// 2.5 GT/s and 1 lane, as in the capabilities and the status of a link.
const LINK: u16 = 1 << 0 | 1 << 4;

// Offsets from the start of the capability for PCI Express.
const LINK_STATUS: usize = 0x12;
const SLOT_STATUS: usize = 0x1a;

/// Bit of the status of the link: there is a device at its other end.
const LINK_ACTIVE: u16 = 1 << 13;
/// Bit of the status of the slot: there is a device in it.
const PRESENT: u16 = 1 << 6;
/// Bits of the status of the slot: whether it has a device, or [`LINK_ACTIVE`], has changed. The guest
/// clears them.
const SLOT_CHANGED: u16 = 1 << 3 | 1 << 8;

/// What the registers of a function say about its place in the VM.
///
/// The control thread has to know about every change of these values.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Decoding {
    /// Each BAR at the index of its first register. The address is `None` while the
    /// guest has disabled the BAR.
    pub bars: [Option<(Bar, Option<u64>)>; BAR_COUNT],
    /// Whether the function may access RAM and send interrupts (S-E7).
    pub bus_master: bool,
    /// How often the guest has turned `bus_master` off. It can be on again before the
    /// control thread looks, but the vCPU that turned it off still has to wait for I/O.
    pub bus_master_stops: u64,
    /// For a bridge, what it passes on now. The guest can close both windows with one bit.
    pub windows: Option<BridgeWindows>,
}

/// Whether a write to the configuration space of any function sets the bus master bit to 0,
/// if that bit is writable. A write never crosses a multiple of 4.
pub(crate) fn clears_bus_master(offset: usize, data: &[u8]) -> bool {
    offset == COMMAND && data.first().is_some_and(|low| low & BUS_MASTER as u8 == 0)
}

/// What a function is. The guest chooses its driver by these values, so they belong to
/// the machine definition (S-G5).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Identity {
    /// Vendor ID.
    pub vendor: u16,
    /// Device ID.
    pub device: u16,
    /// Revision ID.
    pub revision: u8,
    /// Base class, subclass and programming interface.
    pub class: [u8; 3],
    /// Vendor ID of the subsystem.
    pub subsystem_vendor: u16,
    /// ID of the subsystem.
    pub subsystem: u16,
}

/// The registers of a function.
///
/// Each bit is read-only, writable, or cleared by writing 1. All bits are read-only
/// until a rule says otherwise. A device that reacts to a write must look at the value
/// of the register after the write, not at the written data. Then accesses of every
/// width have the same effect.
///
/// The methods for the VMM panic if an offset is outside the space or a BAR is not
/// possible. Those for the guest accept everything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigSpace {
    values: Box<[u8]>,
    writable: Box<[u8]>,
    cleared_by_ones: Box<[u8]>,
    bars: [Option<Bar>; BAR_COUNT],
    /// Register with the pointer that ends the list of capabilities.
    last_pointer: usize,
    /// Where the next capability can begin.
    free: usize,
    /// As in [`Decoding`].
    bus_master_stops: u64,
    is_bridge: bool,
    /// Where the capability for PCI Express is, if this is a port for [`Self::set_present`].
    slot: Option<usize>,
}

impl ConfigSpace {
    /// Which bits the guest can write, and which it can clear.
    #[cfg(test)]
    pub(crate) fn masks(&self) -> (&[u8], &[u8]) {
        (&self.writable, &self.cleared_by_ones)
    }

    /// A conventional function with a header of type 0. It has no BARs, capabilities or
    /// interrupt pin (S-X5). Only the interrupt line and three bits of the command
    /// register are writable. The guest can always read those bits back, because
    /// firmware gives up a feature whose bit does not stay (S-W1).
    pub fn new(identity: &Identity) -> Self {
        let mut space = Self::without_type(identity);
        space.set(SUBSYSTEM_VENDOR_ID, identity.subsystem_vendor.to_le_bytes());
        space.set(SUBSYSTEM_ID, identity.subsystem.to_le_bytes());
        space
    }

    /// A bridge, which has a header of type 1. The guest chooses the numbers of its buses and the
    /// windows of memory. There is no window for I/O ports, no BAR and no interrupt pin.
    ///
    /// The bit for a reset of the secondary bus stays 0, because there is no such reset (S-E8). The
    /// subsystem would need a capability, so it is ignored.
    pub(crate) fn bridge(identity: &Identity) -> Self {
        let mut space = Self::without_type(identity);
        space.is_bridge = true;
        space.set(HEADER_TYPE, [BRIDGE]);
        let command = COMMAND_BITS | ERROR_BITS;
        space.make_writable(COMMAND, command.to_le_bytes());
        // The two bits for errors on the other side.
        space.make_writable(BRIDGE_CONTROL, [0b11, 0]);
        for bus in [PRIMARY_BUS, SECONDARY_BUS, SUBORDINATE_BUS] {
            space.make_writable(bus, [0xff]);
        }
        const WRITABLE: [u32; 4] = [0xfff0_fff0, 0xfff0_fff0, u32::MAX, u32::MAX];
        for (register, writable) in (BRIDGE_WINDOWS..).step_by(4).zip(WRITABLE) {
            space.make_writable(register, writable.to_le_bytes());
        }
        space.set_bridge(0, BridgeWindows::default());
        space
    }

    /// Puts one bus behind a bridge on bus 0, and sets its windows. Bus 0 means none.
    pub(crate) fn set_bridge(&mut self, bus: u8, windows: BridgeWindows) {
        self.set(PRIMARY_BUS, [0, bus, bus]);
        for (register, value) in (BRIDGE_WINDOWS..).step_by(4).zip(windows.registers()) {
            self.set(register, value.to_le_bytes());
        }
    }

    /// For a bridge on bus 0: whether accesses to the configuration space of this bus go to the bus
    /// right behind it. The guest can write any numbers.
    pub(crate) fn leads_to_bus(&self, bus: u8) -> bool {
        let [secondary, subordinate] = self.get(SECONDARY_BUS);
        // Before the guest has given it a number, the bridge would hide bus 0.
        self.is_bridge && bus != 0 && bus == secondary && bus <= subordinate
    }

    fn without_type(identity: &Identity) -> Self {
        let zeros = || vec![0; CONVENTIONAL_SIZE].into_boxed_slice();
        let mut space = Self {
            values: zeros(),
            writable: zeros(),
            cleared_by_ones: zeros(),
            bars: [None; BAR_COUNT],
            last_pointer: CAPABILITIES,
            free: HEADER_SIZE,
            bus_master_stops: 0,
            is_bridge: false,
            slot: None,
        };
        let [base, sub, interface] = identity.class;
        space.set(VENDOR_ID, identity.vendor.to_le_bytes());
        space.set(DEVICE_ID, identity.device.to_le_bytes());
        space.set(REVISION, [identity.revision]);
        space.set(CLASS, [interface, sub, base]);
        space.make_writable(INTERRUPT_LINE, [0xff]);
        space.make_writable(COMMAND, COMMAND_BITS.to_le_bytes());
        space
    }

    /// Adds a BAR whose first register has this index.
    ///
    /// The bits below the size are read-only, so the guest finds the size by writing
    /// ones, without any special case here (S-E3).
    pub fn add_bar(&mut self, index: u8, bar: Bar) {
        let index = usize::from(index);
        let is_64 = |bar: Bar| matches!(bar.kind, BarKind::Memory64 { .. });
        let before = index.checked_sub(1).and_then(|i| self.bars[i]);
        assert!(
            bar.is_valid()
                && self.bars[index].is_none()
                && !before.is_some_and(is_64)
                && (!is_64(bar) || self.bars[index + 1].is_none()),
            "BAR {index} cannot be {bar:?}"
        );
        let flags = match bar.kind {
            BarKind::Memory32 => 0,
            BarKind::Memory64 { prefetchable } => 0b0100 | u8::from(prefetchable) << 3,
            BarKind::Ports => 0b01,
        };
        let register = BARS + index * 4;
        let address_bits = !(bar.size - 1);
        self.set(register, [flags]);
        if is_64(bar) {
            self.make_writable(register, address_bits.to_le_bytes());
        } else {
            self.make_writable(register, (address_bits as u32).to_le_bytes());
        }
        self.bars[index] = Some(bar);
    }

    /// Adds a capability to the end of the list and returns its offset. `body` is what
    /// follows the ID and the pointer to the next capability.
    ///
    /// The capabilities are next to each other from 0x40 in the order in which they are
    /// added. That order belongs to the machine definition (S-E2). A function that has
    /// other registers after the header must not use this.
    ///
    /// Panics if the space is full.
    pub fn add_capability(&mut self, id: u8, body: &[u8]) -> usize {
        let start = self.free;
        let end = start + 2 + body.len();
        // The rest of the space of a PCI Express function has another list.
        assert!(end <= CONVENTIONAL_SIZE, "no room for capability {id:#x}");
        self.set(self.last_pointer, [start as u8]);
        self.set(start, [id, 0]);
        self.values[start + 2..end].copy_from_slice(body);
        self.values[STATUS] |= HAS_CAPABILITIES;
        self.last_pointer = start + 1;
        self.free = end.next_multiple_of(4);
        start
    }

    /// Makes this a PCI Express function: gives it the capability for that, at the end of the list,
    /// and a space of 4096 bytes.
    ///
    /// The link has the lowest speed and one lane, because there is no real one. The function cannot be
    /// reset alone (S-E8). The bits that would turn the link off, train it again or reset the function
    /// stay 0.
    ///
    /// Only [`ExpressKind::HotplugPort`] has a slot. **A restore refuses other read-only bits than the
    /// saved ones, so none of these values can change after a release.** For that port, 2.1 in
    /// `07-hotplug.md` has all of them, and why they are right.
    pub fn make_express(&mut self, kind: ExpressKind) {
        const VERSION: u16 = 2;
        const LEN: usize = 0x3c;
        // Offsets from the start of the capability.
        const DEVICE_CONTROL: usize = 0x08;
        const LINK_CONTROL: usize = 0x10;
        const ROOT_CONTROL: usize = 0x1c;

        let (kind, number, has_slot) = match kind {
            ExpressKind::Endpoint => (0, 0, false),
            ExpressKind::RootPort { number } => (4, number, false),
            ExpressKind::HotplugPort { number } => (4, number, true),
        };
        for bytes in [
            &mut self.values,
            &mut self.writable,
            &mut self.cleared_by_ones,
        ] {
            let mut larger = std::mem::take(bytes).into_vec();
            larger.resize(EXPRESS_SIZE, 0);
            *bytes = larger.into_boxed_slice();
        }
        let start = self.add_capability(EXPRESS_CAPABILITY, &[0; LEN - 2]);
        self.set(start + 0x02, (VERSION | kind << 4).to_le_bytes());
        // Errors are reported by the role of the function, as version 1.1 and later want.
        self.set(start + 0x04, (1_u32 << 15).to_le_bytes());
        // Relaxed ordering and no snoop are allowed, and a read has at most 512 bytes. A payload has
        // at most 128, which is the only size here, so those bits are read-only.
        self.set(start + DEVICE_CONTROL, 0x2810_u16.to_le_bytes());
        self.make_writable(start + DEVICE_CONTROL, 0x781f_u16.to_le_bytes());
        // Bit 22 allows that there is no power management of the link.
        let link = u32::from(LINK) | 1 << 22 | u32::from(number) << 24;
        self.set(start + 0x0c, link.to_le_bytes());
        self.make_writable(start + LINK_CONTROL, 0x00c3_u16.to_le_bytes());
        self.set(start + LINK_STATUS, LINK.to_le_bytes());
        // The supported speeds.
        self.set(start + 0x2c, (1_u32 << 1).to_le_bytes());
        if self.is_bridge {
            // Which errors and events the port reports. There are none.
            self.make_writable(start + ROOT_CONTROL, [0xf]);
        }
        if has_slot {
            self.add_slot(start, number);
        }
    }

    /// Changes the capability of a root port, which begins at `start`, to that of a port with a slot for
    /// hotplug.
    ///
    /// The guest can set the bits that allow interrupts, but there are none. ACPI tells it about
    /// changes, and `_OSC` does not let it use these registers (D-29).
    fn add_slot(&mut self, start: usize, number: u8) {
        const CAPABILITIES: usize = 0x02;
        const DEVICE_CONTROL: usize = 0x08;
        const LINK_CAPABILITIES: usize = 0x0c;
        const SLOT_CAPABILITIES: usize = 0x14;
        const SLOT_CONTROL: usize = 0x18;
        const HAS_SLOT: u16 = 1 << 8;
        const REPORTS_LINK_ACTIVE: u32 = 1 << 20;
        const HOTPLUG: u32 = 1 << 6;
        /// There is nothing to wait for after a write to the control register.
        const NO_COMMAND_COMPLETED: u32 = 1 << 18;
        /// Interrupts: when the slot gets or loses its device, for all events, and when the link does.
        const SLOT_CONTROL_BITS: u16 = 1 << 3 | 1 << 5 | 1 << 12;

        let port = u16::from_le_bytes(self.get(start + CAPABILITIES));
        self.set(start + CAPABILITIES, (port | HAS_SLOT).to_le_bytes());
        // Real ports have only the bits for errors here. The fixed port of S-E1 has more, and must keep
        // them.
        self.set(start + DEVICE_CONTROL, [0; 2]);
        self.make_writable(start + DEVICE_CONTROL, 0x000f_u16.to_le_bytes());
        let link = u32::from_le_bytes(self.get(start + LINK_CAPABILITIES));
        let link = link | REPORTS_LINK_ACTIVE;
        self.set(start + LINK_CAPABILITIES, link.to_le_bytes());
        let slot = HOTPLUG | NO_COMMAND_COMPLETED | u32::from(number) << 19;
        self.set(start + SLOT_CAPABILITIES, slot.to_le_bytes());
        self.make_writable(start + SLOT_CONTROL, SLOT_CONTROL_BITS.to_le_bytes());
        self.make_cleared_by_ones(start + SLOT_STATUS, SLOT_CHANGED.to_le_bytes());
        self.slot = Some(start);
    }

    /// For [`ExpressKind::HotplugPort`]: shows whether there is a device behind it.
    pub(crate) fn set_present(&mut self, is_present: bool) {
        let start = self.slot.expect("this port has a slot");
        let bit = |bit| if is_present { bit } else { 0 };
        self.set(start + LINK_STATUS, (LINK | bit(LINK_ACTIVE)).to_le_bytes());
        let status = u16::from_le_bytes(self.get(start + SLOT_STATUS));
        let status = status & !PRESENT | bit(PRESENT);
        self.set(start + SLOT_STATUS, status.to_le_bytes());
    }

    /// For the same port: tells the guest that this has changed. It was not so at the start of the VM.
    pub(crate) fn note_change_of_presence(&mut self) {
        let start = self.slot.expect("this port has a slot");
        let status = u16::from_le_bytes(self.get(start + SLOT_STATUS));
        self.set(start + SLOT_STATUS, (status | SLOT_CHANGED).to_le_bytes());
    }

    /// Where the registers put the function now.
    pub fn decoding(&self) -> Decoding {
        let command = u16::from_le_bytes(self.get(COMMAND));
        let decode = |index: usize| {
            let bar = self.bars[index]?;
            let register = BARS + index * 4;
            let value = match bar.kind {
                BarKind::Memory64 { .. } => u64::from_le_bytes(self.get(register)),
                _ => u32::from_le_bytes(self.get(register)).into(),
            };
            let enable = match bar.space() {
                Space::Memory => MEMORY_ENABLE,
                Space::Ports => PORTS_ENABLE,
            };
            let address = (command & enable != 0).then_some(value & !(bar.size - 1));
            Some((bar, address))
        };
        Decoding {
            bars: std::array::from_fn(decode),
            bus_master: command & BUS_MASTER != 0,
            bus_master_stops: self.bus_master_stops,
            windows: self.is_bridge.then(|| {
                if command & MEMORY_ENABLE == 0 {
                    return BridgeWindows::default();
                }
                BridgeWindows::of_registers(std::array::from_fn(|i| {
                    u32::from_le_bytes(self.get(BRIDGE_WINDOWS + i * 4))
                }))
            }),
        }
    }

    /// Bytes of a register.
    pub fn get<const N: usize>(&self, offset: usize) -> [u8; N] {
        std::array::from_fn(|i| self.values[offset + i])
    }

    /// Sets bytes of a register, whatever the guest may do with them.
    pub fn set<const N: usize>(&mut self, offset: usize, value: [u8; N]) {
        self.values[offset..offset + N].copy_from_slice(&value);
    }

    /// Lets the guest write the bits that are set in `mask`, and no others of these
    /// bytes.
    pub fn make_writable<const N: usize>(&mut self, offset: usize, mask: [u8; N]) {
        self.writable[offset..offset + N].copy_from_slice(&mask);
    }

    /// Lets the guest clear the bits that are set in `mask` by writing 1 to them, and no
    /// others of these bytes.
    pub fn make_cleared_by_ones<const N: usize>(&mut self, offset: usize, mask: [u8; N]) {
        self.cleared_by_ones[offset..offset + N].copy_from_slice(&mask);
    }

    /// All bytes, for saving them.
    pub(crate) fn values(&self) -> &[u8] {
        &self.values
    }

    /// The bits of each byte that only the VMM can change. They are the same as long as the
    /// device exists.
    pub(crate) fn read_only(&self) -> impl Iterator<Item = u8> {
        let rules = self.writable.iter().zip(&self.cleared_by_ones);
        rules.map(|(writable, cleared_by_ones)| !(writable | cleared_by_ones))
    }

    /// Replaces all bytes by saved ones, without any effect on the device. The caller has
    /// checked the size and the read-only bits.
    pub(crate) fn set_values(&mut self, values: &[u8]) {
        self.values.copy_from_slice(values);
    }

    /// Reads for the guest. Bytes outside the space are left as they are.
    pub fn read(&self, offset: usize, data: &mut [u8]) {
        for (to, from) in data.iter_mut().zip(self.values.iter().skip(offset)) {
            *to = *from;
        }
    }

    /// Writes for the guest, as far as the rules allow it. Returns the change that the
    /// function has to ask for if its [`Decoding`] is not the same as before.
    #[must_use = "the device needs this change"]
    pub fn write(&mut self, offset: usize, data: &[u8]) -> Option<ConfigChange> {
        let before = self.decoding();
        let rules = self.writable.iter().zip(&self.cleared_by_ones);
        let bytes = self.values.iter_mut().zip(rules).skip(offset);
        for ((value, (writable, cleared_by_ones)), new) in bytes.zip(data) {
            *value = (*value & !writable | new & writable) & !(new & cleared_by_ones);
        }
        let after = self.decoding();
        self.bus_master_stops += u64::from(before.bus_master && !after.bus_master);
        (after != before).then_some(ConfigChange::UpdatePci(None))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REGISTER: usize = 0x40;

    /// A function with a register that has bits of every kind.
    fn space() -> ConfigSpace {
        let mut space = ConfigSpace::new(&Identity::default());
        space.set(REGISTER, 0xff00_5aff_u32.to_le_bytes());
        space.make_writable(REGISTER, 0x0000_ff0f_u32.to_le_bytes());
        space.make_cleared_by_ones(REGISTER, 0x0ff0_0000_u32.to_le_bytes());
        space
    }

    fn register(space: &ConfigSpace) -> u32 {
        u32::from_le_bytes(space.get(REGISTER))
    }

    #[test]
    fn the_header_identifies_the_function() {
        let mut space = ConfigSpace::new(&Identity {
            vendor: 0x1122,
            device: 0x3344,
            revision: 0x55,
            class: [0x66, 0x77, 0x88],
            subsystem_vendor: 0x99aa,
            subsystem: 0xbbcc,
        });
        let mut expected = [0; CONVENTIONAL_SIZE];
        expected[..4].copy_from_slice(&[0x22, 0x11, 0x44, 0x33]);
        expected[8..12].copy_from_slice(&[0x55, 0x88, 0x77, 0x66]);
        expected[0x2c..0x30].copy_from_slice(&[0xaa, 0x99, 0xcc, 0xbb]);
        assert_eq!(space.get(0), expected);

        // Only the interrupt line and the command keep what the guest writes.
        let change = space.write(0, &[0xff; CONVENTIONAL_SIZE]);
        assert_eq!(
            change,
            Some(ConfigChange::UpdatePci(None)),
            "the bus master bit"
        );
        expected[0x3c] = 0xff;
        expected[4] = 0b111;
        assert_eq!(space.get(0), expected);
        let change = space.write(0, &[0; CONVENTIONAL_SIZE]);
        assert_eq!(change, Some(ConfigChange::UpdatePci(None)));
        expected[0x3c] = 0;
        expected[4] = 0;
        assert_eq!(space.get(0), expected);
    }

    #[test]
    fn each_bit_follows_its_rule() {
        let mut space = space();
        assert_eq!(space.write(REGISTER, &[0; 4]), None);
        assert_eq!(register(&space), 0xff00_00f0);
        assert_eq!(space.write(REGISTER, &[0xff; 4]), None);
        assert_eq!(register(&space), 0xf000_ffff);
        // A cleared bit does not come back, except by the VMM.
        assert_eq!(space.write(REGISTER, &[0; 4]), None);
        assert_eq!(register(&space), 0xf000_00f0);
        space.set(REGISTER, [0xff; 4]);
        assert_eq!(register(&space), 0xffff_ffff);
    }

    #[test]
    fn a_write_has_the_same_result_in_every_width() {
        for value in [0, 0xffff_ffff, 0x1234_5678, 0x0f0f_a5a5_u32] {
            let data = value.to_le_bytes();
            let mut whole = space();
            assert_eq!(whole.write(REGISTER, &data), None);
            for width in [1, 2] {
                let mut parts = space();
                for (i, part) in data.chunks(width).enumerate() {
                    assert_eq!(parts.write(REGISTER + i * width, part), None);
                }
                assert_eq!(parts, whole, "{value:#x} in parts of {width}");
            }
        }
    }

    #[test]
    fn accesses_outside_the_space_do_nothing() {
        let mut space = space();
        let before = space.clone();
        for offset in [CONVENTIONAL_SIZE, 0xffc, usize::MAX] {
            assert_eq!(space.write(offset, &[0xff; 4]), None);
            let mut data = [0xa5; 4];
            space.read(offset, &mut data);
            assert_eq!(data, [0xa5; 4], "{offset:#x}");
        }
        assert_eq!(space, before);
    }

    const COMMAND_ALL: [u8; 2] = [0b111, 0];

    fn with_bar(index: u8, kind: BarKind, size: u64) -> ConfigSpace {
        let mut space = ConfigSpace::new(&Identity::default());
        space.add_bar(index, Bar { kind, size });
        space
    }

    /// Writes registers of 4 bytes and returns what they contain then.
    fn write_and_read<const N: usize>(
        space: &mut ConfigSpace,
        offset: usize,
        values: [u32; N],
    ) -> [u32; N] {
        for (i, value) in values.into_iter().enumerate() {
            let _ = space.write(offset + i * 4, &value.to_le_bytes());
        }
        std::array::from_fn(|i| u32::from_le_bytes(space.get(offset + i * 4)))
    }

    #[test]
    fn ones_show_the_size_of_a_bar() {
        const ONES: u32 = u32::MAX;
        let prefetchable = BarKind::Memory64 { prefetchable: true };
        let other = BarKind::Memory64 {
            prefetchable: false,
        };
        for (kind, size, low, high) in [
            (BarKind::Memory32, 0x10, 0xffff_fff0, 0),
            (BarKind::Memory32, 0x1000, 0xffff_f000, 0),
            (BarKind::Memory32, 1 << 31, 0x8000_0000, 0),
            (BarKind::Ports, 4, 0xffff_fffd, 0),
            (BarKind::Ports, 0x100, 0xffff_ff01, 0),
            (prefetchable, 0x1_0000, 0xffff_000c, ONES),
            (other, 1 << 32, 0x4, ONES),
            (prefetchable, 1 << 63, 0xc, 0x8000_0000),
        ] {
            let mut space = with_bar(2, kind, size);
            let _ = space.write(COMMAND, &COMMAND_ALL);
            // The registers around the BAR do not exist.
            let values = write_and_read(&mut space, BARS + 4, [ONES; 4]);
            assert_eq!(values, [0, low, high, 0], "{kind:?} {size:#x}");
            let values = write_and_read(&mut space, BARS + 4, [0; 4]);
            let flags = low & (size as u32).wrapping_sub(1);
            assert_eq!(values, [0, flags, 0, 0], "{kind:?} {size:#x}");
        }
    }

    #[test]
    fn each_enable_bit_controls_its_own_kind() {
        let mut space = with_bar(0, BarKind::Memory32, 0x1000);
        space.add_bar(
            1,
            Bar {
                kind: BarKind::Ports,
                size: 0x10,
            },
        );
        write_and_read(&mut space, BARS, [0xc000_0000, 0x1230]);
        for command in 0..8u8 {
            let _ = space.write(COMMAND, &[command]);
            let decoding = space.decoding();
            let address = |i: usize| decoding.bars[i].unwrap().1;
            assert_eq!(address(0), (command & 2 != 0).then_some(0xc000_0000));
            assert_eq!(address(1), (command & 1 != 0).then_some(0x1230));
            assert_eq!(decoding.bus_master, command & 4 != 0);
            // The bit is on from 4 to 7 and never turned off.
            assert_eq!(decoding.bus_master_stops, 0);
            assert_eq!(space.get(COMMAND), [command, 0]);
        }
    }

    #[test]
    fn only_a_new_decoding_is_a_change() {
        let changed = Some(ConfigChange::UpdatePci(None));
        let mut space = with_bar(2, BarKind::Memory64 { prefetchable: true }, 0x1_0000);
        let low = BARS + 8;
        // Nothing changes while the BAR is disabled.
        assert_eq!(space.write(low, &[0, 0, 0x34, 0x12]), None);
        assert_eq!(space.write(COMMAND, &[0b10]), changed);
        assert_eq!(space.write(COMMAND, &[0b10]), None);
        assert_eq!(space.write(low, &[0, 0, 0x34, 0x12]), None);
        // Each half counts alone, in every width, and read-only bits do not count.
        assert_eq!(space.write(low + 4, &[1, 0, 0, 0]), changed);
        assert_eq!(space.write(low + 2, &[0x35]), changed);
        assert_eq!(space.write(low + 2, &[0x36, 0x12]), changed);
        assert_eq!(space.write(low, &[0xff, 0xff]), None);
        let (_, address) = space.decoding().bars[2].unwrap();
        assert_eq!(address, Some(0x1_1236_0000));
        assert_eq!(space.write(INTERRUPT_LINE, &[5]), None);
        assert_eq!(space.write(COMMAND, &[0]), changed);
    }

    /// In every width that contains the bit, and only when it was 1.
    #[test]
    fn stops_of_the_bus_master_are_counted() {
        let mut space = ConfigSpace::new(&Identity::default());
        let _ = space.write(COMMAND, &[0]);
        assert_eq!(space.decoding().bus_master_stops, 0);
        for (width, count) in [1, 2, 4].into_iter().zip(1..) {
            let _ = space.write(COMMAND, &BUS_MASTER.to_le_bytes());
            for _ in 0..2 {
                let data = &[0; 4][..width];
                assert!(clears_bus_master(COMMAND, data));
                let _ = space.write(COMMAND, data);
                assert_eq!(space.decoding().bus_master_stops, count);
            }
        }
        assert!(!clears_bus_master(COMMAND, &COMMAND_ALL));
        assert!(!clears_bus_master(COMMAND + 1, &[0]));
        assert!(!clears_bus_master(STATUS, &[0; 2]));
    }

    #[test]
    fn capabilities_form_a_list() {
        let mut space = ConfigSpace::new(&Identity::default());
        let (status, pointer) = (space.get(STATUS), space.get(CAPABILITIES));
        assert_eq!((status, pointer), ([0, 0], [0]));
        // The second begins at the next multiple of 4.
        assert_eq!(space.add_capability(9, &[0xa, 0xb, 0xc]), 0x40);
        assert_eq!(space.add_capability(0x11, &[0xd; 10]), 0x48);
        assert_eq!(space.add_capability(9, &[]), 0x54);
        let _ = space.write(0, &[0xff; CONVENTIONAL_SIZE]);
        assert_eq!(space.get(STATUS), [0x10, 0]);
        assert_eq!(space.get(CAPABILITIES), [0x40]);
        assert_eq!(space.get(0x40), [9, 0x48, 0xa, 0xb, 0xc, 0, 0, 0]);
        assert_eq!(space.get(0x48), [0x11, 0x54, 0xd, 0xd]);
        assert_eq!(space.get(0x54), [9, 0, 0, 0]);
    }

    #[test]
    fn capabilities_fill_the_space_and_not_more() {
        let mut space = ConfigSpace::new(&Identity::default());
        assert_eq!(space.add_capability(9, &[1; 0xbe]), 0x40);
        let result = std::panic::catch_unwind(move || space.add_capability(9, &[]));
        assert!(result.is_err());
    }

    #[test]
    fn impossible_bars_are_refused() {
        use std::panic::catch_unwind;
        const MEMORY_64: BarKind = BarKind::Memory64 { prefetchable: true };
        for (index, kind, size) in [
            (0, BarKind::Memory32, 0),
            (0, BarKind::Memory32, 8),
            (0, BarKind::Memory32, 0x1800),
            (0, BarKind::Memory32, 1 << 32),
            (0, BarKind::Ports, 2),
            (0, BarKind::Ports, 0x200),
            (6, BarKind::Memory32, 0x1000),
            (5, MEMORY_64, 0x1000),
            // The BAR at index 2 is a 64-bit one.
            (1, MEMORY_64, 0x1000),
            (2, BarKind::Memory32, 0x1000),
            (3, BarKind::Memory32, 0x1000),
        ] {
            let result = catch_unwind(|| {
                with_bar(2, MEMORY_64, 0x1000).add_bar(index, Bar { kind, size });
            });
            assert!(result.is_err(), "{index} {kind:?} {size:#x}");
        }
    }
}
