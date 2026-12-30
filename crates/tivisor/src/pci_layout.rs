//! Makes the BARs of the PCI functions and MMCONFIG appear and disappear (S-E5, D-28).

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::sync::{Arc, Weak};

use crate::address_map::{AddressMap, PCI_CONFIG};
use crate::bars::{BarId, BarState, Placement, Wanted, place};
use crate::bus::{BusEditor, BusError, ConfigChange, Device, Space, StillInUse};
use crate::config_space::{BARS, BRIDGE_WINDOWS, Bar, BarKind, BridgeWindows};
use crate::host_work::{HostWork, ReportedFailures, SlowOperations, Wake};
use crate::hotplug::NotChanged;
use crate::pci::{Mmconfig, PciFunction, PciRoot, PciSlot, check_behind_port};
use crate::pci_list::{Decoded, Function as ListedFunction, List, OldList};
use crate::pci_state::{self, PciNotRestored, PciNotSaved, PciState};
use crate::range_map::AddressRange;

/// Why an update was not completed. The VM cannot continue.
#[derive(Debug)]
pub(crate) enum UpdateError {
    /// The host could not remove what belongs to a BAR, so it is unknown what the guest
    /// reaches at the old address (S-E5).
    NotDetached { bar: BarId, error: io::Error },
    /// The VM ends, but an access to a device has not ended in time. Nothing was placed
    /// where it could still reach an old device.
    StillInUse,
}

impl From<StillInUse> for UpdateError {
    fn from(_: StillInUse) -> Self {
        Self::StillInUse
    }
}

/// The PCI functions of a VM and what the guest can reach of them now.
pub(crate) struct PciLayout {
    root: Arc<PciRoot>,
    placement: Placement,
    mmconfig: bool,
    /// What each function was told last.
    told: BTreeMap<PciSlot, Told>,
    /// The lists that were replaced and can still have a user.
    old_lists: Vec<OldList>,
    /// BARs that the host refused since the last call of `take_failures`.
    failures: Vec<(BarId, io::Error)>,
    device_failures: ReportedFailures,
}

/// What a function was told about whether it is a bus master.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Told {
    bus_master: bool,
    /// [`Decoding::bus_master_stops`] at the last update.
    stops: u64,
}

/// What [`PciLayout::replace`] has done.
struct Replaced {
    /// The functions with BARs that respond at new addresses. They do not know it yet.
    moved: Vec<PciSlot>,
    /// Whether the host refused a BAR.
    refused: bool,
}

impl PciLayout {
    /// Nothing is visible until the first update.
    pub(crate) fn new(root: Arc<PciRoot>) -> Self {
        Self {
            told: root
                .list()
                .functions()
                .map(|(slot, _)| (slot, Told::default()))
                .collect(),
            old_lists: Vec::new(),
            root,
            placement: Placement::default(),
            mmconfig: false,
            failures: Vec::new(),
            device_failures: ReportedFailures::default(),
        }
    }

    /// Makes everything visible that was in `saved`, for functions with restored registers. If
    /// that is not possible, no function learns that it may access RAM or look at its queues.
    /// Some can have registered BARs then, so the VM cannot be used.
    pub(crate) fn restore(
        root: Arc<PciRoot>,
        editor: &mut BusEditor,
        saved: &Placement,
    ) -> Result<Self, PciNotRestored> {
        let mut layout = Self::new(Arc::clone(&root));
        let list = root.list();
        let functions = functions(&list);
        let next = placement_now(&functions, editor.map(), saved);
        if let Some(bar) = saved.first_difference(&next) {
            return Err(PciNotRestored::Placement(bar));
        }
        let mut work = HostWork::without_control();
        let replaced = layout.replace(&functions, next, editor, &mut work.operations);
        let replaced = replaced.expect("nothing was attached that could fail to detach");
        if let Some((bar, error)) = layout.take_failures().into_iter().next() {
            return Err(PciNotRestored::BarRefused {
                bar,
                error: error.to_string(),
            });
        }
        bars_attached(&functions, &replaced);
        layout.start_functions(&functions, &mut work);
        Ok(layout)
    }

    /// Makes the VM agree with the registers of all functions, and adds to `work` what
    /// that needed.
    ///
    /// If a register changes while this runs, its function asks for another update.
    pub(crate) fn update(
        &mut self,
        editor: &mut BusEditor,
        work: &mut HostWork,
    ) -> Result<(), UpdateError> {
        let list = self.root.list();
        let functions = functions(&list);
        self.stop_bus_masters(&functions, work);
        self.move_bars(&functions, editor, &mut work.operations)?;
        self.start_functions(&functions, work);
        Ok(())
    }

    /// The last part of an update, after the BARs have moved.
    fn start_functions(&mut self, functions: &[Decoded], work: &mut HostWork) {
        self.start_bus_masters(functions, work);
        for Decoded { slot, function, .. } in functions {
            let (operations, mut wait_for_io) = work.for_function(*slot);
            function.apply_registers(operations, &mut wait_for_io);
        }
    }

    /// The state of the bus and its functions, for saving it. No vCPU may run. `list` has to be the
    /// one of now.
    pub(crate) fn state(&self, list: &List, map: &AddressMap) -> Result<PciState, PciNotSaved> {
        let functions = functions(list);
        // Otherwise the state could not be restored.
        let is_complete = functions.iter().all(|f| {
            self.told[&f.slot]
                == Told {
                    bus_master: f.decoding.bus_master,
                    stops: f.decoding.bus_master_stops,
                }
        });
        if !is_complete
            || self.mmconfig != self.root.mmconfig_enabled()
            || self.placement != placement_now(&functions, map, &self.placement)
        {
            return Err(PciNotSaved::Changing);
        }
        pci_state::state(&self.root, list, &self.placement)
    }

    /// Reports a refused BAR with the next call of `take_failures`.
    pub(crate) fn add_failure(&mut self, bar: BarId, error: io::Error) {
        self.failures.push((bar, error));
    }

    /// Lets the functions report failures to the control thread.
    pub(crate) fn connect(&self, control: &Weak<dyn Wake>) {
        self.root.connect(control);
        for (slot, function) in self.root.list().functions() {
            self.connect_function(slot, &**function, control);
        }
    }

    fn connect_function(
        &self,
        slot: PciSlot,
        function: &dyn PciFunction,
        control: &Weak<dyn Wake>,
    ) {
        let reporter = self.device_failures.reporter(slot, Weak::clone(control));
        function.connect(reporter);
    }

    pub(crate) fn root(&self) -> &Arc<PciRoot> {
        &self.root
    }

    /// The failures of devices that nobody knows about yet.
    pub(crate) fn device_failures(&self) -> &ReportedFailures {
        &self.device_failures
    }

    /// The BARs that the host refused since the last call.
    pub(crate) fn take_failures(&mut self) -> Vec<(BarId, io::Error)> {
        std::mem::take(&mut self.failures)
    }

    /// The BARs that the guest enabled but that cannot respond.
    pub(crate) fn hidden(&self) -> impl Iterator<Item = BarId> {
        self.placement.hidden()
    }

    /// Whether this BAR responds.
    pub(crate) fn is_visible(&self, bar: BarId) -> bool {
        matches!(self.placement.state(bar), Some(BarState::Visible(_)))
    }

    /// The BARs that could not respond if the guest enabled all of them now, because they have no
    /// possible address or another BAR has the same one. A BAR that the host has refused is not
    /// among them. This only reads registers, and changes nothing.
    pub(crate) fn unusable(&self, map: &AddressMap) -> Vec<(BarId, Bar)> {
        let list = self.root.list();
        let mut functions = functions(&list);
        let mut port = None;
        for f in &mut functions {
            for (index, bar) in f.decoding.bars.iter_mut().enumerate() {
                if let Some((bar, address @ None)) = bar {
                    *address = Some(address_in_registers(&**f.function, index, *bar));
                }
            }
            // The port of the functions that follow.
            if f.decoding.windows.is_some() {
                port = Some(windows_in_registers(&**f.function));
            }
            if f.behind.is_some() {
                f.behind = port;
            }
        }
        let placement = placement_now(&functions, map, &self.placement);
        let bar = |id: BarId| {
            let f = functions.iter().find(|f| f.slot == id.slot)?;
            Some((id, f.decoding.bars[usize::from(id.bar)]?.0))
        };
        placement.hidden().filter_map(bar).collect()
    }

    /// Puts a device behind a root port that has none. The caller updates the layout next.
    ///
    /// Everything that is known about an earlier device there is forgotten.
    pub(crate) fn add(
        &mut self,
        port: u8,
        functions: Vec<Arc<dyn PciFunction>>,
        control: &Weak<dyn Wake>,
    ) -> Result<(), (NotChanged, Vec<Arc<dyn PciFunction>>)> {
        if let Err(e) = check_behind_port(&functions) {
            return Err((NotChanged::Device(e), functions));
        }
        // The port has stopped earlier devices. If it is stopped again before the guest finds this
        // one, the next update notes that.
        let stops_of_port = self.root.list().bus_master_stops(port.into());
        let new = functions.iter().map(|function| {
            let stops = function.decoding().bus_master_stops + stops_of_port;
            ListedFunction::after_stops(Arc::clone(function), stops)
        });
        let old = match self.root.replace_behind_port(port, new.collect()) {
            Ok(old) => old,
            Err(e) => return Err((e, functions)),
        };
        self.note_old_list(old);
        for f in functions_behind(&self.root.list(), port) {
            self.device_failures.forget(f.slot);
            self.connect_function(f.slot, &**f.function, control);
            let told = Told {
                bus_master: false,
                stops: f.decoding.bus_master_stops,
            };
            self.told.insert(f.slot, told);
        }
        Ok(())
    }

    /// Takes the device behind a root port away, with its BARs. No vCPU can begin an access to it any
    /// more when this returns, and the device begins no more I/O. `work` then has its unfinished I/O.
    ///
    /// Its functions are not told that they are no bus masters any more: for them, this is like the end
    /// of the VM.
    pub(crate) fn remove(
        &mut self,
        port: u8,
        editor: &mut BusEditor,
        work: &mut HostWork,
    ) -> Result<Result<Vec<Arc<dyn PciFunction>>, NotChanged>, UpdateError> {
        let list = self.root.list();
        let mut functions = functions(&list);
        let is_there = |f: &Decoded| f.slot != port.into() && f.slot.device() == port;
        if self.root.may_replace() && functions.iter().any(is_there) {
            // Without BARs, they have no place. If this fails, the device stays in the list.
            for f in functions.iter_mut().filter(|f| is_there(f)) {
                f.decoding.bars = Default::default();
            }
            self.move_bars(&functions, editor, &mut work.operations)?;
        }
        let old = match self.root.replace_behind_port(port, Vec::new()) {
            Ok(old) => old,
            Err(e) => return Ok(Err(e)),
        };
        self.note_old_list(old);
        let mut removed = Vec::new();
        for f in functions.iter().filter(|f| is_there(f)) {
            self.told.remove(&f.slot);
            let io = work.wait_for_io(f.slot);
            f.function.vm_ended(&mut work.operations, io);
            self.device_failures.forget(f.slot);
            removed.push(Arc::clone(f.function));
        }
        Ok(Ok(removed))
    }

    fn note_old_list(&mut self, old: OldList) {
        self.old_lists.retain(|list| !list.is_gone());
        self.old_lists.push(old);
    }

    /// All lists from before the last change that somebody can still use.
    pub(crate) fn old_lists(&self) -> Vec<OldList> {
        self.old_lists.clone()
    }

    /// Stops all functions, because the VM ends. Whatever the guest does from now on, none of
    /// them begins I/O. The next VM waits for what is in flight.
    pub(crate) fn stop_functions(&self, work: &mut HostWork) {
        for (slot, function) in self.root.list().functions() {
            let io = work.wait_for_io(slot);
            function.vm_ended(&mut work.operations, io);
        }
    }

    /// Notes which functions have no I/O left that a vCPU has to wait for.
    pub(crate) fn finish_stops(&self, is_waited_for: impl Fn(PciSlot) -> bool) {
        let list = self.root.list();
        for (&slot, told) in &self.told {
            if !is_waited_for(slot) {
                list.finish_stops(slot, told.stops);
            }
        }
    }

    fn told_to(&mut self, slot: PciSlot) -> &mut Told {
        let told = self.told.get_mut(&slot);
        told.expect("every function of the list has an entry")
    }

    /// Tells the functions whose bus master bit was turned off, also if it is on again.
    fn stop_bus_masters(&mut self, functions: &[Decoded], work: &mut HostWork) {
        for f in functions {
            let told = self.told_to(f.slot);
            let known = std::mem::replace(&mut told.stops, f.decoding.bus_master_stops);
            let stopped = !f.decoding.bus_master || f.decoding.bus_master_stops != known;
            if stopped && std::mem::take(&mut told.bus_master) {
                let io = work.wait_for_io(f.slot);
                f.function.bus_master_disabled(&mut work.operations, io);
            }
        }
    }

    /// Tells the functions whose bus master bit was turned on.
    fn start_bus_masters(&mut self, functions: &[Decoded], work: &mut HostWork) {
        for f in functions {
            let told = self.told_to(f.slot);
            if f.decoding.bus_master && !std::mem::replace(&mut told.bus_master, true) {
                f.function.bus_master_enabled(&mut work.operations);
            }
        }
    }

    fn move_bars(
        &mut self,
        functions: &[Decoded],
        editor: &mut BusEditor,
        operations: &mut SlowOperations,
    ) -> Result<(), UpdateError> {
        loop {
            let next = placement_now(functions, editor.map(), &self.placement);
            let replaced = self.replace(functions, next, editor, operations)?;
            bars_attached(functions, &replaced);
            // Another BAR may be able to use the place of one that was refused.
            if !replaced.refused {
                return Ok(());
            }
        }
    }

    /// Removes the BARs that are not visible in `next`, and adds the new ones.
    fn replace(
        &mut self,
        functions: &[Decoded],
        mut next: Placement,
        editor: &mut BusEditor,
        operations: &mut SlowOperations,
    ) -> Result<Replaced, UpdateError> {
        let find = |id: BarId| find(functions, id.slot);
        let mmconfig = self.root.mmconfig_enabled();

        let gone = self.placement.visible_only_here(&next);
        for &(id, _, range) in &gone {
            let result = find(id).detach_bar(id.bar, range, operations);
            result.map_err(|error| UpdateError::NotDetached { bar: id, error })?;
        }
        let mut ranges: Vec<_> = gone.iter().map(|&(_, space, r)| (space, r)).collect();
        if self.mmconfig && !mmconfig {
            ranges.push((Space::Memory, PCI_CONFIG));
        }
        if !ranges.is_empty() {
            // This waits for accesses that still use the old places. Only then can
            // the addresses be used for something else.
            editor.remove(ranges)?;
        }

        let mut refused = false;
        let mut moved = Vec::new();
        let mut devices = Vec::new();
        for (id, space, range) in next.visible_only_here(&self.placement) {
            let function = find(id);
            match function.attach_bar(id.bar, range, operations) {
                Ok(()) => {
                    let function = Arc::clone(function);
                    devices.push((space, range, Arc::new(BarDevice { function, id }) as _));
                    if moved.last() != Some(&id.slot) {
                        moved.push(id.slot);
                    }
                }
                Err(error) => {
                    refused = true;
                    next.set_failed(id);
                    self.failures.push((id, error));
                }
            }
        }
        if mmconfig && !self.mmconfig {
            let device = Arc::new(Mmconfig(Arc::clone(&self.root)));
            devices.push((Space::Memory, PCI_CONFIG, device as _));
        }
        if !devices.is_empty() {
            match editor.insert(devices) {
                Err(BusError::StillInUse) => return Err(UpdateError::StillInUse),
                result => {
                    result.expect("visible BARs do not overlap, and nothing else is in the windows")
                }
            }
        }
        self.placement = next;
        self.mmconfig = mmconfig;
        Ok(Replaced { moved, refused })
    }
}

fn find<'a>(functions: &[Decoded<'a>], slot: PciSlot) -> &'a Arc<dyn PciFunction> {
    let found = functions.iter().find(|f| f.slot == slot);
    found
        .expect("a function has no visible BAR before it is added or after it is removed")
        .function
}

/// Tells the functions that their BARs respond at new addresses.
fn bars_attached(functions: &[Decoded], replaced: &Replaced) {
    for &slot in &replaced.moved {
        find(functions, slot).bars_attached();
    }
}

/// The functions of the device behind this root port.
fn functions_behind(list: &List, port: u8) -> impl Iterator<Item = Decoded<'_>> {
    let is_behind = move |f: &Decoded| f.slot != port.into() && f.slot.device() == port;
    list.decoded().filter(is_behind)
}

/// All functions with what their registers say now.
fn functions(list: &List) -> Vec<Decoded<'_>> {
    list.decoded().collect()
}

fn register(function: &dyn PciFunction, offset: usize) -> u32 {
    let mut data = [0; 4];
    function.config_read(offset, &mut data);
    u32::from_le_bytes(data)
}

/// The windows of a bridge, also while they are disabled.
fn windows_in_registers(bridge: &dyn PciFunction) -> BridgeWindows {
    let registers = std::array::from_fn(|i| register(bridge, BRIDGE_WINDOWS + i * 4));
    BridgeWindows::of_registers(registers)
}

/// The address of a BAR, also while it is disabled.
fn address_in_registers(function: &dyn PciFunction, index: usize, bar: Bar) -> u64 {
    let register = |index: usize| u64::from(register(function, BARS + index * 4));
    let high = match bar.kind {
        BarKind::Memory64 { .. } => register(index + 1),
        BarKind::Memory32 | BarKind::Ports => 0,
    };
    (high << 32 | register(index)) & !(bar.size - 1)
}

/// Where the BARs belong after `previous`.
fn placement_now(functions: &[Decoded], map: &AddressMap, previous: &Placement) -> Placement {
    let windows = map.pci_windows();
    let memory: Vec<_> = windows
        .memory_32
        .into_iter()
        .chain(windows.memory_64)
        .collect();
    let ports = [windows.ports];
    place(&wanted(functions, &memory, &ports), previous)
}

/// Where [`PciLayout::restore`] will place the BARs of functions with restored registers. This
/// is `saved` again if that is possible (S-E6).
pub(crate) fn placement_after_restore(
    root: &PciRoot,
    map: &AddressMap,
    saved: &Placement,
) -> Placement {
    placement_now(&functions(&root.list()), map, saved)
}

/// The enabled BARs of all functions. Behind a root port, a BAR of any kind can be in each window
/// of the port, as far as that is in a window of the VM (S-E4).
fn wanted<'a>(
    functions: &[Decoded],
    memory: &'a [AddressRange],
    ports: &'a [AddressRange],
) -> Vec<Wanted<'a>> {
    let mut wanted = Vec::new();
    for Decoded {
        slot,
        decoding,
        behind,
        ..
    } in functions
    {
        let memory = match behind {
            None => Cow::Borrowed(memory),
            Some(port) => {
                let parts = port.iter().flat_map(|window| {
                    let part = move |range: &AddressRange| range.intersection(window);
                    memory.iter().filter_map(part)
                });
                parts.collect()
            }
        };
        for (index, bar) in (0..).zip(decoding.bars) {
            if let Some((bar, Some(address))) = bar {
                wanted.push(Wanted {
                    id: BarId {
                        slot: *slot,
                        bar: index,
                    },
                    space: bar.space(),
                    address,
                    size: bar.size,
                    windows: match bar.space() {
                        Space::Memory => memory.clone(),
                        // No port passes them on, and no function behind one has such a BAR.
                        Space::Ports if behind.is_some() => Cow::default(),
                        Space::Ports => Cow::Borrowed(ports),
                    },
                });
            }
        }
    }
    wanted
}

/// Connects a visible BAR to its function.
struct BarDevice {
    function: Arc<dyn PciFunction>,
    id: BarId,
}

impl Device for BarDevice {
    fn read(&self, offset: u64, data: &mut [u8]) -> Option<ConfigChange> {
        let change = self.function.bar_read(self.id.bar, offset, data)?;
        Some(change.asked_by(self.id.slot))
    }

    fn write(&self, offset: u64, data: &[u8]) -> Option<ConfigChange> {
        let change = self.function.bar_write(self.id.bar, offset, data)?;
        Some(change.asked_by(self.id.slot))
    }
}

impl fmt::Debug for PciLayout {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PciLayout")
            .field("placement", &self.placement)
            .field("mmconfig", &self.mmconfig)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Mutex, MutexGuard};
    use std::time::Instant;

    use super::*;
    use crate::bus::{Bus, DeviceBus};
    use crate::config_space::{Bar, BarKind, ConfigSpace, Identity};
    use crate::host_work::{IoCompletion, StopCompletion};

    const LOW: u64 = 0xc000_0000;
    const SIZE: u64 = 0x1000;
    /// Slow operations of a call, all different.
    const ATTACH: u32 = 3;
    const DETACH: u32 = 2;
    const REFUSED: u32 = 100;
    const BUS_MASTER_ON: u32 = 1000;
    const BUS_MASTER_OFF: u32 = 10_000;

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Call {
        /// Slot, index of the BAR, address.
        Attach(u8, u8, u64),
        Detach(u8, u8, u64),
        Attached(u8),
        BusMaster(u8, bool),
    }
    use Call::{Attach, Attached, BusMaster, Detach};

    /// What the functions were asked to do, and what the host will refuse.
    #[derive(Default)]
    struct Host {
        calls: Vec<Call>,
        refuse_attach: Vec<u64>,
        refuse_detach: bool,
        /// Used to see which devices respond during a call.
        bus: Option<DeviceBus>,
        responding: Vec<(Call, Vec<u8>)>,
        /// I/O that is still in flight.
        io: Vec<IoCompletion>,
    }

    /// The second BAR of each function.
    const OTHER: u8 = 2;

    /// A function with two BARs, which read as the slot plus 16 times the index.
    struct Fake {
        slot: u8,
        space: Mutex<ConfigSpace>,
        host: Arc<Mutex<Host>>,
    }

    impl Fake {
        fn record(&self, call: Call) -> MutexGuard<'_, Host> {
            let mut host = self.host.lock().unwrap();
            if let Some(bus) = &host.bus {
                let responding = [LOW, LOW + SIZE].map(|address| {
                    let mut data = [0xff];
                    let _ = bus.mmio_read(address, &mut data);
                    data[0]
                });
                host.responding.push((call.clone(), responding.to_vec()));
            }
            host.calls.push(call);
            host
        }
    }

    impl PciFunction for Fake {
        fn config_read(&self, offset: usize, data: &mut [u8]) {
            self.space.lock().unwrap().read(offset, data);
        }
        fn config_write(&self, offset: usize, data: &[u8]) -> Option<ConfigChange> {
            self.space.lock().unwrap().write(offset, data)
        }
        fn decoding(&self) -> crate::config_space::Decoding {
            self.space.lock().unwrap().decoding()
        }
        fn bar_read(&self, bar: u8, _: u64, data: &mut [u8]) -> Option<ConfigChange> {
            data.fill(self.slot + bar * 16);
            None
        }
        fn bar_write(&self, bar: u8, _: u64, data: &[u8]) -> Option<ConfigChange> {
            assert_eq!(data, [bar]);
            Some(ConfigChange::UpdatePci(None))
        }
        fn attach_bar(
            &self,
            bar: u8,
            range: AddressRange,
            operations: &mut SlowOperations,
        ) -> io::Result<()> {
            assert_eq!(range.len(), SIZE);
            let host = self.record(Attach(self.slot, bar, range.start()));
            if host.refuse_attach.contains(&range.start()) {
                operations.add(REFUSED);
                return Err(io::Error::from_raw_os_error(libc::ENOSPC));
            }
            operations.add(ATTACH);
            Ok(())
        }
        fn detach_bar(
            &self,
            bar: u8,
            range: AddressRange,
            operations: &mut SlowOperations,
        ) -> io::Result<()> {
            assert_eq!(range.len(), SIZE);
            let host = self.record(Detach(self.slot, bar, range.start()));
            if host.refuse_detach {
                return Err(io::Error::from_raw_os_error(libc::EIO));
            }
            operations.add(DETACH);
            Ok(())
        }
        fn bars_attached(&self) {
            drop(self.record(Attached(self.slot)));
        }
        fn bus_master_enabled(&self, operations: &mut SlowOperations) {
            drop(self.record(BusMaster(self.slot, true)));
            operations.add(BUS_MASTER_ON);
        }
        fn bus_master_disabled(&self, operations: &mut SlowOperations, io: IoCompletion) {
            self.record(BusMaster(self.slot, false)).io.push(io);
            operations.add(BUS_MASTER_OFF);
        }

        fn stop(&self, stopped: StopCompletion) {
            stopped.complete();
        }

        fn resume(&self, _: &mut SlowOperations) {}

        fn oldest_io(&self) -> Option<Instant> {
            None
        }
    }

    struct Machine {
        functions: Vec<Arc<Fake>>,
        host: Arc<Mutex<Host>>,
        bus: DeviceBus,
        editor: BusEditor,
    }

    impl Machine {
        /// Two functions, in slots 1 and 2.
        fn new() -> Self {
            let host = Arc::<Mutex<Host>>::default();
            let mut root = PciRoot::new();
            let functions: Vec<_> = [1, 2]
                .map(|slot| {
                    let mut space = ConfigSpace::new(&Identity::default());
                    let kind = BarKind::Memory64 { prefetchable: true };
                    for index in [0, OTHER] {
                        space.add_bar(index, Bar { kind, size: SIZE });
                    }
                    let function = Arc::new(Fake {
                        slot,
                        space: Mutex::new(space),
                        host: Arc::clone(&host),
                    });
                    root.add(slot, Arc::<Fake>::clone(&function)).unwrap();
                    function
                })
                .into();
            let (bus, mut editor) = DeviceBus::new(AddressMap::direct_boot(2 << 20, 46).unwrap());
            root.attach(&mut editor).unwrap();
            Self {
                functions,
                host,
                bus,
                editor,
            }
        }

        fn update(&mut self) -> Result<HostWork, UpdateError> {
            let mut layout = self.editor.pci.take().unwrap();
            let mut work = HostWork::without_control();
            let result = layout.update(&mut self.editor, &mut work);
            self.editor.pci = Some(layout);
            result.map(|()| work)
        }

        /// Updates, and returns the calls and the number of operations.
        fn calls(&mut self) -> (Vec<Call>, u32) {
            let operations = self.update().unwrap().operations.count();
            let calls = std::mem::take(&mut self.host.lock().unwrap().calls);
            (calls, operations)
        }

        fn write_address(&self, slot: u8, bar: u8, address: u64) {
            let function = &self.functions[usize::from(slot) - 1];
            let register = 0x10 + usize::from(bar) * 4;
            let [low, high] = [address as u32, (address >> 32) as u32];
            let _ = function.config_write(register, &low.to_le_bytes());
            let _ = function.config_write(register + 4, &high.to_le_bytes());
        }

        /// Sets the command and the address of the first BAR of a function, and returns
        /// the calls that an update makes and the number of operations.
        fn set(&mut self, slot: u8, command: u8, address: u64) -> (Vec<Call>, u32) {
            let function = &self.functions[usize::from(slot) - 1];
            let _ = function.config_write(0x04, &[command]);
            self.write_address(slot, 0, address);
            self.calls()
        }

        fn read(&self, address: u64) -> u8 {
            let mut data = [0xff];
            assert_eq!(self.bus.mmio_read(address, &mut data), None);
            data[0]
        }

        fn hidden(&self) -> Vec<BarId> {
            self.editor.pci.as_ref().unwrap().hidden().collect()
        }

        fn failures(&mut self) -> Vec<PciSlot> {
            let failures = self.editor.pci.as_mut().unwrap().take_failures();
            failures.iter().map(|(id, _)| id.slot).collect()
        }
    }

    const MEMORY: u8 = 0b010;

    #[test]
    fn bars_leave_before_others_arrive() {
        let mut machine = Machine::new();
        let (a, b) = (LOW, LOW + SIZE);
        assert_eq!(
            machine.set(1, MEMORY, a),
            (vec![Attach(1, 0, a), Attached(1)], 3)
        );
        assert_eq!(
            machine.set(2, MEMORY, b),
            (vec![Attach(2, 0, b), Attached(2)], 3)
        );
        assert_eq!(machine.set(1, MEMORY, b), (vec![Detach(1, 0, a)], 2));
        assert_eq!((machine.read(a), machine.read(b)), (0xff, 2));

        // Moving the second BAR also makes the first appear.
        machine.host.lock().unwrap().bus = Some(machine.bus.clone());
        let calls = [
            Detach(2, 0, b),
            Attach(1, 0, b),
            Attach(2, 0, a),
            Attached(1),
            Attached(2),
        ];
        assert_eq!(machine.set(2, MEMORY, a), (calls.to_vec(), 8));
        assert_eq!((machine.read(a), machine.read(b)), (2, 1));
        // The old place is free before any host resource is registered for a new one,
        // and both BARs respond before the devices look for missed notifications.
        let seen = std::mem::take(&mut machine.host.lock().unwrap().responding);
        let seen: Vec<_> = seen.iter().map(|(_, r)| &r[..]).collect();
        assert_eq!(
            seen,
            [
                &[0xff, 2][..],
                &[0xff, 0xff],
                &[0xff, 0xff],
                &[2, 1],
                &[2, 1]
            ]
        );
        assert_eq!(machine.set(2, MEMORY, a), (vec![], 0), "nothing changes");
        assert_eq!(machine.set(2, 0, a), (vec![Detach(2, 0, a)], 2));
        assert_eq!((machine.read(a), machine.read(b)), (0xff, 1));
    }

    #[test]
    fn each_bar_is_passed_with_its_index() {
        let mut machine = Machine::new();
        let at = |n| LOW + n * SIZE;
        for (slot, bar, n) in [(1, 0, 0), (1, OTHER, 1), (2, 0, 2), (2, OTHER, 3)] {
            machine.write_address(slot, bar, at(n));
        }
        for function in &machine.functions {
            let _ = function.config_write(0x04, &[MEMORY]);
        }
        // Each device looks at its queues once, whatever the number of its BARs is.
        let calls = [
            Attach(1, 0, at(0)),
            Attach(1, OTHER, at(1)),
            Attach(2, 0, at(2)),
            Attach(2, OTHER, at(3)),
            Attached(1),
            Attached(2),
        ];
        assert_eq!(machine.calls(), (calls.to_vec(), 4 * ATTACH));
        let values = [0, 1, 2, 3].map(|n| machine.read(at(n)));
        assert_eq!(values, [1, 0x21, 2, 0x22]);
        // A write reaches the same BAR, and the change says who asks.
        for (n, bar, slot) in [(0, 0, 1), (1, OTHER, 1), (2, 0, 2), (3, OTHER, 2)] {
            let change = machine.bus.mmio_write(at(n), &[bar]);
            assert_eq!(change, Some(ConfigChange::UpdatePci(Some(slot.into()))));
        }

        // Only one BAR moves.
        machine.write_address(1, OTHER, at(4));
        let calls = [
            Detach(1, OTHER, at(1)),
            Attach(1, OTHER, at(4)),
            Attached(1),
        ];
        assert_eq!(machine.calls(), (calls.to_vec(), DETACH + ATTACH));
        assert_eq!((machine.read(at(0)), machine.read(at(4))), (1, 0x21));
        let calls = [Detach(1, 0, at(0)), Detach(1, OTHER, at(4))];
        assert_eq!(machine.set(1, 0, 0), (calls.to_vec(), 2 * DETACH));
    }

    /// A refusal costs as much as the device did before it.
    #[test]
    fn a_refused_bar_counts_and_is_not_hidden() {
        let mut machine = Machine::new();
        machine.set(1, MEMORY, LOW);
        assert_eq!(
            machine.hidden(),
            [BarId {
                slot: 1.into(),
                bar: OTHER
            }]
        );
        machine.host.lock().unwrap().refuse_attach = vec![LOW + 2 * SIZE];
        machine.write_address(1, OTHER, LOW + 2 * SIZE);
        let (calls, operations) = machine.set(1, MEMORY, LOW + SIZE);
        assert_eq!(
            calls,
            [
                Detach(1, 0, LOW),
                Attach(1, 0, LOW + SIZE),
                Attach(1, OTHER, LOW + 2 * SIZE),
                Attached(1)
            ]
        );
        assert_eq!(operations, DETACH + ATTACH + REFUSED);
        assert_eq!(machine.failures(), [1].map(PciSlot::from));
        assert_eq!(machine.hidden(), []);
        // Nor is it later, while it is still refused.
        assert_eq!(machine.calls(), (vec![], 0));
        assert_eq!(machine.hidden(), []);
    }

    #[test]
    fn a_refused_bar_stays_away_and_makes_room() {
        let mut machine = Machine::new();
        machine.set(2, MEMORY, LOW + SIZE);
        machine.set(1, MEMORY, LOW + SIZE);
        // The first BAR now waits for this place. The second cannot use its new one.
        machine.host.lock().unwrap().refuse_attach = vec![LOW + SIZE];
        let (calls, _) = machine.set(2, MEMORY, LOW);
        assert_eq!(
            calls,
            [
                Detach(2, 0, LOW + SIZE),
                Attach(1, 0, LOW + SIZE),
                Attach(2, 0, LOW),
                Attached(2)
            ]
        );
        assert_eq!(machine.failures(), [1].map(PciSlot::from));
        assert_eq!((machine.read(LOW), machine.read(LOW + SIZE)), (2, 0xff));
        // The registers still have the address, and it is not tried again.
        assert_eq!(
            machine.functions[0].decoding().bars[0].unwrap().1,
            Some(LOW + SIZE)
        );
        assert_eq!(machine.set(1, MEMORY, LOW + SIZE), (vec![], 0));
        assert_eq!(machine.failures(), []);

        // Another BAR gets the place of one that is refused in the same update.
        let mut machine = Machine::new();
        let function = &machine.functions[1];
        for (offset, data) in [(0x04, u32::from(MEMORY)), (0x10, LOW as u32)] {
            let _ = function.config_write(offset, &data.to_le_bytes());
        }
        machine.host.lock().unwrap().refuse_attach = vec![LOW];
        let (calls, _) = machine.set(1, MEMORY, LOW);
        assert_eq!(calls, [Attach(1, 0, LOW), Attach(2, 0, LOW)]);
        assert_eq!(machine.failures(), [1, 2].map(PciSlot::from));
        // A new address is tried.
        let next = LOW + SIZE;
        assert_eq!(
            machine.set(1, MEMORY, next).0,
            [Attach(1, 0, next), Attached(1)]
        );
        assert_eq!(machine.read(next), 1);
    }

    #[test]
    fn a_bar_that_cannot_be_removed_is_an_error() {
        let mut machine = Machine::new();
        machine.set(1, MEMORY, LOW);
        machine.host.lock().unwrap().refuse_detach = true;
        let _ = machine.functions[0].config_write(0x04, &[0]);
        let Err(UpdateError::NotDetached { bar, error }) = machine.update() else {
            panic!("the BAR was removed");
        };
        assert_eq!((bar.slot, bar.bar), (1.into(), 0));
        assert_eq!(error.raw_os_error(), Some(libc::EIO));
    }

    #[test]
    fn functions_learn_about_their_bus_master_bit() {
        const BUS_MASTER: u8 = 0b100;
        let mut machine = Machine::new();
        let on = |slot| BusMaster(slot, true);
        // A device starts to work only after its BAR responds, and stops before it goes.
        let calls = [Attach(1, 0, LOW), Attached(1), on(1)];
        assert_eq!(machine.set(1, BUS_MASTER | MEMORY, LOW).0, calls);
        assert_eq!(machine.set(2, BUS_MASTER, 0).0, [on(2)]);
        assert_eq!(machine.set(2, BUS_MASTER, 0).0, []);
        let calls = [BusMaster(1, false), Detach(1, 0, LOW)];
        assert_eq!(machine.set(1, 0, LOW).0, calls);
        assert_eq!(machine.set(1, BUS_MASTER, LOW).0, [on(1)]);
    }

    /// The guest can write several times before an update.
    #[test]
    fn functions_learn_about_every_stop_of_the_bus_master() {
        const ON: u8 = 0b100;
        let mut machine = Machine::new();
        let mut calls = |commands: &[u8]| {
            for command in commands {
                let _ = machine.functions[0].config_write(0x04, &[*command]);
            }
            machine.calls().0
        };
        let [on, off] = [true, false].map(|on| BusMaster(1, on));
        // The function never knew that it was allowed to begin, so it has no I/O.
        assert_eq!(calls(&[ON, 0]), []);
        assert_eq!(calls(&[ON, 0, ON]), std::slice::from_ref(&on));
        // One call is enough for any number of stops.
        assert_eq!(calls(&[0, ON]), [off.clone(), on.clone()]);
        assert_eq!(calls(&[0, ON, 0, ON]), [off.clone(), on]);
        assert_eq!(calls(&[0, ON, 0]), [off]);
        assert_eq!(calls(&[0]), []);
    }

    #[test]
    fn turning_a_bus_master_off_waits_for_its_io() {
        let mut machine = Machine::new();
        let command = |machine: &Machine, value| {
            for function in &machine.functions {
                let _ = function.config_write(0x04, &[value]);
            }
        };
        command(&machine, 0b100);
        let work = machine.update().unwrap();
        assert!(work.io.is_empty());
        assert_eq!(work.operations.count(), 2 * BUS_MASTER_ON);
        command(&machine, 0);
        let work = machine.update().unwrap();
        assert_eq!(work.operations.count(), 2 * BUS_MASTER_OFF);
        let state = || work.io.iter().map(|io| (io.slot.device(), io.is_done()));
        assert!(state().eq([(1, false), (2, false)]));
        let mut in_flight = std::mem::take(&mut machine.host.lock().unwrap().io);
        in_flight.remove(1).complete();
        assert!(state().eq([(1, false), (2, true)]));
        // A device that drops this value has not finished its I/O.
        drop(in_flight);
        assert!(state().eq([(1, false), (2, true)]));
    }
}
