//! Finds out whether a restored VM gets the disk content that it was saved with (S-J9, D-46).
//!
//! The saved state has checksums of a few hundred blocks. Reading the whole disk would take too
//! long, so the blocks are those that change first if anybody continues with the disk: file systems
//! write next to where they wrote last, or to the same places again. For that, a disk remembers its
//! last writes.
//!
//! This finds mistakes. It is no protection against somebody who changes a disk on purpose, and a
//! change of other blocks stays unknown.

use std::collections::BTreeSet;
use std::io;
use std::time::Instant;

use super::pool::Buffer;
use crate::pci_state::RecordedContent;
use crate::saved::format::{crc32, record};

/// Unit of everything here, in bytes. The last block of a disk can be shorter.
pub(super) const BLOCK: u64 = 4096;

/// How many of the last writes are remembered. Two with the same last block count once.
const RECENT: usize = 128;
/// For how many of them the next block counts too, because a log continues there.
const WITH_NEXT: usize = 32;
/// How many of the writes are remembered that were the last before a flush. A log ends there.
const FLUSHED: usize = 8;
/// Blocks at the beginning of the disk. They have the partition table, and without one the first
/// superblock, also that of btrfs at 64 KiB.
const FIRST: u64 = 18;
/// Blocks at equal distances. Without writes, only these and the first ones are there.
const SPREAD: u64 = 32;

/// Most blocks that are compared: at most three for a remembered write, and the last of the disk.
const MAX_BLOCKS: usize =
    3 * (FLUSHED + WITH_NEXT) + 2 * (RECENT - WITH_NEXT) + (FIRST + SPREAD) as usize + 1;

/// The blocks of one write.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WrittenBlocks {
    /// The number of the first block.
    pub first: u64,
    /// The number of the last block.
    pub last: u64,
}

record!(WrittenBlocks {
    first: u64,
    last: u64
});

impl WrittenBlocks {
    /// All blocks that have a part of a range in bytes. `None` if it is empty.
    fn of(position: u64, len: u64) -> Option<Self> {
        let last = position.checked_add(len.checked_sub(1)?)?;
        Some(Self {
            first: position / BLOCK,
            last: last / BLOCK,
        })
    }

    /// The blocks that are completely in a range. `None` if there are none.
    fn within(position: u64, len: u64) -> Option<Self> {
        let first = position.div_ceil(BLOCK);
        let end = position.checked_add(len)? / BLOCK;
        (first < end).then(|| Self {
            first,
            last: end - 1,
        })
    }

    fn contains(&self, block: u64) -> bool {
        (self.first..=self.last).contains(&block)
    }
}

/// A block and its checksum.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordedBlock {
    /// The number of the block.
    pub block: u64,
    /// The CRC-32 of what it had.
    pub checksum: u32,
}

record!(RecordedBlock {
    block: u64,
    checksum: u32
});

/// What a saved VM knows about the content of a disk.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DiskContent {
    /// The last writes, beginning with the newest. The restored VM continues with this list.
    pub recent: Vec<WrittenBlocks>,
    /// The last writes before each of the last flushes, beginning with the newest.
    pub flushed: Vec<WrittenBlocks>,
    /// How many blocks were to be recorded. If it is more than there are in [`Self::blocks`], the
    /// disk was too slow or could not be read.
    pub chosen: u32,
    /// The blocks that are compared.
    pub blocks: Vec<RecordedBlock>,
}

record!(DiskContent {
    recent: Vec<WrittenBlocks> [RECENT],
    flushed: Vec<WrittenBlocks> [FLUSHED],
    chosen: u32,
    blocks: Vec<RecordedBlock> [MAX_BLOCKS],
} check DiskContent::check);

fn all_different(blocks: impl Iterator<Item = u64>) -> bool {
    let mut seen = BTreeSet::new();
    blocks.into_iter().all(|block| seen.insert(block))
}

impl DiskContent {
    /// What does not depend on the size of the disk.
    fn check(&self) -> Result<(), &'static str> {
        let Self {
            recent,
            flushed,
            chosen,
            blocks,
        } = self;
        for list in [recent, flushed] {
            if list.iter().any(|w| w.first > w.last) || !all_different(list.iter().map(|w| w.last))
            {
                return Err("the remembered writes to a disk");
            }
        }
        if !all_different(blocks.iter().map(|b| b.block)) {
            return Err("the recorded blocks of a disk");
        }
        if !(blocks.len()..=MAX_BLOCKS).contains(&(*chosen as usize)) {
            return Err("the number of the recorded blocks of a disk");
        }
        Ok(())
    }

    /// How much of it there is.
    pub fn recorded(&self) -> RecordedContent {
        RecordedContent {
            recorded: self.blocks.len(),
            chosen: self.chosen as usize,
        }
    }

    /// Whether a disk with so many bytes has all of the blocks.
    pub(super) fn fits(&self, size: u64) -> bool {
        let exists = |block| block < size.div_ceil(BLOCK);
        let mut writes = self.recent.iter().chain(&self.flushed);
        writes.all(|w| exists(w.last)) && self.blocks.iter().all(|b| exists(b.block))
    }
}

/// The newest writes first, each last block only once.
#[derive(Debug)]
struct Newest<const N: usize> {
    list: [WrittenBlocks; N],
    len: usize,
}

impl<const N: usize> Default for Newest<N> {
    fn default() -> Self {
        Self {
            list: [WrittenBlocks::default(); N],
            len: 0,
        }
    }
}

impl<const N: usize> Newest<N> {
    fn get(&self) -> &[WrittenBlocks] {
        &self.list[..self.len]
    }

    fn add(&mut self, new: WrittenBlocks) {
        let old = self.get().iter().position(|w| w.last == new.last);
        let place = old.unwrap_or_else(|| {
            self.len = (self.len + 1).min(N);
            self.len - 1
        });
        self.list.copy_within(..place, 1);
        self.list[0] = new;
    }

    fn retain(&mut self, keep: impl Fn(&WrittenBlocks) -> bool) {
        let mut len = 0;
        for i in 0..self.len {
            if keep(&self.list[i]) {
                self.list[len] = self.list[i];
                len += 1;
            }
        }
        self.len = len;
    }

    fn restored(saved: &[WrittenBlocks]) -> Self {
        let mut newest = Self::default();
        saved.iter().rev().for_each(|w| newest.add(*w));
        newest
    }
}

/// The result of [`Reading::record`].
#[derive(Debug)]
struct Recorded {
    /// The disk is as it was if these are still the same.
    changes: u64,
    size: u64,
    chosen: usize,
    blocks: Vec<RecordedBlock>,
}

/// What a disk remembers of its writes. It stays the same when the VM is reset.
#[derive(Debug, Default)]
pub(super) struct Writes {
    recent: Newest<RECENT>,
    flushed: Newest<FLUSHED>,
    /// Counts everything that can change the content.
    changes: u64,
    recorded: Option<Recorded>,
}

/// A request to record some blocks of a disk that nobody uses now.
#[derive(Debug)]
pub(super) struct Reading {
    changes: u64,
    size: u64,
    /// The most important first.
    blocks: Vec<u64>,
}

impl Writes {
    /// Call this before the host gets a write. If it came later, it could remember a block that was
    /// discarded in the meantime ([`Self::discarded`]).
    ///
    /// `whole` leaves out blocks of which only a part is written. It is for disks where the rest can
    /// read as anything ([`Self::choose`]).
    pub(super) fn add(&mut self, position: u64, len: u64, whole: bool) {
        if len == 0 {
            return;
        }
        self.changes += 1;
        let blocks = if whole {
            WrittenBlocks::within(position, len)
        } else {
            WrittenBlocks::of(position, len)
        };
        if let Some(blocks) = blocks {
            self.recent.add(blocks);
        }
    }

    /// Forgets writes whose blocks the host has discarded, because these can read as anything, even
    /// each time as something else. Call this after the host has done it. It is also for blocks that
    /// can still be discarded, because a write to them has failed.
    ///
    /// This also forgets a write that ends just before these blocks, although its own blocks are still
    /// certain. That is rare, and only makes it a little less likely that another disk is found. It
    /// never refuses the right one.
    pub(super) fn discarded(&mut self, position: u64, len: u64) {
        if let Some(blocks) = WrittenBlocks::of(position, len) {
            self.changes += 1;
            let keep = |w: &WrittenBlocks| {
                let compared = [w.first, w.last, w.last.saturating_add(1)];
                !compared.iter().any(|&block| blocks.contains(block))
            };
            self.recent.retain(keep);
            self.flushed.retain(keep);
        }
    }

    /// The host gets a flush.
    pub(super) fn flushes(&mut self) {
        if let Some(newest) = self.recent.get().first() {
            self.flushed.add(*newest);
        }
    }

    /// Chooses the blocks of a disk with so many bytes. `discards` tells whether blocks of it can
    /// read as anything, because the guest has discarded them at any time. Then these are only blocks
    /// that it has written since.
    pub(super) fn choose(&self, size: u64, discards: bool) -> Reading {
        let count = size.div_ceil(BLOCK);
        let with_next = |w: &WrittenBlocks| {
            let next = if discards {
                w.last
            } else {
                w.last.saturating_add(1)
            };
            [w.first, w.last, next]
        };
        let fixed = (0..FIRST)
            .chain((0..SPREAD).map(|i| size / SPREAD * i / BLOCK))
            .chain([count - 1])
            .filter(|_| !discards);
        let recent = self.recent.get();
        let (newest, older) = recent.split_at(recent.len().min(WITH_NEXT));
        let all = (self.flushed.get().iter().flat_map(with_next))
            .chain(newest.iter().flat_map(with_next))
            .chain(fixed)
            .chain(older.iter().flat_map(|w| [w.first, w.last]));
        let mut seen = BTreeSet::new();
        Reading {
            changes: self.changes,
            size,
            blocks: all.filter(|&b| b < count && seen.insert(b)).collect(),
        }
    }

    /// The result is not valid any more as soon as the disk changes.
    pub(super) fn set_recorded(&mut self, reading: &Reading, blocks: Vec<RecordedBlock>) {
        self.recorded = Some(Recorded {
            changes: reading.changes,
            size: reading.size,
            chosen: reading.blocks.len(),
            blocks,
        });
    }

    /// The state for a disk with so many bytes. If nothing was recorded since the last change, no
    /// block is compared later. `discards` is as for [`Self::choose`].
    pub(super) fn state(&self, size: u64, discards: bool) -> DiskContent {
        let recorded = self.recorded.as_ref();
        let recorded = recorded.filter(|r| r.changes == self.changes);
        let (chosen, blocks) = match recorded {
            Some(recorded) => {
                // After a change of the size, a short block at the end can have another length.
                let same = recorded.size.min(size);
                let is_same =
                    |b: &&RecordedBlock| recorded.size == size || (b.block + 1) * BLOCK <= same;
                let blocks: Vec<_> = recorded.blocks.iter().filter(is_same).copied().collect();
                let gone = recorded.blocks.len() - blocks.len();
                (recorded.chosen - gone, blocks)
            }
            None => (self.choose(size, discards).blocks.len(), Vec::new()),
        };
        DiskContent {
            recent: self.recent.get().to_vec(),
            flushed: self.flushed.get().to_vec(),
            // At most `MAX_BLOCKS`.
            chosen: chosen as u32,
            blocks,
        }
    }

    /// Continues with a state that was checked. The disk was compared with it.
    pub(super) fn restore(&mut self, state: DiskContent, size: u64) {
        let DiskContent {
            recent,
            flushed,
            chosen,
            blocks,
        } = state;
        self.changes += 1;
        self.recent = Newest::restored(&recent);
        self.flushed = Newest::restored(&flushed);
        self.recorded = Some(Recorded {
            changes: self.changes,
            size,
            chosen: chosen as usize,
            blocks,
        });
    }
}

/// Reads whole blocks at this position.
type Read<'a> = dyn FnMut(u64, &mut [u8]) -> io::Result<()> + 'a;

/// Calls `each` with the index of each block and its checksum, or why it cannot be read, until
/// `goes_on` returns false or `each` fails. Neighbors are read together.
fn checksums(
    size: u64,
    blocks: &[u64],
    buffer: &mut [u8],
    read: &mut Read<'_>,
    mut goes_on: impl FnMut() -> bool,
    mut each: impl FnMut(usize, io::Result<u32>) -> io::Result<()>,
) -> io::Result<()> {
    let most = buffer.len() / BLOCK as usize;
    let mut index = 0;
    for run in blocks.chunk_by(|a, b| a + 1 == *b) {
        for run in run.chunks(most) {
            if !goes_on() {
                return Ok(());
            }
            let position = run[0] * BLOCK;
            let len = (run.len() as u64 * BLOCK).min(size - position) as usize;
            let data = &mut buffer[..len];
            match read(position, data) {
                Ok(()) => {
                    for data in data.chunks(BLOCK as usize) {
                        each(index, Ok(crc32(data)))?;
                        index += 1;
                    }
                }
                // Perhaps only one of them is bad.
                Err(_) if run.len() > 1 => {
                    for block in run {
                        if !goes_on() {
                            return Ok(());
                        }
                        let position = block * BLOCK;
                        let len = BLOCK.min(size - position) as usize;
                        let data = &mut buffer[..len];
                        each(index, read(position, data).map(|()| crc32(data)))?;
                        index += 1;
                    }
                }
                Err(e) => {
                    each(index, Err(e))?;
                    index += 1;
                }
            }
        }
    }
    Ok(())
}

impl Reading {
    /// Reads the blocks until `end`, but always the first one, unless this is canceled. Leaves out
    /// those that cannot be read.
    pub(super) fn record(
        &self,
        buffer: &mut Buffer,
        end: Instant,
        is_canceled: &dyn Fn() -> bool,
        read: &mut Read<'_>,
    ) -> Vec<RecordedBlock> {
        let mut recorded = Vec::with_capacity(self.blocks.len());
        // Without memory, nothing is recorded. The caller tells how many there are.
        let Ok(buffer) = buffer.get() else {
            return recorded;
        };
        let mut is_first = true;
        let goes_on = || !is_canceled() && (std::mem::take(&mut is_first) || Instant::now() < end);
        let each = |index: usize, checksum: io::Result<u32>| {
            if let Ok(checksum) = checksum {
                let block = self.blocks[index];
                recorded.push(RecordedBlock { block, checksum });
            }
            Ok(())
        };
        let done = checksums(self.size, &self.blocks, buffer, read, goes_on, each);
        done.expect("`each` does not fail");
        recorded
    }
}

/// How many blocks of the disk are not as they were at the save. The state must fit to the size.
pub(super) fn count_different(
    state: &DiskContent,
    size: u64,
    buffer: &mut Buffer,
    read: &mut Read<'_>,
) -> io::Result<usize> {
    let blocks: Vec<_> = state.blocks.iter().map(|b| b.block).collect();
    let mut different = 0;
    let each = |index: usize, checksum: io::Result<u32>| {
        different += usize::from(checksum? != state.blocks[index].checksum);
        Ok(())
    };
    checksums(size, &blocks, buffer.get()?, read, || true, each)?;
    Ok(different)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtqueue::Random;

    const SIZE: u64 = 1 << 30;

    fn chosen(writes: &Writes) -> Vec<u64> {
        writes.choose(SIZE, false).blocks
    }

    fn block(n: u64) -> (u64, u64) {
        (n * BLOCK, BLOCK)
    }

    fn write(writes: &mut Writes, n: u64) {
        let (position, len) = block(n);
        writes.add(position, len, false);
    }

    /// The time that every write of the guest needs for this, for D-46. It needs a release build.
    #[test]
    #[ignore = "only measures"]
    fn time_to_remember_a_write() {
        const COUNT: u32 = 10_000_000;
        let mut writes = Writes::default();
        let mut random = Random(1);
        let start = Instant::now();
        for _ in 0..COUNT {
            write(&mut writes, random.within(0..SIZE / BLOCK));
        }
        let time = start.elapsed();
        assert_eq!(std::hint::black_box(&writes).recent.len, RECENT);
        println!("{:?} for each write", time / COUNT);
    }

    #[test]
    fn a_disk_without_writes_has_its_beginning_its_end_and_some_blocks_between() {
        let blocks = chosen(&Writes::default());
        assert_eq!(blocks[..18], (0..18).collect::<Vec<_>>());
        assert_eq!(blocks.len(), 18 + 31 + 1);
        assert_eq!(blocks[18..21], [8192, 2 * 8192, 3 * 8192]);
        assert_eq!(blocks.last(), Some(&(SIZE / BLOCK - 1)));
        // All of them can have been discarded before.
        assert_eq!(Writes::default().choose(SIZE, true).blocks, []);
    }

    /// If the time is not enough, the first ones matter most.
    #[test]
    fn the_blocks_near_the_last_writes_come_first() {
        let mut writes = Writes::default();
        for n in 0..200 {
            write(&mut writes, 100_000 + 10 * n);
            if n % 20 == 0 {
                writes.flushes();
            }
        }
        let at = |n: u64| 100_000 + 10 * n;
        let blocks = chosen(&writes);
        // The last write before each of the last 8 flushes, and the block after it.
        let flushed: Vec<_> = (2..10).rev().map(|n| at(n * 20)).collect();
        let expected: Vec<_> = flushed.iter().flat_map(|b| [*b, b + 1]).collect();
        assert_eq!(blocks[..16], expected);
        assert_eq!(blocks[16..18], [at(199), at(199) + 1]);
        // One of the 32 newest is a flushed one already.
        let newest: Vec<_> = (168..200).filter(|n| n % 20 != 0).collect();
        assert_eq!(blocks[16..].iter().take_while(|b| **b != 0).count(), 62);
        assert!(
            newest
                .iter()
                .all(|&n| blocks[16..78].contains(&(at(n) + 1)))
        );
        // The older ones come last, without the next block.
        let older: Vec<_> = (72..168).rev().filter(|n| n % 20 != 0).map(at).collect();
        assert_eq!(blocks[blocks.len() - older.len()..], older);
        assert!(!blocks.contains(&at(71)));
    }

    #[test]
    fn a_block_that_is_written_again_and_again_is_remembered_once() {
        let mut writes = Writes::default();
        write(&mut writes, 7000);
        for _ in 0..1000 {
            write(&mut writes, 5000);
            write(&mut writes, 6000);
        }
        let recent = writes.recent.get().iter().map(|w| w.first);
        assert_eq!(recent.collect::<Vec<_>>(), [6000, 5000, 7000]);
    }

    /// Whatever a write changes at its ends is compared, also for sectors in the middle of a block.
    #[test]
    fn every_block_with_a_part_of_a_write_counts() {
        let cases: [(u64, u64, &[u64]); 6] = [
            (5000 * BLOCK + 512, 512, &[5000]),
            (5000 * BLOCK + 3584, 1024, &[5000, 5001]),
            (5000 * BLOCK - 512, 1024, &[4999, 5000]),
            (5000 * BLOCK, 3 * BLOCK, &[5000, 5002]),
            (5000 * BLOCK + 512, BLOCK, &[5000, 5001]),
            (SIZE - 512, 512, &[SIZE / BLOCK - 1]),
        ];
        for (position, len, expected) in cases {
            let mut writes = Writes::default();
            writes.add(position, len, false);
            let blocks = chosen(&writes);
            assert!(expected.iter().all(|b| blocks.contains(b)), "{blocks:?}");
            assert_eq!(blocks[..expected.len()], *expected);
            assert!(blocks.iter().all(|b| *b < SIZE / BLOCK));
        }
        let mut writes = Writes::default();
        writes.add(5000 * BLOCK, 0, false);
        assert_eq!(writes.recent.get(), []);
    }

    /// What was discarded can read as anything, so it must not be compared.
    #[test]
    fn a_discard_removes_the_blocks_that_would_be_compared() {
        let cases = [
            (block(5000), false),
            // The next block would be compared too.
            (block(5003), false),
            (block(5002), false),
            (block(5001), true),
            (block(4999), true),
            (block(5004), true),
            ((5002 * BLOCK + 3584, 512), false),
            ((0, SIZE), false),
        ];
        for ((position, len), stays) in cases {
            let mut writes = Writes::default();
            writes.add(5000 * BLOCK, 3 * BLOCK, false);
            writes.flushes();
            writes.discarded(position, len);
            for list in [writes.recent.get(), writes.flushed.get()] {
                assert_eq!(!list.is_empty(), stays, "{position} {len}");
            }
        }
    }

    /// Blocks can read as anything if the guest has discarded them before, so only those count that
    /// it has written completely since then.
    #[test]
    fn a_disk_with_discards_has_only_whole_writes() {
        let cases: [(u64, u64, &[u64]); 5] = [
            (5000 * BLOCK, 3 * BLOCK, &[5000, 5002]),
            (5000 * BLOCK, BLOCK, &[5000]),
            (5000 * BLOCK + 512, BLOCK, &[]),
            (5000 * BLOCK - 512, 2 * BLOCK, &[5000]),
            (5000 * BLOCK + 512, 512, &[]),
        ];
        for (position, len, expected) in cases {
            let mut writes = Writes::default();
            writes.add(position, len, true);
            writes.flushes();
            assert_eq!(
                writes.choose(SIZE, true).blocks,
                expected,
                "{position} {len}"
            );
        }
    }

    /// The size can change while the VM stays paused after a save, and the next save does not read
    /// the disk again.
    #[test]
    fn a_larger_disk_keeps_what_was_recorded() {
        let record = |size: u64| {
            let mut writes = Writes::default();
            let reading = writes.choose(size, false);
            let blocks = reading.blocks.iter();
            let blocks = blocks.map(|&block| RecordedBlock { block, checksum: 7 });
            writes.set_recorded(&reading, blocks.collect());
            writes
        };
        let before = record(SIZE).state(SIZE, false);
        assert_eq!(record(SIZE).state(2 * SIZE, false), before);
        // The last block was short.
        let size = SIZE + 512;
        let before = record(size).state(size, false);
        let after = record(size).state(2 * SIZE, false);
        assert_eq!(after.blocks.len(), before.blocks.len() - 1);
        assert!(after.blocks.iter().all(|b| b.block != SIZE / BLOCK));
        assert!(after.recorded().is_complete());
    }

    #[test]
    fn a_state_must_not_have_anything_twice() {
        let write = |first, last| WrittenBlocks { first, last };
        let block = |block| RecordedBlock { block, checksum: 0 };
        let good = DiskContent {
            recent: vec![write(1, 2), write(1, 1)],
            flushed: vec![write(1, 2)],
            chosen: 2,
            blocks: vec![block(1), block(2)],
        };
        assert_eq!(good.check(), Ok(()));
        type Change = fn(&mut DiskContent);
        let changes: [Change; 5] = [
            |c| c.recent[1] = c.recent[0],
            |c| c.flushed.push(c.flushed[0]),
            |c| c.blocks[1].block = 1,
            |c| c.recent[0].first = 3,
            |c| c.chosen = 1,
        ];
        for change in changes {
            let mut bad = good.clone();
            change(&mut bad);
            assert!(bad.check().is_err(), "{bad:?}");
        }
    }

    /// All limits of the format are enough for every disk.
    #[test]
    fn every_state_fits_to_its_disk() {
        let random = &mut Random(259);
        for round in 0..300 {
            let size = match round % 3 {
                0 => random.within(1..100) * 512,
                1 => random.within(1..5000) * 512,
                _ => SIZE + random.within(0..10) * 512,
            };
            let mut writes = Writes::default();
            for _ in 0..random.within(0..400) {
                let position = random.within(0..size / 512);
                let most = (size / 512 - position).min(100);
                let len = random.within(0..most + 1) * 512;
                match random.within(0..10) {
                    0 => writes.discarded(position * 512, len),
                    1 | 2 => writes.flushes(),
                    _ => writes.add(position * 512, len, false),
                }
            }
            let reading = writes.choose(size, false);
            assert!(!reading.blocks.is_empty() && reading.blocks.len() <= MAX_BLOCKS);
            let content: Vec<_> = reading.blocks.iter().map(|b| *b as u32).collect();
            let blocks = reading.blocks.iter().zip(content);
            let blocks = blocks.map(|(&block, checksum)| RecordedBlock { block, checksum });
            writes.set_recorded(&reading, blocks.collect());
            let state = writes.state(size, false);
            assert_eq!(state.check(), Ok(()), "{size}");
            assert!(state.fits(size) && state.recorded().is_complete());
            // The next save of the restored VM has the same.
            let mut restored = Writes::default();
            restored.restore(state.clone(), size);
            assert_eq!(restored.state(size, false), state);
            assert_eq!(restored.choose(size, false).blocks, reading.blocks);
            // Not after a change.
            restored.add(0, 512, false);
            assert_eq!(restored.state(size, false).blocks, []);
        }
    }

    #[test]
    fn neighbors_are_read_together_and_errors_cost_only_their_block() {
        let size = 10 * BLOCK + 512;
        let blocks = [3, 4, 5, 9, 10, 1, 0];
        let mut reads = Vec::new();
        let mut read = |position: u64, data: &mut [u8]| {
            reads.push((position / BLOCK, data.len()));
            data.fill(1);
            match (position..position + data.len() as u64).contains(&(4 * BLOCK)) {
                true => Err(io::ErrorKind::Other.into()),
                false => Ok(()),
            }
        };
        let mut good = Vec::new();
        let each = |index: usize, checksum: io::Result<u32>| {
            if checksum.is_ok() {
                good.push(blocks[index]);
            }
            Ok(())
        };
        let mut buffer = vec![0; 1 << 20];
        checksums(size, &blocks, &mut buffer, &mut read, || true, each).unwrap();
        assert_eq!(good, [3, 5, 9, 10, 1, 0]);
        let expected = [
            (3, 3 * 4096),
            (3, 4096),
            (4, 4096),
            (5, 4096),
            (9, 4096 + 512),
            (1, 4096),
            (0, 4096),
        ];
        assert_eq!(reads, expected);
    }
}
