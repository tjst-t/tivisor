//! What the output of a guest may do to the terminal of the user (chapter 6 of the serial
//! console).
//!
//! The guest can send any bytes. Some control sequences let a terminal answer, write to the
//! clipboard, or send other input later. So only those are passed on that are needed to draw,
//! and everything that is not in the table of the specification is dropped.

use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::os::unix::ffi::OsStrExt;

const BEL: u8 = 0x07;
const LF: u8 = 0x0A;
const SO: u8 = 0x0E;
const SI: u8 = 0x0F;
const CAN: u8 = 0x18;
const SUB: u8 = 0x1A;
const ESC: u8 = 0x1B;

/// More values, or larger ones, drop the whole sequence. If they were cut, it could mean
/// something else.
const MAX_VALUES: usize = 16;
const MAX_VALUE: u16 = 9999;
/// `CSI b` repeats a character.
const MAX_REPETITIONS: u16 = 999;
/// A string without an end hides at most this much.
const MAX_STRING: usize = 4096;
/// The hexadecimal digits after `ESC ] P` on the console of Linux.
const PALETTE_DIGITS: usize = 7;
/// These use the other screen.
const ALTERNATE_SCREENS: [u16; 3] = [47, 1047, 1049];

/// The characters that the terminal can show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Charset {
    /// Everything in Unicode.
    Utf8,
    /// Everything else is shown as `?`.
    Ascii,
}

impl Charset {
    /// The one that the variables of the environment choose for programs. `variable` returns
    /// the value of one.
    pub fn from_environment(variable: impl Fn(&str) -> Option<OsString>) -> Self {
        let names = ["LC_ALL", "LC_CTYPE", "LANG"];
        let locale = names
            .into_iter()
            .filter_map(variable)
            .find(|value| !value.is_empty());
        let is_utf8 = |locale: &OsStr| {
            // For example `de_DE.UTF-8@euro`.
            let mut parts = locale.as_bytes().splitn(2, |&b| b == b'.');
            let codeset = parts.nth(1).unwrap_or_default();
            let codeset = codeset.split(|&b| b == b'@').next().unwrap_or_default();
            codeset.eq_ignore_ascii_case(b"UTF-8") || codeset.eq_ignore_ascii_case(b"UTF8")
        };
        match locale.is_some_and(|locale| is_utf8(&locale)) {
            true => Self::Utf8,
            false => Self::Ascii,
        }
    }
}

/// What the last bytes were a part of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// Characters. The first bytes of one can be in [`Filter::character`].
    Text,
    /// After `ESC`. The first of the bytes before the last one, and whether there are more.
    Escape { between: Option<u8>, more: bool },
    /// After `ESC [`. The content is in [`Filter::sequence`].
    Sequence,
    /// A string for the terminal, for example a title, and how much of it was dropped.
    String { is_command: bool, length: usize },
    /// After `ESC ] P`, and how many digits are missing.
    Palette { missing: usize },
}

const ESCAPE: State = State::Escape {
    between: None,
    more: false,
};

/// A control sequence that begins with `ESC [`.
#[derive(Debug, Default)]
struct Sequence {
    /// The byte before the values, for example `?`.
    prefix: Option<u8>,
    /// What was read of the values.
    values: Vec<Value>,
    /// It is dropped, whatever the last byte is.
    is_refused: bool,
    /// A byte between the values and the last one was read, so there are no more values.
    has_between: bool,
}

/// One of the values of a sequence.
#[derive(Debug, Clone, Copy, Default)]
struct Value {
    /// `None` if there are no digits.
    number: Option<u16>,
    /// It follows a `:` and not a `;`.
    is_part: bool,
}

impl Sequence {
    /// Reads a byte that is not the last one. Returns `false` if it cannot be in a sequence.
    fn read(&mut self, byte: u8, is_first: bool) -> bool {
        match byte {
            b'<'..=b'?' if is_first => self.prefix = Some(byte),
            // Between the values and the last byte. Nothing with these is in the table.
            b' '..=b'/' => {
                self.is_refused = true;
                self.has_between = true;
            }
            b'0'..=b'?' if self.has_between => return false,
            b'0'..=b'9' => {
                let digit = u16::from(byte - b'0');
                let value = self.last();
                // At most 99,999, so this does not overflow.
                let number = u32::from(value.number.unwrap_or(0)) * 10 + u32::from(digit);
                match u16::try_from(number) {
                    Ok(number) if number <= MAX_VALUE => value.number = Some(number),
                    _ => self.is_refused = true,
                }
            }
            b';' | b':' => {
                self.last();
                if self.values.len() == MAX_VALUES {
                    self.is_refused = true;
                } else {
                    let is_part = byte == b':';
                    self.values.push(Value {
                        number: None,
                        is_part,
                    });
                }
            }
            _ => return false,
        }
        true
    }

    /// The value that is being read.
    fn last(&mut self) -> &mut Value {
        if self.values.is_empty() {
            self.values.push(Value::default());
        }
        let last = self.values.len() - 1;
        &mut self.values[last]
    }

    /// The sequence that the terminal gets, with this last byte.
    fn write(&mut self, last: u8, output: &mut Vec<u8>) {
        let has_parts = self.values.iter().any(|value| value.is_part);
        if self.is_refused || (has_parts && last != b'm') {
            return;
        }
        match self.prefix {
            None if self.is_allowed(last) => {}
            Some(b'?') if matches!(last, b'h' | b'l') => {
                self.values
                    .retain(|value| value.number.is_some_and(is_allowed_mode));
                if self.values.is_empty() {
                    return;
                }
            }
            _ => return,
        }
        output.extend([ESC, b'[']);
        output.extend(self.prefix);
        for (i, value) in self.values.iter().enumerate() {
            if i > 0 {
                output.push(if value.is_part { b':' } else { b';' });
            }
            if let Some(number) = value.number {
                // Writing to a vector does not fail.
                let _ = write!(output, "{number}");
            }
        }
        output.push(last);
    }

    /// Whether the table has this sequence without a prefix.
    fn is_allowed(&self, last: u8) -> bool {
        let are_at_most =
            |limit| (self.values.iter()).all(|value| value.number.is_none_or(|n| n <= limit));
        match last {
            // The cursor, tabs, and inserting and deleting.
            b'A'..=b'H' | b'`' | b'a' | b'd' | b'e' | b'f' => true,
            b'I' | b'Z' | b'@' | b'L' | b'M' | b'P' | b'K' | b'X' => true,
            // 3 would delete what the user can scroll back to.
            b'J' => are_at_most(2),
            // With more values, it is about the mouse.
            b'S' | b'T' => self.values.len() <= 1,
            b'b' => are_at_most(MAX_REPETITIONS),
            b'r' | b'm' => true,
            b'h' | b'l' => matches!(
                self.values[..],
                [Value {
                    number: Some(4),
                    ..
                }]
            ),
            // With values, these are other functions.
            b's' | b'u' => self.values.is_empty(),
            _ => false,
        }
    }
}

/// Whether `CSI ?` may switch this on and off.
fn is_allowed_mode(mode: u16) -> bool {
    // The kind of the arrow keys, wrapping, the cursor, the other screen, and marks around
    // pasted text.
    matches!(mode, 1 | 7 | 12 | 25 | 47 | 1047 | 1048 | 1049 | 2004)
}

/// Turns the output of a guest into what a terminal may get.
///
/// The parts of the output can end anywhere. The result only has whole characters and whole
/// sequences, and they are written anew. So it does not matter what a terminal does with wrong
/// ones.
#[derive(Debug)]
pub struct Filter {
    charset: Charset,
    state: State,
    /// The first bytes of a character in UTF-8, at most 3.
    character: Vec<u8>,
    sequence: Sequence,
    /// Nothing of the sequence was read yet.
    is_first: bool,
    /// The number with which the guest switched to the other screen, if it did not switch back.
    alternate: Option<u16>,
    /// As `alternate`, but also if it switched back since [`Self::take_entered`].
    entered: Option<u16>,
}

impl Filter {
    /// For a terminal with these characters.
    pub fn new(charset: Charset) -> Self {
        Self {
            charset,
            state: State::Text,
            character: Vec::with_capacity(4),
            sequence: Sequence::default(),
            is_first: true,
            alternate: None,
            entered: None,
        }
    }

    /// Adds to `output` what the terminal may get of `input`.
    pub fn filter(&mut self, input: &[u8], output: &mut Vec<u8>) {
        for &byte in input {
            // A byte that ends something without being a part of it is read again as text.
            while !self.read(byte, output) {
                self.state = State::Text;
            }
        }
    }

    /// The number of the mode that shows the other screen, if the guest uses that now.
    pub(super) fn alternate(&self) -> Option<u16> {
        self.alternate
    }

    /// As [`Self::alternate`], but also if the guest has only used it since the last call.
    pub(super) fn take_entered(&mut self) -> Option<u16> {
        self.entered.take()
    }

    /// Returns `false` if the byte is not a part of what comes before it. This does not happen
    /// in [`State::Text`] unless that has the first bytes of a character, which it then drops.
    fn read(&mut self, byte: u8, output: &mut Vec<u8>) -> bool {
        match self.state {
            State::Text => return self.read_text(byte, output),
            _ if byte == CAN || byte == SUB => self.state = State::Text,
            // Also the start of the end of a string, `ESC \`. That does nothing.
            _ if byte == ESC => self.state = ESCAPE,
            State::Escape { between, more } => match byte {
                b' '..=b'/' => {
                    self.state = State::Escape {
                        between: between.or(Some(byte)),
                        more: between.is_some(),
                    };
                }
                b'0'..=b'~' => {
                    self.state = State::Text;
                    match between {
                        None => self.read_escape(byte, output),
                        Some(set @ (b'(' | b')'))
                            if !more && matches!(byte, b'0' | b'A' | b'B') =>
                        {
                            output.extend([ESC, set, byte]);
                        }
                        Some(_) => {}
                    }
                }
                _ => return false,
            },
            State::Sequence => match byte {
                b'@'..=b'~' => {
                    self.state = State::Text;
                    let length = output.len();
                    self.sequence.write(byte, output);
                    if output.len() > length {
                        self.follow_screen(byte);
                    }
                }
                _ => {
                    let is_first = std::mem::replace(&mut self.is_first, false);
                    return self.sequence.read(byte, is_first);
                }
            },
            State::String { is_command, length } => match byte {
                BEL => self.state = State::Text,
                LF => return false,
                // These have no end.
                b'R' if is_command && length == 0 => self.state = State::Text,
                b'P' if is_command && length == 0 => {
                    self.state = State::Palette {
                        missing: PALETTE_DIGITS,
                    };
                }
                _ if length + 1 == MAX_STRING => self.state = State::Text,
                _ => {
                    self.state = State::String {
                        is_command,
                        length: length + 1,
                    };
                }
            },
            State::Palette { missing } => {
                if !byte.is_ascii_hexdigit() {
                    return false;
                }
                self.state = match missing {
                    1 => State::Text,
                    _ => State::Palette {
                        missing: missing - 1,
                    },
                };
            }
        }
        true
    }

    /// The byte after `ESC`.
    fn read_escape(&mut self, byte: u8, output: &mut Vec<u8>) {
        match byte {
            b'[' => {
                self.state = State::Sequence;
                self.sequence = Sequence::default();
                self.is_first = true;
            }
            b']' | b'P' | b'X' | b'^' | b'_' => {
                self.state = State::String {
                    is_command: byte == b']',
                    length: 0,
                };
            }
            b'7' | b'8' | b'D' | b'E' | b'M' | b'=' | b'>' => output.extend([ESC, byte]),
            _ => {}
        }
    }

    fn read_text(&mut self, byte: u8, output: &mut Vec<u8>) -> bool {
        if self.character.is_empty() && byte.is_ascii() {
            match byte {
                ESC => self.state = ESCAPE,
                b' '..=b'~' | BEL..=LF | b'\r' | SO | SI => output.push(byte),
                _ => {}
            }
            return true;
        }
        self.character.push(byte);
        let character = match std::str::from_utf8(&self.character) {
            Ok(text) => text.chars().next(),
            Err(error) if error.error_len().is_none() => return true,
            Err(_) => None,
        };
        // Only the last byte can be wrong, because the others were not. It can start something
        // else, unless it is the only one.
        let is_used = character.is_some() || self.character.len() == 1;
        self.character.clear();
        self.write_character(character.unwrap_or(char::REPLACEMENT_CHARACTER), output);
        is_used
    }

    /// Writes a character that is not in ASCII.
    fn write_character(&self, character: char, output: &mut Vec<u8>) {
        match character {
            // More control characters, and those that change the order of the text.
            '\u{80}'..='\u{9F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' => {}
            _ if self.charset == Charset::Ascii => output.push(b'?'),
            _ => output.extend(character.encode_utf8(&mut [0; 4]).as_bytes()),
        }
    }

    /// Remembers which screen is shown after the sequence that was just written.
    fn follow_screen(&mut self, last: u8) {
        if self.sequence.prefix.is_none() {
            return;
        }
        let mut modes = self.sequence.values.iter().filter_map(|v| v.number);
        if let Some(mode) = modes.rfind(|mode| ALTERNATE_SCREENS.contains(mode)) {
            self.alternate = (last == b'h').then_some(mode);
            self.entered = self.alternate.or(self.entered);
        }
    }
}

/// Shows the other screen, with the mode of [`Filter::alternate`].
pub(super) fn enter_screen(mode: u16) -> Vec<u8> {
    format!("\x1b[?{mode}h").into_bytes()
}

/// What ends the changes of a guest to the screen, at the start of a new line. `alternate` is the
/// number of the mode if the other screen is shown.
pub(super) fn reset_screen(alternate: Option<u16>) -> Vec<u8> {
    // A sequence that was only written in part must not swallow the next one.
    let mut output = vec![CAN];
    if let Some(mode) = alternate {
        let _ = write!(output, "\x1b[?{mode}l");
    }
    // Scrolling in all lines moves the cursor, so that is saved. Then the characters, the colors,
    // inserting, wrapping, the cursor, and the keys.
    output.extend(b"\x1b7\x1b[r\x1b8\x0f\x1b(B\x1b)B\x1b[0m\x1b[4l\x1b[?7h\x1b[?25h\x1b[?1l");
    output.extend(b"\x1b[?2004l\x1b>\r\n");
    output
}

/// A message of this program between the output of a guest. That cannot hide it with colors, and
/// continues where it was.
pub(super) fn notice(text: &str) -> Vec<u8> {
    let mut output = b"\x1b7\x0f\x1b(B\x1b[0m\r\n".to_vec();
    for line in text.lines() {
        let line = line.chars().filter(|c| !c.is_control());
        output.extend(line.collect::<String>().as_bytes());
        output.extend(b"\r\n");
    }
    output.extend(b"\x1b8");
    output
}

#[cfg(test)]
mod tests;
