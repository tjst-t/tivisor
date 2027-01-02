//! What a guest finds at every port and every address without RAM, written from the documents in
//! `docs/spec` and the interfaces that they name, and not from the code of the devices.
//!
//! These come from the product, because other tests compare them with the documents: the read-only
//! registers of the configuration spaces, and the largest transfer of the firmware configuration
//! device. The registers of the IOAPIC are not here, because `ioapic.rs` has a model of its own.

use std::collections::VecDeque;

use crate::bus::{ConfigChange, Space};

/// What a BAR is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BarType {
    Memory32,
    Memory64,
    Ports,
}

/// The index of the first register, the type and the size.
pub(super) type BarPlan = (u8, BarType, u64);

/// What is in the PCI bus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    HostBridge,
    Lpc,
    FixedPort,
    HotplugPort,
    /// With its BARs and the number of its MSI-X vectors. They are in the first BAR, if there are
    /// any.
    Device(&'static [BarPlan], u16),
}

/// The slot on bus 0, and the number of the function if it is behind the root port there.
pub(super) type Place = (u8, Option<u8>);

/// Where a device has its MSI-X table and the pending bits, in its first BAR.
pub(super) const TABLE: u64 = 0x1000;
pub(super) const PENDING: u64 = 0x2000;

/// The RAM of the VM: two ranges.
#[derive(Clone)]
pub(super) struct Ram(pub(super) [(u64, Vec<u8>); 2]);

impl Ram {
    /// The bytes, if all of them are RAM.
    fn find(&mut self, address: u64, len: u64) -> Option<&mut [u8]> {
        if len == 0 {
            return Some(&mut []);
        }
        let end = u128::from(address) + u128::from(len);
        let (start, bytes) = self.0.iter_mut().find(|(start, bytes)| {
            *start <= address && end <= u128::from(*start) + bytes.len() as u128
        })?;
        let first = (address - *start) as usize;
        Some(&mut bytes[first..][..len as usize])
    }

    pub(super) fn write(&mut self, address: u64, data: &[u8]) {
        let place = self.find(address, data.len() as u64);
        place
            .expect("the test writes only to RAM")
            .copy_from_slice(data);
    }

    fn read<const N: usize>(&mut self, address: u64) -> Option<[u8; N]> {
        self.find(address, N as u64)?.try_into().ok()
    }
}

/// What a vCPU has to wait for after an access.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Change {
    Nothing,
    /// The places of the BARs may have changed. Only what the guest finds afterwards counts.
    Pci,
    Exactly(ConfigChange),
    /// The devices in these slots.
    Eject(u32),
}

struct Vector {
    /// Address, upper half, data and control.
    registers: [u32; 4],
    is_pending: bool,
}

struct Function {
    place: Place,
    kind: Kind,
    values: Vec<u8>,
    writable: Vec<u8>,
    cleared_by_ones: Vec<u8>,
    /// For each BAR.
    content: Vec<Vec<u8>>,
    vectors: Vec<Vector>,
    /// Where the capability for MSI-X is.
    msix: usize,
    /// What the function has sent.
    messages: Vec<(u64, u32)>,
}

impl Function {
    fn new(place: Place, kind: Kind, values: Vec<u8>) -> Self {
        let size = match kind {
            Kind::HostBridge | Kind::Lpc => 256,
            Kind::Device(..) if place.1.is_none() => 256,
            _ => 4096,
        };
        assert_eq!(values.len(), size, "{place:?}");
        let (bars, vectors) = match kind {
            Kind::Device(bars, vectors) => (bars, vectors),
            _ => (&[][..], 0),
        };
        let mut function = Self {
            place,
            kind,
            writable: vec![0; size],
            cleared_by_ones: vec![0; size],
            content: bars.iter().map(|bar| vec![0; bar.2 as usize]).collect(),
            vectors: (0..vectors)
                .map(|_| Vector {
                    registers: [0, 0, 0, 1],
                    is_pending: false,
                })
                .collect(),
            msix: 0,
            messages: Vec::new(),
            values,
        };
        function.allow(0x3c, &[0xff]);
        let is_port = matches!(kind, Kind::FixedPort | Kind::HotplugPort);
        match kind {
            // The register PCIEXBAR: the address in units of 64 MiB, and the lowest three bits.
            Kind::HostBridge => function.allow(0x60, &0x7f_fc00_0007_u64.to_le_bytes()),
            _ if is_port => function.allow(0x04, &[0x47, 0x01]),
            _ => function.allow(0x04, &[0x07]),
        }
        if is_port {
            function.allow(0x18, &[0xff; 3]);
            function.allow(0x20, &[0xf0, 0xff, 0xf0, 0xff, 0xf0, 0xff, 0xf0, 0xff]);
            function.allow(0x28, &[0xff; 8]);
            function.allow(0x3e, &[0x03]);
        }
        for &(index, bar, size) in bars {
            let mask = !(size - 1);
            let register = 0x10 + usize::from(index) * 4;
            match bar {
                BarType::Memory64 => function.allow(register, &mask.to_le_bytes()),
                _ => function.allow(register, &(mask as u32).to_le_bytes()),
            }
        }
        if let Some(at) = function.capability(0x11) {
            function.msix = at;
            function.allow(at + 2, &[0x00, 0xc0]);
        }
        assert_eq!(function.msix != 0, vectors != 0);
        if let Some(at) = function.capability(0x10) {
            // The control registers of the device, the link, the slot and the root.
            let device: u16 = match kind {
                Kind::HotplugPort => 0x000f,
                _ => 0x781f,
            };
            function.allow(at + 0x08, &device.to_le_bytes());
            function.allow(at + 0x10, &[0xc3]);
            if kind == Kind::HotplugPort {
                function.allow(at + 0x18, &[0x28, 0x10]);
                function.cleared_by_ones[at + 0x1a..][..2].copy_from_slice(&[0x08, 0x01]);
            }
            if is_port {
                function.allow(at + 0x1c, &[0x0f]);
            }
        }
        function
    }

    fn allow(&mut self, register: usize, mask: &[u8]) {
        self.writable[register..][..mask.len()].copy_from_slice(mask);
    }

    fn capability(&self, id: u8) -> Option<usize> {
        let mut next = usize::from(self.values[0x34]);
        while next != 0 {
            if self.values[next] == id {
                return Some(next);
            }
            next = self.values[next + 1].into();
        }
        None
    }

    fn u32(&self, register: usize) -> u32 {
        u32::from_le_bytes(self.values[register..][..4].try_into().unwrap())
    }

    fn command(&self) -> u8 {
        self.values[0x04]
    }

    fn write(&mut self, register: usize, data: &[u8]) {
        for (register, new) in (register..self.values.len()).zip(data) {
            let writable = self.writable[register];
            let value = self.values[register] & !writable | new & writable;
            self.values[register] = value & !(new & self.cleared_by_ones[register]);
        }
    }

    fn bars(&self) -> &'static [BarPlan] {
        match self.kind {
            Kind::Device(bars, _) => bars,
            _ => &[],
        }
    }

    /// For a root port, the windows that are open.
    fn windows(&self) -> Vec<(u64, u64)> {
        if self.command() & 2 == 0 {
            return Vec::new();
        }
        let window = |register: u32, base: u32, limit: u32| {
            let start = u64::from(base) << 32 | u64::from(register & 0xfff0) << 16;
            let last = u64::from(limit) << 32 | u64::from(register >> 16 & 0xfff0) << 16 | 0xf_ffff;
            (start, last)
        };
        vec![
            window(self.u32(0x20), 0, 0),
            window(self.u32(0x24), self.u32(0x28), self.u32(0x2c)),
        ]
    }

    /// Sends what may be sent (S-X2).
    fn send(&mut self, is_bus_master: bool) {
        if self.msix == 0 || !is_bus_master {
            return;
        }
        // Enabled, and not masked as a whole.
        if self.values[self.msix + 3] & 0xc0 != 0x80 {
            return;
        }
        for vector in &mut self.vectors {
            let [low, high, data, control] = vector.registers;
            if vector.is_pending && control & 1 == 0 {
                vector.is_pending = false;
                let address = u64::from(high) << 32 | u64::from(low);
                self.messages.push((address, data));
            }
        }
    }

    /// The register of the table, or the number of the first pending bit, for an access to them that
    /// is allowed.
    fn msix_place(&self, offset: u64, len: usize) -> MsixPlace {
        let table = TABLE..TABLE + 16 * self.vectors.len() as u64;
        let pending = PENDING..PENDING + 8 * self.vectors.len().div_ceil(64) as u64;
        let is_allowed = matches!(len, 4 | 8) && offset.is_multiple_of(len as u64);
        match offset {
            _ if self.vectors.is_empty() => MsixPlace::Elsewhere,
            o if table.contains(&o) && is_allowed => {
                let register = (o - TABLE) as usize / 4;
                MsixPlace::Table(register / 4, register % 4)
            }
            o if pending.contains(&o) && is_allowed => {
                MsixPlace::Pending((o - PENDING) as usize * 8)
            }
            o if table.contains(&o) || pending.contains(&o) => MsixPlace::NotAllowed,
            _ => MsixPlace::Elsewhere,
        }
    }

    fn read_bar(&self, bar: usize, offset: u64, len: usize) -> Vec<u8> {
        let place = match bar {
            0 => self.msix_place(offset, len),
            _ => MsixPlace::Elsewhere,
        };
        match place {
            MsixPlace::Elsewhere => self.content[bar][offset as usize..][..len].into(),
            MsixPlace::NotAllowed => vec![0xff; len],
            MsixPlace::Table(vector, register) => {
                let registers = &self.vectors[vector].registers[register..][..len / 4];
                registers.iter().flat_map(|r| r.to_le_bytes()).collect()
            }
            MsixPlace::Pending(first) => {
                let bits = self.vectors.iter().enumerate();
                let bits = bits.filter(|(i, v)| v.is_pending && (first..first + 64).contains(i));
                let value = bits.fold(0u64, |bits, (i, _)| bits | 1 << (i - first));
                value.to_le_bytes()[..len].into()
            }
        }
    }

    fn write_bar(&mut self, bar: usize, offset: u64, data: &[u8]) {
        let place = match bar {
            0 => self.msix_place(offset, data.len()),
            _ => MsixPlace::Elsewhere,
        };
        match place {
            MsixPlace::Elsewhere => {
                self.content[bar][offset as usize..][..data.len()].copy_from_slice(data);
            }
            MsixPlace::NotAllowed | MsixPlace::Pending(_) => {}
            MsixPlace::Table(vector, register) => {
                let registers = &mut self.vectors[vector].registers;
                for (i, new) in data.chunks(4).enumerate() {
                    registers[register + i] = u32::from_le_bytes(new.try_into().unwrap());
                }
                // No other bit of the control exists.
                registers[3] &= 1;
            }
        }
    }
}

enum MsixPlace {
    /// A vector and one of its registers.
    Table(usize, usize),
    Pending(usize),
    NotAllowed,
    Elsewhere,
}

/// A BAR that responds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Visible {
    function: usize,
    bar: usize,
    pub(super) space: Space,
    pub(super) start: u64,
    pub(super) size: u64,
}

/// The PCI buses (S-E1 to S-E7, S-X1 to S-X3).
pub(super) struct Pci {
    functions: Vec<Function>,
    pub(super) visible: Vec<Visible>,
    /// How many others are enabled and have a place, but another one has it too.
    pub(super) hidden: usize,
    /// Where BARs in the memory can be.
    windows: [(u64, u64); 2],
    /// What the ports 0xCF8 and 0xCF9 keep.
    address: u32,
    reset_control: u8,
    /// Whether the configuration spaces are also in the memory.
    has_mmconfig: bool,
}

impl Pci {
    pub(super) fn has_mmconfig(&self) -> bool {
        self.has_mmconfig
    }

    pub(super) fn is_behind_port(&self, bar: &Visible) -> bool {
        self.functions[bar.function].place.1.is_some()
    }

    /// Whether the MSI-X table of the function is in this BAR.
    pub(super) fn has_vectors_of(&self, bar: &Visible, place: Place) -> bool {
        bar.bar == 0 && self.functions[bar.function].place == place
    }

    /// How many vectors wait until they may be sent.
    pub(super) fn waiting(&self, place: Place) -> usize {
        let function = self.functions.iter().find(|f| f.place == place);
        let vectors = function.unwrap().vectors.iter();
        vectors.filter(|v| v.is_pending).count()
    }

    fn is_bus_master(&self, function: usize) -> bool {
        let (slot, number) = self.functions[function].place;
        let port = self.functions.iter().find(|f| f.place == (slot, None));
        let is_allowed = number.is_none() || port.unwrap().command() & 4 != 0;
        is_allowed && self.functions[function].command() & 4 != 0
    }

    fn find(&self, offset: u64, len: usize) -> Option<(usize, usize)> {
        let register = (offset & 0xfff) as usize;
        if !matches!(len, 1 | 2 | 4) || register % 4 + len > 4 {
            return None;
        }
        let bus = (offset >> 20) as u8;
        let device = (offset >> 15 & 31) as u8;
        let number = (offset >> 12 & 7) as u8;
        let place = if bus == 0 {
            (number == 0).then_some((device, None))?
        } else {
            let mut ports = self.functions.iter().filter(|f| {
                let (secondary, subordinate) = (f.values[0x19], f.values[0x1a]);
                matches!(f.kind, Kind::FixedPort | Kind::HotplugPort)
                    && secondary == bus
                    && bus <= subordinate
            });
            let port = ports.next()?;
            (device == 0).then_some((port.place.0, Some(number)))?
        };
        let function = self.functions.iter().position(|f| f.place == place)?;
        Some((function, register))
    }

    fn config_read(&self, offset: u64, len: usize) -> Vec<u8> {
        let mut data = vec![0xff; len];
        let Some((function, register)) = self.find(offset, len) else {
            return data;
        };
        let (slot, number) = self.functions[function].place;
        let behind = |f: &&Function| f.place.0 == slot && f.place.1.is_some();
        let has_more = number.is_some() && self.functions.iter().filter(behind).count() > 1;
        let values = &self.functions[function].values;
        for (register, byte) in (register..values.len()).zip(&mut data) {
            *byte = values[register];
            if register == 0x0e && has_more {
                *byte |= 0x80;
            }
        }
        data
    }

    fn config_write(&mut self, offset: u64, data: &[u8]) -> Change {
        let Some((function, register)) = self.find(offset, data.len()) else {
            return Change::Nothing;
        };
        self.functions[function].write(register, data);
        self.update();
        Change::Pci
    }

    /// Everything that follows from the registers.
    fn update(&mut self) {
        let host = self
            .functions
            .iter()
            .find(|f| f.place == (0, None))
            .unwrap();
        self.has_mmconfig = (host.u32(0x60), host.u32(0x64)) == (0xe000_0001, 0);
        let mut wanted = Vec::new();
        for (number, function) in self.functions.iter().enumerate() {
            let (slot, behind) = function.place;
            let port = behind.map(|_| {
                let port = self.functions.iter().find(|f| f.place == (slot, None));
                port.unwrap().windows()
            });
            for (bar, &(index, kind, size)) in function.bars().iter().enumerate() {
                let register = 0x10 + usize::from(index) * 4;
                let low = u64::from(function.u32(register) & !0xf);
                let (space, start, enable) = match kind {
                    BarType::Memory32 => (Space::Memory, low, 2),
                    BarType::Memory64 => {
                        let high = u64::from(function.u32(register + 4));
                        (Space::Memory, high << 32 | low, 2)
                    }
                    BarType::Ports => (Space::Ports, (function.u32(register) & !3).into(), 1),
                };
                let fits = |&(first, last): &(u64, u64)| {
                    first <= start && start <= last && size - 1 <= last - start
                };
                let fits_everywhere = match space {
                    Space::Memory => {
                        self.windows.iter().any(fits)
                            && port.as_ref().is_none_or(|port| port.iter().any(fits))
                    }
                    Space::Ports => fits(&(0x1000, 0xffff)),
                };
                if function.command() & enable != 0 && fits_everywhere {
                    wanted.push(Visible {
                        function: number,
                        bar,
                        space,
                        start,
                        size,
                    });
                }
            }
        }
        // First those that stay where they are, and the others in the order of their places.
        let (stays, moves): (Vec<_>, _) =
            wanted.into_iter().partition(|v| self.visible.contains(v));
        self.visible.clear();
        self.hidden = 0;
        for new in stays.into_iter().chain(moves) {
            let overlaps = |other: &Visible| {
                other.space == new.space
                    && other.start < new.start + new.size
                    && new.start < other.start + other.size
            };
            if self.visible.iter().any(overlaps) {
                self.hidden += 1;
            } else {
                self.visible.push(new);
            }
        }
        self.send();
    }

    fn send(&mut self) {
        for function in 0..self.functions.len() {
            let is_bus_master = self.is_bus_master(function);
            self.functions[function].send(is_bus_master);
        }
    }

    /// Translates an access to the port 0xCFC and those after it.
    fn data_port(&self, byte: u64) -> Option<u64> {
        let is_valid = self.address >> 24 == 0x80;
        let place = u64::from(self.address >> 8 & 0xffff) << 12;
        is_valid.then(|| place | u64::from(self.address & 0xfc) | byte)
    }

    /// A device asks for an interrupt. Returns whether the guest can get it this way.
    fn interrupt(&mut self, place: Place, vector: u16) -> bool {
        let function = self.functions.iter_mut().find(|f| f.place == place);
        let function = function.unwrap();
        let is_enabled = function.values[function.msix + 3] & 0x80 != 0;
        if is_enabled && let Some(vector) = function.vectors.get_mut(usize::from(vector)) {
            vector.is_pending = true;
        }
        self.send();
        is_enabled
    }
}

/// COM1 (`04-serial.md`).
#[derive(Default)]
struct Serial {
    divisor: [u8; 2],
    enable: u8,
    has_fifo: bool,
    trigger: usize,
    line: u8,
    modem: u8,
    scratch: u8,
    received: VecDeque<u8>,
    has_overrun: bool,
    /// The transmitter became empty, and nobody has seen that in the IIR.
    is_sent: bool,
    output: Vec<u8>,
}

impl Serial {
    fn cause(&self) -> u8 {
        let enabled = |bit: u8| self.enable & bit != 0;
        if self.has_overrun && enabled(4) {
            0x6
        } else if !self.received.is_empty() && enabled(1) {
            match self.received.len() >= [1, 4, 8, 14][self.trigger] {
                true => 0x4,
                false => 0xc,
            }
        } else if self.is_sent && enabled(2) {
            0x2
        } else {
            0x1
        }
    }

    fn read(&mut self, register: u64) -> u8 {
        let has_divisor = self.line & 0x80 != 0;
        match register {
            0 | 1 if has_divisor => self.divisor[register as usize],
            0 => self.received.pop_front().unwrap_or(0),
            1 => self.enable,
            2 => {
                let cause = self.cause();
                if cause == 0x2 {
                    self.is_sent = false;
                }
                cause | if self.has_fifo { 0xc0 } else { 0 }
            }
            3 => self.line,
            4 => self.modem,
            5 => {
                let overrun = std::mem::take(&mut self.has_overrun);
                0x60 | u8::from(!self.received.is_empty()) | u8::from(overrun) << 1
            }
            6 if self.modem & 0x10 == 0 => 0xb0,
            6 => {
                // DTR, RTS, OUT1 and OUT2 come back as DSR, CTS, RI and DCD.
                let ends = [(0, 5), (1, 4), (2, 6), (3, 7)];
                let bits = ends.map(|(from, to)| (self.modem >> from & 1) << to);
                bits.iter().fold(0, |all, bit| all | bit)
            }
            7 => self.scratch,
            _ => unreachable!("the port has eight registers"),
        }
    }

    fn write(&mut self, register: u64, value: u8) {
        let has_divisor = self.line & 0x80 != 0;
        let is_loopback = self.modem & 0x10 != 0;
        match register {
            0 | 1 if has_divisor => self.divisor[register as usize] = value,
            0 => {
                self.is_sent = true;
                if !is_loopback {
                    self.output.push(value);
                    return;
                }
                let room = if self.has_fifo { 16 } else { 1 };
                if self.received.len() < room {
                    self.received.push_back(value);
                } else {
                    self.has_overrun = true;
                    if !self.has_fifo {
                        self.received[0] = value;
                    }
                }
            }
            1 => {
                if value & 2 != 0 && self.enable & 2 == 0 {
                    self.is_sent = true;
                }
                self.enable = value & 0x0f;
            }
            2 => {
                let has_fifo = value & 1 != 0;
                if has_fifo != self.has_fifo || has_fifo && value & 2 != 0 {
                    self.received.clear();
                }
                self.has_fifo = has_fifo;
                self.trigger = if has_fifo { value >> 6 } else { 0 }.into();
            }
            3 => self.line = value,
            4 => self.modem = value & 0x1f,
            7 => self.scratch = value,
            _ => {}
        }
    }
}

/// The clock. The registers of the time are known only while the guest has stopped it (S-T6).
struct Clock {
    index: u8,
    a: u8,
    b: u8,
    memory: [u8; 128],
    time: [Option<u8>; 128],
}

impl Clock {
    fn is_time(index: u8) -> bool {
        matches!(index, 0 | 2 | 4 | 6 | 7 | 8 | 9 | 0x32)
    }

    fn is_stopped(&self) -> bool {
        self.b & 0x80 != 0 || self.a & 0x60 == 0x60
    }

    /// The value, and which bits of it are known.
    fn read(&self) -> (u8, u8) {
        match self.index {
            0x0a => (self.a, 0x7f),
            0x0b => (self.b, 0xff),
            0x0c => (0, 0xff),
            0x0d => (0x80, 0xff),
            i if Self::is_time(i) => match self.time[usize::from(i)] {
                Some(value) => (value, 0xff),
                None => (0, 0),
            },
            i => (self.memory[usize::from(i)], 0xff),
        }
    }

    /// What a guest has seen in a stopped clock does not change by itself.
    fn learn(&mut self, value: u8) {
        if Self::is_time(self.index) && self.is_stopped() {
            self.time[usize::from(self.index)] = Some(value);
        }
    }

    fn write(&mut self, value: u8) {
        match self.index {
            0x0a | 0x0b => {
                // The same time can look different after this.
                self.time = [None; 128];
                if self.index == 0x0a {
                    self.a = value & 0x7f;
                } else {
                    // The guest gets no interrupt for an update that it has stopped.
                    self.b = value & if value & 0x80 != 0 { !0x10 } else { 0xff };
                }
            }
            0x0c | 0x0d => {}
            i if Self::is_time(i) => {
                if self.is_stopped() {
                    self.time[usize::from(i)] = Some(value);
                }
            }
            i => self.memory[usize::from(i)] = value,
        }
    }
}

/// The registers of ACPI for events and for hotplug (S-A2, 2.2 in `07-hotplug.md`).
#[derive(Default)]
struct Power {
    status: u16,
    enable: u16,
    control: u16,
    sleep_was_reported: bool,
    general_status: u16,
    general_enable: u16,
    check: u32,
    eject: u32,
    /// The slots with a device.
    present: u32,
}

/// The registers after an access to some of their bytes.
fn replace<const N: usize>(words: [u16; N], offset: u64, data: &[u8]) -> [u16; N] {
    let mut bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    bytes[offset as usize..][..data.len()].copy_from_slice(data);
    std::array::from_fn(|i| u16::from_le_bytes([bytes[2 * i], bytes[2 * i + 1]]))
}

fn words(words: &[u16], offset: u64, len: usize) -> Vec<u8> {
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    bytes[offset as usize..][..len].into()
}

impl Power {
    fn write_fixed(&mut self, offset: u64, data: &[u8]) -> Change {
        let before = [0, self.enable, self.control];
        let [cleared, enable, control] = replace(before, offset, data);
        self.status &= !cleared;
        // The global lock, the power button and the clock.
        self.enable = enable & 0x0520;
        // The request of a bus master, and the type of sleep.
        self.control = control & 0x1c02;
        let sleep_type = (control >> 10 & 7) as u8;
        match control & 1 << 13 != 0 {
            true if sleep_type == 0 => Change::Exactly(ConfigChange::PowerOff),
            true if !self.sleep_was_reported => {
                self.sleep_was_reported = true;
                Change::Exactly(ConfigChange::IgnoredSleep(sleep_type))
            }
            _ => Change::Nothing,
        }
    }

    fn write_general(&mut self, offset: u64, data: &[u8]) {
        let was_enabled = self.general_enable & 2 != 0;
        let [cleared, enable] = replace([0, self.general_enable], offset, data);
        self.general_status &= !cleared;
        self.general_enable = enable & 3;
        if self.general_enable & 2 != 0 && !was_enabled && self.check | self.eject != 0 {
            self.general_status |= 2;
        }
    }

    fn read_hotplug(&self, offset: u64, len: usize) -> Vec<u8> {
        let value = match (offset, len) {
            (0, 4) => self.check,
            (4, 4) => self.eject,
            (8, 4) => self.present,
            _ => return vec![0; len],
        };
        value.to_le_bytes().into()
    }

    fn write_hotplug(&mut self, offset: u64, data: &[u8]) -> Change {
        let Ok(value) = data.try_into().map(u32::from_le_bytes) else {
            return Change::Nothing;
        };
        match offset {
            0 => self.check &= !value,
            4 => self.eject &= !value,
            12 if value & self.present != 0 => return Change::Eject(value & self.present),
            _ => {}
        }
        Change::Nothing
    }
}

/// The firmware configuration device (S-F3, and the description of the interface).
struct FwCfg {
    /// With the keys.
    items: Vec<(u16, Vec<u8>)>,
    key: u16,
    position: usize,
    high: u32,
    /// The key of the file that the firmware selects when it has given addresses to all BARs.
    loader: u16,
    loader_was_selected: bool,
}

impl FwCfg {
    fn item(&self) -> &[u8] {
        let item = self.items.iter().find(|(key, _)| *key == self.key);
        item.map_or(&[], |(_, content)| content)
    }

    fn select(&mut self, key: u16) -> Change {
        // This bit says that the guest wants to write.
        self.key = key & !0x4000;
        self.position = 0;
        if self.key == self.loader && !self.loader_was_selected {
            self.loader_was_selected = true;
            return Change::Exactly(ConfigChange::CheckBars);
        }
        Change::Nothing
    }

    /// The next bytes, with zeros after the end.
    fn take(&mut self, len: usize) -> Vec<u8> {
        let item = self.item();
        let rest = &item[self.position..];
        let mut data = rest[..len.min(rest.len())].to_vec();
        self.position += data.len();
        data.resize(len, 0);
        data
    }

    /// The result, and whether the request was done.
    fn dma(&mut self, address: u64, ram: &mut Ram) -> (Change, Option<bool>) {
        let Some(request) = ram.read::<16>(address) else {
            return (Change::Nothing, None);
        };
        let number = |at: usize| u32::from_be_bytes(request[at..at + 4].try_into().unwrap());
        let (control, len) = (number(0), number(4));
        let target = u64::from(number(8)) << 32 | u64::from(number(12));
        let change = match control & 8 != 0 {
            true => self.select((control >> 16) as u16),
            false => Change::Nothing,
        };
        // A read comes before a write, and that before a skip. No longer transfer exists.
        let is_done = match control & (2 | 4 | 16) {
            0 => true,
            _ if len > 1 << 20 => false,
            bits if bits & 2 != 0 => match ram.find(target, len.into()) {
                Some(place) => {
                    place.copy_from_slice(&self.take(len as usize));
                    true
                }
                None => false,
            },
            bits if bits & 16 != 0 => false,
            _ => {
                self.position = (self.position + len as usize).min(self.item().len());
                true
            }
        };
        ram.write(address, &u32::from(!is_done).to_be_bytes());
        (change, Some(is_done))
    }
}

/// What the process with the variables gets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Asked {
    Guest(Vec<u8>),
    /// How far the start of the guest is, from 1 to 3.
    Phase(u8),
}

/// What the process with the variables answers in these tests.
pub(super) fn answer(request: &[u8]) -> Vec<u8> {
    request.iter().map(|byte| byte ^ 0xa5).collect()
}

/// The device for the UEFI variables (`07-variable-interface.md`).
#[derive(Default)]
struct Variables {
    size: u32,
    address: [u32; 2],
    status: u16,
    phase: u8,
    was_used: bool,
    asked: Vec<Asked>,
}

/// The identifiers of the requests, as they are in the memory: the variables, the policies, and the
/// three events.
pub(super) const GROUPS: [[u8; 16]; 5] = [
    guid(0xed32_d533, 0x99e6, 0x4209, 0x9cc0_2d72_cdd9_98a7),
    guid(0xda1b_0d11, 0xd1a7, 0x46c4, 0x9dc9_f371_4875_c6eb),
    guid(0x02ce_967a, 0xdd7e, 0x4ffc, 0x9ee7_810c_f047_0880),
    guid(0x7ce8_8fb3, 0x4bd7, 0x4679, 0x87a8_a8d8_dee5_0d2b),
    guid(0x27ab_f055, 0xb1b8, 0x4c26, 0x8048_748f_37ba_a2df),
];

const fn guid(a: u32, b: u16, c: u16, d: u64) -> [u8; 16] {
    let low = (c as u128) << 48 | (b as u128) << 32 | a as u128;
    let high = d.swap_bytes() as u128;
    (high << 64 | low).to_le_bytes()
}

impl Variables {
    fn read(&self, offset: u64, len: usize) -> Vec<u8> {
        let value: u64 = match (offset, len) {
            (0x00, 2) => 0x0ef1,
            (0x02, 2) => self.status.into(),
            (0x04, 4) => self.size.into(),
            (0x08, 4) => self.address[0].into(),
            (0x0c, 4) => self.address[1].into(),
            (0x10, 1 | 2 | 4 | 8) | (0x18 | 0x1c, 4) => 0,
            _ => return vec![0xff; len],
        };
        value.to_le_bytes()[..len].into()
    }

    fn write(&mut self, offset: u64, data: &[u8], ram: &mut Ram) -> Change {
        let number = data
            .iter()
            .rev()
            .fold(0, |n, byte| n << 8 | u64::from(*byte));
        match (offset, data.len()) {
            (0x02, 2) => match number {
                1 => (self.size, self.address, self.status) = (0, [0; 2], 0),
                2 => return self.request(ram),
                _ => self.status = 0x11,
            },
            (0x04, 4) => self.size = number as u32,
            (0x08, 4) => self.address[0] = number as u32,
            (0x0c, 4) => self.address[1] = number as u32,
            _ => {}
        }
        Change::Nothing
    }

    fn request(&mut self, ram: &mut Ram) -> Change {
        let address = u64::from(self.address[1]) << 32 | u64::from(self.address[0]);
        let size = self.size as usize;
        self.status = 0x12;
        if !(24..=65536).contains(&size) {
            return Change::Nothing;
        }
        let Some(buffer) = ram.find(address, size as u64) else {
            self.status = 0x10;
            return Change::Nothing;
        };
        let (header, body) = buffer.split_at_mut(24);
        let len = u64::from_le_bytes(header[16..].try_into().unwrap());
        if len > body.len() as u64 {
            return Change::Nothing;
        }
        let Some(group) = GROUPS.iter().position(|g| header[..16] == *g) else {
            self.status = 0x11;
            return Change::Nothing;
        };
        if len < [16, 20, 0, 0, 0][group] {
            return Change::Nothing;
        }
        self.was_used |= group == 0;
        self.status = 0;
        let function = (group == 0).then(|| u64::from_le_bytes(body[..8].try_into().unwrap()));
        let phase = match (group, function) {
            (2.., _) => group as u8 - 1,
            (_, Some(5)) => 2,
            (_, Some(6)) => 3,
            _ => {
                let request = &mut buffer[..24 + len as usize];
                self.asked.push(Asked::Guest(request.to_vec()));
                request.copy_from_slice(&answer(request));
                return Change::Exactly(ConfigChange::WaitForVariables);
            }
        };
        if group == 0 {
            body[8..16].fill(0);
        }
        if phase <= self.phase {
            return Change::Nothing;
        }
        self.phase = phase;
        self.asked.push(Asked::Phase(phase));
        Change::Exactly(ConfigChange::WaitForVariables)
    }
}

/// Which device an access belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Device {
    Serial,
    Clock,
    Keyboard,
    FwCfg,
    Power,
    Timer,
    General,
    Hotplug,
    ConfigPorts,
    Ioapic,
    Mmconfig,
    Variables,
    Bar(Visible),
}

/// Each device that never moves, with its first address and its size.
pub(super) const FIXED: [(Device, Space, u64, u64); 12] = [
    (Device::Keyboard, Space::Ports, 0x64, 1),
    (Device::Clock, Space::Ports, 0x70, 2),
    (Device::Serial, Space::Ports, 0x3f8, 8),
    (Device::FwCfg, Space::Ports, 0x510, 12),
    (Device::Power, Space::Ports, 0x600, 6),
    (Device::Timer, Space::Ports, 0x608, 4),
    (Device::General, Space::Ports, 0x620, 4),
    (Device::Hotplug, Space::Ports, 0x640, 16),
    (Device::ConfigPorts, Space::Ports, 0xcf8, 8),
    (Device::Mmconfig, Space::Memory, 0xe000_0000, 256 << 20),
    (Device::Ioapic, Space::Memory, 0xfec0_0000, 0x1000),
    (Device::Variables, Space::Memory, 0xfef1_0000, 0x20),
];

/// What a guest reads: the value of each byte, and which bits of it are known.
pub(super) type Known = Vec<(u8, u8)>;

pub(super) struct Model {
    pub(super) ram: Ram,
    pub(super) pci: Pci,
    serial: Serial,
    clock: Clock,
    power: Power,
    fw_cfg: FwCfg,
    variables: Variables,
    /// Whether the last request of the firmware configuration device was done.
    pub(super) transfer: Option<bool>,
}

impl Model {
    /// A new VM. `functions` has what is read from each configuration space then, in the order of the
    /// places. `items` are those of the firmware configuration device, without the directory, whose
    /// files have the numbers from 0x20 on. One of them has the name `loader`.
    pub(super) fn new(
        ram: Ram,
        windows: [(u64, u64); 2],
        functions: Vec<(Place, Kind, Vec<u8>)>,
        items: &[(u16, &[u8])],
        files: &[(&str, &[u8])],
        loader: &str,
    ) -> Self {
        let mut directory = (files.len() as u32).to_be_bytes().to_vec();
        let mut items: Vec<_> = items.iter().map(|(k, c)| (*k, c.to_vec())).collect();
        for (key, (name, content)) in (0x20u16..).zip(files) {
            directory.extend((content.len() as u32).to_be_bytes());
            directory.extend(key.to_be_bytes());
            directory.extend([0; 2]);
            let mut field = name.as_bytes().to_vec();
            field.resize(56, 0);
            directory.extend(field);
            items.push((key, content.to_vec()));
        }
        items.push((0x00, b"QEMU".into()));
        // Single bytes and DMA.
        items.push((0x01, vec![3, 0, 0, 0]));
        items.push((0x19, directory));
        let loader = files.iter().position(|(name, _)| *name == loader).unwrap();
        let present = functions.iter().filter(|(place, ..)| {
            let port = functions.iter().find(|(p, ..)| *p == (place.0, None));
            place.1.is_some() && port.unwrap().1 == Kind::HotplugPort
        });
        let present = present.fold(0, |bits, ((slot, _), ..)| bits | 1 << slot);
        let functions = functions.into_iter();
        let functions = functions.map(|(place, kind, values)| Function::new(place, kind, values));
        let mut model = Self {
            ram,
            pci: Pci {
                functions: functions.collect(),
                visible: Vec::new(),
                hidden: 0,
                windows,
                address: 0,
                reset_control: 0,
                has_mmconfig: false,
            },
            serial: Serial::default(),
            clock: Clock {
                index: 0,
                a: 0x26,
                b: 0x02,
                memory: [0; 128],
                time: [None; 128],
            },
            power: Power {
                present,
                ..Power::default()
            },
            fw_cfg: FwCfg {
                items,
                key: 0,
                position: 0,
                high: 0,
                loader: 0x20 + loader as u16,
                loader_was_selected: false,
            },
            variables: Variables::default(),
            transfer: None,
        };
        model.pci.update();
        model
    }

    /// The device that contains all of the access, and the offset in it.
    pub(super) fn device(&self, space: Space, address: u64, len: usize) -> Option<(Device, u64)> {
        let contains = |start: u64, size: u64| {
            let offset = address.checked_sub(start)?;
            (offset < size && len as u64 <= size - offset).then_some(offset)
        };
        let fixed = FIXED.iter().find_map(|&(device, of, start, size)| {
            let offset = contains(start, size)?;
            let exists = device != Device::Mmconfig || self.pci.has_mmconfig;
            (of == space && exists).then_some((device, offset))
        });
        fixed.or_else(|| {
            self.pci.visible.iter().find_map(|bar| {
                let offset = contains(bar.start, bar.size)?;
                (bar.space == space).then_some((Device::Bar(*bar), offset))
            })
        })
    }

    /// `seen` is what the guest has read.
    pub(super) fn read(&mut self, space: Space, address: u64, seen: &[u8]) -> Known {
        let len = seen.len();
        let known = |data: Vec<u8>| data.into_iter().map(|byte| (byte, 0xff)).collect();
        let Some((device, offset)) = self.device(space, address, len) else {
            return vec![(0xff, 0xff); len];
        };
        match device {
            Device::Serial => {
                let registers = offset..offset + len as u64;
                known(registers.map(|r| self.serial.read(r)).collect())
            }
            Device::Clock => {
                let mut data = vec![(0xff, 0xff); len];
                // The number of the register cannot be read.
                if let Some(at) = 1usize.checked_sub(offset as usize).filter(|at| *at < len) {
                    data[at] = self.clock.read();
                    self.clock.learn(seen[at]);
                }
                data
            }
            Device::Keyboard => vec![(0xff, 0xff); len],
            Device::FwCfg => match offset {
                1 if len == 1 => known(self.fw_cfg.take(1)),
                0..4 => vec![(0xff, 0xff); len],
                _ => {
                    let signature = b"QEMU CFG"[offset as usize - 4..].iter();
                    known(signature.take(len).copied().collect())
                }
            },
            Device::Power => {
                let Power {
                    status,
                    enable,
                    control,
                    ..
                } = self.power;
                known(words(&[status, enable, control | 1], offset, len))
            }
            // The test compares two values itself.
            Device::Timer | Device::Ioapic => vec![(0, 0); len],
            Device::General => {
                let registers = [self.power.general_status, self.power.general_enable];
                known(words(&registers, offset, len))
            }
            Device::Hotplug => known(self.power.read_hotplug(offset, len)),
            Device::ConfigPorts => match (offset, len) {
                (0, 4) => known(self.pci.address.to_le_bytes().into()),
                (1, 1) => known(vec![self.pci.reset_control]),
                (0..4, _) => vec![(0xff, 0xff); len],
                _ => known(match self.pci.data_port(offset - 4) {
                    Some(offset) => self.pci.config_read(offset, len),
                    None => vec![0xff; len],
                }),
            },
            Device::Mmconfig => known(self.pci.config_read(offset, len)),
            Device::Variables => known(self.variables.read(offset, len)),
            Device::Bar(bar) => {
                let function = &self.pci.functions[bar.function];
                known(function.read_bar(bar.bar, offset, len))
            }
        }
    }

    pub(super) fn write(&mut self, space: Space, address: u64, data: &[u8]) -> Change {
        self.transfer = None;
        let Some((device, offset)) = self.device(space, address, data.len()) else {
            return Change::Nothing;
        };
        match device {
            Device::Serial => {
                for (register, value) in (offset..).zip(data) {
                    self.serial.write(register, *value);
                }
            }
            Device::Clock => {
                for (port, &value) in (offset..).zip(data) {
                    match port {
                        0 => self.clock.index = value & 0x7f,
                        _ => self.clock.write(value),
                    }
                }
            }
            Device::Keyboard if data == [0xfe] => return Change::Exactly(ConfigChange::Reset),
            Device::Keyboard | Device::Timer | Device::Ioapic => {}
            Device::FwCfg => match (offset, data) {
                (0, &[low, high]) => return self.fw_cfg.select(u16::from_le_bytes([low, high])),
                (4, &[a, b, c, d]) => self.fw_cfg.high = u32::from_be_bytes([a, b, c, d]),
                (8, &[a, b, c, d]) => {
                    let high = std::mem::take(&mut self.fw_cfg.high);
                    let low = u32::from_be_bytes([a, b, c, d]);
                    let address = u64::from(high) << 32 | u64::from(low);
                    let (change, transfer) = self.fw_cfg.dma(address, &mut self.ram);
                    self.transfer = transfer;
                    return change;
                }
                _ => {}
            },
            Device::Power => return self.power.write_fixed(offset, data),
            Device::General => self.power.write_general(offset, data),
            Device::Hotplug => return self.power.write_hotplug(offset, data),
            Device::ConfigPorts => match (offset, data) {
                (0, &[a, b, c, d]) => self.pci.address = u32::from_le_bytes([a, b, c, d]),
                (1, &[value]) => {
                    self.pci.reset_control = value & 0x0a;
                    if value & 4 != 0 {
                        return Change::Exactly(ConfigChange::Reset);
                    }
                }
                (0..4, _) => {}
                _ => {
                    if let Some(offset) = self.pci.data_port(offset - 4) {
                        return self.pci.config_write(offset, data);
                    }
                }
            },
            Device::Mmconfig => return self.pci.config_write(offset, data),
            Device::Variables => return self.variables.write(offset, data, &mut self.ram),
            Device::Bar(bar) => {
                self.pci.functions[bar.function].write_bar(bar.bar, offset, data);
                self.pci.send();
            }
        }
        Change::Nothing
    }

    // What the host does.

    pub(super) fn press_power_button(&mut self, only_if_enabled: bool) -> bool {
        let is_enabled = self.power.enable & 1 << 8 != 0;
        if is_enabled || !only_if_enabled {
            self.power.status |= 1 << 8;
        }
        is_enabled
    }

    pub(super) fn change_generation_id(&mut self) {
        self.power.general_status |= 1;
    }

    /// Asks the guest to look for a device, or to give one back. Returns whether there is one.
    pub(super) fn ask(&mut self, slot: u8, for_device: bool) -> bool {
        let bit = self.power.present & 1 << slot;
        if for_device {
            self.power.eject |= bit;
        } else {
            self.power.check |= bit;
        }
        if bit != 0 {
            self.power.general_status |= 2;
        }
        bit != 0
    }

    pub(super) fn interrupt(&mut self, place: Place, vector: u16) -> bool {
        self.pci.interrupt(place, vector)
    }

    /// The guest has given these devices back, so they are gone.
    pub(super) fn remove(&mut self, slots: u32) {
        let is_removed = |f: &Function| f.place.1.is_some() && slots & 1 << f.place.0 != 0;
        let numbers: Vec<_> = (self.pci.functions.iter())
            .scan(0, |next, f| {
                let number = (!is_removed(f)).then_some(*next);
                *next += usize::from(number.is_some());
                Some(number)
            })
            .collect();
        // The others have new numbers, but their BARs stay where they are.
        self.pci.visible.retain_mut(|bar| {
            let number = numbers[bar.function];
            bar.function = number.unwrap_or(0);
            number.is_some()
        });
        self.pci.functions.retain(|f| !is_removed(f));
        for port in &mut self.pci.functions {
            if slots & 1 << port.place.0 != 0 {
                let at = port.capability(0x10).unwrap();
                // The link is not active, and the slot is empty. Both have changed.
                port.values[at + 0x13] &= !0x20;
                port.values[at + 0x1a] &= !0x40;
                port.values[at + 0x1a] |= 0x08;
                port.values[at + 0x1b] |= 0x01;
            }
        }
        self.pci.update();
        for bits in [
            &mut self.power.check,
            &mut self.power.eject,
            &mut self.power.present,
        ] {
            *bits &= !slots;
        }
    }

    pub(super) fn exists(&self, place: Place) -> bool {
        self.pci.functions.iter().any(|f| f.place == place)
    }

    /// The registers of all configuration spaces.
    pub(super) fn registers(&self) -> impl Iterator<Item = (Place, &[u8])> {
        let functions = self.pci.functions.iter();
        functions.map(|f| (f.place, &*f.values))
    }

    // What the host finds.

    pub(super) fn output(&self) -> &[u8] {
        &self.serial.output
    }

    /// The messages of a function since the last call.
    pub(super) fn messages(&mut self, place: Place) -> Vec<(u64, u32)> {
        let function = self.pci.functions.iter_mut().find(|f| f.place == place);
        std::mem::take(&mut function.unwrap().messages)
    }

    /// What the process with the variables has got, and whether the firmware has used it.
    pub(super) fn asked(&self) -> (&[Asked], bool) {
        (&self.variables.asked, self.variables.was_used)
    }

    /// Whether the last register of the clock is one that the clock changes itself.
    pub(super) fn reads_time(&self) -> bool {
        Clock::is_time(self.clock.index)
    }

    pub(super) fn forget_logs(&mut self) {
        self.serial.output.clear();
        self.variables.asked.clear();
    }

    /// Nobody knows what a guest has done, but these only go forward, and now they are at the end.
    pub(super) fn assume_used(&mut self) {
        self.power.sleep_was_reported = true;
        self.fw_cfg.loader_was_selected = true;
        self.variables.was_used = true;
        self.variables.phase = 3;
    }
}
