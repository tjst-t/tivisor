//! Compares the clocks of each saved state with the time of the host since the last one. This needs
//! nothing from the guest, so it also finds that all clocks move together.
//!
//! The time of the host is `CLOCK_MONOTONIC_RAW`. Something that synchronizes the host can make the
//! other clocks faster or slower, by up to about 10 %, and the guest does not notice.

use std::time::Duration;

use tivisor::clock::ClockState;

use super::stress_guest::HostTime;
use super::stuck::print_always;

/// What the clocks showed at a moment between two others of [`HostTime::raw`].
#[derive(Debug, Clone)]
struct Known {
    clocks: ClockState,
    not_before: Duration,
    not_after: Duration,
    /// How far from that the clocks can be, in nanoseconds.
    error: f64,
}

/// The clocks of one VM after the other.
#[derive(Debug, Default)]
pub struct SavedClocks {
    known: Option<Known>,
    /// Whether there was a save or a restore since the VM has started.
    has_begun: bool,
    /// Within how many nanoseconds each restore has set the clocks. This does not find a smaller
    /// mistake of a restore. For a save, the limit is [`TOLERANCE`].
    pub uncertain: Vec<u64>,
    /// How many saves were compared, and could have shown a mistake that is not much larger than
    /// [`EXACT`]. On a busy host, the limits are wider, because it takes longer until the next save.
    pub compared: u32,
    /// How many were compared, but the moment of the save was not known well enough, because the other
    /// clocks of the host had another rate.
    pub inexact: u32,
    /// How many had nothing to be compared with, because the VM has just started or was reset.
    pub first: u32,
    /// How many of the others were the first ones too, but are in `skipped`.
    pub first_skipped: u32,
    /// The same because the one before is in `skipped`.
    pub unknown: u32,
    /// How many were not compared, because the time of the host was set meanwhile.
    pub skipped: u32,
    /// The largest error that a save or a restore has reported, in nanoseconds.
    pub largest_error: u64,
    /// By how many nanoseconds at most the moment of a save was not known, because the other clocks
    /// of the host had another rate meanwhile. If this is large, the comparison finds only larger
    /// mistakes. Usually, it is less than 1 us. If the rate changes to the opposite during the save,
    /// this is too small, and a correct VMM can fail.
    pub largest_change: u64,
}

/// The TSC and the clock of the host can differ by this, if the host counts with another timer.
const RATE: f64 = 5e-4;
/// For the time between two instructions.
const TOLERANCE: f64 = 1_000.0;
/// Up to this error, in nanoseconds, a comparison counts. The time between a restore and the moment
/// that the test knows is not included, and neither is [`RATE`], because both are only that long on a
/// busy host. After 200 ms, the latter is as large as this.
const EXACT: f64 = 100_000.0;
/// The largest error that a save or a restore may report, in nanoseconds (S-L1). With a wrong and
/// larger one, the comparison would find nothing.
const LARGEST_ERROR: u64 = 10_000;

/// The TSC of each vCPU, kvmclock and the PM timer, in nanoseconds.
fn values(clocks: &ClockState) -> impl Iterator<Item = (String, f64)> {
    let khz = if clocks.tsc_was_scaled {
        clocks.tsc_khz
    } else {
        clocks.host_khz
    };
    let tsc = clocks.tsc.iter().enumerate();
    let tsc = tsc.map(move |(n, tsc)| (format!("TSC {n}"), *tsc as f64 * 1e6 / f64::from(khz)));
    let others = [
        ("kvmclock".into(), clocks.kvmclock as f64),
        ("PM timer".into(), clocks.pm_timer as f64),
    ];
    tsc.chain(others)
}

impl SavedClocks {
    /// The VM is another one, or its clocks start again.
    pub fn forget(&mut self) {
        self.known = None;
        self.has_begun = false;
    }

    /// A VM continues with these clocks, which were set between the two moments. `error` is what the
    /// restore has reported.
    pub fn restored(
        &mut self,
        clocks: &ClockState,
        not_before: Duration,
        not_after: Duration,
        error: Duration,
    ) {
        let error = error.as_nanos() as u64;
        assert!(error <= LARGEST_ERROR, "the restore reports {error} ns");
        self.largest_error = self.largest_error.max(error);
        self.uncertain
            .push((not_after - not_before).as_nanos() as u64);
        self.has_begun = true;
        self.known = Some(Known {
            clocks: clocks.clone(),
            not_before,
            not_after,
            error: error as f64,
        });
    }

    /// Fails if these clocks do not fit to what is known about the same VM. They were read since
    /// `began`, and before `now`.
    pub fn saved(
        &mut self,
        clocks: &ClockState,
        began: HostTime,
        now: HostTime,
    ) -> Result<(), String> {
        if clocks.error > LARGEST_ERROR {
            return Err(format!("the save reports too large an error: {clocks:?}"));
        }
        let nanoseconds = |time: Duration| time.as_nanos() as f64;
        // The time of the host belongs to the same moment as the clocks.
        let (monotonic, raw) = (now.monotonic - began.monotonic, now.raw - began.raw);
        let real = nanoseconds(now.real) - nanoseconds(began.real);
        if (real - nanoseconds(monotonic)).abs() > TOLERANCE {
            // So it is not known when the clocks were read.
            self.skipped += 1;
            self.first_skipped += u32::from(!self.has_begun);
            self.known = None;
            self.has_begun = true;
            return Ok(());
        }
        let ago = now.real.checked_sub(Duration::from_nanos(clocks.real_time));
        let Some(ago) = ago.filter(|ago| *ago <= monotonic) else {
            return Err(format!(
                "the save took {monotonic:?}, but its clocks were read {ago:?} ago: {clocks:?}"
            ));
        };
        // As if the rate had been the same all the time. Then this is exact.
        let read = now.raw - ago.mul_f64(raw.as_secs_f64() / monotonic.as_secs_f64());
        let changed = nanoseconds(raw.abs_diff(monotonic));
        self.largest_error = self.largest_error.max(clocks.error);
        self.largest_change = self.largest_change.max(changed as u64);
        let new = Known {
            clocks: clocks.clone(),
            not_before: read,
            not_after: read,
            error: clocks.error as f64 + changed,
        };
        let error = TOLERANCE + new.error;
        let has_begun = std::mem::replace(&mut self.has_begun, true);
        let Some(old) = self.known.replace(new) else {
            *(if has_begun {
                &mut self.unknown
            } else {
                &mut self.first
            }) += 1;
            return Ok(());
        };
        let since = |from: Duration| nanoseconds(read.saturating_sub(from));
        let error = error + old.error;
        *(if error > EXACT {
            &mut self.inexact
        } else {
            &mut self.compared
        }) += 1;
        let least = since(old.not_after) * (1.0 - RATE) - error;
        let most = since(old.not_before) * (1.0 + RATE) + error;
        for ((name, now), (_, before)) in values(clocks).zip(values(&old.clocks)) {
            let passed = now - before;
            if !(least..=most).contains(&passed) {
                return Err(format!(
                    "{name} has moved by {passed:.0} ns since the last save or restore, but \
                     between {least:.0} and {most:.0} ns have passed\n{:?}\n{clocks:?}",
                    old.clocks
                ));
            }
        }
        Ok(())
    }

    /// Fails if a test has compared less than half of its saves. `starts` is after how many starts and
    /// resets of the VM there was a save. Only these have nothing to be compared with, and more of them
    /// mean that this has lost the clocks of a save or a restore.
    pub fn check(&self, starts: u32) {
        let text = self.counts();
        assert!(
            self.first + self.first_skipped <= starts,
            "more than {starts} saves were the first ones: {text}"
        );
        assert!(
            self.unknown <= self.skipped,
            "the clocks of a save or a restore are lost: {text}"
        );
        assert!(
            self.is_enough(self.compared + self.inexact),
            "too few clocks were compared: {text}"
        );
        if !self.has_verdict() {
            // The host does this, and not the VMM.
            print_always(&format!(
                "no verdict, because the clocks of the host have different rates, and the saves take \
                 too long for that: {text}"
            ));
        }
    }

    /// Without the lists, which are long after many restores.
    fn counts(&self) -> String {
        let Self {
            compared,
            inexact,
            first,
            first_skipped,
            unknown,
            skipped,
            largest_error,
            largest_change,
            ..
        } = self;
        format!(
            "{compared} compared, {inexact} inexact, {first} first, {unknown} unknown, {skipped} \
             skipped ({first_skipped} of them first), at most {largest_error} ns of error and \
             {largest_change} ns of change"
        )
    }

    /// Whether the comparisons could have shown a small mistake.
    pub fn has_verdict(&self) -> bool {
        self.is_enough(self.compared)
    }

    fn is_enough(&self, compared: u32) -> bool {
        let saves = self.compared + self.inexact + self.unknown + self.skipped;
        compared > 0 && 2 * compared >= saves
    }
}
