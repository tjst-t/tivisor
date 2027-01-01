//! Why a VM cannot be saved or migrated now (chapter 6.4 of
//! `docs/spec/02-management-api/design.md`).
//!
//! [`MachineHandle::blockers`](crate::machine::MachineHandle::blockers) returns the list. This
//! module has the rules and only knows values. The start of a save applies the same rules to new
//! values, and does not rely on an earlier list.
//!
//! What the guest can cause alone is not in the list, or it could prevent the maintenance of the
//! host: a virtio device in the state NEEDS_RESET, I/O that takes less than the limit, and
//! results that the guest does not let the device write to its rings (S-Q5).

use std::time::{Duration, Instant};

use crate::machine::VmState;
use crate::pci::PciSlot;

/// How long the I/O of a device can take before it counts as [`Code::IoNotFinished`], unless the
/// caller has a shorter limit. This is the time that a save waits for the devices (D-37).
pub const IO_LIMIT: Duration = Duration::from_secs(30);

/// A reason. More can follow. Whoever does not know one looks at its [`Kind`].
///
/// Only [`Self::Busy`], [`Self::IoNotFinished`], [`Self::FailedIoHeld`], [`Self::DeviceDetached`],
/// [`Self::UefiVarsFault`], [`Self::VmFailed`], [`Self::VmNotResumed`], [`Self::TscFrequencyUnknown`] and
/// [`Self::DeviceStateNotSaveable`] are looked for yet. The parts that cause the others do not exist
/// or do not report them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Code {
    /// Another operation is not finished.
    Busy,
    /// I/O of a device takes longer than the limit.
    IoNotFinished,
    /// The device was removed, but still exists because of its I/O (S-H3).
    DevicePendingDestroy,
    /// A command of the TPM takes longer than a migration can wait (S-P2).
    TpmCommandNotFinished,
    /// The record of who may run the VM cannot be read (D-20).
    OwnershipRecordUnavailable,
    /// It is not known which side of a migration may run the VM (S-L4, S-R3).
    HandoverUnknown,
    /// The disk keeps requests that have failed, until the operator lets it continue (S-J5).
    FailedIoHeld,
    /// The host has taken the file of the device back, but the guest has not given the device back yet (4.2 in
    /// `07-hotplug.md`).
    DeviceDetached,
    /// The TPM has failed (S-P2, D-21).
    TpmFault,
    /// The UEFI variables have failed (S-F7, D-21). The VM ends. It can only be reset if another process
    /// can be started for them.
    UefiVarsFault,
    /// The VM is in the state [`VmState::Failed`], or will be when it has ended.
    VmFailed,
    /// The VM is in the state [`VmState::Prepared`].
    VmNotResumed,
    /// Nobody tells which RAM the device changes (S-U4, D-34).
    DeviceNoDirtyLog,
    /// The host could not tell the frequency of its TSC when the VM was created (S-T2).
    TscFrequencyUnknown,
    /// VMs that start in this way cannot be saved yet. All of them can now, so this is for new ones.
    MachineNotSaveable,
    /// The device cannot return its state.
    DeviceStateNotSaveable,
}

/// How a reason can go away.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    /// It can go away without an operation on the VM.
    Temporary,
    /// The operator has to do something.
    NeedsAction,
    /// It stays as long as the VM has this configuration.
    Configuration,
}

/// What a reason prevents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Operation {
    /// Saving the VM.
    Save,
    /// Moving the VM to another host while it runs.
    Migrate,
}

/// What the operator can do about a reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Remedy {
    /// Wait.
    Wait,
    /// Cancel the job that is in the way.
    CancelJob,
    /// Check the storage, or whatever else the I/O needs.
    CheckStorage,
    /// Resume the VM.
    Resume,
    /// Reset the VM.
    Reset,
    /// Try the start or the restore again.
    RetryStart,
    /// Decide with the record which side of the migration continues (S-R3).
    ResolveOwnership,
    /// Use another backend for the device.
    ReplaceBackend,
    /// Remove the device.
    Detach,
    /// Give up the restored VM.
    Discard,
    /// End the VM. It can then start on another host.
    Terminate,
}

impl Code {
    /// The name in the API.
    pub fn name(self) -> &'static str {
        match self {
            Self::Busy => "busy",
            Self::IoNotFinished => "io_not_finished",
            Self::DevicePendingDestroy => "device_pending_destroy",
            Self::TpmCommandNotFinished => "tpm_command_not_finished",
            Self::OwnershipRecordUnavailable => "ownership_record_unavailable",
            Self::HandoverUnknown => "handover_unknown",
            Self::FailedIoHeld => "failed_io_held",
            Self::DeviceDetached => "device_detached",
            Self::TpmFault => "tpm_fault",
            Self::UefiVarsFault => "uefi_vars_fault",
            Self::VmFailed => "vm_failed",
            Self::VmNotResumed => "vm_not_resumed",
            Self::DeviceNoDirtyLog => "device_no_dirty_log",
            Self::TscFrequencyUnknown => "tsc_frequency_unknown",
            Self::MachineNotSaveable => "machine_not_saveable",
            Self::DeviceStateNotSaveable => "device_state_not_saveable",
        }
    }

    /// What a human should know, as the end of a sentence.
    pub fn text(self) -> &'static str {
        match self {
            Self::Busy => "another operation is not finished",
            Self::IoNotFinished => "its I/O takes too long",
            Self::DevicePendingDestroy => "it is being removed",
            Self::TpmCommandNotFinished => "a command of the TPM takes too long",
            Self::OwnershipRecordUnavailable => "the record of who may run the VM is not readable",
            Self::HandoverUnknown => "it is not known which host may run the VM",
            Self::FailedIoHeld => {
                "it keeps writes that have failed, until it tries them again (tivisor resume --retry-disks)"
            }
            Self::DeviceDetached => {
                "it was detached by force, until the guest gives it back or the VM is reset"
            }
            Self::TpmFault => "the TPM has failed",
            Self::UefiVarsFault => "the UEFI variables have failed",
            Self::VmFailed => "the VM has failed",
            Self::VmNotResumed => "the VM is restored, but has not continued yet",
            Self::DeviceNoDirtyLog => "nobody tells which RAM it changes",
            Self::TscFrequencyUnknown => "the host does not tell the frequency of its TSC",
            Self::MachineNotSaveable => "a VM that starts in this way cannot be saved yet",
            Self::DeviceStateNotSaveable => "this kind of device cannot be saved yet",
        }
    }

    /// How this can go away.
    pub fn kind(self) -> Kind {
        match self {
            Self::Busy
            | Self::IoNotFinished
            | Self::DevicePendingDestroy
            | Self::TpmCommandNotFinished
            | Self::OwnershipRecordUnavailable => Kind::Temporary,
            Self::HandoverUnknown
            | Self::FailedIoHeld
            | Self::DeviceDetached
            | Self::TpmFault
            | Self::UefiVarsFault
            | Self::VmFailed
            | Self::VmNotResumed => Kind::NeedsAction,
            Self::DeviceNoDirtyLog
            | Self::TscFrequencyUnknown
            | Self::MachineNotSaveable
            | Self::DeviceStateNotSaveable => Kind::Configuration,
        }
    }

    /// What this prevents.
    pub fn operations(self) -> &'static [Operation] {
        match self {
            Self::TpmCommandNotFinished
            | Self::OwnershipRecordUnavailable
            | Self::DeviceNoDirtyLog => &[Operation::Migrate],
            Self::Busy
            | Self::IoNotFinished
            | Self::DevicePendingDestroy
            | Self::HandoverUnknown
            | Self::FailedIoHeld
            | Self::DeviceDetached
            | Self::TpmFault
            | Self::UefiVarsFault
            | Self::VmFailed
            | Self::VmNotResumed
            | Self::TscFrequencyUnknown
            | Self::MachineNotSaveable
            | Self::DeviceStateNotSaveable => &[Operation::Save, Operation::Migrate],
        }
    }

    /// What can usually be done about this. The first one is what to try first. [`Blocker::remedies`] can
    /// be others.
    pub fn remedies(self) -> &'static [Remedy] {
        use Remedy::*;
        match self {
            // Pausing and resuming are no jobs, so they cannot be canceled. The API limits them.
            Self::Busy => &[Wait],
            Self::IoNotFinished | Self::DevicePendingDestroy => &[Wait, CheckStorage, Terminate],
            Self::TpmCommandNotFinished => &[Wait, Terminate],
            // Not the end of the VM: without the record, it could not start anywhere.
            Self::OwnershipRecordUnavailable => &[Wait],
            Self::HandoverUnknown => &[ResolveOwnership],
            Self::FailedIoHeld => &[CheckStorage, Resume, Reset],
            Self::DeviceDetached => &[Wait, Reset, Terminate],
            Self::TpmFault => &[Reset, RetryStart],
            // No reset, unless there can be another process for them.
            Self::UefiVarsFault => &[RetryStart],
            Self::VmFailed => &[Reset, Terminate],
            Self::VmNotResumed => &[Resume, Discard],
            Self::DeviceNoDirtyLog => &[ReplaceBackend, Terminate],
            Self::TscFrequencyUnknown | Self::MachineNotSaveable => &[Terminate],
            // No device can be removed yet.
            Self::DeviceStateNotSaveable => &[Terminate],
        }
    }
}

impl Kind {
    /// The name in the API.
    pub fn name(self) -> &'static str {
        match self {
            Self::Temporary => "temporary",
            Self::NeedsAction => "needs_action",
            Self::Configuration => "configuration",
        }
    }
}

impl Operation {
    /// The name in the API.
    pub fn name(self) -> &'static str {
        match self {
            Self::Save => "save",
            Self::Migrate => "migrate",
        }
    }
}

impl Remedy {
    /// The name in the API.
    pub fn name(self) -> &'static str {
        match self {
            Self::Wait => "wait",
            Self::CancelJob => "cancel_job",
            Self::CheckStorage => "check_storage",
            Self::Resume => "resume",
            Self::Reset => "reset",
            Self::RetryStart => "retry_start",
            Self::ResolveOwnership => "resolve_ownership",
            Self::ReplaceBackend => "replace_backend",
            Self::Detach => "detach",
            Self::Discard => "discard",
            Self::Terminate => "terminate",
        }
    }
}

/// One reason why the VM cannot be saved or migrated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Blocker {
    /// The reason. It also tells the kind and the operations.
    pub code: Code,
    /// The PCI slot of the device. `None` if this is about the whole VM.
    pub slot: Option<PciSlot>,
    /// When this began. For [`Code::IoNotFinished`], this is when the oldest I/O began, or when it
    /// could last have gone back to its queue. `None` if it is not known, or if it was so from the
    /// start.
    pub since: Option<Instant>,
    /// What can be done about it now. The first one is what to try first.
    pub remedies: &'static [Remedy],
}

impl Blocker {
    /// With the remedies that it usually has.
    pub(crate) fn new(code: Code, slot: Option<PciSlot>, since: Option<Instant>) -> Self {
        Self {
            code,
            slot,
            since,
            remedies: code.remedies(),
        }
    }
}

/// What can follow after the UEFI variables have failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AfterFault {
    /// The machine ends, and refuses a reset.
    Ends,
    /// It waits for a reset, which starts another process for them.
    CanBeReset,
    /// That has begun.
    IsReset,
}

/// What the rules need to know about a VM.
#[derive(Debug, Clone)]
pub(crate) struct Facts {
    pub(crate) state: VmState,
    /// Since when it is in this state, if that is known.
    pub(crate) state_since: Option<Instant>,
    /// When the operation began that is not finished. An operation that asks for itself leaves
    /// itself out.
    pub(crate) busy_since: Option<Instant>,
    /// If the UEFI variables have failed.
    pub(crate) variables_fault: Option<AfterFault>,
    /// Whether the clocks cannot be saved. False while there is no VM.
    pub(crate) tsc_is_unknown: bool,
    /// Empty while there is no VM, for example during a reset.
    pub(crate) devices: Vec<DeviceFacts>,
}

/// What the rules need to know about a device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DeviceFacts {
    pub(crate) slot: PciSlot,
    pub(crate) is_saveable: bool,
    /// When its oldest I/O began, or could last have gone back to its queue.
    pub(crate) oldest_io: Option<Instant>,
    /// Since when it keeps requests that have failed.
    pub(crate) failed_io: Option<Instant>,
    /// Since when it does not have its file any more.
    pub(crate) detached: Option<Instant>,
}

impl Facts {
    /// All reasons at the time `now`: first those of the whole VM, and then those of each device.
    /// I/O counts if it takes longer than `io_limit`.
    pub(crate) fn blockers(&self, io_limit: Duration, now: Instant) -> Vec<Blocker> {
        let by_state = match self.state {
            // There is nothing to save or to migrate.
            VmState::NotStarted | VmState::Ended => return Vec::new(),
            // The VM is as good as gone, and another one follows.
            _ if self.variables_fault == Some(AfterFault::IsReset) => None,
            VmState::Failed => Some(Code::VmFailed),
            // Nobody can resume it.
            _ if self.variables_fault.is_some() => None,
            VmState::Prepared => Some(Code::VmNotResumed),
            VmState::Running | VmState::Paused => None,
        };
        let of_vm = |code, since| Blocker::new(code, None, since);
        let mut blockers = Vec::new();
        blockers.extend(self.variables_fault.map(|after| Blocker {
            remedies: match after {
                AfterFault::Ends => Code::UefiVarsFault.remedies(),
                AfterFault::CanBeReset => &[Remedy::Reset, Remedy::Terminate],
                AfterFault::IsReset => &[Remedy::Wait, Remedy::Terminate],
            },
            ..of_vm(Code::UefiVarsFault, self.state_since)
        }));
        blockers.extend(by_state.map(|code| {
            let blocker = of_vm(code, self.state_since);
            match self.variables_fault {
                // It would be refused.
                Some(AfterFault::Ends) if code == Code::VmFailed => Blocker {
                    remedies: &[Remedy::Terminate],
                    ..blocker
                },
                _ => blocker,
            }
        }));
        blockers.extend(self.busy_since.map(|since| of_vm(Code::Busy, Some(since))));
        let tsc = Code::TscFrequencyUnknown;
        blockers.extend(self.tsc_is_unknown.then(|| of_vm(tsc, None)));
        for device in &self.devices {
            let slot = Some(device.slot);
            let since = device.oldest_io;
            if since.is_some_and(|since| now.saturating_duration_since(since) > io_limit) {
                let code = Code::IoNotFinished;
                blockers.push(Blocker::new(code, slot, since));
            }
            if let since @ Some(_) = device.failed_io {
                let code = Code::FailedIoHeld;
                blockers.push(Blocker::new(code, slot, since));
            }
            if let since @ Some(_) = device.detached {
                let code = Code::DeviceDetached;
                blockers.push(Blocker::new(code, slot, since));
            }
            if !device.is_saveable {
                let code = Code::DeviceStateNotSaveable;
                let since = None;
                blockers.push(Blocker::new(code, slot, since));
            }
        }
        blockers
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machine::Action;

    const MOMENT: Duration = Duration::from_nanos(1);

    fn facts(state: VmState) -> Facts {
        Facts {
            state,
            state_since: None,
            busy_since: None,
            variables_fault: None,
            tsc_is_unknown: false,
            devices: Vec::new(),
        }
    }

    fn device(slot: PciSlot, oldest_io: Option<Instant>) -> DeviceFacts {
        DeviceFacts {
            slot,
            is_saveable: true,
            oldest_io,
            failed_io: None,
            detached: None,
        }
    }

    fn blocker(code: Code, slot: Option<PciSlot>, since: Option<Instant>) -> Blocker {
        Blocker::new(code, slot, since)
    }

    /// The table in 6.4, with the remedies that exist.
    #[test]
    fn every_code_is_in_the_table() {
        const TABLE: &str = "
            busy | temporary | save migrate | wait
            io_not_finished | temporary | save migrate | wait check_storage terminate
            device_pending_destroy | temporary | save migrate | wait check_storage terminate
            tpm_command_not_finished | temporary | migrate | wait terminate
            ownership_record_unavailable | temporary | migrate | wait
            handover_unknown | needs_action | save migrate | resolve_ownership
            failed_io_held | needs_action | save migrate | check_storage resume reset
            device_detached | needs_action | save migrate | wait reset terminate
            tpm_fault | needs_action | save migrate | reset retry_start
            uefi_vars_fault | needs_action | save migrate | retry_start
            vm_failed | needs_action | save migrate | reset terminate
            vm_not_resumed | needs_action | save migrate | resume discard
            device_no_dirty_log | configuration | migrate | replace_backend terminate
            tsc_frequency_unknown | configuration | save migrate | terminate
            machine_not_saveable | configuration | save migrate | terminate
            device_state_not_saveable | configuration | save migrate | terminate";
        use Code::*;
        let codes = [
            Busy,
            IoNotFinished,
            DevicePendingDestroy,
            TpmCommandNotFinished,
            OwnershipRecordUnavailable,
            HandoverUnknown,
            FailedIoHeld,
            DeviceDetached,
            TpmFault,
            UefiVarsFault,
            VmFailed,
            VmNotResumed,
            DeviceNoDirtyLog,
            TscFrequencyUnknown,
            MachineNotSaveable,
            DeviceStateNotSaveable,
        ];
        let rows = codes.map(|code| {
            let operations: Vec<_> = code.operations().iter().map(|o| o.name()).collect();
            let remedies: Vec<_> = code.remedies().iter().map(|r| r.name()).collect();
            let (name, kind) = (code.name(), code.kind().name());
            let (operations, remedies) = (operations.join(" "), remedies.join(" "));
            format!("{name} | {kind} | {operations} | {remedies}")
        });
        let table: Vec<_> = TABLE.trim().lines().map(str::trim).collect();
        assert_eq!(rows.as_slice(), table);
        // No code uses these yet.
        let others = [Remedy::CancelJob, Remedy::Detach].map(Remedy::name);
        assert_eq!(others, ["cancel_job", "detach"]);
    }

    #[test]
    fn a_state_that_refuses_a_save_is_a_reason() {
        use VmState::*;
        let since = Some(Instant::now());
        for state in [NotStarted, Prepared, Running, Paused, Failed, Ended] {
            let mut facts = facts(state);
            facts.state_since = since;
            let expected = match state {
                Prepared => vec![blocker(Code::VmNotResumed, None, since)],
                Failed => vec![blocker(Code::VmFailed, None, since)],
                _ => vec![],
            };
            let blockers = facts.blockers(IO_LIMIT, Instant::now());
            assert_eq!(blockers, expected, "{state:?}");
            // The rules of S-L5 are the same, unless there is no VM.
            let refuses = |b: &Blocker| b.code.operations().contains(&Operation::Save);
            let exists = !matches!(state, NotStarted | Ended);
            assert_eq!(
                blockers.iter().any(refuses),
                exists && !state.allows(Action::Save),
                "{state:?}"
            );
        }
    }

    /// Only what would be accepted is a remedy.
    #[test]
    fn a_fault_of_the_variables_tells_whether_a_reset_helps() {
        use AfterFault::*;
        use VmState::*;
        for (state, after, expected) in [
            (Running, Ends, "uefi_vars_fault: retry_start"),
            (Prepared, Ends, "uefi_vars_fault: retry_start"),
            (
                Failed,
                Ends,
                "uefi_vars_fault: retry_start, vm_failed: terminate",
            ),
            (
                Failed,
                CanBeReset,
                "uefi_vars_fault: reset terminate, vm_failed: reset terminate",
            ),
            (Running, CanBeReset, "uefi_vars_fault: reset terminate"),
            (Running, IsReset, "uefi_vars_fault: wait terminate"),
            (Failed, IsReset, "uefi_vars_fault: wait terminate"),
            (Ended, Ends, ""),
        ] {
            let since = Some(Instant::now());
            let facts = Facts {
                variables_fault: Some(after),
                state_since: since,
                ..facts(state)
            };
            let blockers = facts.blockers(IO_LIMIT, Instant::now());
            assert!(blockers.iter().all(|b| b.since == since));
            let text = blockers.iter().map(|b| {
                let remedies: Vec<_> = b.remedies.iter().map(|r| r.name()).collect();
                format!("{}: {}", b.code.name(), remedies.join(" "))
            });
            let text: Vec<_> = text.collect();
            assert_eq!(text.join(", "), expected, "{state:?} {after:?}");
        }
    }

    #[test]
    fn an_operation_is_a_reason_until_it_ends() {
        let since = Instant::now();
        let mut facts = facts(VmState::Paused);
        facts.busy_since = Some(since);
        let busy = blocker(Code::Busy, None, Some(since));
        assert_eq!(facts.blockers(IO_LIMIT, since), [busy]);
        facts.busy_since = None;
        assert_eq!(facts.blockers(IO_LIMIT, since), []);
    }

    #[test]
    fn io_is_a_reason_only_after_the_limit() {
        let since = Instant::now();
        let mut facts = facts(VmState::Running);
        facts.devices = vec![device(2.into(), None), device(3.into(), Some(since))];
        let late = [blocker(Code::IoNotFinished, Some(3.into()), Some(since))];
        for limit in [IO_LIMIT, Duration::ZERO] {
            assert_eq!(facts.blockers(limit, since + limit), []);
            assert_eq!(facts.blockers(limit, since + limit + MOMENT), late);
        }
        assert_eq!(IO_LIMIT, Duration::from_secs(30));
        // It has begun after the caller has looked at the clock.
        assert_eq!(facts.blockers(Duration::ZERO, since - MOMENT), []);
        // The oldest one has ended, and another one is younger.
        let now = since + IO_LIMIT + MOMENT;
        facts.devices[1].oldest_io = Some(since + MOMENT);
        assert_eq!(facts.blockers(IO_LIMIT, now), []);
        facts.devices[1].oldest_io = None;
        assert_eq!(facts.blockers(IO_LIMIT, now), []);
    }

    #[test]
    fn a_device_without_a_state_is_a_reason() {
        let now = Instant::now();
        let mut facts = facts(VmState::Running);
        facts.devices = vec![device(2.into(), None), device(3.into(), None)];
        facts.devices[1].is_saveable = false;
        let reason = blocker(Code::DeviceStateNotSaveable, Some(3.into()), None);
        assert_eq!(facts.blockers(IO_LIMIT, now), [reason]);
        facts.devices.pop();
        assert_eq!(facts.blockers(IO_LIMIT, now), []);
    }

    #[test]
    fn failed_io_that_a_device_keeps_is_a_reason() {
        let since = Instant::now();
        let mut facts = facts(VmState::Running);
        facts.devices = vec![device(2.into(), None), device(3.into(), None)];
        facts.devices[1].failed_io = Some(since);
        // At once, because it does not end without the operator.
        let reason = blocker(Code::FailedIoHeld, Some(3.into()), Some(since));
        assert_eq!(facts.blockers(IO_LIMIT, since), [reason]);
        facts.devices[1].failed_io = None;
        assert_eq!(facts.blockers(IO_LIMIT, since), []);
    }

    /// One reason does not hide another one, so that the operator sees all of them at once.
    #[test]
    fn all_reasons_are_returned() {
        let since = Instant::now();
        let mut facts = facts(VmState::Failed);
        facts.busy_since = Some(since);
        facts.tsc_is_unknown = true;
        facts.devices = vec![device(2.into(), Some(since)), device(5.into(), Some(since))];
        facts.devices[0].is_saveable = false;
        facts.devices[0].failed_io = Some(since);
        assert_eq!(
            facts.blockers(Duration::ZERO, since + MOMENT),
            [
                blocker(Code::VmFailed, None, None),
                blocker(Code::Busy, None, Some(since)),
                blocker(Code::TscFrequencyUnknown, None, None),
                blocker(Code::IoNotFinished, Some(2.into()), Some(since)),
                blocker(Code::FailedIoHeld, Some(2.into()), Some(since)),
                blocker(Code::DeviceStateNotSaveable, Some(2.into()), None),
                blocker(Code::IoNotFinished, Some(5.into()), Some(since)),
            ]
        );
        // After the end, there is nothing left to save.
        facts.state = VmState::Ended;
        assert_eq!(facts.blockers(Duration::ZERO, since + MOMENT), []);
    }
}
