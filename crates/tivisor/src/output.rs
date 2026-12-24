//! Output of the process that never makes the VM wait.

use std::io::{self, ErrorKind, Write};
use std::os::fd::{AsFd, AsRawFd};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

/// Bytes that can wait until the receiver takes them. The guest decides how much it sends,
/// so there must be a limit (S-G3).
const LIMIT: usize = 256 << 10;
/// Bytes that are written at once.
const PIECE: usize = 4096;

/// How the bytes are written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// Without a change.
    Raw,
    /// Safe for a terminal. See [`Escaper`].
    Escaped,
}

#[derive(Default)]
struct State {
    waiting: Vec<u8>,
    /// Bytes that the thread has taken and not written yet.
    writing: usize,
    lost: u64,
    overflowed: bool,
    failed: bool,
}

struct Shared {
    state: Mutex<State>,
    changed: Condvar,
    /// Receives a warning when bytes are lost for the first time.
    warnings: Option<Output>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Bytes that a thread of its own writes to a file, a pipe or a terminal.
///
/// Writing here never waits and never fails. What the receiver does not take in time or
/// refuses is lost and counted.
#[derive(Clone)]
pub struct Output(Arc<Shared>);

impl Output {
    /// Starts the thread. It ends with the process, because nothing can end a write to a
    /// pipe that nobody reads.
    pub fn new(
        mut receiver: impl Write + AsFd + Send + 'static,
        format: Format,
        warnings: Option<Output>,
    ) -> io::Result<Self> {
        let shared = Arc::new(Shared {
            state: Mutex::default(),
            changed: Condvar::new(),
            warnings,
        });
        let output = Self(Arc::clone(&shared));
        thread::Builder::new()
            .name("output".into())
            .spawn(move || {
                let mut escaper = Escaper::default();
                loop {
                    let mut state = shared.lock();
                    while state.waiting.is_empty() {
                        let result = shared.changed.wait(state);
                        state = result.unwrap_or_else(PoisonError::into_inner);
                    }
                    let taken = std::mem::take(&mut state.waiting);
                    state.writing = taken.len();
                    drop(state);
                    for piece in taken.chunks(PIECE) {
                        let result = match format {
                            Format::Raw => write(&mut receiver, piece),
                            Format::Escaped => write(&mut receiver, &escaper.escape(piece)),
                        };
                        shared.written(piece.len(), result);
                    }
                }
            })?;
        Ok(output)
    }

    /// Adds a message of TiVisor.
    pub fn message(&self, text: &str) {
        self.push(crate::message(text).as_bytes());
    }

    fn push(&self, data: &[u8]) {
        let mut state = self.0.lock();
        // The thread only waits while nothing is here. The guest sends single bytes, so a
        // system call for each would be slow.
        let wake = state.waiting.is_empty();
        let room = LIMIT.saturating_sub(state.waiting.len() + state.writing);
        let (fits, rest) = data.split_at(room.min(data.len()));
        state.waiting.extend(fits);
        state.lost += rest.len() as u64;
        let warn = !rest.is_empty() && !std::mem::replace(&mut state.overflowed, true);
        drop(state);
        if wake {
            self.0.changed.notify_all();
        }
        if warn && let Some(warnings) = &self.0.warnings {
            warnings.message(
                "warning: nobody reads the output of the guest fast enough; the VM continues, \
                 and some output is lost",
            );
        }
    }

    /// Waits until everything is written, but not longer than `timeout`. Returns how many
    /// bytes were lost, with those that are still not written.
    pub fn finish(&self, timeout: Duration) -> u64 {
        let state = self.0.lock();
        let unfinished = |s: &mut State| !s.waiting.is_empty() || s.writing > 0;
        let result = self
            .0
            .changed
            .wait_timeout_while(state, timeout, unfinished);
        let state = result.unwrap_or_else(PoisonError::into_inner).0;
        state.lost + (state.waiting.len() + state.writing) as u64
    }
}

impl Write for Output {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.push(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Shared {
    /// Records the result for a piece.
    fn written(&self, len: usize, result: Result<(), (usize, io::Error)>) {
        let mut state = self.lock();
        state.writing -= len;
        let mut warning = None;
        if let Err((lost, e)) = result {
            state.lost += lost as u64;
            if !std::mem::replace(&mut state.failed, true) {
                warning = Some(e);
            }
        }
        // First the warning, so that it is there when `finish` returns.
        if let (Some(e), Some(warnings)) = (warning, &self.warnings) {
            warnings.message(&format!(
                "warning: cannot write the output of the guest: {e}; the VM continues, and \
                 output is lost while this lasts"
            ));
        }
        drop(state);
        self.changed.notify_all();
    }
}

/// Writes everything. After an error, returns how many bytes were not written.
fn write(receiver: &mut (impl Write + AsFd), data: &[u8]) -> Result<(), (usize, io::Error)> {
    let mut rest = data;
    while !rest.is_empty() {
        match receiver.write(rest) {
            Ok(0) => return Err((rest.len(), ErrorKind::WriteZero.into())),
            Ok(n) => rest = &rest[n..],
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            // Another process that uses the same pipe or terminal can cause this.
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                let mut request = libc::pollfd {
                    fd: receiver.as_fd().as_raw_fd(),
                    events: libc::POLLOUT,
                    revents: 0,
                };
                // SAFETY: `request` is one valid element. If this fails, the next write
                // finds out more.
                unsafe { libc::poll(&mut request, 1, -1) };
            }
            Err(e) => return Err((rest.len(), e)),
        }
    }
    Ok(())
}

/// Makes the output of the guest safe for a terminal, in the notation of `cat -v`.
///
/// With control sequences, a guest could change the settings of the terminal or the
/// clipboard, or make the terminal type an answer into the shell of the user. Some
/// terminals also accept them as characters above 0x7f, so those are escaped too. A
/// backspace, or a carriage return that does not end a line, would let it write over what
/// is there already, for example a message of TiVisor.
#[derive(Default)]
struct Escaper {
    /// The last byte was a carriage return, and only the next one tells what it means. At
    /// the end of all output, it is never shown.
    carriage_return: bool,
}

impl Escaper {
    /// The next part of the output.
    fn escape(&mut self, data: &[u8]) -> Vec<u8> {
        let mut text = Vec::with_capacity(data.len());
        for &byte in data {
            if std::mem::take(&mut self.carriage_return) {
                text.extend(if byte == b'\n' { &b"\r"[..] } else { b"^M" });
            }
            match byte {
                b'\r' => {
                    self.carriage_return = true;
                    continue;
                }
                b'\n' | b'\t' => {
                    text.push(byte);
                    continue;
                }
                0x80.. => text.extend(b"M-"),
                _ => {}
            }
            let low = byte & 0x7f;
            if low < 0x20 || low == 0x7f {
                text.extend([b'^', low ^ 0x40]);
            } else {
                text.push(low);
            }
        }
        text
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use super::*;

    const SOON: Duration = Duration::from_millis(50);
    const TIMEOUT: Duration = Duration::from_secs(120);

    #[test]
    fn a_terminal_gets_no_control_characters() {
        let all: Vec<u8> = (0..=255).collect();
        for byte in Escaper::default().escape(&all) {
            assert!(matches!(byte, b' '..=b'~' | b'\n' | b'\t'));
        }
        let text = b"ok\r\n\x1b]0;x\x07 \x7f \x9b \xc3\xa9";
        let expected = b"ok\r\n^[]0;x^G ^? M-^[ M-CM-)";
        assert_eq!(Escaper::default().escape(text), expected);
    }

    /// However the output is divided into parts.
    #[test]
    fn a_guest_cannot_write_over_a_line() {
        for (text, expected) in [
            (&b"abc\x08\x08x"[..], &b"abc^H^Hx"[..]),
            (b"one\rtwo", b"one^Mtwo"),
            (b"one\r\ntwo", b"one\r\ntwo"),
            (b"one\r\r\ntwo\r\t", b"one^M\r\ntwo^M\t"),
            (b"\r\x8d\r\xff", b"^MM-^M^MM-^?"),
        ] {
            for first in 0..=text.len() {
                for second in first..=text.len() {
                    let mut escaper = Escaper::default();
                    let parts = [&text[..first], &text[first..second], &text[second..]];
                    let result = parts.map(|part| escaper.escape(part)).concat();
                    assert_eq!(result, expected, "{first} {second}");
                }
            }
        }
    }

    #[test]
    fn a_receiver_that_does_not_read_costs_only_output() {
        let (receiver, mut reader) = io::pipe().map(|(r, w)| (w, r)).unwrap();
        let (messages, mut warnings) = io::pipe().map(|(r, w)| (w, r)).unwrap();
        let messages = Output::new(messages, Format::Raw, None).unwrap();
        let mut output = Output::new(receiver, Format::Raw, Some(messages.clone())).unwrap();
        let data: Vec<u8> = (0..3 * LIMIT).map(|i| (i % 251) as u8).collect();
        for part in data.chunks(1000) {
            output.write_all(part).unwrap();
        }
        assert!(output.finish(SOON) >= (data.len() - LIMIT - (1 << 17)) as u64);

        // When it reads again, everything that was kept arrives.
        let reading = thread::spawn(move || {
            let mut received = Vec::new();
            reader
                .by_ref()
                .take(LIMIT as u64)
                .read_to_end(&mut received)?;
            // Keeps the rest of the pipe empty.
            thread::spawn(move || io::copy(&mut reader, &mut io::sink()));
            io::Result::Ok(received)
        });
        let lost = output.finish(TIMEOUT);
        assert!(lost < (data.len() - LIMIT + 1) as u64 && lost > LIMIT as u64);
        assert_eq!(reading.join().unwrap().unwrap(), data[..LIMIT]);

        // There is only one warning.
        assert_eq!(messages.finish(TIMEOUT), 0);
        let mut text = [0; 4096];
        let len = warnings.read(&mut text).unwrap();
        let text = String::from_utf8_lossy(&text[..len]);
        assert_eq!(text.matches("warning:").count(), 1, "{text}");
    }

    #[test]
    fn a_receiver_that_is_gone_costs_only_output() {
        let (reader, receiver) = io::pipe().unwrap();
        drop(reader);
        let output = Output::new(receiver, Format::Raw, None).unwrap();
        output.push(b"one\n");
        assert_eq!(output.finish(TIMEOUT), 4);
        output.push(b"two\n");
        assert_eq!(output.finish(TIMEOUT), 8);
    }

    #[test]
    fn a_receiver_that_is_not_ready_is_not_an_error() {
        let (mut reader, receiver) = io::pipe().unwrap();
        // SAFETY: the call has no memory operand.
        let result = unsafe { libc::fcntl(receiver.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) };
        assert_eq!(result, 0);
        let mut output = Output::new(receiver, Format::Raw, None).unwrap();
        let data = vec![7; LIMIT];
        output.write_all(&data).unwrap();
        assert!(output.finish(SOON) > 0, "the pipe has no room for all");
        let mut received = vec![0; LIMIT];
        reader.read_exact(&mut received).unwrap();
        assert_eq!(received, data);
        assert_eq!(output.finish(TIMEOUT), 0);
    }
}
