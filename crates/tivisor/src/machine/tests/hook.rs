//! Lets a test act at a point that would otherwise need luck.

use std::cell::RefCell;

/// A moment when the machine has no lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::machine) enum Point {
    /// A VM that starts from now on must not run before the pause ends.
    PauseWanted,
    /// All vCPUs are paused, but the pause does not know yet whether that is still true.
    Paused,
    /// It is decided that the machine ends, and the RAM still exists.
    Over,
    /// Somebody has read the state of the VM, and next asks its devices why it cannot be saved.
    StateRead,
}

type Act = Box<dyn FnOnce()>;

thread_local! {
    static HOOK: RefCell<Option<(Point, Act)>> = const { RefCell::new(None) };
}

/// The next time that this thread reaches the point, it calls `act`.
pub(super) fn set(point: Point, act: impl FnOnce() + 'static) {
    HOOK.set(Some((point, Box::new(act))));
}

pub(in crate::machine) fn reach(point: Point) {
    let act = HOOK.with_borrow_mut(|hook| hook.take_if(|(p, _)| *p == point));
    if let Some((_, act)) = act {
        act();
    }
}
