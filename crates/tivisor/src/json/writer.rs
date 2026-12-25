//! Writes a message directly as text.

#[cfg(debug_assertions)]
use std::collections::BTreeSet;
use std::fmt;

use super::{MAX_INTEGER, MESSAGE_SIZE};

/// The end of a string that was shortened.
const ELLIPSIS: char = '…';

/// The message would be larger than [`MESSAGE_SIZE`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TooLong;

impl fmt::Display for TooLong {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the message to send is too large")
    }
}

impl std::error::Error for TooLong {}

/// Why a request cannot be sent as the user wants it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UnwritableRequest {
    TooLong,
    IntegerOutOfRange,
    /// A string contains a NUL character.
    Nul,
}

impl fmt::Display for UnwritableRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLong => TooLong.fmt(f),
            Self::IntegerOutOfRange => {
                f.write_str("a number in the request is too large or too small")
            }
            Self::Nul => f.write_str("a string in the request contains a NUL character"),
        }
    }
}

impl std::error::Error for UnwritableRequest {}

/// Returns one object with the members that `write` writes, and the NUL byte at its end. For what
/// a server sends. A value that JSON or the reader does not allow is replaced by a similar one,
/// because a reply that is almost right is better than none.
pub(crate) fn write_message(write: impl FnOnce(&mut ObjectWriter<'_>)) -> Result<Vec<u8>, TooLong> {
    // Without `is_request`, there is no other error.
    write_with(false, write).map_err(|_| TooLong)
}

/// Like [`write_message`], but for what a client sends: a value that would have to be replaced is
/// an error, because the server would do something else than the user wants.
pub(crate) fn write_request(
    write: impl FnOnce(&mut ObjectWriter<'_>),
) -> Result<Vec<u8>, UnwritableRequest> {
    write_with(true, write)
}

fn write_with(
    is_request: bool,
    write: impl FnOnce(&mut ObjectWriter<'_>),
) -> Result<Vec<u8>, UnwritableRequest> {
    let mut output = Output {
        text: String::new(),
        error: None,
        is_request,
    };
    output.object(write);
    if let Some(error) = output.error {
        return Err(error);
    }
    let mut message = output.text.into_bytes();
    message.push(0);
    Ok(message)
}

struct Output {
    /// Leaves room for the NUL byte.
    text: String,
    /// The first error. Something is missing, and nothing more is added.
    error: Option<UnwritableRequest>,
    is_request: bool,
}

impl Output {
    fn push(&mut self, more: &str) {
        if more.len() >= MESSAGE_SIZE - self.text.len() {
            self.fail(UnwritableRequest::TooLong);
        }
        if self.error.is_none() {
            self.text.push_str(more);
        }
    }

    fn fail(&mut self, error: UnwritableRequest) {
        self.error.get_or_insert(error);
    }

    fn object(&mut self, write: impl FnOnce(&mut ObjectWriter<'_>)) {
        self.push("{");
        write(&mut ObjectWriter {
            output: self,
            is_empty: true,
            names: Names::default(),
        });
        self.push("}");
    }

    fn string(&mut self, string: &str) {
        self.push("\"");
        let mut piece = String::new();
        for character in string.chars() {
            if character == '\0' && self.is_request {
                self.fail(UnwritableRequest::Nul);
            }
            if self.error.is_some() {
                return;
            }
            piece.clear();
            escape(character, &mut piece);
            self.push(&piece);
        }
        self.push("\"");
    }
}

/// Appends a character as it has to be inside of a string. [`super::read_message`] refuses NUL,
/// so that is replaced.
///
/// JSON does not need the escapes for U+007F to U+009F, but some terminals treat these as control
/// characters, and the message can be shown on one.
fn escape(character: char, output: &mut String) {
    match character {
        '"' => output.push_str("\\\""),
        '\\' => output.push_str("\\\\"),
        '\n' => output.push_str("\\n"),
        '\r' => output.push_str("\\r"),
        '\t' => output.push_str("\\t"),
        '\0' => output.push(char::REPLACEMENT_CHARACTER),
        // None is above U+009F.
        _ if character.is_control() => {
            output.push_str(&format!("\\u{:04x}", u32::from(character)));
        }
        _ => output.push(character),
    }
}

/// Escapes text that can contain any bytes, up to `limit` bytes of the result. If that is not
/// enough, the result ends with an ellipsis, which counts too.
fn escape_shortened(text: &[u8], limit: usize) -> String {
    let mut result = String::new();
    // Where the ellipsis would still fit.
    let mut end = 0;
    for chunk in text.utf8_chunks() {
        let invalid = (!chunk.invalid().is_empty()).then_some(char::REPLACEMENT_CHARACTER);
        for character in chunk.valid().chars().chain(invalid) {
            escape(character, &mut result);
            if result.len() > limit {
                result.truncate(end);
                if limit >= ELLIPSIS.len_utf8() {
                    result.push(ELLIPSIS);
                }
                return result;
            }
            if result.len() + ELLIPSIS.len_utf8() <= limit {
                end = result.len();
            }
        }
    }
    result
}

/// The names of an object that were used. Only a debug build has them, because a second one is a
/// defect that does not depend on the input.
#[derive(Default)]
struct Names {
    #[cfg(debug_assertions)]
    used: BTreeSet<String>,
}

impl Names {
    fn add(&mut self, _name: &str) {
        #[cfg(debug_assertions)]
        assert!(
            self.used.insert(_name.to_owned()),
            "the member {_name:?} is written twice"
        );
    }
}

/// Writes the members of an object.
pub(crate) struct ObjectWriter<'a> {
    output: &'a mut Output,
    is_empty: bool,
    names: Names,
}

impl ObjectWriter<'_> {
    /// Begins the next member. Each name can have a value only once, which only a debug build
    /// checks. A member without a value is omitted, which means the same as `null`.
    pub(crate) fn member<'a>(&'a mut self, name: &'a str) -> ValueWriter<'a> {
        ValueWriter {
            output: self.output,
            is_first: &mut self.is_empty,
            name: Some((name, &mut self.names)),
        }
    }
}

/// Writes the elements of an array.
pub(crate) struct ArrayWriter<'a> {
    output: &'a mut Output,
    is_empty: bool,
}

impl ArrayWriter<'_> {
    /// Begins the next element.
    pub(crate) fn element(&mut self) -> ValueWriter<'_> {
        ValueWriter {
            output: self.output,
            is_first: &mut self.is_empty,
            name: None,
        }
    }

    /// Writes the next element, unless the message would then have no room for `reserve` more
    /// bytes. Returns whether the array has one more element, so also false if `write` does not
    /// write any value.
    ///
    /// `reserve` is for what follows the array, with all closing brackets and the NUL byte. It is
    /// the length of the longest text that can be there:
    ///
    /// ```text
    /// let reserve = "],\"missed\":false,\"next\":9007199254740991}}\0".len();
    /// ```
    pub(crate) fn element_if_it_fits(
        &mut self,
        reserve: usize,
        write: impl FnOnce(ValueWriter<'_>),
    ) -> bool {
        if self.output.error.is_some() {
            return false;
        }
        let (length, is_empty) = (self.output.text.len(), self.is_empty);
        write(self.element());
        match self.output.error {
            None if self.output.text.len() + reserve <= MESSAGE_SIZE => {
                return self.output.text.len() > length;
            }
            None | Some(UnwritableRequest::TooLong) => {
                self.output.text.truncate(length);
                self.output.error = None;
                self.is_empty = is_empty;
            }
            // The request stays wrong. It must not be sent without this element.
            Some(UnwritableRequest::IntegerOutOfRange | UnwritableRequest::Nul) => {}
        }
        false
    }
}

/// Writes one value. Before that, nothing is written, not even the name of the member.
#[must_use = "nothing is written without a value"]
pub(crate) struct ValueWriter<'a> {
    output: &'a mut Output,
    is_first: &'a mut bool,
    name: Option<(&'a str, &'a mut Names)>,
}

impl<'a> ValueWriter<'a> {
    fn begin(self) -> &'a mut Output {
        if !std::mem::take(self.is_first) {
            self.output.push(",");
        }
        if let Some((name, names)) = self.name {
            names.add(name);
            self.output.string(name);
            self.output.push(":");
        }
        self.output
    }

    pub(crate) fn null(self) {
        self.begin().push("null");
    }

    pub(crate) fn boolean(self, value: bool) {
        self.begin().push(if value { "true" } else { "false" });
    }

    /// A number that is too large or too small becomes the closest one that is allowed. In a
    /// request, it is an error.
    pub(crate) fn integer(self, value: impl Into<i128>) {
        let max = i128::from(MAX_INTEGER);
        let value = value.into();
        let allowed = value.clamp(-max, max);
        let output = self.begin();
        if output.is_request && allowed != value {
            output.fail(UnwritableRequest::IntegerOutOfRange);
        }
        output.push(&allowed.to_string());
    }

    /// Only for strings whose length is limited in another way. NUL is replaced. In a request, it
    /// is an error.
    pub(crate) fn string(self, value: &str) {
        self.begin().string(value);
    }

    /// For text that a guest can influence, or whose length is not known. It can contain any
    /// bytes, and what is not UTF-8 is replaced. `limit` is the largest length in the message, in
    /// bytes and without the quotes. Longer text ends with "…". Not for requests, because they
    /// must not be changed. Only a debug build checks that.
    pub(crate) fn shortened(self, text: impl AsRef<[u8]>, limit: usize) {
        let text = escape_shortened(text.as_ref(), limit);
        let output = self.begin();
        debug_assert!(!output.is_request, "a request is not shortened");
        output.push("\"");
        output.push(&text);
        output.push("\"");
    }

    pub(crate) fn object(self, write: impl FnOnce(&mut ObjectWriter<'_>)) {
        self.begin().object(write);
    }

    pub(crate) fn array(self, write: impl FnOnce(&mut ArrayWriter<'_>)) {
        let output = self.begin();
        output.push("[");
        write(&mut ArrayWriter {
            output,
            is_empty: true,
        });
        output.push("]");
    }
}
