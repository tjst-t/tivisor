//! The keys that the user presses. All of them are for the guest, except for the one after Ctrl+]
//! (chapter 4 of the serial console).

use std::time::{Duration, Instant};

/// Ctrl+].
pub const PREFIX: u8 = 0x1D;
/// A user who only knows this key from other programs gets the help after this time.
pub const HELP_DELAY: Duration = Duration::from_secs(1);
/// The bytes of one key arrive together. After this time, a new one begins.
const KEY_TIME: Duration = Duration::from_millis(100);

const ESC: u8 = 0x1B;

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
    /// After `ESC [`.
    Sequence { is_first: bool },
    /// After `ESC O`.
    Short,
    /// One more byte.
    Last,
    /// This many bytes of a character in UTF-8.
    Character(u8),
}

/// Finds the keys for this program.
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

    /// Reads what the terminal has sent until `now`, and adds to `guest` what is for the guest.
    pub fn read(&mut self, input: &[u8], now: Instant, guest: &mut Vec<u8>) -> Wishes {
        let mut wishes = Wishes::default();
        if let State::Rest(_, last) = self.0
            && now.saturating_duration_since(last) >= KEY_TIME
        {
            self.0 = State::Guest;
        }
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

    /// How long until [`Self::needs_help`] can be true without another key.
    pub fn time_until_help(&self, now: Instant) -> Option<Duration> {
        let State::Prefix(Some(since)) = self.0 else {
            return None;
        };
        Some(HELP_DELAY.saturating_sub(now.saturating_duration_since(since)))
    }

    /// Whether the user seems not to know what to press after Ctrl+]. Only true once for each.
    pub fn needs_help(&mut self, now: Instant) -> bool {
        let is_due = self.time_until_help(now) == Some(Duration::ZERO);
        if is_due {
            self.0 = State::Prefix(None);
        }
        is_due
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

    /// Whether the byte belongs to the key, and what can follow.
    fn read(self, byte: u8) -> (bool, Option<Self>) {
        match (self, byte) {
            (Self::Character(missing), 0x80..=0xBF) => {
                let missing = missing - 1;
                (true, (missing > 0).then_some(Self::Character(missing)))
            }
            // Never swallow the way out.
            (Self::Character(_), _) | (_, PREFIX) => (false, None),
            // With Alt, some terminals send another ESC before the key.
            (Self::Escape, ESC) => (true, Some(Self::Escape)),
            (Self::Escape, b'[') => (true, Some(Self::Sequence { is_first: true })),
            (Self::Escape, b'O') => (true, Some(Self::Short)),
            // Some terminals tell here that Shift or Ctrl is pressed.
            (Self::Short, b'0'..=b'9' | b';') => (true, Some(Self::Short)),
            (Self::Escape | Self::Short, _) => (true, Self::after(byte)),
            (Self::Sequence { .. }, b' '..=b'?') => {
                (true, Some(Self::Sequence { is_first: false }))
            }
            // F1 to F5 on the console of Linux.
            (Self::Sequence { is_first: true }, b'[') => (true, Some(Self::Last)),
            (Self::Sequence { .. }, b'@'..=b'~') | (Self::Last, _) => (true, None),
            (Self::Sequence { .. }, _) => (false, None),
        }
    }
}

#[cfg(test)]
mod tests;
