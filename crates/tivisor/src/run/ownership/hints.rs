//! What the user reads if the record refuses a start. The names of the arguments only exist here.
//!
//! **A VM that keeps its UEFI variables** gets the same parts for each reason: what is wrong, warnings if
//! something shows that the record or the store is not the last one, what was found, and where the steps
//! are. **No message says what to do.** TiVisor does not know from which moment the disks are, or whether
//! the VM has run on another host, and the wrong step destroys the file systems of the guest or loses its
//! keys. `docs/uefi-variables.md` tells what to find out first, and it is the only place for that.
//!
//! The rules are 4.6 in `docs/spec/03-firmware-boot/04-ownership-record.md`.

use tivisor::ownership::{
    Contents, Evidence, Generation, OwnershipError, Record, Refusal, StartRequest, Usage,
    VariableStore, evidence,
};

use super::SET_BACK;
use crate::ownership_command::{MISSING, MISSING_WITH_VARIABLES};

/// It is in all messages of a VM that keeps its variables, except if a program has made a mistake.
const NOTE: &str = "do not start or restore this VM before you know which of its disks, store, ownership \
                    record and saved data are the newest, and never set newer ones back so that they fit \
                    to older ones";

const STEPS: &str = "\"If TiVisor refuses to start a VM\" in docs/uefi-variables.md has the steps";

/// The programs do not fit to each other. The user has nothing to find out.
const MISTAKE: &str = "this is a mistake of tivisor-variables, or it has another version than tivisor. \
                       The VM and its ownership record are as before. Use the same version of both, and \
                       try the same again";

/// The directory of the record, or the record in it, does not exist.
pub(super) fn missing(keeps_variables: bool) -> String {
    match keeps_variables {
        true => format!("{MISSING}. {MISSING_WITH_VARIABLES}"),
        false => MISSING.into(),
    }
}

/// Whether the VM of the record is the one of this process. It is then in use as it should be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct IsRunning(pub(super) bool);

/// The message for the user. `record` is the one that was read for this start, and `source` is the
/// argument for the process with the UEFI variables, if the VM keeps them.
pub(super) fn describe(
    error: &OwnershipError,
    request: &StartRequest,
    record: Option<&Record>,
    source: &str,
) -> String {
    let OwnershipError::Refused(refusal) = error else {
        return error.to_string();
    };
    match &request.variables {
        Some(store) => with_variables(
            refusal,
            request,
            store,
            record.map(Record::contents),
            source,
            IsRunning(false),
        ),
        None => match record.and_then(|r| r.contents().generations.variables.as_ref()) {
            Some(recorded) => without_connection(refusal, request, recorded),
            None => without_variables(refusal, request),
        },
    }
}

/// The record is that of a VM with variables, but the command is that of one without. The steps for the
/// others are wrong here: some of them turn the protection off or give a saved VM up.
fn without_connection(refusal: &Refusal, request: &StartRequest, recorded: &Generation) -> String {
    let headline = headline(refusal);
    let hint = if request.restored.is_some() {
        "the command has no --variables-with. If this VM keeps its UEFI variables, restore it with this \
         argument and its own store, and start tivisor-variables serve with --for-restore. If it does not \
         keep any, this is the ownership record of another VM"
    } else {
        "the command has no --variables-with. If this VM keeps its UEFI variables, start it with this \
         argument, its own store and the image of the firmware for it. If it does not keep any, this is \
         the ownership record of another VM"
    };
    format!(
        "{headline}\nownership record: it is of a VM that keeps its UEFI variables, {recorded}\n\
         hint: {hint}. Do not try another --ownership-claim because of this message. {STEPS}"
    )
}

fn headline(refusal: &Refusal) -> String {
    match refusal {
        Refusal::NotOwner(_) => OTHER_HOST.into(),
        Refusal::NoRecord => format!("the directory has no ownership record\n{MISSING}"),
        _ => refusal.to_string(),
    }
}

/// The same if the process with the UEFI variables has refused before the record could. `error` is from
/// that process, so nobody has checked it, and nothing here depends on it.
pub(super) fn refused_by_store(
    error: &str,
    record: &Contents,
    source: &str,
    is_running: IsRunning,
) -> String {
    let (record, connection) = (of_record(record, is_running), connection(source));
    format!(
        "{error}\nwarning: {IF_NEWER}\nownership record: {record}\n{connection}\nnote: {NOTE}\n\
         hint: {STEPS}"
    )
}

/// The same after a reset, if another process keeps the UEFI variables now. The VM has run until the
/// reset, or was ready for that.
pub(super) fn after_reset(
    refusal: &Refusal,
    request: &StartRequest,
    record: &Contents,
    source: &str,
) -> String {
    let store = request.variables.clone().unwrap_or_default();
    with_variables(
        refusal,
        request,
        &store,
        Some(record),
        source,
        IsRunning(true),
    )
}

/// Where to look for a wrong path. This process does not know the directory of the store.
fn connection(source: &str) -> String {
    format!(
        "connection: {source}. The store is the directory that this tivisor-variables was started with"
    )
}

const IF_NEWER: &str = "if the store is newer than the ownership record, the record can be an older copy. \
                        The disks are newer than it then, and the saved data that it names must not be \
                        used";

fn with_variables(
    refusal: &Refusal,
    request: &StartRequest,
    store: &VariableStore,
    record: Option<&Contents>,
    source: &str,
    is_running: IsRunning,
) -> String {
    let mut lines = vec![headline(refusal)];
    if let Some(record) = record {
        let all = evidence(record, request);
        lines.extend(
            all.into_iter()
                .map(|one| format!("warning: {}", warning(one))),
        );
        lines.push(format!(
            "ownership record: {}",
            of_record(record, is_running)
        ));
        lines.push(format!("store: {}", of_store(request, store)));
    } else {
        lines.push("store: not examined, because there is no ownership record".into());
    }
    lines.push(connection(source));
    if let Some(restored) = request.restored {
        let variables = variables(store.saved());
        lines.push(format!("saved data {}: {variables}", restored.id));
    }
    match refusal {
        Refusal::VariablesNotPrepared | Refusal::WrongVariables(_) => {
            lines.push(format!("hint: {MISTAKE}"));
        }
        _ => lines.extend([format!("note: {NOTE}"), format!("hint: {STEPS}")]),
    }
    lines.join("\n")
}

/// What has to be known before anything else.
fn warning(evidence: Evidence) -> &'static str {
    match evidence {
        Evidence::OtherStore => {
            "this can be the store of another VM, or it can have been created again. TiVisor cannot \
             compare its numbers with the ownership record, so the record can also be an older copy"
        }
        Evidence::OldRecord => {
            "there are newer UEFI variables than those of the ownership record. If the VM has run, on \
             this or on another host, after this record was written, the record is an older copy, the \
             disks are newer than it, and the saved data that it names must not be used"
        }
        Evidence::TwoHistories => {
            "there are two different UEFI variables with the same number. So the store was copied, and \
             both copies were used. Only one of them belongs to the disks"
        }
    }
}

fn of_record(record: &Contents, is_running: IsRunning) -> String {
    let Contents {
        owner: _,
        generations,
        variables_chosen,
        usage,
        generation_id: _,
        rollback,
        saved_state,
    } = record;
    let mut text = variables(generations.variables.as_ref());
    if *variables_chosen {
        text += ", chosen while the VM was stopped";
    }
    if let Some(tpm) = &generations.tpm {
        text += &format!("; TPM {tpm}");
    }
    text += match usage {
        Usage::InUse if is_running == IsRunning(true) => "; the VM is that of this process",
        Usage::Stopped => "; the VM was stopped",
        Usage::InUse => "; the VM was not stopped properly after its last start",
    };
    match saved_state {
        Some(id) => text += &format!("; its last state is in the saved data {id}"),
        None => text += "; no saved data",
    }
    if let Some(rollback) = rollback {
        let parts = [
            (rollback.disk(), "disks"),
            (rollback.variables(), "UEFI variables"),
            (rollback.tpm(), "TPM"),
        ];
        let parts = parts.into_iter().filter(|(is_set_back, _)| *is_set_back);
        let parts: Vec<_> = parts.map(|(_, part)| part).collect();
        text += &format!("; set back since then: {}", parts.join(", "));
    }
    text
}

fn of_store(request: &StartRequest, store: &VariableStore) -> String {
    let found = &request.found;
    let mut text = match (&found.variables, store.newest()) {
        (None, Some(newest)) => format!("no variables that fit; the newest are {newest}"),
        (found, _) => variables(found.as_ref()),
    };
    if !store.prepared().is_empty() {
        let unused = store.prepared().iter().map(Generation::to_string);
        let unused: Vec<_> = unused.collect();
        text += &format!("; not used yet: {}", unused.join(", "));
    }
    if let Some(tpm) = &found.tpm {
        text += &format!("; TPM {tpm}");
    }
    text
}

fn variables(generation: Option<&Generation>) -> String {
    match generation {
        Some(generation) => format!("variables {generation}"),
        None => "no variables".into(),
    }
}

const OTHER_HOST: &str = "the ownership record says that the VM belongs to another host. It also says this if \
                          the machine ID of this host has changed";

/// The VMs without `--variables-with`. These texts have the steps, because only the disks and the saved data have to fit.
fn without_variables(refusal: &Refusal, request: &StartRequest) -> String {
    let hint = match refusal {
        // It does not help to print the names, which are no names that anybody knows.
        Refusal::NotOwner(_) => {
            return format!(
                "{OTHER_HOST}\nhint: never start it here if it can still run on the other host. If it \
                 is certain that it cannot, create a new record in another directory. The new record \
                 knows nothing about saved data. If the VM was saved when it ended last, restore it \
                 before any tivisor run, or what was in its memory is lost. That needs \
                 --ownership-claim rolled-back, which is only right if the disks are still as they were \
                 at the save, or were set back to it"
            );
        }
        Refusal::NoRecord => return headline(refusal),
        Refusal::HasSavedState(_) => {
            String::from(
                "to continue the VM, use tivisor restore with the directory of these saved data and \
             --ownership-claim continues, if nobody has changed its disks since then. To give them up \
             and start the VM without them, use --ownership-claim rolled-back: what was in the memory \
             of the guest is then lost, as after a power cut, and these saved data cannot be used with \
             these disks any more",
            ) + OLD_RECORD
        }
        // Setting the disks back would lose this newer state.
        Refusal::NotLastState { last: Some(_), .. } => format!(
            "to continue the VM, use tivisor restore with the directory of those saved data; for all \
             others, it says this again and changes nothing. Only to give that state up: \
             {SET_BACK}{OLD_RECORD}"
        ),
        Refusal::NotLastState { .. } => SET_BACK.into(),
        Refusal::CannotDiscard if request.restored.is_some() => format!(
            "--ownership-claim discards-saved is only for tivisor run. To restore the VM, use \
             --ownership-claim continues if nobody has changed its disks since the save. If something \
             was set back: {SET_BACK}\nnote: {ONCE}"
        ),
        Refusal::CannotDiscard => format!(
            "use --ownership-claim continues. If the record then names saved data, and you want to \
             give them up, use --ownership-claim rolled-back\nnote: {ONCE}"
        ),
        // `tivisor run` and `tivisor restore` do not create a record, do not accept the claim that
        // nobody knows for a restore, and tell the errors at the end in another way. The others need a
        // store.
        Refusal::Exists
        | Refusal::NotPrepared
        | Refusal::UnknownDisks
        | Refusal::RolledBackAtEnd
        | Refusal::OtherStore(_)
        | Refusal::ForeignGeneration { .. }
        | Refusal::NoVariables(_)
        | Refusal::OtherVariables { .. }
        | Refusal::ChooseVariables(_)
        | Refusal::VariablesNotPrepared
        | Refusal::WrongVariables(_)
        | Refusal::Problems(..) => return refusal.to_string(),
    };
    format!("{refusal}\nhint: {hint}")
}

/// The record cannot know it if somebody has set back only the record. Nothing warns about that.
const OLD_RECORD: &str = "\nnote: this is only right if the VM has not run, on any host, since the record was \
                          written. If there are newer saved data or newer disks than those that the record \
                          knows, it is an older copy, and the saved data that it names must not be used with \
                          newer disks";

/// Whoever is told to claim a rollback also reads this. `discards-saved` does not exist for VMs without
/// `--variables-with`, and this is only for them.
const ONCE: &str = "use --ownership-claim rolled-back for one start only, and never write it into \
                    anything that starts the VM by itself, because it turns the protection off. If the \
                    VM is started by the example for systemd, follow docs/systemd.md instead of using \
                    tivisor directly";

#[cfg(test)]
mod tests {
    use tivisor::ownership::{
        Cause, Claim, GenerationNumber, Generations, HostId, Owner, RestoredFrom, Rollback,
        StoreId, Unverified, Usage, VariableStore, decide,
    };
    use tivisor::saved::SavedId;

    use super::*;

    const EVERYTHING: Claim = Claim::RolledBack(Rollback::ALL);
    const OWNER: u64 = 5;
    const SOURCE: &str = "--variables-with fd=3";

    fn generation(store: u8, owner: u64, sequence: u64) -> Generation {
        Generation {
            store: StoreId::from_bytes([store; 16]),
            number: GenerationNumber { owner, sequence },
            hash: vec![sequence as u8; 2],
        }
    }

    /// A start that is refused. It is usually that of a VM that was stopped with the generation 5-16.
    #[derive(Debug)]
    struct Case {
        name: &'static str,
        record: Contents,
        request: StartRequest,
        /// What another function than [`decide`] says.
        later: Option<Refusal>,
    }

    impl Case {
        fn new(
            name: &'static str,
            claim: Claim,
            found: Option<Generation>,
            prepared: &[Generation],
        ) -> Self {
            let host = || HostId::new(b"here").unwrap();
            Self {
                name,
                record: Contents {
                    owner: Owner {
                        host: host(),
                        number: OWNER,
                    },
                    generations: Generations {
                        variables: Some(generation(0xab, OWNER, 16)),
                        tpm: None,
                    },
                    variables_chosen: false,
                    usage: Usage::Stopped,
                    generation_id: [1; 16],
                    rollback: None,
                    saved_state: None,
                },
                request: StartRequest {
                    host: host(),
                    number: None,
                    cause: Cause::Requested {
                        claim,
                        accepted: None,
                    },
                    restored: None,
                    found: Generations {
                        variables: found,
                        tpm: None,
                    },
                    variables: VariableStore::new(prepared.to_vec()),
                    unverified: Unverified::Start,
                    new_generation_id: [2; 16],
                },
                later: None,
            }
        }

        /// It keeps no UEFI variables.
        fn without_variables(name: &'static str, claim: Claim) -> Self {
            let mut new = Self::new(name, claim, None, &[]);
            new.record.generations.variables = None;
            new.request.variables = None;
            new
        }

        fn record(mut self, change: impl FnOnce(&mut Contents)) -> Self {
            change(&mut self.record);
            self
        }

        fn store(mut self, change: impl FnOnce(VariableStore) -> VariableStore) -> Self {
            self.request.variables = self.request.variables.map(change);
            self
        }

        fn restores(mut self, id: SavedId, saved: Option<Generation>) -> Self {
            let keeps_generation_id = false;
            self.request.restored = Some(RestoredFrom {
                id,
                keeps_generation_id,
            });
            match saved {
                Some(saved) => self.store(|store| store.with_saved(saved)),
                None => self,
            }
        }

        fn later(mut self, refusal: Refusal) -> Self {
            self.later = Some(refusal);
            self
        }

        fn refusal(&self) -> Refusal {
            if let Some(refusal) = &self.later {
                return refusal.clone();
            }
            let record = Record::new(self.record.clone()).unwrap();
            decide(Some(&record), &self.request).expect_err(self.name)
        }

        fn text(&self) -> String {
            let refusal = OwnershipError::Refused(self.refusal());
            let record = Record::new(self.record.clone()).unwrap();
            describe(&refusal, &self.request, Some(&record), SOURCE)
        }
    }

    /// All refusals that `tivisor run` and `tivisor restore` can show, in each form.
    fn cases(id: SavedId, other: SavedId) -> Vec<Case> {
        use Claim::*;
        let g = |owner, sequence| generation(0xab, owner, sequence);
        let some = |owner, sequence| Some(g(owner, sequence));
        let elsewhere = |owner| Some(generation(0xcd, owner, 9));
        let saved = |contents: &mut Contents| contents.saved_state = Some(id);
        let chosen = |contents: &mut Contents| contents.variables_chosen = true;
        let nothing = |contents: &mut Contents| contents.generations.variables = None;
        let empty = |_| VariableStore::empty();
        let disks = Rollback::new(true, false, false).unwrap();
        let tpm = |mut case: Case, found| {
            case.record.generations.tpm = Some(g(OWNER, 1));
            case.request.found.tpm = Some(found);
            case
        };
        vec![
            Case::new(
                "no variables, run, from before its first start",
                Continues,
                None,
                &[g(5, 1)],
            ),
            Case::new(
                "no variables, run, from before another owner",
                EVERYTHING,
                None,
                &[],
            )
            .store(|store| store.with_newest(g(4, 7))),
            Case::new(
                "no variables, run, a number that is too large",
                Continues,
                None,
                &[g(6, 1)],
            ),
            Case::new("no variables, run, nothing", Continues, None, &[]),
            Case::new(
                "no variables, run, a former owner has gone on",
                Continues,
                None,
                &[],
            )
            .record(|contents| contents.generations.variables = some(4, 16))
            .store(|store| store.with_newest(g(4, 18))),
            Case::new(
                "no variables, restore, a former owner has gone on",
                EVERYTHING,
                None,
                &[],
            )
            .record(|contents| contents.generations.variables = some(4, 16))
            .store(|store| store.with_newest(g(4, 18)))
            .restores(id, some(4, 16)),
            Case::new("no variables, restore, a new store", Continues, None, &[])
                .record(saved)
                .store(empty)
                .restores(id, some(5, 16)),
            Case::new(
                "no variables, restore, from before another owner",
                EVERYTHING,
                None,
                &[],
            )
            .store(|store| store.with_newest(g(4, 7)))
            .restores(id, some(5, 16)),
            Case::new("no variables, restore, nothing", EVERYTHING, None, &[])
                .restores(id, some(5, 16)),
            Case::new("saved data without variables", EVERYTHING, some(5, 16), &[])
                .restores(id, None),
            Case::new(
                "saved data with other variables",
                Continues,
                some(5, 16),
                &[],
            )
            .record(saved)
            .restores(id, some(5, 12)),
            Case::new("run, older variables", Continues, some(5, 12), &[]),
            Case::new(
                "run, older variables and a change",
                Continues,
                some(5, 12),
                &[g(5, 13)],
            ),
            Case::new(
                "run, older variables of another owner",
                Continues,
                some(4, 12),
                &[],
            ),
            Case::new("run, newer variables", Continues, some(5, 17), &[]),
            Case::new(
                "restore, other variables than at the end",
                Continues,
                some(5, 12),
                &[],
            )
            .record(saved)
            .restores(id, some(5, 12)),
            Case::new(
                "choose, no variables in the record",
                Continues,
                some(5, 16),
                &[],
            )
            .record(nothing),
            Case::new(
                "choose, no variables in the record, restore",
                EVERYTHING,
                some(5, 16),
                &[],
            )
            .record(nothing)
            .restores(id, some(5, 16)),
            Case::new(
                "choose, older variables and a change",
                EVERYTHING,
                some(5, 12),
                &[g(5, 13)],
            ),
            Case::new("choose, newer variables", EVERYTHING, some(5, 17), &[]),
            Case::new("choose, others are chosen", Continues, some(5, 17), &[]).record(chosen),
            // The command only has the claim for everything, which needs no choice here.
            Case::new(
                "choose, others are chosen, restore",
                Claim::RolledBack(Rollback::new(true, false, false).unwrap()),
                some(5, 15),
                &[],
            )
            .record(chosen)
            .restores(id, some(5, 15)),
            Case::new(
                "choose, others are chosen, a number that is too large",
                Continues,
                None,
                &[g(6, 1)],
            )
            .record(chosen),
            Case::new("choose, the chosen ones are lost", Continues, None, &[]).record(chosen),
            Case::new("another store", Continues, elsewhere(5), &[]),
            Case::new(
                "another store with a change",
                EVERYTHING,
                elsewhere(5),
                &[generation(0xcd, 5, 10)],
            ),
            Case::new(
                "another store with a number that is too large",
                Continues,
                elsewhere(6),
                &[],
            ),
            Case::new(
                "another store, restore",
                Continues,
                elsewhere(5),
                &[generation(0xcd, 5, 10)],
            )
            .restores(id, some(5, 16)),
            tpm(
                Case::new("another store of the TPM", Continues, some(5, 16), &[]),
                generation(0xcd, 5, 1),
            ),
            Case::new("a former owner", Continues, some(4, 17), &[])
                .record(|contents| contents.generations.variables = some(4, 16)),
            Case::new("a former owner, restore", Continues, some(4, 17), &[])
                .record(|contents| contents.generations.variables = some(4, 16))
                .restores(id, some(4, 17)),
            Case::new("a later owner", Continues, some(6, 1), &[]),
            Case::new("run, older variables, killed", Continues, some(5, 12), &[])
                .record(|contents| contents.usage = Usage::InUse),
            Case::new("another host", Continues, some(5, 16), &[])
                .record(|contents| contents.owner.host = HostId::new(b"other").unwrap()),
            Case::new(
                "another store with nothing but a change",
                Continues,
                None,
                &[generation(0xcd, 5, 10)],
            ),
            Case::new("only a part was set back, run", Continues, some(5, 16), &[])
                .record(|contents| contents.rollback = Some(disks)),
            Case::new(
                "only a part was set back, restore",
                RolledBack(disks),
                some(5, 16),
                &[],
            )
            .restores(id, some(5, 16)),
            Case::new("no answer about the variables", Continues, some(5, 16), &[])
                .later(Refusal::VariablesNotPrepared),
            Case::new(
                "a wrong answer about the variables, restore",
                Continues,
                some(5, 16),
                &[],
            )
            .restores(id, some(5, 16))
            .later(Refusal::WrongVariables(g(5, 1))),
            tpm(
                Case::new("a later owner of the TPM", Continues, some(5, 16), &[]),
                g(6, 1),
            ),
            Case::new("a saved VM", Continues, some(5, 16), &[]).record(saved),
            Case::new(
                "other saved data are the last ones",
                Continues,
                some(5, 16),
                &[],
            )
            .record(saved)
            .restores(other, some(5, 16)),
            Case::new(
                "no saved data are the last ones",
                Continues,
                some(5, 16),
                &[],
            )
            .restores(id, some(5, 16)),
            Case::new(
                "restore, nothing to discard",
                DiscardsSaved,
                some(5, 16),
                &[],
            )
            .restores(id, some(5, 16)),
            Case::without_variables("without variables, a saved VM", Continues).record(saved),
            Case::without_variables(
                "without variables, other saved data are the last ones",
                Continues,
            )
            .record(saved)
            .restores(other, None),
            Case::without_variables(
                "without variables, no saved data are the last ones",
                Continues,
            )
            .restores(id, None),
            Case::without_variables("without variables, killed", Continues)
                .record(|contents| contents.usage = Usage::InUse)
                .restores(id, None),
            Case::without_variables("without variables, the disks were set back", Continues)
                .record(saved)
                .record(|contents| contents.rollback = Some(disks))
                .restores(id, None),
            Case::without_variables("without variables, nothing to discard", DiscardsSaved),
            Case::without_variables("without variables, another host", Continues)
                .record(|contents| contents.owner.host = HostId::new(b"other").unwrap()),
            Case::without_variables("without the connection", Continues)
                .record(|contents| contents.generations.variables = some(5, 16)),
            Case::without_variables("without the connection, a saved VM", Continues)
                .record(|contents| contents.generations.variables = some(5, 16))
                .record(saved),
            Case::without_variables("without the connection, restore", Continues)
                .record(|contents| contents.generations.variables = some(5, 16))
                .record(saved)
                .restores(id, None),
        ]
    }

    /// It has no part that this process has not checked, except for the reason.
    #[test]
    fn a_refusal_of_the_store_has_the_same_parts() {
        let case = Case::new("of the store", Claim::Continues, None, &[]);
        let expected = "the reason
warning: if the store is newer than the ownership record, the record can be an older copy. The disks are \
newer than it then, and the saved data that it names must not be used
ownership record: variables abababababababababababababababab:0000000000000005-0000000000000010:1010; the VM \
was stopped; no saved data
connection: --variables-with fd=3. The store is the directory that this tivisor-variables was started with
note: do not start or restore this VM before you know which of its disks, store, ownership record and \
saved data are the newest, and never set newer ones back so that they fit to older ones
hint: \"If TiVisor refuses to start a VM\" in docs/uefi-variables.md has the steps";
        assert_eq!(
            refused_by_store("the reason", &case.record, SOURCE, IsRunning(false)),
            expected
        );
    }

    /// The file system is not mounted, for example. The store was not looked at, and nobody learns that it
    /// has no variables.
    #[test]
    fn without_a_record_nobody_is_told_to_create_another_one() {
        const HINT: &str = "hint: first check the path, and whether its file system is mounted. If this VM \
has run with an ownership record before, do not create another one: look for its record, also on the host \
where it ran last. With another record, TiVisor cannot notice that the VM runs on another host, and two VMs \
with the same disks destroy them. If it never had one, tivisor ownership create creates it, but \
only while the VM is stopped, not saved, and cannot run on another host. \"If the record \
is not found\" in docs/save-restore.md tells more";
        let id = SavedId::random().unwrap();
        let text = |case: Case| {
            let refusal = decide(None, &case.request).unwrap_err();
            assert_eq!(refusal, Refusal::NoRecord);
            let error = OwnershipError::Refused(refusal);
            describe(&error, &case.request, None, SOURCE)
        };
        let expected = format!("the directory has no ownership record\n{HINT}");
        for claim in [Claim::Continues, Claim::Unknown, EVERYTHING] {
            let new = || Case::without_variables("no record", claim);
            assert_eq!(text(new()), expected);
            assert_eq!(text(new().restores(id, None)), expected);
            let with_variables = text(Case::new("no record", claim, None, &[]));
            let parts = "store: not examined, because there is no ownership record
connection: --variables-with fd=3. The store is the directory that this tivisor-variables was started with
note: do not start or restore this VM before you know which of its disks, store, ownership record and \
saved data are the newest, and never set newer ones back so that they fit to older ones
hint: \"If TiVisor refuses to start a VM\" in docs/uefi-variables.md has the steps";
            assert_eq!(with_variables, format!("{expected}\n{parts}"));
        }
        assert_eq!(missing(false), HINT);
        let steps = "If the VM keeps its UEFI variables, \"If TiVisor refuses to start a VM\" in \
docs/uefi-variables.md has the steps";
        assert_eq!(missing(true), format!("{HINT}. {steps}"));
    }

    fn all() -> Vec<(Case, String)> {
        let ids = [SavedId::random().unwrap(), SavedId::random().unwrap()];
        let with_text = |case: Case| {
            let text = case.text().replace(&ids[0].to_string(), "SAVED-ID");
            let text = text.replace(&ids[1].to_string(), "OTHER-ID");
            (case, text)
        };
        cases(ids[0], ids[1]).into_iter().map(with_text).collect()
    }

    /// After a change, read all of `hints.txt` again.
    #[test]
    fn the_hints_are_these() {
        let expected = include_str!("hints.txt");
        let mut found = String::new();
        for (case, text) in all() {
            found += &format!("## {}\n{text}\n\n", case.name);
        }
        let found = found.trim_end();
        let expected = expected.trim_end();
        for (found, expected) in found.split("\n\n").zip(expected.split("\n\n")) {
            assert_eq!(found, expected);
        }
        assert_eq!(found, expected);
    }

    /// A new refusal needs a line here. `None` if neither `tivisor run` nor `tivisor restore` can get it
    /// for a VM that keeps its variables.
    fn index(refusal: &Refusal) -> Option<usize> {
        Some(match refusal {
            Refusal::Exists
            | Refusal::NotPrepared
            | Refusal::NoRecord
            | Refusal::RolledBackAtEnd => return None,
            Refusal::NotOwner(_) => 0,
            Refusal::OtherStore(_) => 1,
            Refusal::ForeignGeneration { .. } => 2,
            Refusal::HasSavedState(_) => 3,
            Refusal::NotLastState { .. } => 4,
            Refusal::UnknownDisks => 5,
            Refusal::CannotDiscard => 6,
            Refusal::NoVariables(_) => 7,
            Refusal::OtherVariables { .. } => 8,
            Refusal::ChooseVariables(_) => 9,
            Refusal::VariablesNotPrepared => 10,
            Refusal::WrongVariables(_) => 11,
            Refusal::Problems(_, None) => 12,
            Refusal::Problems(_, Some(_)) => 13,
        })
    }

    /// 4.6 in the document about the record, in other words than [`evidence`]: which of the three
    /// warnings there have to be.
    fn expected_warnings(case: &Case) -> [bool; 3] {
        let record = &case.record;
        let store = case.request.variables.as_ref().unwrap();
        let recorded = &record.generations.variables;
        let valid = [case.request.found.variables.as_ref(), store.newest()];
        let mut expected = [false; 3];
        let all = [valid[0], valid[1], store.saved()].into_iter().flatten();
        let all = all.map(|shown| (shown, false));
        for (shown, is_unused) in all.chain(store.prepared().iter().map(|g| (g, true))) {
            if recorded.as_ref().is_some_and(|r| r.store != shown.store) {
                expected[0] |= Some(shown) != store.saved() || valid.contains(&Some(shown));
                continue;
            }
            let GenerationNumber { owner, sequence } = shown.number;
            expected[1] |= owner > record.owner.number;
            let Some(recorded) = recorded else {
                continue;
            };
            let last = recorded.number;
            let was_killed = record.usage == Usage::InUse && last.owner == record.owner.number;
            if !is_unused {
                expected[1] |= owner > last.owner
                    || (owner == last.owner && sequence > last.sequence && !was_killed);
            }
            expected[2] |= shown.number == last && shown.hash != recorded.hash;
        }
        expected
    }

    /// The same parts for each reason, and nothing that somebody could simply try. This checks all
    /// refusals that a VM with variables can get, not only those of `hints.txt`, and leaves none out.
    #[test]
    fn each_message_has_the_warnings_and_no_steps() {
        let ids = [SavedId::random().unwrap(), SavedId::random().unwrap()];
        let g = |owner, sequence| generation(0xab, owner, sequence);
        let fork = Generation {
            hash: vec![0xff; 2],
            ..g(OWNER, 16)
        };
        let elsewhere = generation(0xcd, OWNER, 16);
        let recorded = [None, Some(g(4, 16)), Some(g(OWNER, 16))];
        let generations = [
            None,
            Some(g(4, 15)),
            Some(g(4, 16)),
            Some(g(4, 18)),
            Some(g(OWNER, 15)),
            Some(g(OWNER, 16)),
            Some(g(OWNER, 18)),
            Some(g(6, 1)),
            Some(fork.clone()),
            Some(elsewhere.clone()),
        ];
        let unused = [
            vec![],
            vec![g(OWNER, 20)],
            vec![g(6, 2)],
            vec![fork.clone(), g(OWNER, 17)],
        ];
        let claims = [
            Claim::Continues,
            Claim::Unknown,
            Claim::DiscardsSaved,
            EVERYTHING,
            Claim::RolledBack(Rollback::new(true, false, false).unwrap()),
        ];
        let only_disks = Rollback::new(true, false, false);
        let states = [
            (Usage::InUse, None, false, None),
            (Usage::InUse, None, true, None),
            (Usage::Stopped, None, false, None),
            (Usage::Stopped, None, false, only_disks),
            (Usage::Stopped, None, true, None),
            (Usage::Stopped, Some(ids[0]), false, None),
            (Usage::Stopped, Some(ids[0]), false, only_disks),
        ];
        let restores = [
            None,
            Some((ids[0], None)),
            Some((ids[0], Some(g(OWNER, 16)))),
            Some((ids[0], Some(g(OWNER, 18)))),
            Some((ids[0], Some(fork))),
            Some((ids[1], Some(elsewhere))),
        ];
        // For each refusal: how often, and with each of the warnings.
        let mut seen = [[0; 4]; 14];
        let mut check = |case: Case| {
            let record = Record::new(case.record.clone()).unwrap();
            if case.later.is_none() && decide(Some(&record), &case.request).is_ok() {
                return;
            }
            let refusal = case.refusal();
            let text = case.text();
            let expected = expected_warnings(&case);
            let seen = &mut seen[index(&refusal).expect("nobody gets this")];
            seen[0] += 1;

            let mut lines = text.lines().skip(1);
            let all = [
                Evidence::OtherStore,
                Evidence::OldRecord,
                Evidence::TwoHistories,
            ];
            for (at, (one, is_expected)) in all.into_iter().zip(expected).enumerate() {
                if is_expected {
                    let line = format!("warning: {}", warning(one));
                    assert_eq!(lines.next(), Some(&*line), "{text}\n{case:?}");
                    seen[at + 1] += 1;
                }
            }
            let store = case.request.variables.as_ref().unwrap();
            let next = lines.next().unwrap();
            assert!(next.starts_with("ownership record: "), "{text}");
            if let Some(recorded) = &case.record.generations.variables {
                assert!(next.contains(&recorded.to_string()), "{text}");
            }
            let saved = case.record.saved_state;
            assert!(saved.is_none_or(|id| next.contains(&id.to_string())));
            let next = lines.next().unwrap();
            assert!(next.starts_with("store: "), "{text}");
            let found = case.request.found.variables.as_ref().or(store.newest());
            for shown in found.into_iter().chain(store.prepared()) {
                assert!(next.contains(&shown.to_string()), "{shown}: {text}");
            }
            let next = lines.next().unwrap();
            assert!(next.starts_with("connection: --variables-with "), "{text}");
            if let Some(restored) = case.request.restored {
                let next = lines.next().unwrap();
                assert!(next.starts_with(&format!("saved data {}: ", restored.id)));
                if let Some(saved) = store.saved() {
                    assert!(next.contains(&saved.to_string()), "{text}");
                }
            }
            let rest: Vec<_> = lines.collect();
            match index(&refusal) {
                Some(10 | 11) => assert_eq!(rest, [format!("hint: {MISTAKE}")]),
                _ => assert_eq!(rest, [format!("note: {NOTE}"), format!("hint: {STEPS}")]),
            }
            // The one argument that it names is the one that the user has given, and nothing to try.
            let text = text.replace("connection: --variables-with", "");
            for word in [
                "--",
                "tivisor run",
                "rolled-back",
                "set-variables",
                "create ",
            ] {
                assert!(!text.contains(word), "{word}: {text}");
            }
        };
        for recorded in &recorded {
            for found in &generations {
                // The other process always tells it. It only counts if there is no candidate.
                for newest in &generations {
                    if found.is_some() && newest.is_some() {
                        continue;
                    }
                    for unused in &unused {
                        for claim in claims {
                            for (usage, saved_state, is_chosen, rollback) in states {
                                if is_chosen && recorded.is_none() {
                                    continue;
                                }
                                for restore in &restores {
                                    let new = || {
                                        let new = Case::new("any", claim, found.clone(), unused);
                                        let new = new.record(|contents| {
                                            contents.generations.variables = recorded.clone();
                                            contents.usage = usage;
                                            contents.saved_state = saved_state;
                                            contents.variables_chosen = is_chosen;
                                            contents.rollback = rollback;
                                        });
                                        let new = match newest.clone() {
                                            Some(newest) => {
                                                new.store(|store| store.with_newest(newest))
                                            }
                                            None => new,
                                        };
                                        match restore {
                                            Some((id, saved)) => new.restores(*id, saved.clone()),
                                            None => new,
                                        }
                                    };
                                    check(new());
                                    // The claim changes nothing for the others.
                                    if claim != Claim::Continues {
                                        continue;
                                    }
                                    check(new().record(|contents| {
                                        contents.owner.host = HostId::new(b"other").unwrap();
                                    }));
                                    // Mistakes of the other process, which are found later.
                                    check(new().later(Refusal::VariablesNotPrepared));
                                    check(new().later(Refusal::WrongVariables(g(OWNER, 1))));
                                }
                            }
                        }
                    }
                }
            }
        }
        for (at, counts) in seen.iter().enumerate() {
            println!("{at}: {counts:?}");
            assert!(counts[0] > 0, "{at}");
            // Another store than that of the record is refused for that first. Without a candidate, these
            // are not possible.
            let never = [matches!(at, 2 | 12 | 13), false, false];
            for (count, never) in counts[1..].iter().zip(never) {
                assert_eq!(*count > 0, !never, "{at}: {counts:?}");
            }
        }
    }

    /// [`Opened::prepare`](super::super::Opened::prepare) never tells a store, whatever is in the
    /// record. If the record has variables, the argument is missing or the record is a wrong one, and none
    /// of the steps for other VMs may be there. Such a start is always refused.
    #[test]
    fn a_vm_without_a_store_only_gets_a_hint_about_uefi_variables_if_its_record_has_some() {
        let id = SavedId::random().unwrap();
        let generations = [
            None,
            Some(generation(1, OWNER, 1)),
            Some(generation(1, 4, 1)),
        ];
        let registered = [
            None,
            Rollback::new(true, false, false),
            Rollback::new(false, true, false),
            Some(Rollback::ALL),
        ];
        let states = [
            (Usage::InUse, None),
            (Usage::Stopped, None),
            (Usage::Stopped, Some(id)),
        ];
        let mut refused = [0; 2];
        let mut check = |case: Case| {
            let record = Record::new(case.record.clone()).unwrap();
            let has_variables = case.record.generations.variables.is_some();
            if decide(Some(&record), &case.request).is_ok() {
                assert!(!has_variables, "{case:?}");
                return;
            }
            let text = case.text();
            refused[usize::from(has_variables)] += 1;
            if has_variables {
                assert!(text.contains("keeps its UEFI variables"), "{text}");
                assert!(text.contains("docs/uefi-variables.md"), "{text}");
                assert!(text.contains("has no --variables-with"), "{text}");
                assert_eq!(
                    text.contains("--for-restore"),
                    case.request.restored.is_some(),
                    "{text}"
                );
                for word in ["rolled-back", "use tivisor restore", "ownership create"] {
                    assert!(!text.contains(word), "{word}: {text}");
                }
                return;
            }
            for word in [
                "tivisor-variables",
                "set-variables",
                "discard",
                "docs/uefi-variables.md",
                "ownership record: ",
                "warning: ",
            ] {
                assert!(!text.contains(word), "{text}");
            }
        };
        for variables in &generations {
            for tpm in &generations {
                for (is_chosen, rollback) in [false, true]
                    .into_iter()
                    .flat_map(|c| registered.map(|r| (c, r)))
                {
                    for (usage, saved_state) in states {
                        for claim in [Claim::Continues, Claim::Unknown, EVERYTHING] {
                            for is_restore in [false, true] {
                                if is_chosen && (variables.is_none() || saved_state.is_some()) {
                                    continue;
                                }
                                let case = Case::without_variables("today", claim);
                                let case = case.record(|contents| {
                                    contents.generations = Generations {
                                        variables: variables.clone(),
                                        tpm: tpm.clone(),
                                    };
                                    contents.variables_chosen = is_chosen;
                                    contents.usage = usage;
                                    contents.saved_state = saved_state;
                                    contents.rollback = rollback;
                                });
                                check(match is_restore {
                                    true => case.restores(id, None),
                                    false => case,
                                });
                            }
                        }
                    }
                }
            }
        }
        assert!(refused.iter().all(|count| *count > 50), "{refused:?}");
    }
}
