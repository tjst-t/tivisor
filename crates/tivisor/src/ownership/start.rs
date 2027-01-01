//! When a VM may start, and what the record says before and after it runs (S-R4, S-A7).

use std::cmp::Ordering;
use std::fmt;
use std::io;

use super::RunLock;
use super::variables;
use super::{
    Contents, Generation, Generations, HostId, Owner, Record, RecordStore, ReplaceError,
    ReplacedVariables, Revision, Rollback, StoreError, StoreId, Usage, VariableStore,
    VariablesAtStart,
};
use crate::saved::SavedId;

/// What somebody wants to start, and what is known about it.
#[derive(Debug, Clone)]
pub struct StartRequest {
    /// This host.
    pub host: HostId,
    /// The number under which this host owns the VM, as whoever starts it remembers it. `None` if
    /// nobody does. Then only the host is compared.
    pub number: Option<u64>,
    /// Why it starts.
    pub cause: Cause,
    /// The VM continues from saved data. `None` if it starts like a computer that is switched on.
    pub restored: Option<RestoredFrom>,
    /// The newest complete generation in each store, among those of the owner in the record and
    /// the one that the record names (S-R4). Generations that are being prepared or were
    /// discarded do not count.
    pub found: Generations,
    /// `None` if the VM does not keep its UEFI variables.
    pub variables: Option<VariableStore>,
    /// What to do after the VM ended without being stopped.
    pub unverified: Unverified,
    /// Random, and never used before. It becomes the VM Generation ID if that has to change.
    pub new_generation_id: [u8; 16],
}

/// The saved data with which a VM continues.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RestoredFrom {
    /// Those of the data.
    pub id: SavedId,
    /// The VM Generation ID stays the same if nothing was set back. Only for a VM that moves, or that
    /// continues exactly once (S-A7).
    pub keeps_generation_id: bool,
}

/// Why a VM starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cause {
    /// The VM is new. Whoever says so has made sure that it never existed.
    Create {
        /// What was prepared for it. Anything else in the stores belongs to an earlier VM.
        prepared: Generations,
    },
    /// The host starts the VM by itself, for example after a loss of power. Nobody can say
    /// whether something was set back, and nobody can accept a problem.
    Automatic,
    /// Somebody wants the VM to start.
    Requested {
        /// What they know about its state.
        claim: Claim,
        /// Somebody with the permission to do so accepts the problems of a
        /// [`Refusal::Problems`]. This is what they saw. If something is different by now, the VM
        /// does not start.
        accepted: Option<Report>,
    },
}

/// Whether the VM continues where it ended. The disks have no generation, so TiVisor cannot find
/// out by itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Claim {
    /// It continues.
    Continues,
    /// Something was set back to an earlier state.
    RolledBack(Rollback),
    /// Nobody knows.
    Unknown,
    /// It starts from its disks, whatever moment they are from. If the record has saved data, they are
    /// given up. The variables have to be the last ones, and this is only for a VM that keeps them. For
    /// the others, that is a rollback.
    DiscardsSaved,
}

/// What to do if the last generations are not known, because the VM was not stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Unverified {
    /// Start and tell the user.
    #[default]
    Start,
    /// Start only if somebody accepts it.
    Refuse,
}

/// What is wrong with the state of a VM.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Problems {
    /// The variables or the TPM are not those of the record: they were set back, damaged, or
    /// changed without the record.
    pub mismatch: bool,
    /// Only a part of the disks, the variables and the TPM was set back, so they do not fit
    /// together (S-P5).
    pub incomplete_rollback: bool,
    /// The VM was not stopped, so nobody can say whether the variables and the TPM are the last
    /// ones. Without a mismatch, they are at least not older than when it started.
    pub unverified: bool,
}

impl Problems {
    fn any(self) -> bool {
        self.mismatch || self.incomplete_rollback || self.unverified
    }
}

impl fmt::Display for Problems {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let all = [
            (
                self.mismatch,
                "the UEFI variables or the TPM do not match the ownership record",
            ),
            (
                self.incomplete_rollback,
                "the ownership record says that only a part of the disks, the UEFI variables and the TPM \
                 was rolled back",
            ),
            (
                self.unverified,
                "the ownership record says that the VM was not stopped properly, so its state cannot be \
                 verified",
            ),
        ];
        let mut separator = "";
        for (_, text) in all.iter().filter(|(exists, _)| *exists) {
            write!(f, "{separator}{text}")?;
            separator = "; ";
        }
        Ok(())
    }
}

/// Problems, and the state of the VM that has them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    /// What is wrong.
    pub problems: Problems,
    /// The record that was compared.
    pub revision: Revision,
    /// What was in the stores.
    pub found: Generations,
    /// What was claimed. Another claim can have other consequences, also with the same problems.
    pub claim: Claim,
}

/// The UEFI variables among which somebody has to choose.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnclearVariables {
    /// Somebody has already chosen those of the record.
    pub is_chosen: bool,
    /// Those of the record.
    pub recorded: Option<Generation>,
    /// Those that the VM would use. These and the next ones are what the other process says, and
    /// nobody has checked them.
    pub found: Option<Generation>,
    /// The newest complete ones, if there are none that the VM would use. For example, a former owner
    /// has written them.
    pub newest: Option<Generation>,
    /// Those that no VM has used.
    pub prepared: Vec<Generation>,
    /// The number of the owner in the record. Nobody can choose a generation with a larger one.
    pub owner: u64,
}

/// What a store keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreKind {
    /// The UEFI variables. Somebody can choose their generation.
    Variables,
    /// The state of the TPM.
    Tpm,
}

/// A store that is not the one of the record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OtherStore {
    /// What it keeps.
    pub kind: StoreKind,
    /// The generation of the record.
    pub recorded: Generation,
    /// The one that was found.
    pub found: Generation,
    /// The UEFI variables in this store that no VM has used. Whoever uses this store with others loses
    /// what somebody has changed in them.
    pub prepared: Vec<Generation>,
    /// The number of the owner in the record.
    pub owner: u64,
}

/// How the UEFI variables that were found differ from those of the record.
impl fmt::Display for UnclearVariables {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let number = |generation: &Option<Generation>| generation.as_ref().map(|g| g.number);
        let how = match number(&self.found).cmp(&number(&self.recorded)) {
            Ordering::Less => "are older than those of the ownership record",
            Ordering::Equal => {
                "have the same number as those of the ownership record, but another content"
            }
            Ordering::Greater => "are newer than those of the ownership record",
        };
        write!(f, "the UEFI variables in the store {how}")
    }
}

impl fmt::Display for StoreKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Variables => "the UEFI variables",
            Self::Tpm => "the TPM",
        })
    }
}

/// Why a VM must not start, or why it must not be recorded as stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// Another host may run the VM, or this one under another number.
    NotOwner(Owner),
    /// There is no record. Either the VM is new, or the record was lost.
    NoRecord,
    /// The VM should be new, but it has a record.
    Exists,
    /// The VM should be new, but the stores do not have what was prepared for it.
    NotPrepared,
    /// The store is not the one of the record, but for example that of another VM. Its variables are
    /// only right if somebody chooses them ([`choose_variables`](super::choose_variables)).
    OtherStore(Box<OtherStore>),
    /// A generation belongs to neither the record nor its owner. It must never be used.
    ForeignGeneration {
        /// In which store it is.
        kind: StoreKind,
        /// The one that was found, or that somebody wanted to choose.
        generation: Generation,
        /// The number of the owner in the record.
        owner: u64,
    },
    /// The memory of the VM is in these saved data. To start without them loses it, so somebody has
    /// to claim that the disks do not continue ([`Claim::RolledBack`]).
    HasSavedState(SavedId),
    /// The VM should continue from saved data that do not have its last state. The disks only fit if
    /// somebody sets them back too, and then claims that ([`Claim::RolledBack`]).
    NotLastState {
        /// The data that have it. `None` if the VM ran after every save, or may have.
        last: Option<SavedId>,
        /// Whether the VM was stopped.
        usage: Usage,
    },
    /// The VM should continue from saved data, and nobody knows whether its disks fit.
    UnknownDisks,
    /// [`Claim::DiscardsSaved`] is not possible for this start.
    CannotDiscard,
    /// The store has no UEFI variables that the VM could use. It can have others that somebody can
    /// choose.
    NoVariables(Box<UnclearVariables>),
    /// The UEFI variables in the store are not those of the saved data, or these have none.
    OtherVariables {
        /// Those of the saved data.
        saved: Option<Generation>,
        /// Those of the store.
        found: Option<Generation>,
    },
    /// Only a person can know which UEFI variables are right. The store was set back, and some were
    /// prepared and never used, or the ones that were found do not simply come before those of the
    /// record. Or the record has none, or the store does not have the ones that somebody has chosen.
    /// They write their choice with [`choose_variables`](super::choose_variables).
    ChooseVariables(Box<UnclearVariables>),
    /// The VM keeps its UEFI variables, but nobody has told which ones it uses.
    VariablesNotPrepared,
    /// The VM must not use this generation of its UEFI variables.
    WrongVariables(Generation),
    /// Somebody has to accept these problems first. There are none if the ones that were accepted
    /// are gone.
    ///
    /// The variables are there if these are a part of the problem.
    Problems(Box<Report>, Option<Box<UnclearVariables>>),
    /// The generations at the end are older than those of the record, have another content, or
    /// are missing.
    RolledBackAtEnd,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotOwner(Owner { host, number }) => {
                write!(
                    f,
                    "the VM belongs to the host {host} with the number {number}"
                )
            }
            Self::NoRecord => write!(f, "the VM has no ownership record"),
            Self::Exists => write!(f, "the VM is not new: it has an ownership record"),
            Self::NotPrepared => write!(
                f,
                "the VM is not new: the UEFI variables or the TPM are not those that were \
                 prepared for it"
            ),
            Self::OtherStore(other) => {
                write!(f, "this is not the store of the VM for {}", other.kind)
            }
            Self::ForeignGeneration {
                kind, generation, ..
            } => write!(
                f,
                "the generation {generation} of {kind} does not belong to the ownership record: \
                 another owner has written it"
            ),
            Self::HasSavedState(id) => write!(
                f,
                "the ownership record says that the last state of the VM is in the saved data {id}, \
                 with what was in its memory"
            ),
            Self::NotLastState { last: Some(id), .. } => write!(
                f,
                "the ownership record says that the last state of the VM is in the saved data with \
                 the ID {id}. If the record is right, the disks fit to those"
            ),
            Self::NotLastState {
                usage: Usage::InUse,
                ..
            } => write!(
                f,
                "the ownership record says that the VM was not stopped properly after its last \
                 start, so it can have run after these data were saved"
            ),
            Self::NotLastState { .. } => write!(
                f,
                "the ownership record says that these saved data do not have the last state of the \
                 VM: it has run after they were saved, or they have been used already, or they are \
                 from another VM"
            ),
            Self::UnknownDisks => {
                write!(f, "it is not known whether the disks fit to the saved data")
            }
            Self::CannotDiscard => write!(
                f,
                "a saved VM can only be given up without a rollback if the VM keeps its UEFI variables \
                 and starts without saved data"
            ),
            Self::NoVariables(_) => write!(
                f,
                "the store has no UEFI variables that the VM could use, and without them, it would \
                 lose its keys"
            ),
            Self::OtherVariables { saved: None, .. } => write!(
                f,
                "the saved data have no UEFI variables, but the VM keeps its own"
            ),
            Self::OtherVariables { .. } => write!(
                f,
                "the UEFI variables in the store are not those of the saved data"
            ),
            Self::ChooseVariables(unclear) => f.write_str(match unclear.is_chosen {
                true => "the store does not have the UEFI variables that somebody has chosen",
                false => "it is not certain which UEFI variables are right",
            }),
            Self::VariablesNotPrepared => {
                write!(f, "the UEFI variables of the VM were not prepared")
            }
            Self::WrongVariables(prepared) => write!(
                f,
                "the generation {prepared} is not one that the VM may use for its UEFI variables"
            ),
            Self::Problems(report, Some(unclear)) => {
                let others = Problems {
                    mismatch: false,
                    ..report.problems
                };
                match others.any() {
                    true => write!(f, "{unclear}; {others}"),
                    false => unclear.fmt(f),
                }
            }
            Self::Problems(report, None) if report.problems.any() => report.problems.fmt(f),
            Self::Problems(..) => write!(f, "the accepted problems do not exist any more"),
            Self::RolledBackAtEnd => write!(
                f,
                "the UEFI variables or the TPM are older than the ownership record, or damaged, so \
                 the VM is not recorded as stopped"
            ),
        }
    }
}

/// A VM may start as soon as the record has these contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Start {
    /// What the record has to say before the first vCPU runs.
    pub contents: Contents,
    /// The VM Generation ID is new, so the guest has to be told.
    pub generation_id_changed: bool,
    /// What the user has to know, although the VM starts. A mismatch of UEFI variables that were set
    /// back also means that their revocation list can be old.
    pub problems: Problems,
    /// Which UEFI variables the VM needs. [`Self::contents`] has those that were found until
    /// [`Prepared::set_variables`](super::Prepared::set_variables).
    pub variables: VariablesAtStart,
    /// What the user has to know about the UEFI variables if the VM gets those of its saved data
    /// instead of those of the store.
    pub replaced: Option<ReplacedVariables>,
}

/// Applies the tables of S-R4 and S-A7. `record` is the one that is stored.
///
/// It cannot know whether the VM is running at this moment. [`begin`](super::begin) makes sure
/// that it does not run on this host.
pub fn decide(record: Option<&Record>, request: &StartRequest) -> Result<Start, Refusal> {
    let Some(stored) = record else {
        return create(request);
    };
    // Nobody can claim anything at an automatic start. It continues, unless the record says
    // something else.
    let (claim, accepted) = match &request.cause {
        Cause::Create { .. } => return Err(Refusal::Exists),
        Cause::Automatic => (Claim::Continues, None),
        Cause::Requested { claim, accepted } => (*claim, accepted.as_ref()),
    };
    let record = stored.contents();
    let owner = &record.owner;
    if request.host != owner.host || request.number.is_some_and(|n| n != owner.number) {
        return Err(Refusal::NotOwner(owner.clone()));
    }
    if claim == Claim::DiscardsSaved && (request.restored.is_some() || request.variables.is_none())
    {
        return Err(Refusal::CannotDiscard);
    }

    let found = &request.found;
    let recorded = &record.generations;
    let unused = request.variables.as_ref().map(VariableStore::prepared);
    let variables = compare(
        StoreKind::Variables,
        &recorded.variables,
        &found.variables,
        owner,
    );
    let compared = [
        variables.map_err(|refusal| refusal.with_unused(unused.unwrap_or_default()))?,
        compare(StoreKind::Tpm, &recorded.tpm, &found.tpm, owner)?,
    ];
    let [variables_mismatch, tpm_mismatch] = compared.map(|state| match record.usage {
        Usage::Stopped => state != Comparison::Same,
        Usage::InUse => state == Comparison::RolledBack,
    });
    let mismatch = variables_mismatch || tpm_mismatch;

    let claimed = match claim {
        Claim::RolledBack(rollback) => Some(rollback),
        Claim::Continues | Claim::Unknown | Claim::DiscardsSaved => None,
    };
    // The memory of a VM only fits to its disks from the same moment.
    if !claimed.is_some_and(Rollback::disk) {
        match (&request.restored, record.saved_state) {
            (None, None) => {}
            (None, Some(_)) if claim == Claim::DiscardsSaved => {}
            (None, Some(id)) => return Err(Refusal::HasSavedState(id)),
            (Some(_), _) if claim == Claim::Unknown => return Err(Refusal::UnknownDisks),
            (Some(restored), last) => {
                // After a rollback that was registered, the disks are not those of that moment.
                let is_set_back = record.rollback.is_some_and(Rollback::disk);
                if last != Some(restored.id) || is_set_back {
                    let usage = record.usage;
                    return Err(Refusal::NotLastState { last, usage });
                }
            }
        }
    }
    let claims_variables = claimed.is_some_and(Rollback::variables);
    let accepts_variables = match &request.variables {
        Some(store) => {
            variables::check(record, request, store, claims_variables, variables_mismatch)?
        }
        None => false,
    };
    let rollback = match (claimed, record.rollback) {
        (Some(a), Some(b)) => Some(a.and(b)),
        (a, b) => a.or(b),
    };
    let has_variables = request.variables.is_some()
        || record.generations.variables.is_some()
        || found.variables.is_some();
    let has_tpm = record.generations.tpm.is_some() || found.tpm.is_some();
    let incomplete_rollback = rollback.is_some_and(|rollback| {
        let states = [
            Some(rollback.disk()),
            has_variables.then_some(rollback.variables()),
            has_tpm.then_some(rollback.tpm()),
        ];
        states.contains(&Some(true)) && states.contains(&Some(false))
    });

    let problems = Problems {
        mismatch,
        incomplete_rollback,
        unverified: record.usage == Usage::InUse,
    };
    let must_accept = Problems {
        mismatch: (variables_mismatch && !accepts_variables) || tpm_mismatch,
        unverified: problems.unverified && request.unverified == Unverified::Refuse,
        ..problems
    };
    let report = Report {
        problems,
        revision: stored.revision(),
        found: found.clone(),
        claim,
    };
    // Whoever accepted something else has to look again, even if it is less than before.
    let agreed = match accepted {
        Some(accepted) => *accepted == report,
        None => !must_accept.any(),
    };
    if !agreed {
        let unclear = request.variables.as_ref();
        let unclear = unclear.filter(|_| variables_mismatch && !accepts_variables);
        let unclear = unclear.map(|store| variables::unclear(record, request, store).into());
        return Err(Refusal::Problems(Box::new(report), unclear));
    }
    // Whoever accepted the mismatch has not seen what would be lost.
    if let Some(store) = &request.variables
        && variables_mismatch
        && variables::has_unused(request, store)
    {
        return Err(variables::choose(record, request, store));
    }

    // Of the claim, the record and the comparison, the most dangerous one counts (S-A7).
    let is_copy = request.restored.is_some_and(|r| !r.keeps_generation_id);
    let generation_id_changed =
        claim != Claim::Continues || rollback.is_some() || mismatch || is_copy;
    Ok(Start {
        contents: Contents {
            owner: owner.clone(),
            generations: found.clone(),
            variables_chosen: false,
            usage: Usage::InUse,
            generation_id: if generation_id_changed {
                request.new_generation_id
            } else {
                record.generation_id
            },
            rollback: None,
            saved_state: None,
        },
        generation_id_changed,
        problems,
        variables: variables::at_start(record, request, claims_variables),
        replaced: variables::replaced(record, request, claims_variables),
    })
}

fn create(request: &StartRequest) -> Result<Start, Refusal> {
    let Cause::Create { prepared } = &request.cause else {
        return Err(Refusal::NoRecord);
    };
    if request.found != *prepared {
        return Err(Refusal::NotPrepared);
    }
    let owner = Owner {
        host: request.host.clone(),
        number: request.number.unwrap_or(1),
    };
    let contents = Contents {
        owner: owner.clone(),
        generations: request.found.clone(),
        variables_chosen: false,
        usage: Usage::InUse,
        generation_id: request.new_generation_id,
        rollback: None,
        saved_state: None,
    };
    let variables = match (&request.variables, &request.found.variables) {
        (None, _) => VariablesAtStart::NotKept,
        (Some(_), Some(_)) => VariablesAtStart::AsFound,
        (Some(store), None) => {
            let unclear = variables::unclear(&contents, request, store);
            return Err(Refusal::NoVariables(Box::new(unclear)));
        }
    };
    // Nothing can be older than what does not exist.
    let found = &request.found;
    compare(StoreKind::Variables, &None, &found.variables, &owner)?;
    compare(StoreKind::Tpm, &None, &found.tpm, &owner)?;
    Ok(Start {
        contents,
        generation_id_changed: true,
        problems: Problems::default(),
        variables,
        replaced: None,
    })
}

/// How a generation in a store relates to the one in the record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Comparison {
    Same,
    /// The owner wrote it after the record.
    Newer,
    /// It is older, has another content, or is missing.
    RolledBack,
}

impl Refusal {
    /// Only whoever starts the VM knows what else is in the store of the UEFI variables.
    fn with_unused(mut self, prepared: &[Generation]) -> Self {
        if let Self::OtherStore(other) = &mut self {
            other.prepared = prepared.to_vec();
        }
        self
    }
}

fn compare(
    kind: StoreKind,
    recorded: &Option<Generation>,
    found: &Option<Generation>,
    owner: &Owner,
) -> Result<Comparison, Refusal> {
    let Some(found) = found else {
        return Ok(match recorded {
            None => Comparison::Same,
            Some(_) => Comparison::RolledBack,
        });
    };
    // Without this, the store of another VM could look like a newer state of this one.
    if let Some(recorded) = recorded
        && recorded.store != found.store
    {
        return Err(Refusal::OtherStore(Box::new(OtherStore {
            kind,
            recorded: recorded.clone(),
            found: found.clone(),
            prepared: Vec::new(),
            owner: owner.number,
        })));
    }
    let order = recorded
        .as_ref()
        .map_or(Ordering::Greater, |r| found.number.cmp(&r.number));
    Ok(match order {
        Ordering::Less => Comparison::RolledBack,
        Ordering::Equal if recorded.as_ref() == Some(found) => Comparison::Same,
        Ordering::Equal => Comparison::RolledBack,
        Ordering::Greater if found.number.owner == owner.number => Comparison::Newer,
        // A former owner wrote it when it was not allowed to any more, or a later one did.
        Ordering::Greater => {
            return Err(Refusal::ForeignGeneration {
                kind,
                generation: found.clone(),
                owner: owner.number,
            });
        }
    })
}

/// Why the VM must not start, or why the record does not say what it should.
#[derive(Debug)]
pub enum OwnershipError {
    /// The rules forbid it.
    Refused(Refusal),
    /// The record cannot be read or written. It was not changed.
    Store(StoreError),
    /// The lock is that of another VM.
    WrongLock,
    /// Somebody else changed the record at the same time.
    Conflict,
    /// The record can be the old one or the new one. The VM must neither start nor continue
    /// elsewhere until it can be read.
    Unknown(io::Error),
}

impl fmt::Display for OwnershipError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(e) => e.fmt(f),
            Self::Store(e) => e.fmt(f),
            Self::WrongLock => write!(f, "the lock does not belong to the ownership record"),
            Self::Conflict => ReplaceError::Conflict.fmt(f),
            Self::Unknown(e) => write!(
                f,
                "it is not known whether the ownership record was changed: {e}"
            ),
        }
    }
}

impl std::error::Error for OwnershipError {}

impl OwnershipError {
    /// Whether the record does not exist any more, although this process has read it before.
    pub fn is_removed(&self) -> bool {
        match self {
            Self::Refused(Refusal::NoRecord) => true,
            Self::Store(StoreError::Io(e)) | Self::Unknown(e) => is_missing(e),
            Self::Store(StoreError::Record(_))
            | Self::Refused(_)
            | Self::WrongLock
            | Self::Conflict => false,
        }
    }
}

/// The error of a write that has expected another record. A store does not tell what is there instead.
fn removed_or(store: &dyn RecordStore, e: OwnershipError) -> OwnershipError {
    match e {
        OwnershipError::Conflict if is_gone(store) => OwnershipError::Refused(Refusal::NoRecord),
        e => e,
    }
}

/// Whether there is no record now.
fn is_gone(store: &dyn RecordStore) -> bool {
    match store.read() {
        Ok(record) => record.is_none(),
        Err(StoreError::Io(e)) => is_missing(&e),
        Err(StoreError::Record(_)) => false,
    }
}

/// Whether there is no such file. On NFS, one that was open before is then a stale handle.
fn is_missing(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::StaleNetworkFileHandle
    )
}

impl<E: Into<StoreError>> From<E> for OwnershipError {
    fn from(e: E) -> Self {
        Self::Store(e.into())
    }
}

/// How often something is tried again that depends on others.
const ATTEMPTS: usize = 100;

/// Replaces the record. If the result is not known, tries to find out.
pub(super) fn replace(
    store: &dyn RecordStore,
    expected: Option<Revision>,
    record: &Record,
) -> Result<(), OwnershipError> {
    let mut unknown = None;
    for _ in 0..3 {
        match (store.replace(expected, record), unknown.take()) {
            (Ok(()), _) => return Ok(()),
            // Even if the record was the new one for some time, it is not any more.
            (Err(ReplaceError::Conflict), _) => return Err(OwnershipError::Conflict),
            (Err(ReplaceError::Unknown(e)), _) => unknown = Some(e),
            // Then the earlier error does not matter any more, but somebody has used the record.
            (Err(ReplaceError::NotReplaced(StoreError::Io(e))), Some(_)) if is_missing(&e) => {
                return Err(OwnershipError::Unknown(e));
            }
            // This attempt did nothing, but an earlier one can have.
            (Err(ReplaceError::NotReplaced(_)), Some(e)) => unknown = Some(e),
            (Err(ReplaceError::NotReplaced(e)), None) => return Err(OwnershipError::Store(e)),
        }
    }
    Err(unknown.map_or(OwnershipError::Conflict, OwnershipError::Unknown))
}

/// Changes the record that exists, also if others change it at the same time.
fn update(
    store: &dyn RecordStore,
    change: impl Fn(&mut Contents) -> Result<(), OwnershipError>,
) -> Result<Record, OwnershipError> {
    for _ in 0..ATTEMPTS {
        let old = store.read()?;
        let old = old.ok_or(OwnershipError::Refused(Refusal::NoRecord))?;
        let mut contents = old.contents().clone();
        change(&mut contents)?;
        let new = Record::new(contents)?;
        match replace(store, Some(old.revision()), &new) {
            Ok(()) => return Ok(new),
            Err(OwnershipError::Conflict) => {}
            Err(e) => return Err(e),
        }
    }
    Err(OwnershipError::Conflict)
}

/// Remembers that something of a stopped VM was set back to an earlier state. The next start
/// tells the guest, whatever is claimed then (S-A7).
///
/// What was registered before stays registered.
pub fn register_rollback(
    store: &dyn RecordStore,
    rollback: Rollback,
) -> Result<Record, OwnershipError> {
    update(store, |contents| {
        let earlier = contents.rollback.unwrap_or(rollback);
        contents.rollback = Some(earlier.and(rollback));
        Ok(())
    })
}

/// A VM that may run now.
///
/// It has the lock of the VM. **Keep it until all threads of the VM have ended**, those of the
/// vCPUs and those of the devices, also if the VM ends with an error or a panic. If it is dropped
/// earlier, the VM looks like one that ended without being stopped, and can start a second time.
///
/// Everything in it is only lent, so that nobody takes one part, and drops the lock with the rest:
///
/// ```
/// # use tivisor::ownership::*;
/// # fn f(store: &dyn RecordStore, lock: RunLock, request: &StartRequest) -> Result<(), OwnershipError> {
/// let started = begin(store, lock, request)?;
/// let record = started.record();
/// let problems = started.problems();
/// let changed = started.generation_id_changed();
/// println!("{record:?} {problems} {changed}");
/// # Ok(())
/// # }
/// ```
///
/// ```compile_fail,E0616
/// # use tivisor::ownership::*;
/// # fn f(store: &dyn RecordStore, lock: RunLock, request: &StartRequest) -> Result<(), OwnershipError> {
/// let record = begin(store, lock, request)?.record;
/// # Ok(())
/// # }
/// ```
///
/// A copy of a part does not keep the lock either, and the compiler cannot find that mistake.
#[must_use = "the VM can start a second time as soon as this is dropped"]
#[derive(Debug)]
pub struct Started {
    record: Record,
    generation_id_changed: bool,
    problems: Problems,
    /// What the record said before, for [`undo`].
    before: Contents,
    /// Whether [`Self::renew_variables`] has written other UEFI variables, or can have.
    has_new_variables: bool,
    lock: RunLock,
}

/// Which UEFI variables a VM can go on with, after another process has opened their store. See
/// [`Started::reopen_variables`].
#[derive(Debug)]
pub struct ReopenedVariables {
    found: Option<Generation>,
    at_start: VariablesAtStart,
}

impl ReopenedVariables {
    /// Whether the other process has to write a new generation, with the content of the one that it has
    /// found.
    pub fn is_new(&self) -> bool {
        self.at_start == VariablesAtStart::New
    }
}

impl Started {
    /// Decides whether the VM can go on after a reset, because the process that keeps its UEFI variables
    /// has failed and another one has opened the store (7 in `docs/spec/05-isolation/03-launcher.md`).
    /// `found` and `variables` are what that one has found, as in [`StartRequest`].
    ///
    /// The rules are those of a start that continues, whatever was claimed at the start of this VM: since
    /// then, only this VM has used the store. The error has the request that was refused, for a message.
    pub fn reopen_variables(
        &self,
        found: Option<Generation>,
        variables: VariableStore,
    ) -> Result<ReopenedVariables, Box<(Refusal, StartRequest)>> {
        let contents = self.record.contents();
        let request = StartRequest {
            host: contents.owner.host.clone(),
            number: Some(contents.owner.number),
            cause: Cause::Requested {
                claim: Claim::Continues,
                accepted: None,
            },
            restored: None,
            found: Generations {
                variables: found.clone(),
                tpm: contents.generations.tpm.clone(),
            },
            variables: Some(variables),
            unverified: Unverified::Start,
            new_generation_id: contents.generation_id,
        };
        match decide(Some(&self.record), &request) {
            Ok(start) => Ok(ReopenedVariables {
                found,
                at_start: start.variables,
            }),
            Err(mut refusal) => {
                if let Refusal::Problems(report, _) = &mut refusal {
                    // The VM is that of this process.
                    report.problems.unverified = false;
                }
                Err(Box::new((refusal, request)))
            }
        }
    }

    /// Writes which UEFI variables the VM uses from now on, after they are on the disk. The record still
    /// says that the VM is in use. No vCPU may run before this succeeded, and the other process must not
    /// be asked to use the variables before.
    ///
    /// Only if the record is still that of this VM: the same owner, in use, and with the variables that
    /// this process has written last. Otherwise, somebody can have started the VM somewhere else, and the
    /// error is [`OwnershipError::Conflict`]. What others have registered in the meantime stays. After
    /// any error, the VM has to end.
    pub fn renew_variables(
        &mut self,
        store: &dyn RecordStore,
        reopened: ReopenedVariables,
        prepared: Generation,
    ) -> Result<(), OwnershipError> {
        let expected = self.record.contents();
        let ReopenedVariables { found, at_start } = reopened;
        let recorded = expected.generations.variables.as_ref();
        let owner = expected.owner.number;
        if !variables::is_right(at_start, found.as_ref(), recorded, None, owner, &prepared) {
            return Err(OwnershipError::Refused(Refusal::WrongVariables(prepared)));
        }
        check_lock(store, &self.lock)?;
        self.has_new_variables |= recorded != Some(&prepared);
        let renewed = update(store, |contents| {
            // The new ones are there if the answer of an earlier attempt was lost.
            let variables = &contents.generations.variables;
            let is_known = variables.as_ref() == recorded || variables.as_ref() == Some(&prepared);
            let is_same = contents.owner == expected.owner
                && contents.usage == Usage::InUse
                && !contents.variables_chosen;
            if !is_same || !is_known {
                return Err(OwnershipError::Conflict);
            }
            contents.generations.variables = Some(prepared.clone());
            Ok(())
        });
        self.record = renewed.map_err(|e| removed_or(store, e))?;
        Ok(())
    }

    /// Whether [`Self::renew_variables`] has given the VM other UEFI variables, or can have. Then the
    /// record cannot become as before any more, and [`undo`] must not be called.
    pub fn has_new_variables(&self) -> bool {
        self.has_new_variables
    }

    /// What the record says now.
    ///
    /// ```compile_fail,E0716
    /// # use tivisor::ownership::*;
    /// # fn f(store: &dyn RecordStore, lock: RunLock, request: &StartRequest) -> Result<(), OwnershipError> {
    /// let record = begin(store, lock, request)?.record();
    /// println!("{record:?}");
    /// # Ok(())
    /// # }
    /// ```
    pub fn record(&self) -> &Record {
        &self.record
    }

    /// The VM Generation ID is new, so the guest has to be told.
    ///
    /// ```compile_fail,E0716
    /// # use tivisor::ownership::*;
    /// # fn f(store: &dyn RecordStore, lock: RunLock, request: &StartRequest) -> Result<(), OwnershipError> {
    /// let changed = begin(store, lock, request)?.generation_id_changed();
    /// println!("{changed}");
    /// # Ok(())
    /// # }
    /// ```
    pub fn generation_id_changed(&self) -> &bool {
        &self.generation_id_changed
    }

    /// What the user has to know.
    ///
    /// ```compile_fail,E0716
    /// # use tivisor::ownership::*;
    /// # fn f(store: &dyn RecordStore, lock: RunLock, request: &StartRequest) -> Result<(), OwnershipError> {
    /// let problems = begin(store, lock, request)?.problems();
    /// println!("{problems}");
    /// # Ok(())
    /// # }
    /// ```
    pub fn problems(&self) -> &Problems {
        &self.problems
    }

    /// Whether [`undo`] is still right for a VM that was restored from the saved data `id`, after the
    /// process that keeps its UEFI variables was asked to use them. The caller has to be certain that no
    /// device and no vCPU of the VM has done anything, and that this process has ended its work.
    ///
    /// `saved` is the generation in the saved data, and `last` the one that the store has now. If the
    /// record named the same one before and after the start, nobody has made a new one. That process can
    /// then only have made valid what the record names already, and the record as it was before accepts
    /// the same saved data again. This compares all three parts, and does not rely on what that process
    /// says that it has changed.
    pub fn accepts_again(&self, id: SavedId, saved: &Generation, last: &Generation) -> bool {
        let before = &self.before;
        let used = &self.record.contents().generations.variables;
        !self.has_new_variables
            && before.saved_state == Some(id)
            && before.generations.variables.as_ref() == Some(saved)
            && used.as_ref() == Some(saved)
            && last == saved
    }
}

/// A VM that may start, although the record does not say so yet. It has the lock of the VM.
#[derive(Debug)]
pub struct Prepared {
    old: Option<Record>,
    start: Start,
    /// Whether [`Self::set_variables`] was called.
    has_variables: bool,
    /// The store of the saved data with which the VM continues.
    saved_store: Option<StoreId>,
    lock: RunLock,
}

impl Prepared {
    /// What was decided. The VM Generation ID is the one that the VM has to get.
    pub fn start(&self) -> &Start {
        &self.start
    }

    /// The saved data that have the last state of the VM as long as [`Self::begin`] is not called, and
    /// also if that is undone.
    pub fn last_saved(&self) -> Option<SavedId> {
        self.old.as_ref()?.contents().saved_state
    }

    /// Which UEFI variables the VM uses, after they are on the disk. Necessary before [`Self::begin`] if
    /// the VM keeps its variables, also if they are [`VariablesAtStart::AsFound`].
    ///
    /// This does not trust whoever has prepared them: a new generation has to come after those of the
    /// record and of the store, and belong to the owner of the record. It is in the store that was found,
    /// and a store that was empty is another one than those of the record and of the saved data.
    pub fn set_variables(&mut self, prepared: Generation) -> Result<(), Refusal> {
        let contents = &mut self.start.contents;
        let recorded = self.old.as_ref();
        let recorded = recorded.and_then(|old| old.contents().generations.variables.as_ref());
        let is_right = variables::is_right(
            self.start.variables,
            contents.generations.variables.as_ref(),
            recorded,
            self.saved_store,
            contents.owner.number,
            &prepared,
        );
        if !is_right || self.has_variables {
            return Err(Refusal::WrongVariables(prepared));
        }
        contents.generations.variables = Some(prepared);
        self.has_variables = true;
        Ok(())
    }

    /// Writes that the VM is in use. No vCPU may run before this succeeded, and no device may change
    /// anything.
    ///
    /// If the record has changed since [`prepare`], the VM does not start: whoever changed it can have
    /// started the VM somewhere else. If this fails, the lock is free again.
    pub fn begin(self, store: &dyn RecordStore) -> Result<Started, OwnershipError> {
        let Self {
            old,
            start,
            has_variables,
            saved_store: _,
            lock,
        } = self;
        if start.variables != VariablesAtStart::NotKept && !has_variables {
            return Err(OwnershipError::Refused(Refusal::VariablesNotPrepared));
        }
        check_lock(store, &lock)?;
        let record = Record::new(start.contents)?;
        replace(store, old.as_ref().map(Record::revision), &record)
            .map_err(|e| removed_or(store, e))?;
        let before = match old {
            Some(old) => old.contents().clone(),
            // A record cannot be removed again. This VM exists now, and is stopped.
            None => Contents {
                usage: Usage::Stopped,
                ..record.contents().clone()
            },
        };
        Ok(Started {
            record,
            generation_id_changed: start.generation_id_changed,
            problems: start.problems,
            before,
            has_new_variables: false,
            lock,
        })
    }
}

/// The record as it was read, with the lock of the VM. Whatever is decided with it only counts if the
/// record is still the same at [`Prepared::begin`].
#[derive(Debug)]
pub struct Current {
    record: Option<Record>,
    lock: RunLock,
}

/// Reads the record, for a start that needs it to find out more (see [`VariableStore`]). [`prepare`]
/// does this and [`Current::prepare`] in one step.
///
/// The lock has to be that of the record. If this fails, it is free again.
pub fn read(store: &dyn RecordStore, lock: RunLock) -> Result<Current, OwnershipError> {
    check_lock(store, &lock)?;
    let record = store.read()?;
    Ok(Current { record, lock })
}

impl Current {
    /// The record. `None` if there is none.
    pub fn record(&self) -> Option<&Record> {
        self.record.as_ref()
    }

    /// See [`prepare`]. This does not read the record again.
    pub fn prepare(self, request: &StartRequest) -> Result<Prepared, OwnershipError> {
        let Self { record: old, lock } = self;
        let start = decide(old.as_ref(), request).map_err(OwnershipError::Refused)?;
        let saved = request.variables.as_ref().and_then(VariableStore::saved);
        Ok(Prepared {
            old,
            start,
            has_variables: false,
            saved_store: saved.map(|saved| saved.store),
            lock,
        })
    }
}

/// Decides whether the VM may start, and changes nothing. The time until [`Prepared::begin`] is for
/// everything that can fail before the VM runs.
///
/// The lock has to be that of the record. If this fails, it is free again.
pub fn prepare(
    store: &dyn RecordStore,
    lock: RunLock,
    request: &StartRequest,
) -> Result<Prepared, OwnershipError> {
    read(store, lock)?.prepare(request)
}

/// [`prepare`] and [`Prepared::begin`] in one step, for a VM that needs nothing in between.
pub fn begin(
    store: &dyn RecordStore,
    lock: RunLock,
    request: &StartRequest,
) -> Result<Started, OwnershipError> {
    prepare(store, lock, request)?.begin(store)
}

/// Writes again what the record said before [`Prepared::begin`], and then gives the lock back. The
/// guest has not executed any instruction, and nothing on the host has changed because of the VM.
/// Whoever is not certain of that must not call this, because the same saved data could then be used
/// a second time. If the process that keeps the UEFI variables was asked to use them,
/// [`Started::accepts_again`] has to be true.
/// [`Started::has_new_variables`] has to be false.
///
/// If somebody changed the record in the meantime, this changes nothing: the VM then looks like one
/// that was not stopped. The same is true if this process ends before the record is written.
///
/// The errors are those of [`finish`], but a conflict is final too.
pub fn undo(store: &dyn RecordStore, started: Started) -> Result<Record, FinishError> {
    let undo = || {
        check_lock(store, &started.lock)?;
        let record = Record::new(started.before.clone())?;
        replace(store, Some(started.record.revision()), &record)?;
        Ok(record)
    };
    let result = undo().map_err(|e| removed_or(store, e));
    let is_final = matches!(result, Err(OwnershipError::Conflict));
    end(started, result, is_final)
}

/// Writes that the VM was stopped, with its last generations, and then gives the lock back. All
/// threads of the VM have ended, and the generations are on the disk.
///
/// `saved_state` has the last state of the VM, if it has not continued since that save. This has to
/// be certain: whoever restores these data later gets no warning.
///
/// If the VM belongs to somebody else by now, the record does not change (S-R3). It does not
/// change either if the generations are not at least those of the record. The lock is free again
/// after such a refusal.
///
/// If the record could not be written, or if that is not known, the caller gets the VM back in
/// [`FinishError::started`] and can call this again. After [`StoreError::Record`], that does not
/// help with the same arguments, because the contents are wrong.
///
/// After an error, the record usually still says that the VM is in use, and the next start reports
/// that.
pub fn finish(
    store: &dyn RecordStore,
    started: Started,
    generations: &Generations,
    saved_state: Option<SavedId>,
) -> Result<Record, FinishError> {
    let result = record_stop(store, &started, generations, saved_state);
    end(started, result, false)
}

/// Gives the lock back, unless another call could still write the record.
fn end(
    started: Started,
    result: Result<Record, OwnershipError>,
    is_final: bool,
) -> Result<Record, FinishError> {
    let error = match result {
        Ok(record) => {
            // Not before the record is written: a second VM could start, and would then be
            // recorded as stopped.
            drop(started);
            return Ok(record);
        }
        Err(e) => e,
    };
    let can_repeat = match error {
        OwnershipError::Store(_) | OwnershipError::Conflict | OwnershipError::Unknown(_) => true,
        OwnershipError::Refused(_) | OwnershipError::WrongLock => false,
    };
    let started = (can_repeat && !is_final).then(|| Box::new(started));
    Err(FinishError { error, started })
}

fn record_stop(
    store: &dyn RecordStore,
    started: &Started,
    generations: &Generations,
    saved_state: Option<SavedId>,
) -> Result<Record, OwnershipError> {
    check_lock(store, &started.lock)?;
    let owner = &started.record.contents().owner;
    let stop = |contents: &mut Contents| {
        if contents.owner != *owner {
            return Err(Refusal::NotOwner(contents.owner.clone()));
        }
        let recorded = &contents.generations;
        let compared = [
            compare(
                StoreKind::Variables,
                &recorded.variables,
                &generations.variables,
                owner,
            )?,
            compare(StoreKind::Tpm, &recorded.tpm, &generations.tpm, owner)?,
        ];
        if compared.contains(&Comparison::RolledBack) {
            return Err(Refusal::RolledBackAtEnd);
        }
        // A rollback that somebody registered in the meantime stays.
        contents.generations = generations.clone();
        contents.variables_chosen = false;
        contents.usage = Usage::Stopped;
        contents.saved_state = saved_state;
        Ok(())
    };
    update(store, |contents| {
        stop(contents).map_err(OwnershipError::Refused)
    })
}

/// Why [`finish`] or [`undo`] did not write the record.
#[derive(Debug)]
pub struct FinishError {
    /// What went wrong.
    pub error: OwnershipError,
    /// The VM with its lock, if the record could not be written or if that is not known. Whoever
    /// does not want to call [`finish`] again drops it. After [`StoreError::Record`], another call
    /// with the same arguments fails too.
    ///
    /// `None` after [`OwnershipError::Refused`] and [`OwnershipError::WrongLock`].
    pub started: Option<Box<Started>>,
}

impl fmt::Display for FinishError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.error.fmt(f)
    }
}

impl std::error::Error for FinishError {}

pub(super) fn check_lock(store: &dyn RecordStore, lock: &RunLock) -> Result<(), OwnershipError> {
    if store.accepts_lock(lock)? {
        Ok(())
    } else {
        Err(OwnershipError::WrongLock)
    }
}
