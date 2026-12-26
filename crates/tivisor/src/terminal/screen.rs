//! What the output that a terminal has got has changed there, apart from the text.
//!
//! This only reads what the [`Filter`](super::Filter) writes, so it does not have to handle wrong
//! sequences.

use std::io::Write;

const SO: u8 = 0x0E;
const SI: u8 = 0x0F;
pub(super) const CAN: u8 = 0x18;
const ESC: u8 = 0x1B;

/// These show the other screen.
const ALTERNATE: [u16; 3] = [47, 1047, 1049];
/// These save the cursor and restore it.
const CURSOR: [u16; 2] = [1048, 1049];

/// The state of a terminal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Screen {
    /// The mode that shows the other screen, if it is shown.
    alternate: Option<u16>,
    /// The first and the last line that scroll, if these are not all.
    region: Option<(u16, u16)>,
    /// `CSI ? 1 h`: other sequences for the arrow keys.
    has_cursor_keys: bool,
    /// `ESC =`: the same for the number pad.
    has_keypad: bool,
    /// `CSI ? 2004 h`: marks around pasted text.
    marks_paste: bool,
    is_cursor_hidden: bool,
    /// New text does not continue on the next line.
    has_no_wrap: bool,
    /// New text moves the old text.
    inserts: bool,
    /// The two sets of characters, as the byte after `ESC (` and `ESC )`.
    sets: [u8; 2],
    /// The second one is used, after SO.
    is_second: bool,
    /// `is_second` when the cursor was saved.
    was_second: bool,
    /// The console of Linux may look for control characters in every single byte, also in a part of
    /// a character in UTF-8. SO and `CSI 11 m` do that, and SI ends it.
    may_read_bytes: bool,
}

impl Default for Screen {
    fn default() -> Self {
        Self {
            alternate: None,
            region: None,
            has_cursor_keys: false,
            has_keypad: false,
            marks_paste: false,
            is_cursor_hidden: false,
            has_no_wrap: false,
            inserts: false,
            sets: *b"BB",
            is_second: false,
            was_second: false,
            may_read_bytes: false,
        }
    }
}

/// The length of the character or sequence at the start of filtered output, which is not empty.
fn length_of_first(output: &[u8]) -> usize {
    let length = match output {
        [ESC, b'[', rest @ ..] => {
            let last = rest.iter().position(|b| matches!(b, b'@'..=b'~'));
            last.map_or(output.len(), |last| 2 + last + 1)
        }
        [ESC, b'(' | b')', ..] => 3,
        [ESC, ..] => 2,
        [0xF0..=0xFF, ..] => 4,
        [0xE0..=0xEF, ..] => 3,
        [0xC0..=0xDF, ..] => 2,
        _ => 1,
    };
    length.min(output.len())
}

impl Screen {
    /// Follows the first `written` bytes of filtered output, which starts with a whole character or
    /// sequence. Returns the length of those that were written completely.
    pub(super) fn follow(&mut self, output: &[u8], written: usize) -> usize {
        let mut done = 0;
        while done < written {
            let end = done + length_of_first(&output[done..]);
            if end > written {
                break;
            }
            self.follow_one(&output[done..end]);
            done = end;
        }
        done
    }

    fn follow_one(&mut self, unit: &[u8]) {
        match *unit {
            [SO] => (self.is_second, self.may_read_bytes) = (true, true),
            [SI] => (self.is_second, self.may_read_bytes) = (false, false),
            [ESC, b'7'] => self.save_cursor(),
            [ESC, b'8'] => self.restore_cursor(),
            [ESC, b'='] => self.has_keypad = true,
            [ESC, b'>'] => self.has_keypad = false,
            [ESC, b'(', set] => self.sets[0] = set,
            [ESC, b')', set] => self.sets[1] = set,
            [ESC, b'[', b'?', ref modes @ .., last @ (b'h' | b'l')] => {
                for mode in numbers(modes) {
                    self.set_mode(mode, last == b'h');
                }
            }
            [ESC, b'[', ref values @ .., last] => match last {
                b's' => self.save_cursor(),
                b'u' => self.restore_cursor(),
                b'h' | b'l' => self.inserts = last == b'h',
                b'r' => {
                    let mut values = numbers(values);
                    let lines = (values.next().unwrap_or(0), values.next().unwrap_or(0));
                    self.region = (lines != (0, 0)).then_some(lines);
                }
                // The number can also be a part of a color. Then nothing is lost.
                b'm' if numbers(values).any(|n| matches!(n, 11 | 12)) => {
                    self.may_read_bytes = true;
                }
                _ => {}
            },
            _ => {}
        }
    }

    fn save_cursor(&mut self) {
        self.was_second = self.is_second;
    }

    /// Terminals restore the set of characters too.
    fn restore_cursor(&mut self) {
        self.is_second = self.was_second;
        self.may_read_bytes = true;
    }

    fn set_mode(&mut self, mode: u16, is_on: bool) {
        match mode {
            1 => self.has_cursor_keys = is_on,
            7 => self.has_no_wrap = !is_on,
            25 => self.is_cursor_hidden = !is_on,
            2004 => self.marks_paste = is_on,
            _ => {}
        }
        if ALTERNATE.contains(&mode) {
            self.alternate = is_on.then_some(mode);
        }
        if CURSOR.contains(&mode) {
            match is_on {
                true => self.save_cursor(),
                false => self.restore_cursor(),
            }
        }
    }

    /// Writes a character that is not in ASCII, so that every terminal reads it as one.
    pub(super) fn write_character(&mut self, character: char, output: &mut Vec<u8>) {
        let start = output.len();
        if self.may_read_bytes {
            output.push(SI);
        }
        output.extend(character.encode_utf8(&mut [0; 4]).as_bytes());
        if self.may_read_bytes && self.is_second {
            output.push(SO);
        }
        self.follow(&output[start..], output.len() - start);
    }

    /// Starts lines of this program, and returns what [`Self::end_notice`] needs. The guest cannot
    /// hide them, and continues where it was, but what it had saved of the cursor is lost.
    pub(super) fn start_notice(&mut self, output: &mut Vec<u8>) -> Self {
        let before = self.clone();
        let start = output.len();
        // Outside of the region that scrolls, all lines could be at the same place. This moves the
        // cursor. Always, because terminals differ in which regions they ignore as invalid.
        output.extend(b"\x1b7\x1b[r\x1b8");
        output.extend(b"\x0f\x1b(B\x1b[0m\x1b[4l\x1b[?7h\r\n");
        self.follow(&output[start..], output.len() - start);
        before
    }

    /// Lets the guest continue after a whole line.
    pub(super) fn end_notice(&mut self, before: &Self, output: &mut Vec<u8>) {
        let start = output.len();
        if let Some((first, last)) = before.region {
            let _ = write!(output, "\x1b[{first};{last}r");
        }
        output.extend([ESC, b'(', before.sets[0]]);
        output.extend(b"\x1b8");
        for (is_changed, sequence) in [
            (before.is_second, &b"\x0e"[..]),
            (before.inserts, b"\x1b[4h"),
            (before.has_no_wrap, b"\x1b[?7l"),
        ] {
            if is_changed {
                output.extend(sequence);
            }
        }
        self.follow(&output[start..], output.len() - start);
    }

    /// What ends all changes, at the start of a new line.
    pub(super) fn reset(&self) -> Vec<u8> {
        // A sequence that was only written in part must not swallow the next one.
        let mut output = vec![CAN];
        output.extend(self.restart());
        output.extend(b"\r\n");
        output
    }

    /// What ends all changes when the firmware of the next VM starts. It assumes a new terminal.
    /// For example, an editor before a reset could leave other sequences for the arrow keys, which
    /// the firmware reads as Esc.
    pub(super) fn restart(&self) -> Vec<u8> {
        let mut output = Vec::new();
        if let Some(mode) = self.alternate {
            let _ = write!(output, "\x1b[?{mode}l");
        }
        output.extend(Self::RESET_MODES);
        output
    }

    /// Scrolling in all lines moves the cursor, so that is saved. Then the characters, the
    /// colors, inserting, wrapping, the cursor, and the keys. Always all of them, because only the
    /// other screen makes a difference if it was not shown.
    const RESET_MODES: &[u8] = b"\x1b7\x1b[r\x1b8\x0f\x1b(B\x1b)B\x1b[0m\x1b[4l\x1b[?7h\x1b[?25h\
        \x1b[?1l\x1b[?2004l\x1b>";

    /// What makes these changes again after [`Self::reset`]. The guest does not know about that.
    pub(super) fn repeat(&self) -> Vec<u8> {
        // If the terminal has not taken all of the reset, a sequence can be incomplete, and the set
        // of characters can be any.
        let mut output = vec![CAN, SI];
        if let Some(mode) = self.alternate {
            let _ = write!(output, "\x1b[?{mode}h");
        }
        if let Some((first, last)) = self.region {
            let _ = write!(output, "\x1b7\x1b[{first};{last}r\x1b8\x0f");
        }
        output.extend([ESC, b'(', self.sets[0], ESC, b')', self.sets[1]]);
        for (is_changed, sequence) in [
            (self.is_second, &b"\x0e"[..]),
            (self.inserts, b"\x1b[4h"),
            (self.has_no_wrap, b"\x1b[?7l"),
            (self.is_cursor_hidden, b"\x1b[?25l"),
            (self.has_cursor_keys, b"\x1b[?1h"),
            (self.has_keypad, b"\x1b="),
            (self.marks_paste, b"\x1b[?2004h"),
        ] {
            if is_changed {
                output.extend(sequence);
            }
        }
        output
    }
}

/// The numbers in the values of a sequence. A missing one is 0.
fn numbers(values: &[u8]) -> impl Iterator<Item = u16> {
    // Not larger than 9999.
    let add = |number: u16, digit: &u8| {
        number
            .wrapping_mul(10)
            .wrapping_add(u16::from(digit - b'0'))
    };
    let parts = values.split(|b| matches!(b, b';' | b':'));
    parts.map(move |digits| digits.iter().fold(0, add))
}

#[cfg(test)]
mod tests;
