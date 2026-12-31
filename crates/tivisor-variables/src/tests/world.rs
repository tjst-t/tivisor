//! The real store and the model of the crate `tivisor` do the same, together with the real rules of the
//! ownership record.

use std::collections::BTreeMap;
use std::fmt;
use std::rc::Rc;
use std::sync::LazyLock;

use tivisor::ownership;
use tivisor::ownership::{Contents, VariableStore};
use tivisor::saved::SavedId;

use super::files::TestDirectory;
use super::memory::Memory;
use super::*;

#[path = "../../../tivisor/tests/common/variable_world.rs"]
mod variable_world;
use variable_world::{Model, Store};

/// The same byte always has the same one.
fn saved_id(byte: u8) -> SavedId {
    static ALL: LazyLock<Vec<SavedId>> =
        LazyLock::new(|| (0..256).map(|_| SavedId::random().unwrap()).collect());
    ALL[usize::from(byte)]
}

/// The files are only looked at through the real store.
#[derive(Clone)]
struct Both {
    model: Model,
    files: BTreeMap<String, Vec<u8>>,
}

/// The files say the same as the model, which is much shorter.
impl fmt::Debug for Both {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.model.fmt(f)
    }
}

/// The real generation for one of the model, which has its content in each byte of the hash.
fn real(generation: &Generation) -> (Generation, Vec<u8>) {
    let content = content(generation.hash[1].into());
    let Generation { store, number, .. } = generation;
    Stored::to_file(*store, *number, &about(Reason::Guest), &content).unwrap()
}

fn recorded(owner: u64, generation: Option<&Generation>) -> Recorded {
    Recorded {
        owner,
        generation: generation.map(|generation| real(generation).0),
    }
}

fn of_record(record: &Contents) -> Recorded {
    recorded(record.owner.number, record.generations.variables.as_ref())
}

impl Both {
    fn memory(&self) -> Rc<Memory> {
        Rc::new(Memory::of(self.files.clone()))
    }

    /// Both have the same files after each step.
    fn compare(&self) {
        let mut expected = BTreeMap::new();
        for (all, end) in [
            (self.model.valid(), "valid"),
            (self.model.prepared(), "prepared"),
        ] {
            for generation in all {
                let GenerationNumber { owner, sequence } = generation.number;
                let name = format!("{owner:016x}-{sequence:016x}.{end}");
                expected.insert(name, real(generation).1);
            }
        }
        assert_eq!(self.files, expected);
    }
}

impl Store for Both {
    fn new(id: StoreId) -> Self {
        Self {
            model: Model::new(id),
            files: BTreeMap::new(),
        }
    }

    fn id(&self) -> StoreId {
        self.model.id()
    }

    fn valid(&self) -> &[Generation] {
        self.model.valid()
    }

    fn prepared(&self) -> &[Generation] {
        self.model.prepared()
    }

    fn open(&self, record: &Contents) -> Result<(Option<Generation>, VariableStore), &'static str> {
        let expected = self.model.open(record);
        if self.files.is_empty() {
            let opened = Locked::of(self.memory()).open_new(of_record(record));
            assert!(opened.unwrap().candidate().is_none());
            assert_eq!(expected, Ok((None, VariableStore::empty())));
            return expected;
        }
        let opened = match Locked::of(self.memory()).open(of_record(record)) {
            Ok(opened) => opened,
            Err(e) => {
                let text = match e {
                    OpenError::OwnerTooSmall(_) => "the number of the owner is too small",
                    OpenError::Older(_) => "the variables are older than the newest ones",
                    e => panic!("{e}"),
                };
                assert_eq!(expected, Err(text), "{self:?}");
                return expected;
            }
        };
        let (candidate, variables) = expected.unwrap();
        let expected = candidate.as_ref().map(|candidate| real(candidate).0);
        let found = opened.candidate().map(|candidate| &candidate.generation);
        assert_eq!(found, expected.as_ref(), "{self:?}");
        assert_eq!(opened.notices(), &Notices::default());
        // The model knows them from its own list.
        let is_unused = |g: &&Generation| opened.unused().contains(&real(g).0);
        let unused: Vec<_> = self.prepared().iter().filter(is_unused).cloned().collect();
        assert_eq!(unused.len(), opened.unused().len());
        let mut store = VariableStore::new(unused).unwrap();
        if let Some(newest) = opened.newest() {
            let mut valid = self.valid().iter();
            let newest = valid.find(|valid| real(valid).0 == *newest).unwrap();
            store = store.with_newest(newest.clone());
        }
        assert_eq!(store, variables, "{self:?}");
        Ok((candidate, variables))
    }

    fn prepare(&mut self, record: &Contents, content: Option<u8>) -> Option<Generation> {
        let id = self.id();
        let expected = self.model.prepare(record, content);
        let files = self.memory();
        let locked = Locked::of(files.clone());
        let opened = match self.files.is_empty() {
            true => locked.open_new(of_record(record)).map(|mut opened| {
                opened.set_store(id);
                opened
            }),
            false => locked.open(of_record(record)),
        };
        let new = content.map(|content| NewGeneration {
            about: about(Reason::Guest),
            content: super::content(content.into()),
        });
        let prepared = opened.ok().and_then(|opened| opened.prepare(new).ok());
        let used = prepared.map(|prepared| prepared.finish());
        let expected_real = expected.as_ref().map(|expected| real(expected).0);
        assert_eq!(used, expected_real, "{self:?}");
        self.files = files.contents();
        self.compare();
        expected
    }

    fn activate(&mut self, used: &Generation) {
        self.model.activate(used);
        let files = self.memory();
        let recorded = recorded(used.number.owner, Some(used));
        let opened = Locked::of(files.clone()).open(recorded).unwrap();
        let active = opened.prepare(None).unwrap().activate().unwrap();
        assert_eq!(active.finish(), Ok(real(used).0));
        self.files = files.contents();
        self.compare();
    }

    fn change(&mut self, last: &Generation, content: u8) -> Generation {
        let new = self.model.change(last, content);
        let files = self.memory();
        let recorded = recorded(last.number.owner, Some(last));
        let opened = Locked::of(files.clone()).open(recorded).unwrap();
        let mut active = opened.prepare(None).unwrap().activate().unwrap();
        let result = active.commit(&about(Reason::Guest), &super::content(content.into()));
        assert_eq!(*result.unwrap(), real(&new).0);
        self.files = files.contents();
        self.compare();
        new
    }
}

#[test]
fn the_store_and_the_model_do_the_same() {
    let directory = TestDirectory::new();
    let check = variable_world::there_is_always_a_way_to_go_on_with_the_right_variables::<Both>;
    assert!(check(3, &directory.0) > 1_000);
}

#[test]
#[ignore = "takes minutes"]
fn the_store_and_the_model_do_the_same_long() {
    let directory = TestDirectory::new();
    let check = variable_world::there_is_always_a_way_to_go_on_with_the_right_variables::<Both>;
    assert!(check(5, &directory.0) > 100_000);
}

/// The store after a hostile VMM has used it, and all generations that this VMM has ever seen.
#[derive(Debug, Clone)]
struct Attacked {
    files: Both,
    seen: Vec<Generation>,
    /// What the guest has stored last. Its keys would be there too.
    content: u8,
    last_name: u8,
}

impl Attacked {
    /// Whatever can happen to one process: a VMM that somebody has taken over tells it any record, and
    /// asks for the next one at any time (05-isolation/03-launcher.md, 6.3).
    fn next(&self) -> Vec<Self> {
        let mut all = Vec::new();
        // One that the store could reach later, too.
        let last = self.seen.iter().max_by_key(|seen| seen.number).unwrap();
        let GenerationNumber { owner, sequence } = last.number;
        let future = variable_world::generation(last.store, owner, sequence + 3, 0xee);
        let told = self.seen.iter().chain([&future]).map(Some).chain([None]);
        for (recorded, owner) in told.flat_map(|told| [(told, 1), (told, 2)]) {
            let host = ownership::HostId::new(b"here").unwrap();
            let mut record = Contents::of_new_vm(host, [1; 16], recorded.cloned());
            record.owner.number = owner;
            if recorded.is_some_and(|recorded| recorded.number.owner > owner) {
                // No record is like that, so the model does not know it.
                let opened = Locked::of(self.files.memory()).open(of_record(&record));
                assert!(matches!(opened, Err(OpenError::OwnerTooSmall(_))));
                continue;
            }
            let Ok((Some(candidate), _)) = self.files.open(&record) else {
                continue;
            };
            assert_eq!(candidate.hash[1], self.content, "{recorded:?} {self:?}");
            for creates in [false, true] {
                // `serve` copies the content of the candidate.
                let content = creates.then_some(self.content);
                if !creates && (recorded != Some(&candidate) || candidate.number.owner != owner) {
                    continue;
                }
                let mut prepared = self.clone();
                let Some(used) = prepared.files.prepare(&record, content) else {
                    continue;
                };
                prepared.see(&used);
                let mut active = prepared.clone();
                active.files.activate(&used);
                let mut changed = active.clone();
                changed.last_name += 1;
                changed.content = changed.last_name;
                let new = changed.files.change(&used, changed.content);
                changed.see(&new);
                all.extend([prepared, active, changed]);
            }
        }
        all
    }

    fn see(&mut self, new: &Generation) {
        if !self.seen.contains(new) {
            self.seen.push(new.clone());
        }
    }
}

/// With each new process, a hostile VMM can tell another record. It never gets variables from before the
/// last change, for example keys that were removed since then.
fn no_record_brings_older_variables_back(steps: usize) -> usize {
    let mut files = Both::new(STORE);
    let host = ownership::HostId::new(b"here").unwrap();
    let empty = Contents::of_new_vm(host, [1; 16], None);
    let first = files.prepare(&empty, Some(1)).unwrap();
    let mut worlds = vec![Attacked {
        files,
        seen: vec![first],
        content: 1,
        last_name: 1,
    }];
    let mut count = 0;
    for _ in 0..steps {
        count += worlds.len();
        worlds = worlds.iter().flat_map(Attacked::next).collect();
        let mut known = std::collections::HashSet::new();
        worlds.retain(|world| known.insert(format!("{world:?}")));
    }
    println!("{count} stores");
    count
}

#[test]
fn a_hostile_vmm_never_gets_older_variables() {
    assert!(no_record_brings_older_variables_back(4) > 100);
}

#[test]
#[ignore = "takes minutes"]
fn a_hostile_vmm_never_gets_older_variables_long() {
    assert!(no_record_brings_older_variables_back(6) > 25_000);
}
