//! The terminal of the user, for commands with which a user works in a guest (D-45, chapters 4 to
//! 6 of `docs/spec/04-devices/05-serial-console.md`).
//!
//! The process that uses this is not the VMM. So the terminal does not depend on how the VMM ends,
//! and a guest that has taken over the VMM still cannot send anything else to it.

use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind, IsTerminal, Read, Write};
use std::marker::PhantomData;
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::panic;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

mod filter;
mod keys;
mod screen;

pub use filter::{Charset, Filter};
use screen::{CAN, Screen};

pub use keys::{HELP_DELAY, Keys, PREFIX, Wishes};

/// From this on, the caller should not read more output of the guest. What it has read before can
/// become up to 8.5 times as long: one byte that is shown, and then the 5 bytes for which the filter
/// writes [`Screen::restart`].
const OUTPUT_LIMIT: usize = 64 << 10;
/// How long a terminal that takes nothing can delay the end of the process.
const RESET_TIMEOUT: Duration = Duration::from_secs(1);
/// The input has ended if nothing comes for this time.
const INPUT_GAP: Duration = Duration::from_millis(200);
/// The same before every end. Shorter, because then the user has mostly asked for it. A pasted text
/// comes without a gap, except over a slow network.
const LAST_INPUT_GAP: Duration = Duration::from_millis(50);
/// How long to wait for a gap.
const DISCARD_TIMEOUT: Duration = Duration::from_secs(1);

/// The signals that end the process after the terminal is as before.
const END_SIGNALS: [libc::c_int; 4] = [libc::SIGHUP, libc::SIGINT, libc::SIGQUIT, libc::SIGTERM];

/// Why there is no terminal to use.
#[derive(Debug)]
pub enum TerminalError {
    /// The standard input or output is something else.
    NotATerminal,
    /// The process has no controlling terminal.
    NoControllingTerminal(io::Error),
    /// This signal asked the process to end while it was in the background.
    Signal(libc::c_int),
    /// A system call failed, or the terminal is gone.
    Io(io::Error),
}

impl fmt::Display for TerminalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotATerminal => f.write_str(
                "the standard input and output must be a terminal\n\
                 hint: ssh only creates one for a command with -t",
            ),
            Self::NoControllingTerminal(error) => write!(
                f,
                "cannot open the terminal of this process: {error}\n\
                 hint: ssh only creates one for a command with -t"
            ),
            Self::Signal(signal) => write!(f, "ended by signal {signal}"),
            Self::Io(error) => write!(f, "cannot use the terminal: {error}"),
        }
    }
}

impl std::error::Error for TerminalError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::NotATerminal | Self::Signal(_) => None,
            Self::NoControllingTerminal(error) | Self::Io(error) => Some(error),
        }
    }
}

impl From<io::Error> for TerminalError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// The size of a terminal in characters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Size {
    /// Lines.
    pub rows: u16,
    /// Characters in a line.
    pub columns: u16,
}

/// The terminal while it sends every key at once and shows what a guest writes.
///
/// When this is dropped, also after a panic, the terminal is as before. If the process is in the
/// background then, nothing is changed: the shell uses the terminal, with settings of its own.
///
/// `process::exit` does not drop it, so the caller has to do that before.
///
/// Nothing here waits for the terminal, except at the end, when the user stops the process, and in
/// [`Self::discard_input`]. This takes at most a second for the input, and one for the output.
///
/// The caller waits with `poll` for [`Self::signals`] and for the terminal itself. After every
/// wait, [`Self::handle_signals`] comes first. An error of the kind `UnexpectedEof` from any of
/// the functions says that the terminal is gone.
pub struct Terminal {
    settings: Arc<Settings>,
    signals: Signals,
    filter: Filter,
    /// What the terminal has not taken yet. The first [`Self::written`] bytes are the start of a
    /// character or sequence that it has only taken in part.
    output: Vec<u8>,
    written: usize,
    /// The signals are only blocked in the thread that has created this.
    in_this_thread: PhantomData<*const ()>,
}

impl Terminal {
    /// Takes over the terminal of this process.
    ///
    /// In the background, this stops the process like any other that wants the terminal, until the
    /// user continues it in the foreground. So it should come before everything that others wait
    /// for.
    ///
    /// The process must not have other threads yet, because some signals are blocked. Panics
    /// restore the terminal before they are reported by the hook that was set before this.
    pub fn open(charset: Charset) -> Result<Self, TerminalError> {
        if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
            return Err(TerminalError::NotATerminal);
        }
        // Opened again, because `O_NONBLOCK` would stay on what the shell uses too.
        let tty = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
            .open("/dev/tty")
            .map_err(TerminalError::NoControllingTerminal)?;
        let signals = Signals::block()?;
        // Until then, these are the settings of the shell, for its own input.
        if let Some(signal) = signals.wait_for_foreground(&tty)? {
            return Err(TerminalError::Signal(signal));
        }
        let settings = Arc::new(Settings {
            before: read_settings(&tty)?,
            tty,
            is_changed: AtomicBool::new(false),
            screen: Mutex::default(),
        });
        let for_hook = Arc::clone(&settings);
        let report = panic::take_hook();
        panic::set_hook(Box::new(move |info| {
            for_hook.restore();
            report(info);
        }));
        let terminal = Self {
            settings,
            signals,
            filter: Filter::new(charset),
            output: Vec::new(),
            written: 0,
            in_this_thread: PhantomData,
        };
        terminal.settings.change()?;
        Ok(terminal)
    }

    /// Becomes readable if [`Self::handle_signals`] has something to do.
    pub fn signals(&self) -> BorrowedFd<'_> {
        self.signals.file.as_fd()
    }

    /// Handles the signals that have arrived. Returns the first that asks the process to end.
    ///
    /// If the user stops the process with a signal, it stops in here, with the terminal as before.
    /// When it continues in the foreground, the terminal is as it was here, except for the text and
    /// its colors, which the guest has to draw again. In the background, the process stops again.
    pub fn handle_signals(&mut self) -> io::Result<Option<libc::c_int>> {
        let mut has_continued = false;
        while let Some(signal) = self.signals.next()? {
            match signal {
                libc::SIGTSTP => {
                    self.settings.restore();
                    self.signals.stop();
                    has_continued = true;
                }
                // It may have been stopped without a chance to do anything before, and the shell
                // then has changed the settings.
                libc::SIGCONT => has_continued = true,
                _ => return Ok(Some(signal)),
            }
        }
        // Without a signal if the shell has only taken the terminal away.
        if has_continued || !is_foreground(&self.settings.tty)? {
            // This also looks at the signals. Otherwise the user could not end a process that is
            // stopped in the background.
            let signal = self.signals.wait_for_foreground(&self.settings.tty)?;
            if signal.is_some() {
                return Ok(signal);
            }
            self.filter.has_lost_terminal();
            let was_restored = !self.settings.is_changed.load(Ordering::Relaxed);
            self.settings.change()?;
            // What was only written in part starts again after this. The shell may have written
            // something in between.
            let start = match was_restored {
                true => self.settings.screen().repeat(),
                false if self.written > 0 => vec![CAN],
                false => Vec::new(),
            };
            self.written = 0;
            self.output.splice(..0, start);
        }
        Ok(None)
    }

    /// Waits for a signal that asks the process to end, also if the terminal is gone. `None` if there
    /// was none during this time. Others have no effect.
    pub fn wait_for_end_signal(&self, timeout: Duration) -> io::Result<Option<libc::c_int>> {
        let end = Instant::now() + timeout;
        loop {
            while let Some(signal) = self.signals.next()? {
                if ![libc::SIGTSTP, libc::SIGCONT].contains(&signal) {
                    return Ok(Some(signal));
                }
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            wait(&self.signals.file, libc::POLLIN, left);
        }
    }

    /// Reads what the user has typed. The kind of the error is `WouldBlock` if that is nothing, or
    /// if the shell uses the terminal now.
    pub fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        // The kernel would stop the process, and signals could not end it.
        if !is_foreground(&self.settings.tty)? {
            return Err(ErrorKind::WouldBlock.into());
        }
        read(&self.settings.tty, buffer)
    }

    /// Shows output of the guest, as far as the terminal may get it. [`Self::write`] writes it.
    pub fn show(&mut self, guest: &[u8]) {
        self.filter.filter(guest, &mut self.output);
    }

    /// Shows a message of this program, on lines of its own. [`Self::write`] writes it. The guest
    /// cannot hide it, but can write over it later.
    pub fn show_notice(&mut self, text: &str) {
        self.filter.notice(text, &mut self.output);
    }

    /// Whether [`Self::write`] has something to write, as soon as the terminal takes it.
    pub fn has_output(&self) -> bool {
        self.written < self.output.len()
    }

    /// Whether the caller should wait before it shows more. Nothing is lost if it does not, but the
    /// memory for the output has no limit.
    pub fn is_full(&self) -> bool {
        self.output.len() - self.written >= OUTPUT_LIMIT
    }

    /// Writes as much as the terminal takes without waiting. Nothing if the shell uses it now.
    pub fn write(&mut self) -> io::Result<()> {
        // As in `read`, if the user has set `stty tostop`.
        if !is_foreground(&self.settings.tty)? {
            return Ok(());
        }
        while self.has_output() {
            match (&self.settings.tty).write(&self.output[self.written..]) {
                Ok(length) => self.written += length,
                Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error) if error.raw_os_error() == Some(libc::EIO) => return Err(gone()),
                Err(error) => return Err(error),
            }
        }
        let mut screen = self.settings.screen();
        let done = screen.follow(&self.output, self.written);
        self.output.drain(..done);
        self.written -= done;
        Ok(())
    }

    /// Drops what the user types until there is a gap.
    ///
    /// If the console ends without the user wanting it, the rest of a pasted text would otherwise
    /// be commands for the shell.
    pub fn discard_input(&mut self) {
        // Otherwise the input is for the shell.
        if !is_foreground(&self.settings.tty).unwrap_or(false) {
            return;
        }
        discard(&self.settings.tty, INPUT_GAP, DISCARD_TIMEOUT);
    }

    /// The size, if the terminal knows it.
    pub fn size(&self) -> Option<Size> {
        let mut size = MaybeUninit::<libc::winsize>::zeroed();
        let tty = self.settings.tty.as_raw_fd();
        // SAFETY: the pointer is valid. An all-zero size is one too.
        let size = unsafe {
            if libc::ioctl(tty, libc::TIOCGWINSZ, size.as_mut_ptr()) != 0 {
                return None;
            }
            size.assume_init()
        };
        (size.ws_row > 0 && size.ws_col > 0).then_some(Size {
            rows: size.ws_row,
            columns: size.ws_col,
        })
    }
}

/// For the input and, with [`Terminal::has_output`], the output.
impl AsFd for Terminal {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.settings.tty.as_fd()
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        // Then the fields are dropped, and with `signals` the signals have their effect again.
        self.settings.restore();
    }
}

/// The settings of the terminal. Also a panic has to restore them.
struct Settings {
    tty: File,
    before: libc::termios,
    /// Whether [`Self::restore`] has something to do.
    is_changed: AtomicBool,
    /// What it shows after the output that it has got.
    screen: Mutex<Screen>,
}

impl Settings {
    /// Lets the terminal pass on everything as it is.
    fn change(&self) -> io::Result<()> {
        let mut settings = self.before;
        // SAFETY: the pointer is valid.
        unsafe { libc::cfmakeraw(&mut settings) };
        // Before the change, because a panic or an error could come just after it.
        self.is_changed.store(true, Ordering::Relaxed);
        write_settings(&self.tty, &settings)
    }

    /// If there is a panic while this is locked, the hook cannot wait for it.
    fn screen(&self) -> MutexGuard<'_, Screen> {
        self.screen.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Restores the settings and then the screen, if that was not done yet. Errors have no effect,
    /// because then the terminal is gone.
    fn restore(&self) {
        let was_changed = self.is_changed.swap(false, Ordering::Relaxed);
        if !was_changed || !is_foreground(&self.tty).unwrap_or(false) {
            return;
        }
        // The rest of a pasted text would be commands for the shell.
        discard(&self.tty, LAST_INPUT_GAP, DISCARD_TIMEOUT);
        // Before the screen, because this does not wait until the terminal has shown everything.
        let _ = write_settings(&self.tty, &self.before);
        self.discard_unread();
        let reset = match self.screen.try_lock() {
            Ok(screen) => screen.reset(),
            Err(_) => Screen::default().reset(),
        };
        write_until(&self.tty, &reset, Instant::now() + RESET_TIMEOUT);
        self.discard_unread();
    }

    /// Drops the input that nobody has read, so that the shell does not get it.
    fn discard_unread(&self) {
        // SAFETY: the call has no memory operand.
        unsafe { libc::tcflush(self.tty.as_raw_fd(), libc::TCIFLUSH) };
    }
}

fn gone() -> io::Error {
    io::Error::new(ErrorKind::UnexpectedEof, "the terminal is gone")
}

fn is_temporary(error: &io::Error) -> bool {
    matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted)
}

/// Calls `f` again as long as a signal interrupts it. `f` returns -1 for errors.
fn retry(mut f: impl FnMut() -> libc::c_int) -> io::Result<()> {
    loop {
        if f() != -1 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() != ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// Whether the shell has given the terminal to this process. An error if the terminal is gone.
fn is_foreground(tty: &File) -> io::Result<bool> {
    // SAFETY: the calls have no memory operand.
    match unsafe { libc::tcgetpgrp(tty.as_raw_fd()) } {
        -1 => Err(gone()),
        // SAFETY: as above.
        group => Ok(group == unsafe { libc::getpgrp() }),
    }
}

fn read_settings(tty: &File) -> io::Result<libc::termios> {
    let mut settings = MaybeUninit::zeroed();
    // SAFETY: the pointer is valid, and all-zero settings are valid too.
    unsafe {
        retry(|| libc::tcgetattr(tty.as_raw_fd(), settings.as_mut_ptr()))?;
        Ok(settings.assume_init())
    }
}

/// Changes the settings without waiting until the terminal has shown everything.
fn write_settings(tty: &File, settings: &libc::termios) -> io::Result<()> {
    // SAFETY: the pointer is valid.
    retry(|| unsafe { libc::tcsetattr(tty.as_raw_fd(), libc::TCSANOW, settings) })
}

/// As [`Terminal::read`].
fn read(mut tty: &File, buffer: &mut [u8]) -> io::Result<usize> {
    match tty.read(buffer) {
        Ok(0) if !buffer.is_empty() => Err(gone()),
        // What is left of a terminal without its other side.
        Err(error) if error.raw_os_error() == Some(libc::EIO) => Err(gone()),
        result => result,
    }
}

/// Drops the input until nothing comes for the time `gap`, but not longer than `timeout`.
fn discard(tty: &File, gap: Duration, timeout: Duration) {
    let end = Instant::now() + timeout;
    loop {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() || !wait(tty, libc::POLLIN, left.min(gap)) {
            return;
        }
        match read(tty, &mut [0; 4096]) {
            Ok(_) => {}
            Err(error) if is_temporary(&error) => {}
            Err(_) => return,
        }
    }
}

/// Waits until one of the events, or an error, happens. Returns `false` if the time is over.
fn wait(tty: &File, events: libc::c_short, timeout: Duration) -> bool {
    let end = Instant::now() + timeout;
    loop {
        let mut file = libc::pollfd {
            fd: tty.as_raw_fd(),
            events,
            revents: 0,
        };
        let left = end.saturating_duration_since(Instant::now());
        // Not shorter than what is left.
        let left = left.as_micros().div_ceil(1000);
        let left = libc::c_int::try_from(left).unwrap_or(libc::c_int::MAX);
        // SAFETY: the pointer is valid for one entry.
        match unsafe { libc::poll(&mut file, 1, left) } {
            0 => return false,
            -1 if io::Error::last_os_error().kind() == ErrorKind::Interrupted => {}
            _ => return true,
        }
    }
}

/// Writes all of `data`, unless the terminal does not take it until `end`.
fn write_until(mut tty: &File, mut data: &[u8], end: Instant) {
    while !data.is_empty() {
        match tty.write(data) {
            Ok(length) => data = &data[length..],
            Err(error) if is_temporary(&error) => {
                let left = end.saturating_duration_since(Instant::now());
                if left.is_zero() || !wait(tty, libc::POLLOUT, left) {
                    return;
                }
            }
            Err(_) => return,
        }
    }
}

/// The signals that change what the terminal is used for. While this exists, they have no other
/// effect in this thread.
struct Signals {
    file: File,
    /// What was blocked before.
    before: libc::sigset_t,
}

impl Signals {
    /// Those that the parent process has told this one to ignore stay without an effect.
    fn block() -> io::Result<Self> {
        let set = |signals: &[libc::c_int]| {
            let mut set = MaybeUninit::<libc::sigset_t>::zeroed();
            // SAFETY: the pointer is valid, and so are the signals. The set is only bytes that are
            // initialized.
            unsafe {
                libc::sigemptyset(set.as_mut_ptr());
                for &signal in signals {
                    libc::sigaddset(set.as_mut_ptr(), signal);
                }
                set.assume_init()
            }
        };
        let mut handled = vec![libc::SIGCONT];
        let others = END_SIGNALS.into_iter().chain([libc::SIGTSTP]);
        handled.extend(others.filter(|&signal| !is_ignored(signal)));
        let handled = set(&handled);
        // With another effect, the process could change the terminal in the background, while the
        // shell uses it.
        let background = [libc::SIGTTIN, libc::SIGTTOU];
        let mut before = set(&[]);
        // SAFETY: the signals and all pointers are valid, or may be null. The new descriptor has no
        // other owner.
        unsafe {
            for signal in background {
                libc::signal(signal, libc::SIG_DFL);
            }
            libc::pthread_sigmask(libc::SIG_UNBLOCK, &set(&background), ptr::null_mut());
            let flags = libc::SFD_CLOEXEC | libc::SFD_NONBLOCK;
            let file: RawFd = libc::signalfd(-1, &handled, flags);
            if file == -1 {
                return Err(io::Error::last_os_error());
            }
            let file = File::from(OwnedFd::from_raw_fd(file));
            libc::pthread_sigmask(libc::SIG_BLOCK, &handled, &mut before);
            Ok(Self { file, before })
        }
    }

    /// The next signal that has arrived.
    fn next(&self) -> io::Result<Option<libc::c_int>> {
        let mut information = [0; size_of::<libc::signalfd_siginfo>()];
        loop {
            return match (&self.file).read(&mut information) {
                // The number is the first field.
                Ok(_) => Ok(information.first_chunk().map(|n| i32::from_ne_bytes(*n))),
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == ErrorKind::WouldBlock => Ok(None),
                Err(error) => Err(error),
            };
        }
    }

    /// Returns at once in the foreground. In the background, this stops the process until the user
    /// continues it there, as the kernel would do if it changed the settings. Returns a signal that
    /// asks the process to end.
    fn wait_for_foreground(&self, tty: &File) -> io::Result<Option<libc::c_int>> {
        while !is_foreground(tty)? {
            // If the process is to be continued, the kernel first drops this signal, and if it is to
            // be stopped, SIGCONT. So a SIGCONT after this is a newer one.
            // SAFETY: the call has no memory operand.
            unsafe { libc::raise(libc::SIGTTOU) };
            let mut has_continued = false;
            while let Some(signal) = self.next()? {
                match signal {
                    libc::SIGCONT => has_continued = true,
                    libc::SIGTSTP => {}
                    _ => return Ok(Some(signal)),
                }
            }
            // The kernel does not stop a process that no shell could continue.
            if !has_continued && !is_foreground(tty)? {
                return Err(io::Error::other(
                    "the process is in the background, and no shell controls it",
                ));
            }
        }
        Ok(None)
    }

    /// Stops this process as SIGTSTP would have done. Returns when it continues, or at once if no
    /// shell could continue it.
    fn stop(&self) {
        // SAFETY: all pointers are valid or may be null. `sigaddset` gets a set that is
        // initialized.
        unsafe {
            let mut set = MaybeUninit::<libc::sigset_t>::zeroed();
            libc::sigemptyset(set.as_mut_ptr());
            libc::sigaddset(set.as_mut_ptr(), libc::SIGTSTP);
            // Blocked until the next call, which only returns when the process continues.
            libc::raise(libc::SIGTSTP);
            libc::pthread_sigmask(libc::SIG_UNBLOCK, set.as_ptr(), ptr::null_mut());
            libc::pthread_sigmask(libc::SIG_BLOCK, set.as_ptr(), ptr::null_mut());
        }
    }
}

impl Drop for Signals {
    fn drop(&mut self) {
        // SAFETY: the first pointer is valid, and the second may be null.
        unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, &self.before, ptr::null_mut()) };
    }
}

fn is_ignored(signal: libc::c_int) -> bool {
    let mut action = MaybeUninit::<libc::sigaction>::zeroed();
    // SAFETY: the signal is valid, and an all-zero `sigaction` too.
    unsafe {
        libc::sigaction(signal, ptr::null(), action.as_mut_ptr());
        action.assume_init().sa_sigaction == libc::SIG_IGN
    }
}

#[cfg(all(test, not(miri)))]
mod tests;
