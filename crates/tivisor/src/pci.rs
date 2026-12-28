//! The PCI root: access to configuration space, and the host bridge (S-E1, S-E2).
//!
//! The guest reaches the same registers through the ports 0xCF8 to 0xCFF and through
//! MMCONFIG. Both ways are translated to an offset in MMCONFIG and share all code after
//! that.

use std::fmt;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use crate::address_map::{AddressMap, PCI_CONFIG};
use crate::bars::{self, BarId, BarsDoNotFit, Placement};
use crate::bus::{BusEditor, BusError, ConfigChange, Device};
use crate::config_space::{
    BARS, Bar, BarKind, BridgeWindows, CAPABILITIES, ConfigSpace, Decoding, EXPRESS_CAPABILITY,
    HAS_CAPABILITIES, HEADER_TYPE, Identity, MULTIFUNCTION, STATUS, clears_bus_master,
};
use crate::devices::Health;
use crate::host_work::HostWork;
use crate::pci_layout::PciLayout;
use crate::pci_slot::FUNCTIONS;
use crate::range_map::AddressRange;
use crate::root_port::RootPort;

pub use crate::host_work::{
    FailureReporter, FlushCompletion, IoCompletion, SlowOperations, StopCompletion,
};
pub use crate::pci_slot::PciSlot;
pub use crate::pci_state::{
    BarPlacement, DeviceItem, DeviceNotRestored, DeviceNotSaved, DeviceState, PartlyRecorded,
    PciBarState, PciFunctionState, PciNotRestored, PciNotSaved, PciState, Property,
    RecordedContent, RestoredBus, RestoredPci, Saveable,
};

/// The address register, followed by the data register. The reset control register is
/// at the second port.
pub(crate) const CONFIG_PORTS: u16 = 0xcf8;
pub(crate) const CONFIG_PORTS_LEN: u8 = 8;
/// Port of the reset control register.
pub(crate) const RESET_PORT: u16 = CONFIG_PORTS + RESET_CONTROL.0 as u16;
/// What the ACPI tables tell the guest to write there (S-A1).
pub(crate) const RESET_VALUE: u8 = 0x0f;

/// Number of device numbers on a bus.
pub(crate) const SLOTS: usize = 32;
const _: () = assert!(SLOTS == u32::BITS as usize);

/// The most functions that a VM can have: the host bridge, and root ports in all other slots.
pub(crate) const MAX_FUNCTIONS: usize = SLOTS + (SLOTS - 1) * FUNCTIONS;

/// A PCI function as its bus sees it.
///
/// Several vCPUs can access a function at the same time, and the rules of [`Device`]
/// apply. The control thread calls the methods after `bar_write`, one at a time. They
/// must return soon too, and must not wait for I/O. `stop` and the methods after it are for
/// [`Devices`](crate::devices::Devices), which calls them on any other thread, also while the
/// control thread calls the others.
pub trait PciFunction: Send + Sync {
    /// Reads from the configuration space.
    ///
    /// The bus passes only accesses of 1, 2 or 4 bytes that do not cross a multiple of
    /// 4. `offset` is less than 4096.
    fn config_read(&self, offset: usize, data: &mut [u8]);

    /// Writes to the configuration space, under the same conditions. It must return
    /// [`ConfigChange::UpdatePci`] with `None` whenever the result of `decoding` has
    /// changed, or if there is something to do for `apply_registers`.
    #[must_use = "the device needs this change"]
    fn config_write(&self, offset: usize, data: &[u8]) -> Option<ConfigChange>;

    /// What the registers say now. The BARs that exist never change.
    fn decoding(&self) -> Decoding;

    /// Reads from the BAR whose first register has the index `bar`.
    fn bar_read(&self, bar: u8, offset: u64, data: &mut [u8]) -> Option<ConfigChange> {
        let _ = (bar, offset, data);
        None
    }

    /// Writes to a BAR.
    fn bar_write(&self, bar: u8, offset: u64, data: &[u8]) -> Option<ConfigChange> {
        let _ = (bar, offset, data);
        None
    }

    /// Registers what the host kernel needs to know about a BAR that is about to
    /// respond at `range`, such as eventfds and memory.
    ///
    /// After an error the BAR does not respond, and nothing may stay registered. The
    /// device counts as broken (S-E5). A device that works without the registration
    /// should do so instead of returning an error.
    fn attach_bar(
        &self,
        bar: u8,
        range: AddressRange,
        operations: &mut SlowOperations,
    ) -> io::Result<()> {
        let _ = (bar, range, operations);
        Ok(())
    }

    /// Reverts `attach_bar`. An error ends the VM. vCPUs can still access the BAR
    /// until this returns, and a moment longer.
    fn detach_bar(
        &self,
        bar: u8,
        range: AddressRange,
        operations: &mut SlowOperations,
    ) -> io::Result<()> {
        let _ = (bar, range, operations);
        Ok(())
    }

    /// Called after some BARs of the function began to respond at new addresses.
    /// Notifications may have been lost before that, so a device with queues must look
    /// at all of them once.
    fn bars_attached(&self) {}

    /// Called after the guest allowed the function to access RAM and to send interrupts
    /// (S-E7). At first it may not. A device with queues must look at all of them once.
    ///
    /// I/O from before the last call of `bus_master_disabled` can still be in flight.
    fn bus_master_enabled(&self, operations: &mut SlowOperations) {
        let _ = operations;
    }

    /// Called after the guest forbade what `bus_master_enabled` allows. The guest can have
    /// allowed it again in the meantime. Then `bus_master_enabled` follows at once.
    ///
    /// The function starts no more I/O and sends no more interrupts. It does not wait for
    /// the I/O that is in flight now. When all of that is finished, it calls
    /// [`IoCompletion::complete`], and the vCPU that wrote the register continues. If
    /// there is none, it does so at once. It writes the results of this I/O to the queues
    /// only after the next call of `bus_master_enabled`.
    ///
    /// This can be called again while I/O from before an earlier call is in flight. The
    /// function keeps every [`IoCompletion`] and completes each of them. Until then it begins
    /// no other I/O, even if the guest allows it again. Otherwise there could always be some,
    /// and the vCPU would wait forever.
    ///
    /// There is no default, because a device with I/O that forgets this would let the guest
    /// reuse RAM too early.
    fn bus_master_disabled(&self, operations: &mut SlowOperations, io: IoCompletion);

    /// Called once at the end of the VM, even if the function may not access RAM now. As with
    /// [`Self::bus_master_disabled`], the function begins nothing more. The next VM starts only
    /// when `work` is complete, although the function itself is dropped before that.
    ///
    /// `work` is also for what a reset does not wait for, because it does not use the RAM, such
    /// as [`Self::flush`]. A function without such work needs only the default.
    fn vm_ended(&self, operations: &mut SlowOperations, work: IoCompletion) {
        self.bus_master_disabled(operations, work);
    }

    /// Does what else the guest asked for through registers and only the control thread may
    /// do, such as starting or resetting the device (D-28). This is called for every
    /// function after each [`ConfigChange::UpdatePci`], whichever function asked for it, so
    /// most calls have nothing to do.
    ///
    /// If I/O has to finish first, the function calls `wait_for_io` once, and
    /// [`IoCompletion::complete`] when everything is done. Until then, the vCPUs that write
    /// to registers of this function wait.
    fn apply_registers(
        &self,
        operations: &mut SlowOperations,
        wait_for_io: &mut dyn FnMut() -> IoCompletion,
    ) {
        let _ = (operations, wait_for_io);
    }

    /// Called once, before the guest runs. The function uses `failures` to report that the
    /// device is broken. The virtio devices keep the first one if this is called again.
    fn connect(&self, failures: FailureReporter) {
        let _ = failures;
    }

    /// Stops the device, so that its state can be saved (S-Q9). The vCPUs do not run.
    ///
    /// The device takes no more requests. It ends the I/O that is in flight, writes the
    /// results to its queues and sends the interrupts, as far as the guest allows it. Then it
    /// calls [`StopCompletion::complete`], perhaps before this returns. A device that is
    /// broken waits for its I/O too.
    ///
    /// From then on until [`Self::resume`], it does not access RAM and sends no interrupts,
    /// whatever else is called. Every interrupt that it has sent must have reached the vCPU,
    /// or be part of what is saved. The device can still be reset, and the VM can end. A start
    /// has to wait.
    ///
    /// If the device is dropped, it drops `stopped`. This method and the next two have no
    /// default, because a device that forgets them would change RAM while it is saved.
    fn stop(&self, stopped: StopCompletion);

    /// Makes everything survive a power failure of the host that the device has told the guest to
    /// be written (S-J3). The device is stopped, so there are no other writes. This does not wait
    /// for the host, and [`FlushCompletion::complete`] is called later, or at once if there is
    /// nothing to do, as in a device without a disk.
    ///
    /// Whoever asked can give up and call [`Self::resume`] before the end. Then the device works
    /// as usual, and the next stop waits for the end. If the device is dropped, it drops `done`,
    /// unless the host works on it.
    fn flush(&self, done: FlushCompletion) {
        done.complete(Ok(()));
    }

    /// Continues after [`Self::stop`], which may not be complete yet. Notifications may have
    /// been lost, so a device with queues must look at all of them once.
    fn resume(&self, operations: &mut SlowOperations);

    /// When the oldest I/O began that is still in flight, or when it could last have gone back to
    /// its queue. This tells the operator which device does not stop, and which one would not
    /// ([`Code::IoNotFinished`]), so it can be called at any time. Requests that wait for
    /// something else in the device do not count, unless a stop has to wait for that too.
    ///
    /// [`Code::IoNotFinished`]: crate::blockers::Code::IoNotFinished
    fn oldest_io(&self) -> Option<Instant>;

    /// Since when the device keeps requests that have failed, until the operator lets it continue.
    /// Such a VM cannot be saved ([`Code::FailedIoHeld`]). This can be called at any time.
    ///
    /// [`Code::FailedIoHeld`]: crate::blockers::Code::FailedIoHeld
    fn failed_io(&self) -> Option<Instant> {
        None
    }

    /// Tries these requests again, if there are any. This does not block, and can be called at any
    /// time, also with the lock of the machine.
    fn retry_failed_io(&self) {}

    /// Whether the function works now. This can be called at any time.
    fn health(&self) -> Health {
        Health::Works
    }

    /// The function itself, if its state can be saved. Without this, a VM with the device can
    /// be neither saved nor restored. The answer never changes, and this can be called at any time.
    fn saveable(&self) -> Option<&dyn Saveable> {
        None
    }
}

/// A function that does nothing but follow the rules of its registers.
impl PciFunction for Mutex<ConfigSpace> {
    fn config_read(&self, offset: usize, data: &mut [u8]) {
        lock(self).read(offset, data);
    }

    fn config_write(&self, offset: usize, data: &[u8]) -> Option<ConfigChange> {
        lock(self).write(offset, data)
    }

    fn decoding(&self) -> Decoding {
        lock(self).decoding()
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

    fn saveable(&self) -> Option<&dyn Saveable> {
        Some(self)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The device number does not exist or is in use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlotUnavailable(pub u8);

impl fmt::Display for SlotUnavailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "slot {} of PCI bus 0 is not available", self.0)
    }
}

impl std::error::Error for SlotUnavailable {}

/// Why a device cannot be behind a root port.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotBehindPort {
    /// There is no place for the port.
    Port(SlotUnavailable),
    /// A device has from 1 to 8 functions.
    FunctionCount(usize),
    /// The function with this number does not look like an endpoint of PCI Express
    /// ([`ConfigSpace::make_express`]). Some guests would not use it.
    NotExpress(u8),
    /// The function with this number has a BAR for I/O ports, which the port does not pass on.
    Ports(u8),
}

impl fmt::Display for NotBehindPort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Port(e) => write!(f, "there is no place for the root port: {e}"),
            Self::FunctionCount(count) => write!(
                f,
                "a device behind a root port cannot have {count} functions, but from 1 to {FUNCTIONS}"
            ),
            Self::NotExpress(function) => write!(
                f,
                "function {function} cannot be behind a root port, because it is not an endpoint of \
                 PCI Express"
            ),
            Self::Ports(function) => write!(
                f,
                "function {function} cannot be behind a root port, because it needs I/O ports"
            ),
        }
    }
}

impl std::error::Error for NotBehindPort {}

/// A function, and what the bus knows about it.
struct Function {
    function: Arc<dyn PciFunction>,
    /// How many of its stops as a bus master ([`Decoding::bus_master_stops`], with those of the
    /// port) are complete: their I/O has finished.
    finished_stops: AtomicU64,
}

impl Function {
    fn new(function: Arc<dyn PciFunction>) -> Self {
        Self {
            function,
            finished_stops: AtomicU64::new(0),
        }
    }
}

/// What is in a slot of bus 0.
struct Slot {
    /// Function 0. No device on bus 0 has more functions.
    first: Function,
    /// If that is a root port, what is behind it.
    port: Option<Behind>,
}

struct Behind {
    port: Arc<RootPort>,
    /// The functions of the only device on the bus. They are numbered without gaps.
    functions: Vec<Function>,
}

/// A function with what its registers say, and those of the port before it.
pub(crate) struct Decoded<'a> {
    pub(crate) slot: PciSlot,
    pub(crate) function: &'a Arc<dyn PciFunction>,
    /// The function is a bus master only if its port is one too (S-E7), so the stops of both count.
    pub(crate) decoding: Decoding,
    /// What the port before the function passes on. `None` on bus 0.
    pub(crate) behind: Option<BridgeWindows>,
    finished_stops: &'a AtomicU64,
}

impl Slot {
    fn functions(&self) -> impl Iterator<Item = (Option<u8>, &Function)> {
        let behind = self.port.iter().flat_map(|port| &port.functions);
        let behind = (0..).zip(behind).map(|(number, f)| (Some(number), f));
        std::iter::once((None, &self.first)).chain(behind)
    }

    /// All functions, with what their registers say now.
    fn decoded(&self, device: u8) -> impl Iterator<Item = Decoded<'_>> {
        let port = self.first.function.decoding();
        self.functions().map(move |(number, function)| {
            let (slot, decoding, behind) = match number {
                None => (PciSlot::on_bus_0(device), port, None),
                Some(number) => {
                    let own = function.function.decoding();
                    let decoding = Decoding {
                        bus_master: own.bus_master && port.bus_master,
                        // Whenever `bus_master` becomes false, this grows. If it grows more often,
                        // `bus_master` was false already.
                        bus_master_stops: own.bus_master_stops + port.bus_master_stops,
                        ..own
                    };
                    let slot = PciSlot::behind_port(device, number);
                    (slot, decoding, port.windows)
                }
            };
            Decoded {
                slot,
                function: &function.function,
                decoding,
                behind,
                finished_stops: &function.finished_stops,
            }
        })
    }
}

/// PCI bus 0 with the host bridge. Behind each root port on it is one more bus with one device.
pub struct PciRoot {
    host_bridge: Arc<HostBridge>,
    slots: [Option<Slot>; SLOTS],
    /// The functions in all slots, in the order of these. Each save and each change of a register
    /// needs this list several times.
    functions: Vec<(PciSlot, Arc<dyn PciFunction>)>,
    /// The slots of the devices that belong to the type of machine, one bit for each. The others are
    /// in the configuration of the VM.
    fixed: u32,
    /// Whether somebody has stopped the devices. They would continue too early if several could.
    stopped: AtomicBool,
    port_registers: Mutex<PortRegisters>,
}

impl Default for PciRoot {
    fn default() -> Self {
        Self::new()
    }
}

impl PciRoot {
    /// Creates a bus with only the host bridge, which is device 0. MMCONFIG does not
    /// respond until firmware enables it.
    pub fn new() -> Self {
        let host_bridge = Arc::new(HostBridge::new());
        let mut root = Self {
            host_bridge: Arc::clone(&host_bridge),
            slots: [const { None }; SLOTS],
            functions: Vec::new(),
            fixed: 0,
            stopped: AtomicBool::new(false),
            port_registers: Mutex::default(),
        };
        root.add_fixed(0, host_bridge)
            .expect("the slots are still empty");
        root
    }

    /// Adds a device with one function. Its slot must stay the same as long as the VM
    /// is configured with this device (S-E1).
    pub fn add(&mut self, slot: u8, function: Arc<dyn PciFunction>) -> Result<(), SlotUnavailable> {
        let first = Function::new(function);
        self.fill(slot, Slot { first, port: None })
    }

    fn fill(&mut self, slot: u8, content: Slot) -> Result<(), SlotUnavailable> {
        match self.slots.get_mut(usize::from(slot)) {
            Some(free @ None) => {
                let functions = content.functions().map(|(number, function)| {
                    let slot = match number {
                        None => PciSlot::on_bus_0(slot),
                        Some(number) => PciSlot::behind_port(slot, number),
                    };
                    (slot, Arc::clone(&function.function))
                });
                self.functions.extend(functions);
                self.functions.sort_by_key(|&(slot, _)| slot);
                *free = Some(content);
                Ok(())
            }
            _ => Err(SlotUnavailable(slot)),
        }
    }

    /// Adds a root port with a device behind it. The functions get their numbers in this order.
    /// Everything stays there as long as the VM is configured with it (S-E1). Only the numbers of the
    /// buses depend on the guest.
    pub fn add_behind_port(
        &mut self,
        slot: u8,
        functions: Vec<Arc<dyn PciFunction>>,
    ) -> Result<(), NotBehindPort> {
        if !(1..=FUNCTIONS).contains(&functions.len()) {
            return Err(NotBehindPort::FunctionCount(functions.len()));
        }
        for (number, function) in (0..).zip(&functions) {
            if !is_express_endpoint(&**function) {
                return Err(NotBehindPort::NotExpress(number));
            }
            let mut bars = function.decoding().bars.into_iter().flatten();
            if bars.any(|(bar, _)| bar.kind == BarKind::Ports) {
                return Err(NotBehindPort::Ports(number));
            }
        }
        let port = Arc::new(RootPort::new(slot));
        let content = Slot {
            first: Function::new(Arc::<RootPort>::clone(&port) as _),
            port: Some(Behind {
                port,
                functions: functions.into_iter().map(Function::new).collect(),
            }),
        };
        self.fill(slot, content).map_err(NotBehindPort::Port)
    }

    /// Adds a device that every VM of this type of machine has, like the host bridge. A saved VM
    /// has its state, but does not list it as a device.
    pub(crate) fn add_fixed(
        &mut self,
        slot: u8,
        function: Arc<dyn PciFunction>,
    ) -> Result<(), SlotUnavailable> {
        self.add(slot, function)?;
        self.fixed |= 1 << slot;
        Ok(())
    }

    /// Whether [`Self::add_fixed`] has added this device, or it is the host bridge.
    pub(crate) fn is_fixed(&self, slot: PciSlot) -> bool {
        slot.function().is_none() && self.fixed & 1 << slot.device() != 0
    }

    /// The BARs of all functions.
    pub(crate) fn bars(&self) -> Vec<(BarId, Bar)> {
        let mut bars = Vec::new();
        for (slot, function) in self.functions() {
            for (index, bar) in (0..).zip(function.decoding().bars) {
                bars.extend(bar.map(|(bar, _)| (BarId { slot, bar: index }, bar)));
            }
        }
        bars
    }

    /// Does what firmware would do, for guests without it (S-K3): enables MMCONFIG, gives a number
    /// to every bus, and chooses the windows of all root ports and an address for every BAR. The
    /// BARs and the windows stay disabled until a driver needs them. `map` must be the layout of the
    /// VM.
    ///
    /// Call this after all devices were added.
    pub fn configure(&self, map: &AddressMap) -> Result<(), BarsDoNotFit> {
        let assignment = bars::assign(&self.bars(), &map.pci_windows())?;
        let mut bus = 0;
        for (slot, content) in (0..).zip(&self.slots) {
            if let Some(Behind { port, .. }) = content.as_ref().and_then(|c| c.port.as_ref()) {
                bus += 1;
                let windows = assignment.ports.get(&slot).copied();
                port.configure(bus, windows.unwrap_or_default());
            }
        }
        for (id, address) in assignment.bars {
            let mut functions = self.functions();
            let function = functions.find_map(|(slot, f)| (slot == id.slot).then_some(f));
            let function = function.expect("this function has the BAR");
            let register = BARS + usize::from(id.bar) * 4;
            let [low, high] = [address as u32, (address >> 32) as u32];
            // Nothing is attached yet, so there is nothing to update.
            let _ = function.config_write(register, &low.to_le_bytes());
            if high != 0 {
                let _ = function.config_write(register + 4, &high.to_le_bytes());
            }
        }
        self.host_bridge.enable_mmconfig();
        Ok(())
    }

    /// Makes the configuration space available to the guest, through the ports and
    /// through MMCONFIG. Every VM needs this once, because the ACPI tables describe it.
    pub fn attach(self, editor: &mut BusEditor) -> Result<(), BusError> {
        let mut layout = PciLayout::new(self.attach_ports(editor)?);
        let result = layout.update(editor, &mut HostWork::without_control());
        result.expect("nothing was attached that could fail to detach");
        editor.pci = Some(layout);
        Ok(())
    }

    /// As `attach`, for functions with restored registers. Everything that was visible in
    /// `saved` is visible again, or this fails.
    pub(crate) fn attach_restored(
        self,
        editor: &mut BusEditor,
        saved: &Placement,
    ) -> Result<PciLayout, PciNotRestored> {
        let root = self.attach_ports(editor)?;
        PciLayout::restore(root, editor, saved)
    }

    fn attach_ports(self, editor: &mut BusEditor) -> Result<Arc<Self>, BusError> {
        if !editor.map().has_pci_config() {
            return Err(BusError::NotForDevices(PCI_CONFIG));
        }
        let root = Arc::new(self);
        let ports = ConfigPorts(Arc::clone(&root));
        editor.add_ports(CONFIG_PORTS, CONFIG_PORTS_LEN.into(), Arc::new(ports))?;
        Ok(root)
    }

    /// What the ports 0xCF8 and 0xCF9 read as.
    pub(crate) fn port_registers(&self) -> (u32, u8) {
        let registers = lock(&self.port_registers);
        (registers.address, registers.reset_control)
    }

    /// Restores what [`Self::port_registers`] returned. Returns false if that is not possible.
    pub(crate) fn set_port_registers(&self, address: u32, reset_control: u8) -> bool {
        let possible = reset_control & !RESET_CONTROL_KEPT == 0;
        if possible {
            *lock(&self.port_registers) = PortRegisters {
                address,
                reset_control,
            };
        }
        possible
    }

    /// All functions with their slots, in the order of these. It never changes.
    pub(crate) fn functions(&self) -> impl Iterator<Item = (PciSlot, &Arc<dyn PciFunction>)> {
        let functions = self.functions.iter();
        functions.map(|(slot, function)| (*slot, function))
    }

    /// As [`Self::functions`], with what the registers say now.
    pub(crate) fn decoded(&self) -> impl Iterator<Item = Decoded<'_>> {
        self.occupied()
            .flat_map(|(device, slot)| slot.decoded(device))
    }

    fn occupied(&self) -> impl Iterator<Item = (u8, &Slot)> {
        let slots = (0..).zip(&self.slots);
        slots.filter_map(|(device, slot)| Some((device, slot.as_ref()?)))
    }

    /// Notes that the caller stops all devices. Returns false if somebody else has done that and
    /// has not called [`Self::end_stop`] yet.
    pub(crate) fn begin_stop(&self) -> bool {
        !self.stopped.swap(true, Ordering::Acquire)
    }

    /// Notes that all devices continue.
    pub(crate) fn end_stop(&self) {
        self.stopped.store(false, Ordering::Release);
    }

    /// Whether MMCONFIG responds at [`PCI_CONFIG`].
    pub(crate) fn mmconfig_enabled(&self) -> bool {
        self.host_bridge.mmconfig_enabled()
    }

    /// Notes that the I/O from before this stop of the bus master, and from before all earlier
    /// ones, has finished.
    pub(crate) fn finish_stops(&self, slot: PciSlot, count: u64) {
        let content = self.slots[usize::from(slot.device())].as_ref();
        let mut functions = content.into_iter().flat_map(Slot::functions);
        if let Some((_, function)) = functions.find(|(number, _)| *number == slot.function()) {
            function.finished_stops.store(count, Ordering::Release);
        }
    }

    /// Finds the slot, the function and the register for an offset in MMCONFIG. Nothing
    /// is found where no function exists and for accesses that are not allowed.
    ///
    /// The number of a bus behind a root port is what the guest has written to the port. If it has
    /// given the same number to several, the first port gets the access.
    fn find(&self, offset: u64, len: usize) -> Option<Found<'_>> {
        let register = (offset & 0xfff) as usize;
        if !matches!(len, 1 | 2 | 4) || register % 4 + len > 4 {
            return None;
        }
        let number = (offset >> 12 & 0b111) as u8;
        let device = (offset >> 15 & 0b1_1111) as u8;
        let bus = u8::try_from(offset >> 20).ok()?;
        if bus == 0 {
            let content = self.slots[usize::from(device)].as_ref()?;
            return (number == 0).then_some(Found {
                slot: PciSlot::on_bus_0(device),
                function: &*content.first.function,
                register,
                has_more_functions: false,
            });
        }
        let mut ports = self.occupied().filter_map(|(slot, content)| {
            let behind = content.port.as_ref()?;
            behind.port.leads_to_bus(bus).then_some((slot, behind))
        });
        let (port, Behind { functions, .. }) = ports.next()?;
        // The link has only one device at its other end.
        if device != 0 {
            return None;
        }
        Some(Found {
            slot: PciSlot::behind_port(port, number),
            function: &*functions.get(usize::from(number))?.function,
            register,
            has_more_functions: functions.len() > 1,
        })
    }

    fn read(&self, offset: u64, data: &mut [u8]) {
        let Some(found) = self.find(offset, data.len()) else {
            return;
        };
        found.function.config_read(found.register, data);
        // Without this bit, the guest does not look for the others. The function cannot know about
        // them.
        if found.has_more_functions
            && let Some(header_type) = HEADER_TYPE.checked_sub(found.register)
            && let Some(byte) = data.get_mut(header_type)
        {
            *byte |= MULTIFUNCTION;
        }
    }

    fn write(&self, offset: u64, data: &[u8]) -> Option<ConfigChange> {
        let Found {
            slot,
            function,
            register,
            ..
        } = self.find(offset, data.len())?;
        let mut change = function.config_write(register, data);
        // The bit can be 0 already, while the I/O from before that is still in flight. This
        // vCPU may not continue earlier than the one that turned the bit off (S-E7).
        // The bit of a root port stops all functions behind it.
        if change.is_none() && clears_bus_master(register, data) {
            let content = self.slots[usize::from(slot.device())].as_ref();
            let mut stopped = content.into_iter().flat_map(|c| c.decoded(slot.device()));
            let is_unfinished = stopped.any(|f| {
                let finished = f.finished_stops.load(Ordering::Acquire);
                slot.includes(f.slot) && finished < f.decoding.bus_master_stops
            });
            change = is_unfinished.then_some(ConfigChange::UpdatePci(None));
        }
        Some(change?.asked_by(slot))
    }
}

/// The function that an access to the configuration space reaches.
struct Found<'a> {
    slot: PciSlot,
    function: &'a dyn PciFunction,
    register: usize,
    /// Its device has more functions than this one.
    has_more_functions: bool,
}

/// Whether the capabilities of the function say that it is an endpoint of PCI Express.
fn is_express_endpoint(function: &dyn PciFunction) -> bool {
    let byte = |offset: usize| {
        let mut data = [0];
        function.config_read(offset, &mut data);
        data[0]
    };
    /// More do not fit into the space.
    const MOST: usize = 48;
    if byte(STATUS) & HAS_CAPABILITIES == 0 {
        return false;
    }
    let mut next = byte(CAPABILITIES);
    for _ in 0..MOST {
        let start = usize::from(next & !0b11);
        match (start, byte(start)) {
            (0, _) => return false,
            // The upper half of the byte is the kind, and 0 is an endpoint.
            (_, EXPRESS_CAPABILITY) => return byte(start + 2) >> 4 == 0,
            _ => next = byte(start + 1),
        }
    }
    false
}

/// The host bridge of the Q35 family, which firmware looks for (S-F2).
struct HostBridge(Mutex<ConfigSpace>);

impl HostBridge {
    const PCIEXBAR: usize = 0x60;
    /// Bit 0 enables MMCONFIG. Bits 1 and 2 are 0 for a size of 256 MiB.
    const ENABLED: u64 = PCI_CONFIG.start() | 1 << 0;

    fn new() -> Self {
        const COMMAND: usize = 0x04;
        const MEMORY_AND_BUS_MASTER: u16 = 1 << 1 | 1 << 2;
        // The enable bit, the size, and the address in units of 64 MiB, which is the
        // smallest size.
        const WRITABLE: u64 = 0x7f_fc00_0007;
        const { assert!(PCI_CONFIG.len() == 256 << 20) };

        let mut space = ConfigSpace::new(&Identity {
            vendor: 0x8086,
            device: 0x29c0,
            class: [0x06, 0x00, 0x00],
            ..Identity::default()
        });
        // Always on, as in the real device.
        space.make_writable(COMMAND, [0; 2]);
        space.set(COMMAND, MEMORY_AND_BUS_MASTER.to_le_bytes());
        space.make_writable(Self::PCIEXBAR, WRITABLE.to_le_bytes());
        Self(Mutex::new(space))
    }

    fn enable_mmconfig(&self) {
        lock(&self.0).set(Self::PCIEXBAR, Self::ENABLED.to_le_bytes());
    }

    /// Whether the register selects the only position and size that exist. With any
    /// other value MMCONFIG is nowhere (D-28).
    fn is_enabled(space: &ConfigSpace) -> bool {
        u64::from_le_bytes(space.get(Self::PCIEXBAR)) == Self::ENABLED
    }

    fn mmconfig_enabled(&self) -> bool {
        Self::is_enabled(&lock(&self.0))
    }
}

impl PciFunction for HostBridge {
    fn config_read(&self, offset: usize, data: &mut [u8]) {
        lock(&self.0).read(offset, data);
    }

    fn config_write(&self, offset: usize, data: &[u8]) -> Option<ConfigChange> {
        let mut space = lock(&self.0);
        let before = Self::is_enabled(&space);
        let change = space.write(offset, data);
        let changed = Self::is_enabled(&space) != before;
        change.or(changed.then_some(ConfigChange::UpdatePci(None)))
    }

    fn decoding(&self) -> Decoding {
        lock(&self.0).decoding()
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

    fn saveable(&self) -> Option<&dyn Saveable> {
        Some(&self.0)
    }
}

pub(crate) struct Mmconfig(pub(crate) Arc<PciRoot>);

impl Device for Mmconfig {
    fn read(&self, offset: u64, data: &mut [u8]) -> Option<ConfigChange> {
        self.0.read(offset, data);
        None
    }

    fn write(&self, offset: u64, data: &[u8]) -> Option<ConfigChange> {
        self.0.write(offset, data)
    }
}

/// The registers behind the ports, except for the data register.
#[derive(Debug, Default)]
struct PortRegisters {
    address: u32,
    reset_control: u8,
}

impl PortRegisters {
    /// Translates an access to the data register to an offset in MMCONFIG.
    fn data_offset(&self, byte: u64) -> Option<u64> {
        const ENABLE: u32 = 1 << 31;
        const RESERVED: u32 = 0x7f00_0000;
        // Some CPUs use reserved bits for registers after 0xFF. Ignoring these bits
        // would show other registers instead.
        if self.address & (ENABLE | RESERVED) != ENABLE {
            return None;
        }
        let function = u64::from(self.address >> 8 & 0xffff);
        let register = u64::from(self.address & 0xfc);
        Some(function << 12 | register | byte)
    }
}

/// The ports 0xCF8 to 0xCFF.
struct ConfigPorts(Arc<PciRoot>);

// What an access means depends on its offset and its width.
const ADDRESS: (u64, usize) = (0, 4);
const RESET_CONTROL: (u64, usize) = (1, 1);
const DATA: u64 = 4;

// Bits of the reset control register. The others are reserved.
const SYSTEM_RESET: u8 = 1 << 1;
const RESET: u8 = 1 << 2;
const FULL_RESET: u8 = 1 << 3;
/// The bits that can be read back.
const RESET_CONTROL_KEPT: u8 = SYSTEM_RESET | FULL_RESET;

impl Device for ConfigPorts {
    fn read(&self, offset: u64, data: &mut [u8]) -> Option<ConfigChange> {
        let registers = lock(&self.0.port_registers);
        match (offset, data.len()) {
            ADDRESS => data.copy_from_slice(&registers.address.to_le_bytes()),
            RESET_CONTROL => data[0] = registers.reset_control,
            (DATA.., _) => {
                let offset = registers.data_offset(offset - DATA)?;
                drop(registers);
                self.0.read(offset, data);
            }
            _ => {}
        }
        None
    }

    fn write(&self, offset: u64, data: &[u8]) -> Option<ConfigChange> {
        let mut registers = lock(&self.0.port_registers);
        match (offset, data.len()) {
            ADDRESS => registers.address = u32::from_le_bytes(data.try_into().ok()?),
            RESET_CONTROL => {
                registers.reset_control = data[0] & RESET_CONTROL_KEPT;
                // Only this bit causes a reset (S-A4).
                return (data[0] & RESET != 0).then_some(ConfigChange::Reset);
            }
            (DATA.., _) => {
                let offset = registers.data_offset(offset - DATA)?;
                drop(registers);
                return self.0.write(offset, data);
            }
            _ => {}
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bus::{Bus, DeviceBus};
    use crate::config_space::{Bar, BarKind};

    const SLOT: u8 = 3;
    const DATA_PORT: u16 = 0xcfc;

    /// A device whose registers from 0x40 are all writable, and count up from 0x40.
    fn test_function() -> ConfigSpace {
        let mut space = ConfigSpace::new(&Identity {
            vendor: 0x1234,
            device: 0x5678,
            ..Identity::default()
        });
        space.set(0x40, std::array::from_fn::<u8, 0xc0, _>(|i| i as u8 + 0x40));
        space.make_writable(0x40, [0xff; 0xc0]);
        space
    }

    struct Machine {
        bus: DeviceBus,
        function: Arc<Mutex<ConfigSpace>>,
        editor: Mutex<BusEditor>,
    }

    impl Machine {
        fn new() -> Self {
            let map = AddressMap::direct_boot(2 << 20, 46).unwrap();
            let (bus, mut editor) = DeviceBus::new(map.clone());
            let function = Arc::new(Mutex::new(test_function()));
            let mut root = PciRoot::new();
            root.add(SLOT, Arc::<Mutex<_>>::clone(&function)).unwrap();
            root.configure(&map).unwrap();
            root.attach(&mut editor).unwrap();
            Self {
                bus,
                function,
                editor: Mutex::new(editor),
            }
        }

        /// Does the work of the control thread. Returns whether there was a change.
        fn apply(&self, change: Option<ConfigChange>) -> bool {
            let Some(change) = change else {
                return false;
            };
            assert!(
                matches!(change, ConfigChange::UpdatePci(Some(slot)) if slot == 0.into() || slot == SLOT.into())
            );
            let mut editor = self.editor.lock().unwrap();
            let mut layout = editor.pci.take().unwrap();
            let mut work = HostWork::without_control();
            layout.update(&mut editor, &mut work).unwrap();
            editor.pci = Some(layout);
            true
        }

        fn set_address(&self, address: u32) {
            let result = self.bus.port_write(CONFIG_PORTS, &address.to_le_bytes());
            assert_eq!(result, None);
        }

        fn port_read(&self, port: u16, len: usize) -> Vec<u8> {
            let mut data = vec![0xff; len];
            assert_eq!(self.bus.port_read(port, &mut data), None);
            data
        }

        /// Accesses a register in one of the two ways.
        fn read(&self, way: Way, at: Place, len: usize) -> Vec<u8> {
            match way {
                Way::Ports => {
                    self.set_address(at.port_address());
                    self.port_read(DATA_PORT + (at.register & 3), len)
                }
                Way::Mmconfig => {
                    let mut data = vec![0xff; len];
                    assert_eq!(self.bus.mmio_read(at.mmconfig_address(), &mut data), None);
                    data
                }
            }
        }

        fn write(&self, way: Way, at: Place, data: &[u8]) {
            let result = match way {
                Way::Ports => {
                    self.set_address(at.port_address());
                    self.bus.port_write(DATA_PORT + (at.register & 3), data)
                }
                Way::Mmconfig => self.bus.mmio_write(at.mmconfig_address(), data),
            };
            self.apply(result);
        }

        fn function(&self) -> ConfigSpace {
            lock(&self.function).clone()
        }
    }

    #[derive(Debug, Clone, Copy)]
    enum Way {
        Ports,
        Mmconfig,
    }
    const WAYS: [Way; 2] = [Way::Ports, Way::Mmconfig];

    #[derive(Debug, Clone, Copy)]
    struct Place {
        bus: u8,
        slot: u8,
        function: u8,
        register: u16,
    }

    impl Place {
        fn port_address(self) -> u32 {
            1 << 31
                | u32::from(self.bus) << 16
                | u32::from(self.slot) << 11
                | u32::from(self.function) << 8
                | u32::from(self.register & 0xfc)
        }

        fn mmconfig_address(self) -> u64 {
            0xe000_0000
                + u64::from(self.bus) * 0x10_0000
                + u64::from(self.slot) * 0x8000
                + u64::from(self.function) * 0x1000
                + u64::from(self.register)
        }
    }

    fn register(register: u16) -> Place {
        Place {
            bus: 0,
            slot: SLOT,
            function: 0,
            register,
        }
    }

    #[test]
    fn the_host_bridge_is_device_0() {
        let machine = Machine::new();
        for way in WAYS {
            let at = |register| Place {
                bus: 0,
                slot: 0,
                function: 0,
                register,
            };
            machine.write(way, at(0x04), &[0; 4]);
            for (register, value) in [
                (0x00, [0x86, 0x80, 0xc0, 0x29]),
                (0x04, [6, 0, 0, 0]),
                (0x08, [0, 0, 0, 6]),
                (0x0c, [0; 4]),
                (0x34, [0; 4]),
                (0x60, [1, 0, 0, 0xe0]),
                (0x64, [0; 4]),
            ] {
                assert_eq!(machine.read(way, at(register), 4), value, "{register:#x}");
            }
        }
    }

    #[test]
    fn both_ways_reach_the_same_registers() {
        for (written, other) in [(Way::Ports, Way::Mmconfig), (Way::Mmconfig, Way::Ports)] {
            let machine = Machine::new();
            let mut expected = test_function();
            for (n, offset) in (0..0x100).enumerate() {
                for len in [1, 2, 4] {
                    if offset % 4 + len > 4 {
                        continue;
                    }
                    let data: Vec<_> = (0..len).map(|i| (n * 7 + i * 31 + len) as u8).collect();
                    let at = register(offset as u16);
                    machine.write(written, at, &data);
                    let _ = expected.write(offset, &data);
                    assert_eq!(machine.function(), expected, "{at:?} {len}");
                    let value = machine.read(other, at, len);
                    assert_eq!(value, machine.read(written, at, len), "{at:?} {len}");
                    let mut in_space = vec![0; len];
                    expected.read(offset, &mut in_space);
                    assert_eq!(value, in_space, "{at:?} {len}");
                }
            }
        }
    }

    /// Without the slot, a vCPU would wait for the I/O of other devices.
    #[test]
    fn a_change_says_which_function_asks_for_it() {
        let machine = Machine::new();
        let command = register(0x04);
        let change = |slot, on: bool| {
            let expected = Some(ConfigChange::UpdatePci(Some(slot)));
            (expected, [u8::from(on) << 2])
        };
        let (expected, data) = change(SLOT.into(), true);
        machine.set_address(command.port_address());
        assert_eq!(machine.bus.port_write(DATA_PORT, &data), expected);
        let (expected, data) = change(SLOT.into(), false);
        let address = command.mmconfig_address();
        assert_eq!(machine.bus.mmio_write(address, &data), expected);
    }

    #[test]
    fn nothing_exists_at_other_places() {
        let machine = Machine::new();
        let before = machine.function();
        for way in WAYS {
            for bus in [0, 1, 0x80, 0xff] {
                for slot in 0..32 {
                    for function in 0..8 {
                        if bus == 0 && function == 0 && [0, SLOT].contains(&slot) {
                            continue;
                        }
                        for register in [0x00, 0x40, 0xfc] {
                            let at = Place {
                                bus,
                                slot,
                                function,
                                register,
                            };
                            machine.write(way, at, &[0; 4]);
                            assert_eq!(machine.read(way, at, 4), [0xff; 4], "{way:?} {at:?}");
                        }
                    }
                }
            }
        }
        // Registers after 0xFF exist only in PCI Express functions.
        for offset in [0x100, 0x140, 0xffc] {
            machine.write(Way::Mmconfig, register(offset), &[0; 4]);
            assert_eq!(
                machine.read(Way::Mmconfig, register(offset), 4),
                [0xff; 4],
                "{offset:#x}"
            );
        }
        assert_eq!(machine.function(), before);
    }

    #[test]
    fn accesses_of_wrong_widths_do_nothing() {
        let machine = Machine::new();
        let before = machine.function();
        for way in WAYS {
            for offset in 0x40..0x48 {
                for len in 0..=9 {
                    let allowed = [1, 2, 4].contains(&len) && usize::from(offset) % 4 + len <= 4;
                    if !allowed {
                        machine.write(way, register(offset), &vec![0; len]);
                        let value = machine.read(way, register(offset), len);
                        assert_eq!(value, vec![0xff; len], "{way:?} {offset:#x} {len}");
                    }
                }
            }
        }
        assert_eq!(machine.function(), before);
    }

    #[test]
    fn the_data_port_needs_a_valid_address() {
        let machine = Machine::new();
        let before = machine.function();
        let valid = register(0x40).port_address();
        for address in [valid & !(1 << 31), 0]
            .into_iter()
            .chain((24..31).map(|bit| valid | 1 << bit))
        {
            machine.set_address(address);
            assert_eq!(machine.bus.port_write(DATA_PORT, &[0; 4]), None);
            assert_eq!(machine.port_read(DATA_PORT, 4), [0xff; 4], "{address:#x}");
            // The register keeps every value.
            assert_eq!(machine.port_read(CONFIG_PORTS, 4), address.to_le_bytes());
        }
        assert_eq!(machine.function(), before);

        // The port selects the byte, not the lowest bits of the address.
        machine.set_address(valid | 0b11);
        assert_eq!(machine.port_read(DATA_PORT + 1, 2), [0x41, 0x42]);
    }

    #[test]
    fn only_whole_accesses_reach_the_address() {
        let machine = Machine::new();
        let address = register(0x40).port_address();
        machine.set_address(address);
        for port in CONFIG_PORTS..CONFIG_PORTS + 4 {
            for len in 1..=8 {
                if (port, len) == (CONFIG_PORTS, 4) || (port, len) == (0xcf9, 1) {
                    continue;
                }
                assert_eq!(machine.bus.port_write(port, &vec![0; len]), None);
                assert_eq!(machine.port_read(port, len), vec![0xff; len], "{port:#x}");
            }
        }
        assert_eq!(machine.port_read(CONFIG_PORTS, 4), address.to_le_bytes());
        assert_eq!(machine.port_read(DATA_PORT, 1), [0x40]);
    }

    #[test]
    fn only_a_byte_with_bit_2_at_port_0xcf9_resets() {
        let machine = Machine::new();
        let address = register(0x40).port_address();
        machine.set_address(address);
        for value in 0..=0xff {
            let change = machine.bus.port_write(0xcf9, &[value]);
            let expected = (value & 4 != 0).then_some(ConfigChange::Reset);
            assert_eq!(change, expected, "{value:#x}");
            assert_eq!(machine.port_read(0xcf9, 1), [value & 0b1010]);
        }
        // Software changes the register in two steps.
        assert_eq!(machine.bus.port_write(0xcf9, &[0x02]), None);
        let value = machine.port_read(0xcf9, 1)[0];
        let change = machine.bus.port_write(0xcf9, &[value | 0x04]);
        assert_eq!(change, Some(ConfigChange::Reset));

        // Other widths and other ports do not reset, and the address is not changed.
        for (port, len) in [(0xcf8, 1), (0xcf8, 2), (0xcf9, 2), (0xcf9, 4), (0xcfa, 1)] {
            let change = machine.bus.port_write(port, &vec![0xff; len]);
            assert_eq!(change, None, "{port:#x} {len}");
        }
        assert_eq!(machine.port_read(CONFIG_PORTS, 4), address.to_le_bytes());
        machine.set_address(0xffff_ffff);
    }

    /// Writes as firmware does, through the ports. Returns whether MMCONFIG responds.
    fn set_pciexbar(machine: &Machine, offset: u16, data: &[u8]) -> bool {
        let at = |register| Place {
            bus: 0,
            slot: 0,
            function: 0,
            register,
        };
        machine.write(Way::Ports, at(0x60 + offset), data);
        let mut id = [0xff; 4];
        let result = machine.bus.mmio_read(at(0).mmconfig_address(), &mut id);
        assert_eq!(result, None);
        id != [0xff; 4]
    }

    #[test]
    fn mmconfig_follows_the_register_of_the_host_bridge() {
        let machine = Machine::new();
        let set = |offset, data: &[u8]| set_pciexbar(&machine, offset, data);
        let read = |offset: u32| {
            machine.set_address(0x8000_0060 + offset);
            u32::from_le_bytes(machine.port_read(DATA_PORT, 4).try_into().unwrap())
        };
        assert!(set(0, &0xe000_0001_u32.to_le_bytes()));
        // Off, another address, other sizes, and an address above 4 GiB. The register
        // keeps these values.
        for value in [
            0xe000_0000,
            0xb000_0001,
            0xe000_0003,
            0xe000_0005,
            0xe400_0001_u32,
        ] {
            assert!(!set(0, &value.to_le_bytes()), "{value:#x}");
            assert_eq!(read(0), value);
            assert!(set(0, &0xe000_0001_u32.to_le_bytes()));
        }
        assert!(!set(4, &[1]));
        assert_eq!(read(4), 1);
        // Every bit of the address counts, and the register keeps those that exist.
        for bit in 0..7 {
            assert!(!set(4, &[1 << bit]));
            assert_eq!(read(4), 1 << bit);
        }
        assert!(!set(4, &[0x5a, 0xff, 0xff, 0xff]));
        assert_eq!(read(4), 0x5a);
        assert!(!set(4, &[0xff; 4]));
        assert_eq!(read(4), 0x7f);
        assert!(set(4, &[0; 4]));
        // One byte is enough, and reserved bits stay 0.
        assert!(!set(0, &[0]));
        assert!(set(0, &[1]));
        assert!(set(1, &[0xff]));
        assert_eq!(read(0), 0xe000_0001);
        // MMCONFIG can turn itself off.
        assert!(machine.apply(machine.bus.mmio_write(0xe000_0060, &[0])));
        assert!(!set(4, &[0]));
        assert!(set(0, &[1]));
    }

    #[test]
    fn mmconfig_is_off_until_it_is_configured() {
        let map = AddressMap::direct_boot(2 << 20, 46).unwrap();
        let (bus, mut editor) = DeviceBus::new(map);
        PciRoot::new().attach(&mut editor).unwrap();
        let mut id = [0xff; 4];
        assert_eq!(bus.mmio_read(0xe000_0000, &mut id), None);
        assert_eq!(id, [0xff; 4]);
        let change = |port, value: u32| bus.port_write(port, &value.to_le_bytes());
        assert_eq!(change(CONFIG_PORTS, 0x8000_0060), None);
        assert_eq!(
            change(DATA_PORT, 0xe000_0001),
            Some(ConfigChange::UpdatePci(Some(0.into())))
        );

        // A layout without MMCONFIG cannot have PCI.
        let (_bus, mut editor) = DeviceBus::new(AddressMap::new([]).unwrap());
        assert!(PciRoot::new().attach(&mut editor).is_err());
    }

    #[test]
    fn configure_assigns_every_bar_and_leaves_it_disabled() {
        let map = AddressMap::direct_boot(2 << 20, 46).unwrap();
        let mut root = PciRoot::new();
        let functions = [1, 2].map(|slot| {
            let mut space = ConfigSpace::new(&Identity::default());
            for (index, kind, size) in [
                (0, BarKind::Memory32, 0x1000),
                (1, BarKind::Ports, 0x20),
                (2, BarKind::Memory64 { prefetchable: true }, 0x1_0000),
            ] {
                space.add_bar(index, Bar { kind, size });
            }
            let function = Arc::new(Mutex::new(space));
            root.add(slot, Arc::<Mutex<_>>::clone(&function)).unwrap();
            function
        });
        root.configure(&map).unwrap();
        let registers = functions.each_ref().map(|function| {
            let space = lock(function);
            assert_eq!(space.get(0x04), [0, 0]);
            assert!(
                space
                    .decoding()
                    .bars
                    .iter()
                    .flatten()
                    .all(|(_, a)| a.is_none())
            );
            std::array::from_fn(|i| u32::from_le_bytes(space.get(0x10 + i * 4)))
        });
        assert_eq!(
            registers,
            [
                [0xc000_0000, 0x1001, 0x0000_000c, 0x3000, 0, 0],
                [0xc000_1000, 0x1021, 0x0001_000c, 0x3000, 0, 0],
            ]
        );

        let mut space = ConfigSpace::new(&Identity::default());
        let kind = BarKind::Memory32;
        space.add_bar(
            0,
            Bar {
                kind,
                size: 1 << 30,
            },
        );
        let mut root = PciRoot::new();
        root.add(9, Arc::new(Mutex::new(space))).unwrap();
        let error = root.configure(&map).unwrap_err();
        assert_eq!((error.slot, error.missing), (9.into(), 512 << 20));
    }

    #[test]
    fn a_slot_holds_one_device() {
        let mut root = PciRoot::new();
        let mut add = |slot| root.add(slot, Arc::new(Mutex::new(test_function())));
        assert_eq!(add(0), Err(SlotUnavailable(0)), "the host bridge");
        assert_eq!(add(31), Ok(()));
        assert_eq!(add(31), Err(SlotUnavailable(31)));
        assert_eq!(add(32), Err(SlotUnavailable(32)));
        assert_eq!(add(255), Err(SlotUnavailable(255)));
    }

    /// A save does not list the devices of the type of machine. Another device in the slot of one
    /// would be lost without a message.
    #[test]
    fn only_devices_of_the_type_of_machine_are_fixed() {
        let function = || Arc::new(Mutex::new(test_function()));
        let mut root = PciRoot::new();
        root.add_fixed(5, function()).unwrap();
        root.add(31, function()).unwrap();
        assert_eq!(root.add_fixed(31, function()), Err(SlotUnavailable(31)));
        let fixed: Vec<_> = (0..32).filter(|&slot| root.is_fixed(slot.into())).collect();
        assert_eq!(fixed, [0, 5]);
    }

    /// Any address and width around both ranges, from a fixed random sequence.
    #[test]
    fn random_accesses_do_not_panic() {
        let machine = Machine::new();
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut random = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut resets = 0;
        for _ in 0..500_000 {
            let choice = random();
            let len = random() as usize % 10;
            let mut data = random().to_le_bytes().repeat(2);
            data.truncate(len);
            let port = 0xcf0 + (random() % 0x18) as u16;
            let offset = match choice >> 8 & 3 {
                0 => random() % 0x1000_0010,
                1 => 0x1000_0000 - random() % 0x10,
                // Registers of the devices that exist.
                _ => (random() & 1) * 0x1_8000 + random() % 0x1100,
            };
            let address = 0xe000_0000 - 8 + offset;
            // Half of the addresses for the data port are valid.
            let latch = match choice >> 10 & 1 {
                0 => random() as u32,
                _ => register(random() as u16 & 0xfc).port_address(),
            };
            let mut buffer = data.clone();
            let change = match choice & 7 {
                0 | 1 => machine.bus.port_write(port, &data),
                2 | 3 => machine.bus.port_read(port, &mut buffer),
                4 => machine.bus.mmio_write(address, &data),
                5 | 6 => machine.bus.mmio_read(address, &mut buffer),
                _ => machine.bus.port_write(CONFIG_PORTS, &latch.to_le_bytes()),
            };
            if change == Some(ConfigChange::Reset) {
                assert_eq!((port, len), (0xcf9, 1));
                resets += 1;
            } else {
                machine.apply(change);
            }
        }
        assert!(resets > 0, "the sequence is too short");
        // What must not change is still there, and the device still works.
        let id = machine.read(Way::Ports, register(0), 4);
        assert_eq!(id, [0x34, 0x12, 0x78, 0x56]);
        assert_ne!(machine.function(), test_function(), "nothing was written");
    }
}
