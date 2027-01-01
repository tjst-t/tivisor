//! A reset after the process that keeps the UEFI variables has failed (chapter 7 in
//! `docs/spec/05-isolation/03-launcher.md`).
//!
//! Without `tivisor-variables keep`, nobody can use the variables after a fault, and the machine ends. With
//! it, the operator can reset the VM: the thread of the machine gets another process, lets it begin, and
//! only then creates the next VM.
//!
//! **The fault stays until [`State::variables_are_back`]**, which is the only place that removes it. While
//! it is there, [`State::run_vcpus`] refuses to let a guest run, and no VM is created.

use std::sync::PoisonError;
use std::time::{Duration, Instant};

use tivisor_common::generation::Generation;

use super::activation::Activation;
use super::{Machine, Phase, Shared, State};
use crate::blockers::AfterFault;
use crate::uefi_variables::{RenewError, Variables, VariablesFault};

/// How long `keep` has for another process (7.2). It can need some time to end the last one.
const RENEWAL_TIMEOUT: Duration = Duration::from_secs(30);

/// What can happen after a fault. Without a fault, this has no meaning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Recovery {
    /// The machine ends.
    None,
    /// The operator can reset the VM until [`super::Config::failure_timeout`] is over.
    Possible,
    /// The operator has done that. If anything fails now, the machine ends.
    InProgress,
}

/// Prepares the variables at a new connection, and returns the generation to use. The last argument tells
/// whether nobody needs the result any more. Without a result, the caller of [`Machine::run`] knows why.
pub type Reopen =
    Box<dyn FnMut(&Variables, &dyn Fn() -> bool) -> Result<Generation, NotReopened> + Send>;

/// The variables could not be prepared again, or nobody needs them any more.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NotReopened;

impl State {
    /// What a fault that happens now means. A VM that is there can wait for the operator, and so can one
    /// that has failed for another reason. If somebody has asked for a reset while the VM was there, that
    /// one gets another process. When the VM is gone already, nothing is left that could wait.
    pub(super) fn recovery_after_fault(&self) -> Recovery {
        let has_vm = match self.phase {
            Phase::Running { .. } | Phase::Ending | Phase::Failed { .. } => true,
            Phase::Created | Phase::Starting | Phase::Prepared { .. } | Phase::Finished => false,
        };
        let is_possible = self.can_renew_variables() && !self.failures_are_final;
        match has_vm && is_possible {
            true => Recovery::Possible,
            false => Recovery::None,
        }
    }

    /// Whether the variables could be used again after a fault, as far as `keep` is concerned. Before the
    /// first process has begun to use them, a fault always ends the machine.
    pub(super) fn can_renew_variables(&self) -> bool {
        self.variables_are_renewable && self.activation == Activation::Done
    }

    /// What follows if the variables have failed.
    pub(super) fn after_variables_fault(&self) -> Option<AfterFault> {
        self.variables_fault?;
        Some(if self.is_too_late_for_reset() {
            AfterFault::Ends
        } else if self.reset || self.renews_variables() {
            AfterFault::IsReset
        } else {
            AfterFault::CanBeReset
        })
    }

    /// See [`super::MachineStatus::variables_can_restart`].
    pub(super) fn variables_can_restart(&self) -> bool {
        match self.after_variables_fault() {
            // As in `recovery_after_fault`: before the process has begun, a fault ends the machine.
            None => self.can_renew_variables() && !self.failures_are_final,
            Some(after) => after != AfterFault::Ends,
        }
    }

    /// Whether the variables have failed, and a reset cannot help.
    pub(super) fn has_final_fault(&self) -> bool {
        self.variables_fault.is_some() && self.recovery == Recovery::None
    }

    /// Whether a reset gets the variables back now.
    pub(super) fn renews_variables(&self) -> bool {
        self.variables_fault.is_some() && self.recovery == Recovery::InProgress
    }

    /// Whether the thread of the machine has to give up what it does for the next VM. During a renewal, the
    /// fault is no reason.
    pub(super) fn gives_up(&self) -> bool {
        self.end || self.variables_fault.is_some() && self.recovery != Recovery::InProgress
    }

    /// The reset of a VM whose variables have failed begins. From now on, that is why the machine ends if
    /// it does, and no saved data belong to what runs next.
    pub(super) fn begin_renewal(&mut self) {
        if self.variables_fault.is_none() {
            return;
        }
        self.recovery = Recovery::InProgress;
        self.activation = Activation::NotPrepared;
        self.ends_by_variables = true;
        self.unchanged_at_end = None;
    }

    /// The VM has failed. If that was a reset after a fault, something of the last VM was left, and nobody
    /// has asked for another process. The operator can try it again as long as that is possible.
    pub(super) fn renewal_has_not_begun(&mut self) {
        if self.renews_variables() {
            self.recovery = match self.variables_are_renewable {
                true => Recovery::Possible,
                false => Recovery::None,
            };
        }
    }

    /// The renewal has failed. The first reason counts. If somebody wants the end, it was only given up.
    pub(super) fn renewal_has_failed(&mut self, fault: VariablesFault) {
        if self.renews_variables() && !self.end {
            // Otherwise, this would look like the failure before the reset.
            self.variables_fault = Some(match fault {
                VariablesFault::Connection(fault) => VariablesFault::NewConnection(fault),
                other => other,
            });
            self.recovery = Recovery::None;
        }
    }

    /// The only place that removes a fault: the process at this connection has confirmed that it uses the
    /// variables, and [`Self::gives_up`] is false with the same lock.
    fn variables_are_back(&mut self) {
        self.variables_fault = None;
        self.ends_by_variables = false;
        self.recovery = Recovery::None;
    }
}

impl Shared {
    /// Lets the new process begin to use the generation, and waits for that. Returns whether it does.
    fn activate_renewed(&self, variables: &Variables, generation: Generation) -> bool {
        let mut state = self.lock();
        if state.gives_up() {
            return false;
        }
        state.activation = Activation::Asked;
        if let Err(fault) = variables.activate(generation) {
            state.renewal_has_failed(fault);
            return false;
        }
        #[cfg(test)]
        let mut state = {
            drop(state);
            super::tests::hook::reach(super::tests::hook::Point::ActivationAsked);
            self.lock()
        };
        loop {
            // First: the process can have failed after its answer. And after a cancellation, the answer
            // never counts, and whoever has canceled it ends the machine.
            if state.gives_up() {
                return false;
            }
            if state.activation == Activation::Done {
                state.variables_are_back();
                return true;
            }
            let wait = self.changed.wait(state);
            state = wait.unwrap_or_else(PoisonError::into_inner);
        }
    }
}

impl Machine {
    /// Lets the operator reset the VM after a fault of the UEFI variables, if [`Variables::can_renew`].
    /// [`Self::run`] calls `reopen` for each new connection, without a VM and on its own thread. It makes the
    /// same requests as for a start, up to [`Request::Prepare`](tivisor_common::variables::Request::Prepare),
    /// and writes the generation wherever the VM keeps it. The machine then lets the process use it.
    ///
    /// Without this, a fault always ends the machine.
    pub fn renew_variables_with(&mut self, reopen: Reopen) {
        let variables = self.plan.boot.variables();
        let is_renewable = {
            // With the lock, or a notice that this is over could come in between and be overwritten. No test
            // notices a question before the lock.
            let mut state = self.shared.lock();
            state.variables_are_renewable = variables.is_some_and(Variables::can_renew);
            state.variables_are_renewable
        };
        self.reopen = is_renewable.then_some(reopen);
    }

    /// Gets another process for the variables. Returns false if the machine has to end. The last VM is gone.
    pub(super) fn renew_variables(&mut self) -> bool {
        let Some(variables) = self.plan.boot.variables() else {
            return false;
        };
        let shared = &self.shared;
        let gives_up = || shared.lock().gives_up();
        let fail = |fault| {
            shared.lock().renewal_has_failed(fault);
            false
        };
        let limit = Instant::now() + RENEWAL_TIMEOUT;
        match variables.renew(limit, gives_up) {
            Ok(_) => {}
            Err(RenewError::Canceled) => return false,
            Err(error) => return fail(VariablesFault::NotRenewed(error)),
        }
        let generation = match self.reopen.as_mut().map(|f| f(variables, &gives_up)) {
            Some(Ok(generation)) => generation,
            Some(Err(NotReopened)) | None => return fail(VariablesFault::NotReopened),
        };
        if !shared.activate_renewed(variables, generation) {
            return false;
        }
        if let Some(limits) = self.stage.limits() {
            limits.variables_are_back();
        }
        true
    }
}
