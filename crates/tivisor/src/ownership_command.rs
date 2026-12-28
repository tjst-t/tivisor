//! `tivisor ownership`: creates the ownership record for a new VM, and shows the one of any VM (S-R4,
//! D-20).

use std::ffi::OsString;
use std::fs::{self, DirBuilder, File};
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use tivisor::ownership::{Contents, FileStore, Generation, HostId, Record, RecordStore, Usage};
use tivisor::vmgenid::GenerationId;

use crate::saved_files::unknown_argument;

pub const NAME: &str = "ownership";

#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    Create(PathBuf),
    Show(PathBuf),
}

/// Reads the arguments after the command. The error is a message for the user.
pub fn parse(arguments: &[OsString]) -> Result<Command, String> {
    let (command, rest) = arguments
        .split_first()
        .ok_or("ownership needs create or show")?;
    let (name, build): (_, fn(PathBuf) -> Command) = match command.to_str() {
        Some("create") => ("create", Command::Create),
        Some("show") => ("show", Command::Show),
        _ => {
            return Err(format!(
                "ownership has only create and show, not {command:?}"
            ));
        }
    };
    match rest {
        [] => Err(format!("ownership {name} needs a directory")),
        [directory] if directory.is_empty() => Err(format!("ownership {name} needs a directory")),
        [directory] if directory.as_encoded_bytes().starts_with(b"-") => {
            Err(unknown_argument(directory))
        }
        [directory] => Ok(build(directory.into())),
        [_, second, ..] => Err(format!("{second:?} is a second directory")),
    }
}

/// Describes the record for a user, and for scripts. The error is a message for the user.
///
/// This neither changes anything nor takes a lock: a start at the same time would be refused.
///
/// The user of the VM can write anything into the record, and somebody else can read this. So the text
/// only has words from here, numbers and hexadecimal digits.
pub fn show(directory: &Path) -> Result<String, String> {
    let failed = |e: &dyn std::fmt::Display| {
        format!("cannot read the ownership record in {directory:?}: {e}")
    };
    let store = FileStore::open(directory).map_err(|e| failed(&e))?;
    let record = store.read().map_err(|e| failed(&e))?;
    let record = record.ok_or_else(|| failed(&"there is no file record in it"))?;
    let host = HostId::of_this_host().ok();
    Ok(describe(&record, host.as_ref()))
}

/// `host` is this one, if its name is known.
fn describe(record: &Record, host: Option<&HostId>) -> String {
    let Contents {
        owner,
        generations,
        variables_chosen,
        usage,
        generation_id: _,
        rollback,
        saved_state,
    } = record.contents();
    let mut text = String::new();
    let mut add = |name: &str, value: &str| text.push_str(&format!("{name:<16}{value}\n"));
    add("Revision:", &record.revision().to_string());
    add(
        "Usage:",
        match usage {
            Usage::InUse => "in_use (the VM runs, or it was not stopped properly)",
            Usage::Stopped => "stopped",
        },
    );
    add(
        "Host:",
        match host {
            Some(host) if *host == owner.host => "this",
            Some(_) => "other",
            None => "unknown (this host has no usable machine ID)",
        },
    );
    add("Owner number:", &owner.number.to_string());
    let saved = saved_state.map_or("none".into(), |id| id.to_string());
    add("Last saved VM:", &saved);
    if let Some(rollback) = rollback {
        let parts = [
            (rollback.disk(), "disks"),
            (rollback.variables(), "variables"),
            (rollback.tpm(), "tpm"),
        ];
        let parts = parts.iter().filter(|(is_set_back, _)| *is_set_back);
        let parts: Vec<_> = parts.map(|(_, name)| *name).collect();
        add("Rolled back:", &parts.join(","));
    }
    // The VMs of this version have neither.
    for (name, generation) in [
        ("Variables:", &generations.variables),
        ("TPM:", &generations.tpm),
    ] {
        if let Some(generation) = generation {
            add(name, &generation.to_string());
        }
    }
    if *variables_chosen {
        add("Chosen:", "variables (the next start uses exactly these)");
    }
    text
}

/// Creates the directory with a record of a VM that is stopped. The error is a message for the user.
///
/// A directory that exists is never used, also not an empty one: if it had the record of a VM that
/// somebody has lost, a new one would let that VM run twice.
///
/// `variables` were prepared for the VM, if it keeps its UEFI variables.
pub fn create(directory: &Path, variables: Option<Generation>) -> Result<(), String> {
    let failed = |e: &dyn std::fmt::Display| {
        format!("cannot create the ownership record in {directory:?}: {e}")
    };
    let host = HostId::of_this_host().map_err(|e| failed(&e))?;
    let id = GenerationId::random().map_err(|e| failed(&e))?;
    let contents = Contents::of_new_vm(host, id.to_bytes(), variables);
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
    use tivisor::ownership::{GenerationNumber, Generations, Owner, Rollback, StoreId};
    use tivisor::saved::SavedId;

    use super::*;

    #[test]
    fn the_arguments_are_a_command_and_a_directory() {
        let parse = |arguments: &[&str]| {
            let arguments: Vec<_> = arguments.iter().map(OsString::from).collect();
            parse(&arguments)
        };
        assert_eq!(parse(&["create", "a/b"]), Ok(Command::Create("a/b".into())));
        assert_eq!(parse(&["show", "a/b"]), Ok(Command::Show("a/b".into())));
        for wrong in [
            &[][..],
            &["show"],
            &["create"],
            &["create", ""],
            &["create", "--force"],
            &["create", "a", "b"],
            &["show", ""],
            &["show", "--force"],
            &["show", "a", "b"],
            // Not before a VM can keep its UEFI variables.
            &["set-variables", "a"],
            &["create", "a", "--variables"],
        ] {
            assert!(parse(wrong).is_err(), "{wrong:?}");
        }
    }

    fn variables(owner: u64) -> Generation {
        let mut hash = vec![1];
        hash.extend([0xab; 32]);
        Generation {
            store: StoreId::from_bytes([0xef; 16]),
            number: GenerationNumber { owner, sequence: 7 },
            hash,
        }
    }

    #[test]
    fn the_first_owner_has_the_number_of_the_variables() {
        let parent = std::env::temp_dir();
        for (variables, number) in [(None, 1), (Some(variables(1)), 1), (Some(variables(9)), 9)] {
            let name = format!("tivisor-ownership-create-{}-{number}", std::process::id());
            let directory = parent.join(name);
            create(&directory, variables.clone()).unwrap();
            let record = FileStore::open(&directory).unwrap().read();
            fs::remove_dir_all(&directory).unwrap();
            let record = record.unwrap().unwrap();
            assert_eq!(record.contents().owner.number, number);
            assert_eq!(record.contents().generations.variables, variables);
            assert_eq!(record.contents().usage, Usage::Stopped);
        }
    }

    #[test]
    fn the_description_has_every_item() {
        let this = HostId::new(b"\x1b[2J\nHost: this").unwrap();
        let other = HostId::new(b"other").unwrap();
        let id = SavedId::random().unwrap();
        let contents = Contents {
            owner: Owner {
                host: this.clone(),
                number: 9,
            },
            generations: Generations {
                variables: Some(variables(9)),
                tpm: Some(Generation {
                    hash: b"\x1b\n".to_vec(),
                    ..variables(8)
                }),
            },
            variables_chosen: false,
            usage: Usage::Stopped,
            generation_id: [0xcd; 16],
            rollback: Rollback::new(true, false, true),
            saved_state: Some(id),
        };
        let record = Record::new(contents.clone()).unwrap();
        let expected = format!(
            "Revision:       {}\n\
             Usage:          stopped\n\
             Host:           this\n\
             Owner number:   9\n\
             Last saved VM:  {id}\n\
             Rolled back:    disks,tpm\n\
             Variables:      {store}:0000000000000009-0000000000000007:01{}\n\
             TPM:            {store}:0000000000000008-0000000000000007:1b0a\n",
            record.revision(),
            "ab".repeat(32),
            store = "ef".repeat(16),
        );
        assert_eq!(describe(&record, Some(&this)), expected);
        for (host, value) in [(Some(&other), "other"), (None, "unknown")] {
            let text = describe(&record, host);
            assert!(text.contains(&format!("Host:           {value}")), "{text}");
        }

        let chosen = Record::new(Contents {
            variables_chosen: true,
            saved_state: None,
            ..contents.clone()
        });
        let text = describe(&chosen.unwrap(), Some(&this));
        assert!(
            text.ends_with("\nChosen:         variables (the next start uses exactly these)\n")
        );

        let record = Record::new(Contents {
            generations: Generations::default(),
            variables_chosen: false,
            usage: Usage::InUse,
            rollback: Rollback::new(false, true, false),
            saved_state: None,
            ..contents
        });
        let text = describe(&record.unwrap(), None);
        for (line, start) in text.lines().zip([
            "Revision: ",
            "Usage:          in_use (",
            "Host: ",
            "Owner number: ",
            "Last saved VM:  none",
            "Rolled back:    variables",
        ]) {
            assert!(line.starts_with(start), "{text}");
        }
        assert_eq!(text.lines().count(), 6, "{text}");
    }
}
