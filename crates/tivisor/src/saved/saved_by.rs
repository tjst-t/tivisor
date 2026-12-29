//! Which program has saved a VM. This is only for people: nothing decides by it.

use std::fmt;

use super::format::{HEADER_LEN, MAGIC, SECTION_HEADER_LEN, read_all, record};

/// The program that has saved a VM, as `tivisor --version` shows it.
///
/// Whoever cannot restore the VM can find out from this which version can. **It says nothing about
/// whether the data can be restored**: the versions of the format, its sections and the machine do. A
/// program that changes TiVisor can have the same text.
///
/// Every version puts it first and in the same form, so that older ones can read it from data that they
/// otherwise do not understand.
#[derive(Clone, PartialEq, Eq)]
pub struct SavedBy {
    text: Vec<u8>,
}

/// It can come from anywhere, so nothing in it can change what a terminal shows.
fn is_possible(text: &[u8]) -> bool {
    let is_allowed = |byte: &u8| byte.is_ascii_alphanumeric() || b" .+-_~".contains(byte);
    !text.is_empty() && text.iter().all(is_allowed)
}

record!(SavedBy {
    text: Vec<u8> [SavedBy::MAX_LEN],
} check |saved_by: &SavedBy| {
    if is_possible(&saved_by.text) { Ok(()) } else { Err("the program that has saved the VM") }
});

impl SavedBy {
    /// The largest number of characters.
    pub const MAX_LEN: usize = 64;

    /// The number and the version of its section. They never change, unlike those of all others.
    pub(super) const SECTION: [u8; 4] = [10, 0, 1, 0];
    /// Where the text can end in the data: after the header, that of the section and the length.
    pub(super) const MAX_END: usize = HEADER_LEN + SECTION_HEADER_LEN + 4 + Self::MAX_LEN;

    /// This program.
    pub fn this_program() -> Self {
        let text = concat!("tivisor ", env!("CARGO_PKG_VERSION"));
        Self { text: text.into() }
    }

    /// `None` if the text is empty or too long, or has other characters than letters and digits of
    /// ASCII, spaces, and those in versions.
    pub fn new(text: &str) -> Option<Self> {
        let is_possible = text.len() <= Self::MAX_LEN && is_possible(text.as_bytes());
        is_possible.then(|| Self { text: text.into() })
    }

    /// Reads it from the start of data that this version refuses. They can be damaged.
    pub(super) fn find(data: &[u8]) -> Option<Self> {
        let section = data
            .get(HEADER_LEN..)
            .filter(|_| data.starts_with(&MAGIC))?;
        let section = section.strip_prefix(&Self::SECTION)?;
        let (len, content) = section.split_first_chunk()?;
        let len = usize::try_from(u32::from_le_bytes(*len)).ok()?;
        read_all(content.get(..len)?, Self::MAX_LEN).ok()
    }
}

impl fmt::Display for SavedBy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", String::from_utf8_lossy(&self.text))
    }
}

impl fmt::Debug for SavedBy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SavedBy({self})")
    }
}
