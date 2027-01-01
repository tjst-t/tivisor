//! Split virtqueues (S-Q6 to S-Q9, D-33, D-35).
//!
//! The guest can write anything to a ring at any time. This module reads and checks
//! it, and gives devices only checked [`Request`]s. Devices never see a descriptor.
//!
//! # Processing a queue
//!
//! 1. Call [`Queue::pause_notifications`].
//! 2. Call [`Queue::take`] until it returns something else than a request. What the
//!    device must do then is described at [`Taken`].
//! 3. When the queue is empty, call [`Queue::resume_notifications`]. If it returns
//!    `true`, start again.
//! 4. When requests are done, call [`Request::finish`] and [`Queue::complete`], in any
//!    order. Then call [`Queue::needs_interrupt`] once.
//!
//! Every [`Violation`] is an error for the device to handle: it stops itself and sets
//! NEEDS_RESET (S-Q5). A queue that returned one never touches the ring again.
//!
//! # Life of a queue
//!
//! The rest of the VMM uses four operations (D-35): start ([`Queue::start`] and
//! [`Queue::restore`]), stop ([`Queue::stop`]), state ([`Queue::state`]) and the
//! changed pages ([`GuestMemory::take_changed_pages`], which covers all queues).

mod budget;
mod request;
#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) use tests::{Random, new_seed, variable};

use std::collections::VecDeque;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering, fence};

use crate::memory::{GuestMemory, Segments};
use crate::saved::format::record;
pub(crate) use budget::DataBudget;
use budget::Place;
pub(crate) use request::{Completion, KernelBuffers, Request, RequestId, Unprocessed, Written};

/// Largest queue that a device can offer, and largest indirect table (S-Q6).
pub(crate) const MAX_QUEUE_SIZE: u16 = 1024;

const DESCRIPTOR_SIZE: u64 = 16;
const DESCRIPTOR_NEXT: u16 = 1;
const DESCRIPTOR_WRITE: u16 = 2;
const DESCRIPTOR_INDIRECT: u16 = 4;

/// Offsets that the available and the used ring have in common.
const FLAGS: u64 = 0;
const INDEX: u64 = 2;
const ENTRIES: u64 = 4;

/// Flag of the available ring: the driver wants no interrupts.
const NO_INTERRUPT: u16 = 1;
/// Flag of the used ring: the device wants no notifications.
const NO_NOTIFY: u16 = 1;

/// How the guest broke the rules of a ring (S-Q3, S-Q6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Violation {
    /// The size is zero, not a power of two, or larger than the device offers.
    QueueSize(u16),
    /// A part of the ring is not aligned.
    Misaligned(u64),
    /// Not all bytes are RAM, or the end overflows.
    NotRam { address: u64, len: u64 },
    /// More requests are available than the queue can hold.
    AvailableIndex { index: u16, next: u16 },
    /// The positions to restore do not fit the queue.
    Position(Position),
    /// A descriptor number is outside its table.
    DescriptorIndex(u16),
    /// Too many descriptors, or a loop.
    ChainTooLong,
    /// A buffer for the device to read comes after one to write.
    ReadableAfterWritable,
    /// The length of an indirect table is not usable.
    IndirectTableLength(u32),
    /// An indirect table refers to another one.
    NestedIndirect,
    /// A descriptor refers to an indirect table and to a next descriptor.
    IndirectWithNext,
    /// The first descriptor belongs to a request that was not returned yet.
    HeadInUse(u16),
}

impl fmt::Display for Violation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::QueueSize(size) => write!(f, "queue size {size} is invalid"),
            Self::Misaligned(address) => write!(f, "ring address {address:#x} is not aligned"),
            Self::NotRam { address, len } => write!(f, "{len} bytes at {address:#x} are not RAM"),
            Self::AvailableIndex { index, next } => {
                write!(f, "available index {index} is too far from {next}")
            }
            Self::Position(p) => write!(
                f,
                "positions {} and {} do not fit the queue",
                p.next_available, p.next_used
            ),
            Self::DescriptorIndex(index) => write!(f, "descriptor {index} does not exist"),
            Self::ChainTooLong => write!(f, "descriptor chain is too long"),
            Self::ReadableAfterWritable => {
                write!(f, "readable descriptor after a writable one")
            }
            Self::IndirectTableLength(len) => write!(f, "indirect table has {len} bytes"),
            Self::NestedIndirect => write!(f, "indirect descriptor in an indirect table"),
            Self::IndirectWithNext => write!(f, "indirect descriptor has a next one"),
            Self::HeadInUse(head) => write!(f, "descriptor {head} is already in use"),
        }
    }
}

impl std::error::Error for Violation {}

/// Why completions were not returned to the guest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CompleteError {
    /// The queue had stopped because of this violation.
    Violation(Violation),
    /// A request was not taken from this queue. This is an error in the VMM. Only the
    /// other requests were returned.
    UnknownRequest,
}

/// Where the driver placed the ring, and its size. Not checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RingAddresses {
    pub(crate) size: u16,
    pub(crate) descriptors: u64,
    pub(crate) available: u64,
    pub(crate) used: u64,
}

/// A ring whose size and addresses were checked (S-Q3).
#[derive(Debug)]
pub(crate) struct Ring {
    memory: Arc<GuestMemory>,
    size: u16,
    max_size: u16,
    descriptors: Segments,
    available: Segments,
    used: Segments,
}

impl Ring {
    /// Checks a ring when the driver enables the queue. `max_size` is the size that
    /// the device offers.
    ///
    /// # Panics
    ///
    /// If `max_size` is more than [`MAX_QUEUE_SIZE`]. The guest has no influence on it.
    pub(crate) fn new(
        memory: &Arc<GuestMemory>,
        max_size: u16,
        addresses: &RingAddresses,
    ) -> Result<Self, Violation> {
        assert!(max_size <= MAX_QUEUE_SIZE);
        let size = addresses.size;
        if !size.is_power_of_two() || size > max_size {
            return Err(Violation::QueueSize(size));
        }
        let entries = u64::from(size);
        let part = |address: u64, alignment, len| {
            if !address.is_multiple_of(alignment) {
                return Err(Violation::Misaligned(address));
            }
            let segments = memory.segments(address, len);
            segments.ok_or(Violation::NotRam { address, len })
        };
        // The rings end with the number for suppressing notifications. The guest must
        // reserve it even if the feature is not used.
        Ok(Self {
            memory: Arc::clone(memory),
            size,
            max_size,
            descriptors: part(addresses.descriptors, 16, entries * DESCRIPTOR_SIZE)?,
            available: part(addresses.available, 2, ENTRIES + entries * 2 + 2)?,
            used: part(addresses.used, 4, ENTRIES + entries * 8 + 2)?,
        })
    }

    /// Position of a free-running index in a ring.
    fn slot(&self, index: u16) -> u64 {
        u64::from(index % self.size)
    }

    fn load(&self, part: &Segments, offset: u64) -> u16 {
        let value = self.memory.load_u16(part, offset);
        // `new` checked the part, and offsets depend only on the size.
        debug_assert!(value.is_some());
        value.unwrap_or_default()
    }

    fn store_used(&self, offset: u64, value: u16) {
        let stored = self.memory.store_u16(&self.used, offset, value);
        debug_assert!(stored.is_some());
    }

    fn available_index(&self) -> u16 {
        self.load(&self.available, INDEX)
    }

    fn used_event(&self) -> u16 {
        self.load(&self.available, ENTRIES + u64::from(self.size) * 2)
    }

    fn store_available_event(&self, index: u16) {
        self.store_used(ENTRIES + u64::from(self.size) * 8, index);
    }

    /// Follows the chain that starts at `head`. Each descriptor is copied once, and
    /// only the copy is used.
    fn chain(&self, head: u16) -> Result<Buffers, Violation> {
        let mut buffers = Buffers::default();
        let mut indirect: Option<Segments> = None;
        let mut index = head;
        let mut in_ring = 0;
        let mut data = 0;
        // Each turn increases `data` up to `max_size`, except the one that enters the
        // only indirect table.
        loop {
            let table = indirect.as_ref().unwrap_or(&self.descriptors);
            let descriptor = Descriptor::read(&self.memory, table, index)?;
            if indirect.is_none() {
                in_ring += 1;
                if in_ring > self.size {
                    return Err(Violation::ChainTooLong);
                }
            }
            let Descriptor { address, len, .. } = descriptor;
            let has_next = descriptor.flags & DESCRIPTOR_NEXT != 0;
            if descriptor.flags & DESCRIPTOR_INDIRECT != 0 {
                if indirect.is_some() {
                    return Err(Violation::NestedIndirect);
                }
                if has_next {
                    return Err(Violation::IndirectWithNext);
                }
                let max = u64::from(MAX_QUEUE_SIZE) * DESCRIPTOR_SIZE;
                let bytes = u64::from(len);
                if bytes == 0 || !bytes.is_multiple_of(DESCRIPTOR_SIZE) || bytes > max {
                    return Err(Violation::IndirectTableLength(len));
                }
                let table = self.memory.segments(address, bytes);
                indirect = Some(table.ok_or(Violation::NotRam {
                    address,
                    len: bytes,
                })?);
                index = 0;
                continue;
            }
            // The descriptor of the table does not count. A request with as many
            // segments as the device offers would be rejected otherwise.
            data += 1;
            if data > self.max_size {
                return Err(Violation::ChainTooLong);
            }
            let list = if descriptor.flags & DESCRIPTOR_WRITE != 0 {
                buffers.has_writable = true;
                &mut buffers.writable
            } else if buffers.has_writable {
                return Err(Violation::ReadableAfterWritable);
            } else {
                &mut buffers.readable
            };
            let len = u64::from(len);
            let added = self.memory.append(list, address, len);
            added.ok_or(Violation::NotRam { address, len })?;
            if !has_next {
                return Ok(buffers);
            }
            index = descriptor.next;
        }
    }
}

/// The checked buffers of a chain.
#[derive(Debug, Default)]
struct Buffers {
    readable: Segments,
    writable: Segments,
    /// Also true if all writable descriptors are empty.
    has_writable: bool,
}

/// A copy of a descriptor.
#[derive(Debug, Clone, Copy)]
struct Descriptor {
    address: u64,
    len: u32,
    flags: u16,
    next: u16,
}

impl Descriptor {
    /// Reads entry `index` of `table`.
    fn read(memory: &GuestMemory, table: &Segments, index: u16) -> Result<Self, Violation> {
        let mut bytes = [0; DESCRIPTOR_SIZE as usize];
        memory
            .read_at(table, u64::from(index) * DESCRIPTOR_SIZE, &mut bytes)
            .ok_or(Violation::DescriptorIndex(index))?;
        let value = u128::from_le_bytes(bytes);
        Ok(Self {
            address: value as u64,
            len: (value >> 64) as u32,
            flags: (value >> 96) as u16,
            next: (value >> 112) as u16,
        })
    }
}

/// What the device allows and what the driver negotiated.
#[derive(Debug, Clone)]
pub(crate) struct QueueOptions {
    /// EVENT_IDX was negotiated.
    pub(crate) event_index: bool,
    /// Longest request, counting all its buffers. A longer one is returned as
    /// [`Taken::TooLong`].
    pub(crate) max_request: u64,
    /// Limit for all requests in progress. Which queues share it is described at
    /// [`DataBudget`].
    pub(crate) budget: Arc<DataBudget>,
}

/// The next entries to use. They count all entries since the start and wrap at 65536.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Position {
    /// Next entry of the available ring.
    pub next_available: u16,
    /// Next entry of the used ring.
    pub next_used: u16,
}

record!(Position {
    next_available: u16,
    next_used: u16,
});

/// Everything about a stopped queue that is not in RAM.
///
/// The guest waits for the requests of both lists, and has added nothing with the same
/// descriptors. Together they are the entries between the two positions.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct QueueState {
    /// Where the queue continues.
    pub position: Position,
    /// The first descriptors of the requests that were put back, the oldest one first. The
    /// buffers are not saved: the queue reads and checks the descriptors again.
    pub put_back: Vec<u16>,
    /// The requests that have ended, but that the device could not return because it may not
    /// access RAM (S-E7): the first descriptor and the length. All that the device had to
    /// write for them is in RAM already.
    pub ended: Vec<(u16, u32)>,
}

/// The largest queue that the virtio specification allows.
const MAX_SAVED_REQUESTS: usize = 1 << 15;

record!(QueueState {
    position: Position,
    put_back: Vec<u16> [MAX_SAVED_REQUESTS],
    ended: Vec<(u16, u32)> [MAX_SAVED_REQUESTS],
});

/// A request that the device returned to the queue, and that is taken again first.
#[derive(Debug, Clone, Copy)]
struct PutBack {
    number: u64,
    head: u16,
}

/// How many requests may still be taken before the thread looks at other work (S-Q6).
#[derive(Debug)]
pub(crate) struct Batch {
    left: u32,
}

impl Batch {
    /// Allows `limit` requests, from any number of queues.
    pub(crate) fn new(limit: u32) -> Self {
        Self { left: limit }
    }
}

/// Result of [`Queue::take`].
#[derive(Debug)]
#[must_use]
pub(crate) enum Taken {
    /// A checked request.
    Request(Request),
    /// A request that is longer than the device allows. The device must not process
    /// it, but return an error to the guest. If the request has no place for an error,
    /// the device stops as if it were a violation.
    TooLong(Request),
    /// Nothing is available. The device calls [`Queue::resume_notifications`].
    Empty,
    /// The limit of the [`Batch`] was reached. The device continues later, without
    /// waiting for a notification of the guest. It starts with the queues that had no
    /// turn yet, or a busy queue would keep them waiting forever.
    BatchLimit,
    /// The next request does not fit in the [`DataBudget`], or other queues wait for
    /// longer. The queue now has a place in the line and blocks the queues behind it.
    /// When the budget wakes the device, it processes the queue again. A device that
    /// does not want to do that calls [`Queue::stop`].
    DataLimit,
    /// The queue is stopped, or the guest does not allow access to RAM. When that is over, the
    /// device processes the queue once.
    Stopped,
}

/// What the first access to the ring has to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FirstAccess {
    Start,
    /// The indexes in RAM must fit the saved position.
    Restore,
    /// It has happened.
    Done,
}

/// A running split virtqueue, on the side of the device.
#[derive(Debug)]
pub(crate) struct Queue {
    /// Identifies requests of this queue.
    id: u64,
    ring: Ring,
    options: QueueOptions,
    /// Where the queue waits for its budget.
    place: Place,
    position: Position,
    /// The last checked index of the available ring. Entries before it can be read.
    available: u16,
    /// The number of the next request that comes from the ring. Unlike the position, it does
    /// not wrap.
    next_number: u64,
    /// In the order of their numbers.
    put_back: VecDeque<PutBack>,
    ended: Vec<(u16, u32)>,
    /// For each descriptor, whether the guest waits for a request that starts there: one in
    /// progress, or one of the two lists.
    in_use: Box<[bool]>,
    /// Requests that the device has.
    in_progress: u16,
    /// Entries added to the used ring since the last decision about an interrupt.
    undecided: u32,
    /// The last decision, which was made when the queue failed.
    owes_interrupt: bool,
    stopped: bool,
    /// Whether the guest allows access to RAM (S-E7).
    may_access: bool,
    first_access: FirstAccess,
    violation: Option<Violation>,
}

impl Queue {
    /// Starts a queue that the driver has just set up. Like [`Self::restore`], this does not
    /// access RAM.
    pub(crate) fn start(ring: Ring, options: QueueOptions) -> Self {
        Self::at(ring, options, Position::default())
    }

    /// Starts a queue where it was saved. A violation stops only the device, not the restore
    /// (S-Q9).
    ///
    /// The indexes in RAM must fit the position, but the guest can change them. They are
    /// checked when the queue is used for the first time, because the guest may not allow
    /// access to RAM before ([`Self::allow_access`]). The violation is reported then.
    ///
    /// Not used for a device that was saved after a violation (S-Q5).
    pub(crate) fn restore(
        ring: Ring,
        options: QueueOptions,
        state: &QueueState,
    ) -> Result<Self, Violation> {
        let QueueState {
            position,
            put_back,
            ended,
        } = state;
        let open = position.next_available.wrapping_sub(position.next_used);
        // Together with the lengths of the lists, this also limits what the loop does.
        if open > ring.size || put_back.len().saturating_add(ended.len()) != usize::from(open) {
            return Err(Violation::Position(*position));
        }
        let mut in_use = vec![false; ring.size.into()];
        for &head in put_back.iter().chain(ended.iter().map(|(head, _)| head)) {
            match in_use.get_mut(usize::from(head)) {
                None => return Err(Violation::DescriptorIndex(head)),
                Some(true) => return Err(Violation::HeadInUse(head)),
                Some(in_use) => *in_use = true,
            }
        }
        let mut queue = Self::at(ring, options, *position);
        queue.in_use = in_use.into();
        queue.ended.clone_from(ended);
        let numbered = (0..).zip(put_back);
        queue.put_back = numbered
            .map(|(number, &head)| PutBack { number, head })
            .collect();
        // One number is missing, so that none of these can go back to the ring: other requests
        // may have come after them.
        queue.next_number = queue.put_back.len() as u64 + 1;
        queue.first_access = FirstAccess::Restore;
        Ok(queue)
    }

    fn at(ring: Ring, options: QueueOptions, position: Position) -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        Self {
            id,
            place: Place::new(Arc::clone(&options.budget), id),
            in_use: vec![false; ring.size.into()].into(),
            ring,
            options,
            position,
            available: position.next_available,
            next_number: 0,
            put_back: VecDeque::new(),
            ended: Vec::new(),
            in_progress: 0,
            undecided: 0,
            owes_interrupt: false,
            stopped: false,
            may_access: true,
            first_access: FirstAccess::Start,
            violation: None,
        }
    }

    /// The number of descriptors, and so the most requests that the device can have.
    pub(crate) fn size(&self) -> u16 {
        self.ring.size
    }

    /// Sets whether the guest allows access to RAM (S-E7). It does at first. While it does not,
    /// the queue returns no requests, and [`Queue::complete`] only notes the results, for
    /// [`Queue::complete_ended`].
    pub(crate) fn allow_access(&mut self, allowed: bool) {
        self.may_access = allowed;
    }

    /// Stops taking requests. Returns the number of requests that the device has.
    ///
    /// The queue has stopped when this returns 0. Until then the device ends its requests, or
    /// puts those back that it has not begun to process ([`Queue::put_back`], S-Q4).
    ///
    /// The device decides how long it waits. If it gives up, it calls
    /// [`Queue::resume`].
    pub(crate) fn stop(&mut self) -> u16 {
        self.stopped = true;
        self.place.leave();
        self.in_progress
    }

    /// Takes requests again after [`Queue::stop`]. The device then processes the queue
    /// once, because notifications may have been lost.
    pub(crate) fn resume(&mut self) {
        self.stopped = false;
    }

    /// Where the queue continues, or `None` while it runs or the device has requests.
    pub(crate) fn state(&self) -> Option<QueueState> {
        (self.stopped && self.in_progress == 0).then(|| QueueState {
            position: self.position,
            put_back: self.put_back.iter().map(|p| p.head).collect(),
            ended: self.ended.clone(),
        })
    }

    /// Stops all use of the ring.
    fn fail(&mut self, violation: Violation) -> Violation {
        // The guest can already see the requests that were returned before.
        self.owes_interrupt = self.decide_interrupt();
        self.violation = Some(violation);
        self.place.leave();
        violation
    }

    fn check(&self) -> Result<(), Violation> {
        self.violation.map_or(Ok(()), Err)
    }

    /// Called before each use of the ring, except where another one has come before.
    fn begin_access(&mut self) -> Result<(), Violation> {
        self.check()?;
        debug_assert!(self.may_access);
        let first = std::mem::replace(&mut self.first_access, FirstAccess::Done);
        if first == FirstAccess::Done {
            return Ok(());
        }
        if first == FirstAccess::Restore {
            let used = self.ring.load(&self.ring.used, INDEX);
            let next = self.position.next_used;
            if used.wrapping_sub(next).min(next.wrapping_sub(used)) > self.ring.size {
                return Err(self.fail(Violation::Position(self.position)));
            }
        }
        // With EVENT_IDX the flags must be 0. Otherwise 0 turns notifications on.
        self.ring.store_used(FLAGS, 0);
        if first == FirstAccess::Restore {
            self.update_available()?;
        }
        Ok(())
    }

    /// Reads the index of the available ring. Entries before it are read later
    /// (`Acquire` in [`GuestMemory::load_u16`]).
    fn update_available(&mut self) -> Result<(), Violation> {
        let index = self.ring.available_index();
        let next = self.position.next_available;
        if index.wrapping_sub(next) > self.ring.size {
            return Err(self.fail(Violation::AvailableIndex { index, next }));
        }
        self.available = index;
        Ok(())
    }

    /// Takes the next request.
    pub(crate) fn take(&mut self, batch: &mut Batch) -> Result<Taken, Violation> {
        self.check()?;
        if self.stopped || !self.may_access {
            return Ok(Taken::Stopped);
        }
        self.begin_access()?;
        let next = self.position.next_available;
        let again = self.put_back.front().copied();
        if again.is_none() && next == self.available {
            self.update_available()?;
            if next == self.available {
                return Ok(Taken::Empty);
            }
        }
        if batch.left == 0 {
            return Ok(Taken::BatchLimit);
        }
        // Checked before the chain is read, which can take long.
        if self.place.must_wait() {
            return Ok(Taken::DataLimit);
        }

        let (number, head) = if let Some(PutBack { number, head }) = again {
            (number, head)
        } else {
            let entry = ENTRIES + self.ring.slot(next) * 2;
            let head = self.ring.load(&self.ring.available, entry);
            match self.in_use.get(usize::from(head)) {
                None => return Err(self.fail(Violation::DescriptorIndex(head))),
                Some(true) => return Err(self.fail(Violation::HeadInUse(head))),
                Some(false) => (self.next_number, head),
            }
        };
        // Also for a request that was put back: the guest can have changed it.
        let buffers = self.ring.chain(head).map_err(|v| self.fail(v))?;
        // At most 1024 buffers of less than 4 GiB, so this cannot overflow.
        let len = buffers.readable.len() + buffers.writable.len();
        let too_long = len > self.options.max_request;
        // The data of a request that is too long is never processed.
        let data = if too_long { 0 } else { len };
        let management = buffers.readable.management_size() + buffers.writable.management_size();
        let Some(charge) = self.place.charge(data + management) else {
            return Ok(Taken::DataLimit);
        };

        batch.left -= 1;
        self.in_progress += 1;
        if again.is_some() {
            self.put_back.pop_front();
        } else {
            self.in_use[usize::from(head)] = true;
            self.next_number += 1;
            self.position.next_available = next.wrapping_add(1);
        }
        let origin = Origin {
            queue: self.id,
            number,
            head,
        };
        let memory = Arc::clone(&self.ring.memory);
        let request = Request::new(memory, origin, buffers, charge);
        Ok(if too_long {
            Taken::TooLong(request)
        } else {
            Taken::Request(request)
        })
    }

    /// Undoes [`Queue::take`] for a request, for example because the queue stops before the
    /// device has begun to process it. The queue takes it again before all newer ones. Several
    /// requests can be put back in any order.
    ///
    /// This does not access RAM, so it is possible at any time.
    ///
    /// A device that waits for more buffers keeps the ones it has. If it put them
    /// back, [`Queue::resume_notifications`] would find them again at once.
    pub(crate) fn put_back(&mut self, request: Request) -> Result<(), CompleteError> {
        self.put_back_later(request.give_up(Written::Unknown))
    }

    /// As [`Queue::put_back`], for a request that another thread has given up.
    pub(crate) fn put_back_later(&mut self, request: Unprocessed) -> Result<(), CompleteError> {
        let origin = request.origin;
        if !self.is_in_progress(origin) {
            return Err(CompleteError::UnknownRequest);
        }
        let Origin { number, head, .. } = origin;
        self.in_progress -= 1;
        let index = self.put_back.partition_point(|p| p.number < number);
        self.put_back.insert(index, PutBack { number, head });
        // If nothing newer was taken, the ring itself is the list. A queue whose device keeps
        // the order then stops with nothing but a position.
        while let Some(last) = self.put_back.back()
            && last.number + 1 == self.next_number
        {
            self.in_use[usize::from(last.head)] = false;
            self.next_number = last.number;
            self.position.next_available = self.position.next_available.wrapping_sub(1);
            self.put_back.pop_back();
        }
        Ok(())
    }

    fn is_in_progress(&self, origin: Origin) -> bool {
        origin.queue == self.id && self.in_use[usize::from(origin.head)]
    }

    /// Whether a request came from this queue.
    pub(crate) fn has_taken(&self, origin: Origin) -> bool {
        origin.queue == self.id
    }

    /// Notes a request that has ended. The device may not access the ring now.
    /// [`Queue::complete_ended`] returns them to the guest.
    pub(crate) fn end_later(&mut self, completion: Completion) -> Result<(), CompleteError> {
        let origin = completion.origin;
        if !self.is_in_progress(origin) {
            return Err(CompleteError::UnknownRequest);
        }
        self.in_progress -= 1;
        self.ended.push((origin.head, completion.used_len));
        Ok(())
    }

    /// Returns all requests to the guest that have ended in the meantime. Like after
    /// [`Queue::complete`], the device then calls [`Queue::needs_interrupt`]. Nothing happens
    /// while the guest does not allow access to RAM.
    pub(crate) fn complete_ended(&mut self) -> Result<(), Violation> {
        self.check()?;
        if self.ended.is_empty() || !self.may_access {
            return Ok(());
        }
        self.begin_access()?;
        let mut used = self.position.next_used;
        for (head, len) in std::mem::take(&mut self.ended) {
            self.in_use[usize::from(head)] = false;
            self.write_used(&mut used, head, len);
        }
        self.show_used(used);
        Ok(())
    }

    /// Returns requests to the guest. The guest sees all of them at the same time,
    /// which a frame in several receive buffers needs (S-N3). If the guest does not allow
    /// access to RAM now, that happens later ([`Queue::allow_access`]).
    ///
    /// Then the device calls [`Queue::needs_interrupt`].
    pub(crate) fn complete(
        &mut self,
        completions: impl IntoIterator<Item = Completion>,
    ) -> Result<(), CompleteError> {
        let mut used = self.position.next_used;
        let mut result = Ok(());
        for completion in completions {
            let origin = completion.origin;
            if !self.is_in_progress(origin) {
                result = Err(CompleteError::UnknownRequest);
                continue;
            }
            self.in_progress -= 1;
            if !self.may_access {
                self.ended.push((origin.head, completion.used_len));
                continue;
            }
            self.in_use[usize::from(origin.head)] = false;
            if self.violation.is_none() {
                self.write_used(&mut used, origin.head, completion.used_len);
            }
        }
        self.check().map_err(CompleteError::Violation)?;
        self.show_used(used);
        result
    }

    /// Writes the entry `used` of the used ring, which the guest does not see yet.
    fn write_used(&self, used: &mut u16, head: u16, len: u32) {
        let element = u64::from(head) | u64::from(len) << 32;
        let offset = ENTRIES + self.ring.slot(*used) * 8;
        let (memory, part) = (&self.ring.memory, &self.ring.used);
        let written = memory.write_at(part, offset, &element.to_le_bytes());
        debug_assert!(written.is_some());
        *used = used.wrapping_add(1);
    }

    /// Shows the guest all entries of the used ring before `used`.
    fn show_used(&mut self, used: u16) {
        let added = used.wrapping_sub(self.position.next_used);
        if added == 0 {
            return;
        }
        self.undecided = self.undecided.saturating_add(added.into());
        self.position.next_used = used;
        // The data and the entries are visible before the index (`Release` in
        // `store_u16`).
        self.ring.store_used(INDEX, used);
    }

    /// Whether the guest wants an interrupt for the requests that were returned since
    /// the last call. After a violation, this is still so for those from before it.
    #[must_use = "without the interrupt the guest can wait forever"]
    pub(crate) fn needs_interrupt(&mut self) -> bool {
        if self.violation.is_some() {
            return std::mem::take(&mut self.owes_interrupt);
        }
        self.decide_interrupt()
    }

    fn decide_interrupt(&mut self) -> bool {
        let added = std::mem::take(&mut self.undecided);
        if added == 0 {
            return false;
        }
        // The guest writes its wish and then reads the index of the used ring. This
        // thread wrote the index and now reads the wish. Without a full barrier both
        // can read the old value, and the guest waits forever (S-Q7).
        fence(Ordering::SeqCst);
        if self.options.event_index {
            // The guest wants to know when the entry `event` is written. It is one of
            // the last `added` entries if it is less than `added` behind the last.
            let last = self.position.next_used.wrapping_sub(1);
            u32::from(last.wrapping_sub(self.ring.used_event())) < added
        } else {
            self.ring.load(&self.ring.available, FLAGS) & NO_INTERRUPT == 0
        }
    }

    /// Tells the guest that notifications are not needed while the device processes
    /// the queue anyway. The guest can still send some.
    pub(crate) fn pause_notifications(&mut self) {
        // With EVENT_IDX the guest notifies only for the entry that was last asked
        // for, so there is nothing to do.
        if self.options.event_index || self.stopped || !self.may_access {
            return;
        }
        // The next call of `take` returns the error.
        if self.begin_access().is_ok() {
            self.ring.store_used(FLAGS, NO_NOTIFY);
        }
    }

    /// Asks the guest for a notification when it adds the next request. Returns `true`
    /// if there already is one, which may have come without a notification. Then the
    /// device processes the queue again.
    #[must_use = "a request that is already there causes no notification"]
    pub(crate) fn resume_notifications(&mut self) -> Result<bool, Violation> {
        self.check()?;
        if self.stopped || !self.may_access {
            return Ok(false);
        }
        self.begin_access()?;
        if self.options.event_index {
            self.ring
                .store_available_event(self.position.next_available);
        } else {
            self.ring.store_used(FLAGS, 0);
        }
        // The counterpart of the barrier in `needs_interrupt`: the wish must be visible
        // before the index is read (S-Q7).
        fence(Ordering::SeqCst);
        self.update_available()?;
        Ok(self.available != self.position.next_available || !self.put_back.is_empty())
    }
}

/// Where a request came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Origin {
    queue: u64,
    /// Counts the requests from the ring.
    number: u64,
    /// First descriptor, which identifies the request for the guest.
    head: u16,
}
