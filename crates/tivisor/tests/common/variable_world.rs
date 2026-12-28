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
        if recorded.is_some_and(|recorded| recorded.store != self.id) {
            // The VMM refuses this, and shows both, and what somebody may have changed.
            let unused = self.prepared.iter();
            let unused = unused.filter(|prepared| Some(prepared.number) > newest.map(|v| v.number));
            let unused = VariableStore::new(unused.cloned().collect()).unwrap();
            let newest = newest.or(self.prepared.iter().max_by_key(|prepared| prepared.number));
            return Ok((newest.cloned(), unused));
        }
        let newest = newest.map(|valid| valid.number);
        let owners = self.valid.iter().map(|valid| valid.number.owner);
        if owners.max() > Some(record.owner.number) {
            return Err("the number of the owner is too small");
        }
        let (named, unused): (Vec<_>, Vec<_>) = self
            .prepared
            .iter()
            .filter(|prepared| Some(prepared.number) > newest)
            .cloned()
            .partition(|prepared| Some(prepared) == recorded);
        let usable = self
            .valid
            .iter()
            .filter(|valid| valid.number.owner == record.owner.number || Some(*valid) == recorded);
        let candidate = usable.chain(&named).max_by_key(|usable| usable.number);
        if candidate.is_some_and(|candidate| Some(candidate.number) < newest) {
            return Err("the variables are older than the newest ones");
        }
        Ok((candidate.cloned(), VariableStore::new(unused).unwrap()))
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
}

const ENDS: [End; 5] = [
    End::Undone,
    End::KilledEarly,
    End::Killed,
    End::Stopped,
    End::Saved,
];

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

    /// What happens to a VM that starts. The error is what the user sees; then nothing has changed.
    fn start(
        &self,
        directory: &Path,
        claim: Claim,
        from: Source,
        end: End,
    ) -> Result<Self, String> {
        let mut new = self.clone();
        let store = MemoryRecord::new(&self.record);
        if from == Source::SavedWithNewStore {
            let name = new.name();
            new.files = S::new(StoreId::from_bytes([name; 16]));
        }
        let (found, mut variables) = new.files.open(&self.record)?;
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
            (_, None) => return Err("there are no saved data".into()),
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
        let mut prepared = prepared.map_err(|e| e.to_string())?;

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
                return Ok(new);
            }
            End::KilledEarly => used,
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
        let id = (end == End::Saved).then(|| saved_id(new.name()));
        if let Some(id) = id {
            new.saved = Some((id, last.clone()));
        }
        if matches!(end, End::Stopped | End::Saved) {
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
        Ok(new)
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
            assert!(from == Source::Store || source.hash[1] == self.content);
            return;
        };
        assert_ne!(from, Source::Store);
        let is_other = source.store != self.recorded().store;
        assert_eq!(replaced.is_from_other_store, is_other);
        // After a VM was not stopped, a store that was set back to the save looks like the last one.
        let as_recorded = Ok((Some(source.clone()), VariableStore::default()));
        let looks_unchanged =
            self.record.usage == Usage::InUse && self.files.open(&self.record) == as_recorded;
        if source.hash[1] != self.content && !looks_unchanged {
            assert!(replaced.loses_changes, "{self:?}");
        }
    }

    fn choose(&self, directory: &Path, to: &Generation) -> Self {
        let store = MemoryRecord::new(&self.record);
        let choice = VariablesChoice {
            host: this_host(),
            revision: store.read().unwrap().unwrap().revision(),
            to: to.clone(),
            discards_saved: true,
        };
        choose_variables(&store, RunLock::take(directory).unwrap(), &choice).unwrap();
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
                all.extend(self.start(directory, claim, Source::Store, end).ok());
            }
            for (claim, from) in [
                (Claim::Continues, Source::Saved),
                (EVERYTHING, Source::Saved),
                (EVERYTHING, Source::SavedWithNewStore),
            ] {
                all.extend(self.start(directory, claim, from, end).ok());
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
        // The store was lost (10.3).
        let mut created = self.clone();
        let name = created.name();
        created.files = S::new(StoreId::from_bytes([name; 16]));
        let first = created.files.prepare(&self.record, Some(name)).unwrap();
        all.push(created.choose(directory, &first));
        all.push(created);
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

    /// Whatever has happened, the user can go on, with the variables that they want.
    fn check_ways_out(&self, directory: &Path) {
        for claim in [
            Claim::Continues,
            Claim::Unknown,
            Claim::DiscardsSaved,
            EVERYTHING,
        ] {
            let result = self.start(directory, claim, Source::Store, End::Stopped);
            let Err(text) = result else {
                continue;
            };
            let (found, _) = self.files.open(&self.record).unwrap();
            let shown = found.or(self.files.prepared().last().cloned()).unwrap();
            let is_about_saved = text.contains("the last state of the VM is in the saved data");
            let is_shown = text.contains(&shown.to_string());
            // Older variables only need the right claim.
            let is_about_claim = claim != EVERYTHING && text.contains("do not match");
            let is_missing = claim != EVERYTHING && text.contains("has no UEFI variables");
            assert!(
                is_shown || is_about_saved || is_about_claim || is_missing,
                "{text}: {self:?}"
            );
            let chosen = self.choose(directory, &shown);
            for claim in [Claim::Continues, EVERYTHING] {
                let after = chosen.start(directory, claim, Source::Store, End::KilledEarly);
                assert_eq!(after.unwrap().content, shown.hash[1], "{self:?}");
            }
        }
        let Some((_, saved)) = &self.saved else {
            return;
        };
        let from = Source::SavedWithNewStore;
        for end in ENDS {
            let after = self.start(directory, EVERYTHING, from, end).unwrap();
            if end == End::Undone {
                assert_eq!(after.record, self.record);
                continue;
            }
            assert_ne!(after.recorded().store, self.recorded().store);
            if matches!(end, End::KilledEarly | End::Saved) {
                assert_eq!(after.content, saved.hash[1]);
            }
            // The old store is wrong now, and the new one is right.
            let claim = match end {
                End::Saved => Claim::DiscardsSaved,
                _ => Claim::Continues,
            };
            let next = after.start(directory, claim, Source::Store, End::KilledEarly);
            assert_eq!(next.unwrap().content, after.content);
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
