//! `tivisor saved`: shows the ID of a saved VM without restoring it (S-R4).
//!
//! `tivisor restore` also prints the ID, but it does not wait for an answer.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

use tivisor::saved::SavedState;
use tivisor::seccomp::{Allowed, Argument};
use tivisor_common::landlock::{self, Ruleset};
use tivisor_common::process::drop_capabilities;
use tivisor_common::seccomp::no_new_privileges;

use crate::preparation::ArgumentFile;
use crate::saved_files::{RAM, STATE, SavedFiles, unknown_argument};

pub const NAME: &str = "saved";

/// Reads the arguments after the command: the directory to show. The error is a message for the user.
pub fn parse(arguments: &[OsString]) -> Result<PathBuf, String> {
    let (command, rest) = arguments.split_first().ok_or("saved needs show")?;
    if command != "show" {
        return Err(format!("saved has only show, not {command:?}"));
    }
    match rest {
        [] => Err("saved show needs a directory".into()),
        [directory] if directory.is_empty() => Err("saved show needs a directory".into()),
        [directory] if directory.as_encoded_bytes().starts_with(b"-") => {
            Err(unknown_argument(directory))
        }
        [directory] => Ok(directory.into()),
        [_, second, ..] => Err(format!("{second:?} is a second directory")),
    }
}

/// Describes the saved VM for a user, and for scripts. The error is a message for the user.
///
/// This opens nothing but the two files, changes nothing and takes no lock. Afterwards, the process can
/// only print and end.
///
/// The files can come from anybody, so the text only has words from here, numbers, hexadecimal digits,
/// and a short name of the program that has no special characters.
pub fn show(directory: &Path) -> Result<String, String> {
    let failed = |e: io::Error| format!("cannot use the saved VM in {directory:?}: {e}");
    let files = SavedFiles::open(&ArgumentFile::find(directory).map_err(failed)?)?;
    restrict().map_err(|e| format!("cannot restrict this process: {e}"))?;
    let state = files
        .read_state()
        .map_err(|e| format!("the file {STATE:?} of the saved VM is not usable: {e}"))?;
    state
        .check_ram(&files.ram)
        .map_err(|e| format!("the file {RAM:?} of the saved VM is not usable: {e}"))?;
    Ok(describe(&state))
}

fn describe(state: &SavedState) -> String {
    let start = match state.contents.firmware {
        Some(_) => "uefi",
        None => "kernel",
    };
    let ram = state.contents.configuration.ram();
    // As in the ownership record, so that somebody can compare them.
    let variables = state.contents.variables.as_ref();
    let variables = variables.map(|variables| ("Variables:", variables.generation.to_string()));
    let all = [
        ("Saved VM:", state.id.to_string()),
        ("Saved at:", state.contents.clocks.utc()),
        ("Saved by:", state.contents.saved_by.to_string()),
        ("Start:", start.into()),
        ("RAM:", format!("{} MiB", ram >> 20)),
    ];
    let files = "belong together (the content of the RAM was not checked)";
    let all = all.into_iter().chain(variables);
    all.chain([("Files:", files.into())])
        .map(|(name, value)| format!("{name:<16}{value}\n"))
        .collect()
}

/// Before the content of the files is read. As for a VM, Landlock is only the second protection, and
/// can be missing.
fn restrict() -> io::Result<()> {
    drop_capabilities()?;
    no_new_privileges()?;
    if landlock::version().is_ok() {
        Ruleset::new()?.apply()?;
    }
    allowed().apply()
}

/// What the only thread still needs.
fn allowed() -> Allowed {
    let mut allowed = Allowed::common();
    allowed.add(libc::SYS_pread64, []);
    allowed.add(libc::SYS_fstat, []);
    let output = Argument::Is(0, libc::STDOUT_FILENO as u32);
    allowed.add(libc::SYS_write, [output]);
    allowed.add(libc::SYS_exit_group, []);
    allowed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_process_can_only_read_and_print() {
        crate::lists::check("saved show", &allowed(), &[]);
    }

    #[test]
    fn the_arguments_are_show_and_a_directory() {
        let parse = |arguments: &[&str]| {
            let arguments: Vec<_> = arguments.iter().map(OsString::from).collect();
            parse(&arguments)
        };
        assert_eq!(parse(&["show", "a/b"]), Ok("a/b".into()));
        assert_eq!(parse(&["show", "./-a"]), Ok("./-a".into()));
        for wrong in [
            &[][..],
            &["a"],
            &["show"],
            &["show", ""],
            &["show", "--json"],
            &["show", "a", "b"],
        ] {
            assert!(parse(wrong).is_err(), "{wrong:?}");
        }
    }
}
