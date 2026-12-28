//! Address ranges and tables of ranges that never overlap (D-4).

use std::fmt;

/// A non-empty range of addresses whose end does not overflow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AddressRange {
    start: u64,
    len: u64,
}

impl AddressRange {
    /// Rejects an empty range and one whose end does not fit in 64 bits.
    pub fn new(start: u64, len: u64) -> Result<Self, RangeError> {
        if len == 0 || start.checked_add(len).is_none() {
            return Err(RangeError::Invalid { start, len });
        }
        Ok(Self { start, len })
    }

    /// A range known at compile time. An invalid one does not compile when this is
    /// used in a constant.
    pub(crate) const fn constant(start: u64, len: u64) -> Self {
        assert!(len > 0 && start.checked_add(len).is_some());
        Self { start, len }
    }

    /// First address.
    pub const fn start(self) -> u64 {
        self.start
    }

    /// Number of addresses. Never zero.
    #[expect(clippy::len_without_is_empty, reason = "a range is never empty")]
    pub const fn len(self) -> u64 {
        self.len
    }

    /// First address after the range.
    pub const fn end(self) -> u64 {
        self.start + self.len
    }

    /// Whether all `len` addresses from `start` are inside.
    pub(crate) fn contains(self, start: u64, len: u64) -> bool {
        start >= self.start && start.checked_add(len).is_some_and(|end| end <= self.end())
    }

    /// The addresses that are in both ranges.
    pub(crate) fn intersection(self, other: Self) -> Option<Self> {
        let start = self.start.max(other.start);
        let end = self.end().min(other.end());
        Self::new(start, end.checked_sub(start)?).ok()
    }

    pub(crate) fn overlaps(self, other: Self) -> bool {
        self.start < other.end() && other.start < self.end()
    }
}

impl fmt::Display for AddressRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:#x}-{:#x}", self.start, self.end() - 1)
    }
}

/// Why a range cannot be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangeError {
    /// The range is empty or its end overflows.
    Invalid {
        /// First address.
        start: u64,
        /// Requested length.
        len: u64,
    },
    /// The start or the length is not a multiple of the page size.
    Unaligned(AddressRange),
    /// The range ends after the last address that can exist.
    TooHigh(AddressRange),
    /// The range overlaps one that is already in use.
    Overlap {
        /// The rejected range.
        new: AddressRange,
        /// The range in use.
        existing: AddressRange,
    },
}

impl fmt::Display for RangeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid { start, len } => {
                write!(f, "{len:#x} bytes at {start:#x} are not a valid range")
            }
            Self::Unaligned(range) => write!(f, "{range} is not aligned to pages"),
            Self::TooHigh(range) => write!(f, "{range} is outside the address space"),
            Self::Overlap { new, existing } => write!(f, "{new} overlaps {existing}"),
        }
    }
}

impl std::error::Error for RangeError {}

/// Values assigned to ranges, sorted by address and free of overlaps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RangeMap<T>(Vec<(AddressRange, T)>);

impl<T> RangeMap<T> {
    pub(crate) const fn new() -> Self {
        Self(Vec::new())
    }

    pub(crate) fn insert(&mut self, range: AddressRange, value: T) -> Result<(), RangeError> {
        let index = self.0.partition_point(|(r, _)| r.start < range.start);
        let neighbors = &self.0[index.saturating_sub(1)..self.0.len().min(index + 1)];
        if let Some((existing, _)) = neighbors.iter().find(|(r, _)| r.overlaps(range)) {
            return Err(RangeError::Overlap {
                new: range,
                existing: *existing,
            });
        }
        self.0.insert(index, (range, value));
        Ok(())
    }

    /// The entry that contains all `len` addresses from `start`.
    pub(crate) fn find(&self, start: u64, len: u64) -> Option<(AddressRange, &T)> {
        let index = self.0.partition_point(|(r, _)| r.start <= start);
        let (range, value) = self.0.get(index.checked_sub(1)?)?;
        range.contains(start, len).then_some((*range, value))
    }

    /// Removes the entry that begins at `start`.
    pub(crate) fn remove(&mut self, start: u64) -> Option<(AddressRange, T)> {
        let index = self.0.iter().position(|(r, _)| r.start == start)?;
        Some(self.0.remove(index))
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (AddressRange, &T)> {
        self.0.iter().map(|(range, value)| (*range, value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn range(start: u64, len: u64) -> AddressRange {
        AddressRange::new(start, len).unwrap()
    }

    #[test]
    fn empty_and_overflowing_ranges_are_rejected() {
        for (start, len) in [
            (0, 0),
            (5, 0),
            (u64::MAX, 1),
            (1, u64::MAX),
            (1 << 63, 1 << 63),
        ] {
            let error = AddressRange::new(start, len).unwrap_err();
            assert_eq!(error, RangeError::Invalid { start, len });
        }
        assert_eq!(range(u64::MAX - 1, 1).end(), u64::MAX);
    }

    #[test]
    fn every_kind_of_overlap_is_rejected() {
        let mut map = RangeMap::new();
        map.insert(range(30, 10), 'b').unwrap();
        map.insert(range(10, 10), 'a').unwrap();
        // Same, inside, around, over the start, over the end, over both entries.
        for (start, len) in [
            (10, 10),
            (12, 2),
            (5, 20),
            (5, 6),
            (19, 1),
            (15, 20),
            (0, 99),
        ] {
            assert!(
                matches!(
                    map.insert(range(start, len), 'x'),
                    Err(RangeError::Overlap { .. })
                ),
                "{start} {len}"
            );
        }
        // Touching both neighbors is not an overlap.
        map.insert(range(20, 10), 'c').unwrap();
        let values: String = map.iter().map(|(_, v)| v).collect();
        assert_eq!(values, "acb");
    }

    #[test]
    fn find_needs_the_whole_access_in_one_entry() {
        let mut map = RangeMap::new();
        map.insert(range(10, 10), 'a').unwrap();
        map.insert(range(20, 10), 'b').unwrap();
        let find = |start, len| map.find(start, len).map(|(_, v)| *v);
        assert_eq!(find(10, 10), Some('a'));
        assert_eq!(find(29, 1), Some('b'));
        for (start, len) in [(9, 1), (9, 2), (19, 2), (29, 2), (30, 1), (15, u64::MAX)] {
            assert_eq!(find(start, len), None, "{start} {len}");
        }
    }
}
