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

#[cfg(not(miri))]
use super::start::{check_lock, replace};
use super::{Contents, Generation, GenerationNumber, HostId, Refusal, Revision, StartRequest};
#[cfg(not(miri))]
use super::{OwnershipError, Record, RecordStore, RunLock};

/// What is known about the store of the UEFI variables, besides the generation that a start would
/// use.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct VariableStore {
    prepared: Vec<Generation>,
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
            is_new: false,
            saved: None,
        })
    }

    /// A store without any file, for the variables of saved data. Whoever restores the VM wants that.
    pub fn empty() -> Self {
        Self {
            is_new: true,
            ..Self::default()
        }
    }

    /// The generation in the saved data with which the VM continues. A restore needs it.
    pub fn with_saved(mut self, saved: Generation) -> Self {
        self.saved = Some(saved);
        self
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
    /// number as another one.
    New,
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
    let Some(found) = &request.found.variables else {
        // A start without variables would have no keys, and nobody can accept that by the way (S-S4).
        return match request.restored {
            Some(_) if claims_rollback && store.is_new && store.saved.is_some() => Ok(true),
            None if claims_rollback && !store.prepared.is_empty() => {
                Err(choose(record, request, store))
            }
            _ => Err(Refusal::NoVariables),
        };
    };
    if request.restored.is_some() {
        let fits = match &store.saved {
            Some(saved) => claims_rollback || saved == found,
            None => false,
        };
        if !fits {
            return Err(Refusal::OtherVariables);
        }
    }
    if !mismatch || !claims_rollback {
        return Ok(false);
    }
    let recorded = record.generations.variables.as_ref();
    let is_earlier = recorded.is_some_and(|recorded| found.number <= recorded.number)
        && found.number.owner == record.owner.number;
    if !is_earlier || has_unused(request, store) {
        return Err(choose(record, request, store));
    }
    Ok(true)
}

/// Whether a start would silently drop variables that somebody has changed while the VM was stopped.
/// A restore drops them too, but it replaces all variables in any case.
pub(super) fn has_unused(request: &StartRequest, store: &VariableStore) -> bool {
    request.restored.is_none() && !store.prepared.is_empty()
}

pub(super) fn choose(record: &Contents, request: &StartRequest, store: &VariableStore) -> Refusal {
    Refusal::ChooseVariables {
        recorded: record.generations.variables.clone(),
        found: request.found.variables.clone(),
        prepared: store.prepared.clone(),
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
        && !(claims_rollback && request.restored.is_some());
    match is_kept {
        true => VariablesAtStart::AsFound,
        false => VariablesAtStart::New,
    }
}

/// Which variables the next start of a VM uses.
#[derive(Debug, Clone)]
pub struct VariablesChoice {
    /// This host.
    pub host: HostId,
    /// The record that somebody has looked at. If it is another one by now, the VM may have run.
    pub revision: Revision,
    /// The generation. The record does not know whether the store has it.
    pub to: Generation,
    /// Gives up the saved data with the last state of the VM, if there are any. They do not fit to
    /// other variables.
    pub discards_saved: bool,
}

/// Writes which UEFI variables the next start uses, after somebody has changed them while the VM was
/// stopped, or has set their store back. The rest of the record stays the same.
///
/// The lock shows that the VM does not run on this host. It is free again after this.
#[cfg(not(miri))]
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
    let GenerationNumber { owner, .. } = choice.to.number;
    if owner > contents.owner.number {
        return refused(Refusal::ForeignGeneration(choice.to.number));
    }
    if let Some(id) = contents.saved_state
        && !choice.discards_saved
    {
        return refused(Refusal::HasSavedState(id));
    }
    contents.saved_state = None;
    contents.generations.variables = Some(choice.to.clone());
    let new = Record::new(contents)?;
    replace(store, Some(choice.revision), &new)?;
    drop(lock);
    Ok(new)
}
