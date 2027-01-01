//! The ownership record of a VM (S-R4, D-20), which prevents that it runs twice, and that saved data
//! are restored twice. Only with `--ownership`.
//!
//! The order matters, and `docs/spec/03-firmware-boot/04-ownership-record.md` tells the reasons:
//!
//! 1. [`Arguments::open`] opens the directory and takes the lock, before there is any thread.
//! 2. [`Opened::read`] reads the record and [`Reading::prepare`] decides, after the process is
//!    restricted. In between, the process with the UEFI variables tells what it has, if there is one
//!    ([`super::variables`]).
//! 3. [`Ready::begin`] writes that the VM is in use, when nothing else is left to do before it runs.
//! 4. [`InUse::end`] writes how it has ended, before the process tells that to anybody.
//!
//! In between, [`Ownership::renew`] writes the UEFI variables of the next VM if another process keeps them
//! after a reset.
//!
//! Only the main thread reads and writes the record. The thread for signals waits for the last step,
//! but not forever.

use std::ffi::OsString;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use tivisor::ownership::{
    self, Cause, Claim, Current, FileStore, Generation, Generations, HostId, OwnershipError,
    Prepared, Record, Refusal, ReopenedVariables, ReplacedVariables, RestoredFrom, Rollback,
    RunLock, StartRequest, Started, StoreError, Unverified, Usage, VariableStore, VariablesAtStart,
};
use tivisor::saved::SavedId;
use tivisor::vmgenid::{GenerationId, OnRestore};
use tivisor_common::variables::Recorded;

use super::limit;
use crate::output::Output;

mod hints;

use hints::IsRunning;

/// How long the process waits at its end, for the I/O that the host has not finished, and for others
/// that change the record. A disk that takes nothing for longer can still delay it.
const END_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a reset waits for others that change the record (7.2 in `docs/spec/05-isolation/03-launcher.md`).
const RENEWAL_TIMEOUT: Duration = Duration::from_secs(10);

/// These saved data do not have the last state of the VM, or that is not known.
const SET_BACK: &str = "the memory in saved data only fits to the disks from the same moment. \
                        First set the disks back to the moment of the save, or use copies of them \
                        that were made while the VM was still stopped after the save. A copy from \
                        later does not fit if the VM has run in between. Only then, add \
                        --ownership-claim rolled-back. TiVisor cannot check whether that is true, and \
                        with other disks, the file systems of the guest can be destroyed";

/// What follows if the record says that the VM is in use, although it does not run any more.
const IN_USE: &str = "the record can now say that the VM was not stopped properly. The next tivisor \
                      run then warns, and tivisor restore refuses saved data of this VM with \
                      --ownership-claim continues";

/// What follows if there is no record any more. The next `tivisor run` would only say how to create one.
const REMOVED: &str = "somebody has removed the record, and may have started the VM without it. Before you \
                       create a new one, make sure that the VM does not run anywhere. The new record knows \
                       nothing about saved data";

/// What follows if somebody else has changed the record, and the VM has not run in this process.
const CHANGED: &str = "whoever has changed the record can have run the VM. Make sure that the VM does \
                       not run anywhere";

/// [`CHANGED`] after the thread for signals has warned. That warning can have said which saved data fit
/// to the disks.
const CHANGED_LATER: &str = "whoever has changed the record can have run the VM. So what was said before \
                       about saved data and these disks can be wrong. Make sure that the VM does not run \
                       anywhere";

/// [`REMOVED`] after the thread for signals has warned.
const REMOVED_LATER: &str = "somebody has removed the record, and can have run the VM without it. So \
                             what was said before about saved data and these disks can be wrong. Before \
                             you create a new record, make sure that the VM does not run anywhere. The \
                             new record knows nothing about saved data";

/// Which saved data have the last state of the VM, so that its disks still fit to them. There can be
/// others, also newer ones, and with those, the disks would be destroyed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LastState {
    /// Those that this command should restore. The VM has not continued.
    Given,
    /// The same, but the record does not name them any more: the process that keeps the UEFI variables was
    /// asked to use those of the VM, which is the first step. No device and no guest has done anything.
    NothingRan(SavedId),
    /// Those of the last save from this process. The VM has not continued since then. The user can have
    /// others that they take for the last ones: this process does not know whether tivisor save could
    /// give the files their names, or was stopped. So the message has the ID.
    Saved(SavedId),
}

impl LastState {
    /// What the user can do if the record does not tell that. `has_others` means that
    /// [`Others::advice`] follows. That tells which data may fit if the disks are from another moment,
    /// so this must not say that none do.
    fn advice(self, has_others: bool) -> String {
        let data = match self {
            Self::Given | Self::NothingRan(_) => {
                "the saved data that this tivisor restore was given".into()
            }
            Self::Saved(id) => format!("the saved data with the ID {id}"),
        };
        let how_to_find = match self {
            // The record can still have others as the last ones: it does not know about a claim before
            // the VM continues.
            Self::Given | Self::NothingRan(_) => {
                ". If all of this is so, do not use others with these disks, even if \
                 --ownership-claim continues accepts them"
            }
            Self::Saved(_) => {
                ". They can also be from a tivisor save that has ended with exit code 4 or was stopped. \
                 tivisor restore prints the ID of the saved data in its directory, and with \
                 --ownership-claim continues, it does not use the wrong ones. Files that end with \
                 .partial need their right names first, as docs/save-restore.md describes"
            }
        };
        let condition = match self {
            // The user can have forgotten to set them back. The comparison of the contents can miss that.
            Self::Given | Self::NothingRan(_) => {
                "if they were from that moment when this command began, and nothing else has used \
                 them since"
            }
            Self::Saved(_) => "if nothing else has used the disks since",
        };
        let only = if has_others {
            ""
        } else {
            " and not to those of another moment,"
        };
        let nothing_ran = match self {
            Self::NothingRan(id) => format!(
                "this attempt has not run the guest, and no device has changed the disks. So it has not \
                 made the saved data with the ID {id} unusable, but the ownership record does not accept \
                 them with --ownership-claim continues any more. "
            ),
            Self::Given | Self::Saved(_) => String::new(),
        };
        format!(
            "{nothing_ran}{DISKS_FIT} {data},{only} {condition}. If you need these data, copy the disks before \
             anything changes them. To restore these data with the copies, --ownership-claim \
             rolled-back is right{how_to_find}"
        )
    }
}

/// What the user has to know if the process ends before the VM has done anything, and the record is as
/// before.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum IfNotRun {
    /// There was a warning which sounds as if saved data were lost.
    StillUsable,
    /// The user says that the disks were set back, but the record has saved data from after that as the
    /// last ones. So `--ownership-claim continues` accepts them, although these disks do not fit.
    OthersAreLast(Others),
}

/// Saved data that this process was not given. Only the user knows whether the disks fit to them: they
/// can also have forgotten to set the disks back, and then these are the only ones that do. The disks
/// can be right without that: with a copy from the moment of the save, nobody sets anything back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Others {
    id: SavedId,
    /// This is a `tivisor restore`, which was given saved data too.
    is_restore: bool,
}

impl Others {
    #[cfg(test)]
    pub(super) fn of_restore(id: SavedId) -> Self {
        Self {
            id,
            is_restore: true,
        }
    }

    /// If nobody knows what the record says now.
    pub(super) fn warn(self, messages: &Output) {
        messages.message(&format!("warning: {}", self.advice()));
    }

    /// What is true whatever the record says.
    fn advice(self) -> String {
        let Self { id, is_restore } = self;
        let (condition, otherwise) = match is_restore {
            true => (
                "are from the moment of the saved data that this tivisor restore was given, because you \
                 have set them back or use a copy from that moment",
                format!(
                    "the saved data that it was given do not fit to these disks, and those with the ID \
                     {id} may fit"
                ),
            ),
            false => (
                "are from an earlier moment, because you have set them back or use an earlier copy",
                "they may still fit".into(),
            ),
        };
        format!(
            "If the disks {condition}, do not use the saved data with the ID {id} with these disks, even \
             if --ownership-claim continues accepts them. Otherwise, {otherwise}. With the wrong disks, \
             the file systems of the guest can be destroyed"
        )
    }
}

impl IfNotRun {
    pub(super) fn others(self) -> Option<Others> {
        match self {
            Self::StillUsable => None,
            Self::OthersAreLast(others) => Some(others),
        }
    }

    pub(super) fn tell(self, messages: &Output) {
        messages.message(&self.text());
    }

    fn text(self) -> String {
        match self {
            Self::StillUsable => STILL_USABLE.into(),
            // Somebody can have changed or removed the record since then.
            Self::OthersAreLast(others) => format!(
                "this attempt has not run the guest. When it read the ownership record, that had the \
                 saved data with the ID {} as the last ones. {}",
                others.id,
                others.advice()
            ),
        }
    }
}

/// How [`LastState::advice`] begins, which the documentation quotes.
pub(super) const DISKS_FIT: &str = "The disks still fit to";

/// Follows an error after the warning about saved data, so that nobody deletes them for nothing. This
/// only tells what this process has done: nobody reads the record again to find changes by others.
pub(super) const STILL_USABLE: &str = "this attempt has not run the guest, and has left the ownership record as it \
                            was, so it has not made saved data of the VM unusable";

/// Where the steps are for going back to the UEFI variables from before a restore.
const GO_BACK: &str = "\"After a restore that has not run the VM\" in docs/uefi-variables.md tells how to go \
                       back to the variables from before. That is not possible any more after the VM has run";

/// The UEFI variables that a restore has prepared from the saved data, and those from before it. If the VM
/// does not run and the record cannot be set back, the next start uses the wrong ones.
///
/// `before` is what the store says. The record can already name what an earlier restore has made from
/// saved data, and choosing that would bring old keys back.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SetBack {
    prepared: Generation,
    before: Option<Generation>,
}

impl SetBack {
    fn warn(&self, messages: &Output) {
        let Self { prepared, before } = self;
        let before = match before {
            Some(before) => format!("The variables from before are {before}"),
            None => "TiVisor does not know the variables from before, because no VM has run with this store"
                .into(),
        };
        messages.message(&format!(
            "warning: the ownership record can still name the UEFI variables {prepared}, which this \
             tivisor restore has made from the saved data, although the VM has not run with them. The next \
             start then uses them, with the keys and the revocation list (dbx) of the save. {before}. If the \
             disks are not from the moment of the save, do not start the VM yet: {GO_BACK}"
        ));
    }
}

/// The arguments about the record.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Arguments {
    pub(super) directory: PathBuf,
    claim: Claim,
    keeps_variables: bool,
}

impl Arguments {
    /// Combines the values of the arguments. The error is a message for the user.
    pub(super) fn new(
        directory: Option<OsString>,
        claim: Option<OsString>,
        is_restore: bool,
        keeps_generation_id: bool,
        keeps_variables: bool,
    ) -> Result<Option<Self>, String> {
        let (directory, claim) = match (directory, claim) {
            (None, None) => return Ok(None),
            (None, Some(_)) => return Err("--ownership-claim needs --ownership".into()),
            (Some(_), None) => {
                return Err(
                    "--ownership needs --ownership-claim: continues if the VM and its disks \
                     are as they were at its last end, rolled-back if something was set back to an \
                     earlier moment, or unknown"
                        .into(),
                );
            }
            (Some(directory), Some(claim)) => (directory, claim),
        };
        if directory.is_empty() {
            return Err("--ownership needs the path of a directory".into());
        }
        let claim = match claim.to_str() {
            Some("continues") => Claim::Continues,
            Some("rolled-back") => Claim::RolledBack(Rollback::ALL),
            Some("unknown") if is_restore => {
                return Err(
                    "restore has no --ownership-claim unknown, because the saved memory only \
                     fits to disks from the same moment; find out which disks these are"
                        .into(),
                );
            }
            Some("unknown") => Claim::Unknown,
            Some("discards-saved") if keeps_variables && !is_restore => Claim::DiscardsSaved,
            Some("discards-saved") => {
                return Err(
                    "--ownership-claim discards-saved is only for tivisor run with --variables-with"
                        .into(),
                );
            }
            _ => {
                return Err(format!(
                    "--ownership-claim is continues, rolled-back or unknown, not {claim:?}"
                ));
            }
        };
        if keeps_generation_id && claim != Claim::Continues {
            return Err(
                "--generation-id keep is only possible with --ownership-claim continues, because \
                 the guest has to know that it was set back"
                    .into(),
            );
        }
        Ok(Some(Self {
            directory: directory.into(),
            claim,
            keeps_variables,
        }))
    }

    /// `None` if the directory does not exist.
    #[cfg(test)]
    pub(super) fn for_test(directory: PathBuf, was_set_back: bool) -> Option<Self> {
        directory.exists().then_some(Self {
            directory,
            claim: match was_set_back {
                false => Claim::Continues,
                true => Claim::RolledBack(Rollback::ALL),
            },
            keeps_variables: false,
        })
    }

    /// Takes the lock of the VM. The error is a message for the user.
    pub(super) fn open(&self) -> Result<Opened, String> {
        let path = &self.directory;
        // Before the process gives up its files.
        let host = HostId::of_this_host().map_err(|e| e.to_string())?;
        let store = FileStore::open(path).map_err(|e| {
            let advice = match e.kind() {
                io::ErrorKind::NotFound => format!("\n{}", hints::missing(self.keeps_variables)),
                _ => String::new(),
            };
            format!("cannot open --ownership {path:?}: {e}{advice}")
        })?;
        let lock = store
            .lock()
            .map_err(|e| format!("--ownership {path:?}: {e}"))?;
        Ok(Opened {
            path: path.clone(),
            claim: self.claim,
            host,
            store,
            lock,
        })
    }
}

/// The record is open, and no other process of this host runs the VM. Nobody has read it yet.
pub(super) struct Opened {
    path: PathBuf,
    claim: Claim,
    host: HostId,
    store: FileStore,
    lock: RunLock,
}

impl Opened {
    pub(super) fn store(&self) -> &FileStore {
        &self.store
    }

    /// The error is a message for the user.
    pub(super) fn read(self) -> Result<Reading, String> {
        let Self {
            path,
            claim,
            host,
            store,
            lock,
        } = self;
        let current =
            ownership::read(&store, lock).map_err(|e| format!("--ownership {path:?}: {e}"))?;
        Ok(Reading {
            path,
            claim,
            host,
            store,
            current,
        })
    }
}

/// The UEFI variables that the other process has found for a start.
pub(super) struct FoundVariables {
    /// The generation that the start would use.
    pub(super) candidate: Option<Generation>,
    /// Whether a restore has prepared it from saved data, and the VM has never run with it.
    pub(super) is_from_restore: bool,
    pub(super) store: VariableStore,
    /// The argument with which the user has named that process.
    pub(super) source: String,
}

/// The record was read, and nobody has decided anything.
pub(super) struct Reading {
    path: PathBuf,
    claim: Claim,
    host: HostId,
    store: FileStore,
    current: Current,
}

impl Reading {
    /// What the process with the UEFI variables needs to know. `None` without a record: [`Self::prepare`]
    /// then refuses the start whatever the store has.
    pub(super) fn recorded(&self) -> Option<Recorded> {
        let contents = self.current.record()?.contents();
        Some(Recorded {
            owner: contents.owner.number,
            generation: contents.generations.variables.clone(),
        })
    }

    /// The message for the user if the process with the UEFI variables does not open the store for this
    /// record, for example because the store is newer. `error` tells why.
    pub(super) fn refused_by_store(&self, error: &str, source: &str) -> String {
        match self.current.record() {
            Some(record) => {
                let error =
                    hints::refused_by_store(error, record.contents(), source, IsRunning(false));
                format!("--ownership {:?}: {error}", self.path)
            }
            None => error.into(),
        }
    }

    /// Decides whether the VM may start. `variables` are for a VM that keeps its UEFI variables. The
    /// error is a message for the user. [`Ready::warn`] has to follow.
    pub(super) fn prepare(
        self,
        restored: Option<RestoredFrom>,
        variables: Option<FoundVariables>,
    ) -> Result<Ready, String> {
        let Self {
            path,
            claim,
            host,
            store,
            current,
        } = self;
        let new = GenerationId::random().map_err(|e| format!("no random number: {e}"))?;
        let (candidate, is_from_restore, variables, source) = match variables {
            Some(found) => (
                found.candidate,
                found.is_from_restore,
                Some(found.store),
                found.source,
            ),
            None => (None, false, None, String::new()),
        };
        let request = StartRequest {
            host,
            number: None,
            cause: Cause::Requested {
                claim,
                accepted: None,
            },
            restored,
            found: Generations {
                variables: candidate,
                // There is no store for a TPM yet.
                tpm: None,
            },
            variables,
            unverified: Unverified::Start,
            new_generation_id: new.to_bytes(),
        };
        let record = current.record().cloned();
        let prepared = current
            .prepare(&request)
            .map_err(|e| refused(&path, &e, &request, record.as_ref(), &source))?;
        // Nobody knows whether there are any (5.1).
        let loses_saved_data = prepared.start().problems.unverified && restored.is_none();
        let given = restored.map(|restored| restored.id);
        let if_not_run = match prepared.last_saved() {
            // Only a claim that something was set back can lead to this.
            Some(id) if given != Some(id) => Some(IfNotRun::OthersAreLast(Others {
                id,
                is_restore: given.is_some(),
            })),
            _ => loses_saved_data.then_some(IfNotRun::StillUsable),
        };
        Ok(Ready {
            path,
            store,
            is_restore: restored.is_some(),
            if_not_run,
            is_from_restore,
            set_back: None,
            prepared,
            request,
            record,
            source,
        })
    }
}

fn refused(
    path: &Path,
    error: &OwnershipError,
    request: &StartRequest,
    record: Option<&Record>,
    source: &str,
) -> String {
    let error = hints::describe(error, request, record, source);
    format!("--ownership {path:?}: {error}")
}

/// The VM may start, and nothing says so yet.
pub(super) struct Ready {
    path: PathBuf,
    store: FileStore,
    is_restore: bool,
    if_not_run: Option<IfNotRun>,
    /// See [`FoundVariables`].
    is_from_restore: bool,
    /// If the VM gets new UEFI variables from its saved data, as soon as they are prepared.
    set_back: Option<SetBack>,
    prepared: Prepared,
    /// What was decided about, for the message if the variables are wrong.
    request: StartRequest,
    record: Option<Record>,
    source: String,
}

impl Ready {
    /// Tells the user what is wrong with the VM. Whoever ends the process before the VM runs then has to
    /// tell what this returns.
    #[must_use]
    pub(super) fn warn(&self, messages: &Output) -> Option<IfNotRun> {
        let start = self.prepared.start();
        if start.problems.unverified {
            messages.message(
                "warning: the ownership record says that the VM was not stopped properly after its last \
                 start, so its state cannot be verified; the guest may have to repair its file systems",
            );
        }
        if self.if_not_run == Some(IfNotRun::StillUsable) {
            // It is not certain yet that the guest will run.
            messages.message(
                "warning: as soon as the guest runs, saved data of the VM from after its last start \
                 cannot be used with these disks any more, because the VM starts without them",
            );
        }
        self.warn_about_variables(messages);
        if start.generation_id_changed && !self.is_restore {
            messages.message("the VM gets a new VM Generation ID");
        }
        self.if_not_run
    }

    /// The other process can tell the user something too, but nobody may have to rely on that.
    fn warn_about_variables(&self, messages: &Output) {
        let Some(store) = &self.request.variables else {
            return;
        };
        let start = self.prepared.start();
        let found = &self.request.found.variables;
        if let Some(replaced) = start.replaced {
            self.warn_about_replaced(replaced, messages);
        } else if let (true, Some(found)) = (self.is_from_restore, found) {
            // Without this, nobody would learn that the keys are old ones.
            let before = match store.newest() {
                Some(newest) => format!("The last ones before them are {newest}"),
                None => "The store has no others".into(),
            };
            messages.message(&format!(
                "warning: a tivisor restore has made the UEFI variables {found} from saved data, but the \
                 VM has never run with them, and the ownership record could not be set back. This start \
                 uses them, with the keys and the revocation list (dbx) of the save. {before}. If the \
                 disks are not from the moment of that save, end the VM: {GO_BACK}"
            ));
        }
        if start.problems.mismatch && start.replaced.is_none() {
            messages.message(
                "warning: the UEFI variables are not the last ones that the ownership record knows, \
                 so changes of them can be lost, and the keys and the revocation list (dbx) can be \
                 old; install the updates of the dbx again",
            );
        }
        if !store.prepared().is_empty() {
            let unused: Vec<_> = store.prepared().iter().map(Generation::to_string).collect();
            messages.message(&format!(
                "warning: the store has UEFI variables that were prepared but never used, and this \
                 start gives them up: {}. If somebody has changed the keys or other variables while \
                 the VM was stopped, that has to be done again",
                unused.join(", ")
            ));
        }
    }

    /// The VM gets the UEFI variables of its saved data, whatever the store has.
    fn warn_about_replaced(&self, replaced: ReplacedVariables, messages: &Output) {
        let ReplacedVariables {
            loses_changes,
            is_from_other_store,
        } = replaced;
        // If this is false, nobody knows that there are no changes.
        if loses_changes {
            messages.message(
                "warning: the VM gets the UEFI variables of the save. The keys, the revocation list (dbx) \
                 or other variables were changed after it, or can have been, and these changes are lost. \
                 Make them again, and install the updates of the dbx again",
            );
        }
        if is_from_other_store {
            messages.message(
                "warning: the saved UEFI variables are from another store than those of the ownership \
                 record. That is only right if somebody has given this VM a new store after the save. \
                 Otherwise these are the saved data of another VM: end this one at once. Its store and its \
                 disks can have changed already, so follow docs/uefi-variables.md before you start it \
                 again",
            );
        }
        let recorded = self.record.as_ref().map(Record::contents);
        let recorded = recorded.filter(|contents| contents.usage == Usage::Stopped);
        let recorded = recorded.and_then(|contents| contents.generations.variables.as_ref());
        if let (Some(recorded), Some(found)) = (recorded, &self.request.found.variables)
            && found.store == recorded.store
            && found.number > recorded.number
        {
            messages.message(&format!(
                "warning: the store has newer UEFI variables, {found}, than the ownership record, \
                 {recorded}, although that says that the VM was stopped. So the record can be an older \
                 copy. Make sure that the VM does not run on another host"
            ));
        }
    }

    /// Whether the VM needs a new generation of its UEFI variables. `None` if it does not keep any.
    pub(super) fn creates_variables(&self) -> Option<bool> {
        match self.prepared.start().variables {
            VariablesAtStart::NotKept => None,
            VariablesAtStart::AsFound => Some(false),
            VariablesAtStart::New => Some(true),
        }
    }

    /// The generation that the other process has prepared. Necessary before the record can be written if
    /// [`Self::creates_variables`] is `Some`. The error is a message for the user, without what
    /// [`Self::not_begun`] adds.
    pub(super) fn set_variables(&mut self, prepared: Generation) -> Result<(), String> {
        let set_back = SetBack {
            prepared: prepared.clone(),
            before: self
                .request
                .variables
                .as_ref()
                .and_then(|s| s.newest().cloned()),
        };
        self.prepared.set_variables(prepared).map_err(|refusal| {
            let error = OwnershipError::Refused(refusal);
            let record = self.record.as_ref();
            refused(&self.path, &error, &self.request, record, &self.source)
        })?;
        let is_new = self.creates_variables() == Some(true);
        self.set_back = (self.is_restore && is_new).then_some(set_back);
        Ok(())
    }

    /// For a VM that is not restored.
    pub(super) fn generation_id(&self) -> GenerationId {
        GenerationId::from_bytes(self.prepared.start().contents.generation_id)
    }

    /// For one that is.
    pub(super) fn on_restore(&self) -> OnRestore {
        match self.prepared.start().generation_id_changed {
            true => OnRestore::Set(self.generation_id()),
            false => OnRestore::Keep,
        }
    }

    /// Something has failed before the record has changed. The message for the user is `error` and
    /// what they have to know in addition.
    pub(super) fn not_begun(&self, error: String) -> String {
        as_before(self.if_not_run, error)
    }

    /// Writes that the VM is in use.
    fn begin(self) -> Result<InUse, Box<NotBegun>> {
        let Self {
            path,
            store,
            is_restore,
            if_not_run,
            is_from_restore: _,
            set_back,
            prepared,
            request,
            record: _,
            source: _,
        } = self;
        match prepared.begin(&store) {
            Ok(started) => Ok(InUse {
                path,
                store,
                is_restore,
                if_not_run,
                set_back,
                saved_variables: request.variables.and_then(|store| store.saved().cloned()),
                started,
            }),
            Err(e) => Err(Box::new(NotBegun::new(path, e, if_not_run, set_back))),
        }
    }
}

/// Why [`Ready::begin`] has failed. `Interruption::not_begun` tells what the user has to know in addition.
pub(super) struct NotBegun {
    path: PathBuf,
    reason: OwnershipError,
    /// The message for the user.
    error: String,
    pub(super) record: Left,
    set_back: Option<SetBack>,
}

impl NotBegun {
    fn new(
        path: PathBuf,
        reason: OwnershipError,
        if_not_run: Option<IfNotRun>,
        set_back: Option<SetBack>,
    ) -> Self {
        let is_unknown = matches!(reason, OwnershipError::Unknown(_));
        let record = match is_change_by_others(&reason) {
            true => Left::ByOthers,
            false if is_unknown => Left::Unknown,
            false => Left::AsBefore,
        };
        let error = format!("--ownership {path:?}: {reason}");
        let error = if is_unknown {
            // `Interruption::not_begun` tells the rest at once.
            error
        } else if reason.is_removed() {
            format!("{error}\nhint: {REMOVED}")
        } else {
            as_before(if_not_run.filter(|_| record == Left::AsBefore), error)
        };
        Self {
            path,
            reason,
            error,
            record,
            set_back,
        }
    }

    /// Whether the new record can have been written. Then the user has to learn it at once, because
    /// nobody reports the error if a signal ends the process now.
    pub(super) fn is_unknown(&self) -> bool {
        matches!(self.reason, OwnershipError::Unknown(_))
    }

    /// What follows for the record. `was_told` is [`Ownership::is_told`].
    pub(super) fn warn(&self, was_told: bool, messages: &Output) {
        warn_of_error(&self.path, &self.reason, was_told, messages);
    }

    /// The record can name the UEFI variables of this start, although the VM does not run.
    pub(super) fn warn_about_variables(&self, messages: &Output) {
        if let Some(set_back) = &self.set_back {
            set_back.warn(messages);
        }
    }

    /// Somebody else has changed the record, and it is decided how the process ends, so nobody reports
    /// [`Self::error`]. This process has not written anything.
    pub(super) fn warn_of_change(&self, messages: &Output) {
        let follows = match self.reason.is_removed() {
            true => REMOVED,
            false => CHANGED,
        };
        warn_with(&self.path, &self.reason, follows, messages);
    }
}

/// What is known about the record after [`Ready::begin`] has failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Left {
    /// It is as this process has read it.
    AsBefore,
    /// It can also say that the VM is in use.
    Unknown,
    /// Somebody else has changed or removed it.
    ByOthers,
}

/// This is no part of the error, as every other advice.
fn as_before(if_not_run: Option<IfNotRun>, error: String) -> String {
    match if_not_run {
        Some(text) => format!("{error}\nhint: {}", text.text()),
        None => error,
    }
}

/// How the VM has ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum End {
    /// It has done nothing at all, so everything is as before.
    NotRun,
    /// It has done nothing either, but was saved.
    OnlySaved(SavedId),
    /// The same, but with an error. The record becomes as before, so it does not have these data.
    FailedAfterSave(SavedId),
    /// By itself, or because somebody wanted that. `Some` if these saved data have its last state.
    Stopped(Option<SavedId>),
    /// The guest has turned its power off, but not all of the VM could end.
    Incomplete,
    /// The VM was restored from these data, and then only the process that keeps its UEFI variables was
    /// asked to use them.
    NothingRan(SavedId),
    /// The same, but with an error that is not about that process.
    FailedBeforeRun(SavedId),
    /// With an error. `Some` if the disks still fit to these saved data.
    Failed(Option<LastState>),
}

impl End {
    /// For a VM without an error. `saved` are the data that have its last state.
    pub(super) fn of(has_continued: bool, saved: Option<SavedId>) -> Self {
        match (has_continued, saved) {
            (false, None) => Self::NotRun,
            (false, Some(id)) => Self::OnlySaved(id),
            (true, saved) => Self::Stopped(saved),
        }
    }

    /// The saved data to which the disks of the VM still fit, and others that the record can still have
    /// if nobody could write it. `if_not_run` is from the start.
    pub(super) fn data_for_disks(
        self,
        is_restore: bool,
        if_not_run: Option<IfNotRun>,
    ) -> (Option<LastState>, Option<Others>) {
        let last_state = match self {
            Self::NotRun => is_restore.then_some(LastState::Given),
            Self::OnlySaved(id) | Self::FailedAfterSave(id) => Some(LastState::Saved(id)),
            Self::Stopped(saved) => saved.map(LastState::Saved),
            Self::NothingRan(id) | Self::FailedBeforeRun(id) => Some(LastState::NothingRan(id)),
            Self::Failed(last_state) => last_state,
            Self::Incomplete => None,
        };
        // A save does not change the disks, so the others can still be the right ones.
        let others = match self {
            Self::NotRun
            | Self::OnlySaved(_)
            | Self::FailedAfterSave(_)
            | Self::NothingRan(_)
            | Self::FailedBeforeRun(_)
            | Self::Failed(Some(LastState::NothingRan(_))) => if_not_run.and_then(IfNotRun::others),
            Self::Stopped(_) | Self::Incomplete | Self::Failed(_) => None,
        };
        (last_state, others)
    }
}

/// Why the UEFI variables that another process has found cannot be used after a reset. The record is as
/// before.
pub(super) struct NotReopened(String);

impl fmt::Display for NotReopened {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// The main thread has taken the record to write the UEFI variables of the next VM.
pub(super) struct Renewal(InUse);

/// The record says that the VM is in use. This has the lock.
pub(super) struct InUse {
    path: PathBuf,
    store: FileStore,
    is_restore: bool,
    if_not_run: Option<IfNotRun>,
    set_back: Option<SetBack>,
    /// The generation of the UEFI variables in the saved data with which the VM continues.
    saved_variables: Option<Generation>,
    started: Started,
}

impl InUse {
    /// Whether the record can become as before although the process that keeps the UEFI variables was
    /// asked to use them: the same saved data can then be restored again. `last` is the generation that
    /// it has told at the end, so it has ended its work.
    fn goes_back(&self, end: End, last: Option<&Generation>) -> bool {
        match (end, &self.saved_variables, last) {
            (End::NothingRan(id) | End::FailedBeforeRun(id), Some(saved), Some(last)) => {
                self.started.accepts_again(id, saved, last)
            }
            _ => false,
        }
    }

    /// Writes how the VM has ended, and lets the lock go. If that is not possible, this returns the
    /// lock. `variables` are the last ones, if the VM keeps them. `is_told` is [`Shared::is_told`].
    fn end(
        self,
        end: End,
        variables: Option<Generation>,
        deadline: Instant,
        is_told: &Mutex<bool>,
        messages: &Output,
    ) -> Option<Started> {
        let goes_back = self.goes_back(end, variables.as_ref());
        let Self {
            path,
            store,
            is_restore,
            if_not_run,
            set_back,
            saved_variables: _,
            started,
        } = self;
        let store = store.with_deadline(deadline);
        let saved = match end {
            End::NotRun | End::FailedAfterSave(_) | End::NothingRan(_) => None,
            End::OnlySaved(id) => Some(id),
            End::Stopped(saved) => saved,
            End::FailedBeforeRun(_) if goes_back => None,
            End::Incomplete | End::Failed(_) | End::FailedBeforeRun(_) => return Some(started),
        };
        let result = match end {
            _ if goes_back => ownership::undo(&store, started),
            End::NotRun | End::FailedAfterSave(_) => ownership::undo(&store, started),
            _ => {
                let mut generations = started.record().contents().generations.clone();
                if variables.is_some() {
                    generations.variables = variables;
                }
                ownership::finish(&store, started, &generations, saved)
            }
        };
        // Until all messages are there, so that the other thread does not end the process before.
        let mut is_told = is_told.lock().unwrap_or_else(PoisonError::into_inner);
        let was_told = std::mem::replace(&mut *is_told, true);
        let data = end.data_for_disks(is_restore, if_not_run);
        let Err(e) = result else {
            match (was_told, end) {
                // Also without a warning before: the exit code looks as if the guest had run.
                _ if goes_back => messages.message(STILL_USABLE),
                // The user knows which saved data fit or not, but not that the record could be written
                // after the warning.
                (true, End::NotRun | End::FailedAfterSave(_)) => messages.message(STILL_USABLE),
                (true, _) => messages.message(&stopped_after_all(&path, saved)),
                (false, End::NotRun) => {
                    if let Some(text) = if_not_run {
                        text.tell(messages);
                    }
                }
                // The record is right, but it does not say this.
                (false, End::NothingRan(_) | End::FailedAfterSave(_)) => {
                    advise(data.0, data.1, None, messages)
                }
                (false, _) => {}
            }
            return None;
        };
        // The record can be as before nevertheless.
        not_ended(&path, &e.error, was_told, data, set_back.as_ref(), messages);
        e.started.map(|started| *started)
    }
}

/// Takes back [`IN_USE`], after the thread for signals has warned.
fn stopped_after_all(path: &Path, saved: Option<SavedId>) -> String {
    let saved = match saved {
        Some(id) => format!(", and that the saved data with the ID {id} have its last state"),
        None => String::new(),
    };
    format!("--ownership {path:?}: the record says after all that the VM was stopped{saved}")
}

/// Tells what the user has to know if [`InUse::end`] cannot write the record. `data` are from
/// [`End::data_for_disks`].
fn not_ended(
    path: &Path,
    e: &OwnershipError,
    was_told: bool,
    data: (Option<LastState>, Option<Others>),
    set_back: Option<&SetBack>,
    messages: &Output,
) {
    warn_of_error(path, e, was_told, messages);
    if !was_told && !is_change_by_others(e) {
        advise(data.0, data.1, set_back, messages);
    }
}

/// Tells for which saved data this process has left the disks as they need them, and which others the
/// record can still have if the VM has not run. `set_back` are the UEFI variables that it can still name
/// then.
fn advise(
    last_state: Option<LastState>,
    others: Option<Others>,
    set_back: Option<&SetBack>,
    messages: &Output,
) {
    if let Some(last_state) = last_state {
        messages.message(&last_state.advice(others.is_some()));
    }
    if let Some(others) = others {
        others.warn(messages);
    }
    if let (Some(LastState::Given), Some(set_back)) = (last_state, set_back) {
        set_back.warn(messages);
    }
}

/// Whether the error means that somebody else has changed or replaced the record since this process has
/// read it. They can also have run the VM with these disks. Otherwise, the host has a problem.
fn is_change_by_others(e: &OwnershipError) -> bool {
    match e {
        OwnershipError::Store(StoreError::Io(_)) | OwnershipError::Unknown(_) => e.is_removed(),
        // This process could read it before, so it was correct then. A newer TiVisor can have written
        // it.
        OwnershipError::Store(StoreError::Record(_))
        | OwnershipError::Conflict
        | OwnershipError::Refused(_)
        | OwnershipError::WrongLock => true,
    }
}

/// The record stays as it is.
fn warn(path: &Path, reason: &dyn std::fmt::Display, messages: &Output) {
    warn_with(path, reason, IN_USE, messages);
}

/// The record could not be written, for this reason. `was_told` means that the thread for signals has
/// warned before. The user then only learns what is new: a second long text looks like a second
/// problem.
fn warn_of_error(path: &Path, e: &OwnershipError, was_told: bool, messages: &Output) {
    let is_change = is_change_by_others(e);
    match (was_told, e.is_removed()) {
        (false, false) => warn_with(path, e, IN_USE, messages),
        (false, true) => warn_with(path, e, REMOVED, messages),
        (true, false) if is_change => warn_with(path, e, CHANGED_LATER, messages),
        (true, true) => warn_with(path, e, REMOVED_LATER, messages),
        (true, false) => messages.message(&format!(
            "--ownership {path:?}: {e}, so the record can still say that the VM is in use"
        )),
    }
}

fn warn_with(path: &Path, reason: &dyn std::fmt::Display, follows: &str, messages: &Output) {
    messages.message(&format!(
        "warning: --ownership {path:?}: {reason}; {follows}"
    ));
}

#[derive(Default)]
enum Stage {
    /// There is no record, or the VM does not use it yet.
    #[default]
    Unused,
    /// The main thread writes that the VM is in use.
    Beginning,
    Running(InUse),
    /// The main thread writes the UEFI variables of the next VM. Nothing of the last one is left.
    Renewing,
    /// The main thread writes how the VM has ended. It has taken the content as soon as nothing of the
    /// VM is left.
    Ending(Option<InUse>),
    /// It has done that, or cannot do it any more. The lock stays until the process ends if something
    /// of the VM can be left.
    Over {
        _lock: Option<Started>,
    },
}

/// The record in this process, for the main thread and the one for signals. Nobody may drop the last
/// one of these before the process ends.
#[derive(Clone, Default)]
pub(super) struct Ownership(Arc<Shared>);

#[derive(Default)]
struct Shared {
    stage: Mutex<Stage>,
    changed: Condvar,
    /// The directory, as soon as the VM uses the record, and what [`SetBack`] needs.
    start: OnceLock<(PathBuf, Option<SetBack>)>,
    /// One of the two threads has told what the end of the VM means for the disks and the saved data:
    /// the main thread with the record written or not, or the one for signals, which did not wait any
    /// longer. The record can still be written after that. Nobody waits for anything with this lock.
    is_told: Mutex<bool>,
}

impl Ownership {
    fn lock(&self) -> MutexGuard<'_, Stage> {
        self.0.stage.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn set(&self, stage: Stage) -> Stage {
        let last = std::mem::replace(&mut *self.lock(), stage);
        self.0.changed.notify_all();
        last
    }

    /// From now on, [`Self::wait`] waits. [`Self::begin`] has to follow.
    ///
    /// Whoever calls this has the lock with which the end of the process is decided. Otherwise, the
    /// process could end while the record gets its new content, and the VM would look like one that has
    /// run.
    pub(super) fn announce(&self, ready: &Ready) {
        let start = (ready.path.clone(), ready.set_back.clone());
        let _ = self.0.start.set(start);
        self.set(Stage::Beginning);
    }

    /// See [`Ready::begin`]. [`Self::announce`] comes first.
    ///
    /// After an error, `fails` tells what follows. What it returns is kept until
    /// [`Self::is_in_use`] is false. With the lock of whoever ends the process, nobody can act between
    /// the two.
    pub(super) fn begin<T>(
        &self,
        ready: Ready,
        fails: impl FnOnce(&NotBegun) -> T,
    ) -> Result<(), String> {
        assert!(self.is_in_use(), "it was not announced");
        #[cfg(test)]
        tests::reach(tests::Moment::Begins);
        match ready.begin() {
            Ok(in_use) => {
                self.set(Stage::Running(in_use));
                Ok(())
            }
            Err(failure) => {
                let kept = fails(&failure);
                #[cfg(test)]
                tests::reach(tests::Moment::Fails);
                self.set(Stage::Unused);
                drop(kept);
                #[cfg(test)]
                tests::reach(tests::Moment::HasFailed);
                Err(failure.error)
            }
        }
    }

    /// What another process with the UEFI variables needs to know after a reset, and the generation with
    /// which the end has to compare the last one.
    pub(super) fn recorded(&self) -> Option<Recorded> {
        match &*self.lock() {
            Stage::Running(in_use) | Stage::Ending(Some(in_use)) => {
                let contents = in_use.started.record().contents();
                Some(Recorded {
                    owner: contents.owner.number,
                    generation: contents.generations.variables.clone(),
                })
            }
            _ => None,
        }
    }

    /// The message for the user if that process does not open the store for this record. `error` tells
    /// why.
    pub(super) fn refused_by_store(&self, error: &str, source: &str) -> String {
        match &*self.lock() {
            Stage::Running(in_use) => {
                let contents = in_use.started.record().contents();
                let error = hints::refused_by_store(error, contents, source, IsRunning(true));
                format!("--ownership {:?}: {error}", in_use.path)
            }
            _ => error.into(),
        }
    }

    /// Decides whether the next VM can use the variables that the process has found. This reads and
    /// writes nothing.
    pub(super) fn reopen(&self, found: FoundVariables) -> Result<ReopenedVariables, NotReopened> {
        let stage = self.lock();
        let Stage::Running(in_use) = &*stage else {
            return Err(NotReopened(NO_RECORD.into()));
        };
        let started = &in_use.started;
        let reopened = started.reopen_variables(found.candidate, found.store);
        reopened.map_err(|refused| {
            let (refusal, request) = *refused;
            let contents = started.record().contents();
            let error = hints::after_reset(&refusal, &request, contents, &found.source);
            NotReopened(format!("--ownership {:?}: {error}", in_use.path))
        })
    }

    /// Takes the record for [`Self::renew`], which has to follow.
    ///
    /// Whoever calls this has the lock with which the end of the process is decided, as for
    /// [`Self::announce`].
    pub(super) fn announce_renewal(&self) -> Option<Renewal> {
        let mut stage = self.lock();
        match std::mem::replace(&mut *stage, Stage::Renewing) {
            Stage::Running(in_use) => Some(Renewal(in_use)),
            other => {
                *stage = other;
                None
            }
        }
    }

    /// Writes which UEFI variables the next VM uses. The record still says that the VM is in use, also
    /// after an error.
    ///
    /// `fails` gets the message for an error, and whether somebody else has changed the record. They can
    /// have run the VM, so nobody may be told then which saved data fit to the disks. As for
    /// [`Self::begin`], what it returns is kept until the stage tells the error.
    pub(super) fn renew<T>(
        &self,
        renewal: Renewal,
        reopened: ReopenedVariables,
        prepared: Generation,
        fails: impl FnOnce(String, bool) -> T,
    ) -> Result<(), ()> {
        let Renewal(mut in_use) = renewal;
        #[cfg(test)]
        tests::reach(tests::Moment::Renews);
        // The end sets another one.
        let deadline = Instant::now() + limit(RENEWAL_TIMEOUT);
        in_use.store = in_use.store.with_deadline(deadline);
        let (started, store) = (&mut in_use.started, &in_use.store);
        let Err(e) = started.renew_variables(store, reopened, prepared) else {
            self.set(Stage::Running(in_use));
            return Ok(());
        };
        let path = &in_use.path;
        let is_mistake = matches!(e, OwnershipError::Refused(Refusal::WrongVariables(_)));
        let is_by_others = is_change_by_others(&e) && !is_mistake;
        let error = match (is_by_others, e.is_removed(), self.is_told()) {
            (true, false, false) => format!("{e}; {CHANGED}"),
            (true, false, true) => format!("{e}; {CHANGED_LATER}"),
            (true, true, false) => format!("{e}; {REMOVED}"),
            (true, true, true) => format!("{e}; {REMOVED_LATER}"),
            (false, ..) => e.to_string(),
        };
        let kept = fails(format!("--ownership {path:?}: {error}"), is_by_others);
        // Otherwise, the end tells what follows for the record and the saved data.
        self.set(match is_by_others {
            true => Stage::Over {
                _lock: Some(in_use.started),
            },
            false => Stage::Running(in_use),
        });
        drop(kept);
        Err(())
    }

    /// Writes how the VM has ended. `wait` waits until nothing of the VM is left, but only until the
    /// deadline, and returns the last generation of its UEFI variables if it keeps them. Both functions
    /// are only called if there is a record. The main thread does this once, after the last VM has
    /// ended.
    ///
    /// The lock stays until the process ends if the VM has failed, if something of it is left, or if
    /// any of this panics: another VM with the same disks could otherwise start too early. If only
    /// something is left, the user learns which saved data the disks still fit to, as from
    /// [`Self::warn_in_use`]: whatever is left has not changed the disks since a save, or since the
    /// start of a VM that has done nothing.
    pub(super) fn end(
        &self,
        wait: impl FnOnce(End, Instant) -> Result<Option<Generation>, String>,
        end: impl FnOnce() -> End,
        messages: &Output,
    ) {
        let (path, is_restore, if_not_run) = {
            let mut stage = self.lock();
            let in_use = match std::mem::take(&mut *stage) {
                Stage::Running(in_use) => in_use,
                other => {
                    *stage = other;
                    return;
                }
            };
            let start = (in_use.path.clone(), in_use.is_restore, in_use.if_not_run);
            *stage = Stage::Ending(Some(in_use));
            start
        };
        let deadline = Instant::now() + patience();
        let end = end();
        const HAS_FAILED: &str = "the VM has ended with an error";
        let last = match end {
            End::Failed(_) => Err(HAS_FAILED.into()),
            End::Incomplete => Err(
                "the guest has turned the power off, but a part of the VM did not \
                                    end in time"
                    .into(),
            ),
            // Only if the record can become as before. Otherwise, this is as every other error.
            End::FailedBeforeRun(_) => wait(end, deadline).and_then(|last| {
                let stage = self.lock();
                let goes_back = matches!(&*stage, Stage::Ending(Some(in_use))
                    if in_use.goes_back(end, last.as_ref()));
                goes_back.then_some(last).ok_or(HAS_FAILED.into())
            }),
            _ => wait(end, deadline),
        };
        let variables = match last {
            Ok(variables) => variables,
            Err(reason) => {
                self.leave_in_use(
                    &path,
                    &reason,
                    end.data_for_disks(is_restore, if_not_run),
                    messages,
                );
                return;
            }
        };
        let Stage::Ending(Some(in_use)) = self.set(Stage::Ending(None)) else {
            unreachable!("only this thread changes the stage");
        };
        let lock = in_use.end(end, variables, deadline, &self.0.is_told, messages);
        self.set(Stage::Over { _lock: lock });
    }

    /// The record still says that the VM is in use, for this reason. `data` are from
    /// [`End::data_for_disks`].
    fn leave_in_use(
        &self,
        path: &Path,
        reason: &str,
        data: (Option<LastState>, Option<Others>),
        messages: &Output,
    ) {
        let is_told = &self.0.is_told;
        let mut is_told = is_told.lock().unwrap_or_else(PoisonError::into_inner);
        if std::mem::replace(&mut *is_told, true) {
            messages.message(&format!(
                "--ownership {path:?}: {reason}, so the record still says that the VM is in use"
            ));
        } else {
            warn(path, &reason, messages);
            let set_back = self
                .0
                .start
                .get()
                .and_then(|(_, set_back)| set_back.as_ref());
            advise(data.0, data.1, set_back, messages);
        }
        drop(is_told);
        self.give_up();
    }

    /// Nobody writes anything any more, for example because the main thread has panicked. The lock
    /// stays.
    pub(super) fn give_up(&self) {
        let mut stage = self.lock();
        let lock = match std::mem::take(&mut *stage) {
            Stage::Running(in_use) | Stage::Ending(Some(in_use)) => Some(in_use.started),
            Stage::Over { _lock } => _lock,
            // The panic has dropped it. Nothing of the VM is there yet, or any more.
            Stage::Unused | Stage::Beginning | Stage::Renewing | Stage::Ending(None) => None,
        };
        *stage = Stage::Over { _lock: lock };
        drop(stage);
        self.0.changed.notify_all();
    }

    /// Whether the main thread writes how the VM has ended.
    pub(super) fn is_ending(&self) -> bool {
        matches!(*self.lock(), Stage::Ending(_))
    }

    /// Whether no VM has come to the record, if there is one.
    pub(super) fn is_unused(&self) -> bool {
        matches!(*self.lock(), Stage::Unused)
    }

    /// Whether [`Self::wait`] would wait.
    pub(super) fn is_in_use(&self) -> bool {
        is_in_use(&self.lock())
    }

    /// Whether one of the two threads has told what the end of the VM means.
    pub(super) fn is_told(&self) -> bool {
        let is_told = &self.0.is_told;
        *is_told.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Waits until the main thread has written how the VM has ended, but only as long as that may
    /// take.
    pub(super) fn wait(&self) {
        let is_in_use = |stage: &mut Stage| is_in_use(stage);
        let changed = &self.0.changed;
        let result = changed.wait_timeout_while(self.lock(), patience(), is_in_use);
        drop(result.unwrap_or_else(PoisonError::into_inner));
    }

    /// Tells the user what follows if the process ends although the main thread has not written how the
    /// VM has ended. Only if [`Self::is_in_use`] is still true after [`Self::wait`], which has then taken
    /// too long. The other arguments tell which saved data the disks still fit to, and which others the
    /// record can still have. Nothing if the main thread has told how it went in the meantime.
    pub(super) fn warn_in_use(
        &self,
        last_state: Option<LastState>,
        others: Option<Others>,
        messages: &Output,
    ) {
        let Some((path, set_back)) = self.0.start.get() else {
            return;
        };
        #[cfg(test)]
        tests::reach(tests::Moment::Warns);
        let is_told = &self.0.is_told;
        let mut is_told = is_told.lock().unwrap_or_else(PoisonError::into_inner);
        if std::mem::replace(&mut *is_told, true) {
            return;
        }
        let reason = "the process ends before the record says how the VM has ended";
        warn(path, &reason, messages);
        advise(last_state, others, set_back.as_ref(), messages);
    }
}

/// Nobody can get here without one.
pub(super) const NO_RECORD: &str = "TiVisor has a defect: a VM with UEFI variables has no record";

/// How long the threads wait at the end.
pub(super) fn patience() -> Duration {
    #[cfg(test)]
    if let Some(timeout) = super::defects::end::record_timeout() {
        return timeout;
    }
    limit(END_TIMEOUT)
}

fn is_in_use(stage: &Stage) -> bool {
    match stage {
        Stage::Beginning | Stage::Running(_) | Stage::Renewing | Stage::Ending(_) => true,
        Stage::Unused | Stage::Over { .. } => false,
    }
}

/// What the user has to do because of this error at the start of the process, if the host does not
/// support Landlock. The record needs files after the start, and only Landlock limits which ones.
pub(super) fn needs_landlock(directory: &Path, error: &io::Error) -> String {
    format!(
        "--ownership {directory:?} needs Landlock, which this host does not support ({error}): the \
         process has to write files while the guest runs, and without Landlock, a guest that takes it \
         over could change every file of this user\nhint: use a kernel with Landlock, or leave \
         --ownership out. With --isolation off, the VM starts, but then nothing protects the files of \
         the host, and the process is not limited in its system calls either"
    )
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::fs;
    use std::io::Read;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::rc::Rc;

    use tivisor::host::Host;
    use tivisor::machine::Machine;
    use tivisor::ownership::{
        Contents, GenerationNumber, Owner, Record, RecordStore, StoreId, Usage,
    };

    use super::super::defects::prepared::config;
    use super::super::end::{self, Cause, Interruption, Outcome};
    use super::*;
    use crate::output::{Format, Line};

    type Hook = Box<dyn FnOnce()>;

    /// When another thread can act while the main thread writes that the VM is in use.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum Moment {
        /// Nothing is written yet.
        Begins,
        /// That was not possible, but the stage does not tell it yet.
        Fails,
        /// The stage tells it.
        HasFailed,
        /// The UEFI variables after a reset are not written yet.
        Renews,
        /// The thread for signals is about to warn.
        Warns,
    }

    thread_local! {
        static HOOK: Cell<Option<(Moment, Hook)>> = const { Cell::new(None) };
    }

    pub(super) fn reach(moment: Moment) {
        match HOOK.take() {
            Some((wanted, hook)) if wanted == moment => hook(),
            hook => HOOK.set(hook),
        }
    }

    /// All messages. There has to be one.
    fn read(messages: &Output, mut reader: io::PipeReader) -> String {
        messages.finish(Duration::from_secs(10));
        let mut text = [0; 1 << 16];
        let length = reader.read(&mut text).unwrap();
        String::from_utf8_lossy(&text[..length]).into()
    }

    /// A VM that is in use.
    struct Vm(PathBuf, Ownership, Output);

    impl Vm {
        fn new(name: &str) -> Self {
            let (vm, ready) = Self::prepared(name);
            vm.begin(ready);
            vm
        }

        fn begin(&self, ready: Ready) {
            assert!(!self.1.is_in_use());
            self.1.announce(&ready);
            assert!(self.1.is_in_use());
            self.1.begin(ready, |_| ()).unwrap();
            self.is(Usage::InUse, true);
        }

        /// It does not use its record yet.
        fn prepared(name: &str) -> (Self, Ready) {
            let (vm, ready, _) = Self::prepared_after(name, Usage::Stopped);
            (vm, ready)
        }

        /// The same if this was the last use, and with the messages.
        fn prepared_after(name: &str, usage: Usage) -> (Self, Ready, io::PipeReader) {
            Self::prepared_with(name, usage, Claim::Continues, None, None)
        }

        /// The same for a VM that is restored from the saved data with its last state.
        fn restored(name: &str) -> (Self, Ready, io::PipeReader) {
            let saved = SavedId::random().unwrap();
            Self::prepared_with(
                name,
                Usage::Stopped,
                Claim::Continues,
                Some(saved),
                Some(saved),
            )
        }

        fn prepared_with(
            name: &str,
            usage: Usage,
            claim: Claim,
            saved_state: Option<SavedId>,
            given: Option<SavedId>,
        ) -> (Self, Ready, io::PipeReader) {
            Self::prepared_from(name, usage, claim, saved_state, given, None)
        }

        /// The same for one that keeps its UEFI variables. The record, the store and the saved data have
        /// the generation 7, and a restore with another claim creates 8.
        fn restored_with_variables(name: &str, claim: Claim) -> (Self, Ready, io::PipeReader) {
            let SetBack { prepared, before } = set_back();
            let before = before.unwrap();
            let id = Some(SavedId::random().unwrap());
            let usage = Usage::Stopped;
            let variables = Some(before.clone());
            let (vm, mut ready, reader) =
                Self::prepared_from(name, usage, claim, id, id, variables);
            let creates = ready.creates_variables().unwrap();
            assert_eq!(creates, claim != Claim::Continues);
            let used = if creates { prepared } else { before };
            ready.set_variables(used).unwrap();
            (vm, ready, reader)
        }

        fn prepared_from(
            name: &str,
            usage: Usage,
            claim: Claim,
            saved_state: Option<SavedId>,
            given: Option<SavedId>,
            variables: Option<Generation>,
        ) -> (Self, Ready, io::PipeReader) {
            let name = format!("tivisor-ownership-{}-{name}", std::process::id());
            let path = std::env::temp_dir().join(name);
            fs::create_dir(&path).unwrap();
            let contents = Contents {
                owner: Owner {
                    host: HostId::of_this_host().unwrap(),
                    number: 1,
                },
                generations: Generations {
                    variables: variables.clone(),
                    tpm: None,
                },
                variables_chosen: false,
                usage,
                generation_id: [7; 16],
                rollback: None,
                saved_state,
            };
            let store = FileStore::open(&path).unwrap();
            store
                .replace(None, &Record::new(contents).unwrap())
                .unwrap();
            let (reader, writer) = io::pipe().unwrap();
            let messages = Output::new(writer, Format::Raw, Line::default(), None).unwrap();
            let arguments = Arguments {
                keeps_variables: variables.is_some(),
                directory: path.clone(),
                claim,
            };
            let found = variables.map(|variables| FoundVariables {
                candidate: Some(variables.clone()),
                is_from_restore: false,
                store: VariableStore::default().with_saved(variables),
                source: String::new(),
            });
            let restored = given.map(|id| RestoredFrom {
                id,
                keeps_generation_id: false,
            });
            let ready = arguments
                .open()
                .unwrap()
                .read()
                .unwrap()
                .prepare(restored, found)
                .unwrap();
            let _ = ready.warn(&messages);
            (Self(path, Ownership::default(), messages), ready, reader)
        }

        /// All messages. There has to be one.
        fn messages(&self, reader: io::PipeReader) -> String {
            read(&self.2, reader)
        }

        fn contents(&self) -> Contents {
            let store = FileStore::open(&self.0).unwrap();
            store.read().unwrap().unwrap().contents().clone()
        }

        /// Somebody else changes the record.
        fn change(&self, change: impl FnOnce(&mut Contents)) {
            let store = FileStore::open(&self.0).unwrap();
            let last = store.read().unwrap().unwrap();
            let mut contents = last.contents().clone();
            change(&mut contents);
            let next = Record::new(contents).unwrap();
            store.replace(Some(last.revision()), &next).unwrap();
        }

        /// From now on, nobody can write the record.
        fn block(&self) {
            fs::create_dir(self.0.join("record.new")).unwrap();
        }

        /// What another process finds.
        #[track_caller]
        fn is(&self, usage: Usage, is_locked: bool) {
            let store = FileStore::open(&self.0).unwrap();
            let record = store.read().unwrap().unwrap();
            assert_eq!(record.contents().usage, usage);
            assert_eq!(store.lock().is_err(), is_locked);
        }
    }

    impl Drop for Vm {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// The VM does not run, so its saved data must stay as useful as they are.
    #[test]
    fn a_vm_that_has_to_end_does_not_use_its_record() {
        for is_decided in [true, false] {
            let (vm, ready) = Vm::prepared(&format!("ends-{is_decided}"));
            let before = fs::read(vm.0.join("record")).unwrap();
            let mut interruption = Interruption::default();
            interruption.ownership = vm.1.clone();
            interruption.cause = Some(Cause::Signal(libc::SIGTERM));
            if is_decided {
                interruption.decide(Outcome::not_created("a test"));
            }
            let ready = Mutex::new(Some(ready));
            let result = end::begin_record(&Mutex::new(interruption), &ready, &vm.2);
            // With its lock, until nothing of the VM is left.
            assert!(ready.lock().unwrap().is_some());
            vm.is(Usage::Stopped, true);
            drop(ready);
            assert_eq!(result.is_err(), is_decided);
            assert_eq!(fs::read(vm.0.join("record")).unwrap(), before);
            assert!(!vm.1.is_in_use());
        }
    }

    /// The user was warned about saved data, but the VM has not run.
    #[test]
    fn an_early_end_tells_that_saved_data_are_still_usable() {
        let machine = Machine::new(Host::open().unwrap(), config()).unwrap();
        for cause in [Cause::Terminate, Cause::Signal(libc::SIGTERM)] {
            for is_hurried in [false, true] {
                let name = format!("early-{cause:?}-{is_hurried}");
                let (vm, ready, reader) = Vm::prepared_after(&name, Usage::InUse);
                let mut interruption = Interruption::default();
                interruption.ownership = vm.1.clone();
                interruption.machine = Some(machine.handle());
                interruption.if_not_run = Some(IfNotRun::StillUsable);
                interruption.cause = Some(cause);
                let ready = Mutex::new(Some(ready));
                let interruption = Mutex::new(interruption);
                end::begin_record(&interruption, &ready, &vm.2).unwrap();
                let mut interruption = interruption.into_inner().unwrap();
                if is_hurried {
                    // The process can end before the main thread says anything.
                    assert!(interruption.signal(libc::SIGINT, &vm.2));
                    vm.2.message("ends now");
                }
                // The main thread does this after the VM.
                interruption.tell_if_not_run(&vm.2);
                vm.2.message("the end");
                let messages = vm.messages(reader);
                let count = messages.matches(STILL_USABLE).count();
                assert_eq!(count, 1, "{messages}");
                let (before, _) = messages.split_once("ends now").unwrap_or((&messages, ""));
                assert!(before.contains(STILL_USABLE), "{messages}");
            }
        }
    }

    /// With the record in use, or after an error, the message would perhaps not be true.
    #[test]
    fn a_signal_does_not_tell_that_saved_data_are_still_usable_too_late() {
        let machine = Machine::new(Host::open().unwrap(), config()).unwrap();
        for (is_changed, cause) in [
            (false, Cause::Signal(libc::SIGTERM)),
            (false, Cause::Terminate),
            (true, Cause::Signal(libc::SIGTERM)),
            (true, Cause::Terminate),
        ] {
            let name = format!("late-{is_changed}-{cause:?}");
            let (vm, ready, reader) = Vm::prepared_after(&name, Usage::InUse);
            if is_changed {
                vm.change(|contents| contents.generation_id = [8; 16]);
            }
            let mut interruption = Interruption::default();
            interruption.ownership = vm.1.clone();
            interruption.machine = Some(machine.handle());
            interruption.if_not_run = Some(IfNotRun::StillUsable);
            let ready = Mutex::new(Some(ready));
            let interruption = Mutex::new(interruption);
            let result = end::begin_record(&interruption, &ready, &vm.2);
            assert_eq!(result.is_err(), is_changed);
            let mut interruption = interruption.into_inner().unwrap();
            interruption.cause = Some(cause);
            assert!(interruption.signal(libc::SIGINT, &vm.2));
            vm.2.message("the end");
            let messages = vm.messages(reader);
            assert!(!messages.contains(STILL_USABLE), "{messages}");
        }
    }

    /// The process ends before the main thread can report the error. Somebody else has changed the
    /// record, so nobody knows whether they have used the saved data.
    #[test]
    fn a_signal_right_after_the_record_was_refused_does_not_call_saved_data_usable() {
        let machine = Machine::new(Host::open().unwrap(), config()).unwrap();
        let id = SavedId::random().unwrap();
        for text in [
            IfNotRun::StillUsable,
            IfNotRun::OthersAreLast(Others::of_restore(id)),
        ] {
            for cause in [Cause::Signal(libc::SIGTERM), Cause::Terminate] {
                let name = format!("refused-{text:?}-{cause:?}").replace(' ', "");
                let (vm, ready, reader) = Vm::prepared_after(&name, Usage::InUse);
                vm.change(|contents| contents.generation_id = [8; 16]);
                let mut interruption = Interruption::default();
                interruption.ownership = vm.1.clone();
                interruption.machine = Some(machine.handle());
                interruption.if_not_run = Some(text);
                let interruption = Arc::new(Mutex::new(interruption));
                let (shared, messages) = (Arc::clone(&interruption), vm.2.clone());
                let act = move || {
                    let mut shared = shared.lock().unwrap();
                    shared.cause = Some(cause);
                    assert!(shared.signal(libc::SIGINT, &messages));
                    messages.message("ends now");
                };
                HOOK.set(Some((Moment::HasFailed, Box::new(act))));
                let ready = Mutex::new(Some(ready));
                end::begin_record(&interruption, &ready, &vm.2).unwrap_err();
                let messages = vm.messages(reader);
                assert!(messages.contains("ends now"), "{messages}");
                assert!(
                    !messages.contains("this attempt has not run the guest"),
                    "{messages}"
                );
            }
        }
    }

    /// The record cannot be written, and at the same time, a second signal ends the process. Whichever
    /// thread is first, the user learns once which saved data may not fit to the disks.
    #[test]
    fn a_signal_at_any_moment_of_a_failure_does_not_hide_which_saved_data_may_not_fit() {
        let machine = Machine::new(Host::open().unwrap(), config()).unwrap();
        for moment in [Moment::Begins, Moment::Fails, Moment::HasFailed] {
            for is_late in [false, true] {
                for cause in [Cause::Signal(libc::SIGTERM), Cause::Terminate] {
                    let other = SavedId::random().unwrap();
                    let name = format!("both-{moment:?}-{is_late}-{cause:?}");
                    let (vm, ready, reader) = Vm::prepared_with(
                        &name,
                        Usage::Stopped,
                        Claim::RolledBack(Rollback::ALL),
                        Some(other),
                        Some(SavedId::random().unwrap()),
                    );
                    vm.block();
                    let mut interruption = Interruption::default();
                    interruption.ownership = vm.1.clone();
                    interruption.machine = Some(machine.handle());
                    interruption.if_not_run = ready.if_not_run;
                    interruption.is_restored = true;
                    let interruption = Arc::new(Mutex::new(interruption));
                    // What the thread for signals does.
                    let (shared, messages) = (Arc::clone(&interruption), vm.2.clone());
                    let decide = move || {
                        // The main thread can have the lock, and then this thread is later.
                        let Ok(mut shared) = shared.try_lock() else {
                            return false;
                        };
                        shared.cause = Some(cause);
                        assert!(shared.signal(libc::SIGINT, &messages));
                        true
                    };
                    let (shared, messages) = (Arc::clone(&interruption), vm.2.clone());
                    let warn = move || end::warn_about_record(&shared, &messages);
                    let is_decided = Rc::new(Cell::new(false));
                    let (for_hook, decides, warns) =
                        (Rc::clone(&is_decided), decide.clone(), warn.clone());
                    let act = move || {
                        for_hook.set(decides());
                        if for_hook.get() && is_late {
                            // The main thread has taken too long.
                            warns();
                        }
                    };
                    HOOK.set(Some((moment, Box::new(act))));
                    let ready = Mutex::new(Some(ready));
                    let error = end::begin_record(&interruption, &ready, &vm.2).unwrap_err();
                    if !is_decided.get() {
                        assert!(decide());
                    }
                    if !(is_decided.get() && is_late) {
                        warn();
                    }
                    // The main thread only reports the error if nothing was decided.
                    assert!(interruption.lock().unwrap().is_over());
                    assert!(error.contains(&if_set_back(other, true)), "{error}");
                    vm.2.message("the end");
                    let text = vm.messages(reader);
                    let count = text.matches(&if_set_back(other, true)).count();
                    assert_eq!(count, 1, "{name}: {text}");
                    // The record is as before, so a warning that says something else is taken back.
                    let was_wrong = is_decided.get() && is_late && moment == Moment::Begins;
                    let count = text.matches(IN_USE).count();
                    assert_eq!(count, usize::from(was_wrong), "{name}: {text}");
                    if was_wrong {
                        let (_, after) = text.split_once(IN_USE).unwrap();
                        assert_eq!(after.matches(STILL_USABLE).count(), 1, "{name}: {text}");
                        assert!(!after.contains("warning: --ownership"), "{name}: {text}");
                    }
                }
            }
        }
    }

    /// The thread for signals has warned, and told for which saved data the disks are right. Then the
    /// main thread learns that somebody else has changed the record: they can have run the VM.
    #[test]
    fn a_change_by_others_takes_the_advice_before_back() {
        let machine = Machine::new(Host::open().unwrap(), config()).unwrap();
        for is_ending in [false, true] {
            for is_removed in [false, true] {
                let name = format!("others-late-{is_ending}-{is_removed}");
                let given = SavedId::random().unwrap();
                let (vm, ready, reader) = Vm::prepared_with(
                    &name,
                    Usage::Stopped,
                    Claim::Continues,
                    Some(given),
                    Some(given),
                );
                let mut interruption = Interruption::default();
                interruption.ownership = vm.1.clone();
                interruption.machine = Some(machine.handle());
                interruption.if_not_run = ready.if_not_run;
                interruption.is_restored = true;
                let interruption = Arc::new(Mutex::new(interruption));
                let path = vm.0.join("record");
                let change = |vm: &Vm| match is_removed {
                    true => fs::remove_file(&path).unwrap(),
                    false => vm.change(|contents| contents.generation_id = [8; 16]),
                };
                let (shared, messages) = (Arc::clone(&interruption), vm.2.clone());
                let ends_now = move || {
                    let mut interruption = shared.lock().unwrap();
                    interruption.cause = Some(Cause::Signal(libc::SIGTERM));
                    assert!(interruption.signal(libc::SIGINT, &messages));
                    drop(interruption);
                    end::warn_about_record(&shared, &messages);
                };
                let ready = Mutex::new(Some(ready));
                if is_ending {
                    end::begin_record(&interruption, &ready, &vm.2).unwrap();
                    change(&vm);
                    let wait = |_, _| {
                        ends_now();
                        Ok(None)
                    };
                    vm.1.end(wait, || End::NotRun, &vm.2);
                } else {
                    change(&vm);
                    HOOK.set(Some((Moment::Begins, Box::new(ends_now))));
                    end::begin_record(&interruption, &ready, &vm.2).unwrap_err();
                }
                vm.2.message("the end");
                let text = vm.messages(reader);
                let expected = if is_removed {
                    REMOVED_LATER
                } else {
                    CHANGED_LATER
                };
                let (before, after) = text.split_once(expected).expect(&text);
                assert!(is_advised(before, Some(LastState::Given), false), "{text}");
                assert!(!text.contains(REMOVED), "{text}");
                assert_eq!(text.matches(IN_USE).count(), 1, "{text}");
                for wrong in [STILL_USABLE, DISKS_FIT, "rolled-back"] {
                    assert!(!after.contains(wrong), "{text}");
                }
            }
        }
    }

    /// It was decided how the process ends while the main thread writes that the VM is in use, so nobody
    /// reports the error of the main thread. Also if the thread for signals has warned before.
    #[test]
    fn a_record_that_cannot_be_written_during_the_end_is_told_once() {
        for has_warned in [false, true] {
            for (n, (error, is_change)) in errors().into_iter().enumerate() {
                let is_unknown = matches!(error, OwnershipError::Unknown(_));
                let is_removed = error.is_removed();
                let given = SavedId::random().unwrap();
                let (vm, ready, reader) = Vm::prepared_with(
                    &format!("during-the-end-{n}-{has_warned}"),
                    Usage::Stopped,
                    Claim::Continues,
                    Some(given),
                    Some(given),
                );
                let mut interruption = Interruption::default();
                interruption.ownership = vm.1.clone();
                interruption.is_restored = true;
                interruption.if_not_run = Some(IfNotRun::StillUsable);
                vm.1.announce(&ready);
                interruption.decide(Outcome::not_created("a test"));
                let interruption = Mutex::new(interruption);
                if has_warned {
                    end::warn_about_record(&interruption, &vm.2);
                }
                vm.2.message("the write fails");
                let failure = NotBegun::new("d".into(), error, None, None);
                interruption.lock().unwrap().not_begun(&failure, &vm.2);
                vm.2.message("the end");
                let text = vm.messages(reader);
                let (_, after) = text.split_once("the write fails").unwrap();
                let expected = match (is_unknown, is_change, is_removed) {
                    (_, true, true) if has_warned => REMOVED_LATER,
                    (_, true, true) => REMOVED,
                    (_, true, false) if has_warned => CHANGED_LATER,
                    (_, true, false) => CHANGED,
                    (true, false, _) if has_warned => STILL_IN_USE,
                    (true, false, _) => IN_USE,
                    (false, false, _) => STILL_USABLE,
                };
                for one in [
                    REMOVED_LATER,
                    REMOVED,
                    CHANGED_LATER,
                    CHANGED,
                    STILL_IN_USE,
                    IN_USE,
                    STILL_USABLE,
                    DISKS_FIT,
                ] {
                    let count = after.matches(one).count();
                    assert_eq!(count, usize::from(one == expected), "{one}: {text}");
                }
            }
        }
    }

    /// Otherwise the main thread could fail in between, and would not know that it has to take something
    /// back.
    #[test]
    fn nothing_happens_between_the_decision_to_warn_and_the_warning() {
        let vm = Vm::new("warns");
        let mut interruption = Interruption::default();
        interruption.ownership = vm.1.clone();
        let interruption = Arc::new(Mutex::new(interruption));
        let is_locked = Rc::new(Cell::new(false));
        let (shared, for_hook) = (Arc::clone(&interruption), Rc::clone(&is_locked));
        let act = move || for_hook.set(shared.try_lock().is_err());
        HOOK.set(Some((Moment::Warns, Box::new(act))));
        end::warn_about_record(&interruption, &vm.2);
        assert!(is_locked.get());
        assert!(vm.1.is_told());
    }

    /// The thread for signals has waited long enough and has warned, and then the main thread can write
    /// the record after all, before the process ends. The user learns once which saved data fit.
    #[test]
    fn a_record_that_is_written_too_late_does_not_repeat_which_saved_data_fit() {
        let machine = Machine::new(Host::open().unwrap(), config()).unwrap();
        let cases = [Some(true), Some(false), None]
            .into_iter()
            .flat_map(|others| [(others, "beginning"), (others, "ending"), (others, "never")])
            .flat_map(|(others, late)| [(others, late, false), (others, late, true)]);
        // Whether other saved data are the last ones, when the signal ends the process, and whether the
        // record cannot be set back.
        for (others, late, is_blocked) in cases {
            let name = format!("too-late-{others:?}-{late}-{is_blocked}");
            let given = SavedId::random().unwrap();
            let other = SavedId::random().unwrap();
            let (usage, claim, saved) = match others {
                Some(true) => (
                    Usage::Stopped,
                    Claim::RolledBack(Rollback::ALL),
                    Some(other),
                ),
                Some(false) => (Usage::Stopped, Claim::Continues, Some(given)),
                // The warning about saved data, which only `tivisor run` has.
                None => (Usage::InUse, Claim::Continues, None),
            };
            let is_restore = others.is_some();
            let (vm, ready, reader) =
                Vm::prepared_with(&name, usage, claim, saved, is_restore.then_some(given));
            let before = vm.contents();
            let mut interruption = Interruption::default();
            interruption.ownership = vm.1.clone();
            interruption.machine = Some(machine.handle());
            interruption.if_not_run = ready.if_not_run;
            interruption.is_restored = is_restore;
            let interruption = Arc::new(Mutex::new(interruption));
            let (shared, messages) = (Arc::clone(&interruption), vm.2.clone());
            let ends_now = move || {
                let mut interruption = shared.lock().unwrap();
                interruption.cause = Some(Cause::Signal(libc::SIGTERM));
                assert!(interruption.signal(libc::SIGINT, &messages));
                drop(interruption);
                end::warn_about_record(&shared, &messages);
            };
            if late == "beginning" {
                HOOK.set(Some((Moment::Begins, Box::new(ends_now.clone()))));
            }
            let ready = Mutex::new(Some(ready));
            end::begin_record(&interruption, &ready, &vm.2).unwrap();
            vm.is(Usage::InUse, true);
            if is_blocked {
                vm.block();
            }
            let wait = |_, _| {
                if late == "ending" {
                    ends_now();
                }
                Ok(None)
            };
            vm.1.end(wait, || End::NotRun, &vm.2);
            // Nothing follows if the main thread was first.
            vm.1.warn_in_use(Some(LastState::Given), None, &vm.2);
            vm.2.message("the end");
            let text = vm.messages(reader);
            if is_blocked {
                vm.is(Usage::InUse, true);
            } else {
                assert_eq!(vm.contents(), before);
            }

            let is_late = late != "never";
            let count = |part: &str| text.matches(part).count();
            let is_other = others == Some(true);
            let told = count(&if_set_back(other, true));
            assert_eq!(told, usize::from(is_other), "{name}: {text}");
            let fits = is_restore && (is_late || is_blocked);
            let expected = fits.then_some(LastState::Given);
            assert!(is_advised(&text, expected, is_other), "{name}: {text}");
            // The second thread only tells what is new.
            let warnings = usize::from(is_late || is_blocked);
            assert_eq!(count(IN_USE), warnings, "{name}: {text}");
            let still = usize::from(is_late && is_blocked);
            assert_eq!(count(STILL_IN_USE), still, "{name}: {text}");
            // After a warning, always. Otherwise only if there was one at the start.
            let is_usable = !is_blocked && (is_late || others.is_none());
            assert_eq!(
                count(STILL_USABLE),
                usize::from(is_usable),
                "{name}: {text}"
            );
            if let Some(position) = text.find(STILL_USABLE)
                && is_late
            {
                assert!(text.find(IN_USE).unwrap() < position, "{name}: {text}");
            }
        }
    }

    /// The same for a VM that has run or was saved. Without this, the user would only know that the
    /// record can say that the VM is in use.
    #[test]
    fn a_record_that_is_written_too_late_is_told() {
        let id = SavedId::random().unwrap();
        for end in [
            End::OnlySaved(id),
            End::Stopped(Some(id)),
            End::Stopped(None),
        ] {
            for (is_late, is_blocked) in [(false, false), (true, false), (true, true)] {
                let name = format!("stopped-late-{end:?}-{is_late}-{is_blocked}").replace(' ', "");
                let (vm, ready, reader) = Vm::prepared_after(&name, Usage::Stopped);
                vm.begin(ready);
                let (last_state, others) = end.data_for_disks(false, None);
                let wait = |_, _| {
                    if is_late {
                        vm.1.warn_in_use(last_state, others, &vm.2);
                    }
                    if is_blocked {
                        vm.block();
                    }
                    Ok(None)
                };
                vm.1.end(wait, || end, &vm.2);
                vm.2.message("the end");
                let text = vm.messages(reader);
                let stopped = "the record says after all that the VM was stopped";
                let count = text.matches(stopped).count();
                assert_eq!(count, usize::from(is_late && !is_blocked), "{text}");
                let saved =
                    format!("{stopped}, and that the saved data with the ID {id} have its last");
                let has_saved = is_late && !is_blocked && last_state.is_some();
                assert_eq!(text.contains(&saved), has_saved, "{text}");
                let expected = last_state.filter(|_| is_late);
                assert!(is_advised(&text, expected, false), "{text}");
                assert_eq!(text.matches(IN_USE).count(), usize::from(is_late), "{text}");
                let still = usize::from(is_late && is_blocked);
                assert_eq!(text.matches(STILL_IN_USE).count(), still, "{text}");
            }
        }
    }

    /// Something of the VM is left, so nobody writes the record. Whichever thread is first, there is one
    /// warning, and the user learns once which saved data fit to the disks.
    #[test]
    fn what_is_left_does_not_hide_which_saved_data_fit() {
        let id = SavedId::random().unwrap();
        let other = SavedId::random().unwrap();
        for (end, last_state) in [
            (End::NotRun, Some(LastState::Given)),
            (End::OnlySaved(id), Some(LastState::Saved(id))),
            (End::FailedAfterSave(id), Some(LastState::Saved(id))),
            (End::Stopped(Some(id)), Some(LastState::Saved(id))),
            (End::Stopped(None), None),
            (End::Incomplete, None),
            (End::NothingRan(id), Some(LastState::NothingRan(id))),
            (End::FailedBeforeRun(id), Some(LastState::NothingRan(id))),
            (End::Failed(None), None),
            (
                End::Failed(Some(LastState::Saved(id))),
                Some(LastState::Saved(id)),
            ),
            (
                End::Failed(Some(LastState::NothingRan(id))),
                Some(LastState::NothingRan(id)),
            ),
        ] {
            for is_late in [false, true] {
                let name = format!("left-{end:?}-{is_late}").replace([' ', '\n'], "");
                let (vm, ready, reader) = Vm::prepared_with(
                    &name,
                    Usage::Stopped,
                    Claim::RolledBack(Rollback::ALL),
                    Some(other),
                    Some(SavedId::random().unwrap()),
                );
                let (_, others) = end.data_for_disks(true, ready.if_not_run);
                vm.begin(ready);
                let warn = || vm.1.warn_in_use(last_state, others, &vm.2);
                let ends = || {
                    if is_late {
                        warn();
                    }
                    end
                };
                vm.1.end(|_, _| Err("I/O".into()), ends, &vm.2);
                // The other thread was waiting, and has not seen yet that this is over.
                warn();
                vm.2.message("the end");
                let text = vm.messages(reader);
                vm.is(Usage::InUse, true);
                assert_eq!(text.matches(IN_USE).count(), 1, "{text}");
                let still = "so the record still says that the VM is in use";
                assert_eq!(text.contains(still), is_late, "{text}");
                let nothing_ran = Some(LastState::NothingRan(id));
                let has_done_nothing = matches!(
                    end,
                    End::NotRun | End::OnlySaved(_) | End::FailedAfterSave(_)
                );
                let has_others = has_done_nothing || last_state == nothing_ran;
                assert!(is_advised(&text, last_state, has_others), "{text}");
                let count = text.matches(&if_set_back(other, true)).count();
                assert_eq!(count, usize::from(has_others), "{text}");
            }
        }
    }

    /// Somebody else has changed the record, and can have run the VM with its disks.
    #[test]
    fn only_an_unchanged_record_means_that_saved_data_are_still_usable() {
        for change in ["another start", "another format", "none"] {
            let is_changed = change != "none";
            let name = format!("changed-{change}");
            let (vm, ready, _reader) = Vm::prepared_after(&name, Usage::InUse);
            match change {
                "another start" => vm.change(|contents| contents.generation_id = [8; 16]),
                "another format" => fs::write(vm.0.join("record"), "something else").unwrap(),
                _ => vm.block(),
            }
            vm.1.announce(&ready);
            let error = vm.1.begin(ready, |_| ()).unwrap_err();
            assert_eq!(error.contains(STILL_USABLE), !is_changed, "{error}");
        }
    }

    /// The user was warned about saved data, and then somebody has ended the process before there was a
    /// VM. The main thread does not come to say anything any more.
    #[test]
    fn an_end_without_a_vm_tells_that_saved_data_are_still_usable() {
        for has_warned in [false, true] {
            for how in ["signal", "terminate", "panic"] {
                let (reader, writer) = io::pipe().unwrap();
                let messages = Output::new(writer, Format::Raw, Line::default(), None).unwrap();
                let mut interruption = Interruption::default();
                interruption.if_not_run = has_warned.then_some(IfNotRun::StillUsable);
                match how {
                    "signal" => assert!(interruption.signal(libc::SIGTERM, &messages)),
                    "terminate" => interruption.terminate(None, &messages).unwrap(),
                    _ => interruption.decide_panicked(&messages),
                }
                // A panic after another end does not tell it again.
                interruption.decide_panicked(&messages);
                messages.message("the end");
                let text = read(&messages, reader);
                let count = text.matches(STILL_USABLE).count();
                assert_eq!(count, usize::from(has_warned), "{text}");
            }
        }
    }

    /// The first two are what [`FileStore`] returns if the host has a problem. The others mean that
    /// somebody else has used the record.
    fn errors() -> [(OwnershipError, bool); 11] {
        let owner = Owner {
            host: HostId::of_this_host().unwrap(),
            number: 2,
        };
        let io = || io::Error::from_raw_os_error(libc::EIO);
        let removed = || io::Error::from_raw_os_error(libc::ENOENT);
        let removed_on_server = || io::Error::from_raw_os_error(libc::ESTALE);
        let unreadable = Record::from_bytes(b"something else").unwrap_err().into();
        [
            (OwnershipError::Unknown(io()), false),
            (OwnershipError::Store(io().into()), false),
            (OwnershipError::Store(unreadable), true),
            (OwnershipError::Conflict, true),
            (OwnershipError::Refused(Refusal::NotOwner(owner)), true),
            (OwnershipError::Refused(Refusal::NoRecord), true),
            (OwnershipError::WrongLock, true),
            (OwnershipError::Store(removed().into()), true),
            (OwnershipError::Store(removed_on_server().into()), true),
            (OwnershipError::Unknown(removed()), true),
            (OwnershipError::Unknown(removed_on_server()), true),
        ]
    }

    /// The process can end before the main thread reports the error. If it is not known what the record
    /// says, that has to be a message at once.
    #[test]
    fn a_record_that_may_say_in_use_is_a_warning_at_once() {
        for (error, is_change) in errors() {
            let is_unknown = matches!(error, OwnershipError::Unknown(_));
            let is_as_before = !is_unknown && !is_change;
            let (reader, writer) = io::pipe().unwrap();
            let messages = Output::new(writer, Format::Raw, Line::default(), None).unwrap();
            let last = Some(IfNotRun::StillUsable);
            let is_removed = error.is_removed();
            let failure = NotBegun::new("d".into(), error, last, None);
            let mut interruption = Interruption::default();
            interruption.not_begun(&failure, &messages);
            messages.message("the end");
            let told = read(&messages, reader);
            let text = &failure.error;
            assert_eq!(told.contains(IN_USE), is_unknown && !is_removed, "{told}");
            assert_eq!(told.contains(REMOVED), is_unknown && is_removed, "{told}");
            assert_eq!(text.contains(REMOVED), !is_unknown && is_removed, "{text}");
            assert_eq!(text.contains(STILL_USABLE), is_as_before, "{text}");

            // Others may only be used with the disks if they fit, also if nobody knows whether the
            // record accepts them.
            let others = Others {
                id: SavedId::random().unwrap(),
                is_restore: true,
            };
            let last = Some(IfNotRun::OthersAreLast(others));
            let set_back = set_back();
            let failure = NotBegun::new("d".into(), failure.reason, last, Some(set_back.clone()));
            let text = |is_over: bool| {
                let (reader, writer) = io::pipe().unwrap();
                let messages = Output::new(writer, Format::Raw, Line::default(), None).unwrap();
                let mut interruption = Interruption::default();
                interruption.if_not_run = last;
                if is_over {
                    interruption.decide(Outcome::not_created("a test"));
                }
                interruption.not_begun(&failure, &messages);
                if !is_over {
                    messages.message(&failure.error);
                }
                if is_over || !is_as_before {
                    // A signal that comes later has nothing to add.
                    interruption.tell_if_not_run(&messages);
                }
                messages.message("the end");
                read(&messages, reader)
            };
            // Also if the end is decided, and nobody reports the error.
            for told in [false, true].map(text) {
                let count = told.matches(&if_set_back(others.id, true)).count();
                assert_eq!(count, usize::from(!is_change), "{told}");
                // If the VM does not run, the variables of the save must not be used without notice.
                let may_have_changed = is_unknown && !is_change;
                let count = told.matches(&can_still_name(&set_back)).count();
                assert_eq!(count, usize::from(may_have_changed), "{told}");
                assert_eq!(
                    told.contains("When it read the ownership record"),
                    is_as_before,
                    "{told}"
                );
            }
        }
    }

    /// If somebody else has used the record, they can have run the VM with its disks. To copy the disks
    /// and to restore the saved data with them would destroy the file systems.
    #[test]
    fn disks_that_somebody_else_can_have_used_do_not_fit_to_saved_data() {
        for (error, is_change) in errors() {
            let saved = LastState::Saved(SavedId::random().unwrap());
            let nothing_ran = LastState::NothingRan(SavedId::random().unwrap());
            let last_states = [None, Some(LastState::Given), Some(saved), Some(nothing_ran)];
            for (last_state, has_others) in last_states
                .into_iter()
                .flat_map(|s| [(s, false), (s, true)])
            {
                let (reader, writer) = io::pipe().unwrap();
                let messages = Output::new(writer, Format::Raw, Line::default(), None).unwrap();
                let id = SavedId::random().unwrap();
                let others = has_others.then_some(Others {
                    id,
                    is_restore: true,
                });
                let path = Path::new("d");
                let set_back = set_back();
                let data = (last_state, others);
                not_ended(path, &error, false, data, Some(&set_back), &messages);
                let text = read(&messages, reader);
                // Otherwise the VM has begun to use the variables, so nobody can go back.
                let can_go_back = last_state == Some(LastState::Given) && !is_change;
                let count = text.matches(&can_still_name(&set_back)).count();
                assert_eq!(count, usize::from(can_go_back), "{text}");
                let is_told = text.contains(&format!("warning: {}", if_set_back(id, true)));
                assert_eq!(is_told, has_others && !is_change, "{text}");
                let is_removed = error.is_removed();
                assert_eq!(text.contains(REMOVED), is_removed, "{text}");
                assert_eq!(text.contains(IN_USE), !is_removed, "{text}");
                assert!(is_change || !is_removed);
                let expected = last_state.filter(|_| !is_change);
                assert!(is_advised(&text, expected, has_others), "{text}");
            }
        }
    }

    // Not the constants, so that nobody changes them without a reason. With other advice, users could
    // destroy the file systems.
    const STILL_IN_USE: &str = ", so the record can still say that the VM is in use";
    const IN_USE: &str = "The next tivisor run then warns, and tivisor restore refuses saved data of \
                          this VM with --ownership-claim continues";
    const REMOVED: &str = "somebody has removed the record, and may have started the VM without it. \
                           Before you create a new one, make sure that the VM does not run anywhere. \
                           The new record knows nothing about saved data";
    const REMOVED_LATER: &str = "somebody has removed the record, and can have run the VM without it. \
                                 So what was said before about saved data and these disks can be wrong. \
                                 Before you create a new record, make sure that the VM does not run \
                                 anywhere. The new record knows nothing about saved data";
    const CHANGED: &str = "whoever has changed the record can have run the VM. Make sure that the VM \
                           does not run anywhere";
    const CHANGED_LATER: &str = "whoever has changed the record can have run the VM. So what was said \
                                 before about saved data and these disks can be wrong. Make sure that \
                                 the VM does not run anywhere";

    /// Everything that the user learns about the disks and these saved data. If others follow, the message
    /// about them tells for which disks these data do not fit.
    fn disks_fit(last_state: LastState, has_others: bool) -> String {
        let only = match has_others {
            true => "",
            false => " and not to those of another moment,",
        };
        match last_state {
            LastState::NothingRan(id) => format!(
                "this attempt has not run the guest, and no device has changed the disks. So it has not \
                 made the saved data with the ID {id} unusable, but the ownership record does not accept \
                 them with --ownership-claim continues any more. {}",
                disks_fit(LastState::Given, has_others)
            ),
            LastState::Given => format!(
                "The disks still fit to the saved data that this tivisor restore was given,{only} if they \
                 were from that moment when this command began, and nothing else has used them since. If \
                 you need these data, copy the disks before anything changes them. To restore these data \
                 with the copies, --ownership-claim rolled-back is right. If all of this is so, do not \
                 use others with these disks, even if --ownership-claim continues accepts them\n"
            ),
            LastState::Saved(id) => format!(
                "The disks still fit to the saved data with the ID {id},{only} if nothing else has used \
                 the disks since. If you need these data, copy the disks before anything changes them. \
                 To restore these data with the copies, --ownership-claim rolled-back is right. They can \
                 also be from a tivisor save that has ended with exit code 4 or was stopped. tivisor \
                 restore prints the ID of the saved data in its directory, and with --ownership-claim \
                 continues, it does not use the wrong ones. Files that end with .partial need their \
                 right names first, as docs/save-restore.md describes\n"
            ),
        }
    }

    fn set_back() -> SetBack {
        let generation = |sequence| Generation {
            store: StoreId::from_bytes([0xab; 16]),
            number: GenerationNumber { owner: 1, sequence },
            hash: vec![sequence as u8],
        };
        SetBack {
            prepared: generation(8),
            before: Some(generation(7)),
        }
    }

    /// The next start would use the keys of the save.
    fn can_still_name(set_back: &SetBack) -> String {
        let SetBack { prepared, before } = set_back;
        let before = before.as_ref().unwrap();
        format!(
            "warning: the ownership record can still name the UEFI variables {prepared}, which this \
             tivisor restore has made from the saved data, although the VM has not run with them. The next \
             start then uses them, with the keys and the revocation list (dbx) of the save. The variables \
             from before are {before}. If the disks are not from the moment of the save, do not start the \
             VM yet: \"After a restore that has not run the VM\" in docs/uefi-variables.md tells how to go \
             back to the variables from before. That is not possible any more after the VM has run\n"
        )
    }

    /// The disks can be from the right moment or not, and the user learns what to do in both cases.
    fn if_set_back(id: SavedId, is_restore: bool) -> String {
        match is_restore {
            true => format!(
                "If the disks are from the moment of the saved data that this tivisor restore was given, \
                 because you have set them back or use a copy from that moment, do not use the saved \
                 data with the ID {id} with these disks, even if --ownership-claim continues accepts \
                 them. Otherwise, the saved data that it was given do not fit to these disks, and those with the ID {id} may fit. With the wrong \
                 disks, the file systems of the guest can be destroyed"
            ),
            false => format!(
                "If the disks are from an earlier moment, because you have set them back or use an \
                 earlier copy, do not use the saved data with the ID {id} with these disks, even if \
                 --ownership-claim continues accepts them. Otherwise, they may still fit. With the wrong disks, the file systems of the guest can be destroyed"
            ),
        }
    }

    /// The user has set the disks back, or says so. As long as nothing has run, the record accepts the
    /// saved data from after that, which would destroy the file systems.
    #[test]
    fn a_rollback_that_has_not_run_tells_which_saved_data_may_not_fit() {
        let id = SavedId::random().unwrap();
        let other = SavedId::random().unwrap();
        for (n, (given, usage, last)) in [
            (Some(id), Usage::Stopped, Some(other)),
            (Some(id), Usage::Stopped, Some(id)),
            // The record accepts none of them.
            (Some(id), Usage::Stopped, None),
            (Some(id), Usage::InUse, None),
            (None, Usage::Stopped, Some(other)),
            (None, Usage::Stopped, None),
        ]
        .into_iter()
        .enumerate()
        {
            for how in ["failed", "ended early", "not begun", "undone", "ran"] {
                let claim = Claim::RolledBack(Rollback::ALL);
                let name = format!("set-back-{n}-{how}");
                let (vm, ready, reader) = Vm::prepared_with(&name, usage, claim, last, given);
                let before = vm.contents();
                match how {
                    "failed" => vm.2.message(&ready.not_begun("a reason".into())),
                    "ended early" => {
                        let mut interruption = Interruption::default();
                        interruption.if_not_run = ready.warn(&vm.2);
                        assert!(interruption.signal(libc::SIGTERM, &vm.2));
                    }
                    "not begun" => {
                        vm.block();
                        vm.1.announce(&ready);
                        vm.2.message(&vm.1.begin(ready, |_| ()).unwrap_err());
                    }
                    _ => {
                        vm.begin(ready);
                        let end = match how {
                            "undone" => End::NotRun,
                            _ => End::Stopped(None),
                        };
                        vm.1.end(|_, _| Ok(None), || end, &vm.2);
                    }
                }
                vm.2.message("the end");
                let text = vm.messages(reader);
                let is_told = last == Some(other) && how != "ran";
                let expected = format!(
                    "this attempt has not run the guest. When it read the ownership record, that had the \
                     saved data with the ID {other} as the last ones. {}",
                    if_set_back(other, given.is_some())
                );
                let count = text.matches(&expected).count();
                assert_eq!(count, usize::from(is_told), "{how}: {text}");
                let count = text.matches("If the disks are from").count();
                assert_eq!(count, usize::from(is_told), "{how}: {text}");
                assert!(!text.contains(STILL_USABLE), "{how}: {text}");
                assert_eq!(vm.contents() == before, how != "ran");
            }
        }
    }

    /// Whether the messages name exactly these saved data.
    fn is_advised(text: &str, last_state: Option<LastState>, has_others: bool) -> bool {
        let count = text.matches(DISKS_FIT).count();
        match last_state {
            None => count == 0,
            Some(one) => count == 1 && text.contains(&disks_fit(one, has_others)),
        }
    }

    /// The record can be written, but it does not tell what the user has to know: whoever believes that the
    /// saved data are lost could delete them.
    #[test]
    fn saved_data_are_not_lost_because_the_variables_have_begun() {
        let id = SavedId::random().unwrap();
        for (claim, last, has_others) in [
            (Claim::Continues, id, false),
            (
                Claim::RolledBack(Rollback::ALL),
                SavedId::random().unwrap(),
                true,
            ),
        ] {
            for is_late in [false, true] {
                let name = format!("nothing-ran-{has_others}-{is_late}");
                let (vm, ready, reader) =
                    Vm::prepared_with(&name, Usage::Stopped, claim, Some(last), Some(id));
                let end = End::NothingRan(id);
                let (last_state, others) = end.data_for_disks(true, ready.if_not_run);
                vm.begin(ready);
                if is_late {
                    vm.1.warn_in_use(last_state, others, &vm.2);
                }
                vm.1.end(|_, _| Ok(None), || end, &vm.2);
                let text = vm.messages(reader);
                vm.is(Usage::Stopped, false);
                assert_eq!(vm.contents().saved_state, None);
                let expected = Some(LastState::NothingRan(id));
                assert!(is_advised(&text, expected, has_others), "{text}");
                let count = text.matches(&if_set_back(last, true)).count();
                assert_eq!(count, usize::from(has_others), "{text}");
            }
        }
    }

    /// The other process was asked to use the variables, and nothing has run. The record becomes as before
    /// if they are those of the saved data. After an error, it otherwise stays in use.
    #[test]
    fn the_same_saved_data_can_be_restored_if_only_their_variables_have_begun() {
        let before = set_back().before.unwrap();
        let after = set_back().prepared;
        let everything = Claim::RolledBack(Rollback::ALL);
        for (n, (claim, last, goes_back)) in [
            (Claim::Continues, Some(&before), true),
            // The process says that somebody has changed them.
            (Claim::Continues, Some(&after), false),
            (Claim::Continues, None, false),
            (everything, Some(&after), false),
        ]
        .into_iter()
        .enumerate()
        {
            for (has_failed, is_late, is_blocked) in
                (0..8).map(|n| (n & 1 != 0, n & 2 != 0, n & 4 != 0))
            {
                let name = format!("again-{n}-{has_failed}-{is_late}-{is_blocked}");
                let (vm, ready, reader) = Vm::restored_with_variables(&name, claim);
                let contents = vm.contents();
                let id = contents.saved_state.unwrap();
                vm.begin(ready);
                let end = match has_failed {
                    true => End::FailedBeforeRun(id),
                    false => End::NothingRan(id),
                };
                let last_state = Some(LastState::NothingRan(id));
                assert_eq!(end.data_for_disks(true, None), (last_state, None));
                if is_late {
                    vm.1.warn_in_use(last_state, None, &vm.2);
                }
                if is_blocked {
                    vm.block();
                }
                vm.1.end(|_, _| Ok(last.cloned()), || end, &vm.2);
                vm.2.message("the end");
                let text = vm.messages(reader);
                let is_same = goes_back && !is_blocked;
                assert_eq!(vm.contents() == contents, is_same, "{name}: {text}");
                assert_eq!(text.contains(STILL_USABLE), is_same, "{name}: {text}");
                let is_stopped = is_same || !has_failed && !is_blocked;
                let usage = if is_stopped {
                    Usage::Stopped
                } else {
                    Usage::InUse
                };
                vm.is(usage, !is_stopped);
                let expected = last_state.filter(|_| is_late || !is_same);
                assert!(is_advised(&text, expected, false), "{name}: {text}");
                let is_warned = is_late || !is_stopped;
                assert_eq!(
                    text.matches(IN_USE).count(),
                    usize::from(is_warned),
                    "{text}"
                );
            }
        }
    }

    /// The save was successful, but the record becomes as before the start, so it does not have the data.
    #[test]
    fn a_failure_before_the_start_does_not_hide_what_was_saved() {
        let id = SavedId::random().unwrap();
        for last in [None, Some(SavedId::random().unwrap())] {
            for is_late in [false, true] {
                let name = format!("failed-after-save-{}-{is_late}", last.is_some());
                let claim = Claim::RolledBack(Rollback::ALL);
                let (vm, ready, reader) =
                    Vm::prepared_with(&name, Usage::Stopped, claim, last, None);
                let before = vm.contents();
                let end = End::FailedAfterSave(id);
                let (last_state, others) = end.data_for_disks(false, ready.if_not_run);
                vm.begin(ready);
                if is_late {
                    vm.1.warn_in_use(last_state, others, &vm.2);
                }
                vm.1.end(|_, _| Ok(None), || end, &vm.2);
                let text = vm.messages(reader);
                assert_eq!(vm.contents(), before);
                let expected = Some(LastState::Saved(id));
                assert!(is_advised(&text, expected, last.is_some()), "{text}");
                let count = last.map_or(0, |last| text.matches(&if_set_back(last, false)).count());
                assert_eq!(count, usize::from(last.is_some()), "{text}");
                assert_eq!(text.contains(STILL_USABLE), is_late, "{text}");
            }
        }
    }

    /// The same with a real record, for each end that leaves disks for which there are saved data. A
    /// restored VM can also be saved again, and then its disks only fit to the new data.
    #[test]
    fn a_warning_at_the_end_only_offers_disks_that_nobody_has_used() {
        let id = SavedId::random().unwrap();
        let saved = Some(LastState::Saved(id));
        for (is_restored, has_run, is_saved, last_state) in [
            (false, true, true, saved),
            (false, false, true, saved),
            // This command was given no saved data, so it cannot name any.
            (false, false, false, None),
            (true, false, false, Some(LastState::Given)),
            (true, false, true, saved),
            (true, true, true, saved),
        ] {
            for change in ["none", "another start", "removed"] {
                let name = format!("offers-{is_restored}-{has_run}-{is_saved}-{change}");
                let (vm, ready, reader) = match is_restored {
                    true => Vm::restored(&name),
                    false => Vm::prepared_after(&name, Usage::Stopped),
                };
                vm.begin(ready);
                match change {
                    "none" => vm.block(),
                    "removed" => fs::remove_dir_all(&vm.0).unwrap(),
                    _ => vm.change(|contents| contents.owner.number += 1),
                }
                let end = End::of(has_run, is_saved.then_some(id));
                vm.1.end(|_, _| Ok(None), || end, &vm.2);
                let text = vm.messages(reader);
                assert_eq!(text.contains(REMOVED), change == "removed", "{text}");
                assert_eq!(text.contains(IN_USE), change != "removed", "{text}");
                let expected = last_state.filter(|_| change == "none");
                assert!(is_advised(&text, expected, false), "{text}");
            }
        }
    }

    /// If the record cannot be set back after a VM that has not run, it can still have the saved data
    /// from after the moment to which the disks were set back.
    #[test]
    fn a_rollback_that_cannot_be_undone_tells_which_saved_data_may_not_fit() {
        let other = SavedId::random().unwrap();
        let id = SavedId::random().unwrap();
        for given in [None, Some(SavedId::random().unwrap())] {
            for (has_run, saved) in [
                (false, None),
                (false, Some(id)),
                (true, None),
                (true, Some(id)),
            ] {
                let name = format!(
                    "not-undone-{}-{has_run}-{}",
                    given.is_some(),
                    saved.is_some()
                );
                let claim = Claim::RolledBack(Rollback::ALL);
                let (vm, ready, reader) =
                    Vm::prepared_with(&name, Usage::Stopped, claim, Some(other), given);
                vm.begin(ready);
                vm.block();
                vm.1.end(|_, _| Ok(None), || End::of(has_run, saved), &vm.2);
                let text = vm.messages(reader);
                let warning = format!("warning: {}", if_set_back(other, given.is_some()));
                assert_eq!(text.contains(&warning), !has_run, "{text}");
                let is_given = given.is_some() && !has_run;
                let given = is_given.then_some(LastState::Given);
                let expected = saved.map(LastState::Saved).or(given);
                assert!(is_advised(&text, expected, !has_run), "{text}");
            }
        }
    }

    /// Whoever trusts that must find the record as it was, whatever they had claimed.
    #[test]
    fn saved_data_are_only_called_usable_if_the_record_is_as_before() {
        for (name, claim) in [
            ("continues", Claim::Continues),
            ("rolled-back", Claim::RolledBack(Rollback::ALL)),
            ("unknown", Claim::Unknown),
        ] {
            for is_blocked in [false, true] {
                let name = format!("undo-{name}-{is_blocked}");
                let (vm, ready, reader) = Vm::prepared_with(&name, Usage::InUse, claim, None, None);
                let before = vm.contents();
                vm.begin(ready);
                assert_eq!(vm.contents() == before, claim == Claim::Continues);
                if is_blocked {
                    vm.block();
                }
                vm.1.end(|_, _| Ok(None), || End::NotRun, &vm.2);
                let text = vm.messages(reader);
                assert_eq!(text.contains(STILL_USABLE), !is_blocked, "{text}");
                if !is_blocked {
                    assert_eq!(vm.contents(), before);
                }
            }
        }
    }

    #[test]
    fn the_lock_is_free_after_the_record_is_written() {
        for (name, end) in [("stopped", End::Stopped(None)), ("not-run", End::NotRun)] {
            let vm = Vm::new(name);
            let wait = |_, deadline: Instant| {
                let timeout = deadline.saturating_duration_since(Instant::now());
                assert!(timeout > Duration::from_secs(1) && timeout <= limit(END_TIMEOUT));
                // Something of the VM can still be there.
                vm.is(Usage::InUse, true);
                assert!(vm.1.is_ending());
                Ok(None)
            };
            vm.1.end(wait, || end, &vm.2);
            vm.is(Usage::Stopped, false);
            assert!(!vm.1.is_in_use());
        }
    }

    /// A restored VM whose variables have failed before anything of it has run: its saved data fit to the
    /// disks, but not if somebody else can have run the VM.
    #[test]
    fn a_renewal_that_others_prevent_ends_the_advice_about_the_saved_data() {
        type Change = fn(&Vm);
        let cases: [(&str, Change, bool); 5] = [
            // The process has not made a newer generation.
            ("mistake", |_| {}, false),
            (
                "owner",
                |vm| vm.change(|contents| contents.owner.number += 1),
                true,
            ),
            (
                "usage",
                |vm| vm.change(|contents| contents.usage = Usage::Stopped),
                true,
            ),
            (
                "removed",
                |vm| fs::remove_file(vm.0.join("record")).unwrap(),
                true,
            ),
            ("blocked", Vm::block, false),
        ];
        for (name, change, is_by_others) in cases {
            let directory = format!("not-renewed-{name}");
            let (vm, ready, reader) = Vm::restored_with_variables(&directory, Claim::Continues);
            vm.begin(ready);
            let id = SavedId::random().unwrap();
            let mut interruption = Interruption::default();
            interruption.given = Some(id);
            let interruption = Mutex::new(interruption);
            // Newer than the record.
            let is_mistake = name == "mistake";
            let mut newer = set_back().prepared;
            newer.number.sequence += u64::from(!is_mistake);
            let found = FoundVariables {
                candidate: Some(set_back().prepared),
                is_from_restore: false,
                store: VariableStore::default().with_newest(set_back().prepared),
                source: String::new(),
            };
            let Ok(reopened) = vm.1.reopen(found) else {
                panic!("the store only has to be newer");
            };
            let renewal = vm.1.announce_renewal().unwrap();
            change(&vm);
            let fails = |error: String, is_by_others| {
                let mut interruption = end::lock(&interruption);
                interruption.not_renewed(&error, is_by_others, &vm.2);
                interruption
            };
            vm.1.renew(renewal, reopened, newer, fails).unwrap_err();
            let given = interruption.lock().unwrap().given;
            assert_eq!(given, (!is_by_others).then_some(id), "{name}");
            // Then nothing follows at the end.
            assert_eq!(vm.1.is_in_use(), !is_by_others, "{name}");
            let text = vm.messages(reader);
            let error = "error: cannot use the UEFI variables after the reset: --ownership";
            assert_eq!(text.matches(error).count(), 1, "{text}");
            assert!(!is_advised(&text, Some(LastState::Given), false), "{text}");
        }
    }

    /// Each renewal has its own time, however long the last one or the start was ago. Somebody else
    /// changes the record for a moment.
    #[test]
    fn every_renewal_can_wait_for_the_record() {
        let (vm, ready, _reader) = Vm::restored_with_variables("renewals", Claim::Continues);
        vm.begin(ready);
        let before = set_back().before.unwrap();
        for _ in 0..2 {
            let found = FoundVariables {
                candidate: Some(before.clone()),
                is_from_restore: false,
                store: VariableStore::default().with_newest(before.clone()),
                source: String::new(),
            };
            let Ok(reopened) = vm.1.reopen(found) else {
                panic!("it is the same store");
            };
            let Renewal(mut in_use) = vm.1.announce_renewal().unwrap();
            // The time of the last one is over.
            in_use.store = in_use.store.with_deadline(Instant::now());
            let other = fs::File::open(vm.0.join("lock")).unwrap();
            other.lock().unwrap();
            let other = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(300));
                drop(other);
            });
            let fails = |error, _| panic!("{error}");
            let used = before.clone();
            vm.1.renew(Renewal(in_use), reopened, used.clone(), fails)
                .unwrap();
            other.join().unwrap();
            assert_eq!(vm.contents().generations.variables, Some(used));
            vm.is(Usage::InUse, true);
        }
    }

    /// Otherwise, another process could use the disks together with what is left.
    #[test]
    fn the_lock_stays_if_something_can_be_left() {
        let failed = Vm::new("failed");
        let wait = |_, _| panic!("nothing depends on it");
        failed.1.end(wait, || End::Failed(None), &failed.2);

        let left = Vm::new("left");
        let wait = |_, _| Err("I/O".into());
        left.1.end(wait, || End::Stopped(None), &left.2);

        let locked = Vm::new("locked");
        let other = fs::File::open(locked.0.join("lock")).unwrap();
        other.lock().unwrap();
        let start = Instant::now();
        locked
            .1
            .end(|_, _| Ok(None), || End::Stopped(None), &locked.2);
        // Less than what a change waits without a deadline.
        assert!(start.elapsed() < limit(END_TIMEOUT) + Duration::from_secs(4));

        for vm in [failed, left, locked] {
            vm.is(Usage::InUse, true);
            assert!(!vm.1.is_in_use());
        }
    }

    #[test]
    fn the_lock_stays_after_a_panic() {
        let running = Vm::new("running");
        let in_end = Vm::new("end");
        let end = || panic!("a test");
        catch_unwind(AssertUnwindSafe(|| {
            in_end.1.end(|_, _| Ok(None), end, &in_end.2);
        }))
        .unwrap_err();
        let in_wait = Vm::new("wait");
        let wait = |_, _| panic!("a test");
        catch_unwind(AssertUnwindSafe(|| {
            in_wait.1.end(wait, || End::Stopped(None), &in_wait.2);
        }))
        .unwrap_err();
        for vm in [running, in_end, in_wait] {
            vm.1.give_up();
            vm.is(Usage::InUse, true);
            assert!(!vm.1.is_in_use());
        }
    }
}
