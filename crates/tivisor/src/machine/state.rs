//! Which operations each state of a VM allows (S-L5). This only knows values, and not how the
//! operations work.

use std::fmt;

/// What a [`Machine`](super::Machine) is doing (S-L5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum VmState {
    /// [`Machine::run`](super::Machine::run) was not called yet.
    NotStarted,
    /// The VM was restored from saved data, and its clocks and timers are not set yet. The
    /// guest continues with [`MachineHandle::resume`](super::MachineHandle::resume).
    Prepared,
    /// The vCPUs run. This includes a reset, and a VM that is about to end or to pause.
    Running,
    /// No vCPU runs until the operator resumes the VM. This includes a reset of a paused VM,
    /// and the next VM.
    Paused,
    /// The VM cannot continue, or the next one could not be created. Only the operator can
    /// change that (D-9). When the time for that is over, this stays until
    /// [`Machine::run`](super::Machine::run) returns, but a reset is refused.
    Failed,
    /// [`Machine::run`](super::Machine::run) has returned.
    Ended,
}

impl fmt::Display for VmState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotStarted => "has not started yet",
            Self::Prepared => "is restored, but has not continued yet",
            Self::Running => "is running",
            Self::Paused => "is paused",
            Self::Failed => "has failed",
            Self::Ended => "has ended",
        })
    }
}

/// Why the vCPUs are paused. They run when no reason is left, and each reason is removed separately
/// ([`MachineHandle::resume_from`](super::MachineHandle::resume_from)).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PauseReasons {
    /// Somebody has paused or saved the VM.
    pub operator: bool,
    /// The host could not write to a disk with
    /// [`WriteErrors::Pause`](crate::virtio::WriteErrors::Pause), and the disk keeps the requests.
    pub disk_error: bool,
}

impl PauseReasons {
    /// Only the operator.
    pub const OPERATOR: Self = Self {
        operator: true,
        disk_error: false,
    };
    /// Only a disk.
    pub const DISK_ERROR: Self = Self {
        operator: false,
        disk_error: true,
    };

    /// Whether there is none.
    pub fn is_empty(self) -> bool {
        self == Self::default()
    }

    /// Whether both have a reason in common.
    pub(crate) fn overlaps(self, other: Self) -> bool {
        self.operator && other.operator || self.disk_error && other.disk_error
    }
}

/// What an operator can want from a VM. Reading its state is always possible.
///
/// Not all of this can be done yet, see [`VmState::allows`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Action {
    /// Turn the power on.
    Start,
    /// Pause the vCPUs.
    Pause,
    /// Let the vCPUs continue.
    Resume,
    /// Reset without asking the guest.
    Reset,
    /// End without asking the guest. A VM that has not run is only given up.
    End,
    /// Press the power button.
    PressPowerButton,
    /// Send an NMI to the guest.
    SendNmi,
    /// Add, remove or change devices.
    Reconfigure,
    /// Save the VM. A running one is paused for that, and stays paused.
    Save,
}

impl VmState {
    /// Whether there is a VM that can continue, now or after a resume.
    pub(super) fn exists(self) -> bool {
        matches!(self, Self::Prepared | Self::Running | Self::Paused)
    }

    /// Whether this state allows the action. Something else can still prevent it, for example
    /// another operation that is not finished, or that the VM ends already.
    ///
    /// A VM that only a disk has paused ([`PauseReasons::disk_error`]) can also be paused by the
    /// operator, although this returns false.
    ///
    /// This is the rule only. [`Action::SendNmi`] is not implemented yet: no function does it,
    /// although this returns true. [`Action::Reconfigure`] is only possible inside this crate yet.
    pub fn allows(self, action: Action) -> bool {
        use Action::{End, Pause, Reset, Resume, SendNmi, Start};
        match self {
            Self::NotStarted => matches!(action, Start | End),
            // Whoever has restored it still has the data that a save would write.
            Self::Prepared => matches!(action, Resume | End),
            Self::Running => !matches!(action, Start | Resume),
            Self::Paused => !matches!(action, Start | Pause | SendNmi),
            Self::Failed => matches!(action, Reset | End),
            Self::Ended => matches!(action, Start),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The table of S-L5, with every combination.
    #[test]
    fn each_state_allows_only_its_actions() {
        use Action::*;
        use VmState::*;
        const STATES: [VmState; 6] = [NotStarted, Prepared, Running, Paused, Failed, Ended];
        for (action, allowed) in [
            (Start, [true, false, false, false, false, true]),
            (Pause, [false, false, true, false, false, false]),
            (Resume, [false, true, false, true, false, false]),
            (Reset, [false, false, true, true, true, false]),
            (End, [true, true, true, true, true, false]),
            (PressPowerButton, [false, false, true, true, false, false]),
            (SendNmi, [false, false, true, false, false, false]),
            (Reconfigure, [false, false, true, true, false, false]),
            (Save, [false, false, true, true, false, false]),
        ] {
            assert_eq!(
                STATES.map(|state| state.allows(action)),
                allowed,
                "{action:?}"
            );
        }
    }
}
