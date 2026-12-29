//! How often the guest can store something (06-variable-service.md, 11).

use std::time::{Duration, Instant};

/// How many changes can come one after the other.
const BURST: u32 = 64;
/// After that, one change in this time.
pub(crate) const PERIOD: Duration = Duration::from_millis(250);

/// Calculates how long a change has to wait. No change ever fails because of this.
#[derive(Debug, Default)]
pub(crate) struct Rate {
    /// When all changes until now would be done, with one in each period.
    done: Option<Instant>,
}

impl Rate {
    /// Counts a change. It has to wait for the result, which is at most one [`PERIOD`] if the change
    /// before has done that too.
    pub(crate) fn add(&mut self, now: Instant) -> Duration {
        let done = self.done.map_or(now, |done| done.max(now));
        let wait = done.saturating_duration_since(now + (BURST - 1) * PERIOD);
        self.done = Some(done + PERIOD);
        wait.min(PERIOD)
    }
}
