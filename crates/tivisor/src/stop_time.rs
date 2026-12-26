//! How long a guest has been stopped (S-T3).
//!
//! After a stop, the clocks of the guest have moved by all of it at once. A save, a restore and the
//! time by which the restore advances the clocks belong to the same stop, because the guest runs in
//! none of them.

use std::time::{Duration, Instant};

use crate::clock::LONG_STOP;

/// A guest that has run for a shorter time may not have noticed the last stop yet, so the next one
/// continues that. The time in between also counts then. This is long, because a busy host may let
/// the vCPUs wait although they could run.
const SHORTEST_RUN: Duration = Duration::from_secs(1);

/// The time since the guest has last run. A guest counts as running when all of its vCPUs have begun
/// to run and nobody has stopped them for [`SHORTEST_RUN`]. Whether the host really gave them a CPU
/// is not known. Apart from that, the time can be too long, but not too short.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct StopTime {
    /// The part before `since`.
    before: Duration,
    /// `None` if the guest has never run. It cannot miss any time then.
    since: Option<Instant>,
    /// Since when all vCPUs run, if they do.
    running: Option<Instant>,
}

impl StopTime {
    /// For a restored guest that has already missed `before` at the time `since`.
    pub(crate) fn restored(before: Duration, since: Instant) -> Self {
        Self {
            before,
            since: Some(since),
            running: None,
        }
    }

    /// How long the guest has been stopped if it does not run.
    pub(crate) fn at(&self, now: Instant) -> Duration {
        let here = self
            .since
            .map_or(Duration::ZERO, |since| now.saturating_duration_since(since));
        self.before.saturating_add(here)
    }

    /// The same, but only if it is so long that the user has to know it.
    pub(crate) fn if_long(&self, now: Instant) -> Option<Duration> {
        Some(self.at(now)).filter(|&stopped| stopped > LONG_STOP)
    }

    /// The vCPUs may run from now on.
    pub(crate) fn allow(&mut self, now: Instant) {
        self.since.get_or_insert(now);
    }

    /// All vCPUs run now.
    pub(crate) fn run(&mut self, now: Instant) {
        self.running.get_or_insert(now);
    }

    /// The vCPUs were asked to stop, and will do so later.
    pub(crate) fn stop(&mut self, now: Instant) {
        if let Some(running) = self.running.take()
            && now.saturating_duration_since(running) >= SHORTEST_RUN
        {
            *self = Self::restored(Duration::ZERO, now);
        }
    }

    /// As if the stop had begun earlier.
    #[cfg(test)]
    pub(crate) fn lengthen(&mut self, by: Duration) {
        self.before += by;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: Duration = Duration::from_secs(1);

    #[test]
    fn a_stop_is_never_counted_too_short() {
        let start = Instant::now();
        let at = |seconds| start + SECOND * seconds;
        let mut time = StopTime::default();
        // A guest that has never run has no time that it can miss.
        time.stop(at(1));
        assert_eq!(time.at(at(100)), Duration::ZERO);
        time.allow(at(100));
        time.run(at(100));
        time.stop(at(200));
        assert_eq!(time.at(at(200)), Duration::ZERO);
        assert_eq!(time.at(at(210)), SECOND * 10);
        // Another request changes nothing.
        time.stop(at(210));
        assert_eq!(time.at(at(220)), SECOND * 20);
        // Not all vCPUs have begun to run.
        time.allow(at(220));
        time.stop(at(240));
        assert_eq!(time.at(at(250)), SECOND * 50);
        // They have, but not for long enough.
        time.allow(at(250));
        time.run(at(260));
        time.stop(at(261) - Duration::from_nanos(1));
        assert_eq!(time.at(at(270)), SECOND * 70);
        time.allow(at(270));
        time.run(at(280));
        time.run(at(281));
        time.stop(at(281));
        assert_eq!(time.at(at(290)), SECOND * 9);
    }

    #[test]
    fn only_more_than_the_limit_is_long() {
        let start = Instant::now();
        let time = StopTime::restored(SECOND, start);
        let end = start + LONG_STOP - SECOND;
        assert_eq!(time.if_long(end), None);
        let more = Duration::from_nanos(1);
        assert_eq!(time.if_long(end + more), Some(LONG_STOP + more));
    }

    /// Each run is too short, so the time between their beginnings does not matter.
    #[test]
    fn short_runs_do_not_add_up() {
        let start = Instant::now();
        let at = |tenths| start + SECOND / 10 * tenths;
        let mut time = StopTime::default();
        time.allow(at(0));
        time.run(at(0));
        time.stop(at(10));
        time.allow(at(100));
        time.run(at(100));
        time.stop(at(101));
        time.allow(at(7101));
        time.stop(at(7102));
        assert_eq!(time.at(at(7102)), SECOND / 10 * 7092);
    }

    #[test]
    fn a_restore_continues_the_stop() {
        let start = Instant::now();
        let mut time = StopTime::restored(SECOND * 50, start);
        time.stop(start + SECOND);
        assert_eq!(time.at(start + SECOND * 10), SECOND * 60);
        // Not after, because the clock of the host can be read in another order.
        assert_eq!(time.at(start - SECOND), SECOND * 50);
        time.allow(start + SECOND * 10);
        time.run(start + SECOND * 10);
        time.stop(start + SECOND * 20);
        assert_eq!(time.at(start + SECOND * 23), SECOND * 3);
        // Nothing wraps around.
        let most = StopTime::restored(Duration::MAX, start);
        assert_eq!(most.at(start + SECOND), Duration::MAX);
    }
}
