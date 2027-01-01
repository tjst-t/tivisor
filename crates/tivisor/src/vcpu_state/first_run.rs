//! Lets KVM do what it does when a vCPU runs for the first time, before the vCPU gets its state (S-T3,
//! between steps 5 and 6 of S-L2).
//!
//! KVM can write the kvmclock pages of all vCPUs again when a vCPU runs for the first time, and when one
//! runs for the first time after its TSC offset was changed. If the TSC of the guest is scaled, the
//! pages are ahead of the kvmclock of KVM by then, more the longer the guest has run since the restore,
//! and all vCPUs would see their clock go back by that. A vCPU that is halted or offline can run for
//! the first time very late.
//!
//! So each vCPU enters KVM once, after all offsets have their last value, at an address without memory.
//! It cannot execute any instruction there, and `KVM_RUN` ends at once. What KVM does here was measured,
//! and its documentation does not promise it. `a_vcpu_that_runs_late_does_not_move_the_clock` finds a
//! kernel for which this is not enough.

use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

use crate::address_map::{LAPIC, PAGE_SIZE};
use crate::seccomp::{self, Allowed};
use crate::stop::StopHandle;
use crate::vcpu_state::RestoreError;

/// In the range that every layout reserves for the LAPIC and for the addresses of MSIs, so no VM can
/// have RAM, firmware or a device here. The registers of the LAPIC are only in the first page.
pub(super) const EMPTY: u64 = LAPIC.start() + LAPIC.len() / 2;
const _: () = assert!(EMPTY - LAPIC.start() >= PAGE_SIZE);

/// For all vCPUs of a VM together. It takes about 0.1 ms for each.
pub(super) const LIMIT: Duration = Duration::from_secs(30);

/// The system calls of the thread `first-run`.
fn allowed() -> Allowed {
    let mut allowed = Allowed::common();
    allowed.add_stops();
    allowed
}

/// Calls `work`, which lets the vCPUs of all `stops` run once. Stops them if it takes longer than
/// `limit`. Nothing should make that necessary, but a restore must not hang.
pub(super) fn with_limit<T>(
    stops: Vec<StopHandle>,
    limit: Duration,
    work: impl FnOnce() -> Result<T, RestoreError>,
) -> Result<T, RestoreError> {
    let (end, ended) = mpsc::channel::<()>();
    let watch = seccomp::spawn("first-run", allowed(), move || {
        let is_over = ended.recv_timeout(limit) == Err(RecvTimeoutError::Timeout);
        if is_over {
            // Also those that have not run yet, so that the rest takes no time.
            stops.iter().for_each(StopHandle::request);
        }
        is_over
    });
    let watch = watch.map_err(|e| RestoreError::Watch(e.to_string()))?;
    let result = work();
    drop(end);
    // The thread keeps the VM until it ends. If it panics, it has printed a message.
    match watch.join() {
        Ok(false) => result,
        // Also if all have run, because they can still have the request.
        Ok(true) | Err(_) => Err(RestoreError::TooSlow(limit)),
    }
}

#[cfg(test)]
mod tests;
