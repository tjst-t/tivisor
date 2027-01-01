//! The moment when the process that keeps the UEFI variables begins to use the generation of this start
//! (7.2 in `06-variable-service.md`).
//!
//! It is just before the first device or vCPU of a VM can change something. There are two places:
//!
//! - [`State::run_vcpus`] for all ways to let the vCPUs run. The devices of a new VM do nothing before
//!   its guest does.
//! - [`Shared::begin_devices`] for the devices of a restored VM, which begin before its vCPUs.
//!
//! That process can need long, so nobody waits for it with a lock. In the first case, the thread
//! `variables` lets the vCPUs run when the answer is there. In the second one, the thread of the machine
//! waits, and it stops as soon as the VM has to end or to be reset. Until then, the vCPUs are paused, and
//! everything else works as usual.

use std::sync::PoisonError;
use std::time::Instant;

use tivisor_common::generation::Generation;

use super::{Operation, OperationError, Progress, Shared, State};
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

    /// Nobody can use the variables any more, so the VM has to end, and the machine too, unless the
    /// operator can reset it (`renewal`).
    pub(super) fn variables_have_failed(&mut self, fault: VariablesFault) {
        if self.variables_fault.is_some() {
            self.renewal_has_failed(fault);
            return;
        }
        self.recovery = self.recovery_after_fault();
        let progress = self.progress.as_ref();
        let is_decided = self.end
            || self.over
            || self.next_vm_failed
            || self.known_result().is_some()
            || progress.is_some_and(Progress::is_last);
        if !is_decided {
            // Before the vCPUs end, because this looks at them.
            self.unchanged_at_end = self.unchanged_since();
            self.ends_by_variables = true;
        }
        self.variables_fault = Some(fault);
        // Before they are announced, `Machine::run_threads` looks at the state itself.
        if let Some(vcpus) = self.announced_vcpus() {
            vcpus.variables_have_failed(fault);
        }
    }
}

impl Shared {
    /// Decides whether the devices of a restored VM may continue, and after them its vCPUs. This first
    /// waits until the other process uses the generation, if there is one. The VM is not announced yet.
    ///
    /// All is decided with one lock: if this returns true, the answer was there and nobody had asked
    /// for the end or a reset. Whoever wants the end from then on has to ask the guest, or what the
    /// devices have not written yet would be lost. They have used up the saved data.
    pub(super) fn begin_devices(&self, vcpus: &ThreadsHandle) -> bool {
        let mut state = self.lock();
        // It is a defect, but it must not go unnoticed: nobody would ever answer.
        if let Activation::NotPrepared = state.activation
            && !state.must_not_start()
        {
            state.variables_have_failed(VariablesFault::NotPrepared);
        }
        loop {
            if state.ends_before_its_start(true) {
                return false;
            }
            // After a cancellation, this stays false, and whoever has canceled it ends the VM.
            if state.variables_are_active(vcpus) {
                state.has_continued = true;
                state.has_run = true;
                return true;
            }
            let wait = self.changed.wait(state);
            state = wait.unwrap_or_else(PoisonError::into_inner);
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
