//! How long an operation may wait, and whether somebody still wants it.

use std::time::{Duration, Instant};

/// How often to look whether the operation was canceled, because nothing wakes the thread then.
const INTERVAL: Duration = Duration::from_millis(100);

/// A limit for all waits of an operation together.
///
/// Whoever waits does so until [`Self::next_look`], then asks [`Self::is_over`], and waits again
/// if that is false. No lock may be held for these questions, because `canceled` can need any.
#[derive(Clone, Copy)]
pub(crate) struct Limit<'a> {
    /// `None` if there is none, or if it is too far away for the clock.
    deadline: Option<Instant>,
    /// Once this has returned true, it always has to.
    canceled: Option<&'a dyn Fn() -> bool>,
}

impl<'a> Limit<'a> {
    /// The operation has this much time from now, and nobody can cancel it.
    pub(crate) fn new(timeout: Duration) -> Self {
        Self {
            deadline: Instant::now().checked_add(timeout),
            canceled: None,
        }
    }

    /// The same limit, but the operation also ends soon after `canceled` returns true.
    pub(crate) fn unless<'b>(self, canceled: &'b dyn Fn() -> bool) -> Limit<'b> {
        Limit {
            deadline: self.deadline,
            canceled: Some(canceled),
        }
    }

    /// When it is over even if nobody cancels it. `None` if that is never.
    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    /// Whoever can cancel this limit can also cancel the new one, which begins now.
    pub(crate) fn restart(&self, timeout: Duration) -> Self {
        Self {
            canceled: self.canceled,
            ..Limit::new(timeout)
        }
    }

    /// When a wait has to end at the latest. `None` if it can take any time.
    pub(crate) fn next_look(&self) -> Option<Instant> {
        let look = self.canceled.map(|_| Instant::now() + INTERVAL);
        look.into_iter().chain(self.deadline).min()
    }

    /// Repeats a wait that ends at the given time, until it ends for another reason or the limit
    /// is over.
    pub(crate) fn wait<T, E>(
        &self,
        mut wait: impl FnMut(Option<Instant>) -> Result<T, E>,
        is_too_late: impl Fn(&E) -> bool,
    ) -> Result<T, E> {
        loop {
            match wait(self.next_look()) {
                Err(e) if is_too_late(&e) && !self.is_over() => {}
                result => return result,
            }
        }
    }

    pub(crate) fn is_canceled(&self) -> bool {
        self.canceled.is_some_and(|canceled| canceled())
    }

    /// Whether to give up now.
    pub(crate) fn is_over(&self) -> bool {
        self.deadline.is_some_and(|d| Instant::now() >= d) || self.is_canceled()
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    #[test]
    fn a_wait_ends_at_the_deadline_or_soon_after_it_was_canceled() {
        let never = Limit::new(Duration::MAX);
        assert_eq!(never.next_look(), None);
        assert!(!never.is_over());
        let now = Limit::new(Duration::ZERO);
        assert!(now.next_look().is_some_and(|look| look <= Instant::now()));
        assert!(now.is_over() && !now.is_canceled());

        let canceled = Cell::new(false);
        let is_canceled = || canceled.get();
        let limit = never.unless(&is_canceled);
        let latest = |start: Instant| start + Duration::from_secs(1);
        let start = Instant::now();
        assert!(
            limit
                .next_look()
                .is_some_and(|look| look > start && look < latest(Instant::now()))
        );
        assert!(!limit.is_over());
        // The deadline can come first.
        assert!(now.unless(&is_canceled).next_look() <= Some(Instant::now()));
        canceled.set(true);
        assert!(limit.is_over() && limit.is_canceled());
    }
}
