//! How many requests are allowed in a time.

use std::time::{Duration, Instant};

/// Allows `burst` requests at once, and then one in each `interval`.
///
/// Those that have to wait get their turn in the order in which they asked, so nobody can keep
/// others from it.
#[derive(Debug)]
pub(super) struct Rate {
    interval: Duration,
    /// How much of the future can be used at once.
    burst: Duration,
    /// Until when the time is used up by earlier requests.
    used: Instant,
}

impl Rate {
    pub(super) fn new(per_second: u32, burst: u32, now: Instant) -> Self {
        let interval = Duration::from_secs(1) / per_second;
        Self {
            interval,
            burst: interval * burst,
            used: now,
        }
    }

    /// Counts a request, and returns how long it has to wait.
    pub(super) fn count(&mut self, now: Instant) -> Duration {
        self.used = self.used.max(now) + self.interval;
        let ahead = self.used.saturating_duration_since(now);
        ahead.saturating_sub(self.burst)
    }
}
