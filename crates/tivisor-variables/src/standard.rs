//! What UEFI says about the variables that it defines itself.
//!
//! The firmware for this process does not check them, so nobody else does (S-S3). The attributes were
//! compared with EFI 1.10. Names that came later are not here yet, and have no check (#341).

use crate::content::Variable;
use crate::names::{GLOBAL, Id, is, is_hex};

const ACCESS: u32 = Variable::BOOT_SERVICE_ACCESS | Variable::RUNTIME_ACCESS;
const STORED: u32 = Variable::NON_VOLATILE | ACCESS;

type Check = fn(&[u8]) -> bool;

const NAMES: [(&str, u32, Check); 15] = [
    ("BootOrder", STORED, is_list),
    ("DriverOrder", STORED, is_list),
    ("BootNext", STORED, is_number),
    ("Timeout", STORED, is_number),
    ("BootCurrent", ACCESS, is_number),
    ("Lang", STORED, is_any),
    ("LangCodes", ACCESS, is_any),
    ("ConIn", STORED, is_any),
    ("ConOut", STORED, is_any),
    ("ErrOut", STORED, is_any),
    ("ConInDev", ACCESS, is_any),
    ("ConOutDev", ACCESS, is_any),
    ("ErrOutDev", ACCESS, is_any),
    // With four digits instead of the `#`.
    ("Boot####", STORED, is_load_option),
    ("Driver####", STORED, is_load_option),
];

/// Whether UEFI allows a variable with these attributes and this value.
pub(crate) fn is_possible(id: &Id, attributes: u32, value: &[u8]) -> bool {
    if id.guid != GLOBAL {
        return true;
    }
    let is_named = |(name, _, _): &&(&str, u32, Check)| match name.strip_suffix("####") {
        Some(start) => {
            let digits = id.name.len().checked_sub(4);
            let parts = digits.map(|at| id.name.split_at(at));
            parts.is_some_and(|(name, digits)| {
                is(name, start) && digits.iter().all(|digit| is_hex(*digit))
            })
        }
        None => is(&id.name, name),
    };
    let known = NAMES.iter().find(is_named);
    known.is_none_or(|(_, expected, check)| attributes == *expected && check(value))
}

fn is_any(_: &[u8]) -> bool {
    true
}

fn is_number(value: &[u8]) -> bool {
    value.len() == 2
}

fn is_list(value: &[u8]) -> bool {
    value.len().is_multiple_of(2)
}

/// `EFI_LOAD_OPTION`: attributes, the length of the paths, a text with a zero at its end, the paths,
/// and anything.
fn is_load_option(value: &[u8]) -> bool {
    let Some(([_, _, _, _, low, high], rest)) = value.split_first_chunk() else {
        return false;
    };
    let paths = usize::from(u16::from_le_bytes([*low, *high]));
    let (characters, _) = rest.as_chunks::<2>();
    let end = characters.iter().position(|c| *c == [0, 0]);
    end.is_some_and(|end| rest.len() - 2 * (end + 1) >= paths)
}
