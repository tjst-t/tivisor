//! The ownership record of a VM (S-R4, D-20), which prevents that it runs twice, and that saved data
//! are restored twice. Only with `--ownership`.
//!
//! The order matters, and `docs/spec/03-firmware-boot/04-ownership-record.md` tells the reasons:
//!
//! 1. [`Arguments::open`] opens the directory and takes the lock, before there is any thread.
//! 2. [`Opened::prepare`] reads the record and decides, after the process is restricted.
//! 3. [`Ready::begin`] writes that the VM is in use, when nothing else is left to do before it runs.
//! 4. [`InUse::end`] writes how it has ended, before the process tells that to anybody.
//!
//! Only the main thread reads and writes the record. The thread for signals waits for the last step,
//! but not forever.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use tivisor::ownership::{
    self, Cause, Claim, FileStore, Generations, HostId, OwnershipError, Prepared, Refusal,
    RestoredFrom, Rollback, RunLock, StartRequest, Started, StoreError, Unverified,
};
use tivisor::saved::SavedId;
use tivisor::vmgenid::{GenerationId, OnRestore};

use super::limit;
use crate::output::Output;

/// How long the process waits at its end, for the I/O that the host has not finished, and for others
/// that change the record. A disk that takes nothing for longer can still delay it.
const END_TIMEOUT: Duration = Duration::from_secs(5);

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

/// Which saved data have the last state of the VM, so that its disks still fit to them. There can be
/// others, also newer ones, and with those, the disks would be destroyed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LastState {
    /// Those that this command should restore. The VM has not continued.
    Given,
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
            Self::Given => "the saved data that this tivisor restore was given".into(),
            Self::Saved(id) => format!("the saved data with the ID {id}"),
        };
        let how_to_find = match self {
            // The record can still have others as the last ones: it does not know about a claim before
            // the VM continues.
            Self::Given => {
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
            Self::Given => {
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
        format!(
            "{DISKS_FIT} {data},{only} {condition}. If you need these data, copy the disks before \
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

/// The arguments about the record.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Arguments {
    pub(super) directory: PathBuf,
    claim: Claim,
}

impl Arguments {
    /// Combines the values of the arguments. The error is a message for the user.
    pub(super) fn new(
        directory: Option<OsString>,
        claim: Option<OsString>,
        is_restore: bool,
        keeps_generation_id: bool,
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
        })
    }

    /// Takes the lock of the VM. The error is a message for the user.
    pub(super) fn open(&self) -> Result<Opened, String> {
        let path = &self.directory;
        // Before the process gives up its files.
        let host = HostId::of_this_host().map_err(|e| e.to_string())?;
        let store = FileStore::open(path).map_err(|e| {
            let advice = match e.kind() {
                io::ErrorKind::NotFound => {
                    "\nhint: tivisor ownership create creates it, once for each VM"
                }
                _ => "",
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

    /// Decides whether the VM may start. The error is a message for the user. [`Ready::warn`] has to
    /// follow.
    pub(super) fn prepare(self, restored: Option<RestoredFrom>) -> Result<Ready, String> {
        let Self {
            path,
            claim,
            host,
            store,
            lock,
        } = self;
        let new = GenerationId::random().map_err(|e| format!("no random number: {e}"))?;
        let request = StartRequest {
            host,
            number: None,
            cause: Cause::Requested {
                claim,
                accepted: None,
            },
            restored,
            // There is no store for variables or a TPM yet.
            found: Generations::default(),
            variables: None,
            unverified: Unverified::Start,
            new_generation_id: new.to_bytes(),
        };
        let prepared = ownership::prepare(&store, lock, &request)
            .map_err(|e| format!("--ownership {path:?}: {}", describe(&e)))?;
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
            prepared,
        })
    }
}

/// For the hints about UEFI variables.
const CHOOSE: &str = "choose them with tivisor ownership set-variables, with the revision that tivisor \
                      ownership show prints, and start the VM again";
const NEW_NUMBERS: &str = "If the first number of the store is larger than the owner number of the \
                           record, that is refused too: then tivisor-variables create --from makes a \
                           new store, which needs a new ownership record";

/// What the user can do about it. The names of the arguments only exist here.
fn describe(error: &OwnershipError) -> String {
    let OwnershipError::Refused(refusal) = error else {
        return error.to_string();
    };
    match refusal {
        // It does not help to print the names, which are no names that anybody knows.
        Refusal::NotOwner(_) => "the VM belongs to another host, or the machine ID of this host \
                                 has changed\nhint: never start it here if it can still run on the \
                                 other host. If it is certain that it cannot, create a new record in \
                                 another directory. The new record knows nothing about saved data. If \
                                 the VM was saved when it ended last, restore it before any tivisor \
                                 run, or what was in its memory is lost. That needs \
                                 --ownership-claim rolled-back, which is only right if the disks are \
                                 still as they were at the save, or were set back to it"
            .into(),
        Refusal::NoRecord => "the directory has no ownership record\nhint: tivisor ownership \
                              create creates a new directory with a record"
            .into(),
        Refusal::HasSavedState(_) => format!(
            "{refusal}\nhint: to continue the VM, use tivisor restore with the directory of these \
             saved data and --ownership-claim continues, if nobody has changed its disks since \
             then. To give them up and start the VM without \
             them, use --ownership-claim rolled-back: what was in the memory of the guest is then \
             lost, as after a power cut, and these saved data cannot be used with these disks any \
             more"
        ),
        // Setting the disks back would lose this newer state.
        Refusal::NotLastState { last: Some(_), .. } => format!(
            "{refusal}\nhint: to continue the VM, use tivisor restore with the directory of those \
             saved data; for all others, it says this again and changes nothing. Only to give that \
             state up: {SET_BACK}"
        ),
        Refusal::NotLastState { .. } => format!("{refusal}\nhint: {SET_BACK}"),
        // The next three are only for a VM that keeps its UEFI variables. Older keys and an older
        // revocation list can be the right ones after a rollback, but nobody may use them by mistake.
        // The usual reason is a wrong path, so this must not sound as if it was enough to choose.
        Refusal::OtherStore { .. } => format!(
            "{refusal}\nhint: use the store that belongs to this ownership record. The most likely \
             reason is that this one belongs to another VM, or was replaced by a new one. Only if this \
             VM has a new store on purpose, {CHOOSE}. If the VM was saved, tivisor restore can also \
             create a new store from the saved data. {NEW_NUMBERS}"
        ),
        Refusal::ForeignGeneration(_) => format!(
            "{refusal}\nhint: make sure that the VM does not run on another host, and that the ownership \
             record is the current one and not an older copy. Only if this is certain, {CHOOSE}. \
             {NEW_NUMBERS}"
        ),
        Refusal::ChooseVariables(unclear) if unclear.is_chosen => format!(
            "{refusal}\nhint: use the store that has the chosen ones, for example the copy that they \
             were chosen for. An older generation in a store that also has newer ones cannot be used: \
             tivisor-variables change --recover makes a new one of it. If other ones are right, {CHOOSE}"
        ),
        Refusal::ChooseVariables(_) => format!(
            "{refusal}\nhint: find out which of them belong to the disks. If somebody has changed the \
             keys while the VM was stopped, only the ones that no VM has used have this change. Then \
             {CHOOSE}. The next start removes the others that no VM has used"
        ),
        _ => refusal.to_string(),
    }
}

/// The VM may start, and nothing says so yet.
pub(super) struct Ready {
    path: PathBuf,
    store: FileStore,
    is_restore: bool,
    if_not_run: Option<IfNotRun>,
    prepared: Prepared,
}

impl Ready {
    /// Tells the user what is wrong with the VM. Whoever ends the process before the VM runs then has to
    /// tell what this returns.
    #[must_use]
    pub(super) fn warn(&self, messages: &Output) -> Option<IfNotRun> {
        let start = self.prepared.start();
        if start.problems.unverified {
            messages.message(
                "warning: the VM was not stopped properly after its last start, so its state cannot \
                 be verified; the guest may have to repair its file systems",
            );
        }
        if self.if_not_run == Some(IfNotRun::StillUsable) {
            // It is not certain yet that the guest will run.
            messages.message(
                "warning: as soon as the guest runs, saved data of the VM from after its last start \
                 cannot be used with these disks any more, because the VM starts without them",
            );
        }
        if start.generation_id_changed && !self.is_restore {
            messages.message("the VM gets a new VM Generation ID");
        }
        self.if_not_run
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
    fn begin(self, messages: &Output) -> Result<InUse, NotBegun> {
        let Self {
            path,
            store,
            is_restore,
            if_not_run,
            prepared,
        } = self;
        match prepared.begin(&store) {
            Ok(started) => Ok(InUse {
                path,
                store,
                is_restore,
                if_not_run,
                started,
            }),
            Err(e) => Err(not_begun(&path, &e, if_not_run, messages)),
        }
    }
}

/// Why [`Ready::begin`] has failed.
struct NotBegun {
    /// The message for the user.
    error: String,
    record: Left,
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

/// What the user has to know if [`Ready::begin`] fails. `Interruption::not_begun` tells what follows if
/// the record is not certain.
fn not_begun(
    path: &Path,
    e: &OwnershipError,
    if_not_run: Option<IfNotRun>,
    messages: &Output,
) -> NotBegun {
    let is_unknown = matches!(e, OwnershipError::Unknown(_));
    let record = match is_change_by_others(e) {
        true => Left::ByOthers,
        false if is_unknown => Left::Unknown,
        false => Left::AsBefore,
    };
    let error = format!("--ownership {path:?}: {e}");
    let error = if is_unknown {
        // At once, because nobody reports the error if a signal ends the process now.
        warn_of_error(path, e, messages);
        error
    } else if e.is_removed() {
        format!("{error}\nhint: {REMOVED}")
    } else {
        as_before(if_not_run.filter(|_| record == Left::AsBefore), error)
    };
    NotBegun { error, record }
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
    /// By itself, or because somebody wanted that. `Some` if these saved data have its last state.
    Stopped(Option<SavedId>),
    /// The guest has turned its power off, but not all of the VM could end.
    Incomplete,
    /// With an error.
    Failed,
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
            Self::OnlySaved(id) => Some(LastState::Saved(id)),
            Self::Stopped(saved) => saved.map(LastState::Saved),
            Self::Incomplete | Self::Failed => None,
        };
        // A save does not change the disks, so the others can still be the right ones.
        let others = match self {
            Self::NotRun | Self::OnlySaved(_) => if_not_run.and_then(IfNotRun::others),
            Self::Stopped(_) | Self::Incomplete | Self::Failed => None,
        };
        (last_state, others)
    }
}

/// The record says that the VM is in use. This has the lock.
pub(super) struct InUse {
    path: PathBuf,
    store: FileStore,
    is_restore: bool,
    if_not_run: Option<IfNotRun>,
    started: Started,
}

impl InUse {
    /// Writes how the VM has ended, and lets the lock go. If that is not possible, this returns the
    /// lock. `is_told` is [`Shared::is_told`].
    fn end(
        self,
        end: End,
        deadline: Instant,
        is_told: &Mutex<bool>,
        messages: &Output,
    ) -> Option<Started> {
        let Self {
            path,
            store,
            is_restore,
            if_not_run,
            started,
        } = self;
        let store = store.with_deadline(deadline);
        let saved = match end {
            End::NotRun => None,
            End::OnlySaved(id) => Some(id),
            End::Stopped(saved) => saved,
            End::Incomplete | End::Failed => return Some(started),
        };
        let result = match end {
            End::NotRun => ownership::undo(&store, started),
            _ => {
                let generations = started.record().contents().generations.clone();
                ownership::finish(&store, started, &generations, saved)
            }
        };
        // Until all messages are there, so that the other thread does not end the process before.
        let mut is_told = is_told.lock().unwrap_or_else(PoisonError::into_inner);
        let was_told = std::mem::replace(&mut *is_told, true);
        let Err(e) = result else {
            if let Some(text) = if_not_run.filter(|_| end == End::NotRun) {
                match was_told {
                    // The user knows which saved data may not fit, but not that the record could be
                    // set back after the warning.
                    true => messages.message(STILL_USABLE),
                    false => text.tell(messages),
                }
            }
            return None;
        };
        // The record can be as before nevertheless.
        let (last_state, others) = match was_told {
            true => (None, None),
            false => end.data_for_disks(is_restore, if_not_run),
        };
        not_ended(&path, &e.error, last_state, others, messages);
        e.started.map(|started| *started)
    }
}

/// Tells what the user has to know if [`InUse::end`] cannot write the record. `last_state` tells for
/// which saved data this process has left the disks as they need them. `others` are those that the
/// record can still have if the VM has not run.
fn not_ended(
    path: &Path,
    e: &OwnershipError,
    last_state: Option<LastState>,
    others: Option<Others>,
    messages: &Output,
) {
    warn_of_error(path, e, messages);
    if !is_change_by_others(e) {
        advise(last_state, others, messages);
    }
}

fn advise(last_state: Option<LastState>, others: Option<Others>, messages: &Output) {
    if let Some(last_state) = last_state {
        messages.message(&last_state.advice(others.is_some()));
    }
    if let Some(others) = others {
        others.warn(messages);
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

/// The record could not be written, for this reason.
fn warn_of_error(path: &Path, e: &OwnershipError, messages: &Output) {
    let follows = if e.is_removed() { REMOVED } else { IN_USE };
    warn_with(path, e, follows, messages);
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
    /// The directory, as soon as the VM uses the record.
    path: OnceLock<PathBuf>,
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
        let _ = self.0.path.set(ready.path.clone());
        self.set(Stage::Beginning);
    }

    /// See [`Ready::begin`]. [`Self::announce`] comes first.
    ///
    /// After an error, `fails` learns what is known about the record. What it returns is kept until
    /// [`Self::is_in_use`] is false. With the lock of whoever ends the process, nobody can act between
    /// the two.
    pub(super) fn begin<T>(
        &self,
        ready: Ready,
        fails: impl FnOnce(Left) -> T,
        messages: &Output,
    ) -> Result<(), String> {
        assert!(self.is_in_use(), "it was not announced");
        #[cfg(test)]
        tests::reach(tests::Moment::Begins);
        match ready.begin(messages) {
            Ok(in_use) => {
                self.set(Stage::Running(in_use));
                Ok(())
            }
            Err(NotBegun { error, record }) => {
                let kept = fails(record);
                #[cfg(test)]
                tests::reach(tests::Moment::Fails);
                self.set(Stage::Unused);
                drop(kept);
                #[cfg(test)]
                tests::reach(tests::Moment::HasFailed);
                Err(error)
            }
        }
    }

    /// Writes how the VM has ended. `wait` waits until nothing of the VM is left, but only as long as
    /// it is told. Both functions are only called if there is a record. The main thread does this once,
    /// after the last VM has ended.
    ///
    /// The lock stays until the process ends if the VM has failed, if something of it is left, or if
    /// any of this panics: another VM with the same disks could otherwise start too early.
    pub(super) fn end(
        &self,
        wait: impl FnOnce(Duration) -> Result<(), String>,
        end: impl FnOnce() -> End,
        messages: &Output,
    ) {
        let path = {
            let mut stage = self.lock();
            let in_use = match std::mem::take(&mut *stage) {
                Stage::Running(in_use) => in_use,
                other => {
                    *stage = other;
                    return;
                }
            };
            let path = in_use.path.clone();
            *stage = Stage::Ending(Some(in_use));
            path
        };
        let deadline = Instant::now() + patience();
        let end = end();
        let left = match end {
            End::Failed => Err("the VM has ended with an error".into()),
            End::Incomplete => Err(
                "the guest has turned the power off, but a part of the VM did not \
                                    end in time"
                    .into(),
            ),
            _ => wait(deadline.saturating_duration_since(Instant::now())),
        };
        if let Err(reason) = left {
            warn(&path, &reason, messages);
            self.give_up();
            return;
        }
        let Stage::Ending(Some(in_use)) = self.set(Stage::Ending(None)) else {
            unreachable!("only this thread changes the stage");
        };
        let lock = in_use.end(end, deadline, &self.0.is_told, messages);
        self.set(Stage::Over { _lock: lock });
    }

    /// Nobody writes anything any more, for example because the main thread has panicked. The lock
    /// stays.
    pub(super) fn give_up(&self) {
        let mut stage = self.lock();
        let lock = match std::mem::take(&mut *stage) {
            Stage::Running(in_use) | Stage::Ending(Some(in_use)) => Some(in_use.started),
            Stage::Over { _lock } => _lock,
            // The panic has dropped it. Nothing of the VM is there yet, or any more.
            Stage::Unused | Stage::Beginning | Stage::Ending(None) => None,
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
        let Some(path) = self.0.path.get() else {
            return;
        };
        let is_told = &self.0.is_told;
        let mut is_told = is_told.lock().unwrap_or_else(PoisonError::into_inner);
        if std::mem::replace(&mut *is_told, true) {
            return;
        }
        let reason = "the process ends before the record says how the VM has ended";
        warn(path, &reason, messages);
        advise(last_state, others, messages);
    }
}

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
        Stage::Beginning | Stage::Running(_) | Stage::Ending(_) => true,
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
        Contents, Generation, GenerationNumber, Owner, Record, RecordStore, StoreId,
        UnclearVariables, Usage,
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

    #[test]
    fn whoever_has_to_choose_variables_sees_all_of_them() {
        let generation = |store: u8, owner, sequence| Generation {
            store: StoreId::from_bytes([store; 16]),
            number: GenerationNumber { owner, sequence },
            hash: vec![sequence as u8; 2],
        };
        let text = |refusal| describe(&OwnershipError::Refused(refusal));
        let ours = "abababababababababababababababab";
        for is_chosen in [false, true] {
            let text = text(Refusal::ChooseVariables(Box::new(UnclearVariables {
                is_chosen,
                recorded: Some(generation(0xab, 5, 0x10)),
                found: Some(generation(0xab, 4, 0x20)),
                prepared: vec![generation(0xab, 5, 0x30), generation(0xab, 5, 0x40)],
            })));
            for expected in [
                &format!("record has {ours}:0000000000000005-0000000000000010:1010,"),
                &format!("would use {ours}:0000000000000004-0000000000000020:2020 "),
                &format!("no VM has used {ours}:0000000000000005-0000000000000030:3030 yet"),
                &format!("no VM has used {ours}:0000000000000005-0000000000000040:4040 yet"),
                "tivisor ownership set-variables",
            ] {
                assert!(text.contains(expected), "{expected:?} is not in {text:?}");
            }
            assert_eq!(text.contains("somebody has chosen"), is_chosen, "{text}");
            assert_eq!(text.contains("--recover"), is_chosen, "{text}");
        }

        let other = text(Refusal::OtherStore {
            recorded: generation(0xab, 1, 2),
            found: generation(0xcd, 1, 9),
        });
        let foreign = text(Refusal::ForeignGeneration(generation(0xcd, 6, 9)));
        let theirs = "cd".repeat(16);
        for (text, expected) in [
            (
                &other,
                format!("record has the generation {ours}:0000000000000001-0000000000000002:0202"),
            ),
            (
                &other,
                format!("store has {theirs}:0000000000000001-0000000000000009:0909"),
            ),
            (
                &foreign,
                format!("the generation {theirs}:0000000000000006-0000000000000009:0909 does not"),
            ),
        ] {
            assert!(text.contains(&expected), "{expected:?} is not in {text:?}");
        }
        for (text, first) in [
            (&other, "use the store that belongs"),
            (&foreign, "make sure"),
        ] {
            assert!(text.contains(&format!("\nhint: {first}")), "{text}");
            let position = |part| text.find(part).unwrap();
            let choose = position("tivisor ownership set-variables");
            assert!(position("Only if") < choose, "{text}");
            assert!(
                choose < position("tivisor-variables create --from"),
                "{text}"
            );
        }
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
            self.1.begin(ready, |_| (), &self.2).unwrap();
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
            let name = format!("tivisor-ownership-{}-{name}", std::process::id());
            let path = std::env::temp_dir().join(name);
            fs::create_dir(&path).unwrap();
            let contents = Contents {
                owner: Owner {
                    host: HostId::of_this_host().unwrap(),
                    number: 1,
                },
                generations: Generations::default(),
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
                directory: path.clone(),
                claim,
            };
            let restored = given.map(|id| RestoredFrom {
                id,
                keeps_generation_id: false,
            });
            let ready = arguments.open().unwrap().prepare(restored).unwrap();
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
                }
            }
        }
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
            let wait = |_| {
                if late == "ending" {
                    ends_now();
                }
                Ok(())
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
            // Each thread tells what it knows about the record itself.
            let warnings = usize::from(is_late) + usize::from(is_blocked);
            assert_eq!(count(IN_USE), warnings, "{name}: {text}");
            let is_set_back = !is_blocked && others != Some(false);
            let is_usable = is_set_back && (is_late || !is_other);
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
            let error = vm.1.begin(ready, |_| (), &vm.2).unwrap_err();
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
            let text = not_begun(Path::new("d"), &error, last, &messages).error;
            messages.message("the end");
            let told = read(&messages, reader);
            let is_removed = error.is_removed();
            assert_eq!(told.contains(IN_USE), is_unknown && !is_removed, "{told}");
            assert_eq!(told.contains(REMOVED), is_unknown && is_removed, "{told}");
            assert_eq!(text.contains(REMOVED), !is_unknown && is_removed, "{text}");
            assert_eq!(text.contains(STILL_USABLE), is_as_before, "{text}");

            // Others may only be used with the disks if they fit, also if nobody knows whether the
            // record accepts them.
            let (reader, writer) = io::pipe().unwrap();
            let messages = Output::new(writer, Format::Raw, Line::default(), None).unwrap();
            let others = Others {
                id: SavedId::random().unwrap(),
                is_restore: true,
            };
            let last = Some(IfNotRun::OthersAreLast(others));
            let failure = not_begun(Path::new("d"), &error, last, &messages);
            let text = |is_over: bool| {
                let (reader, writer) = io::pipe().unwrap();
                let messages = Output::new(writer, Format::Raw, Line::default(), None).unwrap();
                let mut interruption = Interruption::default();
                interruption.if_not_run = last;
                if is_over {
                    interruption.decide(Outcome::not_created("a test"));
                }
                interruption.not_begun(failure.record, &messages);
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
            messages.message("the end");
            let at_once = read(&messages, reader);
            assert!(!at_once.contains("If the disks are from"), "{at_once}");
            // Also if the end is decided, and nobody reports the error.
            for told in [false, true].map(text) {
                let count = told.matches(&if_set_back(others.id, true)).count();
                assert_eq!(count, usize::from(!is_change), "{told}");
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
            let last_states = [None, Some(LastState::Given), Some(saved)];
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
                not_ended(Path::new("d"), &error, last_state, others, &messages);
                let text = read(&messages, reader);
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
    const IN_USE: &str = "The next tivisor run then warns, and tivisor restore refuses saved data of \
                          this VM with --ownership-claim continues";
    const REMOVED: &str = "somebody has removed the record, and may have started the VM without it. \
                           Before you create a new one, make sure that the VM does not run anywhere. \
                           The new record knows nothing about saved data";

    /// Everything that the user learns about the disks and these saved data. If others follow, the message
    /// about them tells for which disks these data do not fit.
    fn disks_fit(last_state: LastState, has_others: bool) -> String {
        let only = match has_others {
            true => "",
            false => " and not to those of another moment,",
        };
        match last_state {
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
                        vm.2.message(&vm.1.begin(ready, |_| (), &vm.2).unwrap_err());
                    }
                    _ => {
                        vm.begin(ready);
                        let end = match how {
                            "undone" => End::NotRun,
                            _ => End::Stopped(None),
                        };
                        vm.1.end(|_| Ok(()), || end, &vm.2);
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
                vm.1.end(|_| Ok(()), || end, &vm.2);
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
                vm.1.end(|_| Ok(()), || End::of(has_run, saved), &vm.2);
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
                vm.1.end(|_| Ok(()), || End::NotRun, &vm.2);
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
            let wait = |timeout| {
                assert!(timeout > Duration::from_secs(1) && timeout <= limit(END_TIMEOUT));
                // Something of the VM can still be there.
                vm.is(Usage::InUse, true);
                assert!(vm.1.is_ending());
                Ok(())
            };
            vm.1.end(wait, || end, &vm.2);
            vm.is(Usage::Stopped, false);
            assert!(!vm.1.is_in_use());
        }
    }

    /// Otherwise, another process could use the disks together with what is left.
    #[test]
    fn the_lock_stays_if_something_can_be_left() {
        let failed = Vm::new("failed");
        let wait = |_| panic!("nothing depends on it");
        failed.1.end(wait, || End::Failed, &failed.2);

        let left = Vm::new("left");
        let wait = |_| Err("I/O".into());
        left.1.end(wait, || End::Stopped(None), &left.2);

        let locked = Vm::new("locked");
        let other = fs::File::open(locked.0.join("lock")).unwrap();
        other.lock().unwrap();
        let start = Instant::now();
        locked.1.end(|_| Ok(()), || End::Stopped(None), &locked.2);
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
            in_end.1.end(|_| Ok(()), end, &in_end.2);
        }))
        .unwrap_err();
        let in_wait = Vm::new("wait");
        let wait = |_| panic!("a test");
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
