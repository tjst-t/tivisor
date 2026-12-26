//! How long a guest has been stopped (S-T3).
//!
//! After a stop, the clocks of the guest have moved by all of it at once. A save, a restore and the
//! time by which the restore advances the clocks belong to the same stop, because the guest runs in
//! none of them.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::clock::{LONG_STOP, host_clock};

/// A guest that has run for a shorter time may not have noticed the last stop yet, so the next one
/// continues that. The time in between also counts then. This is long, because a busy host may let
/// the vCPUs wait although they could run.
const SHORTEST_RUN: Duration = Duration::from_secs(1);

/// When a vCPU is outside `KVM_RUN`, where the guest cannot notice anything. A device can keep it
/// there for long.
///
/// Every access of the guest to a device changes this, so it uses no lock. Only the thread of the
/// vCPU writes it. Another thread that reads it at the same time can find that the vCPU was outside
/// for longer than it was, but not for less.
///
/// While `counts` is true, all times are exact: errors of many short accesses would add up. After
/// that, only the last access matters, and the coarse clock of the host is enough. It needs no
/// system call, whatever the clock source of the host is. It is late by up to a tick, so a time
/// outside seems to begin earlier.
#[derive(Debug, Default)]
// Alone in its cache lines, because each vCPU writes its own all the time.
#[repr(align(128))]
pub(crate) struct Outside {
    /// When it has left `KVM_RUN`, in nanoseconds of the monotonic clock, or 0 if it is inside.
    since: AtomicU64,
    /// How long it was outside before, since [`Self::begin`]. This does not grow any more when
    /// `counts` is false.
    lost: AtomicU64,
    /// When [`Self::begin`] was called, by the monotonic clock. Only the vCPU uses this.
    began: AtomicU64,
    /// Whether the vCPU was in `KVM_RUN` for less than [`SHORTEST_RUN`]. After that, each access
    /// needs one look at the clock less. Only the vCPU uses this.
    ///
    /// No stop gets too short by that. [`Self::lost`] only tells whether this vCPU has run for long
    /// enough, which stays true until the next [`Self::begin`]. It is never a part of the stop: if
    /// another vCPU has not run for long enough, [`StopTime::stop`] counts all of the time since the
    /// last stop has begun, whatever the vCPUs did in it.
    counts: AtomicBool,
}

impl Outside {
    /// The vCPU may run from now on, but is not in `KVM_RUN` yet. Nobody may read this at the same
    /// time.
    pub(crate) fn begin(&self) {
        self.lost.store(0, Ordering::Relaxed);
        let now = host_clock(libc::CLOCK_MONOTONIC).max(1);
        self.since.store(now, Ordering::Release);
        self.began.store(now, Ordering::Relaxed);
        self.counts.store(true, Ordering::Relaxed);
    }

    /// `KVM_RUN` has returned.
    #[inline]
    pub(crate) fn leave_guest(&self) {
        let clock = if self.counts.load(Ordering::Relaxed) {
            libc::CLOCK_MONOTONIC
        } else {
            libc::CLOCK_MONOTONIC_COARSE
        };
        self.since
            .store(host_clock(clock).max(1), Ordering::Release);
    }

    /// `KVM_RUN` comes next.
    #[inline]
    pub(crate) fn enter_guest(&self) {
        if self.counts.load(Ordering::Relaxed) {
            self.count();
        }
        // After the sum, so that whoever finds the vCPU inside also finds all of its time outside.
        self.since.store(0, Ordering::Release);
    }

    /// Adds the time since the vCPU has left `KVM_RUN`.
    fn count(&self) {
        let since = self.since.load(Ordering::Relaxed);
        let mut lost = self.lost.load(Ordering::Relaxed);
        let now = host_clock(libc::CLOCK_MONOTONIC);
        if since != 0 {
            lost = lost.saturating_add(now.saturating_sub(since));
            self.lost.store(lost, Ordering::Relaxed);
        }
        let began = self.began.load(Ordering::Relaxed);
        let is_short = |now: u64| {
            let inside = now.saturating_sub(began).saturating_sub(lost);
            Duration::from_nanos(inside) < SHORTEST_RUN
        };
        // The next time outside begins by the coarse clock then. If that was not far enough yet,
        // the vCPU would seem to have run for too short a time again.
        let counts = is_short(now) || is_short(host_clock(libc::CLOCK_MONOTONIC_COARSE));
        self.counts.store(counts, Ordering::Relaxed);
    }

    /// What a vCPU has done that may run since `began`. The result is about this moment or a later
    /// one.
    pub(crate) fn run_since(&self, began: Instant) -> Run {
        // In this order, see above.
        let since = self.since.load(Ordering::Acquire);
        let lost = self.lost.load(Ordering::Acquire);
        let outside = match since {
            0 => 0,
            since => host_clock(libc::CLOCK_MONOTONIC).saturating_sub(since),
        };
        Run {
            began,
            lost: Duration::from_nanos(lost),
            outside: Duration::from_nanos(outside),
        }
    }
}

/// One vCPU between two pauses.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Run {
    /// When it could begin.
    began: Instant,
    /// How long it was outside `KVM_RUN`, without `outside`.
    lost: Duration,
    /// For how long it is outside now, or 0.
    outside: Duration,
}

impl Run {
    /// Until when the vCPU has run, or `None` if that was too short for the guest.
    fn end(&self, now: Instant) -> Option<Instant> {
        let end = now.checked_sub(self.outside)?;
        let time = end.saturating_duration_since(self.began);
        (time.saturating_sub(self.lost) >= SHORTEST_RUN).then_some(end)
    }
}

/// The time since the guest has last run. A guest counts as running when each of its vCPUs was in
/// `KVM_RUN` for [`SHORTEST_RUN`] since the last pause. Whether the host really gave them a CPU is
/// not known. Apart from that, the time can be too long, but not too short.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct StopTime {
    /// The part before `since`.
    before: Duration,
    /// `None` if the guest has never run. It cannot miss any time then.
    since: Option<Instant>,
}

impl StopTime {
    /// For a restored guest that has already missed `before` at the time `since`.
    pub(crate) fn restored(before: Duration, since: Instant) -> Self {
        Self {
            before,
            since: Some(since),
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

    /// The vCPUs were asked to stop, and will do so later. `runs` has all vCPUs, with `None` for
    /// those that have not begun to run since the last time.
    ///
    /// If one of them has not run for long enough, the last stop goes on, with all of the time since
    /// then. Otherwise, a new one begins now. If a vCPU is outside `KVM_RUN` already, it begins there.
    pub(crate) fn stop(&mut self, now: Instant, runs: impl IntoIterator<Item = Option<Run>>) {
        let mut ends = runs.into_iter().map(|run| run?.end(now));
        let first = ends.try_fold(now, |first, end| Some(first.min(end?)));
        if let Some(first) = first {
            *self = Self::restored(Duration::ZERO, first);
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

    fn run(began: Instant) -> Option<Run> {
        Some(Run {
            began,
            lost: Duration::ZERO,
            outside: Duration::ZERO,
        })
    }

    #[test]
    fn a_stop_is_never_counted_too_short() {
        let start = Instant::now();
        let at = |seconds| start + SECOND * seconds;
        let mut time = StopTime::default();
        // A guest that has never run has no time that it can miss.
        time.stop(at(1), [None]);
        assert_eq!(time.at(at(100)), Duration::ZERO);
        time.allow(at(100));
        time.stop(at(200), [run(at(100))]);
        assert_eq!(time.at(at(200)), Duration::ZERO);
        assert_eq!(time.at(at(210)), SECOND * 10);
        // Another request changes nothing.
        time.stop(at(210), [None]);
        assert_eq!(time.at(at(220)), SECOND * 20);
        // Not all vCPUs have begun to run.
        time.allow(at(220));
        time.stop(at(240), [run(at(220)), None]);
        assert_eq!(time.at(at(250)), SECOND * 50);
        // They have, but not for long enough.
        time.allow(at(250));
        let runs = [run(at(250)), run(at(260))];
        time.stop(at(261) - Duration::from_nanos(1), runs);
        assert_eq!(time.at(at(270)), SECOND * 70);
        time.allow(at(270));
        time.stop(at(281), [run(at(280)), run(at(270))]);
        assert_eq!(time.at(at(290)), SECOND * 9);
    }

    /// The times are those of one vCPU. The others run all the time.
    #[test]
    fn a_vcpu_outside_does_not_run() {
        let start = Instant::now();
        let millis = Duration::from_millis;
        for (name, lost, outside, length, expected) in [
            ("has not left it", 0, 500_000, 500_000, 510_000),
            ("has just left it", 500_000, 0, 500_001, 510_001),
            ("runs too short", 500_000, 0, 500_999, 510_999),
            ("runs long enough", 500_000, 0, 501_000, 0),
            ("runs too short twice", 400_000, 100_000, 500_999, 510_999),
            ("runs before and after", 400_000, 100_000, 501_000, 100_000),
            ("is outside for a moment", 0, 1, 1001, 1),
            // Both were read while it changed.
            ("is counted twice", 5000, 5000, 9000, 19_000),
            (
                "is outside since before the start",
                0,
                600_000,
                500_000,
                510_000,
            ),
        ] {
            let began = start + SECOND * 10;
            let one = Run {
                began,
                lost: millis(lost),
                outside: millis(outside),
            };
            let end = began + millis(length);
            for runs in [
                vec![Some(one)],
                vec![Some(one), run(began)],
                vec![run(began), Some(one), run(began)],
            ] {
                let mut time = StopTime::restored(Duration::ZERO, start);
                time.stop(end, runs);
                assert_eq!(time.at(end), millis(expected), "{name}");
            }
        }
        // The one that has left first counts.
        let runs = [3, 7, 5].map(|outside| {
            let began = start;
            let (lost, outside) = (Duration::ZERO, SECOND * outside);
            Some(Run {
                began,
                lost,
                outside,
            })
        });
        let mut time = StopTime::restored(SECOND, start);
        time.stop(start + SECOND * 100, runs);
        assert_eq!(time.at(start + SECOND * 100), SECOND * 7);
    }

    #[test]
    fn the_time_outside_is_never_too_short() {
        const STEP: Duration = Duration::from_millis(30);
        let outside = Outside::default();
        let began = Instant::now();
        let look = || {
            let run = outside.run_since(began);
            assert_eq!(run.began, began);
            (run.lost, run.outside)
        };
        // Until the first KVM_RUN.
        outside.begin();
        std::thread::sleep(STEP);
        let (lost, now) = look();
        assert!(lost.is_zero() && now >= STEP, "{now:?}");
        outside.enter_guest();
        let (first, now) = look();
        assert!(first >= STEP && now.is_zero(), "{first:?} {now:?}");
        // Inside, nothing changes, also if it returns without an access.
        std::thread::sleep(STEP);
        assert_eq!(look(), (first, Duration::ZERO));
        outside.enter_guest();
        assert_eq!(look(), (first, Duration::ZERO));
        outside.leave_guest();
        std::thread::sleep(STEP);
        let (lost, now) = look();
        assert!(lost == first && now >= STEP, "{lost:?} {now:?}");
        outside.enter_guest();
        let (second, now) = look();
        assert!(second >= first + STEP && now.is_zero(), "{second:?}");
        assert!(second <= began.elapsed() + STEP, "{second:?}");
        // The next run has nothing of the last one.
        outside.begin();
        assert_eq!(look().0, Duration::ZERO);
    }

    /// It has run for long enough then, whatever comes later.
    #[test]
    fn the_time_outside_is_counted_until_the_guest_has_run_for_long_enough() {
        const STEP: Duration = Duration::from_millis(100);
        let outside = Outside::default();
        let began = Instant::now();
        outside.begin();
        std::thread::sleep(STEP);
        outside.enter_guest();
        let lost = || outside.run_since(began).lost;
        assert!(lost() >= STEP);
        // The last short access before the end. Each round has at least STEP inside.
        for round in 0.. {
            assert!(round < 20);
            std::thread::sleep(STEP);
            let before = lost();
            let inside = began.elapsed() - before;
            outside.leave_guest();
            std::thread::sleep(STEP);
            outside.enter_guest();
            let now = Instant::now();
            if lost() == before {
                assert!(inside >= SHORTEST_RUN, "{inside:?}");
                // The last look at the clock was in another round.
                assert!(outside.run_since(began).end(now).is_some());
                break;
            }
            assert!(lost() >= before + STEP);
        }
        // Being outside at the moment still counts.
        outside.leave_guest();
        std::thread::sleep(STEP);
        assert!(outside.run_since(began).outside >= STEP);
        outside.begin();
        std::thread::sleep(STEP);
        outside.enter_guest();
        assert!(lost() >= STEP);
    }

    /// The time in a device that the first vCPU does not count any more is still a part of the stop.
    #[test]
    fn a_vcpu_that_has_run_for_long_enough_does_not_end_the_stop_of_another() {
        const STEP: Duration = Duration::from_millis(300);
        let [first, second] = [Outside::default(), Outside::default()];
        let start = Instant::now();
        let last = StopTime::restored(SECOND * 5, start);
        let stop = || {
            let mut time = last;
            let now = Instant::now();
            time.stop(now, [&first, &second].map(|o| Some(o.run_since(start))));
            (time.at(now), now - start)
        };
        first.begin();
        second.begin();
        first.enter_guest();
        std::thread::sleep(SHORTEST_RUN + STEP);
        first.leave_guest();
        first.enter_guest();
        let before = first.run_since(start).lost;
        first.leave_guest();
        std::thread::sleep(STEP);
        // The second one runs only for the moment before each look.
        second.enter_guest();
        let (stopped, passed) = stop();
        assert_eq!(stopped, SECOND * 5 + passed);
        second.leave_guest();
        first.enter_guest();
        assert_eq!(first.run_since(start).lost, before);
        second.enter_guest();
        let (stopped, passed) = stop();
        assert_eq!(stopped, SECOND * 5 + passed);
        assert!(passed >= SHORTEST_RUN + STEP * 2);
        // Now both have.
        std::thread::sleep(SHORTEST_RUN + STEP);
        assert_eq!(stop().0, Duration::ZERO);
    }

    /// Each is shorter than a tick of the host. If too little of them was counted, a guest that has
    /// not run for long enough would end the stop. If too much, a guest that uses a slow device all
    /// the time would never end it.
    #[test]
    fn many_short_times_outside_are_counted_exactly() {
        let outside = Outside::default();
        let began = Instant::now();
        let has_run = || {
            let run = outside.run_since(began);
            let now = Instant::now();
            (run.end(now).is_some(), run.lost, now - began)
        };
        outside.begin();
        outside.enter_guest();
        let (mut least, mut most) = (Duration::ZERO, began.elapsed());
        // How often it has run for long enough. This must not change any more, also when the coarse
        // clock is used.
        let mut count = 0;
        while count < 30 {
            std::thread::sleep(Duration::from_micros(330));
            let (is_enough, lost, time) = has_run();
            if is_enough {
                assert!(time - least >= SHORTEST_RUN);
                count += 1;
            } else {
                assert_eq!(count, 0, "{time:?} {lost:?}");
                assert!(
                    (least..=most).contains(&lost),
                    "{lost:?} {least:?} {most:?}"
                );
                assert!(time - most < SHORTEST_RUN, "{time:?} {most:?}");
            }
            let leaves = Instant::now();
            outside.leave_guest();
            let left = Instant::now();
            assert!(count == 0 || has_run().0, "{count}");
            std::thread::sleep(Duration::from_micros(870));
            least += left.elapsed();
            outside.enter_guest();
            most += leaves.elapsed();
        }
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
        time.stop(at(10), [run(at(0))]);
        time.allow(at(100));
        time.stop(at(101), [run(at(100))]);
        time.allow(at(7101));
        time.stop(at(7102), [run(at(7101))]);
        assert_eq!(time.at(at(7102)), SECOND / 10 * 7092);
    }

    #[test]
    fn a_restore_continues_the_stop() {
        let start = Instant::now();
        let mut time = StopTime::restored(SECOND * 50, start);
        time.stop(start + SECOND, [None]);
        assert_eq!(time.at(start + SECOND * 10), SECOND * 60);
        // Not after, because the clock of the host can be read in another order.
        assert_eq!(time.at(start - SECOND), SECOND * 50);
        time.allow(start + SECOND * 10);
        time.stop(start + SECOND * 20, [run(start + SECOND * 10)]);
        assert_eq!(time.at(start + SECOND * 23), SECOND * 3);
        // Nothing wraps around.
        let most = StopTime::restored(Duration::MAX, start);
        assert_eq!(most.at(start + SECOND), Duration::MAX);
    }
}
