//! What somebody can do after a start was refused (4.6 in
//! `docs/spec/03-firmware-boot/04-ownership-record.md`).

use super::variables::is_earlier;
use super::{
    Cause, Claim, Generation, OtherStore, Refusal, Rollback, StartRequest, StoreKind,
    UnclearVariables,
};
use crate::saved::SavedId;

/// One thing that leads on after a [`Refusal`], if it is the right one.
///
/// **A person has to find out whether it is.** Neither the record nor the stores can tell from which
/// moment the disks are, or whether the VM runs on another host. No program may do one of these by
/// itself, or try one after the other: the wrong one destroys the file systems of the guest, or gives
/// up its keys. They are here so that each refusal has a hint, and so that the tests can follow them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// Start or restore the VM in the same way with this claim, if it is true.
    Claim(Claim),
    /// Continue the VM from these saved data.
    Restore(SavedId),
    /// Write into the record that the next start uses these UEFI variables
    /// ([`choose_variables`](super::choose_variables)), and start or restore the VM again.
    Choose(Generation),
    /// Restore the VM into a new store for the UEFI variables, if there are saved data and the disks fit
    /// to them.
    RestoreIntoNewStore,
    /// The store is lost, and so are the keys. Create a new one, and choose its variables.
    CreateStore,
    /// The number of the owner in the record is too small for the store. Copy it to a new store, and
    /// create a new record.
    CreateFrom,
}

const ROLLED_BACK: Step = Step::Claim(Claim::RolledBack(Rollback::ALL));

impl Refusal {
    /// What can lead on, for the start that was refused. After one of these, there can be another
    /// refusal with its own steps.
    ///
    /// It is empty if only something else helps, for example another path, or if the program that calls
    /// this has made a mistake.
    pub fn steps(&self, request: &StartRequest) -> Vec<Step> {
        // There is no record yet in which somebody could choose anything.
        if matches!(request.cause, Cause::Create { .. }) {
            return Vec::new();
        }
        let is_restore = request.restored.is_some();
        match self {
            Self::NotOwner(_)
            | Self::NoRecord
            | Self::Exists
            | Self::NotPrepared
            | Self::VariablesNotPrepared
            | Self::WrongVariables(_)
            | Self::RolledBackAtEnd => Vec::new(),
            Self::HasSavedState(id) => {
                let gives_up = match request.variables {
                    Some(_) => Step::Claim(Claim::DiscardsSaved),
                    None => ROLLED_BACK,
                };
                vec![Step::Restore(*id), gives_up]
            }
            Self::NotLastState { last, .. } => {
                let last = last.map(Step::Restore);
                last.into_iter().chain([ROLLED_BACK]).collect()
            }
            Self::UnknownDisks | Self::CannotDiscard => {
                vec![Step::Claim(Claim::Continues), ROLLED_BACK]
            }
            Self::OtherStore(other) => {
                let OtherStore {
                    kind,
                    found,
                    prepared,
                    owner,
                    ..
                } = &**other;
                match kind {
                    StoreKind::Variables => {
                        let mut steps = choose([found].into_iter().chain(prepared), *owner);
                        steps.push(Step::RestoreIntoNewStore);
                        steps
                    }
                    StoreKind::Tpm => Vec::new(),
                }
            }
            Self::ForeignGeneration {
                kind,
                generation,
                owner,
            } => match kind {
                StoreKind::Variables => choose([generation].into_iter(), *owner),
                StoreKind::Tpm => Vec::new(),
            },
            // Somebody can also have chosen variables and lost the store then.
            Self::ChooseVariables(unclear) if !unclear.choices().is_empty() => unclear.choices(),
            Self::NoVariables(unclear) | Self::ChooseVariables(unclear) => {
                let is_new = request
                    .variables
                    .as_ref()
                    .is_some_and(|store| store.is_new());
                let mut steps = unclear.choices();
                match (is_restore, is_new) {
                    (true, true) => steps.push(ROLLED_BACK),
                    (true, false) => steps.push(Step::RestoreIntoNewStore),
                    (false, _) if steps.is_empty() => {
                        steps.extend([Step::RestoreIntoNewStore, Step::CreateStore]);
                    }
                    (false, _) => {}
                }
                steps
            }
            Self::OtherVariables { saved: None, .. } => Vec::new(),
            Self::OtherVariables { .. } => vec![ROLLED_BACK],
            Self::Problems(_, Some(_)) if is_restore => vec![ROLLED_BACK],
            Self::Problems(_, Some(unclear)) => {
                let mut steps = unclear.choices();
                if unclear.is_only_earlier() {
                    steps.insert(0, ROLLED_BACK);
                }
                steps
            }
            Self::Problems(report, None) if report.problems.incomplete_rollback => {
                vec![ROLLED_BACK]
            }
            Self::Problems(_, None) => Vec::new(),
        }
    }
}

impl UnclearVariables {
    /// Whether the store has newer variables than the record. Then the record can be an older copy, or
    /// a former owner has gone on after it had lost the VM: the VM can have run on another host, and its
    /// disks can have changed there. Whoever chooses something has to know that first.
    pub fn has_newer(&self) -> bool {
        let shown = self.found.iter().chain(&self.newest);
        let mut numbers = shown.map(|generation| generation.number);
        self.recorded
            .as_ref()
            .is_some_and(|recorded| numbers.any(|number| number > recorded.number))
    }

    /// The steps for all of them.
    fn choices(&self) -> Vec<Step> {
        let shown = self.found.iter().chain(&self.newest);
        choose(shown.chain(&self.prepared), self.owner)
    }

    /// Whether the store can simply have been set back to an earlier moment, and nothing gets lost that
    /// somebody has changed while the VM was stopped.
    fn is_only_earlier(&self) -> bool {
        let earlier = match (&self.recorded, &self.found) {
            (Some(recorded), Some(found)) => is_earlier(recorded, found, self.owner),
            _ => false,
        };
        earlier && self.prepared.is_empty()
    }
}

fn choose<'a>(shown: impl Iterator<Item = &'a Generation>, owner: u64) -> Vec<Step> {
    let mut steps = Vec::new();
    for generation in shown {
        let step = match generation.number.owner <= owner {
            true => Step::Choose(generation.clone()),
            false => Step::CreateFrom,
        };
        if !steps.contains(&step) {
            steps.push(step);
        }
    }
    steps
}
