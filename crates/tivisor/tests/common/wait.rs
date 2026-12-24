//! Waiting with a limit, so that a mistake fails a test instead of blocking all of them.

use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// The result of the thread, which must end within the limit.
pub fn join<T>(thread: JoinHandle<T>, limit: Duration) -> T {
    let start = Instant::now();
    while !thread.is_finished() {
        assert!(start.elapsed() < limit, "a thread does not end");
        thread::sleep(Duration::from_millis(1));
    }
    thread.join().unwrap()
}
