//! The store of the UEFI variables, as far as the record needs it, and everything that people can do with
//! it: 6 and 10 in `docs/spec/03-firmware-boot/06-variable-service.md`.
//!
//! Two crates use this file. `tivisor` uses it with [`Model`], and `tivisor-variables` with the model
//! and the real store together. The module above has `ownership` `SavedId` and the function `saved_id`.

use std::cell::RefCell;
use std::collections::HashSet;
use std::fmt::Debug;
use std::path::Path;

use super::ownership::*;
use super::{SavedId, saved_id};

/// The files of the other process (6.3 and 6.4). A content is one byte.
pub trait Store: Clone + Debug {
    /// An empty directory for a new store.
    fn new(id: StoreId) -> Self;
    fn id(&self) -> StoreId;
    fn valid(&self) -> &[Generation];
    fn prepared(&self) -> &[Generation];

    /// The candidate, and what else a start has to know. The error is a refusal of that process.
    fn open(&self, record: &Contents) -> Result<(Option<Generation>, VariableStore), &'static str>;

    /// A new generation with other content (10.3) or the same (6.5), or without `content` that of the
    /// record. `None` if that process refuses it.
    fn prepare(&mut self, record: &Contents, content: Option<u8>) -> Option<Generation>;

    fn activate(&mut self, used: &Generation);

    /// The guest changes a variable.
    fn change(&mut self, last: &Generation, content: u8) -> Generation;
}

/// The rules, written without files.
#[derive(Debug, Clone)]
pub struct Model {
    id: StoreId,
    pub valid: Vec<Generation>,
    pub prepared: Vec<Generation>,
}

/// A generation with this content.
pub fn generation(store: StoreId, owner: u64, sequence: u64, content: u8) -> Generation {
    let mut hash = vec![content; 33];
    hash[0] = 1;
    Generation {
        store,
        number: GenerationNumber { owner, sequence },
        hash,
    }
}

impl Store for Model {
    fn new(id: StoreId) -> Self {
        Self {
            id,
            valid: Vec::new(),
            prepared: Vec::new(),
        }
    }

    fn id(&self) -> StoreId {
        self.id
    }

    fn valid(&self) -> &[Generation] {
        &self.valid
    }

    fn prepared(&self) -> &[Generation] {
        &self.prepared
    }

    fn open(&self, record: &Contents) -> Result<(Option<Generation>, VariableStore), &'static str> {
        if self.valid.is_empty() && self.prepared.is_empty() {
            return Ok((None, VariableStore::empty()));
        }
        let recorded = record.generations.variables.as_ref();
        let newest = self.valid.iter().max_by_key(|valid| valid.number);
        let store = |unused| {
            let store = VariableStore::new(unused).unwrap();
            newest
                .cloned()
                .into_iter()
                .fold(store, VariableStore::with_newest)
        };
        if recorded.is_some_and(|recorded| recorded.store != self.id) {
            // The VMM refuses this, and shows both, and what somebody may have changed.
            let unused = self.prepared.iter();
            let unused = unused.filter(|prepared| Some(prepared.number) > newest.map(|v| v.number));
            let unused = store(unused.cloned().collect());
            let newest = newest.or(self.prepared.iter().max_by_key(|prepared| prepared.number));
            return Ok((newest.cloned(), unused));
        }
        let number = newest.map(|valid| valid.number);
        let owners = self.valid.iter().map(|valid| valid.number.owner);
        if owners.max() > Some(record.owner.number) {
            return Err("the number of the owner is too small");
        }
        let (named, unused): (Vec<_>, Vec<_>) = self
            .prepared
            .iter()
            .filter(|prepared| Some(prepared.number) > number)
            .cloned()
            .partition(|prepared| Some(prepared) == recorded);
        let usable = self
            .valid
            .iter()
            .filter(|valid| valid.number.owner == record.owner.number || Some(*valid) == recorded);
        let candidate = usable.chain(&named).max_by_key(|usable| usable.number);
        if candidate.is_some_and(|candidate| Some(candidate.number) < number) {
            return Err("the variables are older than the newest ones");
        }
        Ok((candidate.cloned(), store(unused)))
    }

    fn prepare(&mut self, record: &Contents, content: Option<u8>) -> Option<Generation> {
        let recorded = record.generations.variables.clone();
        let is_new = self.valid.is_empty() && self.prepared.is_empty();
        let found = self.open(record).ok()?.0;
        let is_same_store = recorded.as_ref().is_none_or(|r| r.store == self.id);
        if !is_new && !(found.is_some() && is_same_store) {
            return None;
        }
        let owner = record.owner.number;
        let all = self.valid.iter().chain(&self.prepared).chain(&recorded);
        let own = all.filter(|generation| generation.number.owner == owner);
        let last = own.map(|generation| generation.number.sequence).max();
        self.prepared
            .retain(|prepared| Some(prepared) == recorded.as_ref());
        let Some(content) = content else {
            assert_eq!(found, recorded);
            return found;
        };
        let new = generation(self.id, owner, last.unwrap_or(0) + 1, content);
        self.prepared.push(new.clone());
        Some(new)
    }

    fn activate(&mut self, used: &Generation) {
        if self.prepared.contains(used) {
            self.add(used);
        }
        self.prepared.clear();
    }

    fn change(&mut self, last: &Generation, content: u8) -> Generation {
        let GenerationNumber { owner, sequence } = last.number;
        let new = generation(self.id, owner, sequence + 1, content);
        self.add(&new);
        new
    }
}

impl Model {
    /// Only the last two stay (6.2).
    fn add(&mut self, new: &Generation) {
        self.valid.push(new.clone());
        let superfluous = self.valid.len().saturating_sub(2);
        self.valid.drain(..superfluous);
    }
}

/// The record of a VM that nobody else uses.
struct MemoryRecord(RefCell<Option<Record>>);

impl MemoryRecord {
    fn new(contents: &Contents) -> Self {
        Self(RefCell::new(Some(Record::new(contents.clone()).unwrap())))
    }

    fn contents(&self) -> Contents {
        self.0.borrow().as_ref().unwrap().contents().clone()
    }
}

impl RecordStore for MemoryRecord {
    fn read(&self) -> Result<Option<Record>, StoreError> {
        Ok(self.0.borrow().clone())
    }

    fn replace(&self, expected: Option<Revision>, record: &Record) -> Result<(), ReplaceError> {
        let mut stored = self.0.borrow_mut();
        if stored.as_ref().map(|stored| stored.revision()) != expected {
            return Err(ReplaceError::Conflict);
        }
        *stored = Some(record.clone());
        Ok(())
    }

    fn accepts_lock(&self, _: &RunLock) -> Result<bool, StoreError> {
        Ok(true)
    }
}

fn this_host() -> HostId {
    HostId::new(b"here").unwrap()
}

const ID: [u8; 16] = [1; 16];
const EVERYTHING: Claim = Claim::RolledBack(Rollback::ALL);

/// Everything of a VM from one moment.
#[derive(Debug, Clone)]
struct Backup<S> {
    record: Contents,
    files: S,
    disk: u8,
}

/// What the VM has saved last.
#[derive(Debug, Clone)]
struct Saved {
    id: SavedId,
    variables: Generation,
    /// The disks from the moment of the save.
    disk: u8,
}

/// One VM with its record, its store, a copy of both, and its last saved data.
#[derive(Debug, Clone)]
struct World<S> {
    record: Contents,
    /// Whether the VM has not run elsewhere since the record was written.
    is_record_last: bool,
    files: S,
    backup: Backup<S>,
    saved: Option<Saved>,
    /// The content that the variables of the VM really have.
    content: u8,
    /// What is on its disks, which are always the last ones. TiVisor cannot know that.
    disk: u8,
    /// So that each store, save and content is another one.
    last_name: u8,
}

/// From where the VM gets its variables.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Source {
    Store,
    Saved,
    /// Like `Saved`, but into a new store (7.6).
    SavedWithNewStore,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum End {
    /// It ends before anything runs, and the record is as before.
    Undone,
    /// It is killed after the record was written, before anything runs.
    KilledEarly,
    /// The other process uses the generation, and then the VM ends before anything of it runs.
    OnlyVariables,
    /// The guest changes a variable, and is killed.
    Killed,
    /// The guest changes a variable, and stops.
    Stopped,
    /// The same two, but the guest only changes its disks. So no variable shows that it has run.
    KilledUnchanged,
    StoppedUnchanged,
    /// The VM is saved without a change, and stops.
    Saved,
    /// The same, but it was only paused: nothing has run, and what was prepared stays that way.
    SavedEarly,
    /// The other process fails while the guest runs, twice. Each time, the VM is reset, and a new process
    /// opens the store. The second time, the VM only gets to this step. Not in [`ENDS`], because that
    /// would be too many worlds.
    Reset {
        /// The guest changes a variable before each fault.
        changes: bool,
        step: ResetStep,
    },
}

/// 7 in `docs/spec/05-isolation/03-launcher.md`.
#[derive(Debug, Clone, Copy, PartialEq)]
enum ResetStep {
    /// The new process has prepared the variables, and the record still has the last ones. This is also
    /// what is there if nobody knows whether the record was written, and it was not.
    Prepared,
    /// The record has the new ones, and nobody has told the new process yet.
    Recorded,
    /// The guest runs again, and stops.
    Runs,
}

const ENDS: [End; 9] = [
    End::Undone,
    End::KilledEarly,
    End::OnlyVariables,
    End::Killed,
    End::Stopped,
    End::KilledUnchanged,
    End::StoppedUnchanged,
    End::Saved,
    End::SavedEarly,
];

/// Why a VM did not start.
#[derive(Debug)]
enum Refused {
    /// The other process has refused it.
    Store(&'static str),
    /// The rules of the record.
    Record(Box<(Refusal, StartRequest)>),
}

/// A start that was allowed.
#[derive(Debug)]
struct Allowed<S> {
    after: World<S>,
    start: Start,
}

impl<S: Store> World<S> {
    fn new() -> Self {
        // Whoever creates a VM prepares its first generation.
        let store = StoreId::from_bytes([0x77; 16]);
        let mut files = S::new(store);
        let empty = Contents::of_new_vm(this_host(), ID, None);
        let first = files.prepare(&empty, Some(1)).unwrap();
        assert_eq!(first, generation(store, 1, 1, 1));
        let record = Contents::of_new_vm(this_host(), ID, Some(first));
        Self {
            backup: Backup {
                record: record.clone(),
                files: files.clone(),
                disk: 1,
            },
            record,
            is_record_last: true,
            files,
            saved: None,
            content: 1,
            disk: 1,
            last_name: 1,
        }
    }

    fn name(&mut self) -> u8 {
        self.last_name += 1;
        self.last_name
    }

    fn recorded(&self) -> &Generation {
        self.record.generations.variables.as_ref().unwrap()
    }

    /// What happens to a VM that starts. After an error, nothing has changed.
    fn start(
        &self,
        directory: &Path,
        claim: Claim,
        from: Source,
        end: End,
    ) -> Result<Allowed<S>, Refused> {
        let mut new = self.clone();
        let store = MemoryRecord::new(&self.record);
        if from == Source::SavedWithNewStore {
            let name = new.name();
            new.files = S::new(StoreId::from_bytes([name; 16]));
        } else if new.files.valid().is_empty() && new.files.prepared().is_empty() {
            // An empty directory is only a new store if somebody says so.
            return Err(Refused::Store("there are no variables"));
        }
        let (found, mut variables) = new.files.open(&self.record).map_err(Refused::Store)?;
        let restored = match (from, &self.saved) {
            (Source::Store, _) => None,
            (_, Some(saved)) => {
                variables = variables.with_saved(saved.variables.clone());
                let keeps_generation_id = false;
                Some(RestoredFrom {
                    id: saved.id,
                    keeps_generation_id,
                })
            }
            (_, None) => panic!("there are no saved data"),
        };
        let request_restored = restored;
        let request = StartRequest {
            host: this_host(),
            number: None,
            cause: Cause::Requested {
                claim,
                accepted: None,
            },
            restored,
            found: Generations {
                variables: found.clone(),
                tpm: None,
            },
            variables: Some(variables),
            unverified: Unverified::Start,
            new_generation_id: ID,
        };
        let current = read(&store, RunLock::take(directory).unwrap()).unwrap();
        let prepared = current.prepare(&request);
        assert_eq!(store.contents(), self.record);
        let mut prepared = prepared.map_err(|e| match e {
            OwnershipError::Refused(refusal) => Refused::Record(Box::new((refusal, request))),
            e => panic!("{e}"),
        })?;

        let source = match (from, claim, &self.saved) {
            (Source::Store, ..) | (_, Claim::Continues, _) => found.clone().unwrap(),
            (_, _, Some(saved)) => saved.variables.clone(),
            (_, _, None) => unreachable!(),
        };
        let content = source.hash[1];
        // With an older copy of the record and of the store, nobody can find out what is missing.
        if self.is_record_last {
            self.check_start(&source, from, prepared.start());
        }
        // Whoever does not say that the VM continues can have set its disks back (6.5).
        let is_new = prepared.start().generation_id_changed;
        assert!(is_new || claim == Claim::Continues, "{claim:?}: {self:?}");
        let used = match prepared.start().variables {
            VariablesAtStart::AsFound => new.files.prepare(&self.record, None),
            VariablesAtStart::New => new.files.prepare(&self.record, Some(content)),
            VariablesAtStart::NotKept => panic!("it has variables"),
        };
        let used = used.expect("that process accepts it too");
        prepared.set_variables(used.clone()).unwrap();
        let start = prepared.start().clone();
        let mut started = prepared.begin(&store).unwrap();
        assert!(!started.record().contents().variables_chosen);

        let last = match end {
            End::Undone => {
                undo(&store, started).unwrap();
                assert_eq!(store.contents(), self.record);
                // The new store stays unused. In the old one, what was prepared can still be there.
                if from == Source::SavedWithNewStore {
                    new.files = self.files.clone();
                }
                return Ok(Allowed { after: new, start });
            }
            End::KilledEarly | End::SavedEarly => used,
            End::OnlyVariables => {
                new.files.activate(&used);
                if let (Some(restored), Some(saved)) = (request_restored, &self.saved) {
                    let goes_back = started.accepts_again(restored.id, &saved.variables, &used);
                    // A new generation is never the one of the saved data.
                    let is_same = claim == Claim::Continues && used == saved.variables;
                    assert_eq!(goes_back, is_same, "{self:?}");
                    if goes_back {
                        undo(&store, started).unwrap();
                        assert_eq!(store.contents(), self.record);
                        // The same command works again, also if the process is killed then.
                        let again = new.start(directory, claim, from, End::KilledEarly);
                        assert_eq!(again.unwrap().after.recorded(), &used);
                        return Ok(Allowed { after: new, start });
                    }
                }
                used
            }
            End::Saved => {
                new.files.activate(&used);
                used
            }
            End::Reset { changes, step } => {
                new.files.activate(&used);
                let mut last = used;
                for step in [ResetStep::Runs, step] {
                    if changes {
                        new.disk = new.name();
                        last = new.files.change(&last, new.disk);
                    }
                    let record = started.record().contents().clone();
                    let (found, variables) = new.files.open(&record).unwrap();
                    assert_eq!(found.as_ref(), Some(&last));
                    let reopened = started.reopen_variables(found, variables).unwrap();
                    assert_eq!(reopened.is_new(), changes);
                    let content = changes.then_some(last.hash[1]);
                    last = new.files.prepare(&record, content).unwrap();
                    if step == ResetStep::Prepared {
                        break;
                    }
                    started
                        .renew_variables(&store, reopened, last.clone())
                        .unwrap();
                    // As with any reset: the disks are the same, so the guest gets no other ID.
                    let id = started.record().contents().generation_id;
                    assert_eq!(id, record.generation_id);
                    if step == ResetStep::Recorded {
                        break;
                    }
                    new.files.activate(&last);
                }
                last
            }
            End::KilledUnchanged | End::StoppedUnchanged => {
                new.files.activate(&used);
                new.disk = new.name();
                used
            }
            End::Killed | End::Stopped => {
                new.files.activate(&used);
                let name = new.name();
                new.disk = name;
                new.files.change(&used, name)
            }
        };
        new.content = last.hash[1];
        let is_saved = matches!(end, End::Saved | End::SavedEarly);
        let id = is_saved.then(|| saved_id(new.name()));
        if let Some(id) = id {
            new.saved = Some(Saved {
                id,
                variables: last.clone(),
                disk: new.disk,
            });
        }
        if is_saved
            || matches!(
                end,
                End::Stopped
                    | End::StoppedUnchanged
                    | End::OnlyVariables
                    | End::Reset {
                        step: ResetStep::Runs,
                        ..
                    }
            )
        {
            let last = Generations {
                variables: Some(last),
                tpm: None,
            };
            finish(&store, started, &last, id).unwrap();
        } else {
            drop(started);
        }
        new.record = store.contents();
        new.is_record_last = true;
        assert_eq!(new.recorded().store, new.files.id());
        Ok(Allowed { after: new, start })
    }

    /// What has to be true for every start that is allowed.
    fn check_start(&self, source: &Generation, from: Source, start: &Start) {
        if from != Source::SavedWithNewStore {
            assert_eq!(self.files.id(), self.recorded().store, "{self:?}");
        }
        if self.record.variables_chosen && from == Source::Store {
            assert_eq!(source, self.recorded(), "{self:?}");
        }
        let Some(replaced) = start.replaced else {
            // Nobody starts with other variables than the last ones without a warning.
            let Problems {
                mismatch,
                unverified,
                ..
            } = start.problems;
            assert!(
                source.hash[1] == self.content || mismatch || unverified,
                "{self:?}"
            );
            assert!(from == Source::Store || source.hash[1] == self.content);
            return;
        };
        assert_ne!(from, Source::Store);
        let is_other = source.store != self.recorded().store;
        assert_eq!(replaced.is_from_other_store, is_other);
        // After a VM was not stopped, a store that was set back to the save looks like the last one.
        let newest = self.files.valid().iter().max_by_key(|valid| valid.number);
        let store = VariableStore::default();
        let store = newest
            .cloned()
            .into_iter()
            .fold(store, VariableStore::with_newest);
        let as_recorded = Ok((Some(source.clone()), store));
        let looks_unchanged =
            self.record.usage == Usage::InUse && self.files.open(&self.record) == as_recorded;
        if source.hash[1] != self.content && !looks_unchanged {
            assert!(replaced.loses_changes, "{self:?}");
        }
    }

    /// The VM has gone on under the number of a former owner, after that one had lost it (6.4). It
    /// starts, and changes two variables: only the last two generations stay, so the store does not have
    /// the one of the record any more. Nobody has told that to the record.
    fn go_on_as_former_owner(&self) -> Option<Self> {
        let recorded = self.recorded();
        let is_former = recorded.number.owner < self.record.owner.number;
        let is_last = |last: &&Generation| last.number == recorded.number;
        let newest = self.files.valid().iter().max_by_key(|valid| valid.number);
        let last = newest.filter(is_last)?.clone();
        if !is_former || self.record.variables_chosen || last != *recorded {
            return None;
        }
        let mut changed = self.clone();
        changed.files.activate(&last);
        let names = [changed.name(), changed.name()];
        [_, changed.content] = names;
        changed.disk = changed.content;
        changed.is_record_last = false;
        names
            .iter()
            .fold(last, |last, name| changed.files.change(&last, *name));
        Some(changed)
    }

    /// Somebody starts the VM without `--ownership`, and so without its store. Only the disks can show it.
    fn run_without_record(&self) -> Option<Self> {
        let mut changed = self.clone();
        changed.disk = changed.name();
        changed.is_record_last = false;
        // A second time changes nothing that matters.
        self.is_record_last.then_some(changed)
    }

    /// The record was not found, for example because its file system was not mounted. Somebody creates a new
    /// one for the same store, and the VM runs with it. Then the old one is there again.
    fn run_with_new_record(&self, directory: &Path) -> Option<Self> {
        let newest = self.files.valid().iter().max_by_key(|valid| valid.number)?;
        let new = Self {
            backup: Backup {
                record: self.record.clone(),
                files: self.files.clone(),
                disk: self.disk,
            },
            record: Contents::of_new_vm(this_host(), ID, Some(newest.clone())),
            is_record_last: false,
            ..self.clone()
        };
        let start = new.start(directory, Claim::Continues, Source::Store, End::Stopped);
        self.is_record_last.then_some(start.ok()?.after)
    }

    /// Whoever is refused gets a warning if the record can be an older copy, or if the store was used
    /// twice, whatever the reason is.
    fn check_warning(&self, request: &StartRequest) {
        let recorded = self.recorded();
        let owner = self.record.owner.number;
        let newest = self.files.valid().iter().max_by_key(|valid| valid.number);
        let known = [newest, request.variables.as_ref().unwrap().saved()];
        let known = known.into_iter().flatten();
        let prepared = self.files.prepared().iter();
        let all = known.clone().chain(prepared);
        let mut all = all.filter(|known| known.store == recorded.store);
        let is_other = self.files.id() != recorded.store
            && !(self.files.valid().is_empty() && self.files.prepared().is_empty());

        // Only what the VM has done since a start that this record knows is usual.
        let was_killed = self.record.usage == Usage::InUse && recorded.number.owner == owner;
        let is_newer = all.clone().any(|known| known.number.owner > owner)
            || known
                .filter(|known| known.store == recorded.store && known.number > recorded.number)
                .any(|known| !was_killed || known.number.owner != owner);
        let is_fork = all.any(|known| known.number == recorded.number && known != recorded);
        let mut expected = Vec::new();
        expected.extend(is_other.then_some(Evidence::OtherStore));
        expected.extend(is_newer.then_some(Evidence::OldRecord));
        expected.extend(is_fork.then_some(Evidence::TwoHistories));
        assert_eq!(evidence(&self.record, request), expected, "{self:?}");
    }

    /// All generations that a message about this start has.
    fn shown(&self, request: &StartRequest) -> String {
        let store = request.variables.as_ref().unwrap();
        let found = request.found.variables.as_ref().or(store.newest());
        let all = found.into_iter().chain(store.prepared());
        let all = all.chain(store.saved()).chain([self.recorded()]);
        all.map(|shown| format!("{shown}\n")).collect()
    }

    fn choose(&self, directory: &Path, to: &Generation) -> Self {
        let store = MemoryRecord::new(&self.record);
        let choose = |discards_saved| {
            let choice = VariablesChoice {
                host: this_host(),
                revision: store.read().unwrap().unwrap().revision(),
                to: to.clone(),
                discards_saved,
            };
            choose_variables(&store, RunLock::take(directory).unwrap(), &choice)
        };
        // The memory of the VM is not given up by the way.
        if let Some(id) = self.record.saved_state {
            let refused = choose(false).unwrap_err();
            let expected = Refusal::HasSavedState(id);
            assert!(matches!(refused, OwnershipError::Refused(e) if e == expected));
            assert_eq!(store.contents(), self.record);
        }
        choose(true).unwrap();
        Self {
            record: store.contents(),
            content: to.hash[1],
            ..self.clone()
        }
    }

    /// All worlds after one more step.
    fn next(&self, directory: &Path) -> Vec<Self> {
        let mut all = Vec::new();
        for end in ENDS {
            for claim in [Claim::Continues, Claim::DiscardsSaved, EVERYTHING] {
                let start = self.start(directory, claim, Source::Store, end);
                all.extend(start.ok().map(|start| start.after));
            }
            if self.saved.is_none() {
                continue;
            }
            for (claim, from) in [
                (Claim::Continues, Source::Saved),
                (EVERYTHING, Source::Saved),
                (EVERYTHING, Source::SavedWithNewStore),
            ] {
                let start = self.start(directory, claim, from, end);
                all.extend(start.ok().map(|start| start.after));
            }
        }
        for generation in self.files.valid().iter().chain(self.files.prepared()) {
            all.push(self.choose(directory, generation));
        }
        // Somebody changes the keys, but does not always choose them.
        let mut changed = self.clone();
        let name = changed.name();
        if let Some(keys) = changed.files.prepare(&self.record, Some(name)) {
            all.push(changed.choose(directory, &keys));
            all.push(changed);
        }
        let (created, first) = self.create_store();
        all.push(created.choose(directory, &first));
        all.push(created);
        // The VM gets another owner, on the same host. Once is enough to have older generations.
        if self.record.usage == Usage::Stopped && self.record.owner.number == 1 {
            let mut moved = self.clone();
            moved.record.owner.number = 2;
            all.push(moved);
        }
        all.extend(self.go_on_as_former_owner());
        all.extend(self.run_without_record());
        all.extend(self.run_with_new_record(directory));
        let backup = Backup {
            record: self.record.clone(),
            files: self.files.clone(),
            disk: self.disk,
        };
        all.push(Self {
            backup,
            ..self.clone()
        });
        let files = self.backup.files.clone();
        all.push(Self {
            files,
            ..self.clone()
        });
        all
    }

    /// The store was lost (10.3). The user has to choose what is in the new one.
    fn create_store(&self) -> (Self, Generation) {
        let mut created = self.clone();
        let name = created.name();
        created.files = S::new(StoreId::from_bytes([name; 16]));
        let first = created.files.prepare(&self.record, Some(name)).unwrap();
        (created, first)
    }

    /// Each variables that the message shows and that belong to a later owner, copied to a new store with a
    /// new record.
    fn create_from(&self, request: &StartRequest) -> Vec<Self> {
        let store = request.variables.as_ref().unwrap();
        let shown = request.found.variables.iter().chain(store.newest());
        let shown = shown.chain(store.prepared());
        let is_later = |shown: &&Generation| shown.number.owner > self.record.owner.number;
        let copy = |from: &Generation| {
            let mut copy = self.clone();
            let name = copy.name();
            copy.files = S::new(StoreId::from_bytes([name; 16]));
            copy.content = from.hash[1];
            let empty = Contents::of_new_vm(this_host(), ID, None);
            let first = copy.files.prepare(&empty, Some(copy.content));
            copy.record = Contents::of_new_vm(this_host(), ID, first);
            copy
        };
        shown.filter(is_later).map(copy).collect()
    }

    /// Does whatever a refusal tells, until the VM starts. A person would only do what fits to the
    /// disks, but each step has to lead on. `shown` is what the user has seen so far.
    fn follow(&self, directory: &Path, claim: Claim, from: Source, steps: usize, shown: &str) {
        // Nothing may be lost that has not run yet, so that what is prepared stays as it is.
        let refused = match self.start(directory, claim, from, End::KilledEarly) {
            Ok(start) => return self.check_losses(from, &start, shown),
            Err(refused) => refused,
        };
        assert!(steps < 3, "after {shown}: {self:?}");
        let (refusal, request) = match refused {
            Refused::Record(refused) => *refused,
            // Only whoever has chosen an older generation without a reason gets this (6.7).
            Refused::Store(text) => {
                assert_eq!((steps, self.record.variables_chosen), (0, true), "{text}");
                let newest = self.files.valid().iter().max_by_key(|valid| valid.number);
                let shown = format!("{shown}\n{}", newest.unwrap());
                let chosen = self.choose(directory, newest.unwrap());
                return chosen.follow(directory, claim, from, steps + 1, &shown);
            }
        };
        if from != Source::SavedWithNewStore {
            self.check_warning(&request);
        }
        let shown = format!("{shown}\n{}", self.shown(&request));
        let mut can_go_on = false;
        for step in refusal.steps(&request) {
            let (next, claim, from) = match step {
                Step::Claim(claim) => (self.clone(), claim, from),
                Step::Restore(id) => {
                    assert_eq!(self.saved.as_ref().map(|saved| saved.id), Some(id));
                    (self.clone(), Claim::Continues, Source::Saved)
                }
                Step::Choose(to) => {
                    assert!(shown.contains(&to.to_string()), "{to} {shown}");
                    let chosen = self.choose(directory, &to);
                    if from == Source::Store {
                        // The choice always counts, whatever is claimed.
                        for claim in [Claim::Continues, Claim::Unknown, EVERYTHING] {
                            let start = chosen.start(directory, claim, from, End::KilledEarly);
                            assert_eq!(start.unwrap().after.content, to.hash[1], "{self:?}");
                        }
                    }
                    (chosen, claim, from)
                }
                Step::RestoreIntoNewStore if self.saved.is_none() => continue,
                Step::RestoreIntoNewStore => (self.clone(), EVERYTHING, Source::SavedWithNewStore),
                Step::CreateStore => {
                    let (created, first) = self.create_store();
                    (created.choose(directory, &first), claim, from)
                }
                Step::CreateFrom => {
                    // A new record begins with the first number again, but the store has a later one.
                    let copies = self.create_from(&request);
                    can_go_on |= !copies.is_empty();
                    for copy in copies {
                        let claim = match from {
                            Source::Store => Claim::Continues,
                            // The new record does not know the saved data.
                            Source::Saved | Source::SavedWithNewStore => EVERYTHING,
                        };
                        copy.follow(directory, claim, from, steps + 1, &shown);
                    }
                    continue;
                }
            };
            can_go_on = true;
            next.follow(directory, claim, from, steps + 1, &shown);
        }
        assert!(can_go_on, "{shown}: {self:?}");
    }

    /// Whoever has followed the refusals has seen everything that this start gives up.
    fn check_losses(&self, from: Source, allowed: &Allowed<S>, shown: &str) {
        let Allowed { after, start } = allowed;
        // Then the start itself has a warning.
        if from == Source::SavedWithNewStore || start.replaced.is_some_and(|r| r.loses_changes) {
            return;
        }
        // Somebody has chosen these before, and not because a refusal told that.
        if from == Source::Store && self.record.variables_chosen && shown.is_empty() {
            return;
        }
        let newest = self.files.valid().iter().max_by_key(|valid| valid.number);
        let is_unused = |prepared: &&Generation| {
            Some(prepared.number) > newest.map(|newest| newest.number)
                && *prepared != self.recorded()
        };
        let unused = self.files.prepared().iter().filter(is_unused);
        // An older one was already given up when somebody has chosen others.
        let last = newest.filter(|newest| newest.hash[1] == self.content);
        for lost in last.into_iter().chain(unused) {
            if lost.hash[1] == after.content || shown.contains(&lost.to_string()) {
                continue;
            }
            // The other process tells which ones it has removed (6.7), and nobody has chosen them.
            let is_told = self.files.prepared().contains(lost) && !start.problems.mismatch;
            assert!(is_told, "{lost} is lost after {shown:?}: {self:?}");
        }
    }

    /// The record is an older copy, and the store is the last one. Each refusal has the warning that the
    /// store proves.
    fn check_old_record(&self, directory: &Path) {
        let old = Self {
            record: self.backup.record.clone(),
            is_record_last: false,
            ..self.clone()
        };
        if old.record == self.record {
            return;
        }
        for claim in [
            Claim::Continues,
            Claim::Unknown,
            Claim::DiscardsSaved,
            EVERYTHING,
        ] {
            for from in [Source::Store, Source::Saved] {
                if from == Source::Saved && self.saved.is_none() {
                    continue;
                }
                let start = old.start(directory, claim, from, End::KilledEarly);
                if let Err(Refused::Record(refused)) = start {
                    old.check_warning(&refused.1);
                }
            }
        }
    }

    /// A VM can be saved although it has never run after its start. Its store then has the generation
    /// only as a prepared one, if this start has made it. The saved data have to be usable all the same,
    /// with each claim that a restore has.
    fn check_saves_before_the_first_run(&self, directory: &Path) {
        for claim in [Claim::Continues, Claim::DiscardsSaved, EVERYTHING] {
            let Ok(start) = self.start(directory, claim, Source::Store, End::SavedEarly) else {
                continue;
            };
            let saved = start.after;
            let restore = |claim, from| {
                let start = saved.start(directory, claim, from, End::KilledEarly);
                let after =
                    start.unwrap_or_else(|e| panic!("{claim:?}, {from:?}: {e:?}: {saved:?}"));
                after.after
            };
            let after = restore(Claim::Continues, Source::Saved);
            assert_eq!(after.recorded(), saved.recorded());
            let after = restore(EVERYTHING, Source::Saved);
            assert!(after.recorded().number > saved.recorded().number);
            assert_eq!(after.content, saved.content);
            let after = restore(EVERYTHING, Source::SavedWithNewStore);
            assert_eq!(after.content, saved.content);
        }
    }

    /// The process that keeps the variables fails, and the VM is reset, whatever its start was. However far
    /// that gets, the next start finds the last variables without any claim.
    fn check_resets(&self, directory: &Path) {
        for (claim, from) in [
            (Claim::Continues, Source::Store),
            (Claim::DiscardsSaved, Source::Store),
            (EVERYTHING, Source::Store),
            (Claim::Continues, Source::Saved),
            (EVERYTHING, Source::Saved),
            (EVERYTHING, Source::SavedWithNewStore),
        ] {
            if from != Source::Store && self.saved.is_none() {
                continue;
            }
            for changes in [false, true] {
                for step in [ResetStep::Prepared, ResetStep::Recorded, ResetStep::Runs] {
                    let end = End::Reset { changes, step };
                    let Ok(start) = self.start(directory, claim, from, end) else {
                        continue;
                    };
                    let after = start.after;
                    // What the guest has written last is there.
                    assert_eq!(after.content > self.last_name, changes, "{after:?}");
                    let start = |claim, end| after.start(directory, claim, Source::Store, end);
                    let next = start(Claim::Continues, End::Stopped).unwrap();
                    assert!(next.after.recorded().number > after.recorded().number);
                    let next = start(Claim::Continues, End::KilledEarly).unwrap();
                    assert_eq!(next.after.content, after.content, "{after:?}");
                    assert!(!next.start.problems.mismatch, "{after:?}");
                    // Saved data from before the reset do not have the last state any more.
                    if after.saved.is_some() {
                        let restored = Claim::Continues;
                        let old = after.start(directory, restored, Source::Saved, End::KilledEarly);
                        assert!(old.is_err(), "{after:?}");
                    }
                }
            }
        }
    }

    /// Whatever has happened, the user can go on, with the variables that they want.
    fn check_ways_out(&self, directory: &Path) {
        let claims = [
            Claim::Continues,
            Claim::Unknown,
            Claim::DiscardsSaved,
            EVERYTHING,
        ];
        for from in [Source::Store, Source::Saved, Source::SavedWithNewStore] {
            if from != Source::Store && self.saved.is_none() {
                continue;
            }
            for claim in claims {
                self.follow(directory, claim, from, 0, "");
            }
        }
        self.check_saves_before_the_first_run(directory);
        let Some(saved) = &self.saved else {
            return;
        };
        let from = Source::SavedWithNewStore;
        for end in ENDS {
            let after = self.start(directory, EVERYTHING, from, end).unwrap().after;
            if end == End::Undone {
                assert_eq!(after.record, self.record);
                continue;
            }
            assert_ne!(after.recorded().store, self.recorded().store);
            if !matches!(end, End::Killed | End::Stopped) {
                assert_eq!(after.content, saved.variables.hash[1]);
            }
            // The old store is wrong now, and the new one is right.
            let claim = match end {
                End::Saved | End::SavedEarly => Claim::DiscardsSaved,
                _ => Claim::Continues,
            };
            let next = after.start(directory, claim, Source::Store, End::KilledEarly);
            assert_eq!(next.unwrap().after.content, after.content);
            let old = Self {
                files: self.files.clone(),
                ..after
            };
            let result = old.start(directory, EVERYTHING, Source::Store, End::Stopped);
            assert!(result.is_err(), "{old:?}");
        }
    }
}

/// What somebody has who reads "If TiVisor refuses to start a VM" in `docs/uefi-variables.md`.
#[derive(Debug, Clone)]
struct Situation<'a, S> {
    /// With the record, the store and the disks that the command has used.
    used: World<S>,
    /// What is really the last state, and the older copies.
    real: &'a World<S>,
    /// The newest record and store still exist somewhere. If not, those that were used are the only ones.
    has_last: bool,
    /// The user wants what was in the memory of the guest, if that is possible.
    wants_memory: bool,
}

/// The lines of the table in step 3 of the document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Line {
    /// Not refused.
    Runs,
    HasRun,
    RightOnes,
    NewRecord,
    Restore,
    NewStore,
    FromDisks,
    Nothing,
}

impl<S: Store> Situation<'_, S> {
    /// The user has set the disks back on purpose, and gives up everything since then.
    fn is_set_back(&self) -> bool {
        self.used.disk != self.real.disk
    }

    /// The record that was used is the last one.
    fn has_last_record(&self) -> bool {
        self.used.is_record_last && self.used.record == self.real.record
    }

    /// The content of the newest variables. They are also right if the disks were set back, because only
    /// they have the last keys.
    fn right_content(&self) -> u8 {
        self.real.content
    }

    /// Whether these are the newest variables. An older generation can have the same content.
    fn is_right(&self, files: &S) -> bool {
        let all = |files: &S| -> Vec<Generation> {
            let all = files.valid().iter().chain(files.prepared());
            all.cloned().collect()
        };
        let mut newest = all(&self.real.files);
        newest.retain(|generation| generation.hash[1] == self.right_content());
        let newest = newest
            .into_iter()
            .max_by_key(|generation| generation.number);
        newest.is_some_and(|newest| all(files).contains(&newest))
    }

    fn has_right_store(&self) -> bool {
        self.is_right(&self.used.files)
    }

    /// Whether the user could still use it.
    fn is_right_store_left(&self) -> bool {
        let others = [&self.real.files, &self.real.backup.files];
        self.has_right_store()
            || (self.has_last && others.into_iter().any(|files| self.is_right(files)))
    }

    /// Step 2: whether the saved data fit to the disks, as far as the user can know it. The last record
    /// has the ID of those that fit to the newest disks. For others, the disks were set back to the save.
    fn saved_data_fit(&self) -> bool {
        self.used
            .saved
            .as_ref()
            .is_some_and(|saved| match self.is_set_back() {
                true => saved.disk == self.used.disk,
                false => self.has_last_record() && self.used.record.saved_state == Some(saved.id),
            })
    }

    /// Reads the table from the top, and does what the first line says that is true.
    fn go_on(mut self, directory: &Path, claim: Claim, from: Source, is_again: bool) -> Line {
        match self.used.start(directory, claim, from, End::KilledEarly) {
            // It was not refused, so nobody reads the document.
            Ok(_) if !is_again => return Line::Runs,
            Ok(allowed) => {
                self.check(&allowed, from);
                return Line::RightOnes;
            }
            Err(_) => {}
        }
        // Before the others, because nothing refuses the saved data of this record.
        let is_newest_last = match self.has_last {
            true => self.real.is_record_last,
            false => self.has_last_record(),
        };
        if !is_newest_last && !self.is_set_back() {
            return Line::HasRun;
        }
        if self.has_last && !is_again {
            // After a start without a record, it is not the last one, but it is still newer than the copy.
            let has_right_record = self.used.record == self.real.record
                && self.used.is_record_last == self.real.is_record_last;
            if !has_right_record {
                self.used.record = self.real.record.clone();
                self.used.is_record_last = self.real.is_record_last;
            }
            let has_right_store = self.has_right_store();
            let all = [&self.real.files, &self.real.backup.files];
            for files in all {
                if !self.has_right_store() {
                    self.used.files = S::clone(files);
                }
            }
            let is_changed = !has_right_record || (!has_right_store && self.has_right_store());
            if is_changed && !self.is_set_back() {
                return self.go_on(directory, Claim::Continues, from, true);
            }
        }
        if self.wants_memory && self.saved_data_fit() {
            let used = &self.used;
            let has_store = used.files.id() == used.recorded().store
                && !(used.files.valid().is_empty() && used.files.prepared().is_empty());
            let from = match has_store {
                true => Source::Saved,
                false => Source::SavedWithNewStore,
            };
            return self.last_command(directory, from, Line::Restore);
        }
        let is_store_left = |files: &S| !(files.valid().is_empty() && files.prepared().is_empty());
        let others = [&self.real.files, &self.real.backup.files];
        if !is_store_left(&self.used.files)
            && !(self.has_last && others.into_iter().any(is_store_left))
        {
            let (world, first) = self.used.create_store();
            let world = world.choose(directory, &first);
            let claim = match world.disk == self.real.disk {
                true => Claim::Continues,
                false => Claim::DiscardsSaved,
            };
            // Nothing is older than what the user has given up on purpose.
            let start = world.start(directory, claim, Source::Store, End::KilledEarly);
            return start.map_or(Line::Nothing, |allowed| {
                self.check_generation_id(&allowed.start);
                Line::NewStore
            });
        }
        self.last_command(directory, Source::Store, Line::FromDisks)
    }

    /// The command of the section to which the table points. If it is refused too, the user stops.
    fn last_command(&self, directory: &Path, from: Source, line: Line) -> Line {
        // With the newest disks, this comes first, because it refuses the wrong saved data and store.
        if from != Source::SavedWithNewStore && !self.is_set_back() {
            let end = End::KilledEarly;
            if let Ok(allowed) = self.used.start(directory, Claim::Continues, from, end) {
                self.check(&allowed, from);
                return line;
            }
        }
        // Without a restore, the claim that still protects the variables comes before the other one.
        let claims = match from {
            Source::Store => &[Claim::DiscardsSaved, EVERYTHING][..],
            _ => &[EVERYTHING],
        };
        for &claim in claims {
            if let Ok(allowed) = self.used.start(directory, claim, from, End::KilledEarly) {
                self.check(&allowed, from);
                return line;
            }
        }
        Line::Nothing
    }

    /// The guest has to notice that its disks are older.
    fn check_generation_id(&self, start: &Start) {
        let is_new = start.generation_id_changed;
        assert!(is_new || !self.is_set_back(), "{self:?}");
    }

    /// What must never happen to whoever has answered correctly.
    fn check(&self, allowed: &Allowed<S>, from: Source) {
        let Allowed { after, start } = allowed;
        self.check_generation_id(start);
        let saved = self.used.saved.as_ref();
        if from != Source::Store {
            // An old memory never gets newer disks, and the reverse.
            assert_eq!(saved.unwrap().disk, self.used.disk, "{self:?}");
        }
        // Whoever gets older keys knows it. TiVisor names all that was prepared and that it does not use.
        let is_unused = |prepared: &Generation| {
            prepared.hash[1] == self.right_content() && *prepared != *self.used.recorded()
        };
        let is_warned = start.problems.mismatch
            || self.used.files.prepared().iter().any(is_unused)
            || start.problems.unverified
            || start.replaced.is_some_and(|replaced| replaced.loses_changes)
            // The document says it, and there is no store any more that could prove it.
            || from == Source::SavedWithNewStore
            // The document says this too: nothing that is left is newer than these copies.
            || (self.is_set_back() && !self.has_last_record() && !self.is_right_store_left())
            // And this: only the lost record knows that somebody has chosen others.
            || (self.is_set_back()
                && !self.has_last_record()
                && !self.has_last
                && self.real.record.variables_chosen);
        let is_right = after.content == self.right_content();
        assert!(is_right || is_warned, "{self:?}");
    }
}

impl<S: Store> World<S> {
    /// Whoever follows the document, and answers its questions correctly, never uses what does not fit
    /// together. Everything that was used can be older than the rest. Returns the lines that were used.
    fn check_document(&self, directory: &Path) -> HashSet<Line> {
        let mut lines = HashSet::new();
        let empty = || S::new(self.files.id());
        let mut disks = vec![self.disk, self.backup.disk];
        disks.extend(self.saved.as_ref().map(|saved| saved.disk));
        disks.sort();
        disks.dedup();
        let mut records = vec![(&self.record, self.is_record_last)];
        if self.backup.record != self.record {
            records.push((&self.backup.record, false));
        }
        let mut stores = vec![self.files.clone(), empty()];
        let old = &self.backup.files;
        if old.valid() != self.files.valid() || old.prepared() != self.files.prepared() {
            stores.push(old.clone());
        }
        for disk in disks {
            for &(record, is_record_last) in &records {
                for files in &stores {
                    for (has_last, wants_memory) in
                        [(false, false), (false, true), (true, false), (true, true)]
                    {
                        let situation = Situation {
                            used: Self {
                                record: record.clone(),
                                is_record_last,
                                files: files.clone(),
                                disk,
                                ..self.clone()
                            },
                            real: self,
                            has_last,
                            wants_memory,
                        };
                        let starts = [
                            (Claim::Continues, Source::Store),
                            (EVERYTHING, Source::Store),
                            (Claim::DiscardsSaved, Source::Store),
                            (Claim::Continues, Source::Saved),
                            (EVERYTHING, Source::Saved),
                        ];
                        for (claim, from) in starts {
                            if from == Source::Saved && self.saved.is_none() {
                                continue;
                            }
                            let situation = situation.clone();
                            lines.insert(situation.go_on(directory, claim, from, false));
                        }
                    }
                }
            }
        }
        lines.extend(self.go_on_with_new_record(directory));
        lines.extend(self.start_with_new_record(directory));
        lines
    }

    /// No record of the VM is left, and the disks are from the moment of its saved data.
    fn go_on_with_new_record(&self, directory: &Path) -> Option<Line> {
        let saved = self.saved.as_ref()?;
        let new = Self {
            record: Contents::of_new_vm(this_host(), ID, None),
            is_record_last: false,
            disk: saved.disk,
            ..self.clone()
        };
        let from = Source::SavedWithNewStore;
        let start = |claim| new.start(directory, claim, from, End::KilledEarly);
        // The document tells to use this first. The new record knows no saved data.
        assert!(start(Claim::Continues).is_err(), "{new:?}");
        let after = start(EVERYTHING).unwrap().after;
        assert_eq!(after.content, saved.variables.hash[1]);
        assert_eq!(after.disk, saved.disk);
        Some(Line::NewRecord)
    }

    /// No record is left, and the VM starts from its disks, with the newest variables of its store. The
    /// first start is refused, and shows them.
    fn start_with_new_record(&self, directory: &Path) -> Option<Line> {
        let new = Self {
            record: Contents::of_new_vm(this_host(), ID, None),
            is_record_last: false,
            ..self.clone()
        };
        let claim = Claim::DiscardsSaved;
        let start = |world: &Self| world.start(directory, claim, Source::Store, End::KilledEarly);
        let request = match start(&new) {
            Ok(_) => panic!("the record knows no variables: {new:?}"),
            // Nothing is there, or it has the number of a later owner.
            Err(Refused::Store(_)) => return None,
            Err(Refused::Record(refused)) => refused.1,
        };
        let store = request.variables.as_ref().unwrap();
        let shown = request.found.variables.as_ref().or(store.newest())?;
        let chosen = new.choose(directory, shown);
        let Allowed { after, start } = start(&chosen).unwrap();
        assert!(start.generation_id_changed);
        assert_eq!(after.content, shown.hash[1]);
        Some(Line::NewRecord)
    }
}

/// Everything that can happen in a few steps, each combination once. Returns their number.
pub fn there_is_always_a_way_to_go_on_with_the_right_variables<S: Store>(
    steps: usize,
    directory: &Path,
) -> usize {
    let mut worlds = vec![World::<S>::new()];
    let mut known = HashSet::new();
    let mut lines = HashSet::new();
    for step in 0..=steps {
        let mut next = Vec::new();
        for world in worlds {
            if !known.insert(format!("{world:?}")) {
                continue;
            }
            world.check_ways_out(directory);
            world.check_old_record(directory);
            // This has many combinations for each world.
            if step < steps {
                world.check_resets(directory);
                lines.extend(world.check_document(directory));
                next.extend(world.next(directory));
            }
        }
        worlds = next;
        println!("{} worlds after {step} steps", known.len());
    }
    // Each line of the document has a case.
    assert_eq!(lines.len(), 8, "{lines:?}");
    known.len()
}
