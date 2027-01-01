//! Lets KVM do what it does when a vCPU runs for the first time, before the guest uses the vCPU (S-T3): in a
//! restore between steps 5 and 6 of S-L2, and in a reset after the vCPUs were created.
//!
//! KVM can write the kvmclock pages of all vCPUs again when a vCPU runs for the first time, and when one
//! runs for the first time after its TSC offset was changed. If the TSC of the guest is scaled, the
//! pages are ahead of the kvmclock of KVM by then, more the longer the guest has run since the start,
//! and all vCPUs would see their clock go back by that. A vCPU that is halted or offline can run for
//! the first time very late.
//!
//! So each vCPU enters KVM once, after all offsets have their last value, at an address without memory.
//! It cannot execute any instruction there, and `KVM_RUN` ends at once. What KVM does here was measured,
//! and its documentation does not promise it. `a_vcpu_that_runs_late_does_not_move_the_clock` finds a
//! kernel for which this is not enough.
//!
//! The clock also changes without scaling, but far less, and nothing is done about it (S-T3).

use std::fmt;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

use crate::address_map::{LAPIC, PAGE_SIZE};
use crate::seccomp::{self, Allowed};
use crate::stop::StopHandle;
use crate::vcpu::{FirstRunError, Vcpu};
use crate::vcpu_state::{StateError, VcpuState, write_events, write_registers};

/// In the range that every layout reserves for the LAPIC and for the addresses of MSIs, so no VM can
/// have RAM, firmware or a device here. The registers of the LAPIC are only in the first page.
pub(super) const EMPTY: u64 = LAPIC.start() + LAPIC.len() / 2;
const _: () = assert!(EMPTY - LAPIC.start() >= PAGE_SIZE);

/// For all vCPUs of a VM together. It takes about 0.1 ms for each.
pub(super) const LIMIT: Duration = Duration::from_secs(30);

/// Why the vCPUs of a VM could not run for the first time without the guest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FirstRunsError {
    /// One of them failed.
    Vcpu {
        /// ID of the vCPU.
        id: u32,
        /// What failed.
        error: FirstRunError,
    },
    /// The thread that limits the time could not be created.
    Watch(String),
    /// It took longer than this.
    TooSlow(Duration),
}

impl fmt::Display for FirstRunsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Vcpu { id, error } => write!(f, "vCPU {id}: {error}"),
            Self::Watch(e) => write!(f, "cannot limit the time of their first runs: {e}"),
            Self::TooSlow(limit) => write!(
                f,
                "their first runs without the guest took longer than {} seconds",
                limit.as_secs_f64()
            ),
        }
    }
}

impl std::error::Error for FirstRunsError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Vcpu { error, .. } => Some(error),
            Self::Watch(_) | Self::TooSlow(_) => None,
        }
    }
}

/// The system calls of the thread `first-run`.
fn allowed() -> Allowed {
    let mut allowed = Allowed::common();
    allowed.add_stops();
    allowed
}

/// Calls `work`, which lets the vCPUs of all `stops` run once. Stops them if it takes longer than
/// `limit`. Nothing should make that necessary, but a restore or a reset must not hang.
pub(super) fn with_limit<T>(
    stops: Vec<StopHandle>,
    limit: Duration,
    work: impl FnOnce() -> Result<T, FirstRunsError>,
) -> Result<T, FirstRunsError> {
    let (end, ended) = mpsc::channel::<()>();
    let watch = seccomp::spawn("first-run", allowed(), move || {
        let is_over = ended.recv_timeout(limit) == Err(RecvTimeoutError::Timeout);
        if is_over {
            // Also those that have not run yet, so that the rest takes no time.
            stops.iter().for_each(StopHandle::request);
        }
        is_over
    });
    let watch = watch.map_err(|e| FirstRunsError::Watch(e.to_string()))?;
    let result = work();
    drop(end);
    // The thread keeps the VM until it ends. If it panics, it has printed a message.
    match watch.join() {
        Ok(false) => result,
        // Also if all have run, because they can still have the request.
        Ok(true) | Err(_) => Err(FirstRunsError::TooSlow(limit)),
    }
}

/// Lets each of these new vCPUs run once, if the CPU scales their TSC and they share one clock. They are as
/// after a reset before and after this. Their TSC offsets and the MSRs about their features must have
/// their last values.
pub(crate) fn after_reset(vcpus: &mut [Vcpu], is_common: bool) -> Result<(), FirstRunsError> {
    let frequency = vcpus.first().and_then(|vcpu| vcpu.vm().tsc_frequency());
    if !is_common || !frequency.is_some_and(|frequency| frequency.is_scaled()) {
        return Ok(());
    }
    visit(vcpus, EMPTY, LIMIT)
}

/// Tests can use another `address`, and another `limit`.
fn visit(vcpus: &mut [Vcpu], address: u64, limit: Duration) -> Result<(), FirstRunsError> {
    let stops = vcpus.iter().map(Vcpu::stop_handle).collect();
    with_limit(stops, limit, || {
        vcpus.iter_mut().try_for_each(|vcpu| {
            let id = vcpu.id();
            let result = visit_one(vcpu, address);
            result.map_err(|error| FirstRunsError::Vcpu { id, error })
        })
    })
}

/// Nothing replaces the state later, as in a restore, so this does it.
fn visit_one(vcpu: &mut Vcpu, address: u64) -> Result<(), FirstRunError> {
    let before = vcpu.state();
    let before = before.map_err(|e| FirstRunError::Prepare(e.to_string()))?;
    vcpu.run_nowhere(address)?;
    #[cfg(test)]
    tests::visited();
    write_back(vcpu, &before).map_err(|e| FirstRunError::Restore(e.to_string()))
}

/// Writes everything that the run was seen to change, and then compares the state.
///
/// This leaves out the same as a restore does ([`VcpuState::check_kept`]), but for the deadline of the
/// timer. None of it matters for a new vCPU: its timer does not run, so nothing is left of it, KVM
/// calculates the processor priority from registers that are compared, and the TSC goes on as it does
/// without a run. Nothing here writes the offset of the TSC.
fn write_back(vcpu: &Vcpu, before: &VcpuState) -> Result<(), StateError> {
    write_registers(vcpu, before)?;
    write_events(vcpu, before)?;
    let now = vcpu.state()?;
    now.check_kept(before)?;
    if now.tsc_deadline != before.tsc_deadline {
        return Err(StateError::Changed("deadline of the timer"));
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests;
