//! `tivisor ownership create`: the ownership record for a new VM (S-R4, D-20).

use std::ffi::OsString;
use std::fs::{self, DirBuilder, File};
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use tivisor::ownership::{
    Contents, FileStore, Generations, HostId, Owner, Record, RecordStore, Usage,
};
use tivisor::vmgenid::GenerationId;

use crate::saved_files::unknown_argument;

pub const NAME: &str = "ownership";

/// Reads the arguments after the command. The error is a message for the user.
pub fn parse(arguments: &[OsString]) -> Result<PathBuf, String> {
    let (command, rest) = arguments.split_first().ok_or("ownership needs create")?;
    if command != "create" {
        return Err(format!("ownership has only create, not {command:?}"));
    }
    match rest {
        [] => Err("ownership create needs a directory".into()),
        [directory] if directory.is_empty() => Err("ownership create needs a directory".into()),
        [directory] if directory.as_encoded_bytes().starts_with(b"-") => {
            Err(unknown_argument(directory))
        }
        [directory] => Ok(directory.into()),
        [_, second, ..] => Err(format!("{second:?} is a second directory")),
    }
}

/// Creates the directory with a record of a VM that is stopped. The error is a message for the user.
///
/// A directory that exists is never used, also not an empty one: if it had the record of a VM that
/// somebody has lost, a new one would let that VM run twice.
pub fn create(directory: &Path) -> Result<(), String> {
    let failed = |e: &dyn std::fmt::Display| {
        format!("cannot create the ownership record in {directory:?}: {e}")
    };
    let host = HostId::of_this_host().map_err(|e| failed(&e))?;
    let id = GenerationId::random().map_err(|e| failed(&e))?;
    let contents = Contents {
        owner: Owner { host, number: 1 },
        generations: Generations::default(),
        usage: Usage::Stopped,
        generation_id: id.to_bytes(),
        rollback: None,
        saved_state: None,
    };
    let record = Record::new(contents).map_err(|e| failed(&e))?;
    DirBuilder::new()
        .mode(0o700)
        .create(directory)
        .map_err(|e| match e.kind() {
            io::ErrorKind::AlreadyExists => format!(
                "{}\nhint: each VM has one record for as long as it exists. If this is the one of \
                 the VM, use it. If there is no file record in it, an earlier attempt did not \
                 succeed: remove the directory, and create it again",
                failed(&e)
            ),
            _ => failed(&e),
        })?;
    let written = || -> Result<(), String> {
        let store = FileStore::open(directory).map_err(|e| failed(&e))?;
        store.replace(None, &record).map_err(|e| failed(&e))?;
        // The name of the directory has to survive a loss of power too.
        let parent = match directory.parent() {
            Some(parent) if parent != Path::new("") => parent,
            _ => Path::new("."),
        };
        let parent = File::open(parent).map_err(|e| failed(&e))?;
        parent.sync_all().map_err(|e| failed(&e))
    };
    written().inspect_err(|_| {
        // It is new, so nobody else has anything in it.
        let _ = fs::remove_dir_all(directory);
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_arguments_are_a_command_and_a_directory() {
        let parse = |arguments: &[&str]| {
            let arguments: Vec<_> = arguments.iter().map(OsString::from).collect();
            parse(&arguments)
        };
        assert_eq!(parse(&["create", "a/b"]), Ok("a/b".into()));
        for wrong in [
            &[][..],
            &["show"],
            &["create"],
            &["create", ""],
            &["create", "--force"],
            &["create", "a", "b"],
        ] {
            assert!(parse(wrong).is_err(), "{wrong:?}");
        }
    }
}
