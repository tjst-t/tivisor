//! The threads that make the slow system calls of a disk (D-35, D-36).

use std::collections::VecDeque;
use std::fmt;
use std::io;
use std::os::fd::BorrowedFd;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use super::super::in_flight::{IoInFlight, KeepVm};
use crate::seccomp::{self, Allowed};
use crate::virtqueue::Written;

/// How many requests of a disk the kernel works on at the same time. More of them wait in the
/// queue, where they can be saved and need no memory.
pub(in super::super) const THREADS: usize = 8;

/// A request for a thread.
pub(super) struct Job {
    pub(super) io: IoInFlight,
    /// What is written has to be on the disk before the guest gets the result, because the
    /// guest will never ask for a flush (S-J3).
    pub(super) durable: bool,
}

/// What a request becomes.
pub(super) enum End {
    /// The guest gets the result, with this length.
    Finished(u32),
    /// It has to be tried again later.
    PutBack,
    /// A success, if a flush succeeds that begins after this.
    NeedsFlush,
    /// A success, and what was written is on the disk. But if a flush runs at this moment, its
    /// error can be about this request too, because the host reports each lost write only once.
    /// Then the next flush decides.
    Durable,
}

/// What the threads do for a disk.
pub(super) trait Work: Send + Sync {
    /// Does the I/O of a request. Writes everything that the guest gets, except if the end
    /// depends on a flush.
    fn execute(&self, io: &mut IoInFlight, durable: bool, buffer: &mut Buffer) -> End;

    /// Flushes for a request, or does nothing after a failure. Returns whether everything that
    /// was written before is durable. Never runs twice at the same time.
    fn flush(&self, io: &mut IoInFlight) -> bool;

    /// Whether a flush has failed.
    fn has_lost_data(&self) -> bool;

    /// Writes what the guest gets for a request that depends on a flush. Returns the length.
    fn reply(&self, io: &IoInFlight, is_durable: bool) -> u32;

    /// A thread is free although no request has ended.
    fn thread_is_free(&self);
}

#[derive(Default)]
struct State {
    jobs: VecDeque<Job>,
    /// Whether a thread flushes. It also ends the requests in `need_flush` then.
    flushing: bool,
    /// Requests that need the next flush. They need no thread, because the guest could
    /// otherwise stop all other I/O with a few flushes.
    need_flush: Vec<IoInFlight>,
    closing: bool,
}

struct Shared {
    state: Mutex<State>,
    changed: Condvar,
    /// Threads that have a request or will get one.
    busy: AtomicUsize,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Waits for work. `None` means that the thread has to end.
    fn next(&self) -> Option<Job> {
        let mut state = self.lock();
        loop {
            if state.closing {
                return None;
            }
            if let Some(job) = state.jobs.pop_front() {
                return Some(job);
            }
            let result = self.changed.wait(state);
            state = result.unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn run(&self, work: &dyn Work) {
        // Without the memory, only a request that needs it fails.
        let mut buffer = Buffer::new();
        while let Some(Job { mut io, durable }) = self.next() {
            // A panic ends this thread and leaves the request in flight, because nobody knows
            // what the kernel does with its RAM (D-35). The thread stays among the busy ones.
            match work.execute(&mut io, durable, &mut buffer) {
                End::Finished(used_len) => {
                    self.release();
                    io.finish(Written::Unknown, used_len);
                }
                End::PutBack => {
                    self.release();
                    io.put_back(Written::Unknown);
                }
                End::NeedsFlush => {
                    if let Some(io) = self.leave_to_flush(io, work, true) {
                        self.flush(io, work);
                    }
                }
                End::Durable => {
                    if let Some(io) = self.leave_to_flush(io, work, false) {
                        // Every flush that ran during the write has ended.
                        let used_len = work.reply(&io, !work.has_lost_data());
                        self.release();
                        io.finish(Written::Unknown, used_len);
                    }
                }
            }
        }
    }

    /// The thread is free. Call this before the end of the I/O, whose signal makes the device
    /// look for a free thread.
    fn release(&self) {
        self.busy.fetch_sub(1, Ordering::Release);
    }

    /// If another thread flushes, leaves the request to it. Otherwise returns it, and with
    /// `begin` this thread has to flush.
    fn leave_to_flush(&self, io: IoInFlight, work: &dyn Work, begin: bool) -> Option<IoInFlight> {
        let mut state = self.lock();
        if !state.flushing {
            state.flushing = begin;
            return Some(io);
        }
        state.need_flush.push(io);
        drop(state);
        self.release();
        work.thread_is_free();
        None
    }

    /// Flushes for a request, and then for those that came in the meantime, until there are no
    /// more. Each result is only for requests that were complete before the flush began.
    fn flush(&self, first: IoInFlight, work: &dyn Work) {
        let mut requests = vec![first];
        // The first request always ends, so that the guest makes progress however often the
        // device stops.
        let mut continues = true;
        while let Some(io) = requests.first_mut() {
            let is_durable = continues && work.flush(io);
            let ends: Vec<_> = requests
                .into_iter()
                .map(|io| {
                    let used_len = continues.then(|| work.reply(&io, is_durable));
                    (io, used_len)
                })
                .collect();
            let mut state = self.lock();
            requests = std::mem::take(&mut state.need_flush);
            if requests.is_empty() {
                // After the result was noted, for those that ask from now on.
                state.flushing = false;
                self.release();
            }
            drop(state);
            for (io, used_len) in ends {
                match used_len {
                    Some(used_len) => io.finish(Written::Unknown, used_len),
                    None => io.put_back(Written::Unknown),
                }
            }
            continues = requests.first().is_some_and(|io| !io.tracker().wants_end());
        }
    }
}

/// What a thread keeps, in the order of the drops.
struct Kept {
    /// This has the file and with it the lock on it.
    work: Arc<dyn Work>,
    /// Whoever waits for the end of the VM may then use the file for another one.
    _vm: Option<KeepVm>,
}

/// The threads of one disk in one VM.
///
/// The drop does not wait for I/O (D-37). Threads that still wait for the kernel end after
/// that. Until then they keep the VM.
pub(super) struct Pool(Arc<Shared>);

impl Pool {
    /// The threads can only make the system calls in `allowed`. There are [`THREADS`], except in
    /// tests.
    pub(super) fn new(
        threads: usize,
        allowed: Allowed,
        work: Arc<dyn Work>,
        vm: Option<KeepVm>,
    ) -> io::Result<Self> {
        let pool = Self(Arc::new(Shared {
            state: Mutex::default(),
            changed: Condvar::new(),
            busy: AtomicUsize::new(0),
        }));
        for _ in 0..threads {
            let shared = Arc::clone(&pool.0);
            let kept = Kept {
                work: Arc::clone(&work),
                _vm: vm.clone(),
            };
            // After an error, the drop of the pool ends the other threads.
            seccomp::spawn("disk", allowed.clone(), move || {
                // The whole value, not only the part that is used.
                let kept = kept;
                shared.run(&*kept.work);
            })?;
        }
        Ok(pool)
    }

    /// Whether a thread is free, or will be in a moment. Only the caller of [`Self::start`]
    /// can change that to false.
    pub(super) fn has_free_thread(&self) -> bool {
        self.0.busy.load(Ordering::Acquire) < THREADS
    }

    /// How many threads have a request.
    #[cfg(test)]
    pub(super) fn busy(&self) -> usize {
        self.0.busy.load(Ordering::Acquire)
    }

    /// How many requests need the next flush.
    #[cfg(test)]
    pub(super) fn waiting_for_flush(&self) -> usize {
        self.0.lock().need_flush.len()
    }

    /// Passes a request to a thread. One must be free.
    pub(super) fn start(&self, job: Job) {
        debug_assert!(self.has_free_thread());
        self.0.busy.fetch_add(1, Ordering::Relaxed);
        self.0.lock().jobs.push_back(job);
        self.0.changed.notify_one();
    }
}

impl fmt::Debug for Pool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Pool")
            .field("busy", &self.0.busy)
            .finish_non_exhaustive()
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        let (jobs, need_flush) = {
            let mut state = self.0.lock();
            state.closing = true;
            let state = &mut *state;
            (
                std::mem::take(&mut state.jobs),
                std::mem::take(&mut state.need_flush),
            )
        };
        self.0.changed.notify_all();
        // The kernel does not have these. Whoever waits for the end of the I/O must not wait
        // for them, and the guest got no result.
        let not_begun = jobs.into_iter().map(|job| job.io);
        for io in not_begun.chain(need_flush) {
            io.put_back(Written::Unknown);
        }
    }
}

/// Memory of a thread for requests whose buffers are not aligned, and for zeros (S-J4).
pub(super) struct Buffer(Option<NonNull<u8>>);

// SAFETY: the memory belongs to this value alone.
unsafe impl Send for Buffer {}

impl Buffer {
    pub(super) const LEN: usize = 1 << 20;
    /// Alignment of the memory.
    pub(super) const ALIGNMENT: u32 = 4096;

    /// Reserves the memory. The host provides it when it is used for the first time.
    pub(super) fn new() -> Self {
        // SAFETY: a new private mapping does not affect other memory.
        let address = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                Self::LEN,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
                -1,
                0,
            )
        };
        if address == libc::MAP_FAILED {
            return Self(None);
        }
        Self(NonNull::new(address.cast()))
    }

    /// The memory, whose content is what the last user left there.
    pub(super) fn get(&mut self) -> io::Result<&mut [u8]> {
        let address = self.0.ok_or(io::ErrorKind::OutOfMemory)?;
        // SAFETY: the mapping has this length, is initialized with zeros, and belongs to this
        // value, which is borrowed for as long as the slice.
        Ok(unsafe { std::slice::from_raw_parts_mut(address.as_ptr(), Self::LEN) })
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        if let Some(address) = self.0 {
            // SAFETY: the mapping was created in `new`, and no reference to it is left.
            unsafe { libc::munmap(address.as_ptr().cast(), Self::LEN) };
        }
    }
}

/// The operations of the host on a disk. The tests replace them.
///
/// The ranges and positions fulfil the alignment of the disk.
pub(in super::super) trait Storage: Send + Sync {
    /// Fills the ranges with what is at `position`. Returns the number of bytes, which can be
    /// smaller.
    ///
    /// # Safety
    ///
    /// The ranges must be valid for writes until this returns.
    unsafe fn read(
        &self,
        file: BorrowedFd<'_>,
        ranges: &[libc::iovec],
        position: u64,
    ) -> io::Result<usize>;

    /// Writes the ranges. With `durable`, what was written survives a power failure of the
    /// host. Returns the number of bytes, which can be smaller.
    ///
    /// # Safety
    ///
    /// The ranges must be valid for reads until this returns.
    unsafe fn write(
        &self,
        file: BorrowedFd<'_>,
        ranges: &[libc::iovec],
        position: u64,
        durable: bool,
    ) -> io::Result<usize>;

    /// Makes everything survive a power failure that was written before.
    fn flush(&self, file: BorrowedFd<'_>) -> io::Result<()>;

    /// Makes the range read as zeros. With `unmap`, the host should free the space. Returns
    /// false if the host cannot do that without writing zeros.
    fn zero(&self, file: BorrowedFd<'_>, position: u64, len: u64, unmap: bool) -> io::Result<bool>;

    /// Tells the host that the content is not needed. Afterwards it can be anything. Returns
    /// false if the host cannot do that.
    fn discard(&self, file: BorrowedFd<'_>, position: u64, len: u64) -> io::Result<bool>;

    /// The device has passed a request to a thread and will look for the next one.
    #[cfg(test)]
    fn request_begun(&self) {}
}
