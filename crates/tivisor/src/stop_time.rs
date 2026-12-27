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
/// for longer than it was, but not for less. The order of the reads and writes ensures that. Only if
/// the host lets the thread wait between [`Self::enter_guest`] and the start of `KVM_RUN`, or between
/// its end and [`Self::leave_guest`], the vCPU seems to be inside, as if it had to wait there.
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
    /// When [`Self::begin`] was called, by the monotonic clock.
    began: AtomicU64,
    /// Whether the vCPU was in `KVM_RUN` for less than [`SHORTEST_RUN`]. After that, each access
    /// needs one look at the clock less. Only the vCPU uses this.
    ///
    /// No stop gets too short by that. [`Self::lost`] only tells whether this vCPU has run for long
    /// enough, which stays true until the next [`Self::begin`]. It is never a part of the stop: if
    /// another vCPU has not run for long enough, [`StopTime::stop`] counts all of the time since the
    /// last stop has begun, whatever the vCPUs did in it.
    counts: AtomicBool,
    /// See [`Self::delay_begin`].
    #[cfg(test)]
    delay: AtomicU64,
}

impl Outside {
    /// The vCPU may run from now on, but is not in `KVM_RUN` yet. Nobody may read this at the same
    /// time.
    pub(crate) fn begin(&self) {
        self.lost.store(0, Ordering::Relaxed);
        #[cfg(test)]
        self.wait_in_begin();
        // Only one look for both: the host can let the thread wait between two, and the vCPU would
        // seem to run in that time.
        let now = host_clock(libc::CLOCK_MONOTONIC).max(1);
        #[cfg(test)]
        self.wait_in_begin();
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

    /// What the vCPU has done since [`Self::begin`], which it has called.
    pub(crate) fn run(&self) -> Run {
        self.run_with(|| ())
    }

    /// The same, but calls `wait` after each look at something that the vCPU can change, or at the
    /// clock. A test can let the vCPU do something there.
    #[inline]
    fn run_with(&self, mut wait: impl FnMut()) -> Run {
        // First. If this thread has to wait after it, the vCPU can leave or enter `KVM_RUN` meanwhile,
        // and that must not count as a time inside.
        let now = host_clock(libc::CLOCK_MONOTONIC);
        wait();
        // Before `lost`. If the vCPU enters `KVM_RUN` between the two, its time outside is in both.
        // In the other order, it would be in none.
        let since = self.since.load(Ordering::Acquire);
        wait();
        let lost = self.lost.load(Ordering::Acquire);
        wait();
        let outside = match since {
            0 => 0,
            since => now.saturating_sub(since),
        };
        let time = now.saturating_sub(self.began.load(Ordering::Relaxed));
        let [time, lost, outside] = [time, lost, outside].map(Duration::from_nanos);
        Run::new(time, lost, outside)
    }

    #[cfg(test)]
    fn wait_in_begin(&self) {
        std::thread::sleep(Duration::from_millis(self.delay.load(Ordering::Relaxed)));
    }

    /// As if the host let the thread of the vCPU wait in each [`Self::begin`] from now on, both
    /// before and after its look at the clock.
    #[cfg(test)]
    pub(crate) fn delay_begin(&self, by: Duration) {
        self.delay.store(by.as_millis() as u64, Ordering::Relaxed);
    }
}

/// One vCPU between two pauses.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Run {
    /// How long it was in `KVM_RUN`.
    inside: Duration,
    /// For how long it is outside now, or 0.
    outside: Duration,
}

impl Run {
    /// Of the `time` since it could begin, the vCPU was outside `KVM_RUN` for `lost` and then for
    /// `outside`. The two can have a part in common.
    fn new(time: Duration, lost: Duration, outside: Duration) -> Self {
        let inside = time.saturating_sub(lost).saturating_sub(outside);
        Self { inside, outside }
    }

    /// Until when the vCPU has run, or `None` if that was too short for the guest.
    fn end(&self, now: Instant) -> Option<Instant> {
        if self.inside < SHORTEST_RUN {
            return None;
        }
        now.checked_sub(self.outside)
    }
}

/// The time since the guest has last run. A guest counts as running when each of its vCPUs was in
/// `KVM_RUN` for [`SHORTEST_RUN`] since the last pause.
///
/// The time can be too long. It is too short in two cases only (S-T3): if the host gave the vCPUs no
/// CPU although they were in `KVM_RUN`, were about to enter it or had just left it, and if a device
/// has kept a vCPU for long after that second, but does not any more when the stop begins. A device
/// can do that without any stop too, and then nothing counts it.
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
    /// those that have not begun to run since the last time. It was found out at `now` or later.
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

    /// A vCPU that was in `KVM_RUN` all the time.
    fn run(time: Duration) -> Option<Run> {
        Some(Run::new(time, Duration::ZERO, Duration::ZERO))
    }

    fn lost(outside: &Outside) -> Duration {
        Duration::from_nanos(outside.lost.load(Ordering::Acquire))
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
        time.stop(at(200), [run(SECOND * 100)]);
        assert_eq!(time.at(at(200)), Duration::ZERO);
        assert_eq!(time.at(at(210)), SECOND * 10);
        // Another request changes nothing.
        time.stop(at(210), [None]);
        assert_eq!(time.at(at(220)), SECOND * 20);
        // Not all vCPUs have begun to run.
        time.allow(at(220));
        time.stop(at(240), [run(SECOND * 20), None]);
        assert_eq!(time.at(at(250)), SECOND * 50);
        // They have, but not for long enough.
        time.allow(at(250));
        let nearly = SECOND - Duration::from_nanos(1);
        time.stop(at(260) + nearly, [run(SECOND * 10 + nearly), run(nearly)]);
        assert_eq!(time.at(at(270)), SECOND * 70);
        time.allow(at(270));
        time.stop(at(281), [run(SECOND), run(SECOND * 11)]);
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
            let one = Run::new(millis(length), millis(lost), millis(outside));
            let other = run(millis(length));
            let end = began + millis(length);
            for runs in [
                vec![Some(one)],
                vec![Some(one), other],
                vec![other, Some(one), other],
            ] {
                let mut time = StopTime::restored(Duration::ZERO, start);
                time.stop(end, runs);
                assert_eq!(time.at(end), millis(expected), "{name}");
            }
        }
        // The one that has left first counts.
        let runs =
            [3, 7, 5].map(|outside| Some(Run::new(SECOND * 100, Duration::ZERO, SECOND * outside)));
        let mut time = StopTime::restored(SECOND, start);
        time.stop(start + SECOND * 100, runs);
        assert_eq!(time.at(start + SECOND * 100), SECOND * 7);
    }

    #[test]
    fn the_time_outside_is_never_too_short() {
        const STEP: Duration = Duration::from_millis(30);
        let outside = Outside::default();
        let began = Instant::now();
        let look = || (lost(&outside), outside.run().outside);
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
        let lost = || lost(&outside);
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
                assert!(outside.run().end(now).is_some());
                break;
            }
            assert!(lost() >= before + STEP);
        }
        // Being outside at the moment still counts.
        outside.leave_guest();
        std::thread::sleep(STEP);
        assert!(outside.run().outside >= STEP);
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
            time.stop(now, [&first, &second].map(|o| Some(o.run())));
            (time.at(now), now - start)
        };
        first.begin();
        second.begin();
        first.enter_guest();
        std::thread::sleep(SHORTEST_RUN + STEP);
        first.leave_guest();
        first.enter_guest();
        let before = lost(&first);
        first.leave_guest();
        std::thread::sleep(STEP);
        // The second one runs only for the moment before each look.
        second.enter_guest();
        let (stopped, passed) = stop();
        assert_eq!(stopped, SECOND * 5 + passed);
        second.leave_guest();
        first.enter_guest();
        assert_eq!(lost(&first), before);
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
        // With the times before and after the look.
        let has_run = || {
            let before = began.elapsed();
            let is_enough = outside.run().end(Instant::now()).is_some();
            (is_enough, lost(&outside), before..began.elapsed())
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
                assert!(time.end - least >= SHORTEST_RUN);
                count += 1;
            } else {
                assert_eq!(count, 0, "{time:?} {lost:?}");
                assert!(
                    (least..=most).contains(&lost),
                    "{lost:?} {least:?} {most:?}"
                );
                assert!(time.start - most < SHORTEST_RUN, "{time:?} {most:?}");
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

    /// The coarse clock is still behind the exact one then, so the vCPU would seem to have run for too
    /// short a time again at its next access.
    #[test]
    fn a_vcpu_that_has_run_for_long_enough_has_so_after_its_next_access_too() {
        let outside = Outside::default();
        let has_run = || outside.run().end(Instant::now()).is_some();
        // In a few rounds, the coarse clock moves meanwhile.
        for round in 0..100 {
            outside.begin();
            let now = host_clock(libc::CLOCK_MONOTONIC);
            let began = now - SHORTEST_RUN.as_nanos() as u64;
            outside.began.store(began, Ordering::Relaxed);
            outside.since.store(now, Ordering::Relaxed);
            // This leaves exactly the shortest run.
            outside.enter_guest();
            assert!(has_run(), "{round}");
            outside.leave_guest();
            assert!(has_run(), "{round}");
        }
    }

    /// The thread that looks has to wait, and the vCPU enters or leaves `KVM_RUN` meanwhile. Its time
    /// outside must not count as inside, wherever the wait is.
    #[test]
    fn a_wait_during_a_look_at_a_vcpu_adds_no_time_inside() {
        const STEP: Duration = Duration::from_millis(20);
        for (is_inside, wait, changes) in [false, true]
            .into_iter()
            .flat_map(|is_inside| (0..3).map(move |wait| (is_inside, wait)))
            .flat_map(|(is_inside, wait)| (1..4).map(move |changes| (is_inside, wait, changes)))
        {
            let outside = Outside::default();
            outside.begin();
            // Longer than all that comes later, so that it is noticed if it counts as inside.
            std::thread::sleep(STEP * 5);
            // When it has entered, and an upper bound of the time that it was inside before.
            let mut entered = None;
            let mut most = Duration::ZERO;
            let mut change = || {
                entered = match entered {
                    None => {
                        let now = Instant::now();
                        outside.enter_guest();
                        Some(now)
                    }
                    Some(entered) => {
                        outside.leave_guest();
                        most += Instant::elapsed(&entered);
                        None
                    }
                };
                std::thread::sleep(STEP);
            };
            if is_inside {
                change();
            }
            let mut waits = 0;
            let run = outside.run_with(|| {
                if waits == wait {
                    (0..changes).for_each(|_| change());
                }
                waits += 1;
            });
            assert_eq!(waits, 3);
            most += entered.map_or(Duration::ZERO, |entered| entered.elapsed());
            assert!(
                run.inside <= most,
                "{is_inside} {wait} {changes}: {run:?} {most:?}"
            );
        }
    }

    /// Another thread looks all the time while the vCPU is outside for long and inside for a moment.
    #[test]
    fn whoever_looks_at_a_vcpu_never_finds_it_inside_for_too_long() {
        const OUTSIDE: Duration = Duration::from_micros(50);
        const ROUNDS: usize = 300;
        // The bound gets less exact with each, and has to stay below OUTSIDE.
        const ENTRIES: u64 = 20;
        // Another CPU can see a change a little later than it was made.
        const LATE: Duration = Duration::from_micros(10);
        let spin = |time| {
            let start = Instant::now();
            while start.elapsed() < time {
                std::hint::spin_loop();
            }
        };
        for round in 0..ROUNDS {
            let outside = Outside::default();
            outside.begin();
            // At least the time inside, and how often the vCPU was there.
            let most = AtomicU64::new(0);
            let entries = AtomicU64::new(0);
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    let mut sum = Duration::ZERO;
                    for _ in 0..ENTRIES {
                        spin(OUTSIDE);
                        let start = Instant::now();
                        outside.enter_guest();
                        outside.leave_guest();
                        sum += start.elapsed();
                        most.store(sum.as_nanos() as u64, Ordering::Release);
                        entries.fetch_add(1, Ordering::Release);
                    }
                });
                let mut last = 0;
                while last < ENTRIES {
                    let mut longest = Duration::ZERO;
                    let mut now = last;
                    while now == last {
                        longest = longest.max(outside.run().inside);
                        now = entries.load(Ordering::Acquire);
                    }
                    // The last look can have been in the next entry already.
                    last = ENTRIES.min(now + 1);
                    while entries.load(Ordering::Acquire) < last {
                        std::hint::spin_loop();
                    }
                    let most = Duration::from_nanos(most.load(Ordering::Acquire));
                    // Otherwise it uses the coarse clock, and the time outside does not grow.
                    if most < SHORTEST_RUN {
                        assert!(
                            longest <= most + LATE,
                            "{round} {last} {longest:?} {most:?}"
                        );
                    }
                }
            });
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
        time.stop(at(10), [run(SECOND)]);
        time.allow(at(100));
        time.stop(at(101), [run(SECOND / 10)]);
        time.allow(at(7101));
        time.stop(at(7102), [run(SECOND / 10)]);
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
        time.stop(start + SECOND * 20, [run(SECOND * 10)]);
        assert_eq!(time.at(start + SECOND * 23), SECOND * 3);
        // Nothing wraps around.
        let most = StopTime::restored(Duration::MAX, start);
        assert_eq!(most.at(start + SECOND), Duration::MAX);
    }
}
