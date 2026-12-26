//! Reads a message into a small tree, from which each type then takes its members.

use std::fmt;

use super::{MAX_INTEGER, MESSAGE_SIZE};

/// How deep objects and arrays can be in each other. The message itself is the first level. The
/// parser calls itself for each level, so this also limits the stack.
const LEVELS: usize = 8;

/// What a message can contain.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Limits {
    /// Elements of arrays and members of objects, all together.
    elements: usize,
    /// Bytes of one string, without escapes.
    string: usize,
}

impl Limits {
    /// For the server.
    pub(crate) const REQUEST: Self = Self {
        elements: 1024,
        string: 1024,
    };

    /// For the client. Correct replies can have more than a request.
    pub(crate) const RESPONSE: Self = Self {
        elements: 16 * 1024,
        string: 64 * 1024,
    };
}

/// Why a message cannot be read. There is no reply to it, and the connection has to be closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Malformed {
    TooLarge,
    NotUtf8,
    /// The outermost value is something else.
    NotAnObject,
    Syntax,
    /// A number with a fraction or an exponent, even if its value is an integer.
    NotAnInteger,
    IntegerOutOfRange,
    StringTooLong,
    /// Half of a surrogate pair. No string in Rust can contain that.
    LoneSurrogate,
    /// An escaped NUL character.
    Nul,
    TooDeep,
    TooManyElements,
    /// An object has two members with the same name.
    DuplicateName,
}

impl fmt::Display for Malformed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::TooLarge => "the message is too large",
            Self::NotUtf8 => "the message is not UTF-8",
            Self::NotAnObject => "the message is not a JSON object",
            Self::Syntax => "the message is not valid JSON",
            Self::NotAnInteger => "a number has a fraction or an exponent",
            Self::IntegerOutOfRange => "a number is too large or too small",
            Self::StringTooLong => "a string is too long",
            Self::LoneSurrogate => "a string contains half of a surrogate pair",
            Self::Nul => "a string contains a NUL character",
            Self::TooDeep => "too many objects and arrays are in each other",
            Self::TooManyElements => "the message has too many elements",
            Self::DuplicateName => "an object has two members with the same name",
        })
    }
}

impl std::error::Error for Malformed {}

/// The name of the first member that was found to be missing, unknown or wrong. For the error
/// `org.varlink.service.InvalidParameter`.
///
/// This is only the innermost name, also for a member of an object in another one. For an array, it
/// is the name of the array. The name can come from the peer. It is not longer than any other
/// string of the message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InvalidParameter(pub(crate) String);

/// Any JSON value. Outside of this module, only the tests can name it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Value {
    Null,
    Boolean(bool),
    Integer(i64),
    String(String),
    Array(Vec<Value>),
    Object(Object),
}

/// An object that was read. Its members are only available through [`read`](Self::read), so
/// nobody can forget to refuse the unknown ones. The same is true for the objects in it. The
/// default is the empty object.
#[derive(Debug, Default, PartialEq, Eq)]
#[must_use = "read() refuses unknown members, also if no member is expected"]
pub(crate) struct Object {
    /// In the order of the message. No two names are the same.
    members: Vec<(String, Value)>,
}

impl Object {
    /// Passes the members to `take`. Fails if `take` does, or if it leaves any member. For
    /// everything that a client sends.
    ///
    /// `take` must not do anything but return what it takes, because unknown members are only
    /// found after it, and those of the message after those of the objects in it.
    pub(crate) fn read<T, E: From<InvalidParameter>>(
        self,
        take: impl FnOnce(&mut Members) -> Result<T, E>,
    ) -> Result<T, E> {
        self.read_with(false, take)
    }

    /// Like [`read`](Self::read), but ignores the members that `take` leaves, also in the objects
    /// in this one. Only for what a client receives, because a newer server can send more.
    pub(crate) fn read_known<T, E: From<InvalidParameter>>(
        self,
        take: impl FnOnce(&mut Members) -> Result<T, E>,
    ) -> Result<T, E> {
        self.read_with(true, take)
    }

    fn read_with<T, E: From<InvalidParameter>>(
        self,
        ignores_unknown: bool,
        take: impl FnOnce(&mut Members) -> Result<T, E>,
    ) -> Result<T, E> {
        let mut members = Members {
            left: self.members,
            asked_for: Vec::new(),
            ignores_unknown,
        };
        let result = take(&mut members)?;
        match members.left.into_iter().next() {
            Some((unknown, _)) if !ignores_unknown => Err(InvalidParameter(unknown).into()),
            _ => Ok(result),
        }
    }

    #[cfg(test)]
    pub(crate) fn members(&self) -> &[(String, Value)] {
        &self.members
    }
}

/// The members of an object that were not taken yet.
///
/// Each member can be taken only once. To ask for the same name again is an error, whether the
/// message has that member or not. Otherwise, the second place that asks would get the same answer
/// as for a missing member, and ignore what the client wants without any sign.
///
/// Whoever gets an error has to return it, or refuse the request in another way, for example by
/// closing the connection. If the error is dropped, the member counts as neither missing nor
/// unknown.
#[derive(Debug)]
pub(crate) struct Members {
    left: Vec<(String, Value)>,
    /// These come from this program, so the peer cannot make this large.
    asked_for: Vec<&'static str>,
    ignores_unknown: bool,
}

impl Members {
    /// Takes a member that can be missing. `null` means the same as a missing member.
    pub(crate) fn optional<T: FromValue>(
        &mut self,
        name: &'static str,
    ) -> Result<Option<T>, InvalidParameter> {
        if self.asked_for.contains(&name) {
            return Err(InvalidParameter(name.to_owned()));
        }
        self.asked_for.push(name);
        let Some(index) = self.left.iter().position(|(other, _)| other == name) else {
            return Ok(None);
        };
        // Keeps the order, so that the first unknown member is reported.
        match self.left.remove(index).1 {
            Value::Null => Ok(None),
            value => match T::from_value(value) {
                Some(value) => Ok(Some(value)),
                None => Err(InvalidParameter(name.to_owned())),
            },
        }
    }

    /// Takes a member that has to be there.
    pub(crate) fn required<T: FromValue>(
        &mut self,
        name: &'static str,
    ) -> Result<T, InvalidParameter> {
        self.optional(name)?
            .ok_or_else(|| InvalidParameter(name.to_owned()))
    }

    /// Takes an object that can be missing, and passes its members to `take`, like
    /// [`Object::read`].
    pub(crate) fn optional_object<T, E: From<InvalidParameter>>(
        &mut self,
        name: &'static str,
        take: impl FnOnce(&mut Members) -> Result<T, E>,
    ) -> Result<Option<T>, E> {
        let Some(NestedObject(object)) = self.optional(name)? else {
            return Ok(None);
        };
        object.read_with(self.ignores_unknown, take).map(Some)
    }

    /// Takes an object. A missing one is the same as an empty one, as the parameters of a method
    /// are, so `take` is always called. It then finds which member is missing.
    pub(crate) fn object<T, E: From<InvalidParameter>>(
        &mut self,
        name: &'static str,
        take: impl FnOnce(&mut Members) -> Result<T, E>,
    ) -> Result<T, E> {
        let object = self
            .optional(name)?
            .unwrap_or(NestedObject(Object::default()));
        object.0.read_with(self.ignores_unknown, take)
    }

    /// Takes an array of objects that can be missing. `take` is called for each object.
    pub(crate) fn optional_objects<T, E: From<InvalidParameter>>(
        &mut self,
        name: &'static str,
        mut take: impl FnMut(&mut Members) -> Result<T, E>,
    ) -> Result<Option<Vec<T>>, E> {
        let Some(objects) = self.optional::<Vec<NestedObject>>(name)? else {
            return Ok(None);
        };
        let results = objects
            .into_iter()
            .map(|object| object.0.read_with(self.ignores_unknown, &mut take));
        results.collect::<Result<_, _>>().map(Some)
    }
}

/// Private, because whoever takes an object as a value could forget to read it.
struct NestedObject(Object);

/// A type that a member can have.
pub(crate) trait FromValue: Sized {
    /// None if the value has another type or is out of range.
    fn from_value(value: Value) -> Option<Self>;
}

/// Implements [`FromValue`] with one pattern for the value.
macro_rules! from_value {
    ($type:ty, $pattern:pat => $result:expr) => {
        impl FromValue for $type {
            fn from_value(value: Value) -> Option<Self> {
                match value {
                    $pattern => $result,
                    _ => None,
                }
            }
        }
    };
}

from_value!(bool, Value::Boolean(value) => Some(value));
// No integer of the API is negative.
from_value!(u64, Value::Integer(value) => value.try_into().ok());
from_value!(String, Value::String(value) => Some(value));
from_value!(NestedObject, Value::Object(value) => Some(NestedObject(value)));

#[cfg(test)]
impl FromValue for Value {
    fn from_value(value: Value) -> Option<Self> {
        Some(value)
    }
}

impl<T: FromValue> FromValue for Vec<T> {
    fn from_value(value: Value) -> Option<Self> {
        match value {
            Value::Array(values) => values.into_iter().map(T::from_value).collect(),
            _ => None,
        }
    }
}

/// Reads one message, without the NUL byte at its end.
pub(crate) fn read_message(message: &[u8], limits: Limits) -> Result<Object, Malformed> {
    if message.len() >= MESSAGE_SIZE {
        return Err(Malformed::TooLarge);
    }
    let text = str::from_utf8(message).map_err(|_| Malformed::NotUtf8)?;
    let mut parser = Parser {
        rest: text,
        elements_left: limits.elements,
        max_string: limits.string,
    };
    if !parser.skip('{') {
        return Err(Malformed::NotAnObject);
    }
    let object = parser.object(LEVELS - 1)?;
    parser.skip_whitespace();
    if !parser.rest.is_empty() {
        return Err(Malformed::Syntax);
    }
    Ok(object)
}

struct Parser<'a> {
    /// What was not read yet.
    rest: &'a str,
    elements_left: usize,
    max_string: usize,
}

impl Parser<'_> {
    fn skip_whitespace(&mut self) {
        self.rest = self.rest.trim_start_matches([' ', '\t', '\n', '\r']);
    }

    /// Skips whitespace and then this character, if it follows.
    fn skip(&mut self, character: char) -> bool {
        self.skip_whitespace();
        self.skip_exactly(character)
    }

    fn skip_exactly(&mut self, character: char) -> bool {
        let rest = self.rest.strip_prefix(character);
        self.rest = rest.unwrap_or(self.rest);
        rest.is_some()
    }

    fn expect(&mut self, character: char) -> Result<(), Malformed> {
        match self.skip(character) {
            true => Ok(()),
            false => Err(Malformed::Syntax),
        }
    }

    /// Has to be called before each element is read.
    fn count_element(&mut self) -> Result<(), Malformed> {
        let left = self.elements_left.checked_sub(1);
        self.elements_left = left.ok_or(Malformed::TooManyElements)?;
        Ok(())
    }

    /// `levels_left` is how many more levels can begin in this value.
    fn value(&mut self, levels_left: usize) -> Result<Value, Malformed> {
        self.skip_whitespace();
        if self.skip_exactly('"') {
            return self.string().map(Value::String);
        }
        if self
            .rest
            .starts_with(|c: char| c == '-' || c.is_ascii_digit())
        {
            return self.integer().map(Value::Integer);
        }
        if self.rest.starts_with(['{', '[']) {
            let levels_left = levels_left.checked_sub(1).ok_or(Malformed::TooDeep)?;
            return if self.skip_exactly('{') {
                self.object(levels_left).map(Value::Object)
            } else {
                self.skip_exactly('[');
                self.array(levels_left).map(Value::Array)
            };
        }
        for (word, value) in [
            ("null", Value::Null),
            ("true", Value::Boolean(true)),
            ("false", Value::Boolean(false)),
        ] {
            if let Some(rest) = self.rest.strip_prefix(word) {
                self.rest = rest;
                return Ok(value);
            }
        }
        Err(Malformed::Syntax)
    }

    /// The rest of an object after its first character.
    fn object(&mut self, levels_left: usize) -> Result<Object, Malformed> {
        let mut members = Vec::new();
        if !self.skip('}') {
            loop {
                self.count_element()?;
                self.expect('"')?;
                let name = self.string()?;
                self.expect(':')?;
                members.push((name, self.value(levels_left)?));
                if self.skip('}') {
                    break;
                }
                self.expect(',')?;
            }
        }
        members.shrink_to_fit();
        // Sorting keeps this fast for many members.
        let mut names: Vec<&str> = members.iter().map(|(name, _)| name.as_str()).collect();
        names.sort_unstable();
        if names.windows(2).any(|pair| pair[0] == pair[1]) {
            return Err(Malformed::DuplicateName);
        }
        Ok(Object { members })
    }

    /// The rest of an array after its first character.
    fn array(&mut self, levels_left: usize) -> Result<Vec<Value>, Malformed> {
        let mut values = Vec::new();
        if !self.skip(']') {
            loop {
                self.count_element()?;
                values.push(self.value(levels_left)?);
                if self.skip(']') {
                    break;
                }
                self.expect(',')?;
            }
        }
        values.shrink_to_fit();
        Ok(values)
    }

    fn integer(&mut self) -> Result<i64, Malformed> {
        let is_negative = self.skip_exactly('-');
        let after = self.rest.trim_start_matches(|c: char| c.is_ascii_digit());
        let digits = &self.rest[..self.rest.len() - after.len()];
        self.rest = after;
        if digits.is_empty() || (digits.starts_with('0') && digits != "0") {
            return Err(Malformed::Syntax);
        }
        if after.starts_with(['.', 'e', 'E']) {
            return Err(Malformed::NotAnInteger);
        }
        match digits.parse::<i64>() {
            Ok(value) if value <= MAX_INTEGER => Ok(if is_negative { -value } else { value }),
            _ => Err(Malformed::IntegerOutOfRange),
        }
    }

    /// The rest of a string after its first quote.
    fn string(&mut self) -> Result<String, Malformed> {
        let mut string = String::new();
        loop {
            let is_special = |c: char| c == '"' || c == '\\' || c < ' ';
            let end = self.rest.find(is_special).ok_or(Malformed::Syntax)?;
            let (plain, rest) = self.rest.split_at(end);
            self.rest = rest;
            self.append(&mut string, plain)?;
            if self.skip_exactly('"') {
                string.shrink_to_fit();
                return Ok(string);
            }
            if !self.skip_exactly('\\') {
                return Err(Malformed::Syntax);
            }
            let character = self.escaped()?;
            self.append(&mut string, character.encode_utf8(&mut [0; 4]))?;
        }
    }

    fn append(&self, string: &mut String, more: &str) -> Result<(), Malformed> {
        if more.len() > self.max_string - string.len() {
            return Err(Malformed::StringTooLong);
        }
        string.push_str(more);
        Ok(())
    }

    /// The rest of an escape after the backslash.
    fn escaped(&mut self) -> Result<char, Malformed> {
        let mut characters = self.rest.chars();
        let kind = characters.next().ok_or(Malformed::Syntax)?;
        self.rest = characters.as_str();
        Ok(match kind {
            '"' | '\\' | '/' => kind,
            'b' => '\u{8}',
            'f' => '\u{c}',
            'n' => '\n',
            'r' => '\r',
            't' => '\t',
            'u' => return self.escaped_code(),
            _ => return Err(Malformed::Syntax),
        })
    }

    /// The rest of an escape after `\u`, and the second one if the two are a surrogate pair.
    fn escaped_code(&mut self) -> Result<char, Malformed> {
        let first = self.hex_digits()?;
        if first == 0 {
            return Err(Malformed::Nul);
        }
        let second = match first {
            0xd800..=0xdbff if self.skip_exactly('\\') => {
                if !self.skip_exactly('u') {
                    return Err(Malformed::LoneSurrogate);
                }
                Some(self.hex_digits()?)
            }
            _ => None,
        };
        // Exactly one character, or a lone surrogate.
        match char::decode_utf16([first].into_iter().chain(second)).next() {
            Some(Ok(character)) => Ok(character),
            _ => Err(Malformed::LoneSurrogate),
        }
    }

    fn hex_digits(&mut self) -> Result<u16, Malformed> {
        let (digits, rest) = self.rest.split_at_checked(4).ok_or(Malformed::Syntax)?;
        // The conversion alone would accept a sign.
        if !digits.bytes().all(|digit| digit.is_ascii_hexdigit()) {
            return Err(Malformed::Syntax);
        }
        self.rest = rest;
        u16::from_str_radix(digits, 16).map_err(|_| Malformed::Syntax)
    }
}
