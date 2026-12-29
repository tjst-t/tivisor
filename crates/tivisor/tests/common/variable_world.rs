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

/// One VM with its record, its store, a copy of the store, and its last saved data.
#[derive(Debug, Clone)]
struct World<S> {
    record: Contents,
    files: S,
    backup: S,
    saved: Option<(SavedId, Generation)>,
    /// The content that the variables of the VM really have.
    content: u8,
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
    /// The guest changes a variable, and is killed.
    Killed,
    /// The guest changes a variable, and stops.
    Stopped,
    /// The VM is saved without a change, and stops.
    Saved,
    /// The same, but it was only paused: nothing has run, and what was prepared stays that way.
    SavedEarly,
}

const ENDS: [End; 6] = [
    End::Undone,
    End::KilledEarly,
    End::Killed,
    End::Stopped,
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
        Self {
            record: Contents::of_new_vm(this_host(), ID, Some(first)),
            backup: files.clone(),
            files,
            saved: None,
            content: 1,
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
        }
        let (found, mut variables) = new.files.open(&self.record).map_err(Refused::Store)?;
        let restored = match (from, &self.saved) {
            (Source::Store, _) => None,
            (_, Some((id, generation))) => {
                variables = variables.with_saved(generation.clone());
                let keeps_generation_id = false;
                Some(RestoredFrom {
                    id: *id,
                    keeps_generation_id,
                })
            }
            (_, None) => panic!("there are no saved data"),
        };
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
            (_, _, Some((_, saved))) => saved.clone(),
            (_, _, None) => unreachable!(),
        };
        let content = source.hash[1];
        self.check_start(&source, from, prepared.start());
        let used = match prepared.start().variables {
            VariablesAtStart::AsFound => new.files.prepare(&self.record, None),
            VariablesAtStart::New => new.files.prepare(&self.record, Some(content)),
            VariablesAtStart::NotKept => panic!("it has variables"),
        };
        let used = used.expect("that process accepts it too");
        prepared.set_variables(used.clone()).unwrap();
        let start = prepared.start().clone();
        let started = prepared.begin(&store).unwrap();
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
            End::Saved => {
                new.files.activate(&used);
                used
            }
            End::Killed | End::Stopped => {
                new.files.activate(&used);
                let name = new.name();
                new.files.change(&used, name)
            }
        };
        new.content = last.hash[1];
        let is_saved = matches!(end, End::Saved | End::SavedEarly);
        let id = is_saved.then(|| saved_id(new.name()));
        if let Some(id) = id {
            new.saved = Some((id, last.clone()));
        }
        if is_saved || end == End::Stopped {
            let last = Generations {
                variables: Some(last),
                tpm: None,
            };
            finish(&store, started, &last, id).unwrap();
        } else {
            drop(started);
        }
        new.record = store.contents();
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
        names
            .iter()
            .fold(last, |last, name| changed.files.change(&last, *name));
        Some(changed)
    }

    /// Whoever has to choose gets a warning if the VM may have run elsewhere.
    fn check_warning(&self, refusal: &Refusal) {
        let unclear = match refusal {
            Refusal::NoVariables(unclear) | Refusal::ChooseVariables(unclear) => unclear,
            Refusal::Problems(_, Some(unclear)) => unclear,
            _ => return,
        };
        let newest = self.files.valid().iter().map(|valid| valid.number).max();
        let is_newer = newest > Some(self.recorded().number);
        assert_eq!(unclear.has_newer(), is_newer, "{self:?}");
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
        let backup = self.files.clone();
        all.push(Self {
            backup,
            ..self.clone()
        });
        let files = self.backup.clone();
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
            self.check_warning(&refusal);
        }
        let shown = format!("{shown}\n{refusal}");
        let mut can_go_on = false;
        for step in refusal.steps(&request) {
            let (next, claim, from) = match step {
                Step::Claim(claim) => (self.clone(), claim, from),
                Step::Restore(id) => {
                    assert_eq!(self.saved.as_ref().map(|(saved, _)| *saved), Some(id));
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
                Step::CreateFrom => panic!("the number of the record never decreases: {self:?}"),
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
        let Some((_, saved)) = &self.saved else {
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
            if matches!(end, End::KilledEarly | End::Saved | End::SavedEarly) {
                assert_eq!(after.content, saved.hash[1]);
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

/// Everything that can happen in a few steps, each combination once. Returns their number.
pub fn there_is_always_a_way_to_go_on_with_the_right_variables<S: Store>(
    steps: usize,
    directory: &Path,
) -> usize {
    let mut worlds = vec![World::<S>::new()];
    let mut known = HashSet::new();
    for step in 0..=steps {
        let mut next = Vec::new();
        for world in worlds {
            if !known.insert(format!("{world:?}")) {
                continue;
            }
            world.check_ways_out(directory);
            if step < steps {
                next.extend(world.next(directory));
            }
        }
        worlds = next;
        println!("{} worlds after {step} steps", known.len());
    }
    known.len()
}
