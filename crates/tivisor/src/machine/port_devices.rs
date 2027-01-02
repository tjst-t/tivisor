//! The devices behind the ports for hotplug: whoever asks for one, and the VMs that get them
//! (chapters 3, 4 and 6 in `07-hotplug.md`).
//!
//! What is behind each port is in [`devices::Ports`], with the lock of the machine. This passes on what it
//! decides:
//!
//! - The thread `hotplug-check` checks the file of a new device and locks it. Its result takes the lock.
//! - The control thread creates and shows a device, or asks the guest to give one back. It looks whenever
//!   somebody tells it that there is something to begin ([`State::look_at_changes`]).
//! - The thread that creates the VMs chooses the devices of each one, right before it creates them
//!   ([`Shared::choose_devices`]).
//! - The thread `hotplug` counts the time that the guest takes, and cleans up what comes back.
//!
//! **The order of the locks** is: the machine, then one of these: the jobs of the operator (in a
//! [`Listener`]), the power management and then the registers for hotplug, the names, the jobs of the thread
//! `hotplug`, the states of the threads of the vCPUs, the list of the disks that have failed
//! ([`FailedWrites`](super::FailedWrites)), the events that come late. Nobody takes the one of the machine
//! with one of them.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::{Arc, Weak, mpsc};
use std::time::{Duration, Instant};

use super::devices::{
    self, Cancel, Cause, Failure, Holder, Listener, NotCreated, Part, Refusal, Unused, UnusedDevice,
};
use super::{Action, DeviceError, Machine, MachineHandle, OperationError, Phase, Shared, State};
use crate::address_map::PciWindows;
use crate::bars::{self, BarsDoNotFit, Requirements};
use crate::control::{FromEndedVm, IO_TIMEOUT, MayDetach};
use crate::device_files::DeviceFiles;
use crate::device_names::{DeviceId, DeviceNames};
use crate::hotplug::{
    Change, Check, Cleaner, Flushed, Gone, LostWrites, NewDevice, NotBegun, NotMade, NotReady,
    PortDevice, PortInUse, Ports, ReadyDevice, Removed, RemovedDevice, Wanted,
};
use crate::hotplug_registers::HotplugRegisters;
use crate::pci::{NotBehindPort, PciFunction, PciRoot, PciSlot, SlotUnavailable};
use crate::root_port::HotplugPortState;
use crate::virtio::OffloadLimit;
use crate::vm::Vm;

/// A VM that is reset counts at least this much of the time of its guest, if it has run at all. Otherwise a
/// guest that resets itself all the time could delay the end of a job for much longer.
const LEAST_PER_VM: Duration = Duration::from_secs(1);

/// Somebody looks at the time of a guest that has a limit about every 0.1 s. If nobody could do that for longer
/// than this, the host did not run the process, and so not the guest either, or hardly. The rest does not
/// count, because the guest could do nothing in it.
const MOST_AT_ONCE: Duration = Duration::from_secs(1);

/// The ports for hotplug of a machine, and what is behind them at the start. After that, a machine gets its
/// devices only from here, never from [`AddDevices`](super::AddDevices), which would keep their files open.
#[derive(Default)]
pub(crate) struct HotplugConfig {
    /// Each port once, or there is no machine. The name of the device is in `names` already.
    pub(crate) ports: Vec<(u8, Option<PortDevice>)>,
    /// Has the files of all devices of the process.
    pub(crate) files: DeviceFiles,
    pub(crate) names: DeviceNames,
}

/// What [`State`] knows about the ports of a [`HotplugConfig`].
#[derive(Default)]
pub(super) struct HotplugState {
    ports: devices::Ports<PortDevice, Removed>,
    /// Those whose result somebody wants, by the number of the addition.
    checks: BTreeMap<u64, Check>,
    files: DeviceFiles,
    names: DeviceNames,
    /// For a [`Listener`] or a job that needs the machine later.
    machine: Weak<Shared>,
    /// The thread `hotplug`. `None` if there is no port.
    cleaner: Weak<Cleaner>,
    clock: RunClock,
    /// The one of all network interfaces of the process, as soon as there is one. A VM does not accept two
    /// (D-28). So whatever passes the comparison with this also fits into all VMs after this one: what they
    /// have besides is the same in each.
    limit: Option<OffloadLimit>,
    /// Whether the thread `hotplug` looks at the clock.
    is_watched: bool,
    /// Of the newest VM. They keep nothing else of it.
    registers: Option<Arc<HotplugRegisters>>,
    /// The ports in the `bootorder` of the newest VM.
    boot_order: BTreeSet<u8>,
    /// What needs addresses in each VM besides the devices in `ports`, and where there are some. `None`
    /// before the first VM is complete.
    pub(super) addresses: Option<(Requirements, PciWindows)>,
}

/// What one VM gets behind its ports.
pub(super) struct PortsOfVm {
    ports: Vec<(u8, Option<Arc<PortDevice>>)>,
    /// The ports whose place the `bootorder` must not name.
    not_in_boot_order: Vec<u8>,
}

/// Counts for how long a guest can have run, also over resets. Between two looks, this is never more than
/// [`MOST_AT_ONCE`].
#[derive(Debug, Default)]
struct RunClock {
    running_since: Option<Instant>,
    /// Of this VM until then.
    ran: Duration,
    /// Of all VMs, that nobody has taken yet, without the time since `running_since`.
    untaken: Duration,
}

impl RunClock {
    fn start(&mut self, now: Instant) {
        self.running_since.get_or_insert(now);
    }

    fn stop(&mut self, now: Instant) {
        if let Some(since) = self.running_since.take() {
            self.add(now.saturating_duration_since(since));
        }
    }

    fn add(&mut self, time: Duration) {
        let time = time.min(MOST_AT_ONCE);
        self.ran += time;
        self.untaken += time;
    }

    /// The VM is over.
    fn vm_has_ended(&mut self, now: Instant) {
        let has_run = self.running_since.is_some() || !self.ran.is_zero();
        self.stop(now);
        if has_run {
            self.untaken += LEAST_PER_VM.saturating_sub(self.ran);
        }
        self.ran = Duration::ZERO;
    }

    /// The time since the last call.
    fn take(&mut self, now: Instant) -> Duration {
        if let Some(since) = &mut self.running_since {
            let time = now.saturating_duration_since(std::mem::replace(since, now));
            self.add(time);
        }
        std::mem::take(&mut self.untaken)
    }
}

impl HotplugState {
    pub(super) fn new(config: HotplugConfig) -> Result<Self, NotBehindPort> {
        let ports = devices::Ports::new(config.ports)
            .map_err(|port| NotBehindPort::Port(SlotUnavailable(port)))?;
        let limit = ports
            .devices()
            .find_map(|(_, device)| device.ready.offload_limit().cloned());
        Ok(Self {
            ports,
            limit,
            files: config.files,
            names: config.names,
            ..Self::default()
        })
    }

    /// For a VM that continues from saved data, after [`Self::choose_first`]: it still has what its guest was
    /// asked to give back.
    pub(super) fn restore(&mut self, ports: impl IntoIterator<Item = (u8, HotplugPortState)>) {
        for (port, state) in ports {
            let leaves = state.is_removing && !state.is_kept;
            self.ports
                .set_restored(port, leaves, state.leaves_boot_order);
        }
    }

    /// What the first VM gets. Nothing has to leave there.
    pub(super) fn choose_first(&mut self) -> PortsOfVm {
        let next = self.ports.next_vm();
        debug_assert!(next.leaving.is_empty(), "nobody has asked for that");
        PortsOfVm::new(&self.ports, next.devices)
    }

    /// As [`devices::Ports::look`], at this time.
    fn look(&mut self, is_held: bool, guest_is_ready: bool) -> bool {
        self.ports_of_now().look(is_held, guest_is_ready)
    }

    /// As [`devices::Ports::begin`], at this time.
    fn begin(&mut self, is_held: bool, guest_is_ready: bool) -> Vec<devices::Begin<PortDevice>> {
        self.ports_of_now().begin(is_held, guest_is_ready)
    }

    /// As [`devices::Ports::next_vm`], at this time.
    fn next_vm(&mut self) -> devices::Next<PortDevice> {
        self.ports_of_now().next_vm()
    }

    /// As [`devices::Ports::request_removal`], at this time.
    fn request_removal(
        &mut self,
        port: u8,
        is_forced: bool,
        limit: Duration,
        listener: Listener<Removed>,
        is_held: bool,
    ) -> Result<(u64, Option<UnusedDevice<PortDevice>>), Refusal> {
        let ports = self.ports_of_now();
        ports.request_removal(port, is_forced, limit, listener, is_held)
    }

    /// Takes the checks back whose result nobody wants any more, so that they change nothing of their file
    /// if that is still possible. Call this after everything that can end an addition.
    fn cancel_checks(&mut self) {
        let ports = &self.ports;
        self.checks.retain(|number, check| {
            let is_wanted = ports.is_checking(*number);
            if !is_wanted {
                // This has no effect on one that has ended.
                check.cancel();
            }
            is_wanted
        });
    }

    /// The ports, after all jobs have got the time of the guest until now. Use this before a job can begin to
    /// wait for the guest. So none gets the time before that, and no time is lost, however often this
    /// changes.
    fn ports_of_now(&mut self) -> &mut devices::Ports<PortDevice, Removed> {
        let time = self.clock.take(Instant::now());
        self.ports.vm_ran(time);
        &mut self.ports
    }

    pub(super) fn has(&self, port: u8) -> bool {
        self.ports.slots().any(|other| other == port)
    }

    /// Whether the VM can have this device too, behind this port. Everything that depends on the other
    /// devices is checked here, so that no later VM fails because of it.
    pub(super) fn check_device(&mut self, port: u8, ready: &ReadyDevice) -> Result<(), NotCreated> {
        let addresses = self.check_addresses(port);
        addresses.map_err(|e| Cause::NoRoom.with(e))?;
        if let Some(new) = ready.offload_limit() {
            let limit = self.limit.get_or_insert_with(|| new.clone());
            if !limit.is_same(new) {
                return Err(Cause::Unusable.with("it has not the limit of the other interfaces"));
            }
        }
        Ok(())
    }

    /// Whether all of this fits into the next VM, together with what is there or comes (S-F4).
    fn check_addresses(&self, new: u8) -> Result<(), BarsDoNotFit> {
        let Some((others, windows)) = &self.addresses else {
            return Ok(());
        };
        let mut needs = others.clone();
        let ports = self.ports.devices().map(|(port, _)| port);
        for port in ports.chain([new]) {
            needs.bars.extend(ReadyDevice::bars(port));
        }
        bars::assign(&needs, windows).map(drop)
    }
}

impl PortsOfVm {
    fn new(
        ports: &devices::Ports<PortDevice, Removed>,
        devices: Vec<(u8, Arc<PortDevice>)>,
    ) -> Self {
        let mut devices = devices.into_iter().peekable();
        let all = ports.slots().map(|port| {
            let device = devices.next_if(|(other, _)| *other == port);
            (port, device.map(|(_, device)| device))
        });
        Self {
            ports: all.collect(),
            not_in_boot_order: ports
                .slots()
                .filter(|port| !ports.can_be_in_boot_order(*port))
                .collect(),
        }
    }

    /// Creates the ports of a new VM and the devices behind them, after all others.
    pub(super) fn add_to(&self, vm: &Vm, root: &mut PciRoot) -> Result<(), DeviceError> {
        for (port, device) in &self.ports {
            let mut functions: Vec<Arc<dyn PciFunction>> = Vec::new();
            if let Some(device) = device {
                functions.push(device.connect(vm)?);
            }
            root.add_hotplug_port(*port, functions)?;
        }
        Ok(())
    }

    /// Whether the `bootorder` may name this place. Another device there must not take the place of a disk
    /// that has gone (3.3).
    pub(super) fn may_boot_from(&self, slot: PciSlot) -> bool {
        slot.function().is_none() || !self.not_in_boot_order.contains(&slot.device())
    }
}

/// Why a change is not even begun.
#[derive(Debug)]
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "the jobs that ask for changes come later")
)]
pub(crate) enum NotRequested {
    /// There is no VM that could get it, or it is not complete yet.
    Vm(OperationError),
    Port(Refusal),
    /// The maximum number of checks goes on.
    TooManyChecks,
    /// The process was not started for devices of this kind.
    NotAllowed,
    /// The disk keeps writes that have failed. They would be lost.
    HasFailedWrites,
}

impl State {
    /// The devices belong to this machine, which has the thread for them. Called before the first VM runs.
    pub(super) fn set_hotplug(&mut self, mut hotplug: HotplugState, machine: Weak<Shared>) {
        hotplug.machine = machine;
        self.hotplug = hotplug;
    }

    /// The vCPUs of this VM may begin, or it stays paused. From now on, it has its devices.
    pub(super) fn vm_has_devices(&mut self) {
        let hotplug = &mut self.hotplug;
        for (port, device) in hotplug.ports.vm_begins() {
            let slot = PciSlot::behind_port(port, 0);
            hotplug.names.add_reserved(slot, device.name.clone());
        }
    }

    /// Whether the guest of this VM was once ready for devices that come and go.
    fn guest_was_ready(&self) -> bool {
        let registers = self.hotplug.registers.as_ref();
        registers.is_some_and(|registers| registers.guest_was_ready())
    }

    /// Corrects what the jobs wait for. Returns whether the control thread can begin something.
    pub(super) fn look_at_ports(&mut self) -> bool {
        let (is_held, is_ready) = (self.holds_changes(), self.guest_was_ready());
        let can_begin = self.hotplug.look(is_held, is_ready);
        self.watch_guest();
        can_begin
    }

    pub(super) fn guest_runs(&mut self) {
        self.hotplug.clock.start(Instant::now());
        self.watch_guest();
    }

    /// The vCPUs have to pause. The time until they do still counts for a guest that runs: this can only be
    /// a little too short.
    pub(super) fn guest_stops(&mut self) {
        self.hotplug.clock.stop(Instant::now());
    }

    pub(super) fn guest_has_ended(&mut self) {
        self.hotplug.clock.vm_has_ended(Instant::now());
    }

    pub(super) fn running_vm(&self) -> Option<Arc<Vm>> {
        match &self.phase {
            Phase::Running { source, .. } => Some(Arc::clone(&source.vm)),
            _ => None,
        }
    }

    /// What was behind this port has gone, if there is such a port.
    pub(super) fn has_gone(&mut self, port: u8, gone: Gone) {
        let (part, removed) = match gone {
            Gone::Device(removed) => (Part::Device, removed),
            Gone::Files(removed) => (Part::Files, removed),
        };
        if !self.hotplug.has(port) {
            if part == Part::Device {
                self.gone_devices.add(port);
            }
            return;
        }
        if self.hotplug.ports.is_last_part(port, part) {
            self.port_becomes_free(port);
        }
        let ports = &mut self.hotplug.ports;
        match part {
            Part::Device => _ = ports.destroyed(port, removed),
            Part::Files => ports.files_closed(port, removed),
        }
    }

    /// Call this first, so that nobody who knows the result finds the old name, and before anybody can put the
    /// next device there.
    fn port_becomes_free(&mut self, port: u8) {
        self.gone_devices.add(port);
        self.hotplug.names.remove(PciSlot::behind_port(port, 0));
    }

    /// As [`devices::Ports::closed`].
    pub(super) fn addition_is_closed(&mut self, number: u64, holder: Holder) {
        // No guest has written anything with it.
        let removed = Removed {
            flushed: Flushed::NotNeeded,
            lost: LostWrites::default(),
        };
        self.hotplug.ports.closed(number, holder, removed);
    }

    /// The ports whose device shall not lose its files any more, although the control thread has begun that.
    pub(super) fn canceled_ports(&self) -> BTreeSet<u8> {
        self.hotplug.ports.canceled().collect()
    }

    /// Lets the thread `hotplug` count the time if somebody waits for the guest.
    fn watch_guest(&mut self) {
        let hotplug = &mut self.hotplug;
        if !hotplug.is_watched
            && hotplug.clock.running_since.is_some()
            && hotplug.ports.waits_for_guest()
            && let Some(cleaner) = hotplug.cleaner.upgrade()
        {
            hotplug.is_watched = true;
            cleaner.watch(Weak::clone(&hotplug.machine) as Weak<dyn Ports>);
        }
    }

    /// The ports of all files that the process has or may have, although no VM has their device. Whoever wants
    /// to know whether the files are free has to ask this, and not only [`Changes::with_files`].
    ///
    /// [`Changes::with_files`]: crate::hotplug::Changes::with_files
    pub(super) fn ports_with_files(&self) -> BTreeSet<u8> {
        let mut ports = self.changes.with_files();
        ports.extend(self.hotplug.ports.with_open_additions());
        ports
    }

    /// The VM has failed, so all jobs end, and nobody gets what no guest has seen.
    pub(super) fn ports_have_failed(&mut self) {
        let unused = self.hotplug.ports.vm_failed();
        self.hotplug.cancel_checks();
        self.close_unused(unused);
    }

    /// No other VM follows. This can be called again.
    pub(super) fn ports_end(&mut self) {
        let unused = self.hotplug.ports.vm_ends();
        self.hotplug.cancel_checks();
        self.close_unused(unused);
    }

    pub(super) fn close_unused(&mut self, unused: Unused<PortDevice>) {
        for device in unused {
            self.discard(device.port, Vec::new(), Some(device));
        }
    }

    /// The device was never in a VM. As for a removed one, whoever wants all files waits for its end. But
    /// there is no event if that takes long: another device can be behind the port.
    ///
    /// Only the thread `hotplug` drops it, never this one, which has the lock.
    pub(super) fn discard(
        &mut self,
        port: u8,
        functions: Vec<Arc<dyn PciFunction>>,
        unused: Option<UnusedDevice<PortDevice>>,
    ) {
        let (number, ready) = match unused {
            Some(unused) => (Some(unused.number), Some(unused.device)),
            None => (None, None),
        };
        self.changes.begin_discard(port);
        let machine = Weak::clone(&self.hotplug.machine) as Weak<dyn Ports>;
        let in_use = PortInUse::discarded(port, number, machine);
        let mut device = RemovedDevice::new(functions, Instant::now(), in_use).with_ready(ready);
        device.report_at = None;
        self.clean(device);
    }

    /// The device leaves this port in one of these ways. If it was in the boot order, the next VM does not have
    /// the port there.
    fn take_from_table(
        &mut self,
        port: u8,
        take: impl FnOnce(&mut devices::Ports<PortDevice, Removed>, u8) -> Option<Arc<PortDevice>>,
    ) -> Option<Arc<PortDevice>> {
        let hotplug = &mut self.hotplug;
        let was_in_order =
            hotplug.ports.can_be_in_boot_order(port) && hotplug.boot_order.contains(&port);
        let device = take(&mut hotplug.ports, port)?;
        if was_in_order && let Some(registers) = &hotplug.registers {
            registers.leave_boot_order(port);
        }
        Some(device)
    }

    fn clean(&self, device: RemovedDevice) {
        match self.hotplug.cleaner.upgrade() {
            Some(cleaner) => cleaner.clean(device, mpsc::channel().0),
            // Only a machine that is gone has none, and it has no devices any more. The drop would wait for
            // this lock forever.
            None => {
                debug_assert!(false, "there is no thread for the clean-up");
                std::mem::forget(device);
            }
        }
    }

    /// Whether somebody can ask for a change now. During a reset, the next VM gets it.
    fn check_request(&self) -> Result<(), NotRequested> {
        let now = self.vm_state();
        let result = if !now.allows(Action::Reconfigure) {
            Err(OperationError::NotAllowed(now))
        } else if self.is_last() {
            Err(OperationError::Ended)
        } else if self.hotplug.addresses.is_none() {
            // The first VM is not complete.
            Err(OperationError::Busy)
        } else {
            Ok(())
        };
        result.map_err(NotRequested::Vm)
    }
}

impl Shared {
    /// Chooses what the next VM gets. Call this once for each VM, right before its devices are created. What
    /// it does not get any more is cleaned up meanwhile.
    pub(super) fn choose_devices(self: &Arc<Self>) -> PortsOfVm {
        let mut state = self.lock();
        let freed: Vec<_> = state.hotplug.ports.freed_by_reset().collect();
        for port in freed {
            state.port_becomes_free(port);
        }
        let next = state.hotplug.next_vm();
        for (port, device) in next.leaving {
            // No VM has it, so the change is only the clean-up. But until its end, the file is open.
            state.changes.start(port);
            // Nothing here may drop this, because that takes the lock.
            let in_use = PortInUse::new(port, Arc::downgrade(self) as _);
            let device = RemovedDevice::new(Vec::new(), Instant::now() + IO_TIMEOUT, in_use)
                .with_ready(Some(device));
            state.clean(device);
        }
        PortsOfVm::new(&state.hotplug.ports, next.devices)
    }

    /// The changes that begin now, which the control thread makes.
    pub(super) fn begin_port_changes(self: &Arc<Self>) -> Vec<Change> {
        let mut state = self.lock();
        // Only the control thread of this VM asks, but the VM can be about to end.
        if !state.has_changeable_devices() {
            return Vec::new();
        }
        let (is_held, is_ready) = (state.holds_changes(), state.guest_was_ready());
        let mut new = Vec::new();
        let mut changes = Vec::new();
        for begin in state.hotplug.begin(is_held, is_ready) {
            match begin {
                devices::Begin::Show(port, device) => {
                    // With the lock, so that a save that begins after this waits for the device.
                    state.changes.start(port);
                    new.push((port, device));
                }
                devices::Begin::Detach(port, timeout) => {
                    // As above. A save waits until it is known whether the device loses its files.
                    state.changes.start(port);
                    changes.push(Change {
                        port,
                        wanted: Wanted::Detach(timeout),
                        reply: mpsc::channel().0,
                        in_use: PortInUse::new(port, Arc::downgrade(self) as _),
                    });
                }
                devices::Begin::Ask(port) => {
                    if let Some(registers) = &state.hotplug.registers {
                        // With the lock, so that no save can begin before this is complete. Without it, the
                        // data could say that nobody has asked, and only luck would show that.
                        registers.ask_for_device(port);
                    }
                }
            }
        }
        state.watch_guest();
        let vm = state.running_vm();
        drop(state);
        #[cfg(test)]
        if !new.is_empty() {
            super::tests::hook::reach(super::tests::hook::Point::DevicesChosen);
        }
        for (port, device) in new {
            let in_use = PortInUse::new(port, Arc::downgrade(self) as _);
            // Without the lock, because this creates a thread.
            let created = vm.as_ref().map(|vm| device.connect(vm));
            match created {
                Some(Ok(function)) => changes.push(Change {
                    port,
                    wanted: Wanted::Add(vec![function]),
                    reply: mpsc::channel().0,
                    in_use,
                }),
                Some(Err(e)) => self.not_shown(port, Cause::Host.with(e)),
                None => self.not_shown(port, Cause::Defect.with("there is no VM")),
            }
        }
        changes
    }

    /// The device behind this port did not get into the VM.
    fn not_shown(&self, port: u8, reason: NotCreated) {
        let mut state = self.lock();
        let reason = Failure::NotCreated(reason);
        let device = state.hotplug.ports.not_shown(port, reason);
        state.close_unused(device.into_iter().collect());
    }

    /// The guest can find this device.
    pub(super) fn added(&self, port: u8) {
        let mut state = self.lock();
        let hotplug = &mut state.hotplug;
        if let Some(device) = hotplug.ports.shown(port) {
            let slot = PciSlot::behind_port(port, 0);
            hotplug.names.add_reserved(slot, device.name.clone());
        }
    }

    /// Nobody could show the device. Returns it if it is not one of these, and somebody else waits for it.
    pub(super) fn not_added(
        &self,
        port: u8,
        functions: Vec<Arc<dyn PciFunction>>,
        reason: NotMade,
    ) -> Option<Vec<Arc<dyn PciFunction>>> {
        let mut state = self.lock();
        if !state.hotplug.has(port) {
            return Some(functions);
        }
        // They keep the RAM. What they were made from can wait for the next VM.
        let reason = match reason {
            // All other jobs learn this soon. Nothing but a change of the memory of the VM that KVM refuses
            // leads here.
            NotMade::VmFailed => Failure::VmFailed,
            // Everything was checked before.
            reason => Failure::NotCreated(
                Cause::Defect.with(format_args!("the VM refuses it: {reason:?}")),
            ),
        };
        // Together, so that one clean-up has all references. There is none if the VM has failed meanwhile for
        // another reason: then another clean-up has it already.
        let ready = state.hotplug.ports.not_shown(port, reason);
        state.discard(port, functions, ready);
        None
    }

    pub(super) fn is_used(&self, port: u8) {
        self.lock().hotplug.ports.is_used(port);
    }

    /// See [`DeviceChanges::may_detach`](crate::control::DeviceChanges::may_detach). Whoever cancels the
    /// change, resets the VM or ends it has the same lock.
    pub(super) fn may_detach(&self, port: u8, has_stopped: bool) -> MayDetach {
        #[cfg(test)]
        super::tests::hook::reach(super::tests::hook::Point::MayDetach);
        let mut state = self.lock();
        if !state.has_changeable_devices() {
            return MayDetach::VmEnds;
        }
        let decision = state.hotplug.ports.may_detach(port, has_stopped);
        drop(state);
        #[cfg(test)]
        if decision == MayDetach::Yes && has_stopped {
            super::tests::hook::reach(super::tests::hook::Point::DetachDecided);
        }
        decision
    }

    /// See [`DeviceChanges::take_from_ended_vm`](crate::control::DeviceChanges::take_from_ended_vm). With one
    /// lock, so that whoever cancels the change learns what really happens.
    pub(super) fn take_from_ended_vm(&self, port: u8) -> FromEndedVm {
        #[cfg(test)]
        super::tests::hook::reach(super::tests::hook::Point::TakesFromEndedVm);
        let mut state = self.lock();
        let result = match state.hotplug.ports.stays_after_vm(port) {
            true => FromEndedVm::Stays,
            false => FromEndedVm::Gone(state.take_from_table(port, devices::Ports::given_back)),
        };
        drop(state);
        #[cfg(test)]
        super::tests::hook::reach(super::tests::hook::Point::TakenFromEndedVm);
        result
    }

    pub(super) fn not_stopped(&self, port: u8) {
        self.lock().hotplug.ports.not_stopped(port);
    }

    /// The device behind this port has no files any more. Returns what the next VM would have got.
    pub(super) fn detached(&self, port: u8) -> Option<Arc<PortDevice>> {
        let mut state = self.lock();
        // The guest can still give it back.
        state.changes.detached(port);
        state.take_from_table(port, devices::Ports::detached)
    }

    pub(super) fn not_detached(&self, port: u8, reason: NotMade) {
        let failure = match reason {
            NotMade::TimedOut => Failure::IoNotFinished,
            NotMade::NoThread(error) => {
                let error = error.map(io::Error::from_raw_os_error);
                let text = error.map_or_else(|| "unknown error".into(), |e| e.to_string());
                Failure::NotRemoved(format!("the host has no thread for the device: {text}"))
            }
            // This comes to all jobs soon.
            NotMade::VmFailed => return,
            // If it is so, the table knows that.
            NotMade::Canceled => Failure::NotRemoved("it was canceled".into()),
            NotMade::Reset | NotMade::Ended | NotMade::Refused(_) => {
                Failure::NotRemoved(format!("the VM refuses it: {reason:?}"))
            }
        };
        self.lock().hotplug.ports.not_detached(port, failure);
    }

    /// The guest has given the device back. Returns what the next VM would have got.
    pub(super) fn removed(&self, port: u8) -> Option<Arc<PortDevice>> {
        let mut state = self.lock();
        state.take_from_table(port, devices::Ports::given_back)
    }

    /// See [`Ports::count_time`].
    pub(super) fn count_guest_time(&self) -> bool {
        let mut state = self.lock();
        let hotplug = &mut state.hotplug;
        let unused = hotplug.ports_of_now().end_late();
        let goes_on = hotplug.clock.running_since.is_some() && hotplug.ports.waits_for_guest();
        hotplug.is_watched = goes_on;
        state.close_unused(unused);
        goes_on
    }

    /// The result of a check. Returns the device if nobody wants it, and the caller closes it.
    pub(super) fn check_ended(
        &self,
        port: u8,
        number: u64,
        name: DeviceId,
        result: Result<ReadyDevice, NotReady>,
    ) -> Option<ReadyDevice> {
        let mut state = self.lock();
        // Its check has nothing more to do, whatever the result is.
        state.hotplug.checks.remove(&number);
        let ready = match result {
            Ok(ready) => ready,
            Err(e) => {
                let ports = &mut state.hotplug.ports;
                let _ = ports.check_ended(port, number, Err(e.cause().with(e)));
                return None;
            }
        };
        if let Err(e) = state.hotplug.check_device(port, &ready) {
            let ports = &mut state.hotplug.ports;
            let _ = ports.check_ended(port, number, Err(e));
            return Some(ready);
        }
        let device = PortDevice { ready, name };
        let unwanted = state.hotplug.ports.check_ended(port, number, Ok(device));
        state.look_at_changes();
        unwanted.map(|device| device.ready)
    }
}

/// Closes the devices when the machine is dropped. Somebody can still have a [`MachineHandle`], which must
/// not keep the files open.
pub(super) struct PortDevices(pub(super) Arc<Shared>);

impl Drop for PortDevices {
    fn drop(&mut self) {
        let ports = std::mem::take(&mut self.0.lock().hotplug.ports);
        // Without the lock, because it closes files.
        drop(ports);
    }
}

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "the jobs that ask for changes come later")
)]
impl MachineHandle {
    /// Gives the VM another device behind this port, as soon as its file is checked and the guest is ready.
    /// If the VM is reset before that, the next one has it from its start. This does not wait.
    ///
    /// `limit` is for each thing that the guest has to do, and counts only while it runs. `listener` gets
    /// each step, and the last one tells whether the guest uses the device. Without the last step of a
    /// success, the device can still be there. The number is for [`Self::cancel_change`].
    ///
    /// The errors give the device back. Nothing has happened to its file then.
    pub(crate) fn add_device(
        &self,
        port: u8,
        device: NewDevice,
        name: DeviceId,
        limit: Duration,
        listener: Listener<Removed>,
    ) -> Result<u64, (NotRequested, NewDevice)> {
        let mut state = self.0.lock();
        if let Err(e) = state.check_request() {
            return Err((e, device));
        }
        let hotplug = &mut state.hotplug;
        let number = match hotplug.ports.next_number(port) {
            Ok(number) => number,
            Err(e) => return Err((NotRequested::Port(e), device)),
        };
        let Some(cleaner) = hotplug.cleaner.upgrade() else {
            return Err((NotRequested::Port(Refusal::NoPort), device));
        };
        let machine = Weak::clone(&hotplug.machine);
        let receiver = Box::new(move |result: Result<_, _>| match machine.upgrade() {
            Some(machine) => machine.check_ended(port, number, name, result),
            None => result.ok(),
        });
        let machine = Weak::clone(&hotplug.machine);
        let on_closed = Box::new(move || {
            if let Some(machine) = machine.upgrade() {
                let mut state = machine.lock();
                state.addition_is_closed(number, Holder::Check);
                drop(state);
                // As after every clean-up.
                machine.changed.notify_all();
            }
        });
        // The result and the end wait for this lock.
        let check = match cleaner.check(device, &hotplug.files, receiver, on_closed) {
            Ok(check) => check,
            Err(NotBegun::TooMany(device)) => return Err((NotRequested::TooManyChecks, device)),
            Err(NotBegun::NotAllowed(device)) => return Err((NotRequested::NotAllowed, device)),
        };
        let taken = hotplug.ports.request_device(port, limit, listener);
        debug_assert_eq!(taken.ok(), Some(number));
        hotplug.checks.insert(number, check);
        Ok(number)
    }

    /// Asks the guest to give the device behind this port back, or waits for the end of its clean-up. If the
    /// VM is reset before the guest does that, the next one does not get the device. This does not wait.
    ///
    /// `limit` and `listener` are as for [`Self::add_device`]. If the guest does not answer in time, it can
    /// still do it later, and the device goes with the next reset in any case.
    ///
    /// A device that no guest has seen yet is taken back at once, also while the VM is paused. Its addition
    /// ends with [`Step::Canceled`](devices::Step::Canceled), and this change when its file is closed.
    pub(crate) fn remove_device(
        &self,
        port: u8,
        limit: Duration,
        listener: Listener<Removed>,
    ) -> Result<u64, NotRequested> {
        self.take_away(port, false, limit, listener)
    }

    /// As [`Self::remove_device`], but does not wait for the guest: as soon as the I/O of the device has ended,
    /// the host takes back what it uses, and the guest gets an error for everything that it asks the device
    /// for. What it has not written yet is lost. The change has succeeded when the file is closed. The guest is
    /// asked to give the device back, and until it does that or the VM is reset, the port stays in use.
    ///
    /// If the I/O has not ended within `limit`, in real time, the device works as before. Nothing but the end of
    /// the process takes a disk back whose storage does not answer.
    pub(crate) fn detach_device(
        &self,
        port: u8,
        limit: Duration,
        listener: Listener<Removed>,
    ) -> Result<u64, NotRequested> {
        self.take_away(port, true, limit, listener)
    }

    fn take_away(
        &self,
        port: u8,
        is_forced: bool,
        limit: Duration,
        listener: Listener<Removed>,
    ) -> Result<u64, NotRequested> {
        let mut state = self.0.lock();
        state.check_request()?;
        if !is_forced && state.has_failed_writes_behind(port) {
            return Err(NotRequested::HasFailedWrites);
        }
        let is_held = state.holds_changes();
        let hotplug = &mut state.hotplug;
        let result = hotplug.request_removal(port, is_forced, limit, listener, is_held);
        let (number, unused) = result.map_err(NotRequested::Port)?;
        hotplug.cancel_checks();
        state.close_unused(unused.into_iter().collect());
        state.look_at_changes();
        Ok(number)
    }

    /// Takes the change with this number back, or ends only the wait for the guest if it knows of the change.
    /// This does not wait. What comes first counts: after [`Cancel::TooLate`], nobody can take it back any more,
    /// and it goes on.
    ///
    /// A device that no guest has seen is not for the VM any more when this returns, but its file can still be
    /// open ([`Self::is_closing`]).
    pub(crate) fn cancel_change(&self, number: u64) -> Cancel {
        let mut state = self.0.lock();
        let (result, unused) = state.hotplug.ports.cancel(number);
        state.hotplug.cancel_checks();
        state.close_unused(unused.into_iter().collect());
        state.look_at_changes();
        result
    }

    /// Whether the file of the addition with this number is or may be open, although the VM does not get the
    /// device. This can take forever if the storage does not answer.
    pub(crate) fn is_closing(&self, number: u64) -> bool {
        self.0.lock().hotplug.ports.is_closing(number)
    }
}

impl State {
    fn has_failed_writes_behind(&self, port: u8) -> bool {
        let writes = self.failed_writes();
        let mut slots = writes.waiting.iter().chain(&writes.unknown);
        slots.any(|slot| slot.function().is_some() && slot.device() == port)
    }
}

impl Machine {
    /// A new VM is complete, and nobody else knows it yet. From now on, its ports can get devices.
    pub(super) fn note_ports(&self, vm: &Vm, root: &PciRoot) {
        let boot = &self.plan.boot;
        let windows = boot.windows_for_bars(&self.plan.map);
        // This asks the devices, so it is not with the lock.
        let mut others = root.list().requirements();
        let order = boot.boot_order().iter();
        let behind = order.filter(|slot| slot.function().is_some());
        let limit = vm.nics().limit();
        let mut state = self.shared.lock();
        let hotplug = &mut state.hotplug;
        hotplug.limit = hotplug.limit.take().or(limit);
        hotplug.boot_order = behind.map(|slot| slot.device()).collect();
        others.bars.retain(|(bar, _)| {
            let slot = bar.slot;
            slot.function().is_none() || !hotplug.has(slot.device())
        });
        hotplug.addresses = Some((others, windows));
        hotplug.registers = Some(root.hotplug_registers());
        let cleaner = self.plan.cleaner.as_ref();
        hotplug.cleaner = cleaner.map_or_else(Weak::new, Arc::downgrade);
    }
}

#[cfg(test)]
impl HotplugState {
    /// What [`Shared::count_guest_time`] gets when all limits are over.
    pub(super) fn end_all_for_test(&mut self) -> Unused<PortDevice> {
        self.ports.vm_ran(Duration::MAX / 2);
        self.ports.end_late()
    }

    /// How long each job that waits for the guest has done that, and whether this goes on.
    pub(super) fn waited_for_test(&mut self) -> (Vec<Duration>, bool) {
        let waited = self.ports_of_now().waited_for_test();
        (waited, self.clock.running_since.is_some())
    }

    /// Whether nobody waits for the result of a check.
    pub(super) fn has_no_check(&self) -> bool {
        self.checks.is_empty()
    }

    /// The table, to do a step of the control thread without it.
    pub(super) fn ports_for_test(&mut self) -> &mut devices::Ports<PortDevice, Removed> {
        &mut self.ports
    }

    /// As if the firmware of this VM could start from the disk behind this port.
    pub(super) fn add_to_boot_order_for_test(&mut self, port: u8) {
        self.boot_order.insert(port);
    }

    /// Of the newest job or device.
    pub(super) fn last_number_for_test(&self) -> u64 {
        self.ports.last_number_for_test()
    }

    /// The ports with a device that this VM or the next one gets.
    pub(super) fn devices(&self) -> impl Iterator<Item = u8> {
        self.ports.devices().map(|(port, _)| port)
    }
}

#[cfg(test)]
thread_local! {
    static LISTENERS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// A [`Listener`] works on this thread as long as this is there.
#[cfg(test)]
pub(super) struct InListener;

#[cfg(test)]
impl InListener {
    pub(super) fn new() -> Self {
        LISTENERS.set(LISTENERS.get() + 1);
        Self
    }

    /// Nobody may wait for the lock of the machine there, because this thread has it.
    pub(super) fn check() {
        assert_eq!(LISTENERS.get(), 0, "a listener uses the machine");
    }
}

#[cfg(test)]
impl Drop for InListener {
    fn drop(&mut self) {
        LISTENERS.set(LISTENERS.get() - 1);
    }
}

#[cfg(test)]
mod tests {
    use super::super::devices::{Failure, Step};
    use super::*;
    use crate::virtio::tests::net::unused_nic;

    /// The guest has run for long before somebody waits for it, and nobody has counted that. However the
    /// wait begins, this is not a part of it.
    #[test]
    fn a_job_gets_no_time_from_before_its_wait() {
        const LIMIT: Duration = Duration::from_secs(60);
        for way in ["look", "begin", "next_vm", "request_removal"] {
            println!("{way}");
            let config = HotplugConfig::default();
            let nic = ReadyDevice::from_nic(unused_nic(), false, &config.files).unwrap();
            let device = PortDevice {
                ready: nic,
                name: config.names.reserve("nic"),
            };
            let (sender, steps) = mpsc::channel();
            let listener: Listener<Removed> = Box::new(move |step| sender.send(step).unwrap());
            let (old, new) = match way {
                "request_removal" => (Some(device), None),
                _ => (None, Some(device)),
            };
            let config = HotplugConfig {
                ports: vec![(5, old)],
                ..config
            };
            let mut hotplug = HotplugState::new(config).unwrap();
            let before = LIMIT * 60;
            match new {
                Some(device) => {
                    let ports = &mut hotplug.ports;
                    let number = ports.request_device(5, LIMIT, listener).unwrap();
                    assert!(ports.check_ended(5, number, Ok(device)).is_none());
                    assert!(!hotplug.look(true, true));
                    hotplug.clock.untaken = before;
                    match way {
                        "look" => assert!(!hotplug.look(false, false)),
                        "begin" => assert_eq!(hotplug.begin(false, true).len(), 1),
                        _ => assert_eq!(hotplug.next_vm().devices.len(), 1),
                    }
                }
                None => {
                    hotplug.clock.untaken = before;
                    let removal = hotplug.request_removal(5, false, LIMIT, listener, false);
                    assert!(removal.is_ok());
                }
            }
            assert!(hotplug.ports_of_now().end_late().is_empty());
            let is_end = |step: &Step<_>| !matches!(step, Step::Phase(_));
            assert!(!steps.try_iter().any(|step| is_end(&step)));
            hotplug.clock.untaken = LIMIT;
            hotplug.ports_of_now().end_late();
            let failure = match way {
                "look" => Failure::GuestNotStarted,
                _ => Failure::GuestDidNotRespond,
            };
            assert_eq!(steps.try_iter().find(is_end), Some(Step::Failed(failure)));
        }
    }

    /// Whatever a guest does, its time goes on as long as it runs or resets itself.
    #[test]
    fn the_clock_counts_only_the_guest_but_a_reset_is_not_free() {
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let ms = Duration::from_millis;
        let mut clock = RunClock::default();
        assert_eq!(clock.take(at(50)), ms(0));
        clock.vm_has_ended(at(60));
        assert_eq!(clock.take(at(60)), ms(0), "no guest has run");
        clock.start(at(100));
        clock.start(at(150));
        assert_eq!(clock.take(at(200)), ms(100));
        clock.stop(at(300));
        assert_eq!(clock.take(at(900)), ms(100));
        clock.start(at(1000));
        clock.vm_has_ended(at(1100));
        assert_eq!(clock.take(at(1200)), ms(100 + 700), "a second at least");
        for time in [2000, 2001] {
            clock.start(at(time));
            clock.vm_has_ended(at(time));
        }
        assert_eq!(clock.take(at(3000)), ms(2000));
        clock.start(at(4000));
        assert_eq!(clock.take(at(5000)), ms(1000));
        clock.vm_has_ended(at(6000));
        assert_eq!(clock.take(at(6000)), ms(1000));

        // The process was stopped for an hour.
        clock.start(at(7000));
        assert_eq!(clock.take(at(7100)), ms(100));
        assert_eq!(clock.take(at(3_607_100)), ms(1000));
        assert_eq!(clock.take(at(3_607_200)), ms(100));
        clock.stop(at(7_207_200));
        assert_eq!(clock.take(at(7_207_300)), ms(1000));
    }
}
