//! The request to end the vCPUs of a VM (S-V6).
//!
//! This is not only a message to the control thread, because that thread sometimes waits for
//! something else: the end of accesses to devices ([`crate::bus`]). It looks here then too.

use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use crate::stop::REPEAT;

/// How long the vCPUs may take to end.
pub(crate) const END_TIMEOUT: Duration = Duration::from_secs(30);

struct Request {
    /// When to give up.
    deadline: Instant,
    /// When to ask the vCPUs again.
    next: Instant,
    /// Asks them again.
    repeat: Arc<dyn Fn() + Send + Sync>,
}

struct State {
    /// [`END_TIMEOUT`], except in tests.
    timeout: Duration,
    request: Option<Request>,
}

/// Whether the vCPUs were asked to end, and when to give up.
pub(crate) struct Ending(Mutex<State>);

impl fmt::Debug for Ending {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let deadline = self.lock().request.as_ref().map(|r| r.deadline);
        f.debug_struct("Ending")
            .field("deadline", &deadline)
            .finish_non_exhaustive()
    }
}

impl Ending {
    pub(crate) fn new() -> Self {
        Self(Mutex::new(State {
            timeout: END_TIMEOUT,
            request: None,
        }))
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[cfg(test)]
    pub(crate) fn set_timeout_for_test(&self, timeout: Duration) {
        self.lock().timeout = timeout;
    }

    /// The vCPUs were asked to end just now, and `repeat` does it again. Only the first call
    /// has an effect.
    pub(crate) fn begin(&self, repeat: impl Fn() + Send + Sync + 'static) {
        let mut state = self.lock();
        let now = Instant::now();
        let deadline = now + state.timeout;
        state.request.get_or_insert_with(|| Request {
            deadline,
            next: now + REPEAT,
            repeat: Arc::new(repeat),
        });
    }

    pub(crate) fn has_begun(&self) -> bool {
        self.lock().request.is_some()
    }

    /// When to call [`Self::repeat`] next.
    pub(crate) fn next_time(&self) -> Option<Instant> {
        let state = self.lock();
        state.request.as_ref().map(|r| r.next.min(r.deadline))
    }

    /// Asks the vCPUs again if it is time for that. Returns whether to give up.
    pub(crate) fn repeat(&self, now: Instant) -> bool {
        let mut state = self.lock();
        let Some(request) = &mut state.request else {
            return false;
        };
        let expired = now >= request.deadline;
        if now >= request.next {
            request.next = now + REPEAT;
            let repeat = Arc::clone(&request.repeat);
            drop(state);
            repeat();
        }
        expired
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;

    #[test]
    fn the_request_is_repeated_until_the_deadline() {
        let ending = Ending::new();
        let start = Instant::now();
        assert!(!ending.has_begun() && !ending.repeat(start + END_TIMEOUT * 2));
        assert_eq!(ending.next_time(), None);
        let count = Arc::new(AtomicU32::new(0));
        let for_repeat = Arc::clone(&count);
        ending.begin(move || {
            for_repeat.fetch_add(1, Ordering::SeqCst);
        });
        let next = ending.next_time().unwrap();
        // A second request does not move the deadline.
        ending.begin(|| panic!("this is not used"));
        assert!(ending.has_begun());
        assert_eq!(ending.next_time(), Some(next));
        let ms = Duration::from_millis(1);
        assert!(!ending.repeat(next - ms));
        assert_eq!(count.load(Ordering::SeqCst), 0);

        let deadline = next - REPEAT + END_TIMEOUT;
        assert!(!ending.repeat(next));
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert_eq!(ending.next_time(), Some(next + REPEAT));
        assert!(!ending.repeat(deadline - ms));
        assert_eq!(ending.next_time(), Some(deadline));
        assert!(ending.repeat(deadline));
    }
}
