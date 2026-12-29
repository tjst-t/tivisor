//! The request to end the vCPUs of a VM (S-V6), also if the guest makes it: a reset, or
//! turning its power off.
//!
//! This is not only a message to the control thread, because that thread sometimes waits for
//! something else: the end of accesses to devices ([`crate::bus`]). It looks here then too.

use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use crate::control::ControlEnd;
use crate::stop::REPEAT;

/// How long the vCPUs may take to end.
pub(crate) const END_TIMEOUT: Duration = Duration::from_secs(30);

/// How long they may take at least after the control thread has ended, also if the time above
/// is over. Those that only waited for the control thread end then.
const LEAST_TIME: Duration = Duration::from_secs(2);

/// A vCPU looks this often whether it still has to wait for the control thread.
const _: () = assert!(LEAST_TIME.as_nanos() > REPEAT.as_nanos());

struct Request {
    /// When to give up.
    deadline: Instant,
    /// When to ask the vCPUs again.
    next: Instant,
}

struct State {
    /// [`END_TIMEOUT`], except in tests.
    timeout: Duration,
    request: Option<Request>,
    /// Asks the vCPUs again. `None` before they were asked.
    repeat: Option<Arc<dyn Fn() + Send + Sync>>,
    /// How the control thread has ended.
    control: Option<ControlEnd>,
    /// What the guest has asked for first.
    guest: Option<ControlEnd>,
    /// Called when the guest turns its power off.
    on_power_off: Option<Arc<dyn Fn() + Send + Sync>>,
}

/// Whether the vCPUs have to end, and when to give up.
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
            repeat: None,
            control: None,
            guest: None,
            on_power_off: None,
        }))
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[cfg(test)]
    pub(crate) fn set_timeout_for_test(&self, timeout: Duration) {
        self.lock().timeout = timeout;
    }

    /// The vCPUs have to end from now on. Only the first call has an effect, so whatever is
    /// asked for later, the time limit stays the same.
    pub(crate) fn begin(&self) {
        let mut state = self.lock();
        let now = Instant::now();
        let deadline = now + state.timeout;
        state.request.get_or_insert(Request {
            deadline,
            next: now + REPEAT,
        });
    }

    /// As `begin`, because the guest has asked for this end. The control thread may never learn
    /// it, if it has already given up.
    pub(crate) fn begin_for_guest(&self, end: ControlEnd) {
        let mut state = self.lock();
        let is_first = state.guest.is_none();
        state.guest.get_or_insert(end);
        let on_power_off = state.on_power_off.clone();
        drop(state);
        self.begin();
        if is_first
            && end == ControlEnd::PoweredOff
            && let Some(f) = on_power_off
        {
            f();
        }
    }

    /// Calls `f` as soon as [`Self::power_is_off`], on the thread of the vCPU that did it. The
    /// control thread can need much longer to notice.
    pub(crate) fn on_power_off(&self, f: impl Fn() + Send + Sync + 'static) {
        self.lock().on_power_off = Some(Arc::new(f));
    }

    /// Whether the guest has turned its power off, and has not asked for a reset before. No
    /// other VM follows then, unless something fails and the operator resets it.
    pub(crate) fn power_is_off(&self) -> bool {
        self.lock().guest == Some(ControlEnd::PoweredOff)
    }

    /// As `begin`. The vCPUs were asked to end just now, and `repeat` does it again. Only the
    /// first `repeat` is used.
    pub(crate) fn begin_with(&self, repeat: impl Fn() + Send + Sync + 'static) {
        self.begin();
        self.lock().repeat.get_or_insert_with(|| Arc::new(repeat));
    }

    /// The control thread ends for this reason. It says so before any vCPU can notice.
    pub(crate) fn set_control(&self, end: ControlEnd) {
        self.lock().control = Some(end);
    }

    /// How the control thread has ended, if it has, or what the guest has asked for. The guest
    /// can still do that until all vCPUs have ended, so this can change until then.
    pub(crate) fn control(&self) -> Option<ControlEnd> {
        let state = self.lock();
        match state.control? {
            end @ (ControlEnd::BarNotRemoved | ControlEnd::FirmwareWithoutVariables) => Some(end),
            end => Some(state.guest.unwrap_or(end)),
        }
    }

    pub(crate) fn has_begun(&self) -> bool {
        self.lock().request.is_some()
    }

    /// How long the vCPUs may still take when the control thread has ended.
    pub(crate) fn time_left(&self, now: Instant) -> Duration {
        let state = self.lock();
        let left = state.request.as_ref().map_or(state.timeout, |request| {
            request.deadline.saturating_duration_since(now)
        });
        left.max(LEAST_TIME)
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
            let repeat = state.repeat.clone();
            drop(state);
            if let Some(repeat) = repeat {
                repeat();
            }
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
        // The guest asks first.
        ending.begin();
        let next = ending.next_time().unwrap();
        // Other requests do not move the deadline.
        ending.begin_with(move || {
            for_repeat.fetch_add(1, Ordering::SeqCst);
        });
        ending.begin_with(|| panic!("this is not used"));
        ending.begin();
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

    #[test]
    fn the_time_that_is_left_has_a_lower_limit() {
        let ending = Ending::new();
        assert_eq!(ending.time_left(Instant::now()), END_TIMEOUT);
        ending.begin();
        let deadline = ending.next_time().unwrap() - REPEAT + END_TIMEOUT;
        let left = |before| ending.time_left(deadline.checked_sub(before).unwrap());
        for time in [END_TIMEOUT, LEAST_TIME * 2, LEAST_TIME] {
            assert_eq!(left(time), time);
        }
        assert_eq!(left(LEAST_TIME / 2), LEAST_TIME);
        assert_eq!(ending.time_left(deadline + END_TIMEOUT), LEAST_TIME);
    }

    /// Whoever waits for another VM has to know at once that there is none.
    #[test]
    fn a_power_off_is_told_once_unless_a_reset_came_first() {
        use ControlEnd::{PoweredOff, ResetRequested};
        for (requests, is_off) in [
            ([PoweredOff, PoweredOff], true),
            ([PoweredOff, ResetRequested], true),
            ([ResetRequested, PoweredOff], false),
            ([ResetRequested, ResetRequested], false),
        ] {
            let ending = Arc::new(Ending::new());
            let count = Arc::new(AtomicU32::new(0));
            let (for_hook, for_count) = (Arc::downgrade(&ending), Arc::clone(&count));
            ending.on_power_off(move || {
                // Everything is recorded already, and there is no lock.
                let ending = for_hook.upgrade().unwrap();
                assert!(ending.power_is_off() && ending.has_begun());
                for_count.fetch_add(1, Ordering::SeqCst);
            });
            assert!(!ending.power_is_off());
            for end in requests {
                ending.begin_for_guest(end);
            }
            assert_eq!(ending.power_is_off(), is_off, "{requests:?}");
            assert_eq!(count.load(Ordering::SeqCst), u32::from(is_off));
            // The control thread does not know it yet.
            assert_eq!(ending.control(), None);
        }
    }

    /// The guest can still ask for a reset until its vCPUs have ended, and this must not hide why the
    /// VM had to end.
    #[test]
    fn the_guest_cannot_hide_a_failure() {
        for failure in [
            ControlEnd::BarNotRemoved,
            ControlEnd::FirmwareWithoutVariables,
        ] {
            for guest in [ControlEnd::ResetRequested, ControlEnd::PoweredOff] {
                let ending = Ending::new();
                ending.set_control(failure);
                ending.begin_for_guest(guest);
                assert_eq!(ending.control(), Some(failure));
            }
        }
    }

    /// The guest asked, but the vCPUs were not told yet.
    #[test]
    fn the_time_limit_does_not_need_a_way_to_ask_the_vcpus() {
        let ending = Ending::new();
        ending.set_timeout_for_test(Duration::ZERO);
        ending.begin();
        assert!(ending.repeat(Instant::now() + REPEAT * 2));
    }
}
