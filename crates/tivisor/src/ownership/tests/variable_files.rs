//! The store of the UEFI variables, as far as the record needs it, and everything that people can do with
//! it: 6 and 10 in `docs/spec/03-firmware-boot/06-variable-service.md`.

use std::collections::HashSet;

use super::files::TestDirectory;
use super::stores::Script;
use super::variables::sha256;
use super::*;

/// The files of the other process (6.3 and 6.4).
#[derive(Debug, Clone)]
pub(super) struct Files {
    pub(super) store: StoreId,
    pub(super) valid: Vec<Generation>,
    pub(super) prepared: Vec<Generation>,
}

impl Files {
    pub(super) fn new(store: StoreId) -> Self {
        Self {
            store,
            valid: Vec::new(),
            prepared: Vec::new(),
        }
    }

    /// The candidate, and what else a start has to know. The error is a refusal of that process.
    pub(super) fn open(
        &self,
        record: &Contents,
    ) -> Result<(Option<Generation>, VariableStore), &'static str> {
        if self.valid.is_empty() && self.prepared.is_empty() {
            return Ok((None, VariableStore::empty()));
        }
        let recorded = record.generations.variables.as_ref();
        let newest = self.valid.iter().max_by_key(|valid| valid.number);
        if recorded.is_some_and(|recorded| recorded.store != self.store) {
            // The VMM refuses this, and shows both.
            let newest = newest.or(self.prepared.iter().max_by_key(|prepared| prepared.number));
            return Ok((newest.cloned(), VariableStore::default()));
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

    /// A new generation with other content (10.3) or the same (6.5).
    pub(super) fn prepare(&mut self, record: &Contents, content: u8) -> Generation {
        let owner = record.owner.number;
        let recorded = record.generations.variables.iter();
        let all = self.valid.iter().chain(&self.prepared).chain(recorded);
        let own = all.filter(|generation| generation.number.owner == owner);
        let last = own.map(|generation| generation.number.sequence).max();
        let new = Generation {
            store: self.store,
            ..sha256(owner, last.unwrap_or(0) + 1, content)
        };
        let recorded = record.generations.variables.clone();
        self.prepared
            .retain(|prepared| Some(prepared) == recorded.as_ref());
        self.prepared.push(new.clone());
        new
    }

    pub(super) fn activate(&mut self, used: &Generation) {
        if self.prepared.contains(used) {
            self.add(used);
        }
        self.prepared.clear();
    }

    /// The guest changes a variable.
    pub(super) fn change(&mut self, last: &Generation, content: u8) -> Generation {
        let new = Generation {
            store: self.store,
            ..sha256(last.number.owner, last.number.sequence + 1, content)
        };
        self.add(&new);
        new
    }

    /// Only the last two stay (6.2).
    fn add(&mut self, new: &Generation) {
        self.valid.push(new.clone());
        let superfluous = self.valid.len().saturating_sub(2);
        self.valid.drain(..superfluous);
    }
}

const ID: [u8; 16] = [1; 16];
const EVERYTHING: Claim = Claim::RolledBack(Rollback::ALL);

/// One VM with its record, its store, a copy of the store, and its last saved data.
#[derive(Debug, Clone)]
struct World {
    record: Contents,
    files: Files,
    backup: Files,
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

impl World {
    fn new() -> Self {
        let first = sha256(1, 1, 1);
        let mut files = Files::new(first.store);
        files.valid.push(first.clone());
        Self {
            record: Contents::of_new_vm(host("here"), ID, Some(first)),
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
        directory: &TestDirectory,
        claim: Claim,
        from: Source,
        end: End,
    ) -> Result<Self, String> {
        let mut new = self.clone();
        let store = Script::new(Some(self.record.clone()), &[]);
        if from == Source::SavedWithNewStore {
            let name = new.name();
            new.files = Files::new(StoreId::from_bytes([name; 16]));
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
            host: host("here"),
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
        let current = read(&store, directory.store().lock().unwrap()).unwrap();
        let prepared = current.prepare(&request);
        assert_eq!(store.contents().as_ref(), Some(&self.record));
        let mut prepared = prepared.map_err(|e| e.to_string())?;

        let source = match (from, claim, &self.saved) {
            (Source::Store, ..) | (_, Claim::Continues, _) => found.clone().unwrap(),
            (_, _, Some((_, saved))) => saved.clone(),
            (_, _, None) => unreachable!(),
        };
        let content = source.hash[1];
        self.check_start(&source, from, prepared.start());
        let used = match prepared.start().variables {
            VariablesAtStart::AsFound => found.unwrap(),
            VariablesAtStart::New => new.files.prepare(&self.record, content),
            VariablesAtStart::NotKept => panic!("it has variables"),
        };
        prepared.set_variables(used.clone()).unwrap();
        let started = prepared.begin(&store).unwrap();
        assert!(!started.record().contents().variables_chosen);

        let last = match end {
            End::Undone => {
                undo(&store, started).unwrap();
                assert_eq!(store.contents().as_ref(), Some(&self.record));
                // The new store stays unused.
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
        let id = (end == End::Saved).then(|| SavedId([new.name(); 16]));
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
        new.record = store.contents().unwrap();
        assert_eq!(new.recorded().store, new.files.store);
        Ok(new)
    }

    /// What has to be true for every start that is allowed.
    fn check_start(&self, source: &Generation, from: Source, start: &Start) {
        if from != Source::SavedWithNewStore {
            assert_eq!(self.files.store, self.recorded().store, "{self:?}");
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
        let looks_unchanged = self.record.usage == Usage::InUse
            && self.files.valid.last() == Some(source)
            && self.files.prepared.is_empty();
        if source.hash[1] != self.content && !looks_unchanged {
            assert!(replaced.loses_changes, "{self:?}");
        }
    }

    fn choose(&self, directory: &TestDirectory, to: &Generation) -> Self {
        let store = Script::new(Some(self.record.clone()), &[]);
        let choice = VariablesChoice {
            host: host("here"),
            revision: store.read().unwrap().unwrap().revision(),
            to: to.clone(),
            discards_saved: true,
        };
        choose_variables(&store, directory.store().lock().unwrap(), &choice).unwrap();
        Self {
            record: store.contents().unwrap(),
            content: to.hash[1],
            ..self.clone()
        }
    }

    /// All worlds after one more step.
    fn next(&self, directory: &TestDirectory) -> Vec<Self> {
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
        for generation in self.files.valid.iter().chain(&self.files.prepared) {
            all.push(self.choose(directory, generation));
        }
        // Somebody changes the keys, but does not always choose them.
        let mut changed = self.clone();
        let name = changed.name();
        let keys = changed.files.prepare(&self.record, name);
        all.push(changed.choose(directory, &keys));
        all.push(changed);
        // The store was lost (10.3).
        let mut created = self.clone();
        let name = created.name();
        created.files = Files::new(StoreId::from_bytes([name; 16]));
        let first = created.files.prepare(&self.record, name);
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
    fn check_ways_out(&self, directory: &TestDirectory) {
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
            let shown = found.or(self.files.prepared.last().cloned()).unwrap();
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

/// Everything that can happen in a few steps, each combination once.
#[test]
fn there_is_always_a_way_to_go_on_with_the_right_variables() {
    const STEPS: usize = 4;
    let directory = TestDirectory::new();
    let mut worlds = vec![World::new()];
    let mut known = HashSet::new();
    for step in 0..=STEPS {
        let mut next = Vec::new();
        for world in worlds {
            if !known.insert(format!("{world:?}")) {
                continue;
            }
            world.check_ways_out(&directory);
            if step < STEPS {
                next.extend(world.next(&directory));
            }
        }
        worlds = next;
        println!("{} worlds after {step} steps", known.len());
    }
    assert!(known.len() > 5_000, "{}", known.len());
}
