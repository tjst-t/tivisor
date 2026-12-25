//! Waiting for the events of a machine in which Linux runs.

#![allow(dead_code, reason = "one file only tests this")]

use std::collections::BTreeSet;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;

use tivisor::control::Event;

use crate::remote::Output;
use crate::stuck::{Patience, Silence, Threads, print_always};

/// The next event.
///
/// On a busy host, a boot can take minutes, but Linux prints something all the time. So the
/// wait only ends early if there was no output for long, which is a guest that stands still. A
/// shorter silence gives a warning.
pub fn next(events: &Receiver<Event>, output: &Output) -> Result<Event, RecvTimeoutError> {
    let (event, warning) = next_or_warning(events, output, Silence::new());
    if let Some(warning) = warning {
        print_always(&warning);
    }
    event
}

/// Also returns the warning, if there was a long silence.
pub fn next_or_warning<T>(
    events: &Receiver<T>,
    output: &Output,
    mut silence: Silence,
) -> (Result<T, RecvTimeoutError>, Option<String>) {
    const SILENCE: Duration = Duration::from_secs(300);
    let len = || output.0.lock().unwrap().len();
    // Only the vCPUs that print are known. While others wait for a CPU, the time counts, so
    // there can be a warning without a reason, but none is missing.
    let mut writers = BTreeSet::new();
    let mut threads = Threads::of([]);
    let mut patience = Patience::new(&threads, Patience::LONGEST);
    let mut before = len();
    loop {
        let event = events.recv_timeout(Duration::from_millis(100));
        let now = len();
        if now != before || event.is_ok() {
            before = now;
            silence.ends(&mut patience, &threads);
            // A reset creates new threads.
            let now = output.writers();
            if now != writers {
                let new = Threads::of(now.iter().copied());
                patience.change(&threads, &new);
                (writers, threads) = (now, new);
            }
        }
        let is_over = patience.is_over(&threads) || silence.is_longer_than(SILENCE, &patience);
        if !matches!(event, Err(RecvTimeoutError::Timeout)) || is_over {
            silence.ends(&mut patience, &threads);
            return (event, silence.warning());
        }
    }
}
