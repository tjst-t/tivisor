//! What the output of a guest may do to the terminal of the user (chapter 6 of the serial
//! console).
//!
//! The guest can send any bytes. Some control sequences let a terminal answer, write to the
//! clipboard, or send other input later. So only those are passed on that are needed to draw,
//! and everything that is not in the table of the specification is dropped.

use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::os::unix::ffi::OsStrExt;

use super::screen::Screen;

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

    /// `CSI = 3 h`, which chooses a kind of screen. UEFI firmware sends it at its start.
    fn is_start_of_firmware(&self, last: u8) -> bool {
        let is_three = matches!(
            self.values[..],
            [Value {
                number: Some(3),
                ..
            }]
        );
        !self.is_refused && self.prefix == Some(b'=') && last == b'h' && is_three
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
    // pasted text. Not whether the cursor blinks (12), because nobody knows what the user had
    // before.
    matches!(mode, 1 | 7 | 25 | 47 | 1047 | 1048 | 1049 | 2004)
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
    /// The terminal after the output until now.
    screen: Screen,
    /// The terminal has got nothing since [`Screen::restart`].
    is_restarted: bool,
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
            screen: Screen::default(),
            is_restarted: false,
        }
    }

    /// Something else may have written to the terminal.
    pub(super) fn has_lost_terminal(&mut self) {
        self.is_restarted = false;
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

    /// Adds a message of this program to `output`. Its lines come after what the guest has shown.
    pub fn notice(&mut self, text: &str, output: &mut Vec<u8>) {
        self.is_restarted = false;
        let before = self.screen.start_notice(output);
        for line in text.lines() {
            for character in line.chars() {
                match character {
                    ' '..='~' => output.push(character as u8),
                    '\0'..='\x7F' => {}
                    _ => self.write_character(character, output),
                }
            }
            output.extend(b"\r\n");
        }
        self.screen.end_notice(&before, output);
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
                            self.write_sequence(&[ESC, set, byte], output);
                        }
                        Some(_) => {}
                    }
                }
                _ => return false,
            },
            State::Sequence => match byte {
                b'@'..=b'~' => {
                    self.state = State::Text;
                    if !self.sequence.is_start_of_firmware(byte) {
                        let mut sequence = Vec::new();
                        self.sequence.write(byte, &mut sequence);
                        self.write_sequence(&sequence, output);
                    } else if !self.is_restarted {
                        // It is much longer than what the guest has sent. If there was nothing in
                        // between, it would only change the colors and the set of characters that
                        // the terminal has saved with the cursor.
                        self.write_sequence(&self.screen.restart(), output);
                        self.is_restarted = true;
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
            // `k` is for the title of a window in tmux and screen.
            b']' | b'P' | b'X' | b'^' | b'_' | b'k' => {
                self.state = State::String {
                    is_command: byte == b']',
                    length: 0,
                };
            }
            b'7' | b'8' | b'D' | b'E' | b'M' | b'=' | b'>' => {
                self.write_sequence(&[ESC, byte], output);
            }
            _ => {}
        }
    }

    fn read_text(&mut self, byte: u8, output: &mut Vec<u8>) -> bool {
        if self.character.is_empty() && byte.is_ascii() {
            match byte {
                ESC => self.state = ESCAPE,
                b' '..=b'~' | BEL..=LF | b'\r' | SO | SI => self.write_sequence(&[byte], output),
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
    fn write_character(&mut self, character: char, output: &mut Vec<u8>) {
        match character {
            // More control characters, and those that change the order of the text.
            '\u{80}'..='\u{9F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' => return,
            _ if self.charset == Charset::Ascii => output.push(b'?'),
            _ => self.screen.write_character(character, output),
        }
        self.is_restarted = false;
    }

    /// Writes something in ASCII, or nothing if it is empty.
    fn write_sequence(&mut self, sequence: &[u8], output: &mut Vec<u8>) {
        self.is_restarted &= sequence.is_empty();
        self.screen.follow(sequence, sequence.len());
        output.extend(sequence);
    }
}

#[cfg(test)]
mod tests;
