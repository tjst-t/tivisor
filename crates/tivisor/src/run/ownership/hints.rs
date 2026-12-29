//! What the user can do if the record refuses a start. The names of the arguments only exist here.
//!
//! The hints about UEFI variables name commands that do not exist yet. No VM of today keeps its
//! variables, so nobody sees them. The rules are 4.6 in
//! `docs/spec/03-firmware-boot/04-ownership-record.md`:
//!
//! - TiVisor does not know from which moment the disks are. A hint has the condition for each case, and
//!   does not say which one it is.
//! - Whoever is told to claim a rollback also reads that it is for one start only.
//! - What the store has is what the other process says. No text says that it is certain.
//! - A hint for a restore never tells to start the VM: that changes the disks, so that they do not fit to
//!   the saved data any more.

use tivisor::ownership::{
    Claim, Generation, OwnershipError, Refusal, Rollback, StartRequest, Step, StoreKind,
    UnclearVariables,
};

use super::SET_BACK;

/// How to choose UEFI variables. This follows a condition, and [`then`] has what comes after it.
const CHOOSE: &str = "choose them with tivisor ownership set-variables, with the revision that tivisor \
                      ownership show prints";

/// What a choice means. [`describe`] adds it to each hint that has [`CHOOSE`].
const CHOSEN: &str = "after somebody has chosen UEFI variables, the changes in all others are lost, \
                      and a store or a copy with others must never be used again. If the record has \
                      saved data, the choice needs --discard-saved. They can then only be restored \
                      with --ownership-claim rolled-back";

/// The first thing to do in most cases. The usual reason is a wrong path.
const FIRST: &str = "first make sure that this is the store of this VM, and that the VM does not \
                     run on another host";

/// The first number of a generation is too large for the record.
const NEW_NUMBERS: &str = "UEFI variables with a first number that is larger than the owner number \
                           of the record cannot be chosen. Only if this VM has such a store on \
                           purpose, and if it is certain that the VM does not run on any host, \
                           tivisor-variables create --from makes a new store of them, which needs a \
                           new ownership record. Before you create that record, move the directory of \
                           the old one, on all hosts, to where nothing uses it to start the VM: a VM \
                           with the old record and one with the new record do not notice each other, \
                           and destroy the disks";

/// [`describe`] adds it to each hint that names the claim. The VMs without UEFI variables have the texts
/// that they always had.
const ONCE: &str = "use --ownership-claim rolled-back for one start only, and never write it into \
                    anything that starts the VM by itself, because it turns the protection off. If the \
                    VM is started by the example for systemd, follow docs/systemd.md instead of using \
                    tivisor directly";

/// The condition for a restore, and what it does to the UEFI variables.
const RESTORE_BACK: &str = "Only if the disks are as they were at the save, because nobody has changed \
                            them since then or because they were set back to it, add --ownership-claim \
                            rolled-back to tivisor restore. TiVisor cannot check whether that is true, \
                            and with other disks, the file systems of the guest can be destroyed. The \
                            UEFI variables, with the keys and the revocation list, are then those of \
                            the save too";

/// What a new store means.
const OLD_STORE: &str = "After that, never use the old store or a copy of it again, even if somebody \
                         finds it later";

/// The store has newer variables than the record of a VM that was stopped.
const OLD_RECORD: &str = "the ownership record can be an older copy, and the VM can have run on \
                          another host since then. Its disks have then changed too, so do not start \
                          it here, and do not use saved data that this record knows";

/// What the user can do about it.
pub(super) fn describe(error: &OwnershipError, request: &StartRequest) -> String {
    let OwnershipError::Refused(refusal) = error else {
        return error.to_string();
    };
    match hint(refusal, request) {
        Some(hint) => {
            let mut text = format!("{refusal}\nhint: {hint}");
            if hint.contains(CHOOSE) {
                text = format!("{text}\nnote: {CHOSEN}");
            }
            let is_new = request.variables.is_some() || *refusal == Refusal::CannotDiscard;
            if is_new && text.contains("rolled-back") {
                text = format!("{text}\nnote: {ONCE}");
            }
            text
        }
        None => match refusal {
            // It does not help to print the names, which are no names that anybody knows.
            Refusal::NotOwner(_) => {
                "the VM belongs to another host, or the machine ID of this host has changed\nhint: \
                 never start it here if it can still run on the other host. If it is certain that it \
                 cannot, create a new record in another directory. The new record knows nothing about \
                 saved data. If the VM was saved when it ended last, restore it before any tivisor \
                 run, or what was in its memory is lost. That needs --ownership-claim rolled-back, \
                 which is only right if the disks are still as they were at the save, or were set \
                 back to it"
                    .into()
            }
            Refusal::NoRecord => "the directory has no ownership record\nhint: tivisor ownership \
                                  create creates a new directory with a record"
                .into(),
            _ => refusal.to_string(),
        },
    }
}

/// A new refusal needs a line here.
fn hint(refusal: &Refusal, request: &StartRequest) -> Option<String> {
    let steps = refusal.steps(request);
    let is_restore = request.restored.is_some();
    let then = then(request);
    let can_choose = steps.iter().any(|step| matches!(step, Step::Choose(_)));
    let can_roll_back = steps.contains(&Step::Claim(Claim::RolledBack(Rollback::ALL)));
    // Only if it applies: most users have never heard of these numbers.
    let numbers = match steps.contains(&Step::CreateFrom) {
        true => format!(". {NEW_NUMBERS}"),
        false => String::new(),
    };
    Some(match refusal {
        // `describe` has their whole text.
        Refusal::NotOwner(_) | Refusal::NoRecord => return None,
        // `tivisor run` and `tivisor restore` do not create a record, do not accept the claim that
        // nobody knows for a restore, and tell the errors at the end in another way.
        Refusal::Exists
        | Refusal::NotPrepared
        | Refusal::UnknownDisks
        | Refusal::RolledBackAtEnd => return None,
        Refusal::HasSavedState(_) => {
            let continues = "to continue the VM, use tivisor restore with the directory of these saved \
                             data and --ownership-claim continues, if nobody has changed its disks \
                             since then. To give them up and start the VM without them, use";
            let lost = "what was in the memory of the guest is then lost, as after a power cut, and \
                        these saved data cannot be used with these disks any more";
            match request.variables {
                None => format!("{continues} --ownership-claim rolled-back: {lost}"),
                // The other claim would also accept an old store.
                Some(_) => format!(
                    "{continues} --ownership-claim discards-saved: {lost}. If the disks and the store \
                     of the UEFI variables were set back to the same earlier moment, the right claim \
                     is --ownership-claim rolled-back instead"
                ),
            }
        }
        // Setting the disks back would lose this newer state.
        Refusal::NotLastState { last: Some(_), .. } => {
            let set_back = set_back(request);
            format!(
                "to continue the VM, use tivisor restore with the directory of those saved data; for \
                 all others, it says this again and changes nothing. Only to give that state up: \
                 {set_back}"
            )
        }
        Refusal::NotLastState { .. } => set_back(request),
        Refusal::CannotDiscard if is_restore => format!(
            "--ownership-claim discards-saved is only for tivisor run. To restore the VM, use \
             --ownership-claim continues if nobody has changed its disks since the save. If something \
             was set back: {}",
            set_back(request)
        ),
        Refusal::CannotDiscard => String::from(
            "use --ownership-claim continues. If the record then names saved data, and you want to \
             give them up, use --ownership-claim rolled-back",
        ),
        Refusal::OtherStore(other) => match other.kind {
            StoreKind::Variables => {
                let unused = unused(&other.prepared);
                let choose = match can_choose {
                    true => format!(
                        "Only if this VM has a new store on purpose, {CHOOSE}{unused}{then}. "
                    ),
                    false => String::new(),
                };
                let condition = match is_restore && can_choose {
                    // It is already in `then`.
                    true => String::new(),
                    false => format!("{RESTORE_BACK}. "),
                };
                format!(
                    "use the store that belongs to this ownership record. The most likely reason is \
                     that this one belongs to another VM, or was replaced by a new one. {choose}If \
                     the VM was saved, tivisor restore can also create a new store from the saved \
                     data. {condition}{OLD_STORE}{numbers}"
                )
            }
            StoreKind::Tpm => {
                "use the store of the TPM that belongs to this ownership record. The most \
                               likely reason is that this one belongs to another VM"
                    .into()
            }
        },
        Refusal::ForeignGeneration { kind, .. } => {
            let first = "make sure that the VM does not run on another host, and that the ownership \
                         record is the current one and not an older copy. If the VM has run \
                         elsewhere since then, its disks have changed too, so do not start it here, \
                         and do not use saved data that this record knows";
            match kind {
                StoreKind::Variables if can_choose => {
                    format!(
                        "{first}. Only if it is certain that it has not, {CHOOSE}{then}{numbers}"
                    )
                }
                StoreKind::Variables => format!("{first}{numbers}"),
                StoreKind::Tpm => {
                    format!("{first}. Then use the store of the TPM that belongs to this record")
                }
            }
        }
        Refusal::ChooseVariables(unclear) if can_choose || !numbers.is_empty() => {
            let unused = unused(&unclear.prepared);
            let hint = if unclear.is_chosen {
                let other = match can_choose {
                    true => format!(". If other ones are right, {CHOOSE}{unused}{then}"),
                    false => String::new(),
                };
                format!(
                    "{}use the store that has the chosen ones, for example the copy that they were \
                     chosen for. An older generation in a store that also has newer ones cannot be \
                     used: tivisor-variables change --recover makes a new one of it{other}",
                    warning(unclear).unwrap_or_default()
                )
            } else if unclear.recorded.is_none() {
                format!(
                    "{FIRST}. The record has no UEFI variables, so TiVisor cannot find out whether \
                     this is the store of another VM. Only if it is certain that it is the right \
                     one, {CHOOSE}{unused}{then}"
                )
            } else {
                format!("{}{CHOOSE}{unused}{then}", before_choice(unclear))
            };
            format!("{hint}{numbers}")
        }
        Refusal::NoVariables(_) | Refusal::ChooseVariables(_) if is_restore && can_roll_back => {
            format!(
                "if the VM still has its store, use that one. If it is lost, this restore can put \
                 the UEFI variables of the saved data into the new one. {RESTORE_BACK}. {OLD_STORE}"
            )
        }
        Refusal::NoVariables(unclear) if can_choose || !numbers.is_empty() => {
            let warning = warning(unclear);
            let first = match &warning {
                Some(warning) => format!(
                    "another owner of the VM has written UEFI variables that are newer than those of \
                     the ownership record, and the VM may still run there. {}",
                    capitalized(warning)
                ),
                None => format!(
                    "{FIRST}. A store looks like this if it was set back to a copy from before its \
                     first start, or from before the VM got another owner. Only if it was, "
                ),
            };
            let choose = match can_choose {
                true => format!("{CHOOSE}{}{then}", unused(&unclear.prepared)),
                false => "go on".into(),
            };
            let new_store = match (is_restore, &warning) {
                (true, None) => format!(
                    ". Instead of the choice, tivisor restore can also create a new store from the \
                     saved data. {OLD_STORE}"
                ),
                (true, Some(_)) => format!(
                    ". Under the same condition, tivisor restore can also create a new store from the \
                     saved data instead of the choice. {OLD_STORE}"
                ),
                (false, _) => String::new(),
            };
            format!("{first}{choose}{new_store}{numbers}")
        }
        Refusal::OtherVariables { saved: None, .. } => {
            "these are not saved data of this VM as it is now. Use the right ones".into()
        }
        Refusal::OtherVariables { .. } => format!(
            "first make sure that this is the store of this VM, that these are its saved data, and \
             that the VM does not run on another host. If they are, the store was changed or set \
             back after the save. {RESTORE_BACK}"
        ),
        // The store is empty.
        Refusal::NoVariables(_) | Refusal::ChooseVariables(_) if is_restore => format!(
            "{FIRST}. If the store is lost, tivisor restore can create a new one from the saved data. \
             {RESTORE_BACK}. {OLD_STORE}"
        ),
        Refusal::NoVariables(_) | Refusal::ChooseVariables(_) => format!(
            "first make sure that this is the path of the store of this VM, that its file system is \
             mounted, and that the VM does not run on another host. If the store is lost and the VM \
             was saved, tivisor restore can create a new store from the saved data. {RESTORE_BACK}. \
             Without saved data, or if the disks are not as they were at the save, tivisor-variables \
             create --recorded makes a new store: the keys, the revocation list and the boot order \
             are lost. Then {CHOOSE}{then}. For both ways: {OLD_STORE}"
        ),
        Refusal::VariablesNotPrepared | Refusal::WrongVariables(_) => {
            "this is a mistake of tivisor-variables, or it has another version than tivisor. The \
             ownership record is as before. Use the same version of both, and try the same again"
                .into()
        }
        // The TPM, or a VM without UEFI variables.
        Refusal::Problems(_, None) if !can_roll_back || request.variables.is_none() => return None,
        Refusal::Problems(_, None) => {
            let how = match is_restore {
                true => RESTORE_BACK,
                false => {
                    "Only if the disks and the store of the UEFI variables were set back to the same \
                     moment, add --ownership-claim rolled-back: the keys and the revocation list are \
                     then old too, and somebody has to make the changes since then again"
                }
            };
            format!(
                "the ownership record says that somebody has set back only a part of the VM. Set the \
                 rest back to the same moment too. {how}"
            )
        }
        Refusal::Problems(_, Some(unclear)) if is_restore => format!(
            "{}. The store fits to the saved data, but it is not as at the last end of the VM. \
             {RESTORE_BACK}",
            warning(unclear).map_or(FIRST.into(), |warning| format!("{warning}go on"))
        ),
        Refusal::Problems(_, Some(unclear)) if can_roll_back => format!(
            "{FIRST}. If the VM still has the store that the record knows, use that one. If the \
             disks and the store were set back to the same moment, add --ownership-claim \
             rolled-back: the keys and the revocation list are then old too, and somebody has to \
             make the changes since then again. If only the store was set back, {CHOOSE}{}{then}",
            unused(&unclear.prepared)
        ),
        Refusal::Problems(_, Some(unclear)) => format!(
            "{}{CHOOSE}{}{then}{numbers}",
            before_choice(unclear),
            unused(&unclear.prepared)
        ),
    })
}

/// How to restore older saved data. The VMs without UEFI variables have the text that they always had.
fn set_back(request: &StartRequest) -> String {
    match request.variables {
        None => SET_BACK.into(),
        Some(_) => format!(
            "{SET_BACK}. The UEFI variables, with the keys and the revocation list, are then those of \
             the save too"
        ),
    }
}

/// What to do after a choice. The record matches then, so nothing else tells the guest that it was set
/// back.
fn then(request: &StartRequest) -> String {
    match request.restored {
        Some(_) => {
            format!(". Then restore the VM again, and do not start it in between. {RESTORE_BACK}")
        }
        None => String::from(
            ". Then start the VM again. If the disks or the store were set back, that start needs \
             --ownership-claim rolled-back, although it is not refused without it",
        ),
    }
}

/// What has to be certain before somebody uses variables that are newer than those of the record.
/// `None` if there are none.
fn warning(unclear: &UnclearVariables) -> Option<String> {
    unclear.has_newer().then(|| {
        format!(
            "{OLD_RECORD}. {}. Only if it is certain that the VM has not run on another host, ",
            capitalized(FIRST)
        )
    })
}

/// What has to be certain before somebody chooses.
fn before_choice(unclear: &UnclearVariables) -> String {
    let find_out = || format!("{FIRST}. Find out which of them belong to the disks. Then ");
    warning(unclear).unwrap_or_else(find_out)
}

/// Where a change of the keys can be. This follows [`CHOOSE`].
fn unused(prepared: &[Generation]) -> &'static str {
    match prepared.is_empty() {
        true => "",
        false => {
            ". If somebody has changed the keys while the VM was stopped, only the ones that no VM has \
             used have this change"
        }
    }
}

fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    let first = chars.next().map(|first| first.to_ascii_uppercase());
    first.into_iter().chain(chars).collect()
}

#[cfg(test)]
mod tests {
    use tivisor::ownership::{
        Cause, Contents, GenerationNumber, Generations, HostId, Owner, Record, RestoredFrom,
        StoreId, Unverified, Usage, VariableStore, decide,
    };
    use tivisor::saved::SavedId;

    use super::*;

    const EVERYTHING: Claim = Claim::RolledBack(Rollback::ALL);
    const OWNER: u64 = 5;

    fn generation(store: u8, owner: u64, sequence: u64) -> Generation {
        Generation {
            store: StoreId::from_bytes([store; 16]),
            number: GenerationNumber { owner, sequence },
            hash: vec![sequence as u8; 2],
        }
    }

    /// A start that is refused. It is usually that of a VM that was stopped with the generation 5-16.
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

        /// It keeps no UEFI variables, like all VMs of today.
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
            let refusal = self.refusal();
            describe(&OwnershipError::Refused(refusal), &self.request)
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
            Case::without_variables("without variables, nothing to discard", DiscardsSaved),
            Case::without_variables("without variables, another host", Continues)
                .record(|contents| contents.owner.host = HostId::new(b"other").unwrap()),
        ]
    }

    fn all() -> Vec<(Case, String)> {
        let ids = [SavedId::random().unwrap(), SavedId::random().unwrap()];
        let with_text = |case: Case| {
            let text = case.text().replace(&ids[0].to_string(), "SAVED-ID");
            (case, text)
        };
        cases(ids[0], ids[1]).into_iter().map(with_text).collect()
    }

    /// Whoever follows a wrong hint loses the file systems or the keys of the guest. After a change,
    /// read all of `hints.txt` again.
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

    /// The text names each step, and nothing else that looks like one.
    #[test]
    fn each_hint_has_all_steps() {
        for (case, text) in all() {
            let name = case.name;
            let Some((_, hint)) = text.split_once("\nhint: ") else {
                panic!("{name} has no hint");
            };
            let steps = case.refusal().steps(&case.request);
            let words = |step: &Step| match step {
                Step::Claim(Claim::RolledBack(_)) => "--ownership-claim rolled-back",
                Step::Claim(Claim::DiscardsSaved) => "--ownership-claim discards-saved",
                Step::Claim(_) => "--ownership-claim continues",
                Step::Restore(_) => "use tivisor restore with the directory of",
                Step::Choose(_) => "tivisor ownership set-variables",
                Step::RestoreIntoNewStore => "create a new",
                Step::CreateStore => "tivisor-variables create --recorded",
                Step::CreateFrom => "tivisor-variables create --from",
            };
            for step in &steps {
                assert!(hint.contains(words(step)), "{name}: {step:?}");
            }
            for step in [Step::CreateStore, Step::CreateFrom] {
                assert_eq!(hint.contains(words(&step)), steps.contains(&step), "{name}");
            }
            let chooses = steps.iter().any(|step| matches!(step, Step::Choose(_)));
            // Whoever creates a store has to choose its variables too.
            let creates = steps.contains(&Step::CreateStore);
            let choice = "tivisor ownership set-variables";
            assert_eq!(hint.contains(choice), chooses || creates, "{name}");
            // These are always possible in the store that was refused.
            for step in steps {
                if let Step::Choose(to) = step {
                    assert!(text.contains(&to.to_string()), "{name}: {to}");
                }
            }
        }
    }

    /// The dangerous claim never comes without its conditions.
    #[test]
    fn a_rollback_is_for_one_start_only() {
        for (case, text) in all() {
            let name = case.name;
            assert_eq!(
                text.contains(CHOSEN),
                text.contains("set-variables"),
                "{name}"
            );
            if case.request.variables.is_none() {
                // All commands that do not exist yet. Nobody may see them.
                for word in ["tivisor-variables", "set-variables", "--discard"] {
                    assert!(!text.contains(word), "{name}: {word}");
                }
                continue;
            }
            let claims = text.contains("--ownership-claim rolled-back");
            assert_eq!(text.contains(ONCE), claims, "{name}");
            if case.request.restored.is_some() && claims {
                assert!(
                    text.contains(RESTORE_BACK) || text.contains(SET_BACK),
                    "{name}"
                );
            }
        }
    }

    /// Whoever starts the VM before a restore loses its memory, and the disks do not fit to the saved
    /// data any more. Whoever is not told that the VM may have run elsewhere uses the wrong disks. This
    /// checks all refusals that a VM with variables can get, not only those of `hints.txt`.
    #[test]
    fn no_hint_is_dangerous() {
        let ids = [SavedId::random().unwrap(), SavedId::random().unwrap()];
        let g = |owner, sequence| generation(0xab, owner, sequence);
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
            Some(elsewhere.clone()),
        ];
        let unused = [vec![], vec![g(OWNER, 20)], vec![g(6, 2)]];
        let claims = [
            Claim::Continues,
            Claim::Unknown,
            Claim::DiscardsSaved,
            EVERYTHING,
            Claim::RolledBack(Rollback::new(true, false, false).unwrap()),
        ];
        let states = [
            (Usage::InUse, None, false),
            (Usage::InUse, None, true),
            (Usage::Stopped, None, false),
            (Usage::Stopped, None, true),
            (Usage::Stopped, Some(ids[0]), false),
        ];
        let restores = [
            None,
            Some((ids[0], None)),
            Some((ids[0], Some(g(OWNER, 16)))),
            Some((ids[0], Some(g(OWNER, 18)))),
            Some((ids[1], Some(elsewhere))),
        ];
        // It can begin a sentence.
        let (_, old_record) = OLD_RECORD.split_at(1);
        let (mut restored, mut warned) = (0, 0);
        let mut check = |case: Case| {
            let record = Record::new(case.record.clone()).unwrap();
            if case.later.is_none() && decide(Some(&record), &case.request).is_ok() {
                return;
            }
            let refusal = case.refusal();
            let text = case.text();
            let hint = text.split_once("\nhint: ").map_or("", |(_, hint)| hint);
            if case.request.restored.is_some() {
                // All other places that have the word.
                let harmless = [
                    NEW_NUMBERS,
                    old_record,
                    ONCE,
                    "its disks have changed too, so do not start it here",
                    "a copy from before its first start",
                    "Then restore the VM again, and do not start it in between",
                    "discards-saved is only for tivisor run",
                ];
                let mut rest = hint.to_string();
                for harmless in harmless {
                    rest = rest.replace(harmless, "");
                }
                assert!(!rest.contains("start"), "{text}");
                assert!(!rest.contains("tivisor run"), "{text}");
                restored += 1;
            }
            // Otherwise somebody could start the VM after the choice, or not know about the claim.
            if hint.contains(CHOOSE) {
                let (_, after) = hint.split_once(CHOOSE).unwrap();
                assert!(after.contains(&then(&case.request)), "{text}");
            }
            let unclear = match &refusal {
                Refusal::NoVariables(unclear) | Refusal::ChooseVariables(unclear) => unclear,
                Refusal::Problems(_, Some(unclear)) => unclear,
                _ => return,
            };
            let is_newer = |shown: &Option<Generation>| {
                let shown = shown.as_ref().map(|shown| shown.number);
                let recorded = unclear.recorded.as_ref().map(|recorded| recorded.number);
                recorded.is_some() && shown > recorded
            };
            let is_newer = is_newer(&unclear.found) || is_newer(&unclear.newest);
            assert_eq!(hint.contains(old_record), is_newer, "{text}");
            if is_newer {
                // The condition is before everything that somebody could do.
                let condition = "Only if it is certain that the VM has not run on another host, ";
                let (before, _) = hint.split_once(condition).expect(&text);
                for word in ["set-variables", "--ownership-claim", "create"] {
                    assert!(!before.contains(word), "{text}");
                }
                warned += 1;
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
                            for (usage, saved_state, is_chosen) in states {
                                if is_chosen && recorded.is_none() {
                                    continue;
                                }
                                for restore in &restores {
                                    let mut case = Case::new("any", claim, found.clone(), unused);
                                    case = case.record(|contents| {
                                        contents.generations.variables = recorded.clone();
                                        contents.usage = usage;
                                        contents.saved_state = saved_state;
                                        contents.variables_chosen = is_chosen;
                                    });
                                    if let Some(newest) = newest {
                                        case =
                                            case.store(|store| store.with_newest(newest.clone()));
                                    }
                                    if let Some((id, saved)) = restore {
                                        case = case.restores(*id, saved.clone());
                                    }
                                    check(case);
                                }
                            }
                        }
                    }
                }
            }
        }
        for later in [
            Refusal::VariablesNotPrepared,
            Refusal::WrongVariables(g(OWNER, 1)),
        ] {
            let case = Case::new("later", EVERYTHING, Some(g(OWNER, 16)), &[]);
            check(case.restores(ids[0], Some(g(OWNER, 16))).later(later));
        }
        assert!(restored > 10_000 && warned > 1_000, "{restored} {warned}");
    }

    /// [`Opened::prepare`](super::super::Opened::prepare) never tells a store, whatever is in the
    /// record.
    #[test]
    fn no_vm_of_today_gets_a_hint_about_uefi_variables() {
        let id = SavedId::random().unwrap();
        let generations = [
            None,
            Some(generation(1, OWNER, 1)),
            Some(generation(1, 4, 1)),
        ];
        let mut refused = 0;
        for variables in &generations {
            for tpm in &generations {
                for is_chosen in [false, true] {
                    for (usage, saved_state) in [
                        (Usage::InUse, None),
                        (Usage::Stopped, None),
                        (Usage::Stopped, Some(id)),
                    ] {
                        for claim in [Claim::Continues, Claim::Unknown, EVERYTHING] {
                            for is_restore in [false, true] {
                                if is_chosen && (variables.is_none() || saved_state.is_some()) {
                                    continue;
                                }
                                let mut case = Case::without_variables("today", claim);
                                case = case.record(|contents| {
                                    contents.generations = Generations {
                                        variables: variables.clone(),
                                        tpm: tpm.clone(),
                                    };
                                    contents.variables_chosen = is_chosen;
                                    contents.usage = usage;
                                    contents.saved_state = saved_state;
                                });
                                if is_restore {
                                    case = case.restores(id, None);
                                }
                                let record = Record::new(case.record.clone()).unwrap();
                                if decide(Some(&record), &case.request).is_ok() {
                                    continue;
                                }
                                let text = case.text();
                                for word in ["tivisor-variables", "set-variables", "discard"] {
                                    assert!(!text.contains(word), "{text}");
                                }
                                refused += 1;
                            }
                        }
                    }
                }
            }
        }
        assert!(refused > 100, "{refused}");
    }
}
