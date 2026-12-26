//! What the host sends to the guest through a UART.

use std::fmt;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// The receiver of a UART.
pub(super) trait Receiver: Send + Sync {
    /// Takes the first bytes, and returns how many.
    fn receive(&self, data: &[u8]) -> usize;
    /// Whether [`Self::receive`] would take a byte now. If not, the UART calls
    /// [`SerialInput::wake`] as soon as it would.
    fn accepts_or_wakes(&self) -> bool;
    /// Ends one stop of the input.
    fn continue_input(&self);
}

/// How long a line with 115200 baud needs for a byte, which has 10 bits with those for the start
/// and the end. Linux keeps what a program has not read yet, but loses bytes if the line is faster
/// than the program for long.
const BYTE_TIME: Duration = Duration::from_nanos(10 * 1_000_000_000 / 115_200);

struct Shared {
    byte_time: Duration,
    line: Mutex<Line>,
    changed: Condvar,
}

#[derive(Default)]
struct Line {
    receiver: Option<Arc<dyn Receiver>>,
    /// When the line has sent the last bytes. The UART got them at the start of that time.
    free_at: Option<Instant>,
}

impl Line {
    /// How long the line is still busy.
    fn busy(&self) -> Duration {
        let free_at = self.free_at;
        free_at.map_or(Duration::ZERO, |t| {
            t.saturating_duration_since(Instant::now())
        })
    }
}

/// The end of the line of a UART that is at the host. Clones are the same end.
///
/// The UART itself is the only buffer, which has 16 bytes. What it does not take stays with the
/// caller, so a guest that never reads needs no memory and nobody has to wait for it. A byte that
/// was taken is part of a saved state.
///
/// The bytes are as fast as on a line with 115200 baud. Up to 16 of them do not have to wait if
/// nothing was sent just before.
///
/// After a reset, the UART of the next VM takes this over
/// ([`Config::serial_input`](crate::machine::Config::serial_input)). Bytes that the last VM had not
/// read are lost, as in a real machine.
///
/// The output of the UART must not use this, nor wait for somebody who does (see
/// [`Serial`](super::Serial)).
///
/// [`Self::send`] interrupts the guest. A thread with a list of allowed system calls needs those of
/// [`Allowed::add_serial_input`](crate::seccomp::Allowed::add_serial_input).
#[derive(Clone)]
pub struct SerialInput(Arc<Shared>);

impl fmt::Debug for SerialInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SerialInput").finish_non_exhaustive()
    }
}

impl Default for SerialInput {
    fn default() -> Self {
        Self::new()
    }
}

impl SerialInput {
    /// An end that is not connected yet.
    pub fn new() -> Self {
        Self::with_byte_time(BYTE_TIME)
    }

    pub(super) fn with_byte_time(byte_time: Duration) -> Self {
        Self(Arc::new(Shared {
            byte_time,
            line: Mutex::default(),
            changed: Condvar::new(),
        }))
    }

    /// Gives the first bytes to the guest, and returns how many. It can be none: if the line is
    /// busy, or if the guest has not read the last ones, tests its UART, is being saved, or does
    /// not exist now. This never waits. The rest can be sent after [`Self::wait`].
    pub fn send(&self, data: &[u8]) -> usize {
        let mut line = self.lock();
        if !line.busy().is_zero() {
            return 0;
        }
        let taken = line.receiver.as_ref().map_or(0, |r| r.receive(data));
        // The UART takes only a few bytes at once.
        line.free_at = Some(Instant::now() + self.0.byte_time * taken as u32);
        taken
    }

    /// Waits until [`Self::send`] takes at least one byte. Returns false if that did not happen in
    /// time. Even after true, `send` can take none: the guest, a save, the end of the VM or another
    /// thread that sends can come first. Then this has to be called again.
    ///
    /// If the VM ends and no other follows, only the timeout ends this, so it should be short enough
    /// to look at the state of the VM in between.
    pub fn wait(&self, timeout: Duration) -> bool {
        let start = Instant::now();
        let mut line = self.lock();
        loop {
            let accepts = line.receiver.as_ref().is_some_and(|r| r.accepts_or_wakes());
            let busy = line.busy();
            if accepts && busy.is_zero() {
                return true;
            }
            let left = timeout.saturating_sub(start.elapsed());
            if left.is_zero() {
                return false;
            }
            let time = if accepts { left.min(busy) } else { left };
            let result = self.0.changed.wait_timeout(line, time);
            line = result.unwrap_or_else(PoisonError::into_inner).0;
        }
    }

    // While this is locked, the UART can be locked too, but not the other way round. The receiver
    // never leaves the lock, so the last reference to a VM is never dropped on the thread that
    // sends.
    fn lock(&self) -> MutexGuard<'_, Line> {
        self.0.line.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn is_same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    pub(super) fn connect(&self, receiver: Arc<dyn Receiver>) {
        let before = self.lock().receiver.replace(receiver);
        drop(before);
        self.0.changed.notify_all();
    }

    /// Has no effect if another UART is connected by now.
    pub(super) fn disconnect<T: ?Sized>(&self, receiver: &Arc<T>) {
        let is_it =
            |r: &mut Arc<dyn Receiver>| std::ptr::addr_eq(Arc::as_ptr(r), Arc::as_ptr(receiver));
        let before = self.lock().receiver.take_if(is_it);
        drop(before);
    }

    /// The receiver accepts bytes again.
    pub(super) fn wake(&self) {
        // Whoever has just seen that it does not must be waiting by now.
        drop(self.lock());
        self.0.changed.notify_all();
    }
}

/// The other end of a line without a UART.
#[cfg(test)]
pub(crate) struct TestEnd {
    /// What it has taken, and how much more it takes.
    state: Mutex<(Vec<u8>, usize)>,
    changed: Condvar,
}

#[cfg(test)]
impl TestEnd {
    /// The line has no speed. The end takes `room` bytes until [`Self::take_more`].
    pub(crate) fn connected(room: usize) -> (SerialInput, Arc<Self>) {
        let input = SerialInput::with_byte_time(Duration::ZERO);
        let end = Arc::new(Self {
            state: Mutex::new((Vec::new(), room)),
            changed: Condvar::new(),
        });
        input.connect(Arc::<Self>::clone(&end));
        (input, end)
    }

    pub(crate) fn take_more(&self, input: &SerialInput, room: usize) {
        self.state.lock().unwrap().1 += room;
        input.wake();
    }

    /// Waits until it has taken this much, and returns all of it.
    #[track_caller]
    pub(crate) fn wait_for(&self, count: usize) -> Vec<u8> {
        let state = self.state.lock().unwrap();
        let timeout = Duration::from_secs(600);
        let has_less = |state: &mut (Vec<u8>, usize)| state.0.len() < count;
        let (state, result) = self
            .changed
            .wait_timeout_while(state, timeout, has_less)
            .unwrap();
        assert!(!result.timed_out(), "{} of {count}", state.0.len());
        state.0.clone()
    }
}

#[cfg(test)]
impl Receiver for TestEnd {
    fn receive(&self, data: &[u8]) -> usize {
        let mut state = self.state.lock().unwrap();
        let count = data.len().min(state.1);
        state.0.extend(&data[..count]);
        state.1 -= count;
        self.changed.notify_all();
        count
    }

    fn accepts_or_wakes(&self) -> bool {
        self.state.lock().unwrap().1 > 0
    }

    fn continue_input(&self) {}
}
