//! Creates a [`Machine`](super::Machine) from saved data. [`crate::restore`] has the steps. This
//! decides when they are done, and what of the saved data is still used after a reset.

use std::fmt;
use std::fs::File;
use std::sync::{Arc, PoisonError};

use super::{
    Config, HotplugState, Kept, Leaving, Machine, MachineError, MachineId, Phase, Plan, Ran,
    Shared, Stage, VmEnd,
};
use crate::bus::BusEditor;
use crate::clock::GuestTime;
use crate::control::{Event, Limits};
use crate::host::Host;
use crate::pci::PciRoot;
use crate::restore::{PreparedVm, ReadyVm, RestoreConfig, VmNotRestored};
use crate::rtc::Battery;
use crate::saved::{Configuration, SavedState, VcpuConfiguration};
use crate::vcpu_state::{Msr, features};
use crate::vm::{Vm, VmWatch};
use crate::vmgenid::{GenerationId, OnRestore};

/// The data of [`MachineHandle::save`](super::MachineHandle::save), for [`Machine::restore`].
///
/// **Only one VM may continue from the same data**, as [`RestoreConfig`] explains.
pub struct SavedVm<'a> {
    /// Everything except for the RAM. It can come from anywhere.
    pub state: SavedState,
    /// The file with the RAM, under the conditions of [`RestoreConfig::ram`].
    pub ram: &'a File,
    /// Whether the guest learns that it continues from an earlier state (S-L6). Its later resets keep
    /// the value.
    ///
    /// The value of [`OnRestore::New`] is created by [`Machine::restore`], so each attempt has
    /// another one. [`Event::NewGenerationId`] tells it.
    pub generation_id: OnRestore,
    /// Whether the VM waits in [`VmState::Prepared`](super::VmState::Prepared) until
    /// [`MachineHandle::resume`](super::MachineHandle::resume). Otherwise it continues as soon as
    /// [`Machine::run`] is called.
    pub waits: bool,
    /// Whether the guest continues with the time of the save, which is the default, or with the real
    /// time. The time that the VM waits also counts then.
    ///
    /// If too much time has passed ([`GuestTime::Real`]), [`Machine::restore`] fails. The time can
    /// also run out while the VM waits. [`Machine::run`] then fails with
    /// [`MachineError::NotRestored`].
    pub time: GuestTime,
}

impl fmt::Debug for SavedVm<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The state contains secrets of the guest.
        f.debug_struct("SavedVm")
            .field("id", &self.state.id)
            .field("generation_id", &self.generation_id)
            .field("waits", &self.waits)
            .field("time", &self.time)
            .finish_non_exhaustive()
    }
}

/// What the VMs after a reset have from the saved data, besides the addresses and the topology
/// (S-G5). The guest has seen all of it.
pub(super) struct Origin {
    pub(super) vcpus: Vec<VcpuConfiguration>,
    /// For each vCPU, the MSRs that belong to its CPUID.
    pub(super) features: Vec<Vec<Msr>>,
    /// The CPUID can tell it.
    pub(super) tsc_khz: u32,
}

/// A restored VM whose clocks do not go yet.
pub(super) struct PreparedMachine {
    vm: PreparedVm,
    kept: Box<Kept>,
    waits: bool,
    /// See [`Machine::when_waiting`].
    when_waiting: Option<Box<dyn FnOnce() + Send>>,
    /// See [`Machine::before_continuing`].
    before: BeforeContinuing,
}

type BeforeContinuing = Box<dyn FnOnce() -> Result<(), String> + Send>;

impl PreparedMachine {
    pub(super) fn kept(&self) -> &Kept {
        &self.kept
    }

    pub(super) fn limits(&mut self) -> &mut Limits {
        &mut self.kept.limits
    }

    pub(super) fn phase(&self) -> Phase {
        let continues = !self.waits;
        Phase::Prepared { continues }
    }

    /// Everything of it that can be left, and the VM itself.
    pub(super) fn into_leaving(self) -> (Leaving, PreparedVm) {
        let watch = self.vm.vm().watch();
        (left(self.kept, watch), self.vm)
    }
}

fn left(kept: Box<Kept>, vm: VmWatch) -> Leaving {
    Leaving {
        kept,
        clock: None,
        vm,
        remains: None,
        vcpus: None,
        io: Vec::new(),
    }
}

impl Shared {
    /// Waits until the operator wants the VM to continue. Returns false if it must not, because of the
    /// operator or because the UEFI variables have failed.
    fn wait_for_resume(&self) -> bool {
        let mut state = self.lock();
        loop {
            // The connection to the process with the UEFI variables can fail meanwhile.
            if state.must_not_start() {
                return false;
            }
            if let Phase::Prepared { continues: true } = state.phase {
                return true;
            }
            state = self
                .changed
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

impl Machine {
    /// Creates a VM that continues where [`MachineHandle::save`](super::MachineHandle::save) has
    /// stopped another one, on this host or on another one. This does everything that can take
    /// long, and finds what is wrong with the data. The guest executes nothing before
    /// [`Self::run`].
    ///
    /// `config` is that of the saved VM, with these differences:
    ///
    /// - The topology and the size of the RAM have to be those of the saved VM. They are here so
    ///   that nobody gets a larger VM than expected from data that can come from anywhere.
    /// - [`Config::boot`] has to be [`BootSource::SavedFirmware`] if the saved VM has started from
    ///   firmware. The saved data have this firmware, and the VM keeps it. Otherwise it has to be
    ///   [`BootSource::Kernel`]. The restored guest runs already, so its kernel, initramfs and command
    ///   line are only used from the next reset on. Nobody checks whether they are those of the saved
    ///   VM.
    ///
    ///   If another process kept the UEFI variables of the saved VM, `variables` in
    ///   [`BootSource::SavedFirmware`] is the connection to one that has already got the saved ones.
    ///   [`Self::use_variables`] or, in [`Self::before_continuing`],
    ///   [`MachineHandle::use_variables`](super::MachineHandle::use_variables) then tells what that
    ///   process has prepared. The devices and vCPUs only continue when it uses that.
    /// - [`Config::clock_offset`] and [`Config::identity`] are not used. The saved data have both.
    /// - [`Config::generation_id`] is not used either. [`SavedVm::generation_id`] decides.
    /// - [`Config::add_devices`] must not write to the RAM when it is called for the first time,
    ///   because the RAM has the saved content then. The devices get their saved state later.
    ///
    /// The VM keeps what the guest knows about the CPUs, the frequency of the TSC, the addresses and
    /// the identity of the saved data, also after each reset.
    ///
    /// [`Self::run`] sends [`Event::Restored`], [`Event::NewGenerationId`] if there is a new one, and
    /// [`Event::Started`] when the VM continues. If that fails, [`Self::run`] returns
    /// [`MachineError::NotRestored`] at once, whatever [`Config::failure_timeout`] is: a reset would
    /// lose what the guest did before the save. The saved data can then be restored again.
    ///
    /// Gives up with [`VmNotRestored::Canceled`] when `canceled` returns true, which is asked again
    /// and again until the RAM is complete.
    ///
    /// [`BootSource::SavedFirmware`]: super::BootSource::SavedFirmware
    /// [`BootSource::Kernel`]: super::BootSource::Kernel
    pub fn restore(
        host: Host,
        config: Config,
        saved: SavedVm<'_>,
        canceled: &dyn Fn() -> bool,
    ) -> Result<Self, MachineError> {
        let SavedVm {
            state,
            ram,
            generation_id,
            waits,
            time,
        } = saved;
        let Configuration {
            topology,
            identity,
            vcpus,
            addresses,
            devices: _,
        } = &state.contents.configuration;
        let boot = config.boot.of_saved_vm(&state)?;
        if config.topology != *topology {
            return Err(MachineError::OtherTopology {
                saved: *topology,
                expected: config.topology,
            });
        }
        let size = state.contents.configuration.ram();
        if config.ram != size {
            return Err(MachineError::OtherRam {
                saved: size,
                expected: config.ram,
            });
        }
        let origin = Origin {
            vcpus: vcpus.clone(),
            features: state.contents.vcpus.iter().map(features).collect(),
            tsc_khz: state.contents.clocks.tsc_khz,
        };
        let hotplug_ports = state.contents.configuration.hotplug_ports();
        let port_states = state.contents.pci.hotplug_ports();
        let port_states: Vec<_> = port_states.map(|(slot, s)| (slot.device(), *s)).collect();
        let hotplug = HotplugState::new(config.hotplug);
        let mut hotplug = hotplug.map_err(|e| VmNotRestored::AddDevice(e.into()))?;
        let limits = Limits::new(config.on_event);
        let mut plan = Plan {
            host,
            map: addresses.clone(),
            topology: config.topology,
            ram_allocation: config.ram_allocation,
            boot,
            identity: identity.clone(),
            serial: super::Output::new(config.serial),
            serial_input: config.serial_input,
            add_devices: config.add_devices,
            cleaner: None,
            origin: Some(origin),
        };
        // A mistake that would only be found by the next reset.
        // The new value is not known yet, and does not matter here.
        let id = GenerationId::from_bytes([0; 16]);
        plan.boot.check(&plan.map, &plan.identity, id)?;
        let mut add_devices = |vm: &Vm, root: &mut PciRoot, editor: &mut BusEditor| {
            (plan.add_devices)(vm, root, editor)?;
            hotplug.choose_first().add_to(vm, root)
        };
        let restore = RestoreConfig {
            variables: plan.boot.variables().cloned(),
            ram,
            ram_allocation: plan.ram_allocation,
            max_ram: size,
            generation_id,
            time,
            serial: Box::new(plan.serial.clone()),
            add_devices: &mut add_devices,
        };
        let vm = PreparedVm::new(&plan.host, state, restore, canceled)?;
        hotplug.restore(port_states);
        // `Plan::build` does this only for the next VMs.
        plan.prepare_cleaner(&hotplug_ports)
            .map_err(|e| VmNotRestored::AddDevice(e.into()))?;
        let ram = vm.vm().ram_status().clone();
        let (generation_id, is_new) = vm.generation_id();
        let id = MachineId {
            value: generation_id,
            is_unannounced: is_new,
        };
        // The clock of the restored VM has it, and no other VM can come first.
        let battery = Battery::new(0);
        let kept = Box::new(Kept { battery, limits });
        let prepared = PreparedMachine {
            vm,
            kept,
            waits,
            when_waiting: None,
            before: Box::new(|| Ok(())),
        };
        let stage = Stage::Prepared(Box::new(prepared));
        Ok(Self::with_stage(
            plan,
            config.failure_timeout,
            stage,
            ram,
            id,
            hotplug,
        ))
    }

    /// Calls `tell` once in [`Self::run`] if the restored VM waits ([`SavedVm::waits`]), as soon as
    /// [`MachineHandle::resume`](super::MachineHandle::resume) can let it continue. Nothing of it
    /// continues before `tell` has returned. Somebody can have ended it already.
    ///
    /// [`Self::run`] has not begun yet. For other VMs, this does nothing. A new one that waits
    /// ([`Self::pause_at_start`]) tells the same with its [`Event::Started`].
    pub fn when_waiting(&mut self, tell: impl FnOnce() + Send + 'static) {
        if let Stage::Prepared(prepared) = &mut self.stage
            && prepared.waits
        {
            prepared.when_waiting = Some(Box::new(tell));
        }
    }

    /// Calls `before` in [`Self::run`] when the restored VM has to continue, and nothing of it has
    /// changed yet. That can be much later than the start of [`Self::run`] ([`SavedVm::waits`]), or
    /// never. Whoever writes that the VM is in use can do it there. If it fails, the VM does not
    /// continue ([`VmNotRestored::Refused`]).
    ///
    /// It can still end before it continues, for example if somebody ends it at the same time.
    /// [`MachineHandle::has_continued`](super::MachineHandle::has_continued) then tells that.
    ///
    /// [`Self::run`] has not begun yet. For other VMs, this does nothing.
    pub fn before_continuing(
        &mut self,
        before: impl FnOnce() -> Result<(), String> + Send + 'static,
    ) {
        if let Stage::Prepared(prepared) = &mut self.stage {
            prepared.before = Box::new(before);
        }
    }

    /// Lets the restored VM continue, as soon as the operator wants that, and runs it. `None` if
    /// the operator has given it up. It then still waits, for another call of [`Self::run`].
    ///
    /// All of this is on the thread that calls [`Self::run`]: the restore needs system calls that
    /// the other threads never need (D-41).
    pub(super) fn run_prepared(&mut self) -> Result<Option<VmEnd>, MachineError> {
        if let Stage::Prepared(prepared) = &mut self.stage
            && let Some(tell) = prepared.when_waiting.take()
        {
            // The state is `Prepared` already.
            tell();
        }
        if !self.shared.wait_for_resume() {
            return Ok(None);
        }
        let Stage::Prepared(prepared) = std::mem::replace(&mut self.stage, Stage::InUse) else {
            unreachable!("nobody else has the machine");
        };
        let PreparedMachine {
            vm,
            kept,
            waits: _,
            when_waiting: _,
            before,
        } = *prepared;
        let watch = vm.vm().watch();
        // Until the guest runs, an error or the operator can end this VM for good.
        self.saved_vm_is_gone = true;
        #[cfg(test)]
        super::tests::hook::reach(super::tests::hook::Point::Continues);
        // Nothing takes an end back, so the VM does not continue then.
        let is_ending = self.shared.lock().must_not_start();
        // Before the time by which the clocks advance is known, because this can take long.
        let ready = match if is_ending { Ok(()) } else { before() } {
            Ok(()) => commit(vm, kept),
            Err(reason) => Err((VmNotRestored::Refused(reason), kept)),
        };
        let ready = match ready {
            Ok(ready) => ready,
            Err((e, kept)) => {
                self.stage = Stage::Leaving(Box::new(left(kept, watch)));
                return Err(e.into());
            }
        };
        self.run_restored(ready, watch).map(Some)
    }

    fn run_restored(&mut self, ready: ReadyVm, watch: VmWatch) -> Result<VmEnd, MachineError> {
        let ReadyVm {
            vcpus,
            mut control,
            waiting,
            source,
            restored,
        } = ready;
        // The next VM begins at the start again.
        self.variables_were_used = true;
        let vm = Arc::clone(&source.vm);
        let clock = Arc::clone(&source.clock);
        let repeated_end = vcpus.handle().repeated();
        control.report_ram(&restored.ram);
        control.report_clock(restored.clock);
        control.send_event(Event::Restored(Box::new(restored)));
        let Ran {
            result,
            limits,
            io,
            has_run,
        } = self.run_threads(vcpus, control, Arc::new(source), Some(waiting));
        self.saved_vm_is_gone = !has_run;
        let battery = Battery::new(0);
        self.stage = Stage::Leaving(Box::new(Leaving {
            clock: Some(clock),
            remains: Some(vm),
            vcpus: Some(repeated_end),
            io,
            // The clock has the battery.
            ..left(Box::new(Kept { battery, limits }), watch)
        }));
        result
    }
}

/// Everything until the threads of the vCPUs exist (steps 5 to 11 of S-L2).
fn commit(vm: PreparedVm, kept: Box<Kept>) -> Result<ReadyVm, (VmNotRestored, Box<Kept>)> {
    let Kept { battery, limits } = *kept;
    // Taken by the last step.
    let mut limits = Some(limits);
    let committed = vm
        .set_clocks()
        .and_then(|vm| vm.restore_vcpus())
        .and_then(|vm| vm.restore_fixed_devices())
        .and_then(|vm| vm.restore_interrupts())
        .and_then(|vm| vm.attach_pci_with(|| limits.take().expect("this is called once")));
    let result = match committed {
        Ok(committed) => committed.create_threads(),
        Err(e) => Err((
            e,
            Box::new(limits.expect("a step that fails takes no limits")),
        )),
    };
    result.map_err(|(e, limits)| {
        let limits = *limits;
        (e, Box::new(Kept { battery, limits }))
    })
}
