//! What the API tells about the VM, and how it is written. The meaning of each member is in the
//! definition of the interface.

use std::io;
use std::time::{Duration, Instant, SystemTime};

use tivisor_common::random;

use crate::blockers::{Blocker, Code, Remedy};
use crate::control::ResetReason;
use crate::device_names::{DeviceId, DeviceNames};
use crate::devices::Health;
use crate::isolation::{Files, IsolationStatus, SystemCalls};
use crate::json::{ObjectWriter, ValueWriter};
use crate::machine::{
    Activity, ChangedSinceSave, MachineStatus, OperationError, PauseReasons, PowerButtonError,
    VmState,
};
use crate::pci::PciSlot;
use crate::save::{Progress, SaveError, SaveFiles, Saved, SavedMoment};

use super::console::Console;
use super::events::Events;
use super::jobs::{self, Jobs};

/// The longest texts of a reply, in bytes. With these, the status of every VM fits into one
/// message.
const DEVICE_ERROR: usize = 512;
const ERROR: usize = 4096;
const TRIPLE_FAULT: usize = 1024;

/// What a client can ask about. The thread for the requests calls these functions, so they have to
/// return soon, and must not make system calls that this thread may not make. Only
/// [`Self::pause`], [`Self::resume`] and [`Self::save`] can take long, because they have a thread of
/// their own.
///
/// The operations fail with [`OperationError::Ended`] or [`PowerButtonError::NotRunning`] when the
/// process waits for the guest to turn its power off, or ends. They tell the client nothing more
/// about the reason than [`Self::status`] does after them.
pub trait Operator {
    /// Identifies this process among all that have used the same socket.
    fn instance(&self) -> &str;

    /// Whether a request can have been meant for the VM of another process, because it had waited in
    /// the same socket. Everything that changes something then needs the instance.
    fn requires_instance(&self) -> bool;

    /// What the VM is doing now.
    fn status(&self) -> Status;

    /// The events that [`Status::sequence`] counts.
    fn events(&self) -> &Events;

    /// The names of the devices that the VM has now, as in [`Status::names`].
    fn names(&self) -> DeviceNames;

    /// The serial port of the VM, and of those that follow after a reset.
    fn console(&self) -> &Console;

    /// Pauses the VM ([`MachineHandle::pause`](crate::machine::MachineHandle::pause)).
    fn pause(&self, timeout: Duration) -> Result<(), OperationError>;

    /// Removes these reasons for a pause, and lets the VM continue if there is no other one
    /// ([`MachineHandle::resume_from`](crate::machine::MachineHandle::resume_from)).
    fn resume(&self, reasons: PauseReasons, timeout: Duration) -> Result<(), OperationError>;

    /// The jobs of the process. It has to end them ([`Jobs::end`]) before its last event.
    fn jobs(&self) -> &Jobs;

    /// Saves the VM, and leaves it paused
    /// ([`MachineHandle::save_with_progress`](crate::machine::MachineHandle::save_with_progress)).
    /// If that fails, this tells the user of the process the reason, because the client only learns
    /// what it can use.
    fn save(
        &self,
        files: &SaveFiles<'_>,
        timeout: Duration,
        canceled: &dyn Fn() -> bool,
        progress: &Progress,
    ) -> Result<Saved, SaveError>;

    /// Whether the VM has done nothing since this save
    /// ([`MachineHandle::is_unchanged_since`](crate::machine::MachineHandle::is_unchanged_since)).
    fn is_unchanged_since(&self, moment: SavedMoment) -> bool;

    /// Presses the power button if the guest reacts to it
    /// ([`MachineHandle::ask_to_turn_off`](crate::machine::MachineHandle::ask_to_turn_off)).
    fn press_power_button(&self) -> Result<(), PowerButtonError>;

    /// Resets the VM, and returns the number of the VM to wait for
    /// ([`MachineHandle::reset`](crate::machine::MachineHandle::reset)).
    fn reset(&self) -> Result<u64, OperationError>;

    /// Ends the VM and the process without asking the guest. If they end already, this changes
    /// nothing. The process waits for a short time until the reply is sent ([`Replies`]).
    ///
    /// With `unchanged_since`, it only does that if [`Self::is_unchanged_since`] is true, which is
    /// decided at the same moment. If they end already, this only tells whether that is true.
    ///
    /// To ask another thread for the end of the process, this may send it [`END_SIGNAL`].
    ///
    /// [`Replies`]: super::Replies
    /// [`END_SIGNAL`]: super::END_SIGNAL
    fn terminate(&self, unchanged_since: Option<SavedMoment>) -> Result<(), ChangedSinceSave>;
}

/// A name for [`Operator::instance`] that no other process has.
pub fn new_instance() -> io::Result<String> {
    Ok(random::id()?
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

/// Everything that a client can read about the VM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    /// How many events there were ([`Events::last`]). Read before everything else.
    pub sequence: u64,
    /// The VM.
    pub vm: Vm,
    /// Whether a signal has asked the guest to turn its power off, and the process still waits for
    /// that.
    pub is_shutting_down: bool,
    /// Whether it is decided how the process ends. Whatever the VM still does has no effect on that.
    pub is_over: bool,
    /// Why the process ends, if the VM does not know it: it could not be created, or the process has
    /// a defect.
    pub error: Option<String>,
    /// Bytes. 0 if it is not known yet, because the VM comes from saved data that nobody has read.
    pub ram: u64,
    /// The names of the devices by their PCI slot, for example `disks/disk0`. Others are not
    /// reported.
    pub names: Vec<(PciSlot, DeviceId)>,
    /// What prevents a save or a migration
    /// ([`MachineHandle::blockers`](crate::machine::MachineHandle::blockers)).
    pub blockers: Vec<Blocker>,
    /// The number of the job that is in progress ([`Jobs::running`]).
    pub job: Option<u64>,
    /// What the process has given up.
    pub isolation: IsolationStatus,
}

/// The VM of a [`Status`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Vm {
    /// There is none yet. If the process is over, there will not be one.
    Creating,
    /// It exists.
    Created(MachineStatus),
}

/// The part of the status that is also in every error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Summary {
    pub(super) state: &'static str,
    pub(super) activity: Option<&'static str>,
    /// Empty unless the state is `paused`.
    pub(super) pause_reasons: PauseReasons,
    pub(super) boot: u64,
    sequence: u64,
    /// Not written, because only some replies need these. They are as in [`Status`].
    pub(super) names: Vec<(PciSlot, DeviceId)>,
    pub(super) job: Option<u64>,
}

impl Status {
    /// Why the VM or the process has failed.
    pub(super) fn error(&self) -> Option<&String> {
        let of_vm = match &self.vm {
            Vm::Created(vm) => vm.error.as_ref(),
            Vm::Creating => None,
        };
        self.error.as_ref().or(of_vm)
    }

    pub(super) fn summary(&self) -> Summary {
        let (state, activity, boot) = match &self.vm {
            Vm::Creating => ("creating", None, 0),
            Vm::Created(vm) => {
                let state = match vm.state {
                    VmState::NotStarted => "creating",
                    VmState::Running | VmState::Paused if !vm.has_started => "creating",
                    VmState::Prepared => "prepared",
                    VmState::Running => "running",
                    VmState::Paused => "paused",
                    VmState::Failed => "failed",
                    VmState::Ended => "ended",
                };
                let activity = match vm.activity {
                    Some(Activity::Ending) => Some("ending"),
                    _ if self.is_shutting_down && vm.state != VmState::Ended => {
                        Some("shutting_down")
                    }
                    None => None,
                    Some(Activity::Resetting) => Some("resetting"),
                    Some(Activity::Pausing) => Some("pausing"),
                    Some(Activity::Resuming) => Some("resuming"),
                    Some(Activity::Saving) => Some("saving"),
                };
                (state, activity, vm.boot)
            }
        };
        let (state, activity) = match &self.error {
            _ if self.is_over || state == "ended" => ("ended", None),
            Some(_) => (state, Some("ending")),
            None => (state, activity),
        };
        Summary {
            state,
            activity,
            pause_reasons: match (&self.vm, state) {
                (Vm::Created(vm), "paused") => vm.pause_reasons,
                _ => PauseReasons::default(),
            },
            boot,
            sequence: self.sequence,
            names: self.names.clone(),
            job: self.job,
        }
    }

    /// Writes the type `Status` of the definition.
    pub(super) fn write(&self, instance: &str, to: ValueWriter<'_>) {
        let vm = match &self.vm {
            Vm::Created(vm) => Some(vm),
            Vm::Creating => None,
        };
        // Until the process has ended, there can still be something of it.
        let alive = vm.filter(|_| !self.is_over);
        to.object(|status| {
            status.member("instance").string(instance);
            self.summary().write(status.member("summary"));
            status.member("vcpus").array(|vcpus| {
                for vcpu in alive.iter().flat_map(|vm| &vm.vcpus) {
                    vcpus.element().object(|object| {
                        object.member("id").integer(vcpu.vcpu);
                        object.member("thread").integer(vcpu.thread);
                    });
                }
            });
            status.member("ram_bytes").integer(self.ram);
            status.member("devices").array(|devices| {
                for (slot, health) in alive.iter().flat_map(|vm| &vm.devices) {
                    let Some((_, name)) = self.names.iter().find(|(s, _)| s == slot) else {
                        continue;
                    };
                    devices
                        .element()
                        .object(|to| write_device(&name.id, *slot, health, to));
                }
            });
            if let Some((vm, health)) = vm.and_then(|vm| Some((vm, vm.variables.as_ref()?))) {
                status.member("uefi_variables").object(|variables| {
                    write_health(health, variables);
                    variables
                        .member("can_restart")
                        .boolean(vm.variables_can_restart);
                });
            }
            status
                .member("resets")
                .object(|resets| write_resets(vm, resets));
            // After the end, there is nothing to save.
            let blockers = alive.map_or(&[][..], |_| &self.blockers);
            write_blockers(blockers, &self.names, self.job, status.member("blockers"));
            write_isolation(&self.isolation, status.member("isolation"));
            if let Some(error) = self.error() {
                status.member("error").shortened(one_line(error), ERROR);
            }
        });
    }
}

impl Summary {
    pub(super) fn write(&self, to: ValueWriter<'_>) {
        to.object(|summary| {
            summary.member("state").string(self.state);
            if let Some(activity) = self.activity {
                summary.member("activity").string(activity);
            }
            summary.member("pause_reasons").array(|reasons| {
                for reason in reason_names(self.pause_reasons) {
                    reasons.element().string(reason);
                }
            });
            summary.member("boot").integer(self.boot);
            summary.member("sequence").integer(self.sequence);
        });
    }
}

/// Writes the type `[]Blocker` of the definition. `job` is the one that runs.
pub(super) fn write_blockers(
    blockers: &[Blocker],
    names: &[(PciSlot, DeviceId)],
    job: Option<u64>,
    to: ValueWriter<'_>,
) {
    let (now, unix) = (Instant::now(), SystemTime::now());
    let unix_ms = |since: Instant| {
        let time = unix.checked_sub(now.saturating_duration_since(since))?;
        let since_epoch = time.duration_since(SystemTime::UNIX_EPOCH).ok()?;
        u64::try_from(since_epoch.as_millis()).ok()
    };
    to.array(|array| {
        for blocker in blockers {
            let &Blocker {
                code, slot, since, ..
            } = blocker;
            let remedies = blocker.remedies;
            array.element().object(|blocker| {
                blocker.member("code").string(code.name());
                blocker.member("kind").string(code.kind().name());
                blocker.member("operations").array(|operations| {
                    for operation in code.operations() {
                        operations.element().string(operation.name());
                    }
                });
                if let Some((_, name)) = names.iter().find(|(s, _)| Some(*s) == slot) {
                    blocker.member("device").string(&name.id);
                }
                let job = job.filter(|_| code == Code::Busy);
                if let Some(job) = job {
                    blocker.member("job").string(&jobs::name(job));
                }
                if let Some(since) = since.and_then(unix_ms) {
                    blocker.member("since_ms").integer(since);
                }
                blocker.member("actions").array(|actions| {
                    let cancel = job.map(|_| &Remedy::CancelJob);
                    for remedy in remedies.iter().chain(cancel) {
                        actions.element().string(remedy.name());
                    }
                });
            });
        }
    });
}

/// The registers of a vCPU, for example, are a table in the messages.
pub(super) fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn write_device(name: &str, slot: PciSlot, health: &Health, to: &mut ObjectWriter<'_>) {
    to.member("id").string(name);
    to.member("slot").integer(slot.device());
    write_health(health, to);
}

fn write_health(health: &Health, to: &mut ObjectWriter<'_>) {
    let (state, error) = match health {
        Health::Works => ("active", None),
        Health::Failed(error) => ("failed", Some(error)),
        Health::Waits(error) => ("waiting", Some(error)),
    };
    to.member("state").string(state);
    if let Some(error) = error {
        to.member("error").shortened(error, DEVICE_ERROR);
    }
}

/// The names of the definition.
pub(super) fn reason_names(reasons: PauseReasons) -> &'static [&'static str] {
    match (reasons.operator, reasons.disk_error) {
        (false, false) => &[],
        (true, false) => &["operator"],
        (false, true) => &["disk_error"],
        (true, true) => &["operator", "disk_error"],
    }
}

pub(super) fn reset_reason(reason: ResetReason) -> &'static str {
    match reason {
        ResetReason::Guest => "guest",
        ResetReason::TripleFault => "triple_fault",
        ResetReason::Operator => "operator",
    }
}

fn write_resets(vm: Option<&MachineStatus>, to: &mut ObjectWriter<'_>) {
    let resets = vm.map(|vm| &vm.resets);
    to.member("count").integer(resets.map_or(0, |r| r.count));
    if let Some(reason) = resets.and_then(|r| r.last) {
        to.member("last_reason").string(reset_reason(reason));
    }
    if let Some(fault) = resets.and_then(|r| r.last_triple_fault.as_ref()) {
        to.member("last_triple_fault")
            .shortened(one_line(fault), TRIPLE_FAULT);
    }
}

fn write_isolation(isolation: &IsolationStatus, to: ValueWriter<'_>) {
    to.object(|to| {
        to.member("enabled").boolean(isolation.is_enabled());
        to.member("seccomp").string(match isolation.system_calls {
            SystemCalls::Pending => "pending",
            SystemCalls::Restricted => "all",
            SystemCalls::SomeThreads => "some",
        });
        let (state, error) = match &isolation.files {
            Files::Pending => ("pending", None),
            Files::Restricted => ("active", None),
            Files::Unsupported(error) => ("unsupported", Some(error)),
            Files::Off => ("off", None),
        };
        to.member("landlock").string(state);
        if let Some(error) = error {
            to.member("error").shortened(error, DEVICE_ERROR);
        }
    });
}
