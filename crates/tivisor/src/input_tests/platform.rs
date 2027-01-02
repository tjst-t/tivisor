//! Accesses of a guest to every port and every address without RAM: the devices that never move, the
//! PCI buses with their configuration spaces and BARs, and the DMA that some registers start. The
//! queues of the virtio devices have tests of their own.
//!
//! One test compares each access with [`model`]. In the other one, two vCPUs use everything at the same
//! time, so nobody can say what they read. It checks that nothing panics or waits forever and that no
//! DMA goes elsewhere. After that, a driver sets every register, and the first test continues on the
//! same VM: the devices must do again what the documents say.

use std::collections::BTreeMap;
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Instant;

use tivisor_common::variables::{Client, Phase, Reply, Request, Timeouts};

use self::model::{Asked, BarPlan, BarType, Change, Device, FIXED, GROUPS, Kind, Model, PENDING};
use self::model::{Place, Ram, TABLE, answer};
use super::{Case, Length, Paths, Test, lock, run};
use crate::address_map::{AddressMap, Region, RegionKind};
use crate::bus::{Bus, ConfigChange, DeviceBus, Space};
use crate::config_space::{Bar, BarKind, ConfigSpace, Decoding, ExpressKind, Identity};
use crate::control::{Control, ControlEnd, ControlHandle, Event, Outcome};
use crate::fw_cfg::{FwCfg, Items};
use crate::host::Host;
use crate::hotplug_registers::HotplugRegisters;
use crate::lpc;
use crate::memory::{GuestMemory, RamAllocation};
use crate::msix::{Msix, MsixPlace};
use crate::pci::{IoCompletion, PciFunction, PciRoot, SlowOperations, StopCompletion};
use crate::power::{GeneralEvent, PowerManagement};
use crate::range_map::AddressRange;
use crate::rtc::Rtc;
use crate::serial::{COM1, PORTS, Serial};
use crate::topology::Topology;
use crate::uefi_variables::tests::peer::{Service, Step, Usual, pair};
use crate::uefi_variables::tests::prepare;
use crate::uefi_variables::{VariableDevice, Variables};
use crate::virtqueue::Random;
use crate::vm::{Vm, VmBuilder};

mod model;

const MIB: u64 = 1 << 20;

/// The RAM: three regions that follow each other, and one from 4 GiB on.
const LOW_END: u64 = 3 * MIB;
const HIGH: u64 = 1 << 32;
const HIGH_END: u64 = HIGH + MIB;
/// Nothing in the test with two vCPUs gives the VMM an address here.
const UNTOUCHED: std::ops::Range<u64> = MIB..2 * MIB;
/// Each vCPU has its requests in its own part.
const REQUESTS: u64 = 0x8_0000;
const REQUESTS_SIZE: u64 = 0x2_0000;

/// Where BARs can be.
const WINDOWS: [(u64, u64); 2] = [(0xc000_0000, 0xdfff_ffff), (0x8_0000_0000, 0xf_fffe_ffff)];

const MEMORY_BARS: &[BarPlan] = &[
    (0, BarType::Memory32, 0x4000),
    (1, BarType::Ports, 0x10),
    (2, BarType::Memory64, 0x1_0000),
];
const LARGE_BARS: &[BarPlan] = &[
    (0, BarType::Memory64, 0x10_0000),
    (2, BarType::Memory32, 0x10),
    (3, BarType::Ports, 0x100),
    (5, BarType::Memory32, 0x1000),
];
const BEHIND_BARS: &[BarPlan] = &[
    (0, BarType::Memory64, 0x4000),
    (4, BarType::Memory32, 0x8000),
];
const VECTORS: u16 = 5;

const FIXED_PORT: u8 = 5;
const PORT: u8 = 6;
const EMPTY_PORT: u8 = 7;
/// In the order in which they take a place that several want.
const FUNCTIONS: [(Place, Kind); 10] = [
    ((0, None), Kind::HostBridge),
    ((3, None), Kind::Device(MEMORY_BARS, VECTORS)),
    ((4, None), Kind::Device(LARGE_BARS, 0)),
    ((FIXED_PORT, None), Kind::FixedPort),
    ((FIXED_PORT, Some(0)), Kind::Device(BEHIND_BARS, 70)),
    ((FIXED_PORT, Some(1)), Kind::Device(BEHIND_BARS, 0)),
    ((PORT, None), Kind::HotplugPort),
    ((PORT, Some(0)), Kind::Device(BEHIND_BARS, VECTORS)),
    ((EMPTY_PORT, None), Kind::HotplugPort),
    ((lpc::SLOT, None), Kind::Lpc),
];

const LOADER: &str = "etc/table-loader";
const ITEMS: [(u16, &[u8]); 2] = [(0x05, &[2, 0]), (0x8001, b"specific")];

/// How often each of them has to happen in 100 cases.
const PATHS: [(&str, u64); 24] = [
    ("accesses without a device", 1000),
    ("accesses to a register", 10_000),
    ("accesses to a BAR", 2000),
    ("accesses to a BAR behind a port", 300),
    ("accesses to a BAR for ports", 200),
    ("accesses to the end of a device and more", 500),
    ("changes of the BARs that respond", 1000),
    ("BARs that do not respond", 1000),
    ("messages", 300),
    ("interrupts that wait", 100),
    ("transfers of the firmware configuration", 300),
    ("transfers that are refused", 100),
    ("selections of the loader", 10),
    ("requests of the firmware for variables", 200),
    ("requests with a mistake", 200),
    ("phases", 50),
    ("bytes on the serial port", 100),
    ("resets and ends", 100),
    ("sleep types that do not exist", 10),
    ("requests to give a device back", 50),
    ("devices that were given back", 10),
    ("changes of the place of the registers", 20),
    ("states that were saved", 100),
    ("values of a stopped clock", 20),
];

/// What a guest can do only once, so that it is over when the model knows everything again.
const ONCE: [&str; 3] = [
    "selections of the loader",
    "phases",
    "sleep types that do not exist",
];
const PATHS_OF_BOTH: [(&str, u64); 5] = [
    ("messages while both run", 50),
    ("bytes on the serial port while both run", 100),
    ("requests for variables while both run", 100),
    ("transfers to the RAM while both run", 400),
    ("devices given back while both run", 5),
];

/// A function whose BARs are memory.
struct TestFunction {
    space: Mutex<ConfigSpace>,
    /// In the order of the plan.
    content: Vec<(u8, Mutex<Vec<u8>>)>,
    msix: Option<Msix>,
    sent: Arc<Mutex<Vec<(u64, u32)>>>,
}

impl TestFunction {
    fn new(plan: &[BarPlan], vectors: u16, is_behind: bool) -> Self {
        let mut space = ConfigSpace::new(&Identity {
            vendor: 0x1234,
            device: 0x5678,
            class: [0xff, 0, 0],
            ..Identity::default()
        });
        for &(index, kind, size) in plan {
            let kind = match kind {
                BarType::Memory32 => BarKind::Memory32,
                BarType::Memory64 => BarKind::Memory64 { prefetchable: true },
                BarType::Ports => BarKind::Ports,
            };
            space.add_bar(index, Bar { kind, size });
        }
        let sent: Arc<Mutex<Vec<_>>> = Arc::default();
        let messages = Arc::clone(&sent);
        let msix = (vectors != 0).then(|| {
            let send = move |msi: crate::ioapic::Msi| {
                lock(&messages).push((msi.address, msi.data));
                true
            };
            let place = MsixPlace {
                bar: 0,
                table: TABLE as u32,
                pending_bits: PENDING as u32,
            };
            Msix::with_sender(Box::new(send), &mut space, vectors, place)
        });
        if is_behind {
            space.make_express(ExpressKind::Endpoint);
        }
        let content = plan
            .iter()
            .map(|&(index, _, size)| (index, vec![0; size as usize].into()));
        Self {
            space: Mutex::new(space),
            content: content.collect(),
            msix,
            sent,
        }
    }

    /// The bytes of a BAR. It panics if the access is not inside.
    fn with<T>(&self, bar: u8, offset: u64, len: usize, f: impl FnOnce(&mut [u8]) -> T) -> T {
        let (_, content) = self.content.iter().find(|(i, _)| *i == bar).unwrap();
        f(&mut lock(content)[offset as usize..][..len])
    }
}

impl PciFunction for TestFunction {
    fn config_read(&self, offset: usize, data: &mut [u8]) {
        lock(&self.space).read(offset, data);
    }

    fn config_write(&self, offset: usize, data: &[u8]) -> Option<ConfigChange> {
        let change = lock(&self.space).write(offset, data);
        if let Some(msix) = &self.msix {
            msix.config_written(&self.space, offset, data.len());
        }
        change
    }

    fn decoding(&self) -> Decoding {
        lock(&self.space).decoding()
    }

    fn bar_read(&self, bar: u8, offset: u64, data: &mut [u8]) -> Option<ConfigChange> {
        let msix = self.msix.as_ref();
        if !msix.is_some_and(|msix| msix.read(bar, offset, data)) {
            self.with(bar, offset, data.len(), |content| {
                data.copy_from_slice(content);
            });
        }
        None
    }

    fn bar_write(&self, bar: u8, offset: u64, data: &[u8]) -> Option<ConfigChange> {
        let msix = self.msix.as_ref();
        if !msix.is_some_and(|msix| msix.write(bar, offset, data)) {
            self.with(bar, offset, data.len(), |content| {
                content.copy_from_slice(data);
            });
        }
        None
    }

    fn bus_master_enabled(&self, _: &mut SlowOperations) {
        if let Some(msix) = &self.msix {
            msix.set_bus_master(true);
        }
    }

    fn bus_master_disabled(&self, _: &mut SlowOperations, io: IoCompletion) {
        if let Some(msix) = &self.msix {
            msix.set_bus_master(false);
        }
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

#[derive(Clone, Default)]
struct Output(Arc<Mutex<Vec<u8>>>);

impl Write for Output {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        lock(&self.0).extend(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// What the cases of one thread share, because it takes long to make.
struct Shared {
    vm: Vm,
    map: AddressMap,
    memory: Arc<GuestMemory>,
    variables: Variables,
    asked: Arc<Mutex<Vec<Asked>>>,
    files: Vec<(&'static str, Vec<u8>)>,
    /// The other end of the connection.
    _service: Mutex<Service>,
}

impl Shared {
    fn new() -> Self {
        let range = |start: u64, end: u64| AddressRange::new(start, end - start).unwrap();
        let regions = [
            (range(0, 0xa_0000), RegionKind::Ram),
            (range(0xa_0000, MIB), RegionKind::LegacyRam),
            (range(MIB, LOW_END), RegionKind::Ram),
            (range(HIGH, HIGH_END), RegionKind::Ram),
            (range(WINDOWS[0].0, WINDOWS[0].1 + 1), RegionKind::PciWindow),
            (range(WINDOWS[1].0, WINDOWS[1].1 + 1), RegionKind::PciWindow),
            (range(0xe000_0000, 0xf000_0000), RegionKind::PciConfig),
            (range(0xfec0_0000, 0xfec0_1000), RegionKind::IoApic),
            (range(0xfef1_0000, 0xfef1_1000), RegionKind::UefiVariables),
            (range(0xffc0_0000, 1 << 32), RegionKind::Firmware),
        ];
        let regions = regions.map(|(range, kind)| Region { range, kind });
        let map = AddressMap::new(regions).unwrap();
        let host = Host::open().unwrap();
        let vm = VmBuilder::with_firmware(
            &host,
            &map,
            Topology::one_package(1),
            RamAllocation::default(),
            &|| false,
            &vec![0xf1; 4 << 20],
            None,
        );
        let vm = vm.unwrap().build();
        let asked: Arc<Mutex<Vec<_>>> = Arc::default();
        let log = Arc::clone(&asked);
        let (ours, theirs) = pair();
        let mut usual = Usual::default();
        let service = Service::start(theirs, false, move |request, _| {
            let reply = match request {
                Request::Guest(request) => {
                    lock(&log).push(Asked::Guest(request.bytes().into()));
                    Reply::Guest(answer(request.bytes()))
                }
                Request::Phase(phase) => {
                    lock(&log).push(Asked::Phase(match phase {
                        Phase::Start => 0,
                        Phase::EndOfDxe => 1,
                        Phase::ReadyToBoot => 2,
                        Phase::Runtime => 3,
                    }));
                    usual.answer(&Request::Phase(*phase))
                }
                other => usual.answer(other),
            };
            vec![Step::Reply(reply)]
        });
        // The host can be busy.
        let timeouts = Timeouts {
            checking: super::CASE_TIMEOUT,
            saving: super::CASE_TIMEOUT,
            ..Timeouts::USUAL
        };
        let variables = Variables::start(Client::new(ours, timeouts).unwrap()).unwrap();
        let generation = prepare(&variables);
        let activated = variables.call(Request::Activate(generation), None, || false);
        assert!(matches!(activated, Ok(Reply::Activated { .. })));
        // No part of this looks like a part of `UNTOUCHED`, if a transfer takes it for a request.
        let content = |len: usize| (0..len).map(|i| (i % 211) as u8 + 0x20).collect();
        Self {
            memory: vm.ram(),
            vm,
            map,
            variables,
            asked,
            files: vec![
                ("etc/large", content(0x1_2345)),
                (LOADER, content(128)),
                ("empty", Vec::new()),
                ("etc/e820", content(40)),
            ],
            _service: service.into(),
        }
    }

    /// The RAM as the host sees it. The VMM does not use it while the test reads it.
    fn ram(&self) -> [(u64, &[u8]); 2] {
        let mut ranges: Vec<_> = self.memory.host_addresses().collect();
        ranges.sort_by_key(|(range, _)| range.start());
        let whole = |start: u64, end: u64| {
            let host = |address: u64| {
                let found = ranges.iter().find(|(r, _)| r.contains(address, 1));
                let (range, host) = found.unwrap();
                host + (address - range.start())
            };
            let first = host(start);
            // They follow each other in the host too.
            assert_eq!(host(end - 1) - first, end - 1 - start);
            // SAFETY: this is the mapping of the RAM, which `self` keeps. No vCPU and no thread of the
            // VMM uses it while the result exists, because each thread has its own VM.
            let bytes =
                unsafe { std::slice::from_raw_parts(first as *const u8, (end - start) as usize) };
            (start, bytes)
        };
        [whole(0, LOW_END), whole(HIGH, HIGH_END)]
    }
}

/// A VM as far as an access can reach it.
struct Machine<'a> {
    shared: &'a Shared,
    bus: DeviceBus,
    handle: ControlHandle,
    control: Option<JoinHandle<ControlEnd>>,
    events: Arc<Mutex<Vec<Event>>>,
    functions: BTreeMap<Place, Arc<TestFunction>>,
    output: Output,
    serial: Arc<Serial<Output>>,
    clock: Arc<Rtc>,
    power: Arc<PowerManagement>,
    hotplug: Arc<HotplugRegisters>,
    fw_cfg: Arc<FwCfg>,
    variables: Arc<VariableDevice>,
    last_timer: Mutex<Option<(u32, Instant)>>,
}

impl<'a> Machine<'a> {
    /// A new VM and what a guest must find in it.
    fn new(shared: &'a Shared) -> (Self, Model) {
        let reset = shared.variables.call(Request::Reset, None, || false);
        assert!(matches!(reset, Ok(Reply::Reset)), "{reset:?}");
        lock(&shared.asked).clear();
        for (start, size) in shared.ram().map(|(start, bytes)| (start, bytes.len())) {
            let mut bytes = vec![0; size];
            for (i, block) in bytes.chunks_mut(0x1_0000).enumerate() {
                block.fill(0x40 | i as u8 & 0x3f);
            }
            shared.memory.write(start, &bytes).unwrap();
        }
        let ram = shared.ram().map(|(start, bytes)| (start, bytes.to_vec()));

        let (bus, mut editor) = DeviceBus::new(shared.map.clone());
        let interrupts = shared.vm.interrupts();
        interrupts.attach(&mut editor).unwrap();
        let power = PowerManagement::attach(interrupts, &mut editor).unwrap();
        let clock = Rtc::attach(&mut editor, 0).unwrap();
        let output = Output::default();
        let serial = Arc::new(Serial::new(output.clone(), interrupts.line(4)));
        let device = Arc::<Serial<_>>::clone(&serial);
        editor.add_ports(COM1, PORTS, device).unwrap();

        let mut functions = BTreeMap::new();
        for (place, kind) in FUNCTIONS {
            if let Kind::Device(bars, vectors) = kind {
                let function = TestFunction::new(bars, vectors, place.1.is_some());
                functions.insert(place, Arc::new(function));
            }
        }
        let behind = |port: u8| {
            let functions = functions.range((port, Some(0))..=(port, Some(7)));
            functions.map(|(_, f)| Arc::clone(f) as _).collect()
        };
        let mut root = PciRoot::new();
        for (place, kind) in FUNCTIONS {
            let slot = place.0;
            match kind {
                Kind::HostBridge => {}
                Kind::Lpc => root.add_fixed(slot, Arc::new(lpc::bridge())).unwrap(),
                Kind::FixedPort => root.add_behind_port(slot, behind(slot)).unwrap(),
                Kind::HotplugPort => root.add_hotplug_port(slot, behind(slot)).unwrap(),
                Kind::Device(..) if place.1.is_none() => {
                    let function = Arc::clone(&functions[&place]);
                    root.add(slot, function).unwrap();
                }
                Kind::Device(..) => {}
            }
        }
        let list = root.list();
        let registers = FUNCTIONS.map(|(place, kind)| {
            let mut functions = list.functions();
            let found = functions.find(|(slot, _)| (slot.device(), slot.function()) == place);
            let is_conventional = match kind {
                Kind::HostBridge | Kind::Lpc => true,
                Kind::Device(..) => place.1.is_none(),
                _ => false,
            };
            let mut values = vec![0; if is_conventional { 256 } else { 4096 }];
            found.unwrap().1.config_read(0, &mut values);
            (place, kind, values)
        });
        drop(list);
        root.attach(&mut editor).unwrap();
        let hotplug = editor.pci.as_ref().unwrap().root().hotplug_registers();

        let mut items = Items::new();
        for (key, content) in ITEMS {
            items.add(key, content);
        }
        for (name, content) in &shared.files {
            items.add_file(name, content);
        }
        let memory = Arc::clone(&shared.memory);
        let fw_cfg = FwCfg::attach(&mut editor, Arc::clone(&memory), items).unwrap();
        let variables = shared.variables.clone();
        let variables = VariableDevice::attach(&mut editor, memory, variables).unwrap();

        let (handle, mut control) = Control::new(editor);
        let events: Arc<Mutex<Vec<_>>> = Arc::default();
        let log = Arc::clone(&events);
        control.on_event(move |event| lock(&log).push(event));
        let files: Vec<_> = shared.files.iter().map(|(n, c)| (*n, &**c)).collect();
        let model = Model::new(Ram(ram), WINDOWS, registers.into(), &ITEMS, &files, LOADER);
        let machine = Self {
            shared,
            bus,
            handle,
            control: Some(
                std::thread::Builder::new()
                    .name("control".into())
                    .spawn(move || control.run())
                    .unwrap(),
            ),
            events,
            functions,
            output,
            serial,
            clock,
            power,
            hotplug,
            fw_cfg,
            variables,
            last_timer: Mutex::new(None),
        };
        (machine, model)
    }

    /// Returns the change that the vCPU has to wait for.
    fn access(
        &self,
        space: Space,
        address: u64,
        data: &mut [u8],
        writes: bool,
    ) -> Option<ConfigChange> {
        match (space, writes) {
            (Space::Memory, false) => self.bus.mmio_read(address, data),
            (Space::Memory, true) => self.bus.mmio_write(address, data),
            (Space::Ports, false) => self.bus.port_read(address as u16, data),
            (Space::Ports, true) => self.bus.port_write(address as u16, data),
        }
    }

    /// What the vCPU does next. The VM goes on after what would end it.
    fn finish(&self, change: Option<ConfigChange>) {
        let Some(change) = change else {
            return;
        };
        match change {
            ConfigChange::Reset | ConfigChange::PowerOff => return,
            // Other firmware than the right one ends the VM.
            ConfigChange::CheckBars if !self.variables.was_used() => return,
            _ => {}
        }
        assert_eq!(self.handle.request(change), Outcome::Done, "{change:?}");
    }

    /// The timer never goes back, and it is as fast as it should be.
    fn check_timer(&self, data: [u8; 4], start: Instant) {
        let value = u32::from_le_bytes(data);
        let before = lock(&self.last_timer).replace((value, start));
        if let Some((before, time)) = before {
            // A little more, because the two clocks of the host are not exactly as fast.
            let most = time.elapsed().as_micros() * 3_600_000 / 1_000_000 + 100;
            let ticks = value.wrapping_sub(before);
            assert!(u128::from(ticks) < most, "{before:#x}, then {value:#x}");
        }
    }

    /// Whether the device that a guest can give back is still there.
    fn has_removable_device(&self) -> bool {
        let mut slots = [0; 4];
        self.access(Space::Ports, 0x648, &mut slots, false);
        u32::from_le_bytes(slots) & 1 << PORT != 0
    }

    /// Every device continues with the state that it has, as after a save.
    fn reload(&self) {
        let state = self.serial.state();
        self.serial.set_state(&state).unwrap();
        assert_eq!(self.serial.state(), state);
        let state = self.clock.state();
        self.clock.set_state(&state).unwrap();
        let state = self.fw_cfg.state();
        self.fw_cfg.set_state(&state).unwrap();
        assert_eq!(self.fw_cfg.state(), state);
        for port in [PORT, EMPTY_PORT] {
            let state = self.hotplug.port_state(port);
            self.hotplug.set_port_state(port, &state).unwrap();
            assert_eq!(self.hotplug.port_state(port), state);
        }
        let state = self.power.state();
        self.power.set_state(&state).unwrap();
        assert_eq!(self.power.state(), state);
        let state = self.variables.state().unwrap();
        self.variables.set_state(&state).unwrap();
        assert_eq!(self.variables.state(), Some(state));
    }
}

impl Drop for Machine<'_> {
    fn drop(&mut self) {
        // The control thread ends, and the VM with it.
        let end = self.handle.request(ConfigChange::Reset);
        assert_eq!(end, Outcome::Terminated);
        let control = self.control.take().unwrap();
        assert_eq!(control.join().unwrap(), ControlEnd::ResetRequested);
    }
}

/// Something that no vCPU does.
#[derive(Debug, Clone, Copy)]
enum HostAction {
    PowerButton { only_if_enabled: bool },
    GenerationId,
    Ask { slot: u8, for_device: bool },
    Interrupt(Place, u16),
    Reload,
}

/// Who gets the accesses.
trait Target {
    fn read(&mut self, space: Space, address: u64, len: usize) -> Vec<u8>;
    fn write(&mut self, space: Space, address: u64, data: &[u8]);
    /// Writes to the RAM.
    fn ram(&mut self, address: u64, data: &[u8]);
    fn host(&mut self, action: HostAction);
    /// A BAR that responds, if somebody knows that, or the one with the vectors of a function.
    fn bar(&self, _: &mut Random, _vectors_of: Option<Place>) -> Option<(Space, u64, u64)> {
        None
    }
}

/// Compares everything with the model.
struct Checked<'a> {
    machine: &'a Machine<'a>,
    model: Model,
    case: &'a Case,
    paths: &'a Paths,
}

impl Checked<'_> {
    fn count(&self, space: Space, address: u64, len: usize) {
        let paths = self.paths;
        match self.model.device(space, address, len) {
            None => paths.count("accesses without a device"),
            Some((Device::Bar(bar), _)) if bar.space == Space::Ports => {
                paths.count("accesses to a BAR for ports");
            }
            Some((Device::Bar(bar), _)) => {
                paths.count("accesses to a BAR");
                if self.model.pci.is_behind_port(&bar) {
                    paths.count("accesses to a BAR behind a port");
                }
            }
            Some(_) => paths.count("accesses to a register"),
        }
        let ends_here = self.model.device(space, address, len).is_none()
            && self.model.device(space, address, 1).is_some();
        if ends_here {
            paths.count("accesses to the end of a device and more");
        }
    }

    /// What the host and the other devices see after something has happened.
    fn check(&mut self, what: &str) {
        for (place, function) in &self.machine.functions {
            let sent = std::mem::take(&mut *lock(&function.sent));
            if !self.model.exists(*place) {
                assert!(
                    sent.is_empty(),
                    "{what}: a device that is gone sends {sent:x?}"
                );
                continue;
            }
            let expected = self.model.messages(*place);
            assert_eq!(sent, expected, "{what}: the messages of {place:?}");
            self.paths.add("messages", sent.len() as u64);
        }
        assert!(
            *lock(&self.machine.output.0) == self.model.output(),
            "{what}: the output of the serial port"
        );
        let (asked, was_used) = self.model.asked();
        assert!(
            *lock(&self.machine.shared.asked) == asked,
            "{what}: what the process with the variables gets"
        );
        assert_eq!(self.machine.variables.was_used(), was_used, "{what}");
    }

    /// The whole RAM.
    fn check_ram(&self, what: &str) {
        for ((start, bytes), (_, expected)) in
            self.machine.shared.ram().iter().zip(&self.model.ram.0)
        {
            if *bytes != *expected {
                let first = bytes.iter().zip(expected).position(|(a, b)| a != b);
                let address = start + first.unwrap() as u64;
                panic!("{what}: the RAM at {address:#x} is not as expected");
            }
        }
    }

    /// Everything that the guest can read, without the registers that a read changes.
    fn check_all(&mut self) {
        let registers: Vec<_> = self
            .model
            .registers()
            .map(|(p, v)| (p, v.to_vec()))
            .collect();
        for (place, expected) in registers {
            if let Some(function) = self.machine.functions.get(&place) {
                let mut values = vec![0; expected.len()];
                function.config_read(0, &mut values);
                assert!(values == expected, "the registers of {place:?}");
            }
        }
        self.check_ram("the end");
        let output = self.model.output().len() as u64;
        self.paths.add("bytes on the serial port", output);
    }
}

impl Target for Checked<'_> {
    fn bar(&self, random: &mut Random, vectors_of: Option<Place>) -> Option<(Space, u64, u64)> {
        let mut bars = self.model.pci.visible.clone();
        if let Some(place) = vectors_of {
            bars.retain(|bar| self.model.pci.has_vectors_of(bar, place));
        }
        let bar = (!bars.is_empty()).then(|| random.pick(&bars))?;
        Some((bar.space, bar.start, bar.size))
    }

    fn read(&mut self, space: Space, address: u64, len: usize) -> Vec<u8> {
        self.count(space, address, len);
        let mut data = vec![0xff; len];
        let start = Instant::now();
        let change = self.machine.access(space, address, &mut data, false);
        let what = format!("a read of {len} bytes at {space:?} {address:#x}");
        self.case.note(|| format!("{what}: {data:02x?}"));
        assert_eq!(change, None, "{what}");
        let known = self.model.read(space, address, &data);
        for (i, (byte, (value, bits))) in data.iter().zip(&known).enumerate() {
            assert!(
                byte & bits == value & bits,
                "{what}: byte {i} is {byte:#x} instead of {value:#x}"
            );
        }
        if let Some((Device::Timer, 0)) = self.model.device(space, address, len)
            && let Ok(data) = data[..].try_into()
        {
            self.machine.check_timer(data, start);
        }
        if let Some((Device::Clock, 1)) = self.model.device(space, address, len)
            && known[0].1 == 0xff
        {
            self.paths.add(
                "values of a stopped clock",
                u64::from(self.model.reads_time()),
            );
        }
        self.check(&what);
        data
    }

    fn write(&mut self, space: Space, address: u64, data: &[u8]) {
        let len = data.len();
        self.count(space, address, len);
        let what = format!("a write of {data:02x?} at {space:?} {address:#x}");
        self.case.note(|| what.clone());
        let device = self.model.device(space, address, len);
        let visible = self.model.pci.visible.clone();
        let had_mmconfig = self.model.pci.has_mmconfig();
        let change = self
            .machine
            .access(space, address, &mut data.to_vec(), true);
        let expected = self.model.write(space, address, data);
        let paths = self.paths;
        match (&expected, change) {
            (Change::Nothing, None) => {}
            (Change::Pci, None | Some(ConfigChange::UpdatePci(_))) => {}
            (Change::Exactly(expected), Some(change)) if *expected == change => match change {
                ConfigChange::Reset | ConfigChange::PowerOff => paths.count("resets and ends"),
                ConfigChange::IgnoredSleep(_) => paths.count("sleep types that do not exist"),
                ConfigChange::CheckBars => paths.count("selections of the loader"),
                _ => {}
            },
            (Change::Eject(expected), Some(ConfigChange::Eject { slots, .. }))
                if *expected == slots => {}
            (expected, change) => panic!("{what}: {change:?} instead of {expected:?}"),
        }
        self.machine.finish(change);
        if let Change::Eject(slots) = expected {
            self.model.remove(slots);
            paths.count("devices that were given back");
        }
        match self.model.transfer {
            Some(true) => paths.count("transfers of the firmware configuration"),
            Some(false) => paths.count("transfers that are refused"),
            None => {}
        }
        if self.model.pci.visible != visible {
            paths.count("changes of the BARs that respond");
            paths.add("BARs that do not respond", self.model.pci.hidden as u64);
        }
        if self.model.pci.has_mmconfig() != had_mmconfig {
            paths.count("changes of the place of the registers");
        }
        if let (Some((Device::Variables, 2)), [2, 0]) = (device, data) {
            match change {
                Some(_) if matches!(self.model.asked().0.last(), Some(Asked::Phase(_))) => {
                    paths.count("phases");
                }
                Some(_) => paths.count("requests of the firmware for variables"),
                None => paths.count("requests with a mistake"),
            }
            self.check_ram(&what);
        } else if self.model.transfer.is_some() {
            self.check_ram(&what);
        }
        self.check(&what);
    }

    fn ram(&mut self, address: u64, data: &[u8]) {
        self.case
            .note(|| format!("RAM at {address:#x}: {:02x?}", &data[..data.len().min(48)]));
        self.machine.shared.memory.guest_write(address, data);
        self.model.ram.write(address, data);
    }

    fn host(&mut self, action: HostAction) {
        let what = format!("{action:?}");
        self.case.note(|| what.clone());
        match action {
            HostAction::PowerButton { only_if_enabled } => {
                let expected = self.model.press_power_button(only_if_enabled);
                if only_if_enabled {
                    let result = self.machine.power.press_enabled_power_button();
                    assert_eq!(result, expected, "{what}");
                } else {
                    self.machine.power.press_power_button();
                }
            }
            HostAction::GenerationId => {
                self.model.change_generation_id();
                self.machine.power.raise(GeneralEvent::GenerationId);
            }
            HostAction::Ask { slot, for_device } => {
                let expected = self.model.ask(slot, for_device);
                assert_eq!(ask(self.machine, slot, for_device), expected, "{what}");
                let count = u64::from(expected && for_device);
                self.paths.add("requests to give a device back", count);
            }
            HostAction::Interrupt(place, vector) => {
                if !self.model.exists(place) {
                    return;
                }
                let expected = self.model.interrupt(place, vector);
                let msix = self.machine.functions[&place].msix.as_ref().unwrap();
                assert_eq!(msix.request(vector), expected, "{what}");
                let waits = self.model.pci.waiting(place);
                self.paths
                    .add("interrupts that wait", u64::from(waits != 0));
            }
            HostAction::Reload => {
                self.machine.reload();
                self.paths.count("states that were saved");
            }
        }
        self.check(&what);
    }
}

fn ask(machine: &Machine, slot: u8, for_device: bool) -> bool {
    match for_device {
        true => machine.hotplug.ask_for_device(slot),
        false => machine.hotplug.ask_to_look(slot),
    }
}

/// Only does everything.
struct Plain<'a> {
    machine: &'a Machine<'a>,
    case: &'a Case,
}

impl Target for Plain<'_> {
    fn read(&mut self, space: Space, address: u64, len: usize) -> Vec<u8> {
        let mut data = vec![0xff; len];
        let change = self.machine.access(space, address, &mut data, false);
        assert_eq!(change, None, "a read of {len} bytes at {address:#x}");
        data
    }

    fn write(&mut self, space: Space, address: u64, data: &[u8]) {
        self.case
            .note(|| format!("a write of {data:02x?} at {space:?} {address:#x}"));
        let change = self
            .machine
            .access(space, address, &mut data.to_vec(), true);
        self.machine.finish(change);
    }

    fn ram(&mut self, address: u64, data: &[u8]) {
        self.machine.shared.memory.guest_write(address, data);
    }

    fn host(&mut self, action: HostAction) {
        self.case.note(|| format!("{action:?}"));
        match action {
            HostAction::PowerButton { only_if_enabled } => match only_if_enabled {
                true => drop(self.machine.power.press_enabled_power_button()),
                false => self.machine.power.press_power_button(),
            },
            HostAction::GenerationId => self.machine.power.raise(GeneralEvent::GenerationId),
            HostAction::Ask { slot, for_device } => drop(ask(self.machine, slot, for_device)),
            HostAction::Interrupt(place, vector) => {
                let msix = self.machine.functions[&place].msix.as_ref().unwrap();
                let _ = msix.request(vector);
            }
            // The vCPUs would have to stop.
            HostAction::Reload => {}
        }
    }
}

/// A guest that knows the devices and makes mistakes.
struct Driver {
    /// The numbers of the buses behind the ports, if the guest has not changed its mind since.
    buses: [(u8, u8); 3],
    /// Where the BARs could be.
    bars: Vec<(Space, u64, u64)>,
    /// Where this vCPU writes its requests.
    requests: u64,
    /// Whether another vCPU uses the same devices. Then no combination of half an address of each leads
    /// to [`UNTOUCHED`].
    is_one_of_two: bool,
}

const LENGTHS: [usize; 12] = [1, 2, 4, 1, 2, 4, 8, 3, 5, 6, 7, 4];

impl Driver {
    fn new(requests: u64, is_one_of_two: bool) -> Self {
        Self {
            buses: [(FIXED_PORT, 1), (PORT, 2), (EMPTY_PORT, 3)],
            bars: Vec::new(),
            requests,
            is_one_of_two,
        }
    }

    /// As firmware does it: numbers for the buses, and addresses for everything.
    fn start(&mut self, target: &mut impl Target, random: &mut Random) {
        let write = |target: &mut dyn FnMut(u64, &[u8]), slot: u8, register: u64, value: u32| {
            target(u64::from(slot) << 15 | register, &value.to_le_bytes());
        };
        let mut by_port = |offset: u64, data: &[u8]| {
            let address = 1 << 31 | (offset >> 12 << 8) as u32 | offset as u32 & 0xfc;
            target.write(Space::Ports, 0xcf8, &address.to_le_bytes());
            target.write(Space::Ports, 0xcfc, data);
        };
        for (i, (slot, bus)) in (0..).zip(self.buses) {
            write(
                &mut by_port,
                slot,
                0x18,
                u32::from(bus) << 8 | u32::from(bus) << 16,
            );
            let base = 0xd000 + i * 0x20;
            write(&mut by_port, slot, 0x20, (base + 0x10) << 16 | base);
            write(
                &mut by_port,
                slot,
                0x24,
                ((i * 0x20 + 0x10) << 16) | (i * 0x20),
            );
            write(&mut by_port, slot, 0x28, 0x9);
            write(&mut by_port, slot, 0x2c, 0x9);
            write(&mut by_port, slot, 0x04, 0x6);
        }
        write(&mut by_port, 0, 0x60, 0xe000_0001);
        write(&mut by_port, 0, 0x64, 0);
        for (place, bars) in devices() {
            for bar in bars {
                self.place_bar(target, random, place, *bar);
            }
        }
    }

    fn step(&mut self, target: &mut impl Target, random: &mut Random) {
        match random.within(0..100) {
            0..12 => self.access_anything(target, random),
            12..27 => self.use_registers(target, random),
            27..36 => {
                let (place, bars) = random.pick(&devices().collect::<Vec<_>>());
                let bar = random.pick(bars);
                self.place_bar(target, random, place, bar);
            }
            36..50 => self.access_bar(target, random),
            50..54 => self.change_port(target, random),
            54..64 => self.use_msix(target, random),
            64..72 => self.use_fw_cfg(target, random),
            72..79 => self.use_serial(target, random),
            79..83 => use_clock(target, random),
            83..89 => use_power(target, random),
            89..91 => use_hotplug(target, random),
            91..96 => self.use_variables(target, random),
            _ => self.ask_host(target, random),
        }
    }

    fn access(&self, target: &mut impl Target, random: &mut Random, space: Space, address: u64) {
        let len = random.pick(&LENGTHS);
        // An access of a CPU does not go around the end of the addresses.
        let last = match space {
            Space::Memory => u64::MAX,
            Space::Ports => 0xffff,
        };
        let address = address.min(last - 8);
        if random.one_in(2) {
            target.read(space, address, len);
            return;
        }
        let data = value(random).to_le_bytes();
        // In the test with two vCPUs, this must not begin a transfer to any address.
        let starts_transfer = match space {
            Space::Ports => {
                (0x514..0x51c).contains(&address) || address > 0x514 - 8 && address < 0x51c
            }
            Space::Memory => (0xfef0_fff0..0xfef1_0020).contains(&address),
        };
        if !(self.is_one_of_two && starts_transfer) {
            target.write(space, address, &data[..len]);
        }
    }

    /// Near the beginning or the end of something.
    fn access_anything(&self, target: &mut impl Target, random: &mut Random) {
        let (space, start, size) = match random.within(0..8) {
            0 => {
                let address = random.pick(&[
                    0,
                    0xfee0_0000,
                    0xfef0_0000,
                    0xffc0_0000,
                    0xffff_fff8,
                    WINDOWS[0].0,
                    WINDOWS[0].1,
                    WINDOWS[1].0,
                    WINDOWS[1].1,
                    u64::MAX,
                    1 << 46,
                ]);
                (Space::Memory, address, 0x10)
            }
            1 => (
                Space::Ports,
                random.pick(&[0, 0x80, 0xffff, 0x1000, 0x61, 0x92]),
                1,
            ),
            _ => {
                let (_, space, start, size) = random.pick(&FIXED);
                (space, start, size)
            }
        };
        let offset = match random.within(0..4) {
            0 => size.saturating_sub(random.within(0..9)),
            1 => random.within(0..size.min(0x40)),
            2 => random.within(0..size),
            _ => 0,
        };
        let address = (start.saturating_add(offset)).saturating_sub(random.pick(&[0, 0, 0, 1, 3]));
        self.access(target, random, space, address);
    }

    /// The place of a function in the configuration space of all buses.
    fn place(&self, (slot, number): Place) -> u64 {
        match number {
            None => u64::from(slot) << 15,
            Some(number) => {
                let bus = self.buses.iter().find(|(port, _)| *port == slot);
                u64::from(bus.unwrap().1) << 20 | u64::from(number) << 12
            }
        }
    }

    fn config(
        &self,
        target: &mut impl Target,
        random: &mut Random,
        place: u64,
        data: Option<&[u8]>,
        len: usize,
    ) -> Vec<u8> {
        let (space, address) = if place & 0xf00 == 0 && random.one_in(2) {
            let mut address = 1 << 31 | (place >> 12 << 8) as u32 | place as u32 & 0xfc;
            if random.one_in(40) {
                // A bit that is reserved, or the one that is necessary.
                address ^= 1 << random.within(24..32);
            }
            target.write(Space::Ports, 0xcf8, &address.to_le_bytes());
            (Space::Ports, 0xcfc | place & 3)
        } else {
            (Space::Memory, 0xe000_0000 | place)
        };
        match data {
            None => target.read(space, address, len),
            Some(data) => {
                target.write(space, address, data);
                Vec::new()
            }
        }
    }

    /// Tells a port for devices that come and go that the guest knows about the change.
    fn acknowledge(&self, target: &mut impl Target, random: &mut Random) {
        let port = self.place((random.pick(&[PORT, EMPTY_PORT]), None));
        let mut at = |register: u64, len: usize, data: Option<&[u8]>| {
            self.config(target, random, port | register, data, len)
        };
        let mut next = at(0x34, 1, None)[0] & 0xfc;
        for _ in 0..8 {
            if !(0x40..=0xe0).contains(&next) {
                return;
            }
            let id = at(next.into(), 1, None)[0];
            if id == 0x10 {
                break;
            }
            next = at(u64::from(next) + 1, 1, None)[0] & 0xfc;
        }
        let status = u64::from(next) + 0x1a;
        at(status, 2, None);
        at(status, 2, Some(&[0x08, 0x01]));
        at(status, 2, None);
    }

    fn use_registers(&mut self, target: &mut impl Target, random: &mut Random) {
        if random.one_in(40) {
            self.acknowledge(target, random);
            return;
        }
        let (place, _) = random.pick(&FUNCTIONS);
        let mut place = self.place(place);
        if random.one_in(20) {
            // Another function, device or bus.
            place ^= 1 << random.within(12..28);
        }
        let register = match random.within(0..8) {
            0 => random.within(0..0x1000),
            1 | 2 => random.within(0..0x40),
            3 | 4 => random.within(0x40..0x100),
            5 => 0x04,
            _ => random.within(0x10..0x28) & !3,
        };
        let len = random.pick(&LENGTHS);
        let register = match random.one_in(8) {
            true => register,
            false => register & !(len.next_power_of_two() as u64 - 1).min(3),
        };
        if random.one_in(3) {
            self.config(target, random, place | register, None, len);
        } else {
            let data = value(random).to_le_bytes();
            self.config(target, random, place | register, Some(&data[..len]), len);
        }
        if random.one_in(40) {
            let value = random.pick(&[0xe000_0000u32, 0xe000_0003, 0xd000_0001, 0xe000_0001]);
            self.config(target, random, 0x60, Some(&value.to_le_bytes()), 4);
        } else if random.one_in(10) {
            self.config(target, random, 0x60, Some(&0xe000_0001u32.to_le_bytes()), 4);
            self.config(target, random, 0x64, Some(&[0; 4]), 4);
        }
    }

    /// Gives a BAR an address, which is right most of the time, and lets it respond.
    fn place_bar(
        &mut self,
        target: &mut impl Target,
        random: &mut Random,
        place: Place,
        (index, kind, size): BarPlan,
    ) {
        let number = random.within(0..8) * size.max(0x4000);
        let port = self
            .buses
            .iter()
            .position(|(slot, _)| *slot == place.0)
            .unwrap_or(0) as u64;
        // A port has a window of 1 MiB with others around it.
        let inside = |start: u64, step: u64| match place.1 {
            Some(_) => start + 0x1000_0000 + port * 0x20_0000 + number,
            None => start + step * random_step(number, size) + number % step,
        };
        let address = match (kind, random.within(0..10)) {
            (_, 0) => random.pick(&[
                0,
                u64::MAX,
                0xe000_0000,
                0xfee0_0000,
                0xffc0_0000,
                1 << 40,
                1 << 63,
                MIB,
            ]),
            (BarType::Ports, 1) => {
                random.pick(&[0x1000, 0xff00, 0xfff0, 0xcf0, 0x3f0, 0x600, 0x1_0000])
            }
            (BarType::Ports, _) => 0x2000 + random.within(0..3) * 0x40,
            (_, 1) => WINDOWS[0].1 + 1 - size * random.within(0..2),
            (_, 2) => WINDOWS[1].1 + 1 - size * random.within(0..2),
            (BarType::Memory64, 3..8) => inside(
                0x8_0000_0000 + if place.1.is_some() { 0xf000_0000 } else { 0 },
                size,
            ),
            _ => inside(0xc000_0000, size),
        };
        let space = match kind {
            BarType::Ports => Space::Ports,
            _ => Space::Memory,
        };
        if self.bars.len() == 24 {
            self.bars.remove(0);
        }
        self.bars.push((space, address, size));
        let config = self.place(place);
        let command = match random.within(0..10) {
            0 => random.within(0..8) as u32,
            1 => 0x3,
            _ => 0x7,
        };
        if random.one_in(3) {
            self.config(
                target,
                random,
                config | 0x04,
                Some(&command.to_le_bytes()),
                4,
            );
        }
        let register = config | (0x10 + u64::from(index) * 4);
        let bytes = address.to_le_bytes();
        if kind == BarType::Memory64 {
            let first = random.pick(&[0, 4]);
            for half in [first, 4 - first] {
                let data = &bytes[half..][..4];
                self.config(target, random, register + half as u64, Some(data), 4);
            }
        } else {
            self.config(target, random, register, Some(&bytes[..4]), 4);
        }
        self.config(
            target,
            random,
            config | 0x04,
            Some(&command.to_le_bytes()),
            4,
        );
    }

    fn access_bar(&mut self, target: &mut impl Target, random: &mut Random) {
        // Most of those that the guest has set do not respond, because another one does.
        let found = match random.one_in(4) {
            true => None,
            false => target.bar(random, None),
        };
        let (space, start, size) = found.unwrap_or_else(|| random.pick(&self.bars));
        let offset = match random.within(0..6) {
            0 => size - random.within(1..9).min(size),
            1 | 2 => random.within(0..size),
            3 => TABLE + random.within(0..0x60),
            4 => PENDING + random.within(0..0x10),
            _ => random.within(0..size) & !7,
        };
        self.access(target, random, space, start.saturating_add(offset));
    }

    /// The registers of a port that decide what it passes on.
    fn change_port(&mut self, target: &mut impl Target, random: &mut Random) {
        let index = random.within(0..3) as usize;
        let (slot, bus) = self.buses[index];
        let config = self.place((slot, None));
        match random.within(0..5) {
            0 => {
                let new = random.pick(&[0, 1, 2, 3, 0xff, bus]);
                let last = random.pick(&[new, new, 0xff, 0]);
                self.buses[index].1 = new;
                self.config(target, random, config | 0x18, Some(&[0, new, last, 0]), 4);
                if random.one_in(2) {
                    self.buses[index].1 = index as u8 + 1;
                    let bus = index as u8 + 1;
                    self.config(target, random, config | 0x18, Some(&[0, bus, bus, 0]), 4);
                }
            }
            1 | 2 => {
                let base = random.pick(&[0xd000u32, 0xd020, 0xd040, 0xc000, 0xfff0, 0]);
                let limit = base + random.pick(&[0x10, 0, 0x1f, 0x3f]);
                let value = limit << 16 | base;
                let register = random.pick(&[0x20, 0x24]);
                self.config(
                    target,
                    random,
                    config | register,
                    Some(&value.to_le_bytes()),
                    4,
                );
            }
            3 => {
                let value = random.pick(&[0u32, 0x8, 0x9, 0xffff_ffff]);
                let register = random.pick(&[0x28, 0x2c]);
                self.config(
                    target,
                    random,
                    config | register,
                    Some(&value.to_le_bytes()),
                    4,
                );
            }
            _ => {
                let value = random.pick(&[0u16, 2, 4, 6, 6, 6, 0xffff]);
                self.config(target, random, config | 0x04, Some(&value.to_le_bytes()), 2);
            }
        }
        if random.one_in(2) {
            // As at the start.
            let i = index as u32;
            let registers = [
                (0x20, ((0xd010 + i * 0x20) << 16) | (0xd000 + i * 0x20)),
                (0x24, ((i * 0x20 + 0x10) << 16) | (i * 0x20)),
                (0x28, 0x9),
                (0x2c, 0x9),
                (0x04, 0x6),
            ];
            for (register, value) in registers {
                self.config(
                    target,
                    random,
                    config | register,
                    Some(&value.to_le_bytes()),
                    4,
                );
            }
        }
    }

    fn use_msix(&mut self, target: &mut impl Target, random: &mut Random) {
        let places = [(3, None), (FIXED_PORT, Some(0)), (PORT, Some(0))];
        let place = random.pick(&places);
        let config = self.place(place);
        match random.within(0..7) {
            6 => {
                // All that a message needs, except for the vector.
                for bus_master in [self.place((place.0, None)), config] {
                    self.config(target, random, bus_master | 0x04, Some(&[0x07, 0]), 2);
                }
                self.config(target, random, config | 0x42, Some(&[0, 0x80]), 2);
                let vector = random.within(0..5) as u16;
                if let Some((space, start, _)) = target.bar(random, Some(place)) {
                    let control = start + TABLE + u64::from(vector) * 16 + 12;
                    target.write(space, control, &[0; 4]);
                }
                target.host(HostAction::Interrupt(place, vector));
            }
            0 => {
                // The capability is the first one.
                let control = random.pick(&[0x8000u16, 0x8000, 0x8000, 0xc000, 0x4000, 0, 0xffff]);
                let bytes = control.to_le_bytes();
                match random.one_in(2) {
                    true => self.config(target, random, config | 0x42, Some(&bytes), 2),
                    false => self.config(target, random, config | 0x43, Some(&bytes[1..]), 1),
                };
            }
            1 | 2 => {
                let found = target.bar(random, Some(place));
                // Or where it should be.
                let is_32 = place.1.is_none();
                let low = self.config(target, random, config | 0x10, None, 4);
                let high = match is_32 {
                    true => vec![0; 4],
                    false => self.config(target, random, config | 0x14, None, 4),
                };
                let address: Vec<u8> = [low, high].concat();
                let address = u64::from_le_bytes(address.try_into().unwrap()) & !0xf;
                let start = found.map_or(address, |(_, start, _)| start);
                let vector = random.within(0..6);
                let (register, len) =
                    random.pick(&[(0, 8), (0, 4), (4, 4), (8, 4), (8, 8), (12, 4), (12, 4)]);
                let data = match register {
                    0 => 0xfee0_0000 | random.within(0..16) << 12,
                    4 => random.pick(&[0, 1]),
                    8 => random.within(0..256) | random.pick(&[0, 0, 1 << 32]),
                    _ => random.pick(&[0, 0, 0, 1, 0xffff_fffe]),
                };
                let address = start.saturating_add(TABLE + vector * 16 + register);
                target.write(
                    Space::Memory,
                    address.min(u64::MAX - 8),
                    &data.to_le_bytes()[..len],
                );
                if random.one_in(4) {
                    let address = start.saturating_add(PENDING);
                    target.read(
                        Space::Memory,
                        address.min(u64::MAX - 8),
                        random.pick(&[4, 8]),
                    );
                }
            }
            _ => {
                let vector = random.pick(&[0, 1, 2, 3, 4, 5, 64, 69, 70, 0xffff]);
                target.host(HostAction::Interrupt(place, vector));
            }
        }
    }

    /// A target for a transfer.
    fn target(&self, random: &mut Random) -> u64 {
        if self.is_one_of_two {
            // The third byte of each address is below 0x07 or from 0x20 on.
            return match random.within(0..3) {
                0 => random.within(0..0x6_0000),
                1 => 0x20_0000 + random.within(0..0xe_0000),
                _ => HIGH + random.within(0..0x6_0000),
            };
        }
        match random.within(0..8) {
            0 => random
                .pick(&[
                    LOW_END,
                    HIGH_END,
                    HIGH,
                    0xa_0000,
                    1 << 40,
                    u64::MAX,
                    0xffc0_0000,
                    0xc000_0000,
                ])
                .wrapping_sub(random.within(0..0x40)),
            1 => self.requests + random.within(0..0x30),
            2 => HIGH + random.within(0..HIGH_END - HIGH),
            _ => random.within(0..LOW_END),
        }
    }

    fn use_fw_cfg(&mut self, target: &mut impl Target, random: &mut Random) {
        let key = match random.within(0..6) {
            0 => random.next() as u16,
            1 => random.pick(&[0x4021, 0x8001, 0x4019, 0x24, 0x3fff, 0xffff]),
            _ => random.pick(&[0, 1, 0x05, 0x19, 0x20, 0x20, 0x22, 0x23, 0x21]),
        };
        match random.within(0..4) {
            0 => {
                target.write(Space::Ports, 0x510, &key.to_le_bytes());
                for _ in 0..random.within(0..6) {
                    target.read(Space::Ports, 0x511, 1);
                }
                return;
            }
            1 => {
                target.read(Space::Ports, 0x511, 1);
                return;
            }
            _ => {}
        }
        let mut control = match random.within(0..12) {
            0 => random.next() as u32,
            1 => 16,
            2 | 3 => 4,
            _ => 2,
        };
        if random.one_in(2) {
            control = control & 0xffff | u32::from(key) << 16 | 8;
        }
        let len = match random.within(0..8) {
            0 => random.pick(&[0, 1 << 20, (1 << 20) + 1, u32::MAX, 0x8000_0000]),
            1 | 2 => random.within(0..0x1_4000) as u32,
            _ => random.within(0..0x90) as u32,
        };
        let len = match self.is_one_of_two && len == 1 << 20 {
            true => 0x1_0000,
            false => len,
        };
        let place = match random.within(0..30) {
            0 if !self.is_one_of_two => {
                random.pick(&[LOW_END, HIGH_END, 0xffff_ffff, 1 << 63]) - random.within(1..20)
            }
            _ => self.requests + random.within(0..4) * 0x18,
        };
        let request = [
            &control.to_be_bytes()[..],
            &len.to_be_bytes(),
            &self.target(random).to_be_bytes(),
        ];
        let is_ram = place < LOW_END - 16 || (HIGH..HIGH_END - 16).contains(&place);
        if is_ram {
            target.ram(place, &request.concat());
        }
        if place >= HIGH || random.one_in(4) {
            let high = (place >> 32) as u32;
            target.write(Space::Ports, 0x514, &high.to_be_bytes());
        }
        target.write(Space::Ports, 0x518, &(place as u32).to_be_bytes());
    }

    fn use_serial(&mut self, target: &mut impl Target, random: &mut Random) {
        let write = |target: &mut _, register: u64, value: u8| {
            Target::write(target, Space::Ports, 0x3f8 + register, &[value]);
        };
        match random.within(0..6) {
            0 => {
                // The transmitter goes to the receiver.
                write(target, 3, 0x03);
                write(target, 4, random.pick(&[0x10, 0x18, 0x1f]));
                write(target, 2, random.pick(&[0x01, 0x41, 0x81, 0xc7, 0]));
                write(target, 1, random.within(0..16) as u8);
                for _ in 0..random.within(0..20) {
                    write(target, 0, random.next() as u8);
                }
                for _ in 0..random.within(0..20) {
                    target.read(Space::Ports, 0x3f8 + random.pick(&[2, 5, 0, 0]), 1);
                }
            }
            1 => {
                write(target, 3, random.pick(&[0x03, 0x83]));
                write(target, 4, random.pick(&[0x0b, 0x03]));
                write(target, 0, random.next() as u8);
            }
            2 => write(target, 1, random.next() as u8),
            _ => {
                let register = random.within(0..8);
                self.access(target, random, Space::Ports, 0x3f8 + register);
            }
        }
    }

    fn use_variables(&mut self, target: &mut impl Target, random: &mut Random) {
        let group = random.pick(&[0, 0, 0, 0, 0, 1, 1, 2, 3, 4]);
        let mut guid = GROUPS[group];
        let body = random.pick(&[16, 20, 40, 60, 100, 1000, 1]);
        let mut request: Vec<u8> = (0..body).map(|_| random.next() as u8).collect();
        if group == 0 && body >= 16 {
            let function = match random.within(0..10) {
                0 => random.pick(&[5, 6]),
                1 => random.next(),
                _ => random.within(0..13),
            };
            request[..8].copy_from_slice(&function.to_le_bytes());
        }
        let mut len = body as u64;
        let mut size = 24 + body as u32;
        let mut address = self.requests + random.within(0..3) * 0x801;
        match random.within(0..14) {
            0 => len = random.pick(&[len + 1, u64::MAX, 15, 19, 0, 1 << 32, len - 1]),
            1 => size = random.pick(&[23, 24, 65536, 65537, u32::MAX, 0, size - 1]),
            2 => guid[random.within(0..16) as usize] ^= 1,
            3 if !self.is_one_of_two => {
                address = random.pick(&[LOW_END, HIGH_END]) - random.within(1..u64::from(size) + 1);
            }
            4 => address = random.pick(&[0xffc0_0000, u64::MAX - 10, 0xc000_0000, 1 << 40]),
            _ => {}
        }
        let request = [&guid[..], &len.to_le_bytes(), &request].concat();
        let end = address.saturating_add(request.len() as u64);
        if end <= LOW_END || address >= HIGH && end <= HIGH_END {
            target.ram(address, &request);
        }
        let mut write = |register: u64, data: &[u8]| {
            target.write(Space::Memory, 0xfef1_0000 + register, data);
        };
        write(0x04, &size.to_le_bytes());
        // The upper half stays what it was until it is written.
        let stays = random.one_in(20);
        if stays {
            write(0x0c, &[1, 0, 0, 0]);
        }
        write(0x08, &(address as u32).to_le_bytes());
        if !stays {
            write(0x0c, &((address >> 32) as u32).to_le_bytes());
        }
        write(0x02, &[random.pick(&[2, 2, 2, 2, 2, 2, 2, 1, 3, 4]), 0]);
        target.read(Space::Memory, 0xfef1_0002, 2);
    }

    fn ask_host(&self, target: &mut impl Target, random: &mut Random) {
        target.host(match random.within(0..6) {
            0 => HostAction::PowerButton {
                only_if_enabled: random.one_in(2),
            },
            1 => HostAction::GenerationId,
            2 | 3 => HostAction::Ask {
                slot: random.pick(&[PORT, PORT, EMPTY_PORT, FIXED_PORT]),
                for_device: random.one_in(2),
            },
            _ => HostAction::Reload,
        });
    }
}

fn devices() -> impl Iterator<Item = (Place, &'static [BarPlan])> {
    FUNCTIONS.iter().filter_map(|(place, kind)| match kind {
        Kind::Device(bars, _) => Some((*place, *bars)),
        _ => None,
    })
}

/// How many times its size a BAR is away from the start.
fn random_step(number: u64, size: u64) -> u64 {
    number / size
}

fn use_clock(target: &mut impl Target, random: &mut Random) {
    let index = match random.within(0..4) {
        0 => random.next() as u8,
        1 => random.pick(&[0x0a, 0x0b, 0x0c, 0x0d]),
        2 => random.pick(&[0, 2, 4, 6, 7, 8, 9, 0x32]),
        _ => 0x0b,
    };
    let data = match index & 0x7f {
        0x0a => random.pick(&[0x26, 0x66, 0x76, 0xff, 0]),
        0x0b => random.pick(&[0x02, 0x82, 0x86, 0x92, 0x12, 0xff, 0]),
        _ => random.next() as u8,
    };
    match random.within(0..3) {
        0 => target.write(Space::Ports, 0x70, &[index, data]),
        1 => {
            target.write(Space::Ports, 0x70, &[index]);
            target.write(Space::Ports, 0x71, &[data]);
        }
        _ => target.write(Space::Ports, 0x70, &[index]),
    }
    for _ in 0..random.within(0..3) {
        target.read(Space::Ports, 0x71, 1);
    }
}

fn use_power(target: &mut impl Target, random: &mut Random) {
    let (port, len) = random.pick(&[
        (0x600, 2),
        (0x602, 2),
        (0x604, 2),
        (0x600, 4),
        (0x605, 1),
        (0x620, 2),
        (0x622, 2),
        (0x620, 4),
        (0x602, 4),
        (0x608, 4),
        (0x608, 4),
        (0x60a, 2),
        (0x64, 1),
        (0xcf9, 1),
    ]);
    let data = match port {
        0x604 => random.pick(&[0x2000u32, 0x2001, 0x3400, 0x0001, 0x1c02, 0xffff]),
        0x64 => random.pick(&[0xfe, 0xfe, 0xff, 0xf0, 0xd1]),
        0xcf9 => random.pick(&[0x02, 0x06, 0x0e, 0x04, 0]),
        _ => random.pick(&[0xffff_ffff, 0x0100_0100, 0x0003_0000, 0x2, 0x520, 0]),
    };
    if random.one_in(3) {
        target.read(Space::Ports, port, len);
    } else {
        target.write(Space::Ports, port, &data.to_le_bytes()[..len]);
    }
}

fn use_hotplug(target: &mut impl Target, random: &mut Random) {
    let register = random.pick(&[0, 4, 4, 8, 12, 12]);
    let slots = match register == 12 && !random.one_in(3) {
        // Without the one device that can go, or the rest has less to do.
        true => !(1 << PORT),
        false => random.pick(&[1 << PORT, 1 << EMPTY_PORT, 1 << FIXED_PORT, u32::MAX]),
    };
    if random.one_in(3) {
        target.read(Space::Ports, 0x640 + register, 4);
    } else {
        target.write(Space::Ports, 0x640 + register, &slots.to_le_bytes());
    }
}

/// A value without a meaning.
fn value(random: &mut Random) -> u64 {
    match random.within(0..6) {
        0 => 0,
        1 => u64::MAX,
        2 => 1 << random.within(0..64),
        3 => !(1 << random.within(0..64)),
        _ => random.next(),
    }
}

/// Sets every register that a guest can change, whatever it is now, so that the same model fits again.
/// What only goes forward is at its end then.
fn take_over(machine: &Machine, model: Model, case: &Case) -> Model {
    // First without a look at the answers.
    let mut plain = Plain { machine, case };
    let mut target = Both {
        plain: &mut plain,
        model,
    };
    let ports = |target: &mut Both, port: u64, data: &[u8]| {
        target.write(Space::Ports, port, data);
    };
    let config = |target: &mut Both, place: u64, data: &[u8]| {
        let address = 1 << 31 | (place >> 12 << 8) as u32 | place as u32 & 0xfc;
        target.write(Space::Ports, 0xcf8, &address.to_le_bytes());
        target.write(Space::Ports, 0xcfc, data);
    };
    // The device that the other vCPU can have given back.
    let present = machine.has_removable_device();
    if !present {
        target.model.remove(1 << PORT);
    }
    target.model.assume_used();
    for slot in [FIXED_PORT, PORT, EMPTY_PORT] {
        // First a number that is not one of these buses.
        config(&mut target, u64::from(slot) << 15 | 0x18, &[0; 4]);
    }
    for (slot, bus) in [(FIXED_PORT, 1u8), (PORT, 2), (EMPTY_PORT, 3)] {
        config(&mut target, u64::from(slot) << 15 | 0x18, &[0, bus, bus, 0]);
    }
    let driver = Driver::new(REQUESTS, false);
    for (place, kind) in FUNCTIONS {
        if !target.model.exists(place) {
            continue;
        }
        let at = driver.place(place);
        // A status is cleared by ones, and then everything else gets zeros.
        for register in (0..256).step_by(4) {
            let keeps_bus = matches!(kind, Kind::FixedPort | Kind::HotplugPort) && register == 0x18;
            if register != 0x04 && !keeps_bus {
                config(&mut target, at | register, &[0xff; 4]);
                config(&mut target, at | register, &[0; 4]);
            }
        }
        config(&mut target, at | 0x04, &[0; 4]);
    }
    for (place, function) in &machine.functions {
        if let Some(msix) = function
            .msix
            .as_ref()
            .filter(|_| target.model.exists(*place))
        {
            // What waits would be sent later. No guest can take it back, but a reset of a device can.
            msix.discard_pending();
            msix.restore_vectors(&vec![
                crate::msix::MsixVector {
                    address: 0,
                    data: 0,
                    masked: true,
                    pending: false,
                };
                msix.vectors().len()
            ])
            .unwrap();
        }
        lock(&function.sent).clear();
        for (_, content) in &function.content {
            lock(content).fill(0);
        }
    }
    // COM1: the mode of the FIFO changes at least once, which empties it.
    for (register, value) in [
        (3, 0x80),
        (0, 0),
        (1, 0),
        (3, 0),
        (1, 0),
        (1, 2),
        (1, 0),
        (4, 0),
        (2, 1),
        (2, 0),
        (7, 0),
    ] {
        ports(&mut target, 0x3f8 + register, &[value]);
    }
    target.read(Space::Ports, 0x3fd, 1);
    for index in 0..128 {
        ports(
            &mut target,
            0x70,
            &[index, if index == 0x0a { 0x26 } else { 0x80 }],
        );
    }
    ports(&mut target, 0x602, &[0; 2]);
    // A type of sleep that does not exist.
    ports(&mut target, 0x604, &[0, 0x24]);
    ports(&mut target, 0x604, &[0; 2]);
    ports(&mut target, 0x600, &[0xff; 2]);
    ports(&mut target, 0x640, &[0xff; 4]);
    ports(&mut target, 0x644, &[0xff; 4]);
    ports(&mut target, 0x622, &[0; 2]);
    ports(&mut target, 0x620, &[0xff; 2]);
    ports(&mut target, 0xcf9, &[0]);
    ports(&mut target, 0x514, &[0; 4]);
    // The loader, so that nobody selects it for the first time later.
    ports(&mut target, 0x510, &[0x21, 0]);
    ports(&mut target, 0x510, &[0, 0]);
    target.write(Space::Memory, 0xfef1_0002, &[1, 0]);
    let Both { mut model, .. } = target;
    // The last phase, which stays, and the content of the RAM.
    model.ram = Ram(machine
        .shared
        .ram()
        .map(|(start, bytes)| (start, bytes.to_vec())));
    let mut target = Both {
        plain: &mut plain,
        model,
    };
    // The end of the start, and then a request for the variables.
    let end = [&GROUPS[4][..], &1u64.to_le_bytes(), &[0]].concat();
    let usual = [
        &GROUPS[0][..],
        &16u64.to_le_bytes(),
        &11u64.to_le_bytes(),
        &[0; 8],
    ];
    for request in [end, usual.concat()] {
        target.ram(REQUESTS, &request);
        for (register, value) in [(4, request.len() as u64), (8, REQUESTS), (12, 0)] {
            let value = (value as u32).to_le_bytes();
            target.write(Space::Memory, 0xfef1_0000 + register, &value);
        }
        target.write(Space::Memory, 0xfef1_0002, &[2, 0]);
    }
    let mut model = target.model;
    lock(&machine.shared.asked).clear();
    lock(&machine.output.0).clear();
    model.forget_logs();
    model
}

/// The same writes for a VM and for the model, without a comparison.
struct Both<'a, 'b> {
    plain: &'a mut Plain<'b>,
    model: Model,
}

impl Target for Both<'_, '_> {
    fn read(&mut self, space: Space, address: u64, len: usize) -> Vec<u8> {
        let data = self.plain.read(space, address, len);
        self.model.read(space, address, &data);
        data
    }

    fn write(&mut self, space: Space, address: u64, data: &[u8]) {
        self.plain.write(space, address, data);
        self.model.write(space, address, data);
    }

    fn ram(&mut self, address: u64, data: &[u8]) {
        self.plain.ram(address, data);
        self.model.ram.write(address, data);
    }

    fn host(&mut self, _: HostAction) {}
}

fn count_events(machine: &Machine) {
    // The guest can cause each of these only once.
    let events = lock(&machine.events);
    let sleeps = events
        .iter()
        .filter(|e| matches!(e, Event::SleepIgnored { .. }))
        .count();
    let bars = events
        .iter()
        .filter(|e| matches!(e, Event::BarsNotAssigned { .. }))
        .count();
    assert!(sleeps <= 1 && bars <= 1, "{events:?}");
}

/// So many steps have a case of the first test, and of the second one before and after the other vCPU
/// has stopped.
const STEPS: [u64; 3] = [300, 400, 100];

fn accesses_follow_the_specification(name: &'static str, length: Length) {
    let test = Test {
        module: module_path!(),
        name,
        length,
        max_mib: 1 << 10,
    };
    let paths = Paths::new(&PATHS);
    run(&test, &paths, Shared::new, |shared, case| {
        let (machine, model) = Machine::new(shared);
        let mut checked = Checked {
            machine: &machine,
            model,
            case,
            paths: &paths,
        };
        let mut driver = Driver::new(REQUESTS, false);
        driver.start(&mut checked, &mut case.random());
        for (_, mut random) in case.steps(STEPS[0]) {
            driver.step(&mut checked, &mut random);
        }
        checked.check_all();
        count_events(&machine);
    });
}

#[test]
fn random_accesses_follow_the_specification() {
    accesses_follow_the_specification(
        "random_accesses_follow_the_specification",
        Length::Short(150),
    );
}

#[test]
#[ignore = "takes minutes"]
fn random_accesses_follow_the_specification_long() {
    accesses_follow_the_specification(
        "random_accesses_follow_the_specification_long",
        Length::Long(90),
    );
}

fn two_vcpus_do_no_harm(name: &'static str, length: Length) {
    let test = Test {
        module: module_path!(),
        name,
        length,
        max_mib: 1 << 10,
    };
    // These have a third of the steps.
    let again = PATHS.iter().filter(|(name, _)| !ONCE.contains(name));
    let again = again.map(|(name, least)| (*name, least / 5));
    let paths: Vec<_> = again.chain(PATHS_OF_BOTH).collect();
    let paths = Paths::new(&paths);
    run(&test, &paths, Shared::new, |shared, case| {
        let (machine, model) = Machine::new(shared);
        let mut first = Driver::new(REQUESTS, true);
        first.start(
            &mut Plain {
                machine: &machine,
                case,
            },
            &mut case.random(),
        );
        let second = Driver {
            bars: first.bars.clone(),
            ..Driver::new(REQUESTS + REQUESTS_SIZE / 2, true)
        };
        let steps: Vec<_> = case.steps(STEPS[1]).collect();
        std::thread::scope(|scope| {
            for (number, mut driver) in (0..).zip([first, second]) {
                let own = steps.iter().filter(move |(step, _)| step % 2 == number);
                let machine = &machine;
                let run = move || {
                    let mut target = Plain { machine, case };
                    for (_, random) in own {
                        driver.step(&mut target, &mut Random(random.0));
                    }
                };
                let builder = std::thread::Builder::new().name(format!("vcpu{number}"));
                builder.spawn_scoped(scope, run).unwrap();
            }
        });
        let [(start, low), _] = shared.ram();
        let sent = machine.functions.values().map(|f| lock(&f.sent).len());
        paths.add("messages while both run", sent.sum::<usize>() as u64);
        let output = lock(&machine.output.0).len();
        paths.add("bytes on the serial port while both run", output as u64);
        let asked = lock(&shared.asked).len();
        paths.add("requests for variables while both run", asked as u64);
        // Each block of 64 KiB had a byte of its own.
        let blocks = low.chunks(0x1_0000).enumerate();
        let blocks = blocks.filter(|(i, block)| block.iter().any(|b| *b != 0x40 | *i as u8 & 0x3f));
        paths.add("transfers to the RAM while both run", blocks.count() as u64);
        let is_gone = !machine.has_removable_device();
        paths.add("devices given back while both run", is_gone.into());
        for address in UNTOUCHED {
            let expected = 0x40 | (address >> 16) as u8 & 0x3f;
            assert_eq!(low[(address - start) as usize], expected, "{address:#x}");
        }
        case.note(|| "from here on, the model knows everything".into());
        let model = take_over(&machine, model, case);
        let mut checked = Checked {
            machine: &machine,
            model,
            case,
            paths: &paths,
        };
        let mut driver = Driver::new(REQUESTS, false);
        driver.start(&mut checked, &mut case.random());
        for (_, mut random) in case.steps(STEPS[1] + STEPS[2]).skip(steps.len()) {
            driver.step(&mut checked, &mut random);
        }
        checked.check_all();
        count_events(&machine);
    });
}

#[test]
fn two_vcpus_at_the_same_time_do_no_harm() {
    two_vcpus_do_no_harm("two_vcpus_at_the_same_time_do_no_harm", Length::Short(60));
}

#[test]
#[ignore = "takes minutes"]
fn two_vcpus_at_the_same_time_do_no_harm_long() {
    two_vcpus_do_no_harm(
        "two_vcpus_at_the_same_time_do_no_harm_long",
        Length::Long(90),
    );
}
