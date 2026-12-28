//! Requests whose buffers are known to be RAM.

use std::fmt;
use std::marker::PhantomData;
use std::ops::Range;
use std::sync::Arc;

use super::budget::Charge;
use super::{Buffers, Origin};
use crate::memory::{GuestMemory, Segments};

/// Which bytes the kernel wrote for a request, as offsets in its writable part.
///
/// This is not the length for the guest: that one covers only what was written without
/// a gap from the start, and can be too small (S-Q8).
#[derive(Debug, Clone, Copy)]
pub(crate) enum Written<'a> {
    /// Unknown, for example after an error. Everything that was given to the kernel
    /// with [`Request::kernel_writes`] is recorded as changed.
    Unknown,
    /// Exactly these ranges. Empty if the kernel wrote nothing. What
    /// [`Request::write`] wrote is already recorded and need not be included.
    Ranges(&'a [Range<u64>]),
}

/// A request with checked buffers.
///
/// It has a part to read and a part to write, each a sequence of bytes. How the guest
/// divided them into descriptors is not visible, and must not matter (S-Q6). The
/// content can change at any time, so a device copies a header once and checks the
/// copy.
///
/// The way back to the guest is [`Request::finish`]. A request that is dropped is not
/// returned. That is correct only when the queue is dropped too, as in a reset.
/// A request must not be passed to `std::mem::forget`: its changed pages would be lost. The
/// only exception is I/O whose end is not known, whose request and RAM have to stay forever
/// (`IoInFlight`). Then the VM is never saved, and there is no next one.
#[derive(Debug)]
pub(crate) struct Request {
    memory: Arc<GuestMemory>,
    origin: Origin,
    readable: Segments,
    writable: Segments,
    /// Covers everything that was given to the kernel for writing and is not
    /// recorded as changed yet.
    given: Range<u64>,
    /// Held for its drop.
    _charge: Charge,
}

impl Request {
    pub(super) fn new(
        memory: Arc<GuestMemory>,
        origin: Origin,
        buffers: Buffers,
        charge: Charge,
    ) -> Self {
        Self {
            memory,
            origin,
            readable: buffers.readable,
            writable: buffers.writable,
            given: 0..0,
            _charge: charge,
        }
    }

    /// Differs from all other requests that the guest has not got back.
    pub(crate) fn id(&self) -> RequestId {
        RequestId {
            queue: self.origin.queue,
            number: self.origin.number,
        }
    }

    pub(super) fn origin(&self) -> Origin {
        self.origin
    }

    #[cfg(test)]
    pub(super) fn memory_for_test(&self) -> &GuestMemory {
        &self.memory
    }

    /// Bytes that the lists of segments take up in the VMM.
    #[cfg(test)]
    pub(super) fn memory_of_segments_for_test(&self) -> u64 {
        self.readable.allocated_for_test() + self.writable.allocated_for_test()
    }

    /// Number of bytes that the device can read.
    pub(crate) fn readable_len(&self) -> u64 {
        self.readable.len()
    }

    /// Number of bytes that the device can write.
    pub(crate) fn writable_len(&self) -> u64 {
        self.writable.len()
    }

    /// Fills `data` from `offset` of the readable part. Returns `None` if that is too
    /// short.
    #[must_use]
    pub(crate) fn read(&self, offset: u64, data: &mut [u8]) -> Option<()> {
        self.memory.read_at(&self.readable, offset, data)
    }

    /// Copies `data` to `offset` of the writable part and records the change. Returns
    /// `None`, without writing, if that is too short.
    #[must_use]
    pub(crate) fn write(&self, offset: u64, data: &[u8]) -> Option<()> {
        self.memory.write_at(&self.writable, offset, data)
    }

    /// Host memory of `len` bytes from `offset` of the readable part, from which the
    /// kernel can read. Returns `None` if the part is too short.
    ///
    /// At most `max` ranges are returned. Then they cover only the first bytes, and
    /// the device continues after them. The rules are at [`KernelBuffers`].
    #[must_use]
    pub(crate) fn kernel_reads(
        &self,
        offset: u64,
        len: u64,
        max: usize,
    ) -> Option<KernelBuffers<'_>> {
        KernelBuffers::new(&self.memory, &self.readable, offset, len, max)
    }

    /// Host memory of `len` bytes from `offset` of the writable part, to which the
    /// kernel can write. Otherwise like [`Request::kernel_reads`].
    ///
    /// The bytes are remembered. They are recorded as changed when the request ends,
    /// unless [`Request::finish`] is told exactly what the kernel wrote.
    #[must_use]
    pub(crate) fn kernel_writes(
        &mut self,
        offset: u64,
        len: u64,
        max: usize,
    ) -> Option<KernelBuffers<'_>> {
        let buffers = KernelBuffers::new(&self.memory, &self.writable, offset, len, max)?;
        if buffers.len != 0 {
            let new = offset..offset + buffers.len;
            self.given = if self.given.is_empty() {
                new
            } else {
                self.given.start.min(new.start)..self.given.end.max(new.end)
            };
        }
        Some(buffers)
    }

    /// Ends the request. The device no longer has access to its buffers, and the kernel
    /// must be done with them.
    ///
    /// `used_len` is the length for the guest: bytes written without a gap from the
    /// start of the writable part, or fewer. It is limited to the length of the part.
    pub(crate) fn finish(mut self, written: Written<'_>, used_len: u32) -> Completion {
        self.record(written);
        let writable = self.writable.len();
        debug_assert!(u64::from(used_len) <= writable);
        Completion {
            origin: self.origin,
            used_len: u32::try_from(writable).map_or(used_len, |len| used_len.min(len)),
        }
        // `drop` records the rest.
    }

    /// Ends the request like [`Request::finish`], but without a result for the guest. The queue
    /// takes it again later, from the start.
    pub(crate) fn give_up(mut self, written: Written<'_>) -> Unprocessed {
        self.record(written);
        Unprocessed {
            origin: self.origin,
        }
        // `drop` records the rest.
    }

    /// Records exactly what the kernel wrote, if that is known.
    fn record(&mut self, written: Written<'_>) {
        if let Written::Ranges(ranges) = written {
            self.given = 0..0;
            for range in ranges {
                let len = range.end.saturating_sub(range.start);
                self.memory
                    .record_kernel_write(&self.writable, range.start, len);
            }
        }
    }
}

impl Drop for Request {
    fn drop(&mut self) {
        let len = self.given.end - self.given.start;
        self.memory
            .record_kernel_write(&self.writable, self.given.start, len);
    }
}

/// A finished request on its way to [`super::Queue::complete`].
#[derive(Debug)]
#[must_use = "the guest waits for the request"]
pub(crate) struct Completion {
    pub(super) origin: Origin,
    pub(super) used_len: u32,
}

/// Tells a request from others, also after it went back to its queue ([`Request::id`]). A guest that
/// breaks the rules can then put another chain into its place, which counts as the same request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RequestId {
    queue: u64,
    number: u64,
}

/// A request without a result on its way to [`super::Queue::put_back_later`]. It has no access
/// to RAM.
#[derive(Debug)]
#[must_use = "the guest waits for the request"]
pub(crate) struct Unprocessed {
    pub(super) origin: Origin,
}

impl Completion {
    pub(crate) fn origin(&self) -> Origin {
        self.origin
    }
}

impl Unprocessed {
    pub(crate) fn origin(&self) -> Origin {
        self.origin
    }
}

/// Host addresses of a part of a request, for system calls.
///
/// The addresses are valid RAM of the guest. The `unsafe` code that passes them to the
/// kernel must ensure the following:
///
/// - The [`Request`] exists until the kernel is done with the addresses. For
///   `preadv2` and `pwritev2` the lifetime `'a` ensures it. For io_uring the addresses
///   are copied out of [`KernelBuffers::ranges`], and the owner keeps the request until
///   it has seen the completion. Closing the ring or cancelling is not enough (S-J4).
///   The request keeps the RAM mapped.
/// - The kernel writes only to addresses from [`Request::kernel_writes`]. Other writes
///   would miss the record of changed pages.
/// - No reference to the bytes is created. The guest can change them at any time.
pub(crate) struct KernelBuffers<'a> {
    ranges: Vec<libc::iovec>,
    len: u64,
    request: PhantomData<&'a Request>,
}

impl KernelBuffers<'_> {
    fn new(
        memory: &GuestMemory,
        segments: &Segments,
        offset: u64,
        len: u64,
        max: usize,
    ) -> Option<Self> {
        let (ranges, len) = memory.host_ranges(segments, offset, len, max)?;
        Some(Self {
            ranges,
            len,
            request: PhantomData,
        })
    }

    /// The ranges in the form that system calls take. None is empty.
    pub(crate) fn ranges(&self) -> &[libc::iovec] {
        &self.ranges
    }

    /// Number of bytes that the ranges cover.
    pub(crate) fn len(&self) -> u64 {
        self.len
    }
}

impl fmt::Debug for KernelBuffers<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Host addresses do not belong in a log.
        write!(f, "KernelBuffers({} bytes)", self.len)
    }
}
