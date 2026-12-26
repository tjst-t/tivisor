//! The keys that the user presses. All of them are for the guest, except for the one after Ctrl+]
//! (chapter 4 of the serial console).

use std::time::{Duration, Instant};

/// Ctrl+].
pub const PREFIX: u8 = 0x1D;
/// A user who only knows this key from other programs gets the help after this time.
pub const HELP_DELAY: Duration = Duration::from_secs(1);
/// The bytes of one key arrive together. After this time, a new one begins.
const KEY_GAP: Duration = Duration::from_millis(100);
/// The same after `ESC [`, which is hardly a key of its own, and in a pasted text. Longer, because
/// the rest would be commands for the guest.
const PASTE_GAP: Duration = Duration::from_secs(1);

const ESC: u8 = 0x1B;
/// What a terminal sends before a pasted text if the guest has asked for that, after `ESC [` and
/// before `~`.
const PASTE_START: &[u8] = b"200";
/// What it sends after the text.
const PASTE_END: &[u8] = b"\x1b[201~";

/// What the user wants from this program.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Wishes {
    /// To leave the console. Everything after that is not read.
    pub leave: bool,
    /// To see the help.
    pub help: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// The keys are for the guest.
    Guest,
    /// After Ctrl+], since this time. The help was shown if there is none.
    Prefix(Option<Instant>),
    /// The rest of a key that is dropped, and when the last byte came.
    Rest(Rest, Instant),
}

/// What can still belong to a key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rest {
    /// After ESC.
    Escape,
    /// After `ESC [`. How many bytes of the values were read, and whether these are the first of
    /// [`PASTE_START`].
    Sequence { length: usize, is_paste: bool },
    /// In a pasted text, after this many bytes of [`PASTE_END`].
    Paste { matched: usize },
    /// After `ESC O`.
    Short,
    /// One more byte.
    Last,
    /// This many bytes of a character in UTF-8.
    Character(u8),
}

/// Finds the keys for this program.
///
/// Some keys only end when nothing follows. So the caller waits for input for at most
/// [`Self::timeout`]. Then it takes the time, and reads. If there is no input, it calls
/// [`Self::handle_timeout`] with that time. So a key does not end early if the input was there in
/// time and only this process was slow. With the time after the read, the rest of a pasted text
/// could reach the guest.
#[derive(Debug)]
pub struct Keys(State);

impl Default for Keys {
    fn default() -> Self {
        Self::new()
    }
}

impl Keys {
    /// Before the first key.
    pub fn new() -> Self {
        Self(State::Guest)
    }

    /// Reads what the terminal has sent, and adds to `guest` what is for the guest. `now` is a time
    /// after the terminal was read.
    pub fn read(&mut self, input: &[u8], now: Instant, guest: &mut Vec<u8>) -> Wishes {
        let mut wishes = Wishes::default();
        for &byte in input {
            if let State::Rest(rest, _) = self.0 {
                let (is_used, rest) = rest.read(byte);
                self.0 = rest.map_or(State::Guest, |rest| State::Rest(rest, now));
                if is_used {
                    continue;
                }
            }
            match self.0 {
                State::Prefix(_) => {
                    self.0 = State::Guest;
                    match byte {
                        b'q' => {
                            wishes.leave = true;
                            return wishes;
                        }
                        PREFIX => guest.push(PREFIX),
                        _ => {
                            wishes.help = true;
                            if let Some(rest) = Rest::after(byte) {
                                self.0 = State::Rest(rest, now);
                            }
                        }
                    }
                }
                _ if byte == PREFIX => self.0 = State::Prefix(Some(now)),
                _ => guest.push(byte),
            }
        }
        wishes
    }

    /// How long until [`Self::handle_timeout`] has something to do if there is no other key.
    pub fn timeout(&self, now: Instant) -> Option<Duration> {
        let (since, limit) = match self.0 {
            State::Prefix(Some(since)) => (since, HELP_DELAY),
            State::Rest(rest, last) => (last, rest.gap()),
            State::Guest | State::Prefix(None) => return None,
        };
        Some(limit.saturating_sub(now.saturating_duration_since(since)))
    }

    /// To be called when a read has found no input. `empty_at` is a time before that read. Has no
    /// effect if [`Self::timeout`] was not over then. If the rest of a key or of a pasted text has not
    /// come, the next key is for the guest again. Returns whether to show the help, because the
    /// user seems not to know what to press after Ctrl+]. This is only true once for each.
    pub fn handle_timeout(&mut self, empty_at: Instant) -> bool {
        if self.timeout(empty_at) != Some(Duration::ZERO) {
            return false;
        }
        let needs_help = matches!(self.0, State::Prefix(_));
        self.0 = match needs_help {
            true => State::Prefix(None),
            false => State::Guest,
        };
        needs_help
    }
}

impl Rest {
    /// What can follow the first byte of a key.
    fn after(first: u8) -> Option<Self> {
        match first {
            ESC => Some(Self::Escape),
            0xC2..=0xDF => Some(Self::Character(1)),
            0xE0..=0xEF => Some(Self::Character(2)),
            0xF0..=0xF4 => Some(Self::Character(3)),
            _ => None,
        }
    }

    /// The key has ended if nothing comes for this time.
    fn gap(self) -> Duration {
        match self {
            Self::Sequence { .. } | Self::Paste { .. } => PASTE_GAP,
            Self::Escape | Self::Short | Self::Last | Self::Character(_) => KEY_GAP,
        }
    }

    /// Whether the byte belongs to the key, and what can follow.
    fn read(self, byte: u8) -> (bool, Option<Self>) {
        match (self, byte) {
            (Self::Character(missing), 0x80..=0xBF) => {
                let missing = missing - 1;
                (true, (missing > 0).then_some(Self::Character(missing)))
            }
            // Also Ctrl+], which is a part of the text here.
            (Self::Paste { matched }, _) => {
                let matched = match byte {
                    _ if byte == PASTE_END[matched] => matched + 1,
                    // Only the first byte can start it again.
                    ESC => 1,
                    _ => 0,
                };
                let is_end = matched == PASTE_END.len();
                (true, (!is_end).then_some(Self::Paste { matched }))
            }
            // Never swallow the way out.
            (Self::Character(_), _) | (_, PREFIX) => (false, None),
            // With Alt, some terminals send another ESC before the key.
            (Self::Escape, ESC) => (true, Some(Self::Escape)),
            (Self::Escape, b'[') => (
                true,
                Some(Self::Sequence {
                    length: 0,
                    is_paste: true,
                }),
            ),
            (Self::Escape, b'O') => (true, Some(Self::Short)),
            // Some terminals tell here that Shift or Ctrl is pressed.
            (Self::Short, b'0'..=b'9' | b';') => (true, Some(Self::Short)),
            (Self::Escape | Self::Short, _) => (true, Self::after(byte)),
            (Self::Sequence { length, is_paste }, b' '..=b'?') => {
                let is_paste = is_paste && PASTE_START.get(length) == Some(&byte);
                let length = length.saturating_add(1);
                (true, Some(Self::Sequence { length, is_paste }))
            }
            (Self::Sequence { length, is_paste }, b'~')
                if is_paste && length == PASTE_START.len() =>
            {
                (true, Some(Self::Paste { matched: 0 }))
            }
            // F1 to F5 on the console of Linux.
            (Self::Sequence { length: 0, .. }, b'[') => (true, Some(Self::Last)),
            (Self::Sequence { .. }, b'@'..=b'~') | (Self::Last, _) => (true, None),
            (Self::Sequence { .. }, _) => (false, None),
        }
    }
}

#[cfg(test)]
mod tests;
