//! Output of the process that never makes the VM wait.

use std::io::{self, ErrorKind, Write};
use std::os::fd::{AsFd, AsRawFd, RawFd};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, TryLockError};
use std::thread;
use std::time::{Duration, Instant};

use tivisor::seccomp::{self, Allowed, Argument};

/// Bytes that can wait until the receiver takes them. The guest decides how much it sends,
/// so there must be a limit (S-G3).
const LIMIT: usize = 256 << 10;
/// Bytes that are written at once. No line of a message is longer, see [`crate::message`].
pub const PIECE: usize = 4096;
/// The same for a terminal, where each byte can become up to four. A terminal on a slow line
/// takes only about 1000 bytes in a second, and [`Output::finish_unless_stuck`] sees whole pieces.
const TERMINAL_PIECE: usize = 256;

/// How the bytes are written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// Without a change.
    Raw,
    /// Safe for a terminal. See [`Escaper`].
    Escaped,
}

/// What is at the end of the last line of a receiver. Two outputs with the same receiver share
/// this, and only one of them writes at a time.
#[derive(Clone, Default)]
pub struct Line(Arc<Mutex<LineState>>);

#[derive(Default)]
struct LineState {
    /// The guest has begun the line and not ended it.
    open: bool,
}

impl Line {
    /// Writes a piece. A message does not continue a line of the guest.
    fn write(
        &self,
        receiver: &mut (impl Write + AsFd),
        data: &[u8],
        is_message: bool,
    ) -> Result<(), (usize, io::Error)> {
        // If this has to wait, the other output has the same receiver and would wait too.
        let mut line = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if is_message && line.open {
            write(receiver, b"\n").map_err(|(_, e)| (data.len(), e))?;
            line.open = false;
        }
        let result = write(receiver, data);
        let len = result
            .as_ref()
            .map_or_else(|(lost, _)| data.len() - lost, |()| data.len());
        if let Some(last) = data[..len].last()
            && !is_message
        {
            line.open = *last != b'\n';
        }
        result
    }
}

#[derive(Default)]
struct State {
    waiting: Vec<u8>,
    /// Bytes that the thread has taken and not written yet.
    writing: usize,
    /// Pieces that the thread has written, or could not write.
    pieces: u64,
    lost: u64,
    overflowed: bool,
    failed: bool,
}

struct Shared {
    /// Only whole lines are kept and written. The output of a guest can end anywhere.
    is_message: bool,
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

/// The system calls of the thread `output`.
fn allowed(receiver: RawFd) -> Allowed {
    let mut allowed = Allowed::common();
    allowed.add_for_file(libc::SYS_write, receiver);
    // One descriptor, without a time limit.
    allowed.add(
        libc::SYS_poll,
        [Argument::Is(1, 1), Argument::Is(2, -1_i32 as u32)],
    );
    allowed
}

impl Output {
    /// Starts the thread. It ends with the process, because nothing can end a write to a
    /// pipe that nobody reads.
    ///
    /// The output of a guest has another output for `warnings`. Without one, this is for
    /// messages. If both have the same receiver, they need the same `line`.
    pub fn new(
        mut receiver: impl Write + AsFd + Send + 'static,
        format: Format,
        line: Line,
        warnings: Option<Output>,
    ) -> io::Result<Self> {
        let is_message = warnings.is_none();
        let size = match format {
            Format::Raw => PIECE,
            Format::Escaped => TERMINAL_PIECE,
        };
        let shared = Arc::new(Shared {
            is_message,
            state: Mutex::default(),
            changed: Condvar::new(),
            warnings,
        });
        let output = Self(Arc::clone(&shared));
        let allowed = allowed(receiver.as_fd().as_raw_fd());
        seccomp::spawn("output", allowed, move || {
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
                for piece in pieces(&taken, size, is_message) {
                    let mut write = |data: &_| line.write(&mut receiver, data, is_message);
                    let result = match format {
                        Format::Raw => write(piece),
                        Format::Escaped => {
                            let before = escaper.clone();
                            let text = escaper.escape(piece);
                            write(&text).map_err(|(lost, e)| {
                                (before.count_lost(piece, text.len() - lost), e)
                            })
                        }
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

    /// Adds a message about a panic of this thread. Returns whether there was room for all of
    /// it. The panic can be anywhere, even while this thread holds the lock of the state, so
    /// this waits for the lock not longer than `timeout`.
    pub fn message_of_panic(&self, text: &str, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let state = loop {
            match self.0.state.try_lock() {
                Ok(state) => break state,
                Err(TryLockError::Poisoned(e)) => break e.into_inner(),
                Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(1));
                }
                Err(TryLockError::WouldBlock) => return false,
            }
        };
        self.push_to(state, crate::message(text).as_bytes())
    }

    fn push(&self, data: &[u8]) {
        self.push_to(self.0.lock(), data);
    }

    /// Returns whether there was room for everything.
    fn push_to(&self, mut state: MutexGuard<'_, State>, data: &[u8]) -> bool {
        // The thread only waits while nothing is here. The guest sends single bytes, so a
        // system call for each would be slow.
        let wake = state.waiting.is_empty();
        let room = LIMIT.saturating_sub(state.waiting.len() + state.writing);
        let mut len = room.min(data.len());
        if self.0.is_message && len < data.len() {
            len = end_of_line(&data[..len]).unwrap_or(0);
        }
        let (fits, rest) = data.split_at(len);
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
        rest.is_empty()
    }

    /// Waits until everything is written, but not longer than `timeout`. Returns how many
    /// bytes were lost, with those that are still not written.
    pub fn finish(&self, timeout: Duration) -> u64 {
        self.finish_unless_stuck(timeout, timeout)
    }

    /// As [`Self::finish`], but also ends when the receiver has taken nothing for `patience`.
    /// This sees whole pieces, so a receiver that needs longer for one also counts as stuck.
    pub fn finish_unless_stuck(&self, patience: Duration, timeout: Duration) -> u64 {
        let deadline = Instant::now() + timeout;
        let is_unfinished = |s: &State| !s.waiting.is_empty() || s.writing > 0;
        let mut state = self.0.lock();
        while is_unfinished(&state) {
            let pieces = state.pieces;
            let rest = deadline.saturating_duration_since(Instant::now());
            let result = self
                .0
                .changed
                .wait_timeout_while(state, patience.min(rest), |s| {
                    is_unfinished(s) && s.pieces == pieces
                });
            let (guard, wait) = result.unwrap_or_else(PoisonError::into_inner);
            state = guard;
            if wait.timed_out() {
                break;
            }
        }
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
        state.pieces += 1;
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

/// The length of all whole lines at the beginning, if there is one.
fn end_of_line(data: &[u8]) -> Option<usize> {
    data.iter().rposition(|&b| b == b'\n').map(|i| i + 1)
}

/// The parts that are written at once. Something else can be written between them, so for
/// messages they end with a line.
fn pieces(mut data: &[u8], size: usize, is_message: bool) -> impl Iterator<Item = &[u8]> {
    std::iter::from_fn(move || {
        let mut len = data.len().min(size);
        if is_message && len < data.len() {
            len = end_of_line(&data[..len]).unwrap_or(len);
        }
        let piece = data.split_off(..len)?;
        (!piece.is_empty()).then_some(piece)
    })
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
#[derive(Clone, Default)]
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

    /// How many bytes of `data` were lost if only the first `written` bytes of the escaped
    /// form were written. `self` is from before `data`. A byte whose form was written only
    /// partly is lost, and so is a carriage return directly before it.
    fn count_lost(mut self, data: &[u8], written: usize) -> usize {
        let mut len = 0;
        for (i, &byte) in data.iter().enumerate() {
            len += self.escape(&[byte]).len();
            if len > written {
                let returns = usize::from(i > 0 && data[i - 1] == b'\r');
                return data.len() - i + returns;
            }
        }
        0
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use super::*;

    const SOON: Duration = Duration::from_millis(50);
    const TIMEOUT: Duration = Duration::from_secs(120);

    #[test]
    fn the_list_is_known() {
        crate::lists::check("output", &allowed(7), &[(7, "RECEIVER")]);
    }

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

    /// The number is for the bytes of the guest, which are fewer than those for the terminal.
    #[test]
    fn a_terminal_that_fails_loses_what_the_guest_has_sent() {
        let full = std::fs::File::options().write(true).open("/dev/full");
        let (messages, _warnings) = io::pipe().map(|(r, w)| (w, r)).unwrap();
        let messages = Output::new(messages, Format::Raw, Line::default(), None).unwrap();
        let line = Line::default();
        let output = Output::new(full.unwrap(), Format::Escaped, line, Some(messages)).unwrap();
        output.push(b"\x1b[31m\xff\n");
        assert_eq!(output.finish(TIMEOUT), 7);

        // The form is "a^[M-^?^Mb\r\n".
        let data = b"a\x1b\xff\rb\r\n";
        for (written, lost) in [
            (0, 7),
            (1, 6),
            (2, 6),
            (3, 5),
            (6, 5),
            (7, 4),
            (9, 4),
            (10, 2),
            (11, 2),
            (12, 0),
        ] {
            let count = Escaper::default().count_lost(data, written);
            assert_eq!(count, lost, "{written}");
        }
    }

    #[test]
    fn a_message_does_not_continue_a_line_of_the_guest() {
        for (is_same, expected) in [
            (true, "log\nin: \ntivisor: one\n x\ntivisor: two\n"),
            (false, "log\nin: tivisor: one\n x\ntivisor: two\n"),
        ] {
            let (mut reader, writer) = io::pipe().unwrap();
            let line = Line::default();
            let guest_line = if is_same {
                line.clone()
            } else {
                Line::default()
            };
            let other = writer.try_clone().unwrap();
            let messages = Output::new(other, Format::Raw, line, None).unwrap();
            let guest =
                Output::new(writer, Format::Raw, guest_line, Some(messages.clone())).unwrap();
            for (is_message, text) in [(false, "log\nin: "), (true, "one"), (false, " x\n")] {
                if is_message {
                    messages.message(text);
                    messages.finish(TIMEOUT);
                } else {
                    guest.push(text.as_bytes());
                    guest.finish(TIMEOUT);
                }
            }
            messages.message("two");
            messages.finish(TIMEOUT);
            // Everything is in the pipe already. The threads keep it open, so it has no end.
            let mut text = [0; 1000];
            let len = reader.read(&mut text).unwrap();
            assert_eq!(str::from_utf8(&text[..len]).unwrap(), expected);
        }
    }

    /// Keeps what each call has written.
    struct Calls(Arc<Mutex<Vec<String>>>, io::Stderr);

    impl Write for Calls {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            let text = String::from_utf8(data.to_vec()).unwrap();
            self.0.lock().unwrap().push(text);
            Ok(data.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl AsFd for Calls {
        fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
            self.1.as_fd()
        }
    }

    /// The guest can write between two calls.
    #[test]
    fn a_message_is_only_interrupted_between_lines() {
        let calls = Arc::default();
        let receiver = Calls(Arc::clone(&calls), io::stderr());
        let output = Output::new(receiver, Format::Raw, Line::default(), None).unwrap();
        // Characters of 2 bytes, at even and odd places, and lines that fill a piece exactly.
        let exact = "x".repeat(PIECE - "tivisor: \n".len());
        let long = "\u{e9}".repeat(3 * PIECE);
        let lines = "a line\n".repeat(PIECE);
        let text = format!("{exact}\n{exact}y\n{long}\nz{long}\n\n{lines}");
        output.message(&text);
        assert_eq!(output.finish(TIMEOUT), 0);
        let calls = calls.lock().unwrap();
        for call in &*calls {
            assert!(call.len() <= PIECE && call.ends_with('\n'), "{call}");
            assert!(call.lines().all(|l| l.starts_with("tivisor: ")), "{call}");
        }
        assert!(calls[0].starts_with(&format!("tivisor: {exact}\n")));
        let without = |text: &str| text.replace("tivisor: ", "").replace('\n', "");
        assert_eq!(without(&calls.concat()), without(&text));
    }

    /// Otherwise the next message, or the guest, would continue a line that was cut.
    #[test]
    fn only_whole_lines_of_messages_are_kept() {
        let (mut reader, writer) = crate::test_process::full_pipe();
        let mut filled = Vec::new();
        let output = Output::new(writer, Format::Raw, Line::default(), None).unwrap();
        let line = "x".repeat(1000);
        let len = crate::message(&line).len();
        for _ in 0..LIMIT / len {
            assert!(output.message_of_panic(&line, TIMEOUT));
        }
        // Now there is room for less than such a line.
        assert!(!output.message_of_panic(&format!("fits\n{line}\nlost"), TIMEOUT));
        assert!(output.message_of_panic("next", TIMEOUT));
        let expected = crate::message(&line).repeat(LIMIT / len) + &crate::message("fits\nnext");
        let state = output.0.lock();
        let lost = len + crate::message("lost").len();
        assert_eq!(state.lost, lost as u64);
        drop(state);
        let reading = thread::spawn(move || {
            // What was there before the messages has no end of a line.
            let mut byte = [0];
            while byte != *b"t" {
                reader.read_exact(&mut byte)?;
            }
            filled.resize(expected.len() - 1, 0);
            reader.read_exact(&mut filled)?;
            io::Result::Ok(filled == expected.as_bytes()[1..])
        });
        assert_eq!(output.finish(TIMEOUT), lost as u64);
        assert!(reading.join().unwrap().unwrap());
    }

    /// The panic can be in the function that holds the lock. It must not wait forever.
    #[test]
    fn a_message_of_a_panic_does_not_wait_for_a_lock() {
        let output = Output::new(io::stderr(), Format::Raw, Line::default(), None).unwrap();
        let (sender, returned) = std::sync::mpsc::channel();
        let state = output.0.lock();
        let other = output.clone();
        thread::spawn(move || sender.send(other.message_of_panic("lost", SOON)));
        assert_eq!(returned.recv_timeout(TIMEOUT), Ok(false));
        assert!(state.waiting.is_empty());
    }

    #[test]
    fn a_receiver_that_does_not_read_costs_only_output() {
        let (receiver, mut reader) = io::pipe().map(|(r, w)| (w, r)).unwrap();
        let (messages, mut warnings) = io::pipe().map(|(r, w)| (w, r)).unwrap();
        let messages = Output::new(messages, Format::Raw, Line::default(), None).unwrap();
        let mut output = Output::new(
            receiver,
            Format::Raw,
            Line::default(),
            Some(messages.clone()),
        )
        .unwrap();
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

    /// The guest writes single bytes, and each write that waits makes it slower. So many are
    /// written that even 0.2 milliseconds for each exceed the timeout.
    #[test]
    fn a_write_does_not_wait_for_the_receiver() {
        const WRITES: usize = 1_000_000;
        // Nobody reads the warnings either.
        let (_messages_reader, messages) = crate::test_process::full_pipe();
        let messages = Output::new(messages, Format::Raw, Line::default(), None).unwrap();
        let (_reader, receiver) = crate::test_process::full_pipe();
        let line = Line::default();
        let mut output = Output::new(receiver, Format::Raw, line, Some(messages)).unwrap();
        let (sender, finished) = std::sync::mpsc::channel();
        let guest = output.clone();
        thread::spawn(move || {
            for _ in 0..WRITES {
                output.write_all(b"x").unwrap();
            }
            sender.send(())
        });
        assert_eq!(finished.recv_timeout(TIMEOUT), Ok(()), "a write waits");
        // The receiver has taken nothing, so this was also about a full output.
        assert_eq!(guest.finish(Duration::ZERO), WRITES as u64);
        assert_eq!(guest.0.lock().lost, (WRITES - LIMIT) as u64);
    }

    #[test]
    fn a_receiver_that_is_gone_costs_only_output() {
        let (reader, receiver) = io::pipe().unwrap();
        drop(reader);
        let output = Output::new(receiver, Format::Raw, Line::default(), None).unwrap();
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
        let mut output = Output::new(receiver, Format::Raw, Line::default(), None).unwrap();
        let data = vec![7; LIMIT];
        output.write_all(&data).unwrap();
        assert!(output.finish(SOON) > 0, "the pipe has no room for all");
        let mut received = vec![0; LIMIT];
        reader.read_exact(&mut received).unwrap();
        assert_eq!(received, data);
        assert_eq!(output.finish(TIMEOUT), 0);
    }

    /// Starts a thread that takes a page from a full output in each `interval`.
    fn slow_receiver(interval: Duration) -> (Output, usize) {
        let (mut reader, receiver) = io::pipe().unwrap();
        // SAFETY: the call has no memory operand.
        let room = unsafe { libc::fcntl(receiver.as_raw_fd(), libc::F_GETPIPE_SZ) };
        let mut output = Output::new(receiver, Format::Raw, Line::default(), None).unwrap();
        output.write_all(&[7; LIMIT]).unwrap();
        thread::spawn(move || {
            while reader.read_exact(&mut [0; PIECE]).is_ok() {
                thread::sleep(interval);
            }
        });
        // After this many intervals, everything is written.
        (output, (LIMIT - usize::try_from(room).unwrap()) / PIECE)
    }

    /// On a busy host, a receiver can seem to be stuck, so the times grow.
    #[test]
    fn a_slow_receiver_gets_everything() {
        let gets_all = |patience: Duration| {
            // Everything takes longer than `patience`, but not each piece.
            let (output, pieces) = slow_receiver(patience / 16);
            assert!(pieces >= 32, "{pieces}");
            output.finish_unless_stuck(patience, TIMEOUT) == 0
        };
        let times = [1, 4, 16].map(Duration::from_secs);
        assert!(times.into_iter().any(gets_all));
    }

    #[test]
    fn the_wait_for_a_slow_receiver_has_a_limit() {
        let (output, pieces) = slow_receiver(TIMEOUT / 100);
        assert!(pieces >= 32, "{pieces}");
        let lost = output.finish_unless_stuck(TIMEOUT, 3 * TIMEOUT / 100);
        assert!(lost > 0, "the output waits as long as somebody reads");
    }

    #[test]
    fn a_receiver_that_is_stuck_is_not_waited_for() {
        let (_reader, receiver) = io::pipe().unwrap();
        let mut output = Output::new(receiver, Format::Raw, Line::default(), None).unwrap();
        output.write_all(&[7; LIMIT]).unwrap();
        let start = Instant::now();
        assert!(output.finish_unless_stuck(SOON, 2 * TIMEOUT) > 0);
        assert!(start.elapsed() < TIMEOUT);
    }
}
