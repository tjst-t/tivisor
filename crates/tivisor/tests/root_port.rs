//! Functions behind root ports, as a guest finds and uses them (S-E1, S-E4, S-E7, S-E8). This does not
//! need KVM.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use tivisor::address_map::AddressMap;
use tivisor::bars::BarId;
use tivisor::bus::{Bus, ConfigChange, DeviceBus};
use tivisor::config_space::{Bar, BarKind, ConfigSpace, Decoding, ExpressKind, Identity};
use tivisor::control::{Control, ControlHandle, Event, Outcome};
use tivisor::pci::{
    FailureReporter, IoCompletion, NotBehindPort, PciFunction, PciNotRestored, PciRoot, PciSlot,
    PciState, Saveable, SlotUnavailable, SlowOperations, StopCompletion,
};

#[path = "root_port/hotplug.rs"]
mod hotplug;
#[path = "common/measure.rs"]
mod measure;

/// The window for 32-bit addresses.
const LOW: u64 = 0xc000_0000;
const MIB: u64 = 1 << 20;
const MMCONFIG: u64 = 0xe000_0000;
const ADDRESS_PORT: u16 = 0xcf8;
const DATA_PORT: u16 = 0xcfc;

const COMMAND: u16 = 0x04;
const MEMORY: u32 = 0b010;
const BUS_MASTER: u32 = 0b100;
const HEADER: u16 = 0x0c;
const BUSES: u16 = 0x18;
const WINDOW: u16 = 0x20;
const HIGH_WINDOW: u16 = 0x24;
const BRIDGE_CONTROL: u16 = 0x3e;
const CLOSED: u32 = 0x0000_0010;

/// Limit for something that must happen.
const TIMEOUT: Duration = Duration::from_secs(120);
/// How long nothing may happen.
const WATCH: Duration = Duration::from_millis(50);

/// The slots of two root ports, and of a device that is not behind one.
const PORT: u8 = 4;
const OTHER_PORT: u8 = 9;
const PLAIN: u8 = 2;

const PREFETCHABLE: BarKind = BarKind::Memory64 { prefetchable: true };
const NOT_PREFETCHABLE: BarKind = BarKind::Memory64 {
    prefetchable: false,
};

/// The index, the kind and the size of a BAR.
type BarOf = (u8, BarKind, u64);

const FUNCTIONS: [(PciSlot, &[BarOf]); 4] = [
    (
        PciSlot::on_bus_0(PLAIN),
        &[(0, BarKind::Memory32, 0x1000), (1, PREFETCHABLE, 0x1000)],
    ),
    (
        PciSlot::behind_port(PORT, 0),
        &[(0, BarKind::Memory32, 0x1000), (2, PREFETCHABLE, 2 * MIB)],
    ),
    (
        PciSlot::behind_port(PORT, 1),
        &[(0, NOT_PREFETCHABLE, 0x2000)],
    ),
    (
        PciSlot::behind_port(OTHER_PORT, 0),
        &[(0, PREFETCHABLE, 0x4000)],
    ),
];

/// Its BARs read as its place in [`FUNCTIONS`] times 8 plus the index of the BAR.
struct Function {
    number: u8,
    space: Mutex<ConfigSpace>,
    /// What it was told about its bus master, in this order.
    told: Mutex<Vec<bool>>,
    /// Whether it keeps `io` instead of saying that it has finished.
    has_io: AtomicBool,
    io: Mutex<Vec<IoCompletion>>,
    failures: Mutex<Option<FailureReporter>>,
}

impl PciFunction for Function {
    fn config_read(&self, offset: usize, data: &mut [u8]) {
        self.space.lock().unwrap().read(offset, data);
    }
    fn config_write(&self, offset: usize, data: &[u8]) -> Option<ConfigChange> {
        self.space.lock().unwrap().write(offset, data)
    }
    fn decoding(&self) -> Decoding {
        self.space.lock().unwrap().decoding()
    }
    fn bar_read(&self, bar: u8, _: u64, data: &mut [u8]) -> Option<ConfigChange> {
        data.fill(self.number * 8 + bar);
        None
    }
    fn bus_master_enabled(&self, _: &mut SlowOperations) {
        self.told.lock().unwrap().push(true);
    }
    fn bus_master_disabled(&self, _: &mut SlowOperations, io: IoCompletion) {
        self.told.lock().unwrap().push(false);
        // With the lock, so that a test can end all I/O and allow no more ([`EndIo`]).
        let mut kept = self.io.lock().unwrap();
        if self.has_io.load(Ordering::SeqCst) {
            kept.push(io);
        } else {
            io.complete();
        }
    }
    fn connect(&self, failures: FailureReporter) {
        *self.failures.lock().unwrap() = Some(failures);
    }
    fn stop(&self, stopped: StopCompletion) {
        stopped.complete();
    }
    fn resume(&self, _: &mut SlowOperations) {}
    fn oldest_io(&self) -> Option<Instant> {
        None
    }
    fn saveable(&self) -> Option<&dyn Saveable> {
        Some(&self.space)
    }
}

impl Function {
    fn take_told(&self) -> Vec<bool> {
        std::mem::take(&mut *self.told.lock().unwrap())
    }

    fn finish_io(&self) {
        // Another test thread can have failed with the lock.
        let mut io = self.io.lock().unwrap_or_else(PoisonError::into_inner);
        io.drain(..).for_each(IoCompletion::complete);
    }
}

/// Ends all I/O at the end of a scope. If a check fails there, the scope still waits for its threads,
/// and these wait for the I/O.
struct EndIo<'a>(&'a Machine);

impl Drop for EndIo<'_> {
    fn drop(&mut self) {
        for function in &self.0.functions {
            function.has_io.store(false, Ordering::SeqCst);
            function.finish_io();
        }
    }
}

fn space(bars: &[BarOf]) -> ConfigSpace {
    let mut space = ConfigSpace::new(&Identity {
        vendor: 0x1234,
        device: 0x5678,
        class: [0xff, 0, 0],
        ..Identity::default()
    });
    for &(index, kind, size) in bars {
        space.add_bar(index, Bar { kind, size });
    }
    space
}

fn endpoint(bars: &[BarOf]) -> ConfigSpace {
    let mut space = space(bars);
    space.make_express(ExpressKind::Endpoint);
    space
}

fn map() -> AddressMap {
    AddressMap::direct_boot(2 << 20, 46).unwrap()
}

/// In the order of [`FUNCTIONS`].
fn functions() -> Vec<Arc<Function>> {
    (0..)
        .zip(FUNCTIONS)
        .map(|(number, (slot, bars))| {
            let make = match slot.function() {
                None => space,
                Some(_) => endpoint,
            };
            Arc::new(Function {
                number,
                space: Mutex::new(make(bars)),
                told: Mutex::default(),
                has_io: AtomicBool::default(),
                io: Mutex::default(),
                failures: Mutex::default(),
            })
        })
        .collect()
}

fn behind(functions: &[Arc<Function>]) -> Vec<Arc<dyn PciFunction>> {
    let functions = functions.iter();
    functions
        .map(|f| Arc::clone(f) as Arc<dyn PciFunction>)
        .collect()
}

/// The bus and its functions.
fn parts() -> (PciRoot, Vec<Arc<Function>>) {
    let functions = functions();
    let mut root = PciRoot::new();
    root.add_behind_port(OTHER_PORT, behind(&functions[3..4]))
        .unwrap();
    root.add(PLAIN, Arc::<Function>::clone(&functions[0]))
        .unwrap();
    root.add_behind_port(PORT, behind(&functions[1..3]))
        .unwrap();
    (root, functions)
}

/// A VM without vCPUs. Its control thread runs.
struct Machine {
    bus: DeviceBus,
    functions: Vec<Arc<Function>>,
    handle: Option<ControlHandle>,
    events: Mutex<Receiver<Event>>,
    control: Option<JoinHandle<()>>,
}

impl Drop for Machine {
    fn drop(&mut self) {
        // This ends the control thread.
        self.handle = None;
        if let Some(control) = self.control.take() {
            let result = control.join();
            assert!(result.is_ok() || thread::panicking());
        }
    }
}

/// The place of a register: the numbers of the bus, the device and the function, and the offset.
type Place = (u8, u8, u8, u16);

fn port_address((bus, device, function, register): Place) -> u32 {
    1 << 31
        | u32::from(bus) << 16
        | u32::from(device) << 11
        | u32::from(function) << 8
        | u32::from(register & 0xfc)
}

fn mmconfig_address((bus, device, function, register): Place) -> u64 {
    MMCONFIG
        + (u64::from(bus) << 20)
        + (u64::from(device) << 15)
        + (u64::from(function) << 12)
        + u64::from(register)
}

const fn port(register: u16) -> Place {
    (0, PORT, 0, register)
}

const fn other_port(register: u16) -> Place {
    (0, OTHER_PORT, 0, register)
}

const fn bar(index: u16) -> u16 {
    0x10 + index * 4
}

/// The register for a window that contains these addresses, which have 32 bits.
fn window(first: u64, last: u64) -> u32 {
    ((last >> 16 & 0xfff0) as u32) << 16 | (first >> 16 & 0xfff0) as u32
}

impl Machine {
    /// As the guest finds it without firmware.
    fn new() -> Self {
        let (root, functions) = parts();
        root.configure(&map()).unwrap();
        Self::with(root, functions)
    }

    /// As firmware finds it.
    fn after_reset() -> Self {
        let (root, functions) = parts();
        Self::after_reset_with(root, functions)
    }

    fn after_reset_with(root: PciRoot, functions: Vec<Arc<Function>>) -> Self {
        let machine = Self::with(root, functions);
        // Firmware enables MMCONFIG first.
        for (register, value) in [(0x64, 0), (0x60, MMCONFIG as u32 | 1)] {
            let address = port_address((0, 0, 0, register)).to_le_bytes();
            assert_eq!(machine.bus.port_write(ADDRESS_PORT, &address), None);
            machine.apply(machine.bus.port_write(DATA_PORT, &value.to_le_bytes()));
        }
        machine
    }

    fn with(root: PciRoot, functions: Vec<Arc<Function>>) -> Self {
        let (bus, mut editor) = DeviceBus::new(map());
        root.attach(&mut editor).unwrap();
        let (handle, control) = Control::new(editor);
        Self::run(bus, functions, handle, control)
    }

    fn restored(state: &PciState) -> Result<Self, PciNotRestored> {
        Self::restored_to(parts(), state)
    }

    fn restored_to(
        (root, functions): (PciRoot, Vec<Arc<Function>>),
        state: &PciState,
    ) -> Result<Self, PciNotRestored> {
        let restored = root.restore(&map(), state)?;
        let (bus, editor) = DeviceBus::new(map());
        let (handle, control, devices) = Control::restored(restored.attach(editor)?);
        devices.resume(&control).unwrap();
        Ok(Self::run(bus, functions, handle, control))
    }

    fn run(
        bus: DeviceBus,
        functions: Vec<Arc<Function>>,
        handle: ControlHandle,
        mut control: Control,
    ) -> Self {
        let (sender, events) = mpsc::channel();
        control.on_event(move |event| {
            // The test can be over.
            let _ = sender.send(event);
        });
        Self {
            bus,
            functions,
            handle: Some(handle),
            events: Mutex::new(events),
            control: Some(thread::spawn(move || {
                control.run();
            })),
        }
    }

    fn handle(&self) -> &ControlHandle {
        self.handle.as_ref().unwrap()
    }

    fn event(&self) -> Event {
        self.events.lock().unwrap().recv_timeout(TIMEOUT).unwrap()
    }

    /// What a vCPU does with a change.
    fn apply(&self, change: Option<ConfigChange>) {
        if let Some(change) = change {
            assert_eq!(self.handle().request(change), Outcome::Done);
        }
    }

    fn write(&self, place: Place, value: u32) {
        self.write_part(place, &value.to_le_bytes());
    }

    fn write_part(&self, place: Place, data: &[u8]) {
        self.apply(self.bus.mmio_write(mmconfig_address(place), data));
    }

    /// As [`Self::write_part`], but through the I/O ports, which only reach the first 256 bytes.
    fn write_through_ports(&self, place: Place, data: &[u8]) {
        let address = port_address(place).to_le_bytes();
        assert_eq!(self.bus.port_write(ADDRESS_PORT, &address), None);
        self.apply(self.bus.port_write(DATA_PORT + place.3 % 4, data));
    }

    fn read_memory(&self, address: u64) -> [u8; 4] {
        let mut data = [0xff; 4];
        assert_eq!(self.bus.mmio_read(address, &mut data), None);
        data
    }

    /// Reads a register in both ways, which must agree.
    fn read(&self, place: Place) -> u32 {
        let data = self.read_memory(mmconfig_address(place));
        // The ports only reach the first 256 bytes.
        if place.3 < 0x100 {
            let address = port_address(place).to_le_bytes();
            assert_eq!(self.bus.port_write(ADDRESS_PORT, &address), None);
            let mut through_ports = [0xff; 4];
            assert_eq!(self.bus.port_read(DATA_PORT, &mut through_ports), None);
            assert_eq!(data, through_ports, "{place:x?}");
        }
        u32::from_le_bytes(data)
    }

    /// Which BAR responds at this address: the index of the function and that of the BAR.
    fn at(&self, address: u64) -> Option<(u8, u8)> {
        let [byte, rest @ ..] = self.read_memory(address);
        // Something else can respond, such as MMCONFIG.
        (byte != 0xff && rest == [byte; 3]).then_some((byte / 8, byte % 8))
    }

    /// The address in the registers of a BAR.
    fn address(&self, (function, index): (usize, u8)) -> u64 {
        let space = self.functions[function].space.lock().unwrap();
        let register = |index: u8| {
            let mut data = [0; 4];
            space.read(bar(index.into()).into(), &mut data);
            u64::from(u32::from_le_bytes(data))
        };
        let (_, bars) = FUNCTIONS[function];
        let (_, kind, _) = bars.iter().find(|(i, ..)| *i == index).unwrap();
        let high = match kind {
            BarKind::Memory64 { .. } => register(index + 1),
            _ => 0,
        };
        high << 32 | register(index) & !0xf
    }

    /// Enables the memory of both ports and of everything behind them.
    fn enable_memory(&self) {
        for place in [
            port(COMMAND),
            other_port(COMMAND),
            (1, 0, 0, COMMAND),
            (1, 0, 1, COMMAND),
            (2, 0, 0, COMMAND),
        ] {
            self.write(place, MEMORY);
        }
    }

    /// The state, and a new VM that continues from it.
    #[track_caller]
    fn move_to_new(&self) -> Self {
        let state = self.handle().pci_state().unwrap();
        let new = Self::restored(&state).unwrap();
        assert_eq!(new.handle().pci_state().as_ref(), Ok(&state));
        new
    }
}

/// The BARs behind the ports: the index of the function and that of the BAR.
const BEHIND: [(usize, u8); 4] = [(1, 0), (1, 2), (2, 0), (3, 0)];

fn name((function, bar): (usize, u8)) -> Option<(u8, u8)> {
    Some((function as u8, bar))
}

#[test]
fn a_guest_without_firmware_finds_everything() {
    let machine = Machine::new();
    // The class, the header type and the numbers of the buses. Bus 0 is above the ports.
    for (port, bus) in [(PORT, 1), (OTHER_PORT, 2)] {
        assert_eq!(machine.read((0, port, 0, 0x00)), 0x29c1_8086);
        assert_eq!(machine.read((0, port, 0, 0x08)), 0x0604_0000);
        assert_eq!(machine.read((0, port, 0, HEADER)), 0x0001_0000);
        assert_eq!(machine.read((0, port, 0, BUSES)), bus << 16 | bus << 8);
        // Only one device is behind it, and the port itself has one function.
        assert_eq!(machine.read((0, port, 1, 0)), u32::MAX);
        for device in 1..32 {
            assert_eq!(machine.read((bus as u8, device, 0, 0)), u32::MAX);
        }
    }
    assert_eq!(machine.read((1, 0, 0, 0)), 0x5678_1234);
    assert_eq!(machine.read((1, 0, 1, 0)), 0x5678_1234);
    // Both say that there are more. Each part of the register has the same bit.
    assert_eq!(machine.read((1, 0, 0, HEADER)), 0x0080_0000);
    assert_eq!(machine.read((1, 0, 1, HEADER)), 0x0080_0000);
    assert_eq!(machine.read((2, 0, 0, HEADER)), 0);
    let mut byte = [0xff];
    let header_type = mmconfig_address((1, 0, 0, 0x0e));
    assert_eq!(machine.bus.mmio_read(header_type, &mut byte), None);
    assert_eq!(byte, [0x80]);
    assert_eq!(machine.bus.mmio_read(header_type + 1, &mut byte), None);
    assert_eq!(byte, [0]);
    for function in 2..8 {
        assert_eq!(machine.read((1, 0, function, 0)), u32::MAX);
        assert_eq!(machine.read((2, 0, function, 0)), u32::MAX);
    }
    for bus in 3..=255 {
        assert_eq!(machine.read((bus, 0, 0, 0)), u32::MAX);
    }
    // There are no interrupt pins and no extended capabilities.
    for place in [
        port(0),
        other_port(0),
        (1, 0, 0, 0),
        (1, 0, 1, 0),
        (2, 0, 0, 0),
    ] {
        let at = |register| (place.0, place.1, place.2, register);
        assert_eq!(machine.read(at(0x3c)), 0);
        for register in (0x100..0x1000).step_by(4) {
            assert_eq!(machine.read(at(register)), 0, "{register:#x}");
        }
    }

    // Everything has an address, and responds when it is enabled.
    assert!(
        BEHIND
            .iter()
            .all(|&bar| machine.at(machine.address(bar)).is_none())
    );
    machine.enable_memory();
    for bar in BEHIND {
        assert_eq!(machine.at(machine.address(bar)), name(bar), "{bar:?}");
    }
    // Below 4 GiB is only what cannot be above it.
    let is_low = BEHIND.map(|bar| machine.address(bar) < 1 << 32);
    assert_eq!(is_low, [true, false, true, false]);
    assert_eq!(machine.read(other_port(WINDOW)), CLOSED);
}

/// The capability says what the function is, and that nothing can be plugged in or reset.
#[test]
fn the_express_capability_agrees_with_the_place() {
    let machine = Machine::new();
    let express = |place: Place| {
        let at = |register: u8| (place.0, place.1, place.2, register.into());
        let mut next = machine.read(at(0x34)) as u8;
        while machine.read(at(next)) as u8 != 0x10 {
            next = (machine.read(at(next)) >> 8) as u8;
            assert_ne!(next, 0, "no capability");
        }
        [0, 4, 8, 0x0c, 0x10, 0x14, 0x18, 0x1c].map(|i| machine.read(at(next + i)))
    };
    let [port, device, _, link, _, slot, slot_control, root] = express(port(0));
    // A root port with version 2 and without a slot.
    assert_eq!(port >> 16, 0x0042);
    assert_eq!((slot, slot_control, root), (0, 0, 0));
    assert_eq!(device & 1 << 28, 0, "it can reset functions");
    // The number of the port, one lane and 2.5 GT/s.
    assert_eq!((link >> 24, link & 0x3ff), (PORT.into(), 0x11));
    for function in [(1, 0, 0, 0), (1, 0, 1, 0)] {
        let [endpoint, device, _, link, status, ..] = express(function);
        assert_eq!(endpoint >> 16, 0x0002);
        assert_eq!(device & 1 << 28, 0);
        assert_eq!((link & 0x3ff, status >> 16), (0x11, 0x11));
    }
}

/// The guest can write these bits of the capability and no others. The link can neither be turned off nor
/// trained again.
#[test]
fn the_express_capability_has_the_documented_registers() {
    let machine = Machine::new();
    // Offsets, and the values before and after a write of ones. The rest stays 0.
    let common = [
        (0x04, 0x0000_8000, 0x0000_8000),
        (0x08, 0x0000_2810, 0x0000_781f),
        (0x10, 0x0011_0000, 0x0011_00c3),
        (0x2c, 0x0000_0002, 0x0000_0002),
    ];
    let link = 0x0040_0011;
    let port_registers = |number: u8| {
        let link = link | u32::from(number) << 24;
        vec![(0x0c, link, link), (0x1c, 0, 0xf)]
    };
    let cases = [
        (port(0), port_registers(PORT)),
        (other_port(0), port_registers(OTHER_PORT)),
        ((1, 0, 0, 0), vec![(0x0c, link, link)]),
        ((1, 0, 1, 0), vec![(0x0c, link, link)]),
    ];
    for ((bus, device, function, _), own) in cases {
        let at = |register| (bus, device, function, register);
        // The only capability.
        let start = machine.read(at(0x34)) as u16;
        assert_eq!(machine.read(at(start)) as u16, 0x0010);
        for offset in (0x04..0x3c).step_by(4) {
            let mut all = common.iter().chain(&own);
            let known = all.find(|(register, ..)| *register == offset);
            let &(_, before, after) = known.unwrap_or(&(offset, 0, 0));
            let place = at(start + offset);
            assert_eq!(machine.read(place), before, "{place:x?}");
            machine.write(place, u32::MAX);
            assert_eq!(machine.read(place), after, "{place:x?}");
        }
    }
}

/// After a reset, the windows of a port are closed.
#[test]
fn a_port_passes_nothing_on_after_a_reset() {
    let machine = Machine::after_reset();
    for register in [COMMAND, BUSES, 0x28, 0x2c, 0x1c, 0x30, 0x38, 0x3c] {
        // The upper half of the first one is the status: there are capabilities.
        let value = u32::from(register == COMMAND) << 20;
        assert_eq!(machine.read(port(register)), value, "{register:#x}");
    }
    assert_eq!(machine.read(port(WINDOW)), CLOSED);
    assert_eq!(machine.read(port(HIGH_WINDOW)), CLOSED | 0x1_0001);
    // The bits for errors stay, and mean nothing. There is no bit for interrupt pins.
    machine.write(port(COMMAND), 0xffff);
    assert_eq!(machine.read(port(COMMAND)) & 0xffff, 0x0147);
}

/// After a reset, no number leads to the other buses. Firmware chooses the numbers.
#[test]
fn the_guest_chooses_the_numbers_of_the_buses() {
    let machine = Machine::after_reset();
    for bus in 1..=255 {
        assert_eq!(machine.read((bus, 0, 0, 0)), u32::MAX);
    }
    let found = |bus| match machine.read((bus, 0, 0, bar(0))) {
        _ if machine.read((bus, 0, 0, 0)) != 0x5678_1234 => None,
        // The kind of the first BAR.
        0x0 => Some(PORT),
        0xc => Some(OTHER_PORT),
        other => panic!("{other:#x}"),
    };
    let set = |port: Place, secondary: u8, subordinate: u8| {
        machine.write(
            port,
            u32::from(subordinate) << 16 | u32::from(secondary) << 8,
        );
    };
    let (one, other) = (port(BUSES), other_port(BUSES));
    set(one, 7, 7);
    assert_eq!((found(7), found(1), found(0)), (Some(PORT), None, None));
    set(one, 0xff, 0xff);
    assert_eq!((found(7), found(0xff)), (None, Some(PORT)));
    // More buses than one can be behind it, but only the first has a device.
    set(one, 3, 9);
    assert_eq!((found(3), found(4), found(9)), (Some(PORT), None, None));
    // The last bus is before the first.
    set(one, 5, 4);
    assert_eq!((found(5), found(4)), (None, None));
    set(one, 0, 0xff);
    assert_eq!((found(0), found(1)), (None, None));
    assert_eq!(machine.read((0, 0, 0, 0)), 0x29c0_8086);
    // The first port has priority if both have the same number.
    set(other, 6, 6);
    assert_eq!(found(6), Some(OTHER_PORT));
    set(one, 6, 6);
    assert_eq!(found(6), Some(PORT));
    set(one, 8, 8);
    assert_eq!((found(6), found(8)), (Some(OTHER_PORT), Some(PORT)));
    // One byte is enough.
    machine.write_part(port(BUSES + 1), &[2]);
    assert_eq!((found(8), found(2)), (None, Some(PORT)));
}

/// The numbers of the buses have nothing to do with memory.
#[test]
fn a_new_bus_number_leaves_the_bars_and_the_bus_master() {
    let machine = Machine::new();
    machine.enable_memory();
    machine.write(port(COMMAND), MEMORY | BUS_MASTER);
    machine.write((1, 0, 0, COMMAND), MEMORY | BUS_MASTER);
    assert_eq!(machine.functions[1].take_told(), [true]);
    machine.write(port(BUSES), 0x0005_0500);
    assert_eq!(machine.read((1, 0, 0, 0)), u32::MAX);
    for bar in BEHIND {
        assert_eq!(machine.at(machine.address(bar)), name(bar), "{bar:?}");
    }
    // A write to the old number reaches nothing.
    machine.write((1, 0, 0, COMMAND), 0);
    assert_eq!(machine.functions[1].take_told(), []);
    assert_eq!(machine.at(machine.address((1, 0))), name((1, 0)));
    machine.write((5, 0, 0, COMMAND), 0);
    assert_eq!(machine.functions[1].take_told(), [false]);
    assert_eq!(machine.at(machine.address((1, 0))), None);
}

#[test]
fn only_what_the_windows_pass_on_responds() {
    let machine = Machine::new();
    machine.enable_memory();
    let responds = |bar| machine.at(machine.address(bar)) == name(bar);
    let all = || BEHIND.map(responds);
    assert_eq!(all(), [true; 4]);
    // The port has one bit for both of its windows, and says nothing about the other port.
    machine.write(port(COMMAND), 0);
    assert_eq!(all(), [false, false, false, true]);
    // The registers of the functions still have their bits.
    machine.write(port(COMMAND), MEMORY);
    assert_eq!(all(), [true; 4]);
    machine.write((1, 0, 1, COMMAND), 0);
    assert_eq!(all(), [true, true, false, true]);
    machine.write((1, 0, 1, COMMAND), MEMORY);

    // The windows close one after the other.
    let low = machine.read(port(WINDOW));
    machine.write(port(WINDOW), CLOSED);
    assert_eq!(all(), [false, true, false, true]);
    let [high, high_base, high_limit] = [HIGH_WINDOW, 0x28, 0x2c].map(|r| machine.read(port(r)));
    // The low bits say that there are upper registers, and are read-only.
    machine.write(port(HIGH_WINDOW), CLOSED);
    assert_eq!(machine.read(port(HIGH_WINDOW)), CLOSED | 0x1_0001);
    assert_eq!(all(), [false, false, false, true]);

    // A window moves away with the BAR staying where it is, and back.
    machine.write(port(WINDOW), window(LOW + 64 * MIB, LOW + 65 * MIB - 1));
    assert_eq!(all(), [false, false, false, true]);
    machine.write(port(WINDOW), low);
    machine.write(port(HIGH_WINDOW), high);
    assert_eq!(all(), [true; 4]);

    // The window may end with the last address of all.
    machine.write(port(HIGH_WINDOW), 0xfff0_0000);
    machine.write(port(0x28), 0);
    machine.write(port(0x2c), u32::MAX);
    assert_eq!(all(), [true; 4]);
    machine.write(port(0x2c), high_limit);
    machine.write(port(0x28), high_base);
    machine.write(port(HIGH_WINDOW), high);
    assert_eq!(all(), [true; 4]);

    // The BAR moves, and nothing is left at the old address.
    let old = machine.address((1, 0));
    machine.write((1, 0, 0, bar(0)), (LOW + 64 * MIB) as u32);
    assert_eq!((machine.at(old), machine.at(LOW + 64 * MIB)), (None, None));
    machine.write(port(WINDOW), window(LOW + 64 * MIB, LOW + 65 * MIB - 1));
    assert_eq!(machine.at(old), None);
    assert_eq!(all(), [true, true, false, true]);
    // A prefetchable BAR may also be in the other window (S-E3).
    machine.write((1, 0, 0, bar(2)), (LOW + 66 * MIB) as u32);
    machine.write((1, 0, 0, bar(3)), 0);
    machine.write(port(WINDOW), window(LOW + 64 * MIB, LOW + 68 * MIB - 1));
    assert_eq!(all(), [true, true, false, true]);
    // Only a part of it is in the window now.
    machine.write(port(WINDOW), window(LOW + 64 * MIB, LOW + 67 * MIB - 1));
    assert_eq!(all(), [true, false, false, true]);

    // No window reaches the RAM, MMCONFIG or the addresses above the windows of the VM.
    machine.write(port(WINDOW), window(0, 0xffff_ffff));
    for address in [0, MIB, MMCONFIG, 0xfee0_0000] {
        machine.write((1, 0, 0, bar(0)), address as u32);
        assert!(!responds((1, 0)), "{address:#x}");
    }
    machine.write((1, 0, 0, bar(0)), (LOW + 64 * MIB) as u32);
    assert!(responds((1, 0)));
}

/// It says that there is no such reset (S-E8): the bit stays 0, and nothing behind the port changes.
#[test]
fn the_secondary_bus_cannot_be_reset() {
    let machine = Machine::new();
    machine.enable_memory();
    let registers = || {
        (0..64)
            .map(|i| machine.read((1, 0, 0, i * 4)))
            .collect::<Vec<_>>()
    };
    let before = registers();
    machine.write_part(port(BRIDGE_CONTROL), &0xffff_u16.to_le_bytes());
    // Only the two bits for errors stay.
    assert_eq!(machine.read(port(0x3c)) >> 16, 0b11);
    assert_eq!(registers(), before);
    assert_eq!(machine.at(machine.address((1, 0))), name((1, 0)));
    machine.write_part(port(BRIDGE_CONTROL), &[0, 0]);
    assert_eq!(registers(), before);
}

/// A function is a bus master only if the port is one, too (S-E7). The functions do not depend on each
/// other.
#[test]
fn the_port_decides_about_all_bus_masters_behind_it() {
    let machine = Machine::new();
    let told = || [1, 2, 3].map(|i: usize| machine.functions[i].take_told());
    let nothing = || [vec![], vec![], vec![]];
    let (first, second) = ((1, 0, 0, COMMAND), (1, 0, 1, COMMAND));
    machine.write(first, BUS_MASTER);
    assert_eq!(told(), nothing());
    machine.write(port(COMMAND), BUS_MASTER);
    assert_eq!(told(), [vec![true], vec![], vec![]]);
    machine.write(second, BUS_MASTER);
    assert_eq!(told(), [vec![], vec![true], vec![]]);
    machine.write(port(COMMAND), 0);
    assert_eq!(told(), [vec![false], vec![false], vec![]]);
    // The bits of the functions stay, but one can change them meanwhile.
    machine.write(second, 0);
    assert_eq!(told(), nothing());
    machine.write(port(COMMAND), BUS_MASTER);
    assert_eq!(told(), [vec![true], vec![], vec![]]);
    machine.write(second, BUS_MASTER);
    machine.write(first, 0);
    assert_eq!(told(), [vec![false], vec![true], vec![]]);
    // The other port was never on.
    machine.write((2, 0, 0, COMMAND), BUS_MASTER);
    assert_eq!(told(), nothing());
}

/// Whoever turns the port off waits for the I/O of all functions behind it, also if it was off already.
/// Whoever turns a function off waits only for that one.
#[test]
fn turning_the_port_off_waits_for_the_functions_behind_it() {
    let machine = Machine::new();
    for place in [port(COMMAND), (1, 0, 0, COMMAND), (1, 0, 1, COMMAND)] {
        machine.write(place, BUS_MASTER);
    }
    let [first, second] = [&machine.functions[1], &machine.functions[2]];
    second.has_io.store(true, Ordering::SeqCst);
    thread::scope(|scope| {
        let _end = EndIo(&machine);
        let (sender, done) = mpsc::channel();
        let write = |number: u32, place, value| {
            let sender = sender.clone();
            let machine = &machine;
            scope.spawn(move || {
                machine.write(place, value);
                // Nobody receives it after a failed check.
                let _ = sender.send(number);
            });
        };
        write(1, port(COMMAND), 0);
        wait_until(|| !second.io.lock().unwrap().is_empty());
        // Both see a bit that is 0 already.
        write(2, port(COMMAND), 0);
        write(3, (1, 0, 1, COMMAND), 0);
        assert!(done.recv_timeout(WATCH).is_err());
        write(4, (1, 0, 0, COMMAND), 0);
        write(5, (0, PLAIN, 0, COMMAND), BUS_MASTER);
        write(6, other_port(COMMAND), 0);
        let mut ended = [0; 3].map(|_| done.recv_timeout(TIMEOUT).unwrap());
        ended.sort();
        assert_eq!(ended, [4, 5, 6]);
        assert!(done.recv_timeout(WATCH).is_err());
        second.finish_io();
        let mut ended = [0; 3].map(|_| done.recv_timeout(TIMEOUT).unwrap());
        ended.sort();
        assert_eq!(ended, [1, 2, 3]);
    });
    assert_eq!(first.take_told(), [true, false]);
    assert_eq!(second.take_told(), [true, false]);
}

fn wait_until(condition: impl Fn() -> bool) {
    let start = Instant::now();
    while !condition() {
        assert!(start.elapsed() < TIMEOUT);
        thread::sleep(Duration::from_millis(1));
    }
}

/// The functions can begin and end I/O in turn, so that there is always some. Whoever writes to the port
/// waits only for what was there before.
#[test]
fn turning_the_port_off_does_not_wait_for_later_io() {
    let machine = Machine::new();
    for place in [port(COMMAND), (1, 0, 0, COMMAND), (1, 0, 1, COMMAND)] {
        machine.write(place, BUS_MASTER);
    }
    let [first, second] = [&machine.functions[1], &machine.functions[2]];
    let has_io = |counts: [usize; 2]| {
        wait_until(|| [first, second].map(|f| f.io.lock().unwrap().len()) == counts);
    };
    for function in [first, second] {
        function.has_io.store(true, Ordering::SeqCst);
        function.take_told();
    }
    thread::scope(|scope| {
        let _end = EndIo(&machine);
        let (sender, done) = mpsc::channel();
        let write = |number: u32, place, value| {
            let sender = sender.clone();
            let machine = &machine;
            scope.spawn(move || {
                machine.write(place, value);
                // Nobody receives it after a failed check.
                let _ = sender.send(number);
            });
        };
        write(1, port(COMMAND), 0);
        has_io([1, 1]);
        write(2, port(COMMAND), BUS_MASTER);
        wait_until(|| *first.told.lock().unwrap() == [false, true]);
        write(3, (1, 0, 0, COMMAND), 0);
        has_io([2, 1]);
        assert!(done.recv_timeout(WATCH).is_err());
        for function in [first, second] {
            let io = function.io.lock().unwrap().remove(0);
            io.complete();
        }
        let mut ended = [0; 2].map(|_| done.recv_timeout(TIMEOUT).unwrap());
        ended.sort();
        assert_eq!(ended, [1, 2]);
        assert!(done.recv_timeout(WATCH).is_err());
        first.finish_io();
        assert_eq!(done.recv_timeout(TIMEOUT), Ok(3));
    });
}

/// Another vCPU turns the port on again before the control thread has seen that it was off.
#[test]
fn a_stop_of_the_port_counts_although_it_is_on_again() {
    let machine = Machine::new();
    for place in [port(COMMAND), (1, 0, 0, COMMAND)] {
        machine.write(place, BUS_MASTER);
    }
    let function = &machine.functions[1];
    function.has_io.store(true, Ordering::SeqCst);
    function.take_told();
    let address = mmconfig_address(port(COMMAND));
    let machine = &machine;
    let changes = [0, BUS_MASTER].map(|v| machine.bus.mmio_write(address, &v.to_le_bytes()));
    thread::scope(|scope| {
        let _end = EndIo(machine);
        let waiting = changes.map(|change| scope.spawn(move || machine.apply(change)));
        wait_until(|| !function.io.lock().unwrap().is_empty());
        thread::sleep(WATCH);
        assert!(waiting.iter().all(|vcpu| !vcpu.is_finished()));
        function.finish_io();
    });
    assert_eq!(function.take_told(), [false, true]);
}

/// If the bit is 0 already, another 0 needs the control thread only while there is still I/O that it
/// has to wait for: that of the function, or of any function behind the port.
#[test]
fn a_repeated_stop_waits_only_for_unfinished_io() {
    const FIRST: Place = (1, 0, 0, COMMAND);
    const SECOND: Place = (1, 0, 1, COMMAND);
    const ALL: [Place; 3] = [port(COMMAND), FIRST, SECOND];
    let machine = Machine::new();
    let has_to_wait = || {
        let zero = 0_u32.to_le_bytes();
        ALL.map(|place| {
            let change = machine.bus.mmio_write(mmconfig_address(place), &zero);
            change.is_some()
        })
    };
    let set_all = |value| ALL.map(|place| machine.write(place, value));
    // The functions have different numbers of stops.
    for value in [BUS_MASTER, 0] {
        machine.write(FIRST, value);
    }
    set_all(BUS_MASTER);
    set_all(0);
    assert_eq!(has_to_wait(), [false; 3]);

    set_all(BUS_MASTER);
    let second = &machine.functions[2];
    second.has_io.store(true, Ordering::SeqCst);
    thread::scope(|scope| {
        let machine = &machine;
        let _end = EndIo(machine);
        let stops = [SECOND, port(COMMAND)].map(|place| {
            let stop = scope.spawn(move || machine.write(place, 0));
            // Its answer comes last. This reads in one way only: between two, the other thread can write.
            wait_until(|| {
                let value = u32::from_le_bytes(machine.read_memory(mmconfig_address(place)));
                value & BUS_MASTER == 0
            });
            stop
        });
        wait_until(|| !second.io.lock().unwrap().is_empty());
        machine.write(FIRST, 0);
        assert_eq!(has_to_wait(), [true, false, true]);
        second.finish_io();
        for stop in stops {
            wait_until(|| stop.is_finished());
        }
        assert_eq!(has_to_wait(), [false; 3]);
    });
}

/// A restored function does not become a bus master before its port does.
#[test]
fn a_restore_keeps_the_bus_master_bit_of_the_port() {
    let machine = Machine::new();
    machine.write((1, 0, 0, COMMAND), BUS_MASTER);
    machine.write((1, 0, 1, COMMAND), BUS_MASTER);
    machine.write(port(COMMAND), BUS_MASTER);
    machine.write(port(COMMAND), 0);
    let new = machine.move_to_new();
    assert_eq!(new.functions[1].take_told(), []);
    new.write((1, 0, 1, COMMAND), 0);
    new.write(port(COMMAND), BUS_MASTER);
    assert_eq!(new.functions[1].take_told(), [true]);
    assert_eq!(new.functions[2].take_told(), []);
    let new = new.move_to_new();
    assert_eq!(new.functions[1].take_told(), [true]);
    assert_eq!(new.functions[2].take_told(), []);
}

/// The events name the function, and the others are not affected.
#[test]
fn a_failure_belongs_to_one_function() {
    let machine = Machine::new();
    machine.enable_memory();
    let report = |function: usize, text: &str| {
        let failures = machine.functions[function].failures.lock().unwrap();
        failures.as_ref().unwrap().report(text.into());
    };
    report(2, "second");
    let failed = |slot: PciSlot, error: &str| Event::DeviceFailed {
        slot,
        error: error.into(),
    };
    let next = || machine.event();
    assert_eq!(next(), failed(PciSlot::behind_port(PORT, 1), "second"));
    // Each has its own limit for the number of events.
    report(1, "first");
    assert_eq!(next(), failed(PciSlot::behind_port(PORT, 0), "first"));
    machine.write((1, 0, 0, COMMAND), MEMORY | BUS_MASTER);
    machine.write(port(COMMAND), MEMORY | BUS_MASTER);
    assert_eq!(machine.functions[1].take_told(), [true]);
    for bar in BEHIND {
        assert_eq!(machine.at(machine.address(bar)), name(bar), "{bar:?}");
    }
}

#[test]
fn a_hidden_bar_behind_a_port_is_named() {
    let machine = Machine::new();
    // The function is enabled, but its port is not.
    machine.write((2, 0, 0, COMMAND), MEMORY);
    let id = BarId {
        slot: PciSlot::behind_port(OTHER_PORT, 0),
        bar: 0,
    };
    let event = machine.event();
    assert_eq!(event, Event::BarHidden(id));
    let text = id.to_string();
    assert!(
        text.contains("slot 9 (function 0 behind the root port)"),
        "{text}"
    );
}

#[test]
fn what_cannot_work_is_not_added() {
    let function = |space: ConfigSpace| Arc::new(Mutex::new(space)) as Arc<dyn PciFunction>;
    let good = || function(endpoint(&[(0, PREFETCHABLE, 0x1000)]));
    let add = |slot, functions| PciRoot::new().add_behind_port(slot, functions);
    assert_eq!(add(1, vec![good()]), Ok(()));
    assert_eq!(add(1, (0..8).map(|_| good()).collect()), Ok(()));
    assert_eq!(add(1, vec![]), Err(NotBehindPort::FunctionCount(0)));
    let nine = (0..9).map(|_| good()).collect();
    assert_eq!(add(1, nine), Err(NotBehindPort::FunctionCount(9)));
    // It looks like a conventional device, or like a port.
    let conventional = function(space(&[]));
    let error = add(1, vec![good(), conventional]);
    assert_eq!(error, Err(NotBehindPort::NotExpress(1)));
    let mut port = space(&[]);
    port.make_express(ExpressKind::RootPort { number: 1 });
    let error = add(1, vec![function(port)]);
    assert_eq!(error, Err(NotBehindPort::NotExpress(0)));
    // The capability is found behind others, too.
    let mut later = space(&[]);
    later.add_capability(0x09, &[0; 6]);
    later.make_express(ExpressKind::Endpoint);
    assert_eq!(add(1, vec![function(later)]), Ok(()));
    let ports = function(endpoint(&[(0, BarKind::Ports, 8)]));
    let error = add(1, vec![good(), good(), ports]);
    assert_eq!(error, Err(NotBehindPort::Ports(2)));
    for slot in [0, 32, 255] {
        let error = add(slot, vec![good()]);
        assert_eq!(error, Err(NotBehindPort::Port(SlotUnavailable(slot))));
    }
}

/// The same random numbers in every run.
struct Random(u64);

impl Random {
    fn new(seed: u64) -> Self {
        Self(0x9e37_79b9_7f4a_7c15 ^ seed.wrapping_mul(0xd134_2543_de82_ef95))
    }

    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn of<T: Copy>(&mut self, values: &[T]) -> T {
        values[(self.next() % values.len() as u64) as usize]
    }
}

/// The first addresses above 4 GiB that the random accesses use. They are in the window of the VM.
const HIGH: u64 = 0x3000_0000_0000;
/// All BARs and windows of the random accesses are in this many MiB from [`LOW`] and [`HIGH`].
const RANDOM_MIB: u64 = 6;

/// The place and the bytes of a random write. Often BARs and windows meet.
fn random_write(random: &mut Random) -> (Place, Vec<u8>) {
    let any = random.next() as u32;
    let slot = random.of(&[PORT, OTHER_PORT]);
    let mib = |random: &mut Random| random.next() % RANDOM_MIB;
    let (first, count) = (mib(random), mib(random));
    let bus = random.of(&[1, 1, 2, 2, 3]);
    let function = random.of(&[0, 0, 1, any as u8 % 8]);
    let mut value = |value: u32| {
        // Sometimes anything.
        random.of(&[value, value, value, value, value, value, value, any])
    };
    let end = first + count % 4;
    let (place, value) = match any >> 8 & 0xf {
        0 | 1 => {
            let register = window(LOW + first * MIB, LOW + end * MIB);
            ((0, slot, 0, WINDOW), value(register))
        }
        2 | 3 => {
            let register = window(first * MIB, end * MIB);
            ((0, slot, 0, HIGH_WINDOW), value(register))
        }
        4 => ((0, slot, 0, 0x28), value((HIGH >> 32) as u32)),
        5 => ((0, slot, 0, 0x2c), value((HIGH >> 32) as u32)),
        6 => {
            let register = u32::from(bus) << 8 | u32::from(bus) << 16;
            ((0, slot, 0, BUSES), value(register))
        }
        7 | 8 => ((0, slot, 0, COMMAND), value(MEMORY | any & BUS_MASTER)),
        9 | 10 => (
            (bus, 0, function, COMMAND),
            value(MEMORY | any & BUS_MASTER),
        ),
        11 => {
            let register = any as u16 & 0xffc;
            ((bus, 0, function, register), any)
        }
        12 => ((0, slot, 0, any as u16 & 0xffc), any),
        _ => {
            let index = random.of(&[0, 0, 2]);
            let low = (LOW + first * MIB) as u32 + random.of(&[0, 0x1000, 0x2000]);
            let place = (bus, 0, function, bar(index));
            // The upper half is written later, and the lower half can be anywhere until then.
            match any >> 12 & 3 {
                0 => ((bus, 0, function, bar(index + 1)), (HIGH >> 32) as u32),
                1 => (place, (first * MIB) as u32),
                _ => (place, low),
            }
        }
    };
    let len = random.of(&[4, 4, 4, 2, 1]);
    (place, value.to_le_bytes()[..len].into())
}

/// The windows of a port, as the registers say.
fn windows(machine: &Machine, slot: u8) -> Vec<(u64, u64)> {
    let read = |register| u64::from(machine.read((0, slot, 0, register)));
    if read(COMMAND) & u64::from(MEMORY) == 0 {
        return vec![];
    }
    let window = |register: u64, base: u64, limit: u64| {
        let first = base << 32 | (register & 0xfff0) << 16;
        let last = limit << 32 | (register >> 16 & 0xfff0) << 16 | 0xf_ffff;
        (first, last)
    };
    vec![
        window(read(WINDOW), 0, 0),
        window(read(HIGH_WINDOW), read(0x28), read(0x2c)),
    ]
}

/// The BARs that may respond, by the rules of the document (S-E4), and their first and last
/// addresses.
fn possible(machine: &Machine) -> Vec<((usize, u8), u64, u64)> {
    let mut found = Vec::new();
    for (function, (slot, bars)) in FUNCTIONS.iter().enumerate() {
        let command = {
            let mut data = [0];
            let space = machine.functions[function].space.lock().unwrap();
            space.read(COMMAND.into(), &mut data);
            u32::from(data[0])
        };
        if command & MEMORY == 0 {
            continue;
        }
        for &(index, _, size) in *bars {
            let first = machine.address((function, index));
            let last = first.saturating_add(size - 1);
            let inside = |(start, end): (u64, u64)| start <= first && last <= end;
            let is_reachable = slot.function().is_none()
                || windows(machine, slot.device()).into_iter().any(inside);
            // The windows of the VM, of which the second is larger.
            let of_vm = [(LOW, MMCONFIG - 1), (HIGH, HIGH + (1 << 40))];
            if is_reachable && of_vm.into_iter().any(inside) {
                found.push(((function, index), first, last));
            }
        }
    }
    found
}

/// Whatever the guest writes, exactly the BARs respond that the registers allow, only there, and the
/// same after a restore. The VMM does not panic.
#[test]
fn random_registers_follow_the_rules() {
    const STEPS: u64 = 60;
    let (mut responding, mut hidden, mut moved) = (0, 0, 0);
    for seed in 0..300 {
        let mut random = Random::new(seed);
        let mut machine = Machine::new();
        if seed % 2 == 0 {
            machine.enable_memory();
        }
        for step in 0..STEPS {
            let (place, data) = random_write(&mut random);
            // Some change only one byte in the middle.
            let offset = random.of(&[0, 0, 0, 1, 2, 3]);
            let (register, data) = match data.len() {
                1 => (place.3 + offset, &data[..]),
                2 => (place.3 + (offset & 2), &data[..]),
                _ => (place.3, &data[..]),
            };
            machine.write_part((place.0, place.1, place.2, register), data);
            if step % 20 == 19 {
                machine = machine.move_to_new();
                moved += 1;
            }

            let possible = possible(&machine);
            for page in
                (0..RANDOM_MIB + 6).flat_map(|m| [0, 0x1000, 0x2000, 0x3000].map(|p| m * MIB + p))
            {
                for address in [LOW + page, HIGH + page] {
                    let here = || {
                        let bars = possible.iter();
                        bars.filter(|(_, first, last)| (first..=last).contains(&&address))
                    };
                    match machine.at(address) {
                        Some((function, bar)) => {
                            responding += 1;
                            let is_allowed =
                                here().any(|(id, ..)| name(*id) == Some((function, bar)));
                            assert!(is_allowed, "{seed} {step} {address:#x}: {function} {bar}");
                        }
                        // Two BARs at one place hide one, which another BAR can also do elsewhere.
                        None if here().count() == 1 => {
                            let (_, first, last) = here().next().unwrap();
                            let overlaps = |b: &&(_, u64, u64)| b.1 <= *last && *first <= b.2;
                            let count = possible.iter().filter(overlaps).count();
                            assert!(count > 1, "{seed} {step} {address:#x}: {possible:x?}");
                            hidden += 1;
                        }
                        None => {}
                    }
                }
            }
        }
    }
    println!("{responding} responding, {hidden} hidden, {moved} moved");
    assert!(responding > 10_000 && hidden > 10, "{responding} {hidden}");
}

/// The list of the devices has the port, and what is behind it (S-G5).
#[test]
fn another_place_is_refused() {
    let machine = Machine::new();
    let state = machine.handle().pci_state().unwrap();
    let slots: Vec<_> = state.functions.iter().map(|f| f.slot).collect();
    let behind = PciSlot::behind_port;
    let expected = [
        0.into(),
        PLAIN.into(),
        PORT.into(),
        behind(PORT, 0),
        behind(PORT, 1),
        OTHER_PORT.into(),
        behind(OTHER_PORT, 0),
    ];
    assert_eq!(slots, expected);
    let error = |change: &dyn Fn(&mut PciState)| {
        let mut state = state.clone();
        change(&mut state);
        Machine::restored(&state).map(|_| ()).unwrap_err()
    };
    // Function 1 was not behind the port, or there was another one.
    let slot = behind(PORT, 1);
    assert_eq!(
        error(&|s| drop(s.functions.remove(4))),
        PciNotRestored::ExtraDevice { slot }
    );
    let slot = behind(PORT, 2);
    let add = |s: &mut PciState| {
        let mut more = s.functions[4].clone();
        more.slot = slot;
        s.functions.insert(5, more);
    };
    assert_eq!(error(&add), PciNotRestored::MissingDevice { slot });
    // The same device was on bus 0.
    let result = error(&|s| s.functions[6].slot = 10.into());
    let slot = behind(OTHER_PORT, 0);
    assert_eq!(result, PciNotRestored::ExtraDevice { slot });
}

/// The CPU time of this process.
fn cpu_time() -> Duration {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: the call writes only to `time`.
    let result = unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut time) };
    assert_eq!(result, 0);
    Duration::new(time.tv_sec as u64, time.tv_nsec as u32)
}

/// How long a vCPU waits for one access in the largest configuration: 31 ports, 8 functions behind each
/// of them, and 6 BARs in each function. The guest can repeat these accesses.
#[test]
#[ignore = "only measures"]
fn measure_accesses_in_the_largest_configuration() {
    if !measure::wanted() {
        return;
    }
    const ROUNDS: u32 = 1000;
    const LIMIT: Duration = Duration::from_millis(10);
    let bars: Vec<BarOf> = (0..6).map(|i| (i, BarKind::Memory32, 0x1000)).collect();
    let mut root = PciRoot::new();
    for slot in 1..32 {
        let functions = (0..8).map(|_| Arc::new(Mutex::new(endpoint(&bars))) as _);
        root.add_behind_port(slot, functions.collect()).unwrap();
    }
    root.configure(&map()).unwrap();
    let machine = Machine::with(root, Vec::new());
    // The ports are on bus 0, and the last one leads to bus 31.
    const PORT: Place = (0, 31, 0, COMMAND);
    const FUNCTION: Place = (31, 0, 7, COMMAND);
    let first_bar = machine.read((31, 0, 7, bar(0)));
    let measure = |name: &str, writes: [(Place, u32); 2]| {
        let mut times: Vec<_> = (0..ROUNDS)
            .flat_map(|_| writes)
            .map(|(place, value)| {
                let (start, cpu_start) = (Instant::now(), cpu_time());
                machine.write(place, value);
                (start.elapsed(), cpu_time() - cpu_start)
            })
            .collect();
        times.sort();
        let (median, most) = (times[times.len() / 2].0, times[times.len() - 1].0);
        let late = times.iter().filter(|(time, _)| *time > LIMIT).count();
        // On a busy host, an access can also take long because its threads do not run.
        let cpu = times.iter().map(|(_, cpu)| *cpu).max().unwrap();
        println!(
            "{name}: median {median:?}, most {most:?} ({late} of {} above {LIMIT:?}), \
             most CPU time {cpu:?}",
            times.len()
        );
    };
    let set_all = |value| {
        for bus in 1..32 {
            (0..8).for_each(|function| machine.write((bus, 0, function, COMMAND), value));
            machine.write((0, bus, 0, COMMAND), value);
        }
    };
    let toggle = |place, bits| [(place, MEMORY | BUS_MASTER), (place, bits)];
    println!("nothing is enabled");
    measure("one function", toggle(FUNCTION, 0));
    let start = Instant::now();
    set_all(MEMORY | BUS_MASTER);
    println!("everything is enabled after {:?}", start.elapsed());
    measure("the same value", toggle(FUNCTION, MEMORY | BUS_MASTER));
    measure("the memory of one function", toggle(FUNCTION, BUS_MASTER));
    measure("the memory of one port", toggle(PORT, BUS_MASTER));
    measure("the bus master of one function", toggle(FUNCTION, MEMORY));
    measure("the bus master of one port", toggle(PORT, MEMORY));
    let at = |offset| ((31, 0, 7, bar(0)), first_bar + offset);
    // Behind the last BAR is another one, or nothing.
    measure("one BAR", [at(0x1000), at(0)]);
}
