//! How often something can happen: a change by the guest (06-variable-service.md, 11), and a new process
//! for the variables (05-isolation/03-launcher.md, 6.2).

use std::time::{Duration, Instant};

/// How many changes can come one after the other.
const BURST: u32 = 64;
/// After that, one change in this time.
pub(crate) const PERIOD: Duration = Duration::from_millis(250);

/// Calculates how long a change has to wait. No change ever fails because of this.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Rate {
    burst: u32,
    period: Duration,
    /// When all changes until now would be done, with one in each period.
    done: Option<Instant>,
}

/// For the changes of a VM that starts.
impl Default for Rate {
    fn default() -> Self {
        Self::new(BURST, PERIOD)
    }
}

impl Rate {
    pub(crate) fn new(burst: u32, period: Duration) -> Self {
        Self {
            burst,
            period,
            done: None,
        }
    }

    /// As after as many changes as can come one after the other. The next one has to wait already.
    pub(crate) fn used_up(self, now: Instant) -> Self {
        Self {
            done: Some(now + self.burst * self.period),
            ..self
        }
    }

    /// Counts a change. It has to wait for the result, which is at most one period if the change before
    /// has done that too.
    pub(crate) fn add(&mut self, now: Instant) -> Duration {
        let done = self.done.map_or(now, |done| done.max(now));
        let wait = done.saturating_duration_since(now + (self.burst - 1) * self.period);
        self.done = Some(done + self.period);
        wait.min(self.period)
    }
}
