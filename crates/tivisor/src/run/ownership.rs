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
    RestoredFrom, Rollback, RunLock, StartRequest, Started, Unverified,
};
use tivisor::saved::SavedId;
use tivisor::vmgenid::{GenerationId, OnRestore};

use super::limit;
use crate::output::Output;

/// How long the process waits at its end, for the I/O that the host has not finished, and for others
/// that change the record. A disk that takes nothing for longer can still delay it.
pub(super) const END_TIMEOUT: Duration = Duration::from_secs(5);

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

/// What the user can do about it when saved data still have the last state.
const COPY_DISKS: &str = "The disks still fit to the last saved data. If you need these, copy the \
                          disks before anything changes them. With the copies, --ownership-claim \
                          rolled-back is right";

/// Follows an error after the warning about saved data, so that nobody deletes them for nothing.
const STILL_USABLE: &str = "this attempt has not run the guest, and the ownership record is as it was \
                            before, so saved data of the VM are as useful as before";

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
    pub(super) fn for_test(directory: PathBuf) -> Option<Self> {
        directory.exists().then_some(Self {
            directory,
            claim: Claim::Continues,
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

    /// Decides whether the VM may start, and tells the user what is wrong with it. The error is a
    /// message for the user too.
    pub(super) fn prepare(
        self,
        restored: Option<RestoredFrom>,
        messages: &Output,
    ) -> Result<Ready, String> {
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
            unverified: Unverified::Start,
            new_generation_id: new.to_bytes(),
        };
        let prepared = ownership::prepare(&store, lock, &request)
            .map_err(|e| format!("--ownership {path:?}: {}", describe(&e)))?;
        let start = prepared.start();
        // Nobody knows whether there are any (5.1).
        let loses_saved_data = start.problems.unverified && restored.is_none();
        if start.problems.unverified {
            messages.message(
                "warning: the VM was not stopped properly after its last start, so its state cannot \
                 be verified; the guest may have to repair its file systems",
            );
        }
        if loses_saved_data {
            // It is not certain yet that the guest will run.
            messages.message(
                "warning: as soon as the guest runs, saved data of the VM from after its last start \
                 cannot be used with these disks any more, because the VM starts without them",
            );
        }
        if start.generation_id_changed && restored.is_none() {
            messages.message("the VM gets a new VM Generation ID");
        }
        Ok(Ready {
            path,
            store,
            is_restore: restored.is_some(),
            loses_saved_data,
            prepared,
        })
    }
}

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
        _ => refusal.to_string(),
    }
}

/// The VM may start, and nothing says so yet.
pub(super) struct Ready {
    path: PathBuf,
    store: FileStore,
    is_restore: bool,
    /// The user was warned about that.
    loses_saved_data: bool,
    prepared: Prepared,
}

impl Ready {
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
        still_usable(self.loses_saved_data, error)
    }

    /// The VM has to end before it runs, so nothing is written.
    pub(super) fn give_up(self, messages: &Output) {
        if self.loses_saved_data {
            messages.message(STILL_USABLE);
        }
    }

    /// Writes that the VM is in use. The error is a message for the user.
    fn begin(self, messages: &Output) -> Result<InUse, String> {
        let Self {
            path,
            store,
            is_restore,
            loses_saved_data,
            prepared,
        } = self;
        match prepared.begin(&store) {
            Ok(started) => Ok(InUse {
                path,
                store,
                is_restore,
                loses_saved_data,
                started,
            }),
            Err(e @ OwnershipError::Unknown(_)) => {
                // At once, because nobody reports the error if a signal ends the process now.
                warn(&path, &e, messages);
                Err(format!("--ownership {path:?}: {e}"))
            }
            Err(e) => {
                // Whoever else has changed the record can also have run the VM.
                let is_as_before = matches!(e, OwnershipError::Store(_));
                let error = format!("--ownership {path:?}: {e}");
                Err(still_usable(loses_saved_data && is_as_before, error))
            }
        }
    }
}

/// This is no part of the error, as every other advice.
fn still_usable(loses_saved_data: bool, error: String) -> String {
    match loses_saved_data {
        true => format!("{error}\nhint: {STILL_USABLE}"),
        false => error,
    }
}

/// How the VM has ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum End {
    /// It has done nothing at all, so everything is as before.
    NotRun,
    /// By itself, or because somebody wanted that. `Some` if these saved data have its last state.
    Stopped(Option<SavedId>),
    /// The guest has turned its power off, but not all of the VM could end.
    Incomplete,
    /// With an error.
    Failed,
}

/// The record says that the VM is in use. This has the lock.
pub(super) struct InUse {
    path: PathBuf,
    store: FileStore,
    is_restore: bool,
    /// See [`Ready::loses_saved_data`].
    loses_saved_data: bool,
    started: Started,
}

impl InUse {
    /// Writes how the VM has ended, and lets the lock go. If that is not possible, this returns the
    /// lock.
    fn end(self, end: End, deadline: Instant, messages: &Output) -> Option<Started> {
        let Self {
            path,
            store,
            is_restore,
            loses_saved_data,
            started,
        } = self;
        let store = store.with_deadline(deadline);
        let (result, saved_fit) = match end {
            End::NotRun => (ownership::undo(&store, started), is_restore),
            End::Stopped(saved) => {
                let generations = started.record().contents().generations.clone();
                let result = ownership::finish(&store, started, &generations, saved);
                (result, saved.is_some())
            }
            End::Incomplete | End::Failed => return Some(started),
        };
        let Err(e) = result else {
            if end == End::NotRun && loses_saved_data {
                messages.message(STILL_USABLE);
            }
            return None;
        };
        warn(&path, &e, messages);
        if saved_fit {
            messages.message(COPY_DISKS);
        }
        e.started.map(|started| *started)
    }
}

/// The record stays as it is.
fn warn(path: &Path, reason: &dyn std::fmt::Display, messages: &Output) {
    messages.message(&format!(
        "warning: --ownership {path:?}: {reason}; {IN_USE}"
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
    pub(super) fn begin(&self, ready: Ready, messages: &Output) -> Result<(), String> {
        assert!(self.is_in_use(), "it was not announced");
        match ready.begin(messages) {
            Ok(in_use) => {
                self.set(Stage::Running(in_use));
                Ok(())
            }
            Err(e) => {
                self.set(Stage::Unused);
                Err(e)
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
        let lock = in_use.end(end, deadline, messages);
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
    /// VM has ended. Only if that is so, which is after [`Self::wait`] has taken too long. `disks_fit`
    /// tells whether the disks still fit to saved data.
    pub(super) fn warn_if_in_use(&self, disks_fit: impl FnOnce() -> bool, messages: &Output) {
        if !self.is_in_use() {
            return;
        }
        let Some(path) = self.0.path.get() else {
            return;
        };
        let reason = "the process ends before the record says how the VM has ended";
        warn(path, &reason, messages);
        if disks_fit() {
            messages.message(COPY_DISKS);
        }
    }
}

/// How long the threads wait at the end.
fn patience() -> Duration {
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
    use std::fs;
    use std::io::Read;
    use std::panic::{AssertUnwindSafe, catch_unwind};

    use tivisor::ownership::{Contents, Owner, Record, RecordStore, Usage};

    use super::super::end::{self, Cause, Interruption, Outcome};
    use super::*;
    use crate::output::{Format, Line};

    /// A VM that is in use.
    struct Vm(PathBuf, Ownership, Output);

    impl Vm {
        fn new(name: &str) -> Self {
            let (vm, ready) = Self::prepared(name);
            assert!(!vm.1.is_in_use());
            vm.1.announce(&ready);
            assert!(vm.1.is_in_use());
            vm.1.begin(ready, &vm.2).unwrap();
            vm.is(Usage::InUse, true);
            vm
        }

        /// It does not use its record yet.
        fn prepared(name: &str) -> (Self, Ready) {
            let (vm, ready, _) = Self::prepared_after(name, Usage::Stopped);
            (vm, ready)
        }

        /// The same if this was the last use, and with the messages.
        fn prepared_after(name: &str, usage: Usage) -> (Self, Ready, io::PipeReader) {
            let name = format!("tivisor-ownership-{}-{name}", std::process::id());
            let path = std::env::temp_dir().join(name);
            fs::create_dir(&path).unwrap();
            let contents = Contents {
                owner: Owner {
                    host: HostId::of_this_host().unwrap(),
                    number: 1,
                },
                generations: Generations::default(),
                usage,
                generation_id: [7; 16],
                rollback: None,
                saved_state: None,
            };
            let store = FileStore::open(&path).unwrap();
            store
                .replace(None, &Record::new(contents).unwrap())
                .unwrap();
            let (reader, writer) = io::pipe().unwrap();
            let messages = Output::new(writer, Format::Raw, Line::default(), None).unwrap();
            let arguments = Arguments::for_test(path.clone()).unwrap();
            let ready = arguments.open().unwrap().prepare(None, &messages).unwrap();
            (Self(path, Ownership::default(), messages), ready, reader)
        }

        /// All messages. There has to be one.
        fn messages(&self, mut reader: io::PipeReader) -> String {
            self.2.finish(Duration::from_secs(10));
            let mut text = [0; 1 << 16];
            let length = reader.read(&mut text).unwrap();
            String::from_utf8_lossy(&text[..length]).into()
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
            let result = end::begin_record(&Mutex::new(interruption), ready, &vm.2);
            assert_eq!(result.is_err(), is_decided);
            assert_eq!(fs::read(vm.0.join("record")).unwrap(), before);
            assert!(!vm.1.is_in_use());
        }
    }

    /// The user was warned about saved data, but the VM has not run.
    #[test]
    fn an_early_end_tells_that_saved_data_are_still_usable() {
        let (vm, ready, reader) = Vm::prepared_after("early", Usage::InUse);
        let mut interruption = Interruption::default();
        interruption.cause = Some(Cause::Terminate);
        end::begin_record(&Mutex::new(interruption), ready, &vm.2).unwrap();
        let messages = vm.messages(reader);
        assert!(messages.contains("as soon as the guest runs"), "{messages}");
        assert!(messages.contains(STILL_USABLE), "{messages}");
    }

    /// Somebody else has changed the record, and can have run the VM with its disks.
    #[test]
    fn only_an_unchanged_record_means_that_saved_data_are_still_usable() {
        for is_changed in [true, false] {
            let name = format!("changed-{is_changed}");
            let (vm, ready, _reader) = Vm::prepared_after(&name, Usage::InUse);
            if is_changed {
                let store = FileStore::open(&vm.0).unwrap();
                let last = store.read().unwrap().unwrap();
                let mut contents = last.contents().clone();
                contents.generation_id = [8; 16];
                let next = Record::new(contents).unwrap();
                store.replace(Some(last.revision()), &next).unwrap();
            } else {
                // Nothing can be written.
                fs::create_dir(vm.0.join("record.new")).unwrap();
            }
            vm.1.announce(&ready);
            let error = vm.1.begin(ready, &vm.2).unwrap_err();
            assert_eq!(error.contains(STILL_USABLE), !is_changed, "{error}");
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
