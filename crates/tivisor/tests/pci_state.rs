//! Moves the state of the PCI bus to a new VM and compares both (S-E6). This does not need KVM.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use tivisor::address_map::AddressMap;
use tivisor::bars::BarId;
use tivisor::bus::{Bus, BusEditor, ConfigChange, DeviceBus};
use tivisor::config_space::{Bar, BarKind, ConfigSpace, Decoding, Identity};
use tivisor::control::{Control, ControlHandle, Event, Outcome};
use tivisor::devices::OtherControl;
use tivisor::pci::{
    BarPlacement, DeviceItem, FailureReporter, IoCompletion, PciFunction, PciNotRestored,
    PciNotSaved, PciRoot, PciState, Saveable, SlowOperations, StopCompletion,
};
use tivisor::range_map::AddressRange;

const LOW: u32 = 0xc000_0000;
/// The upper half of an address in the window for 64-bit BARs.
const HIGH: u32 = 0x3000;
const MMCONFIG: u64 = 0xe000_0000;
const ADDRESS_PORT: u16 = 0xcf8;
const RESET_PORT: u16 = 0xcf9;
const DATA_PORT: u16 = 0xcfc;

const COMMAND: u16 = 0x04;
const PCIEXBAR: u16 = 0x60;
/// A register with bits of every kind.
const MIXED: u16 = 0x40;
/// Limit for something that must happen.
const TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, PartialEq, Eq)]
enum Call {
    /// The index of the BAR and its address.
    Attach(u8, u64),
    Attached,
    BusMaster(bool),
    ApplyRegisters,
    /// Everything that does not belong to a restore.
    Other(&'static str),
}

/// A function that notes everything it is asked to do. Its BARs read as its slot and the index
/// of the BAR.
struct Function {
    slot: u8,
    space: Mutex<ConfigSpace>,
    calls: Mutex<Vec<Call>>,
    /// Whether the host refuses every BAR.
    refuses: Arc<AtomicBool>,
    /// The host refuses this BAR in any case.
    refuses_bar: Mutex<Option<u8>>,
    failures: Mutex<Option<FailureReporter>>,
    /// Whether the device fails as soon as it may work.
    fails: AtomicBool,
}

impl Function {
    fn note(&self, call: Call) {
        self.calls.lock().unwrap().push(call);
    }
}

impl PciFunction for Function {
    fn config_read(&self, offset: usize, data: &mut [u8]) {
        self.space.lock().unwrap().read(offset, data);
    }
    fn config_write(&self, offset: usize, data: &[u8]) -> Option<ConfigChange> {
        self.note(Call::Other("config_write"));
        self.space.lock().unwrap().write(offset, data)
    }
    fn decoding(&self) -> Decoding {
        self.space.lock().unwrap().decoding()
    }
    fn bar_read(&self, bar: u8, _: u64, data: &mut [u8]) -> Option<ConfigChange> {
        data.fill(self.slot * 8 + bar);
        None
    }
    fn attach_bar(&self, bar: u8, range: AddressRange, _: &mut SlowOperations) -> io::Result<()> {
        self.note(Call::Attach(bar, range.start()));
        if self.refuses.load(Ordering::SeqCst) || *self.refuses_bar.lock().unwrap() == Some(bar) {
            return Err(io::Error::from_raw_os_error(libc::ENOSPC));
        }
        Ok(())
    }
    fn detach_bar(&self, _: u8, _: AddressRange, _: &mut SlowOperations) -> io::Result<()> {
        self.note(Call::Other("detach_bar"));
        Ok(())
    }
    fn bars_attached(&self) {
        self.note(Call::Attached);
    }
    fn bus_master_enabled(&self, _: &mut SlowOperations) {
        self.note(Call::BusMaster(true));
    }
    fn bus_master_disabled(&self, _: &mut SlowOperations, io: IoCompletion) {
        self.note(Call::BusMaster(false));
        io.complete();
    }
    fn apply_registers(&self, _: &mut SlowOperations, _: &mut dyn FnMut() -> IoCompletion) {
        self.note(Call::ApplyRegisters);
    }
    fn connect(&self, failures: FailureReporter) {
        self.note(Call::Other("connect"));
        *self.failures.lock().unwrap() = Some(failures);
    }
    fn stop(&self, stopped: StopCompletion) {
        self.note(Call::Other("stop"));
        stopped.complete();
    }
    fn resume(&self, _: &mut SlowOperations) {
        self.note(Call::Other("resume"));
        if self.fails.load(Ordering::SeqCst) {
            let failures = self.failures.lock().unwrap();
            failures.as_ref().unwrap().report("it fails".into());
        }
    }
    fn oldest_io(&self) -> Option<Instant> {
        None
    }
    fn saveable(&self) -> Option<&dyn Saveable> {
        Some(&self.space)
    }
}

/// The index, the kind and the size of a BAR.
type BarOf = (u8, BarKind, u64);

const MEMORY_64: BarKind = BarKind::Memory64 { prefetchable: true };
/// The slots and the BARs of the functions.
const FUNCTIONS: [(u8, &[BarOf]); 3] = [
    (
        1,
        &[(0, BarKind::Memory32, 0x1000), (1, BarKind::Ports, 0x10)],
    ),
    (2, &[(0, MEMORY_64, 0x2000), (5, BarKind::Ports, 0x10)]),
    (31, &[(0, BarKind::Memory32, 0x1000)]),
];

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
    space.set(MIXED.into(), 0xff00_5aff_u32.to_le_bytes());
    space.make_writable(MIXED.into(), 0x0000_ff0f_u32.to_le_bytes());
    space.make_cleared_by_ones(MIXED.into(), 0x0ff0_0000_u32.to_le_bytes());
    space
}

fn map() -> AddressMap {
    AddressMap::direct_boot(2 << 20, 46).unwrap()
}

/// The functions of a VM, before they are attached.
struct Parts {
    root: PciRoot,
    functions: Vec<Arc<Function>>,
    refuses: Arc<AtomicBool>,
    bus: DeviceBus,
    editor: BusEditor,
}

impl Parts {
    fn new() -> Self {
        Self::with(FUNCTIONS.map(|(slot, bars)| (slot, space(bars))))
    }

    fn with(functions: impl IntoIterator<Item = (u8, ConfigSpace)>) -> Self {
        let refuses = Arc::<AtomicBool>::default();
        let mut root = PciRoot::new();
        let functions = functions.into_iter().map(|(slot, space)| {
            let function = Arc::new(Function {
                slot,
                space: Mutex::new(space),
                calls: Mutex::default(),
                refuses: Arc::clone(&refuses),
                refuses_bar: Mutex::default(),
                failures: Mutex::default(),
                fails: AtomicBool::default(),
            });
            root.add(slot, Arc::<Function>::clone(&function)).unwrap();
            function
        });
        let functions = functions.collect();
        let (bus, editor) = DeviceBus::new(map());
        Self {
            root,
            functions,
            refuses,
            bus,
            editor,
        }
    }

    fn restore(self, state: &PciState) -> Result<(Control, Machine), PciNotRestored> {
        let restored = self.root.restore(&map(), state)?;
        let (handle, control, devices) = Control::restored(restored.attach(self.editor)?);
        devices.resume(&control).unwrap();
        let machine = Machine {
            bus: self.bus,
            functions: self.functions,
            refuses: self.refuses,
            handle: Some(handle),
            control: None,
        };
        Ok((control, machine))
    }
}

fn restore_error(state: &PciState) -> PciNotRestored {
    Parts::new().restore(state).map(|_| ()).unwrap_err()
}

/// A VM without vCPUs. Its control thread runs.
struct Machine {
    bus: DeviceBus,
    functions: Vec<Arc<Function>>,
    refuses: Arc<AtomicBool>,
    handle: Option<ControlHandle>,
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

/// An access of the guest, or something that the host does.
#[derive(Debug, Clone, Copy)]
enum Step {
    /// Through the ports. The slot, the register, the value and the number of its bytes.
    Config(u8, u16, u32, usize),
    /// The same through MMCONFIG.
    Mmconfig(u8, u16, u32, usize),
    /// Writes port 0xCF8.
    Address(u32),
    /// Writes port 0xCF9.
    ResetControl(u8),
    /// Reads or writes the data port, wherever the address points.
    ReadData,
    WriteData(u32),
    /// Reads any address without RAM.
    Read(u64),
    /// Whether the host refuses BARs from now on.
    Refuse(bool),
}
use Step::{Address, Config, Mmconfig, Read, ReadData, Refuse, ResetControl, WriteData};

fn port_address(slot: u8, register: u16) -> u32 {
    1 << 31 | u32::from(slot) << 11 | u32::from(register & 0xfc)
}

impl Machine {
    fn new() -> Self {
        let mut parts = Parts::new();
        parts.root.configure(&map()).unwrap();
        parts.root.attach(&mut parts.editor).unwrap();
        let (handle, control) = Control::new(parts.editor);
        let machine = Self {
            bus: parts.bus,
            functions: parts.functions,
            refuses: parts.refuses,
            handle: Some(handle),
            control: None,
        };
        machine.run(control)
    }

    fn run(mut self, control: Control) -> Self {
        self.control = Some(thread::spawn(move || {
            control.run();
        }));
        self
    }

    fn restored(state: &PciState) -> Self {
        let (control, machine) = Parts::new().restore(state).unwrap();
        // Before anything runs, the state is the same already.
        assert_eq!(control.pci_state().as_ref(), Ok(state));
        machine.run(control)
    }

    fn state(&self) -> PciState {
        self.handle.as_ref().unwrap().pci_state().unwrap()
    }

    fn apply(&self, change: Option<ConfigChange>) {
        if let Some(change) = change {
            assert!(matches!(change, ConfigChange::UpdatePci(Some(_))));
            let handle = self.handle.as_ref().unwrap();
            assert_eq!(handle.request(change), Outcome::Done);
        }
    }

    fn read(&self, address: u64) -> [u8; 4] {
        let mut data = [0xff; 4];
        assert_eq!(self.bus.mmio_read(address, &mut data), None);
        data
    }

    fn port_read<const N: usize>(&self, port: u16) -> [u8; N] {
        let mut data = [0xff; N];
        assert_eq!(self.bus.port_read(port, &mut data), None);
        data
    }

    /// Returns what the guest reads.
    fn step(&self, step: Step) -> [u8; 4] {
        let nothing = [0; 4];
        match step {
            Config(slot, register, value, len) => {
                self.step(Address(port_address(slot, register)));
                let port = DATA_PORT + register % 4;
                self.apply(self.bus.port_write(port, &value.to_le_bytes()[..len]));
            }
            Mmconfig(slot, register, value, len) => {
                let address = MMCONFIG + u64::from(slot) * 0x8000 + u64::from(register);
                self.apply(self.bus.mmio_write(address, &value.to_le_bytes()[..len]));
            }
            Address(value) => {
                let change = self.bus.port_write(ADDRESS_PORT, &value.to_le_bytes());
                assert_eq!(change, None);
            }
            ResetControl(value) => {
                assert_eq!(self.bus.port_write(RESET_PORT, &[value]), None);
            }
            ReadData => return self.port_read(DATA_PORT),
            WriteData(value) => self.apply(self.bus.port_write(DATA_PORT, &value.to_le_bytes())),
            Read(address) => return self.read(address),
            Refuse(refuses) => self.refuses.store(refuses, Ordering::SeqCst),
        }
        nothing
    }

    /// Everything that the guest can read. This changes the address at port 0xCF8.
    fn view(&self) -> Vec<u8> {
        let mut view = Vec::new();
        // First, because this depends on the address from before.
        view.extend(self.port_read::<4>(DATA_PORT));
        view.extend(self.port_read::<4>(ADDRESS_PORT));
        view.extend(self.port_read::<1>(RESET_PORT));
        for slot in 0..32 {
            for register in (0..0x100).step_by(4) {
                view.extend(self.read(MMCONFIG + u64::from(slot) * 0x8000 + u64::from(register)));
                self.step(Address(port_address(slot, register)));
                view.extend(self.port_read::<4>(DATA_PORT));
            }
        }
        for page in 0..6 {
            let low = u64::from(LOW) + page * 0x1000;
            view.extend(self.read(low));
            view.extend(self.read(u64::from(HIGH) << 32 | low));
        }
        for port in (0x1000..0x1040).step_by(0x10) {
            view.extend(self.port_read::<4>(port));
        }
        view
    }

    /// Moves the state to a new VM, and compares everything that the guest can see.
    fn move_to_new(&self) -> Self {
        let state = self.state();
        let new = Self::restored(&state);
        // As in the old VM, for what comes next.
        new.step(Refuse(self.refuses.load(Ordering::SeqCst)));
        assert_eq!(new.view(), self.view());
        for machine in [self, &new] {
            machine.step(Address(state.config_address));
            assert_eq!(machine.state(), state);
        }
        new
    }

    /// Moves the state, and then does the same in both VMs.
    fn move_and_continue(&self, steps: impl IntoIterator<Item = Step>) {
        let new = self.move_to_new();
        for step in steps {
            assert_eq!(new.step(step), self.step(step), "{step:?}");
        }
        assert_eq!(new.state(), self.state());
        assert_eq!(new.view(), self.view());
    }

    fn placement(&self, slot: u8, bar: usize) -> BarPlacement {
        placement(&self.state(), slot, bar)
    }
}

fn placement(state: &PciState, slot: u8, bar: usize) -> BarPlacement {
    let function = state
        .functions
        .iter()
        .find(|f| f.slot == slot.into())
        .unwrap();
    function.bars[bar].unwrap().placement
}

const fn bar(index: u16) -> u16 {
    0x10 + index * 4
}

/// Enables the first BAR of a function at this address.
fn enable(slot: u8, address: u32) -> [Step; 2] {
    [
        Config(slot, bar(0), address, 4),
        Config(slot, COMMAND, 0b010, 1),
    ]
}

#[test]
fn a_hidden_bar_stays_hidden_and_appears_later() {
    // The visible one is that with the higher slot, which only the state shows.
    let machine = Machine::new();
    for step in [enable(31, LOW), enable(1, LOW)].concat() {
        machine.step(step);
    }
    assert_eq!(machine.placement(1, 0), BarPlacement::Hidden);
    assert_eq!(machine.placement(31, 0), BarPlacement::Visible);
    assert_eq!(machine.placement(2, 0), BarPlacement::Disabled);
    assert_eq!(machine.read(LOW.into()), [31 * 8; 4]);
    let leaves = Config(31, COMMAND, 0, 1);
    machine.move_and_continue([leaves, Read(LOW.into())]);
    assert_eq!(machine.read(LOW.into()), [8; 4]);
}

#[test]
fn a_refused_bar_stays_away_and_is_reported_again() {
    let machine = Machine::new();
    machine.step(Refuse(true));
    for step in enable(1, LOW) {
        machine.step(step);
    }
    // The host would accept it now, but the guest has to move it first.
    machine.step(Refuse(false));
    assert_eq!(machine.placement(1, 0), BarPlacement::Failed);
    let new = machine.move_to_new();
    assert_eq!(new.read(LOW.into()), [0xff; 4]);
    let moves = [
        // Another function can use the place.
        enable(31, LOW),
        [Read(LOW.into()), Config(31, COMMAND, 0, 1)],
        [
            Config(1, bar(0), LOW + 0x1000, 4),
            Read(u64::from(LOW) + 0x1000),
        ],
        [Config(1, bar(0), LOW, 4), Read(LOW.into())],
    ];
    machine.move_and_continue(moves.concat());
    assert_eq!(machine.read(LOW.into()), [8; 4]);

    // The operator of the new VM learns about it.
    let machine = Machine::new();
    machine.step(Refuse(true));
    for step in enable(1, LOW) {
        machine.step(step);
    }
    let (mut control, new) = Parts::new().restore(&machine.state()).unwrap();
    let (sender, events) = mpsc::channel();
    control.on_event(move |event| sender.send(event).unwrap());
    let _new = new.run(control);
    let event = events.recv_timeout(TIMEOUT).unwrap();
    let id = BarId {
        slot: 1.into(),
        bar: 0,
    };
    assert!(
        matches!(event, Event::BarFailed { bar, .. } if bar == id),
        "{event:?}"
    );
}

#[test]
fn mmconfig_and_the_ports_are_restored() {
    let machine = Machine::new();
    let id = Read(MMCONFIG + 0x8000);
    machine.move_and_continue([id]);
    assert_eq!(machine.step(id), [0x34, 0x12, 0x78, 0x56]);
    // Off, and at another address, which the register keeps.
    for (value, len) in [(0, 1), (0xb000_0001, 4)] {
        machine.step(Config(0, PCIEXBAR, value, len));
        assert_eq!(machine.step(id), [0xff; 4]);
        machine.move_and_continue([id, Config(0, PCIEXBAR, 0xe000_0001, 4), id]);
        assert_eq!(machine.step(id), [0x34, 0x12, 0x78, 0x56]);
    }

    // Only one half of an access has happened.
    for address in [
        port_address(1, 0),
        port_address(31, MIXED),
        0x7fff_ffff,
        u32::MAX,
        0,
    ] {
        machine.step(Address(address));
        machine.move_and_continue([ReadData, WriteData(0x00f0_a5a5), ReadData]);
    }
    for value in [0, 2, 8, 0xfb] {
        machine.step(ResetControl(value));
        assert_eq!(machine.state().reset_control, value & 0b1010);
        machine.move_to_new();
    }
}

/// Bits that the guest clears can have any value, but the others identify the device.
#[test]
fn registers_with_bits_of_every_kind_are_restored() {
    let machine = Machine::new();
    machine.step(Config(1, MIXED, 0x0f50_0000, 4));
    let state = machine.state();
    let at = usize::from(MIXED);
    assert_eq!(state.functions[1].registers[at..at + 4], [0xf0, 0, 0, 0xf0]);
    machine.move_and_continue([Config(1, MIXED, 0xffff_ffff, 4)]);
}

/// The guest cannot reach the functions until everything is restored.
#[test]
fn functions_are_asked_for_nothing_before_their_registers_are_complete() {
    let machine = Machine::new();
    let steps = [
        Config(1, bar(0), LOW, 4),
        Config(1, bar(1), 0x1000, 4),
        Config(1, COMMAND, 0b111, 1),
        // The driver of this one stopped it, and that of the last one never began.
        Config(2, COMMAND, 0b100, 1),
        Config(2, COMMAND, 0, 1),
    ];
    for step in steps {
        machine.step(step);
    }
    let state = machine.state();

    let parts = Parts::new();
    let calls = |functions: &[Arc<Function>]| -> Vec<_> {
        let calls = functions.iter().map(|f| &f.calls);
        calls
            .map(|c| std::mem::take(&mut *c.lock().unwrap()))
            .collect()
    };
    let restored = parts.root.restore(&map(), &state).unwrap();
    assert_eq!(calls(&parts.functions), [vec![], vec![], vec![]]);
    let mut data = [0xff; 4];
    assert_eq!(parts.bus.mmio_read(LOW.into(), &mut data), None);
    assert_eq!(parts.bus.port_read(ADDRESS_PORT, &mut data), None);
    assert_eq!(data, [0xff; 4]);

    let bus = restored.attach(parts.editor).unwrap();
    let first = vec![
        Call::Attach(0, LOW.into()),
        Call::Attach(1, 0x1000),
        Call::Attached,
        Call::BusMaster(true),
        Call::ApplyRegisters,
    ];
    let others = || vec![Call::ApplyRegisters];
    assert_eq!(calls(&parts.functions), [first, others(), others()]);
    let (_handle, control, devices) = Control::restored(bus);
    let connect = || vec![Call::Other("connect")];
    let expected = [connect(), connect(), connect()];
    assert_eq!(calls(&parts.functions), expected);
    // Last, they may work.
    devices.resume(&control).unwrap();
    let resume = || vec![Call::Other("resume")];
    let expected = [resume(), resume(), resume()];
    assert_eq!(calls(&parts.functions), expected);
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

    fn below(&mut self, end: u64) -> u64 {
        self.next() % end
    }

    fn of<T: Copy>(&mut self, values: &[T]) -> T {
        values[self.below(values.len() as u64) as usize]
    }
}

/// Mostly an access that can change the layout. There are only a few addresses, so that BARs
/// often overlap.
fn random_step(random: &mut Random) -> Step {
    let slot = random.of(&[1, 2, 31]);
    let low = LOW + random.below(5) as u32 * 0x1000;
    let len = random.of(&[1, 2, 4]);
    let any = random.next() as u32;
    let write = if random.below(4) == 0 {
        Mmconfig
    } else {
        Config
    };
    match random.below(20) {
        0..5 => write(slot, bar(0), random.of(&[low, low, low, 0, any]), 4),
        5 | 6 => write(2, bar(1), random.of(&[0, HIGH, any]), 4),
        7 => write(1, bar(1), 0x1000 + random.below(3) as u32 * 0x10, 4),
        8 => write(2, bar(5), 0x1000 + random.below(3) as u32 * 0x10, 4),
        9..13 => write(slot, COMMAND, random.of(&[0b111, 0b011, 0b010, 0, any]), 1),
        13 => {
            let register = random.below(0x100 / 4) as u16 * 4;
            write(random.of(&[0, slot]), register, any, len)
        }
        14 => Config(
            0,
            PCIEXBAR,
            random.of(&[0xe000_0001, 0xe000_0001, 0xe000_0000, any]),
            4,
        ),
        15 => Address(random.of(&[any, port_address(slot, any as u16)])),
        16 => ResetControl(any as u8 & !0b100),
        17 => random.of(&[ReadData, WriteData(any)]),
        18 => Read(random.of(&[low.into(), u64::from(HIGH) << 32 | u64::from(low)])),
        _ => Refuse(random.below(3) == 0),
    }
}

/// The numbers do not depend on time, so the counts at the end are the same in every run.
#[test]
fn random_states_can_be_moved() {
    let mut seen = [0; 6];
    for seed in 0..1000 {
        let mut random = Random::new(seed);
        let machine = Machine::new();
        for _ in 0..random.below(60) {
            machine.step(random_step(&mut random));
        }
        let state = machine.state();
        let bars = || state.functions.iter().flat_map(|f| f.bars.iter().flatten());
        let has = |placement| bars().any(|bar| bar.placement == placement);
        let id = machine.read(MMCONFIG);
        for (seen, now) in seen.iter_mut().zip([
            has(BarPlacement::Visible),
            has(BarPlacement::Hidden),
            has(BarPlacement::Failed),
            has(BarPlacement::Disabled),
            id == [0xff; 4],
            id != [0xff; 4],
        ]) {
            *seen += u32::from(now);
        }
        let steps: Vec<_> = (0..20).map(|_| random_step(&mut random)).collect();
        machine.move_and_continue(steps);
    }
    assert!(seen.iter().all(|&count| count >= 50), "{seen:?}");
}

/// A state with a BAR of each placement.
fn mixed_state() -> PciState {
    let machine = Machine::new();
    machine.step(Refuse(true));
    for step in enable(2, LOW + 0x4000) {
        machine.step(step);
    }
    machine.step(Refuse(false));
    for step in [enable(31, LOW), enable(1, LOW)].concat() {
        machine.step(step);
    }
    machine.state()
}

fn set(state: &mut PciState, index: usize, offset: u16, value: &[u8]) {
    let offset = usize::from(offset);
    state.functions[index].registers[offset..offset + value.len()].copy_from_slice(value);
}

#[test]
fn a_placement_that_does_not_follow_from_the_registers_is_refused() {
    use BarPlacement::{Disabled, Failed, Hidden, Visible};
    let good = mixed_state();
    let id = |slot| BarId { slot, bar: 0 };
    let expected = [(1, 1, Hidden), (2, 2, Failed), (3, 31, Visible)];
    for (index, slot, now) in expected {
        assert_eq!(placement(&good, slot, 0), now);
        for other in [Disabled, Visible, Hidden, Failed] {
            if other == now {
                continue;
            }
            let mut state = good.clone();
            state.functions[index].bars[0].as_mut().unwrap().placement = other;
            let result = Parts::new().restore(&state).map(|_| ());
            // Nothing contradicts a hidden BAR that was refused, and a refused one that is
            // alone at its address can be visible. Without the visible one, the hidden one
            // would appear.
            let expected = match (now, other) {
                (Hidden, Failed) | (Failed, Visible) => Ok(()),
                // Two at the same place. The first slot has priority.
                (Hidden, Visible) => Err(PciNotRestored::Placement(id(31.into()))),
                (Visible, Hidden | Failed) => Err(PciNotRestored::Placement(id(1.into()))),
                _ => Err(PciNotRestored::Placement(id(slot.into()))),
            };
            assert_eq!(result, expected, "{now:?} {other:?}");
        }
    }
    // The registers say something else.
    let mut state = good.clone();
    set(&mut state, 1, bar(0), &(LOW + 0x1000).to_le_bytes());
    assert_eq!(
        restore_error(&state),
        PciNotRestored::Placement(id(1.into()))
    );
    let mut state = good.clone();
    set(&mut state, 3, COMMAND, &[0]);
    assert_eq!(
        restore_error(&state),
        PciNotRestored::Placement(id(31.into()))
    );
    // The end of this BAR is after the last address.
    let mut state = good;
    set(&mut state, 2, bar(0), &0xffff_e00c_u32.to_le_bytes());
    set(&mut state, 2, bar(1), &[0xff; 4]);
    state.functions[2].bars[0].as_mut().unwrap().placement = Visible;
    assert_eq!(
        restore_error(&state),
        PciNotRestored::Placement(id(2.into()))
    );
}

#[test]
fn another_list_of_devices_is_refused() {
    let good = mixed_state();
    let with = |change: &dyn Fn(&mut PciState)| {
        let mut state = good.clone();
        change(&mut state);
        restore_error(&state)
    };
    let other = |item, saved, device| PciNotRestored::OtherDevice {
        slot: 1.into(),
        item,
        saved,
        device,
    };
    let bar = |state: &mut PciState| state.functions[1].bars[0].as_mut().unwrap().size = 0x2000;
    let size = 0x100;
    type Change<'a> = &'a dyn Fn(&mut PciState);
    let cases: [(PciNotRestored, Change); _] = [
        (PciNotRestored::ExtraDevice { slot: 2.into() }, &|s| {
            s.functions.remove(2);
        }),
        (PciNotRestored::ExtraDevice { slot: 0.into() }, &|s| {
            s.functions.clear();
        }),
        (PciNotRestored::MissingDevice { slot: 7.into() }, &|s| {
            let mut new = s.functions[2].clone();
            new.slot = 7.into();
            s.functions.insert(3, new);
        }),
        (PciNotRestored::MissingDevice { slot: 255.into() }, &|s| {
            let mut new = s.functions[2].clone();
            new.slot = 255.into();
            s.functions.push(new);
        }),
        (PciNotRestored::Order, &|s| s.functions.swap(1, 2)),
        (PciNotRestored::Order, &|s| s.functions[2].slot = 1.into()),
        (PciNotRestored::ResetControl(4), &|s| s.reset_control = 4),
        (other(DeviceItem::Vendor, 0x1235, 0x1234), &|s| {
            set(s, 1, 0, &[0x35]);
        }),
        (other(DeviceItem::Device, 0x5778, 0x5678), &|s| {
            set(s, 1, 3, &[0x57]);
        }),
        (other(DeviceItem::BarSize(0), 0x2000, 0x1000), &bar),
        (other(DeviceItem::BarSize(1), 0, 0x10), &|s| {
            s.functions[1].bars[1] = None;
        }),
        (other(DeviceItem::BarSize(4), 0x1000, 0), &|s| {
            s.functions[1].bars[4] = s.functions[1].bars[0].map(|mut bar| {
                bar.size = 0x1000;
                bar
            });
        }),
        (
            PciNotRestored::Placement(BarId {
                slot: 1.into(),
                bar: 4,
            }),
            &|s| {
                s.functions[1].bars[4] = s.functions[1].bars[0].map(|mut bar| {
                    bar.size = 0;
                    bar
                });
            },
        ),
        (other(DeviceItem::ConfigSpaceSize, 0, size), &|s| {
            s.functions[1].registers.clear();
        }),
        (other(DeviceItem::ConfigSpaceSize, 0x101, size), &|s| {
            s.functions[1].registers.push(0);
        }),
        // The class, a reserved bit of the command, and the kind of a BAR.
        (other(DeviceItem::ReadOnly(0x0b), 0xfe, 0xff), &|s| {
            set(s, 1, 0x0b, &[0xfe]);
        }),
        (other(DeviceItem::ReadOnly(0x05), 1, 0), &|s| {
            set(s, 1, 0x05, &[1]);
        }),
        (other(DeviceItem::ReadOnly(0x10), 8, 0), &|s| {
            set(s, 1, 0x10, &[8]);
        }),
        // Only the read-only bits of a byte count.
        (other(DeviceItem::ReadOnly(MIXED), 0xe0, 0xf0), &|s| {
            set(s, 1, MIXED, &[0xe3]);
        }),
    ];
    for (error, change) in cases {
        assert_eq!(with(change), error);
        assert!(!error.to_string().is_empty());
    }
    let text = other(DeviceItem::Vendor, 0x1235, 0x1234).to_string();
    assert!(
        text.contains("slot 1") && text.contains("vendor ID"),
        "{text}"
    );

    // The new VM has another device.
    let other = FUNCTIONS
        .map(|(slot, bars)| (slot, space(bars)))
        .into_iter();
    let parts = Parts::with(other.take(2));
    let error = parts.restore(&good).map(|_| ()).unwrap_err();
    assert_eq!(error, PciNotRestored::MissingDevice { slot: 31.into() });
}

#[test]
fn a_host_that_refuses_a_bar_ends_the_restore() {
    let state = mixed_state();
    let parts = Parts::new();
    parts.refuses.store(true, Ordering::SeqCst);
    let error = parts.restore(&state).map(|_| ()).unwrap_err();
    let PciNotRestored::BarRefused { bar, .. } = error else {
        panic!("{error}");
    };
    // The hidden and the refused one are not tried.
    assert_eq!(
        bar,
        BarId {
            slot: 31.into(),
            bar: 0
        }
    );
}

/// The first work after a restore can already show that a device is broken.
#[test]
fn a_failure_right_after_the_restore_is_reported() {
    let state = mixed_state();
    let parts = Parts::new();
    parts.functions[1].fails.store(true, Ordering::SeqCst);
    let (mut control, machine) = parts.restore(&state).unwrap();
    let (sender, events) = mpsc::channel();
    control.on_event(move |event| sender.send(event).unwrap());
    let _machine = machine.run(control);
    let is_failure =
        |event: &Event| matches!(event, Event::DeviceFailed { slot, .. } if *slot == 2.into());
    while !is_failure(&events.recv_timeout(TIMEOUT).unwrap()) {}
}

/// Without a control thread, the devices would work, but nobody would hear of their failures.
/// The one of another VM does not help.
#[test]
fn devices_need_the_control_thread_of_their_own_vm() {
    let state = mixed_state();
    let restore = || {
        let parts = Parts::new();
        let bus = parts.root.restore(&map(), &state).unwrap();
        let restored = Control::restored(bus.attach(parts.editor).unwrap());
        (parts.functions, restored)
    };
    let (_, (_handle, other, _)) = restore();
    let (_handle, without_devices) = Control::new(DeviceBus::new(map()).1);
    for control in [&other, &without_devices] {
        for own_exists in [true, false] {
            let (functions, (handle, own, devices)) = restore();
            // Only while these exist can the devices work at all.
            let own = own_exists.then_some((handle, own));
            assert_eq!(devices.resume(control), Err(OtherControl));
            for function in functions {
                let calls = function.calls.lock().unwrap();
                assert!(!calls.contains(&Call::Other("resume")), "{calls:?}");
            }
            drop(own);
        }
    }
}

/// The old VM can continue after a restore that fails. If the new devices had begun to work, both
/// would do the same requests.
#[test]
fn no_device_works_if_the_restore_fails() {
    let state = {
        let machine = Machine::new();
        let high = [
            Config(2, bar(0), LOW + 0x4000, 4),
            Config(2, bar(1), HIGH, 4),
        ];
        let ports = [Config(1, bar(1), 0x1000, 4), Config(2, bar(5), 0x1010, 4)];
        let low = [
            Config(1, bar(0), LOW, 4),
            Config(31, bar(0), LOW + 0x1000, 4),
        ];
        for step in [high, ports, low].concat() {
            machine.step(step);
        }
        for slot in [1, 2, 31] {
            machine.step(Config(slot, COMMAND, 0b111, 1));
        }
        machine.state()
    };
    // The host refuses one BAR, whichever that is.
    for (index, refused) in [(0, 0), (0, 1), (1, 0), (1, 5), (2, 0)] {
        let parts = Parts::new();
        *parts.functions[index].refuses_bar.lock().unwrap() = Some(refused);
        let restored = parts.root.restore(&map(), &state).unwrap();
        let error = restored.attach(parts.editor).unwrap_err();
        let expected = BarId {
            slot: parts.functions[index].slot.into(),
            bar: refused,
        };
        assert!(
            matches!(error, PciNotRestored::BarRefused { bar, .. } if bar == expected),
            "{error:?}"
        );
        for function in &parts.functions {
            let calls = function.calls.lock().unwrap();
            let only_attached = calls.iter().all(|call| matches!(call, Call::Attach(..)));
            assert!(
                only_attached,
                "{expected:?}, slot {}: {calls:?}",
                function.slot
            );
        }
    }
    // The BARs do not fit into the layout of the new VM. Then nothing is registered either.
    let parts = Parts::new();
    let restored = parts.root.restore(&map(), &state).unwrap();
    let smaller = AddressMap::direct_boot(2 << 20, 40).unwrap();
    let error = restored.attach(DeviceBus::new(smaller).1).unwrap_err();
    assert_eq!(
        error,
        PciNotRestored::Placement(BarId {
            slot: 2.into(),
            bar: 0
        })
    );
    for function in &parts.functions {
        assert_eq!(*function.calls.lock().unwrap(), []);
    }
}

/// The layout decides about the windows, so it must be the same in both steps.
#[test]
fn the_bus_needs_the_layout_that_was_checked() {
    let state = {
        let machine = Machine::new();
        let high = [Config(2, bar(1), HIGH, 4), Config(2, COMMAND, 0b010, 1)];
        for step in high {
            machine.step(step);
        }
        assert_eq!(machine.placement(2, 0), BarPlacement::Visible);
        machine.state()
    };
    let restored = Parts::new().root.restore(&map(), &state).unwrap();
    let smaller = AddressMap::direct_boot(2 << 20, 40).unwrap();
    let error = restored
        .attach(DeviceBus::new(smaller.clone()).1)
        .unwrap_err();
    let bar = BarId {
        slot: 2.into(),
        bar: 0,
    };
    assert_eq!(error, PciNotRestored::Placement(bar));
    let error = Parts::new().root.restore(&smaller, &state).unwrap_err();
    assert_eq!(error, PciNotRestored::Placement(bar));

    let restored = Parts::new().root.restore(&map(), &state).unwrap();
    let editor = DeviceBus::new(AddressMap::new([]).unwrap()).1;
    let error = restored.attach(editor).unwrap_err();
    assert!(matches!(error, PciNotRestored::Bus(_)), "{error:?}");
}

#[test]
fn a_state_that_cannot_be_restored_is_not_taken() {
    let machine = Machine::new();
    // The control thread does not know about these writes yet.
    let function = &machine.functions[0];
    let handle = machine.handle.clone().unwrap();
    for (offset, on, off) in [(4, 0b010, 0), (4, 0b100, 0)] {
        let change = function.config_write(offset, &[on]);
        assert_eq!(handle.pci_state(), Err(PciNotSaved::Changing));
        machine.apply(change.map(|_| ConfigChange::UpdatePci(Some(1.into()))));
        assert!(handle.pci_state().is_ok());
        let _ = function.config_write(offset, &[off]);
        let _ = function.config_write(offset, &[on]);
        let changed = on == 0b100;
        assert_eq!(
            handle.pci_state().is_err(),
            changed,
            "a stop that nobody has seen"
        );
        machine.apply(Some(ConfigChange::UpdatePci(Some(1.into()))));
        let _ = function.config_write(offset, &[off]);
        machine.apply(Some(ConfigChange::UpdatePci(Some(1.into()))));
    }
    machine.step(Address(port_address(0, PCIEXBAR)));
    let change = machine.bus.port_write(DATA_PORT, &[0]);
    assert_eq!(handle.pci_state(), Err(PciNotSaved::Changing));
    machine.apply(change);
    assert!(handle.pci_state().is_ok());

    assert_eq!(handle.request(ConfigChange::PowerOff), Outcome::Terminated);
    assert_eq!(handle.pci_state(), Err(PciNotSaved::Ended));

    let (_handle, control) = Control::new(DeviceBus::new(map()).1);
    assert_eq!(control.pci_state(), Err(PciNotSaved::NoBus));
}

/// A device that does not say that it can be saved.
#[test]
fn a_device_without_support_is_named() {
    struct Unknown(Mutex<ConfigSpace>);
    impl PciFunction for Unknown {
        fn config_read(&self, offset: usize, data: &mut [u8]) {
            self.0.config_read(offset, data);
        }
        fn config_write(&self, offset: usize, data: &[u8]) -> Option<ConfigChange> {
            self.0.config_write(offset, data)
        }
        fn decoding(&self) -> Decoding {
            self.0.decoding()
        }
        fn bus_master_disabled(&self, _: &mut SlowOperations, io: IoCompletion) {
            io.complete();
        }
        fn stop(&self, stopped: StopCompletion) {
            stopped.complete();
        }
        fn resume(&self, _: &mut SlowOperations) {}
        fn oldest_io(&self) -> Option<Instant> {
            None
        }
    }
    let state = mixed_state();
    let root = || {
        let Parts { mut root, .. } = Parts::new();
        root.add(3, Arc::new(Unknown(Mutex::new(space(&[])))))
            .unwrap();
        root
    };
    let mut editor = DeviceBus::new(map()).1;
    root().attach(&mut editor).unwrap();
    let (_handle, control) = Control::new(editor);
    assert_eq!(
        control.pci_state(),
        Err(PciNotSaved::NotSaveable { slot: 3.into() })
    );
    let error = root().restore(&map(), &state).unwrap_err();
    assert_eq!(error, PciNotRestored::NotSaveable { slot: 3.into() });
}

/// Whatever the state says, it is refused or it is what the new VM has then.
#[test]
fn damaged_states_are_harmless() {
    let states = [mixed_state(), Machine::new().state()];
    let mut random = Random::new(1);
    let mut accepted = 0;
    for _ in 0..20_000 {
        let mut state = random.of(&[&states[0], &states[1]]).clone();
        for _ in 0..1 + random.below(3) {
            let count = state.functions.len() as u64;
            let any = random.next();
            let function = &mut state.functions[random.below(count) as usize];
            match random.below(8) {
                0..5 => {
                    // Mostly where the guest can write.
                    let at = random.of(&[0x04, 0x10, 0x11, 0x12, 0x13, 0x3c, 0x60, any % 0x100]);
                    let value = random.of(&[any as u8, 0, 0xff, 0b010, 0xc0]);
                    if let Some(byte) = function.registers.get_mut(at as usize) {
                        *byte = value;
                    }
                }
                5 => {
                    if let Some(bar) = &mut function.bars[random.below(6) as usize] {
                        use BarPlacement::{Disabled, Failed, Hidden, Visible};
                        bar.placement = random.of(&[Disabled, Visible, Hidden, Failed]);
                    }
                }
                6 => match random.below(4) {
                    0 => function.slot = (any as u8 % 40).into(),
                    1 => function.registers.truncate(any as usize % 0x100),
                    2 => function.bars[random.below(6) as usize] = None,
                    _ => {
                        if let Some(bar) = &mut function.bars[0] {
                            bar.size = random.of(&[0, 1, any, u64::MAX]);
                        }
                    }
                },
                _ => {
                    state.config_address = any as u32;
                    state.reset_control = any as u8 & random.of(&[0b1010, 0xff]);
                }
            }
        }
        if let Ok((control, machine)) = Parts::new().restore(&state) {
            accepted += 1;
            assert_eq!(control.pci_state().as_ref(), Ok(&state));
            // It works, wherever the data is wrong.
            for step in [ReadData, Read(LOW.into())] {
                machine.step(step);
            }
        }
    }
    assert!((1000..19_000).contains(&accepted), "{accepted}");
}
