//! Frames for the guest (S-N3).
//!
//! The length of a frame is not known before it is read. If the guest has offered enough buffers
//! for the longest one, the frame goes directly into them. If it has offered fewer, the frame
//! goes to a buffer of the VMM first. Without any buffer, the frames stay in the tap, which
//! drops the newest ones when it is full.

use std::collections::VecDeque;
use std::io;

use super::header::{self, BUFFERS, HEADER_LEN, Header, LINK_HEADER, MAX_FRAME, Offloads};
use super::tap::{Tap, range};
use super::{BATCH, Counters, MAX_RANGES};
use crate::virtio::{Batch, Fault, Queue, Turn};
use crate::virtqueue::{Completion, Request, Taken, Written};

const HEADER: u64 = HEADER_LEN as u64;

/// How many frames from before the start are dropped at most. Usually the tap has fewer, but
/// new ones can arrive all the time.
const MAX_OLD_FRAMES: u32 = 4096;

/// How many reads in a row can fail before the device does. The next one follows at once, so with
/// more of them the thread would only be busy.
const MAX_ERRORS: u32 = 64;

/// What the frames may be like now.
#[derive(Debug, Clone, Copy)]
pub(super) struct Limits {
    pub(super) offloads: Offloads,
    pub(super) mtu: u16,
}

impl Limits {
    /// The longest frame that does not have to be divided.
    fn whole_frame(self) -> usize {
        usize::from(self.mtu) + LINK_HEADER
    }

    /// The longest frame with its header.
    fn longest(self) -> usize {
        HEADER_LEN
            + if self.offloads.has_large_frames() {
                MAX_FRAME
            } else {
                self.whole_frame()
            }
    }

    /// Checks a frame, whose length includes the header. Returns the header for the guest.
    fn check(self, header: &Header, len: usize) -> Option<Header> {
        let len = len.checked_sub(HEADER_LEN)?;
        let checked = header::check_received(header, len, self.offloads)?;
        (len <= self.whole_frame() || header::is_large(&checked)).then_some(checked)
    }
}

/// A buffer of the guest that the device has.
#[derive(Debug)]
struct Held {
    request: Request,
    /// The end of what the kernel has written, also for frames that were dropped then.
    written: u64,
}

/// What stopped the device from getting enough buffers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Supply {
    Enough,
    /// The guest can offer more.
    Empty,
    /// There cannot be more until the guest gets some of these back.
    Full,
    BatchLimit,
    Stopped,
}

/// The state of the receive queue.
pub(super) struct Receiver {
    /// A frame can use several buffers of the guest.
    mergeable: bool,
    held: VecDeque<Held>,
    /// The total length of `held`.
    held_len: u64,
    /// The memory of the VMM for one frame with its header.
    buffer: Box<[u8]>,
    /// The length of the frame in `buffer`, which is checked and waits for buffers of the guest.
    waiting: Option<usize>,
    /// How many frames from the time before the start may still be in the tap.
    old_frames: u32,
    /// How many reads have failed since the last one that did not.
    errors: u32,
}

impl Receiver {
    pub(super) fn new() -> Self {
        Self {
            mergeable: false,
            held: VecDeque::new(),
            held_len: 0,
            // One byte more, to recognize a frame that is too long.
            buffer: vec![0; HEADER_LEN + MAX_FRAME + 1].into(),
            waiting: None,
            old_frames: 0,
            errors: 0,
        }
    }

    /// The driver starts the device.
    pub(super) fn start(&mut self, mergeable: bool) {
        self.reset();
        self.mergeable = mergeable;
        self.skip_old_frames();
    }

    /// Forgets the buffers, whose queue is gone, and the frame.
    pub(super) fn reset(&mut self) {
        self.held.clear();
        self.held_len = 0;
        self.waiting = None;
        self.errors = 0;
    }

    /// The guest gets none of the frames that have arrived until now. Nobody has read them for
    /// a while, and the settings can have changed since.
    pub(super) fn skip_old_frames(&mut self) {
        self.waiting = None;
        self.old_frames = MAX_OLD_FRAMES;
    }

    /// Puts all buffers back into the queue. The frame that waits stays here.
    pub(super) fn stop(&mut self, queue: &mut Queue) -> Result<(), Fault> {
        self.held_len = 0;
        for held in self.held.drain(..) {
            queue.put_back(held.request)?;
        }
        Ok(())
    }

    /// Reads frames until there are no more, or no buffers for them.
    pub(super) fn process(
        &mut self,
        queue: &mut Queue,
        batch: &mut Batch,
        tap: &dyn Tap,
        limits: Limits,
        counters: &Counters,
    ) -> Result<Turn, Fault> {
        queue.pause_notifications();
        // Frames that are dropped need no request, so the batch alone would be no limit.
        for _ in 0..BATCH {
            if self.old_frames != 0 {
                if self.drop_old_frame(tap)? {
                    counters.dropped_received.add();
                }
                continue;
            }
            // The offloads can have changed since the frame was read.
            if let Some(len) = self.waiting
                && limits.check(&self.header(), len).is_none()
            {
                self.waiting = None;
                counters.dropped_received.add();
            }
            let needed = self.waiting.unwrap_or(limits.longest());
            let supply = self.take(queue, batch, needed as u64)?;
            match (supply, self.waiting) {
                (Supply::Stopped, _) => return Ok(Turn::Finished),
                (Supply::BatchLimit, _) => return Ok(Turn::Again),
                (Supply::Enough, Some(len)) => {
                    self.waiting = None;
                    let checked = limits.check(&self.header(), len);
                    // It was checked above.
                    let header = checked.ok_or(Fault::Bug)?;
                    self.copy(len)?;
                    self.deliver(queue, header, len)?;
                    counters.received.add();
                }
                // It never fits, however long the device waits.
                (Supply::Full, Some(_)) => {
                    self.waiting = None;
                    counters.dropped_received.add();
                }
                (Supply::Empty, waiting) if waiting.is_some() || self.held.is_empty() => {
                    if !queue.resume_notifications()? {
                        return Ok(Turn::Finished);
                    }
                    queue.pause_notifications();
                }
                (Supply::Enough, None) => {
                    let Some((header, len)) = self.read(tap, needed)? else {
                        return Ok(Turn::Finished);
                    };
                    // `needed` is the longest that the check accepts, so what it accepts is complete.
                    if let Some(header) = limits.check(&header, len) {
                        self.deliver(queue, header, len)?;
                        counters.received.add();
                    } else {
                        counters.dropped_received.add();
                    }
                }
                (Supply::Empty | Supply::Full, None) => {
                    // SAFETY: the range belongs to `buffer`.
                    let len = unsafe { tap.receive(&[range(&mut self.buffer)]) };
                    let Some(len) = self.frame_len(len)? else {
                        return Ok(Turn::Finished);
                    };
                    if limits.check(&self.header(), len).is_some() {
                        self.waiting = Some(len);
                    } else {
                        counters.dropped_received.add();
                    }
                }
                // The guard above has these.
                (Supply::Empty, Some(_)) => return Err(Fault::Bug),
            }
        }
        Ok(Turn::Again)
    }

    /// Returns whether there was one.
    fn drop_old_frame(&mut self, tap: &dyn Tap) -> Result<bool, Fault> {
        // The tap drops the rest of a frame that is longer than the buffer.
        // SAFETY: the range belongs to `buffer`.
        let result = unsafe { tap.receive(&[range(&mut self.buffer[..HEADER_LEN])]) };
        let is_there = self.frame_len(result)?.is_some();
        self.old_frames = if is_there { self.old_frames - 1 } else { 0 };
        Ok(is_there)
    }

    /// The header in `buffer`.
    fn header(&self) -> Header {
        *self.buffer.first_chunk().expect("the buffer is longer")
    }

    /// Takes buffers until they have `needed` bytes. It takes no more than that, because the
    /// others can then be saved without the device.
    fn take(&mut self, queue: &mut Queue, batch: &mut Batch, needed: u64) -> Result<Supply, Fault> {
        while self.held_len < needed {
            if !self.mergeable && !self.held.is_empty() {
                return Ok(Supply::Full);
            }
            match queue.take(batch)? {
                Taken::Request(request) => {
                    let len = request.writable_len();
                    if len < HEADER {
                        return Err(Fault::Driver(
                            "a buffer for a frame has no place for the header",
                        ));
                    }
                    self.held_len += len;
                    self.held.push_back(Held {
                        request,
                        written: 0,
                    });
                }
                Taken::TooLong(_) => {
                    return Err(Fault::Driver("a buffer for a frame has 4 GiB or more"));
                }
                Taken::Empty if self.held.len() < queue.size().into() => return Ok(Supply::Empty),
                Taken::Empty => return Ok(Supply::Full),
                // Only these buffers are in the budget.
                Taken::DataLimit => return Ok(Supply::Full),
                Taken::BatchLimit => return Ok(Supply::BatchLimit),
                Taken::Stopped => return Ok(Supply::Stopped),
            }
        }
        Ok(Supply::Enough)
    }

    /// Reads a frame into the buffers of the guest, which have at least `needed` bytes. Returns
    /// its header and its length, which is larger than `needed` if the frame did not fit.
    /// `None` if there is no frame.
    fn read(&mut self, tap: &dyn Tap, needed: usize) -> Result<Option<(Header, usize)>, Fault> {
        let mut header = [0; HEADER_LEN];
        let mut rest = [0];
        // The guest could change the header after the check, so it goes there later.
        let mut ranges = vec![range(&mut header)];
        let mut left = needed as u64 - HEADER;
        let mut offset = HEADER;
        let mut is_complete = true;
        for held in &mut self.held {
            let len = (held.request.writable_len() - offset).min(left);
            let buffers = held.request.kernel_writes(offset, len, MAX_RANGES);
            let buffers = buffers.ok_or(Fault::Bug)?;
            if buffers.len() < len {
                is_complete = false;
                break;
            }
            ranges.extend_from_slice(buffers.ranges());
            left -= len;
            if left == 0 {
                break;
            }
            offset = 0;
        }
        ranges.push(range(&mut rest));
        // One call can take only so many.
        if !is_complete || ranges.len() > MAX_RANGES {
            return self.read_and_copy(tap, needed);
        }
        // SAFETY: the ranges are local variables and RAM of the requests in `held`, which exist
        // until this returns.
        let result = unsafe { tap.receive(&ranges) };
        let failed = result.is_err();
        let len = self.frame_len(result)?;
        if let Some(len) = len {
            // Nobody knows how much of a lost frame is there.
            let written = if failed { needed } else { len.min(needed) };
            self.note_written(written as u64);
        }
        Ok(len.map(|len| (header, len)))
    }

    /// As [`Self::read`], for buffers in too many pieces.
    fn read_and_copy(
        &mut self,
        tap: &dyn Tap,
        needed: usize,
    ) -> Result<Option<(Header, usize)>, Fault> {
        // SAFETY: the range belongs to `buffer`.
        let result = unsafe { tap.receive(&[range(&mut self.buffer[..=needed])]) };
        let Some(len) = self.frame_len(result)? else {
            return Ok(None);
        };
        self.copy(len.min(needed))?;
        Ok(Some((self.header(), len)))
    }

    /// Notes what the kernel has written of a frame with this length.
    fn note_written(&mut self, len: u64) {
        let mut left = len;
        for held in &mut self.held {
            let end = held.request.writable_len().min(left);
            held.written = held.written.max(end);
            left -= end;
        }
    }

    /// Copies the frame in `buffer`, without its header, to the guest.
    fn copy(&mut self, len: usize) -> Result<(), Fault> {
        let (mut from, mut offset) = (HEADER_LEN, HEADER);
        for held in &self.held {
            if from >= len {
                break;
            }
            let room = held.request.writable_len() - offset;
            let count = usize::try_from(room).unwrap_or(usize::MAX).min(len - from);
            let written = held.request.write(offset, &self.buffer[from..][..count]);
            written.ok_or(Fault::Bug)?;
            from += count;
            offset = 0;
        }
        Ok(())
    }

    /// Returns the buffers that contain a frame of this length, together with its header.
    fn deliver(&mut self, queue: &mut Queue, mut header: Header, len: usize) -> Result<(), Fault> {
        let mut left = len as u64;
        let mut count = 0;
        for held in &self.held {
            if left == 0 {
                break;
            }
            left = left.saturating_sub(held.request.writable_len());
            count += 1;
        }
        // At most the size of a queue. Without the feature for several buffers it is 1.
        header[BUFFERS..].copy_from_slice(&(count as u16).to_le_bytes());
        let first = self.held.front().ok_or(Fault::Bug)?;
        first.request.write(0, &header).ok_or(Fault::Bug)?;
        let mut left = len as u64;
        let completions: Vec<Completion> = self
            .held
            .drain(..count)
            .map(|Held { request, written }| {
                let used = request.writable_len().min(left);
                self.held_len -= request.writable_len();
                left -= used;
                let written = 0..written;
                // At most the length of a frame.
                request.finish(Written::Ranges(std::slice::from_ref(&written)), used as u32)
            })
            .collect();
        // All of them at once, because the guest must not see a part of a frame.
        queue.complete(completions)?;
        Ok(())
    }

    /// The result of reading a frame. `None` if there is none. A frame that an error has lost is
    /// one without content, which is dropped like other wrong ones.
    fn frame_len(&mut self, result: io::Result<usize>) -> Result<Option<usize>, Fault> {
        match result {
            Ok(len) => {
                self.errors = 0;
                Ok(Some(len))
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                self.errors = 0;
                Ok(None)
            }
            Err(e) => {
                self.errors += 1;
                if is_gone(&e) || self.errors == MAX_ERRORS {
                    return Err(Fault::Host(e));
                }
                Ok(Some(0))
            }
        }
    }
}

/// Whether the tap can never be read again. If somebody deletes the interface, this is
/// `EBADFD`. If it is only down, there are no frames, and no error.
fn is_gone(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::EBADFD | libc::EBADF | libc::ENODEV | libc::ENXIO)
    )
}
