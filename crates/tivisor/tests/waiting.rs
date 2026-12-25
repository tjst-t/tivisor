//! The parts of other tests that wait for a guest. These are in a file of their own, because
//! some of the others must not run together with more tests.

use std::io::Write;
use std::sync::mpsc;
use std::time::{Duration, Instant};

#[macro_use]
mod common;
#[path = "common/boot.rs"]
mod boot;
#[path = "common/linux_events.rs"]
mod linux_events;
#[path = "common/remote.rs"]
mod remote;
#[path = "common/stuck.rs"]
mod stuck;
use remote::{Output, TIMEOUT};
use stuck::{Patience, Silence, Threads};

#[test]
fn a_long_silence_gives_a_warning_after_the_guest_went_on() {
    let ago = |seconds| Instant::now() - Duration::from_secs(seconds);
    let threads = Threads::of([]);
    for (seconds, expected) in [(0, false), (15, false), (25, true)] {
        let mut patience = Patience::new(&threads, TIMEOUT);
        let mut silence = Silence::new();
        patience.last.0 = ago(seconds);
        silence.last.0 = ago(seconds);
        silence.ends(&mut patience, &threads);
        // More output, without a pause.
        silence.ends(&mut patience, &threads);
        assert_eq!(silence.warning().is_some(), expected, "{seconds} s");
    }
}

#[test]
fn only_the_time_without_a_cpu_does_not_count() {
    let effective = |ran, waited| {
        let [time, ran, waited] = [1000, ran, waited].map(Duration::from_millis);
        stuck::effective(time, ran, waited).as_millis()
    };
    assert_eq!(effective(0, 0), 1000);
    assert_eq!(effective(200_000, 0), 1000);
    // Almost idle, so there was hardly anything to wait for.
    assert_eq!(effective(1, 9), 991);
    assert_eq!(effective(100, 900), 100);
    assert_eq!(effective(8_000, 192_000), 40);
}

#[test]
fn a_silence_before_an_event_gives_a_warning() {
    const LIMIT: Duration = Duration::from_secs(2);
    for pauses in [false, true] {
        let (sender, events) = mpsc::channel();
        let output = Output::default();
        let mut writer = output.clone();
        let mut guest = move || {
            writer.write_all(b"begins").unwrap();
            if pauses {
                // Not all of it counts on a busy host.
                std::thread::sleep(3 * LIMIT);
            }
            writer.write_all(b"goes on").unwrap();
            sender.send(1).unwrap();
        };
        let guest = if pauses {
            Some(std::thread::spawn(guest))
        } else {
            // Everything is there before the wait begins.
            guest();
            None
        };
        // A busy host can stop this thread too, which must not look like a pause.
        let limit = if pauses { LIMIT } else { TIMEOUT };
        let (event, warning) =
            linux_events::next_or_warning(&events, &output, Silence::with_limit(limit));
        assert_eq!(event, Ok(1));
        assert_eq!(warning.is_some(), pauses, "{warning:?}");
        if let Some(guest) = guest {
            guest.join().unwrap();
        }
    }
}
