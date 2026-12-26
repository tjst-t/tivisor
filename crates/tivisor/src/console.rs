//! The command `console`: the terminal of the user becomes the one at the serial port of a VM (D-45,
//! `docs/spec/04-devices/05-serial-console.md`).
//!
//! Nothing here waits for only one side. A guest that does not read, or a terminal that shows
//! nothing, must not keep the user from leaving.

use std::ffi::OsString;
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::path::Path;
use std::process::ExitCode;
use std::thread;
use std::time::{Duration, Instant};

use tivisor::api::client::{self, ConsoleConnection, ConsoleError, Fate};
use tivisor::terminal::{Charset, Keys, Size, Terminal, TerminalError};

use crate::client::EXIT_UNKNOWN;

/// How much of the last output to show first. It covers what a user needs to see where the guest is.
const RECENT: u32 = 8 << 10;
/// How much input can wait for the guest.
const INPUT_LIMIT: usize = 1 << 20;
/// After too much input, new input counts again after such a gap. Otherwise the end of a pasted text
/// would follow its start.
const INPUT_GAP: Duration = Duration::from_millis(200);
/// How long a terminal can take for the last output after the connection was closed.
const LAST_OUTPUT: Duration = Duration::from_secs(1);
/// How long after the end of the terminal its signal can come. A shell passes it on.
const LAST_SIGNAL: Duration = Duration::from_secs(1);

const WELCOME: &str = "connected to the serial port. To leave, press Ctrl+] and then q. For help, \
                       press Ctrl+] and then ?";
const TOO_MUCH: &str = "warning: the guest does not read its input. What you type is dropped from \
                        now on, until the guest has read the rest and you have typed nothing for a \
                        moment. Ctrl+] and then q still works";
const ACCEPTED_AGAIN: &str = "the guest gets what you type again. It can have the start of a line \
                              that was cut, so press Ctrl+C first";
const LEFT: &str = "left the console. The VM continues, and a login on it stays open.";
const LEFT_EARLY: &str = "left the console without waiting for the VM. This does not end the VM";
const ENDED: &str = "the VM has ended";
const CLOSED: &str = "error: the connection was closed, but the VM still exists. Another client has \
                      taken over the console, or the console of the VM has failed";
const UNKNOWN: &str =
    "error: the connection was closed, and nobody knows whether the VM still runs";

/// Input that the guest has not taken yet.
struct Waiting {
    bytes: Vec<u8>,
    /// The end of the last input, if there was too much and new input is dropped.
    dropping_since: Option<Instant>,
}

impl Waiting {
    fn new() -> Self {
        Self {
            bytes: Vec::new(),
            dropping_since: None,
        }
    }

    /// Adds what the user has typed until `now`. Returns whether it is the first that was dropped.
    /// Then the start of the last line is dropped too, or it would be a command with what the user
    /// types next. If the guest has got a part of the line already, that part stays there.
    fn add(&mut self, input: &[u8], now: Instant) -> bool {
        if let Some(since) = &mut self.dropping_since {
            *since = now;
            return false;
        }
        let room = INPUT_LIMIT - self.bytes.len();
        self.bytes.extend(&input[..input.len().min(room)]);
        let is_too_much = input.len() > room;
        if is_too_much {
            let end = self.bytes.iter().rposition(|b| matches!(b, b'\r' | b'\n'));
            self.bytes.truncate(end.map_or(INPUT_LIMIT, |end| end + 1));
        }
        self.dropping_since = is_too_much.then_some(now);
        is_too_much
    }

    /// How long until [`Self::handle_timeout`] has something to do, if nothing else happens.
    fn timeout(&self, now: Instant) -> Option<Duration> {
        let since = self.dropping_since.filter(|_| self.bytes.is_empty())?;
        Some(INPUT_GAP.saturating_sub(now.saturating_duration_since(since)))
    }

    /// As [`Keys::handle_timeout`]. Returns whether new input counts again.
    fn handle_timeout(&mut self, empty_at: Instant) -> bool {
        let is_over = self.timeout(empty_at) == Some(Duration::ZERO);
        if is_over {
            self.dropping_since = None;
        }
        is_over
    }
}

/// What the user types.
struct Input {
    keys: Keys,
    waiting: Waiting,
    typed: [u8; 4096],
    guest: Vec<u8>,
}

impl Input {
    fn new() -> Self {
        Self {
            keys: Keys::new(),
            waiting: Waiting::new(),
            typed: [0; 4096],
            guest: Vec::new(),
        }
    }

    /// How long until [`Self::read`] has something to do, if nothing else happens.
    fn timeout(&self) -> Option<Duration> {
        let now = Instant::now();
        let timeouts = [self.keys.timeout(now), self.waiting.timeout(now)];
        timeouts.into_iter().flatten().min()
    }

    /// Reads what the user has typed. It only waits for the guest if `is_wanted`. Returns whether the
    /// user leaves.
    fn read(&mut self, terminal: &mut Terminal, is_wanted: bool) -> io::Result<bool> {
        let empty_at = Instant::now();
        match terminal.read(&mut self.typed) {
            Ok(length) => {
                let now = Instant::now();
                self.guest.clear();
                let typed = &self.typed[..length];
                let wishes = self.keys.read(typed, now, &mut self.guest);
                if wishes.leave {
                    return Ok(true);
                }
                if wishes.help {
                    notice(terminal, &help(terminal.size()));
                }
                if is_wanted && self.waiting.add(&self.guest, now) {
                    notice(terminal, TOO_MUCH);
                }
            }
            Err(e) if is_temporary(&e) => {
                if self.keys.handle_timeout(empty_at) {
                    notice(terminal, &help(terminal.size()));
                }
                if self.waiting.handle_timeout(empty_at) {
                    notice(terminal, ACCEPTED_AGAIN);
                }
            }
            Err(e) => return Err(e),
        }
        Ok(false)
    }
}

/// How the console has ended.
enum End {
    Left,
    /// The user did not wait for the reply.
    LeftEarly,
    Signal(libc::c_int),
    /// There was no connection.
    Refused(ConsoleError),
    /// The VMM has closed the connection. This is its instance.
    Closed(String),
}

/// Connects the terminal to the VM until the user leaves, or until one of the sides ends.
pub fn run(socket: &Path, instance: Option<&str>, take_over: bool) -> ExitCode {
    let charset = Charset::from_environment(|name| std::env::var_os(name) as Option<OsString>);
    // Before the connection, because the shell can stop this process for a long time here.
    let mut terminal = match Terminal::open(charset) {
        Ok(terminal) => terminal,
        Err(TerminalError::Signal(signal)) => return ended_by(signal),
        Err(error) => return failed(&error.to_string()),
    };
    let (path, instance) = (socket.to_owned(), instance.map(str::to_owned));
    let open = move || client::open_console(&path, instance.as_deref(), RECENT, take_over);
    let mut end = connect_and_work(&mut terminal, open);
    if let Err(error) = &end {
        // A window that was closed also sends a signal, which tells more.
        let timeout = match error.kind() {
            ErrorKind::UnexpectedEof => LAST_SIGNAL,
            _ => Duration::ZERO,
        };
        if let Ok(Some(signal)) = terminal.wait_for_end_signal(timeout) {
            end = Ok(End::Signal(signal));
        }
    }
    if let Ok(End::Closed(_) | End::Refused(_)) = end {
        terminal.discard_input();
    }
    // Before all that can take longer, and before the messages. They would not begin at the left side
    // otherwise.
    drop(terminal);
    match end {
        Ok(End::Left) => {
            crate::print_error(LEFT);
            ExitCode::SUCCESS
        }
        Ok(End::LeftEarly) => {
            crate::print_error(LEFT_EARLY);
            ExitCode::SUCCESS
        }
        Ok(End::Signal(signal)) => ended_by(signal),
        Ok(End::Refused(ConsoleError::InUse)) => failed(&format!(
            "{socket:?}: another client uses the console\n\
             hint: --take-over closes its connection"
        )),
        Ok(End::Refused(ConsoleError::Other(error))) => failed(&format!("{socket:?}: {error}")),
        Ok(End::Closed(instance)) => {
            // The guest could write this too, so its output does not count.
            let (text, code) = match client::fate(socket, &instance) {
                Fate::Ended => (ENDED, ExitCode::SUCCESS),
                Fate::Continues => (CLOSED, ExitCode::FAILURE),
                Fate::Unknown => (UNKNOWN, ExitCode::from(EXIT_UNKNOWN)),
            };
            crate::print_error(text);
            code
        }
        Err(error) => failed(&format!(
            "cannot use the terminal or the connection: {error}"
        )),
    }
}

fn failed(error: &str) -> ExitCode {
    crate::print_error(&format!("error: {error}"));
    ExitCode::FAILURE
}

fn ended_by(signal: libc::c_int) -> ExitCode {
    ExitCode::from(128 + signal as u8)
}

fn connect_and_work(
    terminal: &mut Terminal,
    open: impl FnOnce() -> Result<ConsoleConnection, ConsoleError> + Send + 'static,
) -> io::Result<End> {
    let mut input = Input::new();
    let mut connection = match connect(terminal, &mut input, open)? {
        Ok(connection) => connection,
        Err(end) => return Ok(end),
    };
    let end = work(terminal, &mut input, &mut connection)?;
    if let End::Closed(_) = end
        && let Some(signal) = show_the_rest(terminal)?
    {
        return Ok(End::Signal(signal));
    }
    Ok(end)
}

/// Waits for the reply of the VMM. The user can leave during that time. What else the user types is
/// for the guest, and waits in `input`.
///
/// If the user leaves, the thread that `open` runs in goes on until the process ends.
fn connect(
    terminal: &mut Terminal,
    input: &mut Input,
    open: impl FnOnce() -> Result<ConsoleConnection, ConsoleError> + Send + 'static,
) -> io::Result<Result<ConsoleConnection, End>> {
    let (done, sender) = io::pipe()?;
    // The signals are blocked there too, so they arrive here.
    #[expect(
        clippy::disallowed_methods,
        reason = "this process is a client, whose main thread has no list of system calls either"
    )]
    let thread = thread::Builder::new()
        .name("connect".into())
        .spawn(move || {
            // Closed at the end, also by a panic.
            let _sender = sender;
            open()
        })?;
    loop {
        let stream = Some((done.as_raw_fd(), libc::POLLIN));
        let is_done = wait(terminal, stream, input.timeout())?;
        if let Some(signal) = terminal.handle_signals()? {
            return Ok(Err(End::Signal(signal)));
        }
        if input.read(terminal, true)? {
            return Ok(Err(End::LeftEarly));
        }
        terminal.write()?;
        if is_done {
            return match thread.join() {
                Ok(result) => Ok(result.map_err(End::Refused)),
                Err(panic) => std::panic::resume_unwind(panic),
            };
        }
    }
}

/// Passes everything on in both directions.
fn work(
    terminal: &mut Terminal,
    input: &mut Input,
    connection: &mut ConsoleConnection,
) -> io::Result<End> {
    let stream = &mut connection.stream;
    stream.set_nonblocking(true)?;
    notice(terminal, WELCOME);
    if connection.state != "running" {
        // The guest can be the author of the whole reply.
        let state: String = connection.state.chars().take(40).collect();
        notice(terminal, &format!("the VM is {state}"));
    }
    terminal.show(&std::mem::take(&mut connection.received));
    // The VMM can close the connection while there is output to read.
    let mut can_send = true;
    let mut output = [0; 16 << 10];
    loop {
        let wants_output = !terminal.is_full();
        let mut stream_events = 0;
        if wants_output {
            stream_events |= libc::POLLIN;
        }
        if !input.waiting.bytes.is_empty() {
            stream_events |= libc::POLLOUT;
        }
        wait(
            terminal,
            Some((stream.as_raw_fd(), stream_events)),
            input.timeout(),
        )?;
        if let Some(signal) = terminal.handle_signals()? {
            return Ok(End::Signal(signal));
        }

        // Even if the guest reads nothing, because Ctrl+] can follow.
        if input.read(terminal, can_send)? {
            return Ok(End::Left);
        }

        if !input.waiting.bytes.is_empty() {
            match stream.write(&input.waiting.bytes) {
                Ok(length) => drop(input.waiting.bytes.drain(..length)),
                Err(e) if is_temporary(&e) => {}
                // What the VMM has sent before is still there to read.
                Err(_) => {
                    can_send = false;
                    input.waiting = Waiting::new();
                }
            }
        }
        if wants_output {
            let closed = || Ok(End::Closed(connection.instance.clone()));
            match stream.read(&mut output) {
                Ok(0) => return closed(),
                Ok(length) => terminal.show(&output[..length]),
                Err(e) if is_temporary(&e) => {}
                // The VMM has not read all input.
                Err(e) if e.kind() == ErrorKind::ConnectionReset => return closed(),
                Err(e) => return Err(e),
            }
        }
        terminal.write()?;
    }
}

/// Gives the terminal some time for the output that is left. Returns a signal that ends the process.
fn show_the_rest(terminal: &mut Terminal) -> io::Result<Option<libc::c_int>> {
    let end = Instant::now() + LAST_OUTPUT;
    loop {
        if let Some(signal) = terminal.handle_signals()? {
            return Ok(Some(signal));
        }
        terminal.write()?;
        let left = end.saturating_duration_since(Instant::now());
        if !terminal.has_output() || left.is_zero() {
            return Ok(None);
        }
        wait(terminal, None, Some(left))?;
    }
}

/// Waits for a signal, for the terminal and for the connection. Without a connection, the input is
/// not waited for. Returns whether something has happened to the connection.
fn wait(
    terminal: &Terminal,
    stream: Option<(libc::c_int, libc::c_short)>,
    timeout: Option<Duration>,
) -> io::Result<bool> {
    use std::os::fd::AsFd;
    let mut terminal_events = 0;
    if stream.is_some() {
        terminal_events |= libc::POLLIN;
    }
    if terminal.has_output() {
        terminal_events |= libc::POLLOUT;
    }
    // Its end is reported even if no event is wanted, and again and again. A negative descriptor is
    // left out.
    let (stream, stream_events) = stream.filter(|(_, events)| *events != 0).unwrap_or((-1, 0));
    let mut files = [
        (terminal.signals().as_raw_fd(), libc::POLLIN),
        (terminal.as_fd().as_raw_fd(), terminal_events),
        (stream, stream_events),
    ]
    .map(|(fd, events)| libc::pollfd {
        fd,
        events,
        revents: 0,
    });
    // Not shorter than the timeout.
    let timeout = timeout.map_or(-1, |t| {
        i32::try_from(t.as_micros().div_ceil(1000)).unwrap_or(i32::MAX)
    });
    // SAFETY: the call writes only to the three entries.
    let result = unsafe { libc::poll(files.as_mut_ptr(), 3, timeout) };
    match result {
        -1 => Err(io::Error::last_os_error()).or_else(|e| match e.kind() {
            ErrorKind::Interrupted => Ok(false),
            _ => Err(e),
        }),
        _ => Ok(files[2].revents != 0),
    }
}

fn is_temporary(error: &io::Error) -> bool {
    matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted)
}

/// Shows a message between the output of the guest.
fn notice(terminal: &mut Terminal, text: &str) {
    terminal.show_notice(&crate::message(text));
}

fn help(size: Option<Size>) -> String {
    let mut text = String::from(
        "keys after Ctrl+]:\n\
         \x20 q       leave the console. The VM continues, and a login on it stays open\n\
         \x20 Ctrl+]  send Ctrl+] to the guest\n\
         \x20 ?       show this help\n\
         If they do nothing after a pasted text, type nothing for a second, and try again.",
    );
    if let Some(Size { rows, columns }) = size {
        text.push_str(&format!(
            "\nThe guest does not know the size of this terminal. To set it, run this there:\n\
             \x20 stty rows {rows} cols {columns}"
        ));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn input_after_too_much_is_dropped_until_there_is_a_gap() {
        let start = Instant::now();
        let mut waiting = Waiting::new();
        assert!(!waiting.add(&vec![b'a'; INPUT_LIMIT - 1], start));
        assert!(!waiting.add(b"b", start), "it is just enough");
        assert_eq!(waiting.timeout(start), None);
        assert!(waiting.add(b"c", start), "the first that is dropped");
        assert!(!waiting.add(b"d", start), "only one warning");
        assert_eq!(waiting.bytes.len(), INPUT_LIMIT);

        // The guest has to read all of it first.
        waiting.bytes.truncate(1);
        assert_eq!(waiting.timeout(start + INPUT_GAP), None);
        assert!(!waiting.handle_timeout(start + INPUT_GAP));
        waiting.bytes.clear();
        assert_eq!(waiting.timeout(start), Some(INPUT_GAP));
        // The end of the pasted text is still coming.
        assert!(!waiting.add(b"e", start + 150 * MS));
        assert_eq!(waiting.timeout(start + INPUT_GAP), Some(150 * MS));
        assert!(!waiting.handle_timeout(start + 349 * MS));
        assert!(
            !waiting.add(b"", start + 349 * MS),
            "only a key for this program"
        );
        assert!(waiting.handle_timeout(start + 549 * MS));
        assert!(!waiting.handle_timeout(start + 549 * MS));
        assert!(!waiting.add(b"f", start + 550 * MS));
        assert_eq!(waiting.bytes, b"f");
    }

    #[test]
    fn a_text_that_is_partly_too_much_is_cut_at_the_limit() {
        let mut waiting = Waiting::new();
        assert!(waiting.add(&vec![b'a'; INPUT_LIMIT + 1], Instant::now()));
        assert_eq!(waiting.bytes.len(), INPUT_LIMIT);

        // Only whole lines, if there are any.
        for (before, end) in [("ls\r", "\r"), ("ls\n", "\n")] {
            let mut text = before.repeat(INPUT_LIMIT / 3 - 5);
            let length = text.len();
            text.push_str("rm -rf / tmp/something");
            let mut waiting = Waiting::new();
            assert!(waiting.add(text.as_bytes(), Instant::now()));
            assert_eq!(waiting.bytes.len(), length);
            assert!(waiting.bytes.ends_with(end.as_bytes()));
        }
    }

    #[test]
    fn the_help_has_the_size_if_it_is_known() {
        let size = |rows, columns| Some(Size { rows, columns });
        assert!(help(size(50, 200)).ends_with("\n  stty rows 50 cols 200"));
        assert!(!help(None).contains("stty"));
    }
}
