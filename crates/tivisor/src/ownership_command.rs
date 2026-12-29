//! `tivisor ownership`: creates the ownership record for a new VM, shows the one of any VM, and chooses
//! the UEFI variables for the next start (S-R4, D-20).

use std::ffi::{OsStr, OsString};
use std::fmt::Display;
use std::fs::{self, DirBuilder, File};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use tivisor::ownership::{
    Contents, FileStore, Generation, HostId, OwnershipError, Record, RecordStore, Refusal,
    Revision, Usage, VariablesChoice, choose_variables,
};
use tivisor::vmgenid::GenerationId;

use crate::saved_files::unknown_argument;

pub const NAME: &str = "ownership";

#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    Create {
        directory: PathBuf,
        /// Those that were prepared for the VM, if it keeps its UEFI variables.
        variables: Option<Generation>,
    },
    Show(PathBuf),
    SetVariables {
        directory: PathBuf,
        /// The record that the user has looked at.
        revision: Revision,
        to: Generation,
        discards_saved: bool,
    },
}

/// Reads the arguments after the command. The error is a message for the user.
pub fn parse(arguments: &[OsString]) -> Result<Command, String> {
    const CREATE: &[&str] = &[VARIABLES];
    const SET: &[&str] = &[REVISION, TO];
    let (command, rest) = arguments
        .split_first()
        .ok_or("ownership needs create, show or set-variables")?;
    let (name, options, flags): (_, _, &[&str]) = match command.to_str() {
        Some("create") => ("create", CREATE, &[]),
        Some("show") => ("show", &[][..], &[]),
        Some("set-variables") => ("set-variables", SET, &[DISCARD_SAVED]),
        _ => {
            return Err(format!(
                "ownership has only create, show and set-variables, not {command:?}"
            ));
        }
    };
    let mut values = Values::parse(rest, options, flags)?;
    let directory = values.directory.take().filter(|path| !path.is_empty());
    let directory = directory.ok_or(format!("ownership {name} needs a directory"))?;
    let directory = PathBuf::from(directory);
    Ok(match name {
        "create" => Command::Create {
            directory,
            variables: values.get(VARIABLES)?,
        },
        "show" => Command::Show(directory),
        _ => {
            let missing = |option| format!("ownership {name} needs {option}");
            Command::SetVariables {
                directory,
                revision: values.get(REVISION)?.ok_or_else(|| missing(REVISION))?,
                to: values.get(TO)?.ok_or_else(|| missing(TO))?,
                discards_saved: values.flags.contains(&DISCARD_SAVED),
            }
        }
    })
}

const VARIABLES: &str = "--variables";
const REVISION: &str = "--revision";
const TO: &str = "--to";
const DISCARD_SAVED: &str = "--discard-saved";

/// The arguments of one command, before anybody has looked at the values.
#[derive(Default)]
struct Values {
    directory: Option<OsString>,
    options: Vec<(&'static str, OsString)>,
    flags: Vec<&'static str>,
}

impl Values {
    /// `options` have a value, and `flags` have none.
    fn parse(
        arguments: &[OsString],
        options: &[&'static str],
        flags: &[&'static str],
    ) -> Result<Self, String> {
        let mut values = Self::default();
        let mut arguments = arguments.iter();
        while let Some(argument) = arguments.next() {
            let bytes = argument.as_bytes();
            if !bytes.starts_with(b"-") {
                if values.directory.replace(argument.clone()).is_some() {
                    return Err(format!("{argument:?} is a second directory"));
                }
                continue;
            }
            let given_twice = |name| Err(format!("{name} is given twice"));
            if let Some(&flag) = flags.iter().find(|flag| flag.as_bytes() == bytes) {
                if values.flags.contains(&flag) {
                    return given_twice(flag);
                }
                values.flags.push(flag);
                continue;
            }
            let (name, value) = match bytes.iter().position(|&b| b == b'=') {
                Some(i) => (&bytes[..i], Some(&bytes[i + 1..])),
                None => (bytes, None),
            };
            let Some(&name) = options.iter().find(|option| option.as_bytes() == name) else {
                return Err(unknown_argument(argument));
            };
            let value = match value {
                Some(value) => OsStr::from_bytes(value).to_owned(),
                None => match arguments.next() {
                    Some(value) if !value.as_bytes().starts_with(b"-") => value.clone(),
                    _ => return Err(format!("{name} needs a value")),
                },
            };
            if values.options.iter().any(|(other, _)| *other == name) {
                return given_twice(name);
            }
            values.options.push((name, value));
        }
        Ok(values)
    }

    /// `None` if the option was not given.
    fn get<T: FromStr<Err: Display>>(&self, name: &str) -> Result<Option<T>, String> {
        let Some((_, value)) = self.options.iter().find(|(other, _)| *other == name) else {
            return Ok(None);
        };
        let wrong = |reason: &dyn Display| format!("{name} {value:?}: {reason}");
        let text = value.to_str().ok_or_else(|| wrong(&"this is no text"))?;
        text.parse().map(Some).map_err(|e| wrong(&e))
    }
}

/// For whoever finds no record where it should be. A new one would hide that the VM runs on another host.
/// An empty directory can be the place for a file system that is not mounted.
pub const MISSING: &str = "hint: first check the path, and whether its file system is mounted. If this VM \
    has run with an ownership record before, do not create another one: look for its record, also on the \
    host where it ran last. With another record, TiVisor cannot notice that the VM runs on another host, \
    and two VMs with the same disks destroy them. If it never had one, tivisor ownership create creates \
    it, but only while the VM is stopped, not saved, and cannot run on another host. \"If the record is not found\" in docs/save-restore.md tells more";

/// In addition for a VM with `--variables-with`.
pub const MISSING_WITH_VARIABLES: &str = "If the VM keeps its UEFI variables, \"If TiVisor refuses to start \
    a VM\" in docs/uefi-variables.md has the steps";

/// Opens the record for a command. `failed` makes the message for the user.
fn open(directory: &Path, failed: &dyn Fn(&dyn Display) -> String) -> Result<FileStore, String> {
    FileStore::open(directory).map_err(|e| match e.kind() {
        io::ErrorKind::NotFound => is_missing(&failed(&e)),
        _ => failed(&e),
    })
}

fn is_missing(error: &str) -> String {
    format!("{error}\n{MISSING}. {MISSING_WITH_VARIABLES}")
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
    let store = open(directory, &failed)?;
    let record = store.read().map_err(|e| failed(&e))?;
    let record = record.ok_or_else(|| is_missing(&failed(&"there is no file record in it")))?;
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
    // Most VMs have neither.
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
                 the VM, use it. If there is no file record in it, perhaps its file system is not \
                 mounted. Only if you are certain that the VM never had a record, create it in \
                 another directory. If its record is lost, first read \"If the record is not \
                 found\" in docs/save-restore.md",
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

/// Writes that the next start uses the variables `to`, and returns the new revision of the record. The
/// error is a message for the user.
///
/// The record does not know whether the store has them. If not, the next start is refused, and nothing is
/// lost.
pub fn set_variables(
    directory: &Path,
    revision: Revision,
    to: Generation,
    discards_saved: bool,
) -> Result<Revision, String> {
    let failed =
        |e: &dyn Display| format!("cannot change the ownership record in {directory:?}: {e}");
    let choice = VariablesChoice {
        host: HostId::of_this_host().map_err(|e| failed(&e))?,
        revision,
        to,
        discards_saved,
    };
    let store = open(directory, &failed)?;
    let lock = store.lock().map_err(|e| failed(&e))?;
    let hint = |e: &OwnershipError| match e {
        // The VM can have run in between, so nobody may only repeat the last step.
        OwnershipError::Conflict => {
            "\nhint: the record is not the one with this revision any more. The VM can have run since \
             then, so begin again: look at the record and the store, and then choose"
        }
        OwnershipError::Refused(Refusal::HasSavedState(_)) => {
            "\nhint: these saved data only fit to the UEFI variables that the record has now. \
             --discard-saved gives them up: what was in the memory of the guest is then lost"
        }
        _ => "",
    };
    let record = choose_variables(&store, lock, &choice).map_err(|e| match e {
        OwnershipError::Refused(Refusal::NoRecord) => is_missing(&failed(&e)),
        _ => format!("{}{}", failed(&e), hint(&e)),
    })?;
    Ok(record.revision())
}

#[cfg(test)]
mod tests {
    use tivisor::ownership::{GenerationNumber, Generations, Owner, Rollback, StoreId};
    use tivisor::saved::SavedId;

    use super::*;

    fn parse(arguments: &[&str]) -> Result<Command, String> {
        let arguments: Vec<_> = arguments.iter().map(OsString::from).collect();
        super::parse(&arguments)
    }

    #[test]
    fn every_command_has_its_arguments() {
        let create = |variables| Command::Create {
            directory: "a/b".into(),
            variables,
        };
        assert_eq!(parse(&["create", "a/b"]), Ok(create(None)));
        assert_eq!(parse(&["show", "a/b"]), Ok(Command::Show("a/b".into())));
        let generation = variables(9);
        let text = generation.to_string();
        let with_value = format!("--variables={text}");
        let expected = Ok(create(Some(generation.clone())));
        assert_eq!(parse(&["create", "a/b", "--variables", &text]), expected);
        assert_eq!(parse(&["create", &with_value, "a/b"]), expected);

        let revision = "ab".repeat(16);
        let set = |discards_saved| Command::SetVariables {
            directory: "a".into(),
            revision: revision.parse().unwrap(),
            to: generation.clone(),
            discards_saved,
        };
        let usual = ["set-variables", "a", "--revision", &revision, "--to", &text];
        assert_eq!(parse(&usual), Ok(set(false)));
        let all = [
            &usual[..1],
            &["--discard-saved", "--to", &text],
            &usual[1..4],
        ];
        assert_eq!(parse(&all.concat()), Ok(set(true)));

        for wrong in [
            &[][..],
            &["show"],
            &["create"],
            &["create", ""],
            &["create", "--force"],
            &["create", "a", "b"],
            &["create", "a", "--variables"],
            &["create", "a", "--variables", ""],
            &["create", "a", "--variables", &text[1..]],
            &["create", "a", "--variables", &text[..text.len() - 2]],
            &["create", "a", "--variables", "--to"],
            &["create", "a", &with_value, &with_value],
            &["create", "a", "--discard-saved"],
            &["create", "a", "--revision", &revision],
            &["show", ""],
            &["show", "--force"],
            &["show", "a", "b"],
            &["show", "a", &with_value],
            &["set-variables", "a"],
            &["set-variables", "a", "--to", &text],
            &["set-variables", "a", "--revision", &revision],
            &["set-variables", "a", "--revision", &text, "--to", &text],
            &[
                "set-variables",
                "a",
                "--revision",
                &revision,
                "--to",
                &revision,
            ],
            &["set-variables", "--revision", &revision, "--to", &text],
            &[&usual[..], &["--discard-saved", "--discard-saved"]].concat(),
            &[&usual[..], &["--discard-saved=1"]].concat(),
            &["remove", "a"],
        ] {
            assert!(parse(wrong).is_err(), "{wrong:?}");
        }
    }

    /// A directory with a record, which is deleted at the end.
    struct Directory(PathBuf);

    impl Directory {
        fn new(name: &str) -> Self {
            let name = format!("tivisor-ownership-{name}-{}", std::process::id());
            Self(std::env::temp_dir().join(name))
        }

        fn record(&self) -> Record {
            let store = FileStore::open(&self.0).unwrap();
            store.read().unwrap().unwrap()
        }

        fn change(&self, change: impl FnOnce(&mut Contents)) -> Revision {
            let store = FileStore::open(&self.0).unwrap();
            let last = self.record();
            let mut contents = last.contents().clone();
            change(&mut contents);
            let new = Record::new(contents).unwrap();
            store.replace(Some(last.revision()), &new).unwrap();
            new.revision()
        }
    }

    impl Drop for Directory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_choice_is_only_for_the_record_that_somebody_has_seen() {
        let directory = Directory::new("set-variables");
        create(&directory.0, Some(variables(9))).unwrap();
        let first = directory.record().revision();
        let to = variables(8);
        let set = |revision, discards| set_variables(&directory.0, revision, to.clone(), discards);

        let id = SavedId::random().unwrap();
        let saved = directory.change(|contents| contents.saved_state = Some(id));
        let unchanged = |result: Result<_, String>| {
            assert!(result.is_err());
            assert_eq!(directory.record().revision(), saved);
        };
        unchanged(set(first, true));
        unchanged(set(saved, false));
        unchanged(set_variables(&directory.0, saved, variables(10), true));
        let lock = FileStore::open(&directory.0).unwrap().lock().unwrap();
        unchanged(set(saved, true));
        drop(lock);

        let new = set(saved, true).unwrap();
        let record = directory.record();
        assert_eq!(record.revision(), new);
        let contents = record.contents();
        assert_eq!(contents.generations.variables, Some(to.clone()));
        assert!(contents.variables_chosen);
        assert_eq!(contents.saved_state, None);
        assert_eq!(contents.owner.number, 9);
        // Nothing has to be given up any more.
        set(new, false).unwrap();
    }

    /// The file system of the record is not mounted, for example.
    #[test]
    fn without_a_record_the_commands_do_not_tell_to_create_one_at_once() {
        let directory = Directory::new("no-record");
        create(&directory.0, None).unwrap();
        let revision = directory.record().revision();
        fs::remove_file(directory.0.join("record")).unwrap();
        let check = || {
            let set = set_variables(&directory.0, revision, variables(1), false);
            for error in [set.unwrap_err(), show(&directory.0).unwrap_err()] {
                let hint = format!("\n{MISSING}. {MISSING_WITH_VARIABLES}");
                assert!(error.ends_with(&hint), "{error}");
            }
        };
        check();
        fs::remove_dir_all(&directory.0).unwrap();
        check();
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
