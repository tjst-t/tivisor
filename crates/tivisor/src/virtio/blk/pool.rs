//! The threads that make the slow system calls of a disk (D-35, D-36).

use std::collections::VecDeque;
use std::fmt;
use std::io;
use std::os::fd::BorrowedFd;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use super::super::in_flight::{HostWork, IoInFlight, KeepVm};
use super::host::allowed;
use crate::pci::FlushCompletion;
use crate::seccomp;
use crate::virtqueue::Written;

/// Work for a thread.
pub(super) enum Job {
    /// A request of the guest.
    Request {
        io: IoInFlight,
        /// What is written has to be on the disk before the guest gets the result, because the
        /// guest will never ask for a flush (S-J3).
        durable: bool,
    },
    Flush(Flush),
    /// The rest of a flush, if there is nothing to write out: records what recognizes the content
    /// of the disk.
    Record(Flush),
}

/// A flush for whoever saves the VM. The device is stopped at its beginning, but the guest can
/// continue before its end.
pub(super) struct Flush {
    /// The next stop waits for the end, but a reset does not.
    pub(super) work: HostWork,
    pub(super) done: FlushCompletion,
}

impl Flush {
    fn end(self, result: &Result<(), String>) {
        let Self { work, done } = self;
        // Whoever learns the result can stop the device again at once.
        drop(work);
        done.complete(result.clone());
    }

    fn vm_ended(self) {
        let Self { work, done } = self;
        drop(work);
        done.vm_ended();
    }
}

/// Who needs a flush.
enum FlushUser {
    Request(IoInFlight),
    Save(Flush),
}

impl FlushUser {
    /// Whether the next flush should begin for all of these. Otherwise all go back to the queue.
    fn continue_all(users: &[Self]) -> bool {
        let mut requests = users.iter().filter_map(|user| match user {
            Self::Request(io) => Some(io),
            Self::Save(_) => None,
        });
        // Also if a save decides, because the time of each request counts from its own flush.
        let continues = requests.all(|io| io.steps().continues());
        // A save cannot go back.
        continues || users.iter().any(|user| matches!(user, Self::Save(_)))
    }
}

/// Puts back those that are requests.
fn put_back_requests(users: Vec<FlushUser>) {
    for user in users {
        if let FlushUser::Request(io) = user {
            io.put_back(Written::Unknown);
        }
    }
}

/// What a request becomes.
pub(super) enum End {
    /// The guest gets the result, with this length.
    Finished(u32),
    /// It has to be tried again later.
    PutBack,
    /// A success, if a flush succeeds that begins after this.
    NeedsFlush,
}

/// What the threads do for a disk.
pub(super) trait Work: Send + Sync {
    /// Does the I/O of a request. Writes everything that the guest gets, except if the end
    /// depends on a flush.
    fn execute(&self, io: &mut IoInFlight, durable: bool, buffer: &mut Buffer) -> End;

    /// Makes everything durable that was written before, or tells why that is not possible. After
    /// a failure this does nothing. Never runs twice at the same time.
    fn flush(&self) -> Result<(), String>;

    /// Records some of the content for a save, after everything was flushed that can be. This does
    /// not fail, because the VM can also be saved without it. Unless the host hangs, it ends after
    /// a short time, which is less than `most`, and soon after `is_canceled` returns true.
    fn record_content(&self, buffer: &mut Buffer, most: Duration, is_canceled: &dyn Fn() -> bool);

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
    /// Those that need the next flush. They need no thread, because the guest could
    /// otherwise stop all other I/O with a few flushes.
    need_flush: Vec<FlushUser>,
    closing: bool,
}

pub(super) struct Shared {
    /// How many threads there are, and so how many requests the kernel works on at the same time.
    /// More of them wait in the queue, where they can be saved and need no memory.
    threads: usize,
    state: Mutex<State>,
    changed: Condvar,
    /// Threads that have a job or will get one.
    pub(super) busy: AtomicUsize,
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
        while let Some(job) = self.next() {
            let (mut io, durable) = match job {
                Job::Request { io, durable } => (io, durable),
                Job::Flush(flush) => {
                    self.flush_for(FlushUser::Save(flush), work, &mut buffer);
                    continue;
                }
                Job::Record(flush) => {
                    self.record(vec![flush], work, &mut buffer);
                    continue;
                }
            };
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
                    self.flush_for(FlushUser::Request(io), work, &mut buffer);
                }
            }
        }
    }

    /// Ends flushes that were successful. The thread is free after that.
    fn record(&self, flushes: Vec<Flush>, work: &dyn Work, buffer: &mut Buffer) {
        // Half of the time that is left, because the save fails if this ends too late.
        let left = flushes.iter().map(|flush| flush.done.time_left() / 2);
        let most = left.max().unwrap_or_default();
        work.record_content(buffer, most, &|| self.lock().closing);
        self.release();
        for flush in flushes {
            flush.end(&Ok(()));
        }
    }

    /// The thread is free. Call this before the end of the I/O, whose signal makes the device
    /// look for a free thread.
    fn release(&self) {
        self.busy.fetch_sub(1, Ordering::Release);
    }

    /// If another thread flushes, leaves the user to it. Otherwise, this thread flushes.
    fn flush_for(&self, user: FlushUser, work: &dyn Work, buffer: &mut Buffer) {
        let mut state = self.lock();
        if !state.flushing {
            state.flushing = true;
            drop(state);
            return self.flush(user, work, buffer);
        }
        // With the lock, so that [`Self::put_back_waiting`] finds it if somebody waits later.
        let put_back = match user {
            FlushUser::Request(io) if io.is_waited_for() => Some(io),
            user => {
                state.need_flush.push(user);
                None
            }
        };
        drop(state);
        self.release();
        match put_back {
            Some(io) => io.put_back(Written::Unknown),
            None => work.thread_is_free(),
        }
    }

    /// Puts back the requests that need the next flush, because somebody waits for the end of
    /// the I/O. The kernel does not have them, but the flush before theirs can take any time.
    fn put_back_waiting(&self) {
        let is_request = |user: &mut FlushUser| matches!(user, FlushUser::Request(_));
        let requests: Vec<_> = {
            let mut state = self.lock();
            state.need_flush.extract_if(.., is_request).collect()
        };
        put_back_requests(requests);
    }

    /// Flushes for a user, and then for those that came in the meantime, until there are no
    /// more. Each result is only for requests that were complete before the flush began.
    ///
    /// The thread also records the content for a save. It does so at the end, when others can flush
    /// again, so that a guest that has continued in the meantime does not wait for that.
    fn flush(&self, first: FlushUser, work: &dyn Work, buffer: &mut Buffer) {
        let mut successful = Vec::new();
        let mut users = vec![first];
        // The first request always ends, so that the guest makes progress however often the
        // device stops.
        let mut continues = true;
        while !users.is_empty() {
            let result = continues.then(|| work.flush());
            let ends: Vec<_> = users
                .into_iter()
                .map(|user| {
                    let used_len = match (&user, &result) {
                        (FlushUser::Request(io), Some(result)) => {
                            Some(work.reply(io, result.is_ok()))
                        }
                        _ => None,
                    };
                    (user, used_len)
                })
                .collect();
            let mut state = self.lock();
            users = std::mem::take(&mut state.need_flush);
            if users.is_empty() {
                // After the result was noted, for those that ask from now on.
                state.flushing = false;
                let is_save = |(user, _): &_| matches!(user, FlushUser::Save(_));
                if successful.is_empty()
                    && !(matches!(result, Some(Ok(()))) && ends.iter().any(is_save))
                {
                    self.release();
                }
            }
            drop(state);
            for (user, used_len) in ends {
                match (user, used_len) {
                    (FlushUser::Request(io), Some(used_len)) => {
                        io.finish(Written::Unknown, used_len);
                    }
                    (FlushUser::Request(io), None) => io.put_back(Written::Unknown),
                    (FlushUser::Save(flush), _) => match &result {
                        Some(Ok(())) => successful.push(flush),
                        Some(result) => flush.end(result),
                        // Not possible, because a flush for a save always goes on.
                        None => {}
                    },
                }
            }
            // They have waited for the flush of others, and only a reset or something similar
            // could put them back until now.
            continues = FlushUser::continue_all(&users);
            // Somebody can have begun to wait since they were taken. The flush of a save goes on
            // without them.
            if users.iter().any(|user| matches!(user, FlushUser::Save(_))) {
                let is_waited_for = |user: &mut FlushUser| matches!(user, FlushUser::Request(io) if io.is_waited_for());
                let requests: Vec<_> = users.extract_if(.., is_waited_for).collect();
                put_back_requests(requests);
            }
        }
        if !successful.is_empty() {
            self.record(successful, work, buffer);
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
pub(super) struct Pool(pub(super) Arc<Shared>);

impl Pool {
    /// The threads can only make the system calls for the disk `file`.
    pub(super) fn new(
        threads: usize,
        file: BorrowedFd<'_>,
        work: Arc<dyn Work>,
        vm: Option<KeepVm>,
    ) -> io::Result<Self> {
        let pool = Self::without_threads(threads);
        for _ in 0..threads {
            let shared = Arc::clone(&pool.0);
            let kept = Kept {
                work: Arc::clone(&work),
                _vm: vm.clone(),
            };
            // After an error, the drop of the pool ends the other threads.
            seccomp::spawn("disk", allowed(file), move || {
                // The whole value, not only the part that is used.
                let kept = kept;
                shared.run(&*kept.work);
            })?;
        }
        Ok(pool)
    }

    fn without_threads(threads: usize) -> Self {
        Self(Arc::new(Shared {
            threads,
            state: Mutex::default(),
            changed: Condvar::new(),
            busy: AtomicUsize::new(0),
        }))
    }

    /// As if none of the threads had run yet.
    #[cfg(test)]
    pub(super) fn idle_for_test(threads: usize) -> Self {
        Self::without_threads(threads)
    }

    /// Whether a thread is free, or will be in a moment. Only the caller of [`Self::start`]
    /// can change that to false.
    pub(super) fn has_free_thread(&self) -> bool {
        self.0.busy.load(Ordering::Acquire) < self.0.threads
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

    /// As [`Shared::put_back_waiting`].
    pub(super) fn put_back_waiting(&self) {
        self.0.put_back_waiting();
    }

    /// Passes a job to a thread. One must be free.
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
        let not_begun = jobs.into_iter().map(|job| match job {
            Job::Request { io, .. } => FlushUser::Request(io),
            Job::Flush(flush) | Job::Record(flush) => FlushUser::Save(flush),
        });
        for user in not_begun.chain(need_flush) {
            match user {
                FlushUser::Request(io) => io.put_back(Written::Unknown),
                FlushUser::Save(flush) => flush.vm_ended(),
            }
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

    /// Writes the ranges. Returns the number of bytes, which can be smaller.
    ///
    /// # Safety
    ///
    /// The ranges must be valid for reads until this returns.
    unsafe fn write(
        &self,
        file: BorrowedFd<'_>,
        ranges: &[libc::iovec],
        position: u64,
    ) -> io::Result<usize>;

    /// Makes everything survive a power failure that was written before.
    fn flush(&self, file: BorrowedFd<'_>) -> io::Result<()>;

    /// Makes the range read as zeros. With `unmap`, the host should free the space. Returns
    /// false if the host cannot do that without writing zeros.
    fn zero(&self, file: BorrowedFd<'_>, position: u64, len: u64, unmap: bool) -> io::Result<bool>;

    /// Tells the host that the content is not needed. Afterwards it can be anything. Returns
    /// false if the host cannot do that.
    fn discard(&self, file: BorrowedFd<'_>, position: u64, len: u64) -> io::Result<bool>;

    /// Whether a block that was discarded can read as anything, not only as zeros.
    fn loses_discarded(&self) -> bool {
        true
    }

    /// Reads whole units of the disk, to recognize its content.
    fn read_content(
        &self,
        file: BorrowedFd<'_>,
        mut buffer: &mut [u8],
        mut position: u64,
    ) -> io::Result<()> {
        while !buffer.is_empty() {
            let range = libc::iovec {
                iov_base: buffer.as_mut_ptr().cast(),
                iov_len: buffer.len(),
            };
            // SAFETY: the range is `buffer`.
            let count = unsafe { self.read(file, &[range], position) }?;
            if count >= buffer.len() {
                break;
            }
            // The next read has to be aligned, so it can repeat a part.
            let whole = count - count % Buffer::ALIGNMENT as usize;
            if whole == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            buffer = &mut buffer[whole..];
            position += whole as u64;
        }
        Ok(())
    }

    /// The device has passed a request to a thread and will look for the next one.
    #[cfg(test)]
    fn request_begun(&self) {}
}
