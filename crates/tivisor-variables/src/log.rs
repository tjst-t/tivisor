//! Messages on the standard error, which must never make the guest wait.

use std::fmt;
use std::path::Path;
use std::time::{Duration, Instant};

/// A pipe has room for so much whenever `poll` says that it has room at all (`PIPE_BUF`).
const MAX_LINE: usize = 1024;
/// How often the same kind of problem is written.
const PERIOD: Duration = Duration::from_secs(60);

/// Writes lines, or drops them if whoever reads them does not keep up.
///
/// Others can write to the same file, for example the VMM, and one of them may use the last room between
/// the two calls here. Then a write can still wait. The file must not be changed to prevent that,
/// because it belongs to all of them.
#[derive(Debug, Default)]
pub(crate) struct Log {
    dropped: u64,
    /// What the reason for the end of the process begins with.
    store: String,
    has_reason: bool,
}

impl Log {
    pub(crate) fn for_store(path: &Path) -> Self {
        Self {
            store: format!("the store {path:?}: "),
            ..Self::default()
        }
    }

    /// Why the process ends. Only the first one is written, so this can come as soon as the reason is
    /// known: **before the VMM hears of it.** A VMM that asks `keep` for another process ends this one at
    /// once.
    pub(crate) fn reason(&mut self, text: impl fmt::Display) {
        if !self.has_reason {
            self.has_reason = true;
            let store = std::mem::take(&mut self.store);
            self.write(format_args!("{store}{text}"));
        }
    }

    pub(crate) fn write(&mut self, text: impl fmt::Display) {
        if self.dropped > 0 {
            let line = format!(
                "{} messages were dropped, because nobody has read them",
                self.dropped
            );
            if !write_line(&line) {
                self.dropped += 1;
                return;
            }
            self.dropped = 0;
        }
        if !write_line(&text.to_string()) {
            self.dropped += 1;
        }
    }
}

fn write_line(text: &str) -> bool {
    let mut line = String::from("tivisor-variables: ");
    // Whoever chooses a name could otherwise change the terminal, or invent messages.
    line.extend(text.chars().map(|c| match c {
        ' '..='~' => c,
        _ => '?',
    }));
    if line.len() >= MAX_LINE {
        line.truncate(MAX_LINE - 4);
        line.push_str("...");
    }
    line.push('\n');
    let mut entry = libc::pollfd {
        fd: libc::STDERR_FILENO,
        events: libc::POLLOUT,
        revents: 0,
    };
    // SAFETY: there is one entry, which is valid for the call.
    let ready = unsafe { libc::poll(&raw mut entry, 1, 0) };
    if ready != 1 || entry.revents & libc::POLLOUT == 0 {
        return false;
    }
    // SAFETY: the line is valid for the call.
    let written = unsafe { libc::write(libc::STDERR_FILENO, line.as_ptr().cast(), line.len()) };
    usize::try_from(written) == Ok(line.len())
}

/// Counts problems that a guest can cause as often as it wants.
#[derive(Debug, Default)]
pub(crate) struct Repeated {
    last: Option<Instant>,
    count: u64,
}

impl Repeated {
    /// How many there were since the last message, if it is time for another one.
    pub(crate) fn add(&mut self, now: Instant) -> Option<u64> {
        self.count += 1;
        let is_due = self
            .last
            .is_none_or(|last| now.saturating_duration_since(last) >= PERIOD);
        is_due.then(|| {
            self.last = Some(now);
            std::mem::take(&mut self.count)
        })
    }
}
