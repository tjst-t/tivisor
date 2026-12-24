//! The threads that make the slow system calls of a disk (D-35, D-36).

use std::collections::VecDeque;
use std::fmt;
use std::io;
use std::os::fd::BorrowedFd;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use super::super::in_flight::IoInFlight;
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
}

struct State {
    jobs: VecDeque<Job>,
    closing: bool,
}

struct Shared {
    state: Mutex<State>,
    changed: Condvar,
    /// Requests that were given to the threads and have not ended.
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

    fn run(&self, execute: &Execute) {
        // Without the memory, only a request that needs it fails.
        let mut buffer = Buffer::new();
        while let Some(Job { mut io, durable }) = self.next() {
            // A panic ends this thread and leaves the request in flight, because nobody knows
            // what the kernel does with its RAM (D-35). It then stays among the busy ones.
            let end = execute(&mut io, durable, &mut buffer);
            // Before the end of the I/O, whose signal makes the device look for a free thread.
            self.busy.fetch_sub(1, Ordering::Release);
            match end {
                End::Finished(used_len) => io.finish(Written::Unknown, used_len),
                End::PutBack => io.put_back(Written::Unknown),
            }
        }
    }
}

/// Does the I/O of a request and writes everything that the guest gets.
type Execute = dyn Fn(&mut IoInFlight, bool, &mut Buffer) -> End + Send + Sync;

/// The threads of one disk in one VM.
///
/// The drop does not wait for I/O (D-37). Threads that still wait for the kernel end after
/// that. They keep nothing of the VM but the request.
pub(super) struct Pool(Arc<Shared>);

impl Pool {
    /// The threads can only make the system calls in `allowed`.
    pub(super) fn new(
        allowed: Allowed,
        execute: impl Fn(&mut IoInFlight, bool, &mut Buffer) -> End + Send + Sync + 'static,
    ) -> io::Result<Self> {
        let pool = Self(Arc::new(Shared {
            state: Mutex::new(State {
                jobs: VecDeque::new(),
                closing: false,
            }),
            changed: Condvar::new(),
            busy: AtomicUsize::new(0),
        }));
        let execute: Arc<Execute> = Arc::new(execute);
        for _ in 0..THREADS {
            let shared = Arc::clone(&pool.0);
            let execute = Arc::clone(&execute);
            // After an error, the drop of the pool ends the other threads.
            seccomp::spawn("disk", allowed.clone(), move || shared.run(&*execute))?;
        }
        Ok(pool)
    }

    /// Whether a thread is free, or will be in a moment. Only the caller of [`Self::start`]
    /// can change that to false.
    pub(super) fn has_free_thread(&self) -> bool {
        self.0.busy.load(Ordering::Acquire) < THREADS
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
        let jobs = {
            let mut state = self.0.lock();
            state.closing = true;
            std::mem::take(&mut state.jobs)
        };
        self.0.changed.notify_all();
        // The kernel never got these. Whoever waits for the end of the I/O must not wait for
        // them, and the guest got no result.
        for job in jobs {
            job.io.put_back(Written::Ranges(&[]));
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
}
