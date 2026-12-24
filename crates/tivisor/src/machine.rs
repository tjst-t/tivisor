//! A VM that can be reset (S-L3, S-V6, D-8).
//!
//! A reset destroys the VM and builds another one with the code that built the first, so
//! no state can be left behind by mistake. What has to survive is in [`Kept`]. The end of
//! a VM returns it only after the whole VM is gone, and the next one cannot be built
//! without it. The RAM of each VM is new, so it is zero.

use std::error::Error;
use std::fmt;
use std::io::{self, Write};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use crate::address_map::{AddressMap, LayoutError};
use crate::bars::BarsDoNotFit;
use crate::bus::{BusEditor, BusError, DeviceBus};
use crate::control::{Control, ControlEnd, DelayStatistics, Event, Limits, ResetReason};
use crate::host::Host;
use crate::linux::{self, BootError, LinuxBoot};
use crate::pci::PciRoot;
use crate::power::{PowerManagement, SleepWarning};
use crate::rtc::{Battery, Rtc};
use crate::serial::{self, Serial};
use crate::topology::Topology;
use crate::vcpu::{ExitReason, Vcpu};
use crate::vcpu_threads::{EndRequest, Failure, ThreadsError, VcpuThreads};
use crate::vm::{Vm, VmBuilder, VmError};

/// How long the vCPUs may take to end. A device has the same time for its I/O (S-Q4).
const END_TIMEOUT: Duration = Duration::from_secs(30);

/// Why a device could not be added.
pub type DeviceError = Box<dyn Error + Send + Sync>;

/// Adds the devices that not every VM has, on PCI bus 0 or at fixed addresses.
///
/// This is called for each new VM, and must add devices in their initial state to the
/// same places each time (S-E1). What such a device needs from outside, like an open
/// file, stays with the function. Nothing outside the VM may keep a device: the VM could
/// then not be reset.
pub type AddDevices =
    Box<dyn FnMut(&Vm, &mut PciRoot, &mut BusEditor) -> Result<(), DeviceError> + Send>;

/// A VM that boots Linux without firmware.
pub struct Config {
    /// The vCPUs.
    pub topology: Topology,
    /// Bytes of RAM.
    pub ram: u64,
    /// The bzImage.
    pub kernel: Vec<u8>,
    /// The initramfs. Empty for none.
    pub initramfs: Vec<u8>,
    /// The command line, without a terminating zero.
    pub command_line: Vec<u8>,
    /// Receives what the guest sends to COM1, under the conditions of [`Serial`]. The
    /// output of all VMs follows each other here.
    pub serial: Box<dyn Write + Send>,
    /// How many seconds the real-time clock is ahead of the host at first.
    pub clock_offset: i32,
    /// Adds more devices.
    pub add_devices: AddDevices,
    /// Called for every event on the thread that calls [`Machine::run`], under the
    /// conditions of [`Control::on_event`]. It must not wait for a [`MachineHandle`].
    pub on_event: Box<dyn FnMut(Event) + Send>,
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("topology", &self.topology)
            .field("ram", &self.ram)
            .finish_non_exhaustive()
    }
}

/// Why a VM could not be created or could not continue.
#[derive(Debug)]
pub enum MachineError {
    /// The addresses cannot be laid out.
    Layout(LayoutError),
    /// The VM could not be created.
    Vm(VmError),
    /// The kernel cannot be booted.
    Boot(BootError),
    /// A device could not be placed.
    Bus(BusError),
    /// The BARs of the devices need too many addresses.
    Bars(BarsDoNotFit),
    /// [`Config::add_devices`] failed.
    Device(DeviceError),
    /// The vCPUs stopped because of errors.
    Failed(Vec<Failure>),
    /// The host kernel refused to remove a BAR. An event has told which one.
    BarNotRemoved,
    /// The vCPUs did not end in time. Their threads still exist.
    NotEnded(ThreadsError),
    /// Something still uses the last VM, so there must not be another one.
    StillInUse,
}

impl fmt::Display for MachineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Layout(e) => e.fmt(f),
            Self::Vm(e) => e.fmt(f),
            Self::Boot(e) => e.fmt(f),
            Self::Bus(e) => e.fmt(f),
            Self::Bars(e) => e.fmt(f),
            Self::Device(e) => write!(f, "cannot add a device: {e}"),
            Self::Failed(failures) => {
                for (i, failure) in failures.iter().enumerate() {
                    let separator = if i == 0 { "" } else { "\n" };
                    write!(f, "{separator}{failure}")?;
                }
                Ok(())
            }
            Self::BarNotRemoved => write!(f, "the host refused to remove a BAR"),
            Self::NotEnded(e) => write!(f, "cannot end the VM: {e}"),
            Self::StillInUse => write!(f, "cannot reset the VM: something still uses it"),
        }
    }
}

impl Error for MachineError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Layout(e) => Some(e),
            Self::Vm(e) => Some(e),
            Self::Boot(e) => Some(e),
            Self::Bus(e) => Some(e),
            Self::Bars(e) => Some(e),
            Self::Device(e) => Some(&**e),
            Self::Failed(failures) => failures.first().map(|e| e as _),
            Self::NotEnded(e) => Some(e),
            Self::BarNotRemoved | Self::StillInUse => None,
        }
    }
}

macro_rules! convert_errors {
    ($($variant:ident($error:ty)),+ $(,)?) => {
        $(impl From<$error> for MachineError {
            fn from(e: $error) -> Self {
                Self::$variant(e)
            }
        })+
    };
}

convert_errors! {
    Layout(LayoutError),
    Vm(VmError),
    Boot(BootError),
    Bus(BusError),
    Bars(BarsDoNotFit),
    Device(DeviceError),
}

/// Why [`Machine::run`] returned without an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    /// The guest turned its power off.
    PoweredOff,
    /// [`MachineHandle::end`] was called.
    Requested,
}

/// How often the VM was reset, and why (S-L3).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResetStatistics {
    /// Number of resets.
    pub count: u64,
    /// Reason of the last one.
    pub last: Option<ResetReason>,
    /// The vCPU and its registers at the last triple fault.
    pub last_triple_fault: Option<String>,
}

/// Everything that a reset keeps (S-L3), besides the configuration and the statistics.
struct Kept {
    battery: Battery,
    limits: Limits,
    sleep_warning: SleepWarning,
}

/// What a VM needs to run, besides the VM itself.
struct Parts {
    vcpus: Vec<Vcpu>,
    bus: DeviceBus,
    editor: BusEditor,
    power: Arc<PowerManagement>,
    clock: Arc<Rtc>,
}

/// A complete VM that has not run yet.
struct Built {
    vm: Vm,
    parts: Parts,
    kept: Box<Kept>,
}

enum Stage {
    /// There is no VM.
    Empty(Box<Kept>),
    Built(Box<Built>),
    /// A VM runs, or something of the last one is left.
    InUse,
}

/// Where the VM is, as other threads see it.
enum Phase {
    /// [`Machine::run`] was not called yet.
    Created,
    /// The VM is being built, or waits until it may start.
    Starting,
    Running {
        power: Arc<PowerManagement>,
        vcpus: EndRequest,
    },
    Finished,
}

struct State {
    phase: Phase,
    end: bool,
    reset: bool,
    statistics: ResetStatistics,
}

struct Shared {
    state: Mutex<State>,
    changed: Condvar,
    delays: Arc<Mutex<DelayStatistics>>,
}

impl Shared {
    fn new(phase: Phase, delays: Arc<Mutex<DelayStatistics>>) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State {
                phase,
                end: false,
                reset: false,
                statistics: ResetStatistics::default(),
            }),
            changed: Condvar::new(),
            delays,
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn set_phase(&self, phase: Phase) {
        self.lock().phase = phase;
        self.changed.notify_all();
    }

    /// Waits until the next VM may start. Returns false if there must not be one.
    fn wait_for_start(&self, start: Option<Instant>) -> bool {
        let mut state = self.lock();
        loop {
            if state.end {
                return false;
            }
            let left = start.map(|s| s.saturating_duration_since(Instant::now()));
            match left {
                // The operator does not have to wait.
                Some(left) if !left.is_zero() && !state.reset => {
                    let result = self.changed.wait_timeout(state, left);
                    state = result.unwrap_or_else(PoisonError::into_inner).0;
                }
                _ => return true,
            }
        }
    }
}

/// Controls a [`Machine`] from other threads.
#[derive(Clone)]
pub struct MachineHandle(Arc<Shared>);

impl fmt::Debug for MachineHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MachineHandle").finish_non_exhaustive()
    }
}

impl MachineHandle {
    /// Ends the VM without asking the guest, also during a reset. This does not wait.
    /// [`Machine::run`] returns soon.
    pub fn end(&self) {
        let mut state = self.0.lock();
        if let Phase::Finished = state.phase {
            return;
        }
        state.end = true;
        if let Phase::Running { vcpus, .. } = &state.phase {
            vcpus.send();
        }
        self.0.changed.notify_all();
    }

    /// Resets the VM without asking the guest. This does not wait. During a reset, the next
    /// VM starts without a delay. Returns false if the VM does not run.
    pub fn reset(&self) -> bool {
        let mut state = self.0.lock();
        match &state.phase {
            Phase::Created | Phase::Finished => return false,
            Phase::Starting => {}
            Phase::Running { vcpus, .. } => vcpus.send(),
        }
        state.reset = true;
        self.0.changed.notify_all();
        true
    }

    /// Presses the power button ([`PowerManagement::press_power_button`]). During a reset,
    /// this waits for the next VM. Returns false if the VM does not run.
    pub fn press_power_button(&self) -> bool {
        let mut state = self.0.lock();
        loop {
            match &state.phase {
                Phase::Created | Phase::Finished => return false,
                Phase::Running { power, .. } => {
                    power.press_power_button();
                    return true;
                }
                Phase::Starting => {
                    let result = self.0.changed.wait(state);
                    state = result.unwrap_or_else(PoisonError::into_inner);
                }
            }
        }
    }

    /// The resets until now.
    pub fn reset_statistics(&self) -> ResetStatistics {
        self.0.lock().statistics.clone()
    }

    /// How often and how long the limit of D-28 delayed the guest, over all resets.
    pub fn delay_statistics(&self) -> DelayStatistics {
        *self.0.delays.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Finishes the use of the handles, whatever the reason is.
struct Finish(Arc<Shared>);

impl Drop for Finish {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        (state.end, state.reset) = (false, false);
        state.phase = Phase::Finished;
        drop(state);
        self.0.changed.notify_all();
    }
}

/// The output of COM1, which all VMs share.
#[derive(Clone)]
struct Output(Arc<Mutex<Box<dyn Write + Send>>>);

impl Write for Output {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let mut output = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        output.write(data)
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut output = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        output.flush()
    }
}

/// The parts of [`Config`] that each VM is built from.
struct Plan {
    host: Host,
    map: AddressMap,
    topology: Topology,
    kernel: Vec<u8>,
    initramfs: Vec<u8>,
    command_line: Vec<u8>,
    serial: Output,
    add_devices: AddDevices,
}

impl Plan {
    /// Builds a VM up to the point where only its vCPUs have to start. If this fails,
    /// `kept` is returned, unless something of the VM is left.
    fn build(&mut self, kept: Box<Kept>) -> Result<Built, (MachineError, Option<Box<Kept>>)> {
        let vm = match VmBuilder::new(&self.host, &self.map, self.topology) {
            Ok(builder) => builder.build(),
            Err(e) => return Err((e.into(), Some(kept))),
        };
        let watch = vm.watch();
        match self.equip(&vm, &kept) {
            Ok(parts) => Ok(Built { vm, parts, kept }),
            Err(e) => {
                drop(vm);
                Err((e, watch.is_gone().then_some(kept)))
            }
        }
    }

    /// Adds everything to a new VM, in the order of S-K3.
    fn equip(&mut self, vm: &Vm, kept: &Kept) -> Result<Parts, MachineError> {
        let mut vcpus = vm.create_vcpus()?;
        let (bus, mut editor) = DeviceBus::new(self.map.clone());
        let interrupts = vm.interrupts();
        interrupts.attach(&mut editor)?;
        let warning = SleepWarning::clone(&kept.sleep_warning);
        let power = PowerManagement::attach_with(interrupts, &mut editor, warning)?;
        let clock = Rtc::attach_with(&mut editor, kept.battery.clone())?;
        let com1 = Serial::new(self.serial.clone(), interrupts.line(serial::COM1_IRQ));
        editor.add_ports(serial::COM1, serial::PORTS, Arc::new(com1))?;
        let mut root = PciRoot::new();
        (self.add_devices)(vm, &mut root, &mut editor)?;
        root.configure(&self.map)?;
        root.attach(&mut editor)?;
        let source = LinuxBoot {
            kernel: &self.kernel,
            initramfs: &self.initramfs,
            command_line: &self.command_line,
        };
        linux::boot(vm, &mut vcpus, &source)?;
        Ok(Parts {
            vcpus,
            bus,
            editor,
            power,
            clock,
        })
    }
}

/// How one VM ended.
struct VmEnd {
    control: ControlEnd,
    failures: Vec<Failure>,
}

/// Why a VM is reset that does not end for another reason.
fn reset_reason(control: ControlEnd, triple_fault: bool, operator: bool) -> ResetReason {
    match control {
        // Also if the guest asked at the same time: the operator does not wait.
        _ if operator => ResetReason::Operator,
        ControlEnd::ResetRequested => ResetReason::Guest,
        _ if triple_fault => ResetReason::TripleFault,
        // Only the operator can end the vCPUs like this.
        _ => ResetReason::Operator,
    }
}

/// One VM over all of its resets.
pub struct Machine {
    plan: Plan,
    stage: Stage,
    shared: Arc<Shared>,
}

impl fmt::Debug for Machine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Machine").finish_non_exhaustive()
    }
}

impl Machine {
    /// Creates the VM completely, but does not start it. All errors of the configuration
    /// are found here.
    pub fn new(host: Host, config: Config) -> Result<Self, MachineError> {
        let map = AddressMap::direct_boot(config.ram, host.guest_address_bits()?)?;
        let mut plan = Plan {
            host,
            map,
            topology: config.topology,
            kernel: config.kernel,
            initramfs: config.initramfs,
            command_line: config.command_line,
            serial: Output(Arc::new(Mutex::new(config.serial))),
            add_devices: config.add_devices,
        };
        let kept = Kept {
            battery: Battery::new(config.clock_offset),
            limits: Limits::new(config.on_event),
            sleep_warning: SleepWarning::default(),
        };
        let delays = kept.limits.delays();
        let built = plan.build(Box::new(kept)).map_err(|(e, _)| e)?;
        Ok(Self {
            plan,
            stage: Stage::Built(Box::new(built)),
            shared: Shared::new(Phase::Created, delays),
        })
    }

    /// Lets other threads control the VM.
    pub fn handle(&self) -> MachineHandle {
        MachineHandle(Arc::clone(&self.shared))
    }

    /// Runs the VM until its power is off, [`MachineHandle::end`] was called, or it cannot
    /// continue. A reset by the guest or the operator does not end this.
    ///
    /// Another call turns the power on again, which is like a reset. After an error it is a
    /// new attempt. [`MachineError::NotEnded`] and [`MachineError::StillInUse`] are
    /// final: the process should end.
    pub fn run(&mut self) -> Result<End, MachineError> {
        let shared = Arc::clone(&self.shared);
        let _finish = Finish(Arc::clone(&shared));
        // The guest can cause many resets. This delays them (D-28). Nothing of a VM exists
        // during the delay.
        let mut start = None;
        loop {
            shared.set_phase(Phase::Starting);
            let since = Instant::now();
            let starts = shared.wait_for_start(start);
            if let (Some(_), Stage::Empty(kept)) = (start, &self.stage) {
                kept.limits.count_delay(since);
            }
            if !starts {
                return Ok(End::Requested);
            }
            let built = self.build()?;
            let end = self.run_vm(built)?;

            let triple_fault = |f: &Failure| match f {
                Failure::Abnormal(e) => e.reason == ExitReason::TripleFault,
                Failure::Panicked(_) => false,
            };
            // Errors are more important than what the guest asked for (S-V6).
            if !end.failures.iter().all(triple_fault) {
                return Err(MachineError::Failed(end.failures));
            }
            let mut state = shared.lock();
            if let Some(fault) = end.failures.first() {
                state.statistics.last_triple_fault = Some(fault.to_string());
            }
            let reason = match (end.control, end.failures.first()) {
                (ControlEnd::BarNotRemoved, _) => return Err(MachineError::BarNotRemoved),
                (ControlEnd::PoweredOff, _) => return Ok(End::PoweredOff),
                _ if state.end => return Ok(End::Requested),
                (_, fault) => reset_reason(end.control, fault.is_some(), state.reset),
            };
            state.statistics.count += 1;
            state.statistics.last = Some(reason);
            drop(state);
            let Stage::Empty(kept) = &mut self.stage else {
                return Err(MachineError::StillInUse);
            };
            start = kept.limits.reset(reason);
        }
    }

    /// The VM that was built already, or a new one.
    fn build(&mut self) -> Result<Built, MachineError> {
        match std::mem::replace(&mut self.stage, Stage::InUse) {
            Stage::Built(built) => Ok(*built),
            Stage::Empty(kept) => self.plan.build(kept).map_err(|(e, kept)| {
                if let Some(kept) = kept {
                    self.stage = Stage::Empty(kept);
                }
                e
            }),
            Stage::InUse => Err(MachineError::StillInUse),
        }
    }

    /// Runs one VM and destroys it. The stage is empty afterwards if nothing of it is left.
    fn run_vm(&mut self, built: Built) -> Result<VmEnd, MachineError> {
        let Built { vm, parts, kept } = built;
        let Parts {
            vcpus,
            bus,
            editor,
            power,
            clock,
        } = parts;
        let watch = vm.watch();
        let Kept {
            limits,
            sleep_warning,
            ..
        } = *kept;
        let (handle, control) = Control::with_limits(editor, limits);
        let (result, limits) = match VcpuThreads::new(vcpus, Arc::new(bus), handle) {
            Ok(threads) => self.run_threads(threads, control, &power),
            Err(e) => (Err(e.into()), control.into_limits()),
        };
        if let Err(MachineError::NotEnded(_)) = result {
            return result;
        }
        let battery = clock.battery_after_reset();
        // Each of them keeps the VM alive.
        drop((power, clock, vm));
        if watch.is_gone() {
            self.stage = Stage::Empty(Box::new(Kept {
                battery,
                limits,
                sleep_warning,
            }));
        }
        result
    }

    /// Runs the vCPUs until the VM ends for any reason, and ends their threads.
    fn run_threads(
        &self,
        mut threads: VcpuThreads,
        control: Control,
        power: &Arc<PowerManagement>,
    ) -> (Result<VmEnd, MachineError>, Limits) {
        {
            let mut state = self.shared.lock();
            state.phase = Phase::Running {
                power: Arc::clone(power),
                vcpus: threads.end_request(),
            };
            // This VM is as new as the operator can ask for.
            state.reset = false;
            if state.end {
                threads.end_request().send();
            }
        }
        self.shared.changed.notify_all();
        // An error only means that the VM ends already or that the host is slow. In both
        // cases the control thread has to handle requests now.
        let _ = threads.resume(END_TIMEOUT);
        let (control, limits) = control.run_and_keep_limits();
        self.shared.set_phase(Phase::Starting);
        let result = match threads.end(END_TIMEOUT) {
            Ok(ended) => Ok(VmEnd {
                control,
                failures: ended.failures,
            }),
            Err(e) => Err(MachineError::NotEnded(e)),
        };
        (result, limits)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::thread;

    use super::*;

    #[test]
    fn a_request_of_the_operator_counts_more_than_one_of_the_guest() {
        use ControlEnd::{ResetRequested, Unused};
        use ResetReason::{Guest, Operator, TripleFault};
        for (control, triple_fault, operator, reason) in [
            (ResetRequested, false, false, Guest),
            (ResetRequested, true, false, Guest),
            (Unused, true, false, TripleFault),
            (Unused, false, true, Operator),
            (ResetRequested, false, true, Operator),
            (Unused, true, true, Operator),
        ] {
            assert_eq!(reset_reason(control, triple_fault, operator), reason);
        }
    }

    /// Without a request, the wait would take an hour.
    #[test]
    fn the_operator_does_not_wait_for_the_limit() {
        for (act, starts) in [
            (MachineHandle::end as fn(&MachineHandle), false),
            (|handle| assert!(handle.reset()), true),
        ] {
            let shared = Shared::new(Phase::Starting, Arc::default());
            let handle = MachineHandle(Arc::clone(&shared));
            let start = Instant::now() + Duration::from_secs(3600);
            let (sender, waited) = mpsc::channel();
            thread::spawn(move || sender.send(shared.wait_for_start(Some(start))));
            assert!(waited.recv_timeout(Duration::from_millis(50)).is_err());
            act(&handle);
            assert_eq!(waited.recv_timeout(END_TIMEOUT), Ok(starts));
        }
    }
}
