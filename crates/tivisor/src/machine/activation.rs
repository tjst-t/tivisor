//! The moment when the process that keeps the UEFI variables begins to use the generation of this start
//! (7.2 in `06-variable-service.md`).
//!
//! It is just before the first vCPU runs, and [`State::run_vcpus`] is the one place for all ways to get
//! there. The devices of a restored VM begin earlier and elsewhere (`Machine::run_threads`), so such a
//! VM is refused if it has variables: this does not work for it yet (#345).
//!
//! That process can need long, so nobody waits for it with a lock: the thread `variables` lets the
//! vCPUs run when the answer is there. Until then, they are paused, and everything else works as usual.

use std::time::Instant;

use tivisor_common::generation::Generation;

use super::{Operation, OperationError, Progress, State};
use crate::limit::Limit;
use crate::stop::REPEAT;
use crate::uefi_variables::VariablesFault;
use crate::vcpu_threads::ThreadsHandle;

/// Belongs to the machine and not to one VM: it happens once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Activation {
    /// No other process keeps the variables.
    NotNeeded,
    /// Nobody has told the generation ([`super::Machine::use_variables`]).
    NotPrepared,
    /// Nothing of a VM has wanted to run yet.
    Prepared(Generation),
    /// The other process was asked, and has not answered.
    Asked,
    /// It has answered after [`super::MachineHandle::cancel_operations`]. Somebody relies on the guest
    /// not running before [`super::Machine::run`] returns.
    DoneTooLate,
    Done,
}

impl State {
    /// Whether nothing of a VM has run yet, and will not until the other process has answered.
    pub(super) fn waits_for_variables(&self) -> bool {
        !matches!(self.activation, Activation::NotNeeded | Activation::Done)
    }

    /// Whether the vCPUs may run. Otherwise this asks the other process, but only once, and
    /// [`Self::variables_have_begun`] continues.
    pub(super) fn variables_are_active(&mut self, vcpus: &ThreadsHandle) -> bool {
        // After a cancellation, somebody relies on the guest not running.
        if let Activation::Prepared(generation) = &self.activation
            && !self.cancels_operations
        {
            match vcpus.activate_variables(generation.clone()) {
                // The other process may change something whatever it answers. Nobody sees the state
                // before this.
                Ok(true) => {
                    self.has_continued = true;
                    self.activation = Activation::Asked;
                }
                // This VM ends, so it does not need them, but another one can follow.
                Ok(false) => {}
                Err(fault) => self.variables_have_failed(fault),
            }
        }
        !self.waits_for_variables()
    }

    /// The other process uses the generation, so the vCPUs can run, unless there is another reason why
    /// not. This sends no signals to them, and never drops the last reference to a VM.
    pub(super) fn variables_have_begun(&mut self) {
        if self.cancels_operations {
            self.activation = Activation::DoneTooLate;
            return;
        }
        self.activation = Activation::Done;
        // Without an announced VM, `Machine::run_threads` lets the next one run.
        if let Some(vcpus) = self.announced_vcpus().cloned()
            && self.may_run()
        {
            self.run_vcpus(&vcpus);
        }
    }

    /// Nobody can use the variables any more, so the machine has to end.
    pub(super) fn variables_have_failed(&mut self, fault: VariablesFault) {
        if self.variables_fault.is_some() {
            return;
        }
        let progress = self.progress.as_ref();
        let is_decided = self.end
            || self.over
            || self.next_vm_failed
            || self.known_result().is_some()
            || progress.is_some_and(Progress::is_last);
        self.ends_by_variables = !is_decided;
        self.variables_fault = Some(fault);
        // Before they are announced, `Machine::run_threads` looks at the state itself.
        if let Some(vcpus) = self.announced_vcpus() {
            vcpus.variables_have_failed(fault);
        }
    }
}

impl Operation<'_> {
    /// After a resume: waits until the vCPUs may run. If the VM is reset meanwhile, this is about the
    /// next one.
    pub(super) fn wait_for_variables(&self, limit: &Limit<'_>) -> Result<(), OperationError> {
        loop {
            // Before the look at the state, so that the last one is after the end of the limit.
            let is_over = limit.is_over();
            let state = self.shared.lock();
            if !state.waits_for_variables() {
                return Ok(());
            }
            // After a cancellation, the guest never runs.
            if self.is_last(&state) || state.next_vm_failed || state.cancels_operations {
                return Err(OperationError::ResumeInterrupted);
            }
            if is_over {
                return Err(OperationError::ResumedLate(state.ids.clone()));
            }
            let left = limit.next_look().map_or(REPEAT, |look| {
                look.saturating_duration_since(Instant::now())
            });
            let _ = self.shared.changed.wait_timeout(state, left.min(REPEAT));
        }
    }
}
