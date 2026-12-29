//! Says in words how types become bytes, so that a test can find every change of a format.

/// The layouts of some types, as lines. Each line says one thing and begins with the name of the type:
///
/// ```text
/// Point #1 x: u8
/// Point #2 colors: up to 3 of Color
/// Color: one of these u16
/// Color = 1: Red
/// Color = 2: Mixed, then Point
/// ```
///
/// Only the names of the fields show what a value means. If only the meaning changes, the lines are
/// the same.
#[derive(Default)]
pub struct Layout {
    types: Vec<(&'static str, Vec<String>)>,
}

impl Layout {
    /// The lines of all types, in the order in which they were added.
    pub fn lines(&self) -> impl Iterator<Item = &str> {
        self.types.iter().flat_map(|(_, l)| l).map(String::as_str)
    }

    /// Adds a type with a layout that is described by hand. The result is its name.
    ///
    /// Panics if another type has the same name.
    pub fn add(&mut self, name: &'static str, lines: Vec<String>) -> String {
        match self.types.iter().find(|(known, _)| *known == name) {
            Some((_, known)) => assert_eq!(*known, lines, "two types have the name {name}"),
            None => self.types.push((name, lines)),
        }
        name.into()
    }

    /// Adds a type with these fields and their types. [`record`](crate::record) uses it.
    pub fn record(&mut self, name: &'static str, fields: &[(&str, String)]) -> String {
        let lines = (1..)
            .zip(fields)
            .map(|(i, (field, kind))| format!("{name} #{i} {field}: {kind}"));
        self.add(name, lines.collect())
    }

    /// Adds a type that is a number, and what follows after some of them. [`codes`](crate::codes)
    /// uses it.
    ///
    /// Panics if `refuses` is false for any other number: a new number needs no new version of the
    /// format, but only if programs that do not know it refuse it.
    pub fn codes(
        &mut self,
        name: &'static str,
        number: &str,
        codes: &[(u64, &str, Option<String>)],
        refuses: impl Fn(&[u8]) -> bool,
    ) -> String {
        for other in 0..=u16::MAX {
            let mut data = [0; 1024];
            data[..2].copy_from_slice(&other.to_le_bytes());
            let is_possible = number != "u8" || other < 256;
            if is_possible && codes.iter().all(|(code, ..)| *code != other.into()) {
                assert!(refuses(&data), "{name} accepts the unknown number {other}");
            }
        }
        let lines = codes.iter().map(|(code, variant, content)| {
            let content = content.iter().map(|content| format!(", then {content}"));
            format!("{name} = {code}: {variant}{}", content.collect::<String>())
        });
        let first = format!("{name}: one of these {number}");
        self.add(name, [first].into_iter().chain(lines).collect())
    }
}

/// The words for a list.
pub fn list(item: &str, max: usize) -> String {
    format!("up to {max} of {item}")
}
