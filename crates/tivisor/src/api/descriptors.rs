//! Closes what a client has sent, or has not taken back.
//!
//! A descriptor can be of any file. Closing it can take as long as its file system wants, so
//! only the thread `api-close` does that. [`Descriptor`] ensures it whatever happens.

use std::fs::File;
use std::io;
use std::os::fd::OwnedFd;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Sender};

use crate::seccomp::{self, Allowed};

/// How many descriptors there can be, from when they are received until they are closed. It includes
/// the connections that the thread has to close.
pub(super) const MAX_KEPT: usize = 64;

/// The thread that closes descriptors. It ends when nobody has a copy of this any more.
#[derive(Debug, Clone)]
pub(super) struct Closer {
    queue: Sender<OwnedFd>,
    /// Those that somebody has, those in the queue, and the one that is being closed.
    count: Arc<AtomicUsize>,
}

/// The system calls of the thread `api-close`. It only waits and closes, for which everything has
/// the calls.
pub(super) fn allowed() -> Allowed {
    Allowed::common().always()
}

impl Closer {
    pub(super) fn new() -> io::Result<Self> {
        Self::with(drop)
    }

    fn with(close: impl Fn(OwnedFd) + Send + 'static) -> io::Result<Self> {
        let (queue, descriptors) = mpsc::channel::<OwnedFd>();
        let count = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&count);
        seccomp::spawn("api-close", allowed(), move || {
            for descriptor in descriptors {
                close(descriptor);
                // Not earlier, because this one can take long.
                counter.fetch_sub(1, Ordering::Release);
            }
        })?;
        Ok(Self { queue, count })
    }

    /// Whether there can be so many more. Only the thread `api` adds some, so nobody else can take the
    /// room that it has found.
    pub(super) fn has_room(&self, more: usize) -> bool {
        self.count.load(Ordering::Acquire) + more <= MAX_KEPT
    }

    /// The thread closes the file when the result is dropped. It counts from now on.
    pub(super) fn keep(&self, file: OwnedFd) -> Descriptor {
        self.count.fetch_add(1, Ordering::Relaxed);
        Descriptor {
            file: Some(file.into()),
            closer: self.clone(),
        }
    }

    /// Without a thread. The descriptors stay in the queue that this returns.
    #[cfg(test)]
    pub(super) fn stuck() -> (Self, mpsc::Receiver<OwnedFd>) {
        let (queue, descriptors) = mpsc::channel();
        let count = Arc::default();
        (Self { queue, count }, descriptors)
    }

    /// As if the thread had closed so many of those that it has got.
    #[cfg(test)]
    pub(super) fn make_room(&self, closed: usize) {
        self.count.fetch_sub(closed, Ordering::Release);
    }
}

/// A descriptor from a client. When it is dropped, [`Closer`] closes it.
#[derive(Debug)]
pub(super) struct Descriptor {
    /// Only `None` while this is dropped.
    file: Option<File>,
    closer: Closer,
}

impl Descriptor {
    /// It can be anything that has a descriptor, so whoever uses it checks it first.
    pub(super) fn file(&self) -> &File {
        self.file.as_ref().expect("only the drop takes it")
    }
}

impl Drop for Descriptor {
    fn drop(&mut self) {
        if let Some(file) = self.file.take() {
            // The thread only ends early if it has a defect. Then this closes the descriptor.
            if self.closer.queue.send(file.into()).is_err() {
                self.closer.count.fetch_sub(1, Ordering::Release);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    const TIMEOUT: Duration = Duration::from_secs(30);

    fn file() -> OwnedFd {
        File::open("/dev/null").unwrap().into()
    }

    #[test]
    fn a_file_counts_until_it_is_closed() {
        let (begins, begun) = mpsc::channel();
        let (go_on, waits) = mpsc::channel();
        let closer = Closer::with(move |file| {
            begins.send(()).unwrap();
            waits.recv().unwrap();
            drop(file);
        })
        .unwrap();
        let kept = [(); MAX_KEPT].map(|()| closer.keep(file()));
        assert!(!closer.has_room(1));
        drop(kept);
        for closed in 0..MAX_KEPT {
            begun.recv_timeout(TIMEOUT).unwrap();
            // The one before is closed, and this one is not.
            assert!(closer.has_room(closed));
            assert!(!closer.has_room(closed + 1));
            go_on.send(()).unwrap();
        }
        let start = Instant::now();
        while !closer.has_room(MAX_KEPT) {
            assert!(start.elapsed() < TIMEOUT);
            std::thread::yield_now();
        }
    }

    /// Otherwise there would be no room for new connections any more, although nothing is open.
    #[test]
    fn without_the_thread_a_file_does_not_count_for_ever() {
        let (closer, ends) = Closer::stuck();
        drop(ends);
        for _ in 0..2 {
            let kept = [(); MAX_KEPT].map(|()| closer.keep(file()));
            assert!(!closer.has_room(1));
            drop(kept);
            assert!(closer.has_room(MAX_KEPT));
        }
    }
}
