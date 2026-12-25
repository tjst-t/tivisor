//! The JSON of the management API: 2.2 and 12.3 of `docs/spec/02-management-api/02-vmm-socket.md`.
//!
//! The module is private in the library, so these tests compile it a second time. They are not
//! next to it because they replace the allocator of the process, to know how much it uses.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

#[path = "json/broken.rs"]
mod broken;
#[path = "../src/json/mod.rs"]
mod json;
#[path = "json/reading.rs"]
mod reading;
#[path = "json/tree.rs"]
mod tree;
#[path = "json/writing.rs"]
mod writing;

/// Counts what each thread has allocated, because other tests run at the same time.
struct Counter;

#[global_allocator]
static COUNTER: Counter = Counter;

thread_local! {
    /// The bytes that this thread uses now. Negative if it freed what another one allocated.
    static USED: Cell<isize> = const { Cell::new(0) };
    static MOST_USED: Cell<isize> = const { Cell::new(0) };
}

fn count(more: usize, less: usize) {
    // Before the old memory is freed, both can exist.
    let most = USED.get() + more as isize;
    MOST_USED.set(MOST_USED.get().max(most));
    USED.set(most - less as isize);
}

// SAFETY: this passes everything on to the allocator of the system. Counting does not allocate,
// because the variables of the thread are constant at first and need no destructor.
unsafe impl GlobalAlloc for Counter {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count(layout.size(), 0);
        // SAFETY: the caller guarantees the same.
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        count(layout.size(), 0);
        // SAFETY: the caller guarantees the same.
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn realloc(&self, old: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        count(size, layout.size());
        // SAFETY: the caller guarantees the same.
        unsafe { System.realloc(old, layout, size) }
    }
    unsafe fn dealloc(&self, old: *mut u8, layout: Layout) {
        count(0, layout.size());
        // SAFETY: the caller guarantees the same.
        unsafe { System.dealloc(old, layout) }
    }
}

/// Also returns how many more bytes were allocated at any time than before.
fn measure_memory<T>(run: impl FnOnce() -> T) -> (T, usize) {
    let before = USED.get();
    MOST_USED.set(before);
    let result = run();
    (result, (MOST_USED.get() - before) as usize)
}

#[test]
fn memory_is_measured() {
    let (vector, most) = measure_memory(|| {
        drop(std::hint::black_box(vec![0_u8; 5000]));
        std::hint::black_box(vec![0_u8; 3000])
    });
    assert_eq!((vector.len(), most), (3000, 5000));
}
