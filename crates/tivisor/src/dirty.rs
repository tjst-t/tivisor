//! Record of the pages of guest RAM that the VMM itself changed (S-M6, S-Q8, D-34).
//!
//! KVM records what vCPUs write. This is the other part: everything that devices in
//! this process write, including what the kernel writes for them.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering, fence};
use std::sync::{Mutex, OnceLock, PoisonError};

use crate::range_map::AddressRange;

/// Size of the pages that are recorded.
const PAGE: u64 = 4096;

/// Changed pages of one range of RAM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ChangedPages {
    /// The range of RAM.
    pub(crate) range: AddressRange,
    /// Bit `n % 64` of element `n / 64` is page `n` of the range. This is the
    /// layout that KVM uses for its own record.
    pub(crate) bitmap: Vec<u64>,
}

impl ChangedPages {
    /// Guest physical addresses of the changed pages.
    #[cfg(test)]
    pub(crate) fn addresses(&self) -> impl Iterator<Item = u64> {
        let start = self.range.start();
        (0u64..).zip(&self.bitmap).flat_map(move |(word, &bits)| {
            let set = (0..64).filter(move |bit| bits >> bit & 1 != 0);
            set.map(move |bit| start + (word * 64 + bit) * PAGE)
        })
    }
}

/// One bitmap for each range of RAM, kept only while someone needs it.
///
/// It has one user at a time, which calls [`WriteRecord::enable`],
/// [`WriteRecord::take`] and [`WriteRecord::disable`]. A second one would take pages
/// away from the first, or end its record.
#[derive(Debug)]
pub(crate) struct WriteRecord {
    ranges: Vec<AddressRange>,
    enabled: AtomicBool,
    /// Held while the record is enabled or disabled.
    switch: Mutex<()>,
    /// Allocated when the record is first enabled.
    bitmaps: OnceLock<Vec<Box<[AtomicU64]>>>,
}

impl WriteRecord {
    pub(crate) fn new(ranges: Vec<AddressRange>) -> Self {
        Self {
            ranges,
            enabled: AtomicBool::new(false),
            switch: Mutex::new(()),
            bitmaps: OnceLock::new(),
        }
    }

    /// Starts to record. A page copied after this returns either contains a write or
    /// the write is recorded.
    ///
    /// Starting twice loses nothing, not even at the same time.
    pub(crate) fn enable(&self) {
        // Without the lock, a second call could clear the bitmaps after the first one
        // has returned.
        let _switch = self.switch.lock().unwrap_or_else(PoisonError::into_inner);
        let bitmaps = self.bitmaps.get_or_init(|| {
            let words = |range: &AddressRange| range.len().div_ceil(PAGE).div_ceil(64);
            let bitmap = |range| (0..words(range)).map(|_| AtomicU64::new(0)).collect();
            self.ranges.iter().map(bitmap).collect()
        });
        if !self.enabled.load(Ordering::Relaxed) {
            // What is left from the previous use.
            for word in bitmaps.iter().flatten() {
                word.store(0, Ordering::Relaxed);
            }
        }
        // Release makes the bitmaps visible to `record`.
        self.enabled.store(true, Ordering::Release);
        // Pairs with the fence in `record`. A writer that still sees `false` has
        // written its data before this point.
        fence(Ordering::SeqCst);
    }

    /// Stops to record.
    pub(crate) fn disable(&self) {
        let _switch = self.switch.lock().unwrap_or_else(PoisonError::into_inner);
        self.enabled.store(false, Ordering::Relaxed);
    }

    /// Records `len` bytes at `offset` of the range with index `range`. Called after
    /// the bytes were written.
    pub(crate) fn record(&self, range: usize, offset: u64, len: u64) {
        // The write must be visible before the decision whether to record it.
        // Otherwise a copy that starts in between misses the write (S-Q8).
        fence(Ordering::SeqCst);
        if len == 0 || !self.enabled.load(Ordering::Acquire) {
            return;
        }
        let Some(bitmap) = self.bitmaps.get().and_then(|b| b.get(range)) else {
            return;
        };
        let mut page = offset / PAGE;
        let last = (offset + (len - 1)) / PAGE;
        while page <= last {
            let word = page / 64;
            let last_in_word = last.min(word * 64 + 63);
            let mask = (u64::MAX << (page % 64)) & (u64::MAX >> (63 - last_in_word % 64));
            if let Some(word) = bitmap.get(word as usize) {
                // Release: whoever takes the bit also sees the data.
                word.fetch_or(mask, Ordering::Release);
            }
            page = last_in_word + 1;
        }
    }

    /// Returns the pages changed since the last call, and forgets them. The pages must
    /// be read after this, not before.
    pub(crate) fn take(&self) -> Vec<ChangedPages> {
        let bitmaps = self.bitmaps.get().into_iter().flatten();
        let ranges = self.ranges.iter().zip(bitmaps);
        ranges
            .map(|(&range, bitmap)| {
                let words = bitmap.iter();
                let bitmap = words.map(|w| w.swap(0, Ordering::AcqRel)).collect();
                ChangedPages { range, bitmap }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(ranges: &[(u64, u64)]) -> WriteRecord {
        let range = |&(start, pages)| AddressRange::new(start, pages * PAGE).unwrap();
        WriteRecord::new(ranges.iter().map(range).collect())
    }

    fn taken(record: &WriteRecord) -> Vec<u64> {
        let changed = record.take();
        changed.iter().flat_map(ChangedPages::addresses).collect()
    }

    #[test]
    fn whole_pages_are_recorded() {
        let record = record(&[(0, 200), (0x100_0000, 3)]);
        record.enable();
        for (offset, len, pages) in [
            (0, 1, 0..1),
            (PAGE - 1, 1, 0..1),
            (PAGE - 1, 2, 0..2),
            (63 * PAGE, PAGE, 63..64),
            (63 * PAGE, PAGE + 1, 63..65),
            (5 * PAGE + 7, 150 * PAGE, 5..156),
            (199 * PAGE, PAGE, 199..200),
            (0, 200 * PAGE, 0..200),
        ] {
            record.record(0, offset, len);
            let expected: Vec<_> = pages.map(|page: u64| page * PAGE).collect();
            assert_eq!(taken(&record), expected, "{offset:#x} {len:#x}");
        }
        record.record(1, 2 * PAGE, 1);
        assert_eq!(taken(&record), [0x100_2000]);
        record.record(1, 0, 0);
        assert_eq!(taken(&record), []);
    }

    #[test]
    fn nothing_is_kept_while_disabled() {
        let record = record(&[(0, 4)]);
        record.record(0, 0, 1);
        assert_eq!(taken(&record), []);

        record.enable();
        record.record(0, PAGE, 1);
        record.enable();
        assert_eq!(taken(&record), [PAGE], "the second start lost a page");

        record.record(0, PAGE, 1);
        record.disable();
        record.record(0, 0, 1);
        record.enable();
        assert_eq!(taken(&record), [], "pages of the previous use are left");
    }

    /// Two threads start at the same time. A write after the first start must stay.
    #[test]
    fn simultaneous_starts_lose_nothing() {
        let record = record(&[(0, 1 << 14)]);
        for _ in 0..if cfg!(miri) { 5 } else { 2000 } {
            let barrier = std::sync::Barrier::new(2);
            std::thread::scope(|scope| {
                for page in [0, 1 << 13] {
                    let (record, barrier) = (&record, &barrier);
                    scope.spawn(move || {
                        barrier.wait();
                        record.enable();
                        record.record(0, page * PAGE, 1);
                    });
                }
            });
            assert_eq!(taken(&record), [0, PAGE << 13]);
            record.disable();
        }
    }
}
