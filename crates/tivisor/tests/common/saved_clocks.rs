//! Compares the clocks of each saved state with the time of the host since the last one. This needs
//! nothing from the guest, so it also finds that all clocks move together.

use std::time::{Duration, Instant, UNIX_EPOCH};

use tivisor::clock::ClockState;

/// What the clocks showed at a moment between two others.
#[derive(Debug, Clone)]
struct Known {
    clocks: ClockState,
    not_before: Instant,
    not_after: Instant,
}

/// The clocks of one VM after the other.
#[derive(Debug, Default)]
pub struct SavedClocks {
    known: Option<Known>,
    /// Within how many nanoseconds each restore has set the clocks. This does not find a smaller
    /// mistake of a restore. For a save, the limit is [`TOLERANCE`].
    pub uncertain: Vec<u64>,
    /// How many saves were not compared, because the time of the host was set meanwhile.
    pub skipped: u32,
}

/// The same moment on both clocks of the host.
#[derive(Debug, Clone, Copy)]
pub struct HostTime {
    pub instant: Instant,
    pub real: Duration,
}

impl HostTime {
    pub fn now() -> Self {
        loop {
            let instant = Instant::now();
            let real = UNIX_EPOCH.elapsed().unwrap();
            // The host can have done something else in between.
            if instant.elapsed() < Duration::from_nanos(500) {
                return Self { instant, real };
            }
        }
    }

    /// Whether the real time was set since `began`, and not only corrected slowly.
    fn was_set_since(&self, began: &Self) -> bool {
        let passed = (self.instant - began.instant).as_nanos() as f64;
        let real = self.real.as_nanos() as f64 - began.real.as_nanos() as f64;
        (real - passed).abs() > passed * RATE + TOLERANCE
    }
}

/// The two rates can differ by this: NTP can change that of the host by 500 ppm.
const RATE: f64 = 5e-4;
/// For the time between two instructions.
const TOLERANCE: f64 = 1_000.0;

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
    }

    /// A VM continues with these clocks, which were set between the two moments.
    pub fn restored(&mut self, clocks: &ClockState, not_before: Instant, not_after: Instant) {
        self.uncertain
            .push((not_after - not_before).as_nanos() as u64);
        self.known = Some(Known {
            clocks: clocks.clone(),
            not_before,
            not_after,
        });
    }

    /// Fails if these clocks do not fit to what is known about the same VM. They were read since
    /// `began`, and just now at the latest.
    pub fn saved(&mut self, clocks: &ClockState, began: HostTime) -> Result<(), String> {
        // The time of the host belongs to the same moment as the clocks.
        let now = HostTime::now();
        if now.was_set_since(&began) {
            // So it is not known when the clocks were read.
            self.skipped += 1;
            self.known = None;
            return Ok(());
        }
        let ago = now.real.checked_sub(Duration::from_nanos(clocks.real_time));
        let read = ago.and_then(|ago| now.instant.checked_sub(ago));
        let Some(read) = read.filter(|read| *read >= began.instant) else {
            return Err(format!(
                "the save took {:?}, but its clocks were read {ago:?} ago: {clocks:?}",
                now.instant - began.instant
            ));
        };
        let new = Known {
            clocks: clocks.clone(),
            not_before: read,
            not_after: read,
        };
        let Some(old) = self.known.replace(new) else {
            return Ok(());
        };
        let nanoseconds = |from: Instant| read.saturating_duration_since(from).as_nanos() as f64;
        let least = nanoseconds(old.not_after) * (1.0 - RATE) - TOLERANCE;
        let most = nanoseconds(old.not_before) * (1.0 + RATE) + TOLERANCE;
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
}
