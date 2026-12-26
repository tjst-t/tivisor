//! The serial port for a client (6.6 in `docs/spec/02-management-api/02-vmm-socket.md`).
//!
//! The guest never waits for the client. Its output goes into a buffer with the last bytes, and the
//! client only has a position in it. The input waits in another small buffer until the guest reads
//! it. The thread `console` passes it on, because that needs the locks of the UART, for which the
//! thread `api` must not wait.
//!
//! Only one client at a time has the serial port. [`Grant`] says which one.

use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use std::{fmt, io};

use crate::seccomp::{self, Allowed};
use crate::serial::SerialInput;
use crate::virtio::Signal;

/// How much of the output is kept for clients that come later or are slow.
pub(super) const KEPT: usize = 64 << 10;
/// Where a client continues that was too slow. With the oldest output, it would be too slow again
/// at once.
pub(super) const AFTER_LOSS: usize = 32 << 10;
/// How much a connection takes at once.
pub(super) const PART: usize = 16 << 10;
/// How much input can wait for the guest.
pub(super) const INPUT: usize = 4 << 10;
/// How much the guest gets at once, which is also what its UART can take.
const PIECE: usize = 16;
/// How long the thread waits for the guest before it looks whether the input is still wanted.
const PATIENCE: Duration = Duration::from_secs(1);

/// What the old client gets when another one takes over.
pub(super) const TAKEN_OVER: &[u8] =
    b"\x18\r\n[tivisor: another client has taken over the console]\r\n";

/// The text in place of the output that was lost. The first byte lets a terminal forget a sequence
/// that has lost its end.
pub(super) fn missing(count: u64) -> String {
    format!("\x18\r\n[tivisor: {count} bytes of the output are missing here]\r\n")
}

/// The host's side of the serial port. All copies are the same one.
#[derive(Clone)]
pub struct Console(Arc<Shared>);

struct Shared {
    /// Nobody takes another lock or makes a system call with this one, because a vCPU waits for it.
    output: Mutex<Output>,
    line: Mutex<Line>,
    /// There is input, or the thread has to end.
    changed: Condvar,
    input: SerialInput,
}

struct Output {
    /// A ring. The byte with the number `n` is at `n % KEPT`.
    data: Box<[u8]>,
    /// How many bytes there were.
    end: u64,
    /// Nothing follows, because it is decided how the process ends.
    is_over: bool,
    /// The server wants to know when there is more.
    is_awaited: bool,
    server: Option<Signal>,
}

#[derive(Default)]
struct Line {
    /// The number of the client that has the serial port.
    current: Option<u64>,
    /// The last number that a client has got.
    last: u64,
    /// Of the current client.
    input: VecDeque<u8>,
    /// The server wants to know when there is room.
    wants_room: bool,
    /// The thread has ended because of a defect.
    has_failed: bool,
    /// The thread has to end.
    is_closed: bool,
    server: Option<Signal>,
    /// The next piece of input is a defect.
    #[cfg(test)]
    panics: bool,
}

/// Why a client cannot have the serial port.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Unavailable {
    /// Another one has it.
    InUse,
    /// The thread for the input has ended because of a defect.
    Failed,
}

/// Whether a client still has the serial port.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Holds {
    Yes,
    /// Another one has it.
    TakenOver,
    Failed,
}

/// What [`Grant::read`] has found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Read {
    Data,
    /// The server gets a signal when there is more.
    Nothing,
    /// There will not be any more.
    End,
}

impl fmt::Debug for Console {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Console").finish_non_exhaustive()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Console {
    /// One that sends its input to this end of the line.
    pub fn new(input: SerialInput) -> Self {
        Self(Arc::new(Shared {
            output: Mutex::new(Output {
                data: vec![0; KEPT].into(),
                end: 0,
                is_over: false,
                is_awaited: false,
                server: None,
            }),
            line: Mutex::default(),
            changed: Condvar::new(),
            input,
        }))
    }

    /// Where the input goes.
    pub fn input(&self) -> &SerialInput {
        &self.0.input
    }

    /// Adds output of the guest. Never waits for a client. The UART can be locked.
    pub fn add_output(&self, data: &[u8]) {
        let server = {
            let mut output = lock(&self.0.output);
            if data.is_empty() || output.is_over {
                return;
            }
            // Of more than the ring, only the last part stays.
            let skipped = data.len().saturating_sub(KEPT);
            let data = &data[skipped..];
            let start = ((output.end + skipped as u64) % KEPT as u64) as usize;
            let (first, second) = data.split_at(data.len().min(KEPT - start));
            output.data[start..][..first.len()].copy_from_slice(first);
            output.data[..second.len()].copy_from_slice(second);
            output.end += (skipped + data.len()) as u64;
            match std::mem::take(&mut output.is_awaited) {
                true => output.server.clone(),
                false => None,
            }
        };
        if let Some(server) = server {
            server.send();
        }
    }

    /// It is decided how the process ends. The clients get the output until now, and later output is
    /// not for them.
    pub fn end(&self) {
        let server = {
            let mut output = lock(&self.0.output);
            output.is_over = true;
            output.server.clone()
        };
        if let Some(server) = server {
            server.send();
        }
    }

    /// Starts the thread for the input. It ends soon after the result is dropped. The signal is for
    /// whoever serves the clients.
    pub(super) fn start(&self, server: Signal) -> io::Result<Running> {
        let running = Running(self.clone());
        lock(&self.0.output).server = Some(server.clone());
        lock(&self.0.line).server = Some(server);
        let console = self.clone();
        seccomp::spawn("console", allowed(), move || {
            // The panic hook tells the reason. The VM and the other requests go on.
            if catch_unwind(AssertUnwindSafe(|| console.pass_input())).is_err() {
                console.fail();
            }
        })?;
        Ok(running)
    }

    fn pass_input(&self) {
        while let Some((client, piece, length)) = self.next_piece() {
            // Without the lock, because the UART can be locked by a vCPU that waits for the output.
            let taken = self.0.input.send(&piece[..length]);
            if taken == 0 {
                self.0.input.wait(PATIENCE);
                // The input can be another one by now.
                continue;
            }
            self.remove(client, taken);
        }
    }

    /// Waits for input. Returns whose it is, and how much of the piece is used. `None` if the thread
    /// has to end.
    pub(super) fn next_piece(&self) -> Option<(Option<u64>, [u8; PIECE], usize)> {
        let mut line = lock(&self.0.line);
        while line.input.is_empty() && !line.is_closed {
            let changed = self.0.changed.wait(line);
            line = changed.unwrap_or_else(PoisonError::into_inner);
        }
        if line.is_closed {
            return None;
        }
        #[cfg(test)]
        assert!(!line.panics, "as the test wants");
        let mut piece = [0; PIECE];
        let mut length = 0;
        for (to, byte) in piece.iter_mut().zip(&line.input) {
            *to = *byte;
            length += 1;
        }
        Some((line.current, piece, length))
    }

    /// The guest has got this much input of that client. Now it may be another one, whose input must
    /// stay.
    pub(super) fn remove(&self, client: Option<u64>, count: usize) {
        let server = {
            let mut line = lock(&self.0.line);
            if line.current != client {
                return;
            }
            line.input.drain(..count);
            // Not after each piece, or the server would have to run for each.
            let has_room = line.wants_room && line.input.len() <= INPUT / 2;
            line.wants_room &= !has_room;
            line.server.clone().filter(|_| has_room)
        };
        if let Some(server) = server {
            server.send();
        }
    }

    #[cfg(test)]
    pub(super) fn panic_at_next_piece(&self) {
        lock(&self.0.line).panics = true;
    }

    fn fail(&self) {
        let server = {
            let mut line = lock(&self.0.line);
            line.has_failed = true;
            line.current = None;
            line.input.clear();
            line.server.clone()
        };
        if let Some(server) = server {
            server.send();
        }
    }

    /// Whether a client could have the serial port now.
    pub(super) fn check(&self, take_over: bool) -> Result<(), Unavailable> {
        lock(&self.0.line).check(take_over)
    }

    /// Gives a client the serial port, with this much of the last output. The one that had it before
    /// loses it, with the input that the guest has not got yet.
    pub(super) fn grant(&self, take_over: bool, recent: u64) -> Result<Grant, Unavailable> {
        let number = {
            let mut line = lock(&self.0.line);
            line.check(take_over)?;
            line.last += 1;
            line.current = Some(line.last);
            line.input.clear();
            line.wants_room = false;
            line.last
        };
        let end = lock(&self.0.output).end;
        Ok(Grant {
            console: self.clone(),
            number,
            position: end - recent.min(KEPT as u64).min(end),
        })
    }

    pub(super) fn is_over(&self) -> bool {
        lock(&self.0.output).is_over
    }
}

impl Line {
    fn check(&self, take_over: bool) -> Result<(), Unavailable> {
        if self.has_failed {
            return Err(Unavailable::Failed);
        }
        match self.current {
            Some(_) if !take_over => Err(Unavailable::InUse),
            _ => Ok(()),
        }
    }
}

/// The system calls of the thread `console`.
pub(crate) fn allowed() -> Allowed {
    let mut allowed = Allowed::common();
    allowed.add_serial_input();
    allowed
}

/// The thread `console` ends when this is dropped.
pub(super) struct Running(Console);

impl Drop for Running {
    fn drop(&mut self) {
        lock(&self.0.0.line).is_closed = true;
        self.0.0.changed.notify_all();
    }
}

/// A client has, or had, the serial port. When this is dropped, the next one can have it. So it does
/// not matter where the connection ends, even before its reply.
#[derive(Debug)]
pub(super) struct Grant {
    console: Console,
    /// Every client has another one.
    number: u64,
    /// The next byte of the output for this client.
    position: u64,
}

impl Grant {
    pub(super) fn holds(&self) -> Holds {
        let line = lock(&self.console.0.line);
        match line.current {
            _ if line.has_failed => Holds::Failed,
            Some(number) if number == self.number => Holds::Yes,
            _ => Holds::TakenOver,
        }
    }

    /// Whether it is decided how the process ends.
    pub(super) fn is_over(&self) -> bool {
        self.console.is_over()
    }

    /// Adds the next part of the output to `to`, which is empty.
    pub(super) fn read(&mut self, to: &mut Vec<u8>) -> Read {
        // Before the lock, because this can be a system call.
        to.reserve(PART);
        let before = self.position;
        {
            let mut output = lock(&self.console.0.output);
            if self.position == output.end {
                output.is_awaited = !output.is_over;
                return match output.is_over {
                    true => Read::End,
                    false => Read::Nothing,
                };
            }
            if output.end - self.position > KEPT as u64 {
                self.position = output.end - AFTER_LOSS as u64;
            }
            let length = (output.end - self.position).min(PART as u64) as usize;
            let start = (self.position % KEPT as u64) as usize;
            let first = length.min(KEPT - start);
            to.extend_from_slice(&output.data[start..][..first]);
            to.extend_from_slice(&output.data[..length - first]);
        }
        let lost = self.position - before;
        self.position += to.len() as u64;
        if lost > 0 {
            to.splice(..0, missing(lost).into_bytes());
        }
        Read::Data
    }

    /// How much more input can wait for the guest. If it is none, the server gets a signal when there
    /// is room again.
    pub(super) fn room(&self) -> usize {
        let mut line = lock(&self.console.0.line);
        let room = INPUT - line.input.len();
        line.wants_room = room == 0;
        room
    }

    /// Adds input for the guest, and returns how much there was room for.
    pub(super) fn send(&self, data: &[u8]) -> usize {
        let count = {
            let mut line = lock(&self.console.0.line);
            if line.current != Some(self.number) {
                return 0;
            }
            let count = data.len().min(INPUT - line.input.len());
            line.input.extend(&data[..count]);
            count
        };
        self.console.0.changed.notify_all();
        count
    }
}

impl Drop for Grant {
    fn drop(&mut self) {
        let mut line = lock(&self.console.0.line);
        if line.current == Some(self.number) {
            line.current = None;
            line.input.clear();
            line.wants_room = false;
        }
    }
}
