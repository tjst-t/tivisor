//! What a VM that keeps its UEFI variables adds to the record (6 in
//! `docs/spec/03-firmware-boot/06-variable-service.md`).
//!
//! The store of the variables belongs to another process, which finds the generation that a start
//! would use. That process needs the record for this, so a start goes through these steps:
//!
//! 1. [`read`](super::read) reads the record, and [`Current::record`](super::Current::record) shows it.
//! 2. The other process gets the record, and tells [`StartRequest::found`](super::StartRequest::found)
//!    and a [`VariableStore`].
//! 3. [`Current::prepare`](super::Current::prepare) decides, with the record from the first step.
//! 4. The other process writes a new generation if [`Start::variables`](super::Start::variables) is
//!    [`VariablesAtStart::New`], and [`Prepared::set_variables`](super::Prepared::set_variables) gets
//!    its answer.
//! 5. [`Prepared::begin`](super::Prepared::begin) writes the record, if nobody has changed it since the
//!    first step.

use super::start::{check_lock, replace};
use super::{
    Contents, Generation, HostId, Refusal, Revision, StartRequest, StoreId, UnclearVariables, Usage,
};
use super::{OwnershipError, Record, RecordStore, RunLock, StoreKind};

/// What is known about the store of the UEFI variables, besides the generation that a start would
/// use.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct VariableStore {
    prepared: Vec<Generation>,
    newest: Option<Generation>,
    is_new: bool,
    saved: Option<Generation>,
}

impl VariableStore {
    /// The most generations in [`Self::new`]. Usually there is one at most, and whoever has taken the
    /// other process over cannot fill the memory and the messages.
    pub const MAX_PREPARED: usize = 16;

    /// `prepared` are the generations that are being prepared, are newer than each valid one, and are
    /// not the one of the record. `None` if there are more than [`Self::MAX_PREPARED`].
    pub fn new(prepared: Vec<Generation>) -> Option<Self> {
        (prepared.len() <= Self::MAX_PREPARED).then_some(Self {
            prepared,
            ..Self::default()
        })
    }

    /// A store without any file, for the variables of saved data. Whoever restores the VM wants that.
    pub fn empty() -> Self {
        Self {
            is_new: true,
            ..Self::default()
        }
    }

    /// The newest valid generation, whoever has written it. If [`StartRequest::found`] has none, it is
    /// what somebody may want to choose, for example after the store was set back to a copy from before
    /// the VM got another owner. It changes nothing in what is allowed.
    pub fn with_newest(mut self, newest: Generation) -> Self {
        self.newest = Some(newest);
        self
    }

    /// The generation in the saved data with which the VM continues. A restore needs it.
    pub fn with_saved(mut self, saved: Generation) -> Self {
        self.saved = Some(saved);
        self
    }

    /// See [`Self::new`].
    pub fn prepared(&self) -> &[Generation] {
        &self.prepared
    }

    /// See [`Self::with_newest`].
    pub fn newest(&self) -> Option<&Generation> {
        self.newest.as_ref()
    }

    /// See [`Self::with_saved`].
    pub fn saved(&self) -> Option<&Generation> {
        self.saved.as_ref()
    }

    /// Whether it is empty, and gets the variables of the saved data.
    pub(super) fn is_new(&self) -> bool {
        self.is_new
    }
}

/// Which UEFI variables a VM starts with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VariablesAtStart {
    /// It does not keep any.
    NotKept,
    /// The generation that was found.
    AsFound,
    /// A new generation, with the content of the one that was found or of the saved data. The one that
    /// was found must not be used itself: it may not survive a loss of power, or could get the same
    /// number as another one. This also applies to the ones that somebody has chosen.
    New,
}

/// What it means that a VM gets the UEFI variables of its saved data instead of those of the store. The
/// user has said that the store was set back, but not to what.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReplacedVariables {
    /// The variables can have changed after the save, for example the keys and the revocation list. Such
    /// changes are lost, and somebody has to make them again. `false` only if the store and the record
    /// show nothing after the save. If the VM was not stopped, that does not prove much: a store that
    /// was set back since then looks the same.
    pub loses_changes: bool,
    /// The saved data had another store than the record. That is correct if the store was created again
    /// since then. Otherwise, the saved data are those of another VM.
    pub is_from_other_store: bool,
}

/// Whether the VM gets the variables of its saved data, whatever the store has.
fn replaces(request: &StartRequest, claims_rollback: bool) -> bool {
    request.restored.is_some() && claims_rollback
}

/// Applies the rules that only exist for the variables. `mismatch` tells whether they are not those of
/// the record. Returns whether the claim accepts that.
pub(super) fn check(
    record: &Contents,
    request: &StartRequest,
    store: &VariableStore,
    claims_rollback: bool,
    mismatch: bool,
) -> Result<bool, Refusal> {
    let replaces = replaces(request, claims_rollback);
    let is_choice_open = record.variables_chosen && !replaces;
    // No claim helps with these saved data, whatever the store has.
    if request.restored.is_some() && store.saved.is_none() {
        return Err(Refusal::OtherVariables {
            saved: None,
            found: request.found.variables.clone(),
        });
    }
    let Some(found) = &request.found.variables else {
        // A start without variables would have no keys, and nobody can accept that by the way (S-S4).
        return match request.restored {
            Some(_) if replaces && store.is_new => Ok(true),
            None if claims_rollback && !store.prepared.is_empty() => {
                Err(choose(record, request, store))
            }
            _ if is_choice_open => Err(choose(record, request, store)),
            _ => Err(Refusal::NoVariables(Box::new(unclear(
                record, request, store,
            )))),
        };
    };
    if request.restored.is_some() && !replaces && store.saved.as_ref() != Some(found) {
        return Err(Refusal::OtherVariables {
            saved: store.saved.clone(),
            found: Some(found.clone()),
        });
    }
    // Without variables in the record, nobody knows whether this is the store of the VM.
    let Some(recorded) = &record.generations.variables else {
        return Err(choose(record, request, store));
    };
    if is_choice_open && recorded != found {
        return Err(choose(record, request, store));
    }
    if !mismatch || !claims_rollback {
        return Ok(false);
    }
    // Nothing of the store is used. The new generation comes after those of the record and the store.
    if replaces {
        return Ok(true);
    }
    if !is_earlier(recorded, found, record.owner.number) || has_unused(request, store) {
        return Err(choose(record, request, store));
    }
    Ok(true)
}

/// Whether the variables that were found can simply be older ones of the record. If not, only a person
/// can know what has happened.
pub(super) fn is_earlier(recorded: &Generation, found: &Generation, owner: u64) -> bool {
    found.number <= recorded.number && found.number.owner == owner
}

/// See [`ReplacedVariables`], for a start that is allowed.
pub(super) fn replaced(
    record: &Contents,
    request: &StartRequest,
    claims_rollback: bool,
) -> Option<ReplacedVariables> {
    let store = request.variables.as_ref()?;
    let saved = store.saved.as_ref()?;
    if !replaces(request, claims_rollback) {
        return None;
    }
    let recorded = record.generations.variables.as_ref();
    // Only for a record of the same store: any other one than that of `found` is refused before this.
    let is_not_later =
        |generation: &Generation| generation == saved || generation.number < saved.number;
    let is_unchanged = match &request.found.variables {
        Some(found) => found == saved && recorded.is_none_or(is_not_later),
        // Only the record can tell, and only if the VM was stopped.
        None => recorded == Some(saved) && record.usage == Usage::Stopped,
    };
    Some(ReplacedVariables {
        loses_changes: record.variables_chosen || !store.prepared.is_empty() || !is_unchanged,
        is_from_other_store: recorded.is_some_and(|recorded| recorded.store != saved.store),
    })
}

/// Whether a start would silently drop variables that somebody has changed while the VM was stopped.
/// A restore drops them too, but it replaces all variables in any case.
pub(super) fn has_unused(request: &StartRequest, store: &VariableStore) -> bool {
    request.restored.is_none() && !store.prepared.is_empty()
}

pub(super) fn choose(record: &Contents, request: &StartRequest, store: &VariableStore) -> Refusal {
    Refusal::ChooseVariables(Box::new(unclear(record, request, store)))
}

/// Everything that whoever has to choose needs to see.
pub(super) fn unclear(
    record: &Contents,
    request: &StartRequest,
    store: &VariableStore,
) -> UnclearVariables {
    let found = &request.found.variables;
    UnclearVariables {
        is_chosen: record.variables_chosen,
        recorded: record.generations.variables.clone(),
        found: found.clone(),
        newest: store.newest.clone().filter(|_| found.is_none()),
        prepared: store.prepared.clone(),
        owner: record.owner.number,
    }
}

/// Which variables a start that is allowed uses.
pub(super) fn at_start(
    record: &Contents,
    request: &StartRequest,
    claims_rollback: bool,
) -> VariablesAtStart {
    if request.variables.is_none() {
        return VariablesAtStart::NotKept;
    }
    let found = &request.found.variables;
    let is_of_owner = |found: &Generation| found.number.owner == record.owner.number;
    let is_kept = found.as_ref().is_some_and(is_of_owner)
        && *found == record.generations.variables
        // Whoever has prepared it may not have been able to make it survive a loss of power.
        && !record.variables_chosen
        && !replaces(request, claims_rollback);
    match is_kept {
        true => VariablesAtStart::AsFound,
        false => VariablesAtStart::New,
    }
}

/// Whether the VM may use `prepared`, which the other process has told after it was asked for `at_start`.
/// See [`Prepared::set_variables`](super::Prepared::set_variables). `saved_store` is the one of the saved
/// data with which the VM continues.
pub(super) fn is_right(
    at_start: VariablesAtStart,
    found: Option<&Generation>,
    recorded: Option<&Generation>,
    saved_store: Option<StoreId>,
    owner: u64,
    prepared: &Generation,
) -> bool {
    match at_start {
        VariablesAtStart::NotKept => false,
        VariablesAtStart::AsFound => found == Some(prepared),
        VariablesAtStart::New => {
            let mut earlier = found.into_iter().chain(recorded);
            let is_in_store = match found {
                Some(found) => prepared.store == found.store,
                // With the same identifier, copies of the old store would look like this one.
                None => {
                    recorded.is_none_or(|recorded| prepared.store != recorded.store)
                        && saved_store != Some(prepared.store)
                }
            };
            is_in_store
                && prepared.number.owner == owner
                && earlier.all(|earlier| earlier.number < prepared.number)
        }
    }
}

/// Which variables the next start of a VM uses.
#[derive(Debug, Clone)]
pub struct VariablesChoice {
    /// This host.
    pub host: HostId,
    /// The record that somebody has looked at. If it is another one by now, the VM may have run.
    pub revision: Revision,
    /// The generation. It can be in another store than that of the record. The record does not know
    /// whether the store has it.
    pub to: Generation,
    /// Gives up the saved data with the last state of the VM, if there are any. They do not fit to
    /// other variables.
    pub discards_saved: bool,
}

/// Writes which UEFI variables the next start uses, after somebody has changed them while the VM was
/// stopped, or has set their store back or created it again. The rest of the record stays the same.
///
/// The next start uses exactly these. If they are not what the store has by then, it is refused, whatever
/// is claimed. Only a restore that replaces all variables does not need them.
///
/// The lock shows that the VM does not run on this host. It is free again after this.
pub fn choose_variables(
    store: &dyn RecordStore,
    lock: RunLock,
    choice: &VariablesChoice,
) -> Result<Record, OwnershipError> {
    check_lock(store, &lock)?;
    let refused = |refusal| Err(OwnershipError::Refused(refusal));
    let Some(old) = store.read()? else {
        return refused(Refusal::NoRecord);
    };
    let mut contents = old.contents().clone();
    // The lock says nothing about a VM on another host.
    if contents.owner.host != choice.host {
        return refused(Refusal::NotOwner(contents.owner));
    }
    if old.revision() != choice.revision {
        return Err(OwnershipError::Conflict);
    }
    if choice.to.number.owner > contents.owner.number {
        return refused(Refusal::ForeignGeneration {
            kind: StoreKind::Variables,
            generation: choice.to.clone(),
            owner: contents.owner.number,
        });
    }
    if let Some(id) = contents.saved_state
        && !choice.discards_saved
    {
        return refused(Refusal::HasSavedState(id));
    }
    contents.saved_state = None;
    contents.generations.variables = Some(choice.to.clone());
    contents.variables_chosen = true;
    let new = Record::new(contents)?;
    replace(store, Some(choice.revision), &new)?;
    drop(lock);
    Ok(new)
}
