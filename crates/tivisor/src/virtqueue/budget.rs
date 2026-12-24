//! Limit for the requests that a device has in progress, shared fairly by its queues.

use std::collections::VecDeque;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// Limit for all requests in progress of the queues that share it (S-Q6).
///
/// A request costs its data and the memory that the VMM needs for its buffers. The cost
/// per buffer matters when a guest splits its data into very small ones. A small, fixed
/// amount for each request is not counted, because the size of the queue limits it.
///
/// Queues that find no room wait in a line, and only the first one gets what becomes
/// free. A queue with small requests therefore cannot overtake a large one forever. The
/// queue leaves the line when it takes its request, stops, fails or is dropped.
///
/// # Which queues share a budget
///
/// The first queue in the line waits until enough requests of the others end. Queues
/// must therefore share a budget only if their requests end without help of the guest
/// or the network:
///
/// - The queues of a disk share one.
/// - The send queues of a NIC share one. The control queue has its own, so that commands
///   do not wait for frames.
/// - Each receive queue of a NIC has its own. Its buffers stay in progress until frames
///   arrive, which may be never. In a shared budget they would block sending and the
///   other receive queues. The limit must have room for the buffers of the longest
///   frame and one more request. The device takes no more buffers than it needs for
///   that frame. If there is no room before the frame fits, waiting does not help, and
///   the device drops the frame like one that does not fit the queue (S-N3).
pub(crate) struct DataBudget {
    limit: u64,
    state: Mutex<State>,
    wake: Box<dyn Fn() + Send + Sync>,
}

#[derive(Debug, Default)]
struct State {
    /// Cost of all requests in progress.
    used: u64,
    /// At most one entry for each queue, in the order of arrival.
    line: VecDeque<Waiting>,
}

/// A queue whose next request does not fit.
#[derive(Debug)]
struct Waiting {
    queue: u64,
    /// Cost of the request when it was last read. The guest can change the request.
    cost: u64,
}

impl DataBudget {
    /// Allows a total cost of `limit` bytes. A request that costs more is accepted when
    /// it is the only one, because it would wait forever otherwise. It gets there,
    /// because no other queue takes requests while it is the first in the line.
    ///
    /// `wake` is called when there is room for the first queue in the line. The device
    /// then processes all its queues that returned [`super::Taken::DataLimit`]. No call
    /// is lost, whichever threads the queues run on. It can come from any thread that
    /// ends a request or stops or drops a queue, with the locks of that thread held.
    /// It must therefore only send a signal, such as a write to an eventfd.
    pub(crate) fn new(limit: u64, wake: impl Fn() + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self {
            limit,
            state: Mutex::default(),
            wake: Box::new(wake),
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn has_room(&self, state: &State, cost: u64) -> bool {
        state.used == 0 || cost <= self.limit.saturating_sub(state.used)
    }

    /// Whether no request is in progress and no queue waits.
    #[cfg(test)]
    pub(super) fn is_unused(&self) -> bool {
        let state = self.lock();
        state.used == 0 && state.line.is_empty()
    }

    /// Ends a change that can make room for the first queue in the line, or make
    /// another queue the first one.
    fn wake_first(&self, state: MutexGuard<'_, State>) {
        let first = state.line.front();
        let wake = first.is_some_and(|first| self.has_room(&state, first.cost));
        drop(state);
        if wake {
            (self.wake)();
        }
    }
}

impl fmt::Debug for DataBudget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DataBudget")
            .field("limit", &self.limit)
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

/// The place of a queue in the line of its budget. It leaves the line when dropped.
#[derive(Debug)]
pub(super) struct Place {
    budget: Arc<DataBudget>,
    queue: u64,
    /// Whether the queue is in the line. Saves the lock in the usual case.
    waits: bool,
}

impl Place {
    /// `queue` identifies the queue.
    pub(super) fn new(budget: Arc<DataBudget>, queue: u64) -> Self {
        Self {
            budget,
            queue,
            waits: false,
        }
    }

    /// Whether the queue has to wait, as far as is known without reading its next
    /// request again.
    pub(super) fn must_wait(&self) -> bool {
        if !self.waits {
            return false;
        }
        let state = self.budget.lock();
        let first = state.line.front().filter(|w| w.queue == self.queue);
        !first.is_some_and(|first| self.budget.has_room(&state, first.cost))
    }

    /// Accepts a request, or returns `None` and puts the queue in the line. A queue that
    /// is there already keeps its place.
    pub(super) fn charge(&mut self, cost: u64) -> Option<Charge> {
        let mut state = self.budget.lock();
        let first = state.line.front();
        let turn = first.is_none_or(|first| first.queue == self.queue);
        if cost != 0 && !(turn && self.budget.has_room(&state, cost)) {
            let queue = self.queue;
            match state.line.iter_mut().find(|w| w.queue == queue) {
                Some(waiting) => waiting.cost = cost,
                None => state.line.push_back(Waiting { queue, cost }),
            }
            self.waits = true;
            return None;
        }
        // At most the limit or one request, so this cannot overflow.
        state.used += cost;
        if self.waits {
            state.line.retain(|w| w.queue != self.queue);
            self.waits = false;
            // There can be room for the next one too.
            self.budget.wake_first(state);
        }
        let budget = Arc::clone(&self.budget);
        Some(Charge { budget, cost })
    }

    /// Leaves the line, so that the queues behind can continue.
    pub(super) fn leave(&mut self) {
        if self.waits {
            let mut state = self.budget.lock();
            state.line.retain(|w| w.queue != self.queue);
            self.waits = false;
            self.budget.wake_first(state);
        }
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        self.leave();
    }
}

/// The share of a request in the budget.
#[derive(Debug)]
pub(super) struct Charge {
    budget: Arc<DataBudget>,
    cost: u64,
}

impl Drop for Charge {
    fn drop(&mut self) {
        if self.cost != 0 {
            let mut state = self.budget.lock();
            state.used -= self.cost;
            self.budget.wake_first(state);
        }
    }
}
