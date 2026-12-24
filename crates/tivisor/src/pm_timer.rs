//! The power management timer of ACPI (S-A2, S-T6).
//!
//! A counter that always runs at 3.579545 MHz. Firmware uses it to wait, and operating
//! systems use it to check other clocks. The ACPI specification describes it in chapter
//! 4.8.2.1. There is no event when the highest bit changes, so its status bit stays 0.

use std::sync::atomic::{AtomicI64, Ordering};

use crate::bus::{ConfigChange, Device};
use crate::clock::host_clock;

/// Size of the register. All 32 bits count, and the ACPI tables say so.
pub(crate) const LEN: u8 = 4;

/// Ticks per second.
const FREQUENCY: u128 = 3_579_545;
const SECOND: u128 = 1_000_000_000;

/// The timer of a VM. Its value is 0 when the VM is created.
///
/// This changes only before the guest runs, so vCPUs can read it at the same time without a
/// lock (S-A2).
#[derive(Debug)]
pub struct PmTimer {
    /// The time of the host when the value was 0. The difference to the current time, in
    /// nanoseconds, is the whole state. The number of ticks would not be enough to
    /// continue exactly.
    ///
    /// It is negative if the VM was saved after a longer time than this host has run.
    start: AtomicI64,
}

impl Default for PmTimer {
    fn default() -> Self {
        Self::new()
    }
}

impl PmTimer {
    /// A timer that is 0 now.
    pub fn new() -> Self {
        Self {
            start: AtomicI64::new(host_time().cast_signed()),
        }
    }

    /// Nanoseconds since the value was 0, when [`host_time`] was `now`.
    pub(crate) fn elapsed_at(&self, now: u64) -> u64 {
        let start = self.start.load(Ordering::Relaxed);
        // The clock never goes back, not even between CPUs.
        now.cast_signed().saturating_sub(start).max(0) as u64
    }

    /// Continues as if `elapsed` nanoseconds had passed since the value was 0, when
    /// [`host_time`] was `now`. No vCPU may have run.
    pub(crate) fn set(&self, now: u64, elapsed: u64) {
        let start = now.cast_signed().wrapping_sub(elapsed.cast_signed());
        self.start.store(start, Ordering::Relaxed);
    }

    fn value(&self) -> u32 {
        ticks(self.elapsed_at(host_time()))
    }
}

/// The value after this many nanoseconds. It wraps around after about 20 minutes.
fn ticks(nanoseconds: u64) -> u32 {
    // The product needs more than 64 bits after 86 minutes.
    (u128::from(nanoseconds) * FREQUENCY / SECOND) as u32
}

/// Nanoseconds on a clock of the host that nobody can set.
///
/// KVM derives kvmclock from the same clock, and the TSC of the guest has the same rate, so
/// the clocks of a guest agree. `Instant` would follow the corrections of NTP, which
/// change its rate.
fn host_time() -> u64 {
    host_clock(libc::CLOCK_MONOTONIC_RAW)
}

impl Device for PmTimer {
    /// Reads any part of the register. All bytes of one access belong to the same value.
    fn read(&self, offset: u64, data: &mut [u8]) -> Option<ConfigChange> {
        let bytes = self.value().to_le_bytes();
        for (to, from) in data.iter_mut().zip(bytes.iter().skip(offset as usize)) {
            *to = *from;
        }
        None
    }

    /// The register is read-only.
    fn write(&self, _: u64, _: &[u8]) -> Option<ConfigChange> {
        None
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::address_map::AddressMap;
    use crate::bus::{Bus, DeviceBus};

    /// A timer that was at 0 this long ago.
    fn running_for(nanoseconds: u64) -> PmTimer {
        let timer = PmTimer::new();
        timer.set(host_time(), nanoseconds);
        timer
    }

    fn read<const N: usize>(timer: &PmTimer, offset: u64) -> [u8; N] {
        let mut data = [0xff; N];
        assert_eq!(timer.read(offset, &mut data), None);
        data
    }

    fn value(timer: &PmTimer) -> u32 {
        u32::from_le_bytes(read(timer, 0))
    }

    #[test]
    fn the_rate_is_exact() {
        assert_eq!(ticks(0), 0);
        // The first tick comes after 279.365... ns.
        assert_eq!((ticks(279), ticks(280)), (0, 1));
        assert_eq!(
            (ticks(999_999_999), ticks(1_000_000_000)),
            (3_579_544, 3_579_545)
        );
        // No error builds up: this is ten years.
        let seconds = 10 * 365 * 24 * 60 * 60;
        let expected = seconds * 3_579_545 % (1 << 32);
        assert_eq!(u64::from(ticks(seconds * 1_000_000_000)), expected);
        let _ = ticks(u64::MAX);
    }

    #[test]
    fn the_value_wraps_around_after_32_bits() {
        // The first nanosecond at which this many ticks are over.
        let time = |ticks: u128| (ticks * SECOND).div_ceil(FREQUENCY) as u64;
        // Guests that use only 24 bits see a wrap-around here, and the others do not.
        assert_eq!(ticks(time(1 << 24) - 1), 0x00ff_ffff);
        assert_eq!(ticks(time(1 << 24)), 0x0100_0000);
        assert_eq!(ticks(time(1 << 31) - 1), 0x7fff_ffff);
        assert_eq!(ticks(time(1 << 31)), 0x8000_0000);
        for round in 1..=5 {
            let wrap = time(round << 32);
            assert_eq!(ticks(wrap - 1), 0xffff_ffff, "round {round}");
            assert_eq!(ticks(wrap), 0, "round {round}");
            assert_eq!(ticks(wrap + 280), 1, "round {round}");
        }
        assert_eq!(time(1 << 32), 1_199_864_031_882);
    }

    #[test]
    fn a_running_timer_wraps_around() {
        // One second before the end. The loop also ends on a host that is slower.
        let timer = running_for(1_198_864_031_882);
        let mut last = 0;
        loop {
            let now = value(&timer);
            if now < last {
                break;
            }
            last = now;
        }
        assert!(last > 0xff00_0000, "{last:#x}");
    }

    /// Whatever sets or corrects the time of the host does not reach the timer, because it
    /// agrees with the clock that nothing changes.
    #[test]
    fn the_timer_follows_the_raw_clock() {
        let raw = || {
            let mut time = [0i64; 2];
            // SAFETY: a `timespec` on x86-64 has the layout of this array.
            let result =
                unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC_RAW, time.as_mut_ptr().cast()) };
            assert_eq!(result, 0);
            time[0] as u64 * 1_000_000_000 + time[1] as u64
        };
        let before = raw();
        let timer = PmTimer::new();
        let start = timer.start.load(Ordering::Relaxed) as u64;
        assert!((before..=raw()).contains(&start));
        for _ in 0..1000 {
            let earliest = ticks(raw() - start);
            let now = value(&timer);
            let latest = ticks(raw() - start);
            assert!((earliest..=latest).contains(&now));
        }
    }

    #[test]
    fn several_vcpus_never_see_it_go_back() {
        let timer = PmTimer::new();
        let last = std::sync::atomic::AtomicU32::new(0);
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| {
                    for _ in 0..20_000 {
                        // Any value that another thread has seen before this read.
                        let seen = last.load(std::sync::atomic::Ordering::SeqCst);
                        let now = value(&timer);
                        assert!(now >= seen, "{now} after {seen}");
                        last.fetch_max(now, std::sync::atomic::Ordering::SeqCst);
                    }
                });
            }
        });
    }

    #[test]
    fn parts_of_the_register_can_be_read() {
        // The upper half changes every 18 ms, so read it between two complete reads until
        // it was the same in both.
        let timer = running_for(1_000_000_000_000);
        let stable = |read: &dyn Fn() -> Vec<u8>, bytes: std::ops::Range<usize>| {
            loop {
                let before = value(&timer);
                let part = read();
                let after = value(&timer);
                if before >> 16 == after >> 16 {
                    assert_eq!(part, before.to_le_bytes()[bytes]);
                    return;
                }
            }
        };
        stable(&|| read::<2>(&timer, 2).to_vec(), 2..4);
        stable(&|| read::<1>(&timer, 2).to_vec(), 2..3);
        stable(&|| read::<1>(&timer, 3).to_vec(), 3..4);

        // The lower half changes all the time, so all of its bits show up.
        let mut ones = [0; 2];
        let mut zeros = [0; 2];
        while (ones, zeros) != ([0xff; 2], [0xff; 2]) {
            let [low] = read::<1>(&timer, 0);
            let [middle, _] = read::<2>(&timer, 1);
            for (i, byte) in [low, middle].into_iter().enumerate() {
                ones[i] |= byte;
                zeros[i] |= !byte;
            }
        }
    }

    #[test]
    fn no_access_panics_or_writes_too_much() {
        let timer = running_for(1_000_000_000_000);
        for offset in 0..8 {
            for len in 0..=8 {
                let mut data = vec![0xa5; len];
                assert_eq!(timer.write(offset, &data), None);
                assert_eq!(timer.read(offset, &mut data), None);
                let outside = (4 - offset.min(4)) as usize;
                assert!(data.iter().skip(outside).all(|b| *b == 0xa5));
            }
        }
    }

    #[test]
    fn writes_have_no_effect() {
        const PORT: u16 = 0x608;
        let (bus, mut editor) = DeviceBus::new(AddressMap::direct_boot(2 << 20, 46).unwrap());
        let timer = Arc::new(running_for(600_000_000_000));
        editor
            .add_ports(PORT, LEN.into(), Arc::<PmTimer>::clone(&timer))
            .unwrap();
        for (port, data) in [
            (PORT, &[0; 4][..]),
            (PORT, &[0xff; 4]),
            (PORT, &[0; 2]),
            (PORT + 3, &[0xff]),
        ] {
            let before = value(&timer);
            assert_eq!(bus.port_write(port, data), None);
            let mut now = [0; 4];
            assert_eq!(bus.port_read(PORT, &mut now), None);
            let now = u32::from_le_bytes(now);
            assert!((before..=value(&timer)).contains(&now));
        }
        // An access that is only partly inside reaches nothing (S-V5).
        for port in [PORT - 1, PORT + 1] {
            let mut data = [0xff; 4];
            assert_eq!(bus.port_read(port, &mut data), None);
            assert_eq!(data, [0xff; 4]);
        }
    }

    #[test]
    fn a_timer_can_be_older_than_the_host() {
        let timer = PmTimer::new();
        // The host has just started, and the VM had run for ten years.
        let years = 10 * 365 * 24 * 3600 * 1_000_000_000;
        timer.set(5, years);
        assert_eq!(timer.elapsed_at(5), years);
        assert_eq!(timer.elapsed_at(1005), years + 1000);
        let now = host_time();
        assert_eq!(timer.elapsed_at(now), years + now - 5);
    }
}
