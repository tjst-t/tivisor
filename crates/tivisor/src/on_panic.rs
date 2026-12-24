//! What has to be known about a panic at once, before the thread that panicked has dropped its
//! variables.
//!
//! The threads tell with [`set`] what that is. The panic hook of the program calls [`record`]
//! before anything that can take long, for example a backtrace.

use std::cell::Cell;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::thread;

type Record = Box<dyn FnOnce()>;

thread_local! {
    static RECORD: Cell<Option<Record>> = const { Cell::new(None) };
    /// How many calls of [`contain`] this thread is in.
    static CONTAINED: Cell<u32> = const { Cell::new(0) };
}

/// Lets the next panic of this thread call `f`, but not one that a device causes and that only
/// this device fails with. `f` must not wait for this thread, for example for a lock that it
/// can hold.
pub fn set(f: impl FnOnce() + 'static) {
    RECORD.set(Some(Box::new(f)));
}

/// This thread panics. Only the first call after [`set`] has an effect.
pub fn record() {
    // The variables are gone if the thread has nearly ended.
    if CONTAINED.try_with(Cell::get) == Ok(0)
        && let Ok(Some(f)) = RECORD.try_with(Cell::take)
    {
        f();
    }
}

/// Calls `f` and returns `None` if it panics. The caller then handles that.
pub(crate) fn contain<T>(f: impl FnOnce() -> T) -> Option<T> {
    CONTAINED.set(CONTAINED.get() + 1);
    let result = catch_unwind(AssertUnwindSafe(f));
    CONTAINED.set(CONTAINED.get() - 1);
    result.ok()
}

/// For destructors: if the thread panics, does what the hook has to do in case the program has
/// another one.
pub(crate) fn record_if_panicking() {
    if thread::panicking() {
        record();
    }
}

#[cfg(test)]
mod tests {
    use std::rc::Rc;

    use super::*;

    #[test]
    fn a_panic_is_recorded_once_unless_it_is_contained() {
        let count = Rc::new(Cell::new(0));
        let for_record = Rc::clone(&count);
        set(move || for_record.set(for_record.get() + 1));
        // The hook would call `record` where these panic.
        let nested = contain(|| {
            assert_eq!(contain(|| panic!("expected")), None::<()>);
            record();
        });
        assert_eq!((nested, count.get()), (Some(()), 0));
        record();
        record();
        assert_eq!(count.get(), 1);
    }
}
