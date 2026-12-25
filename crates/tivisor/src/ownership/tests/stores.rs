//! Starting and stopping with stores that fail, and the test of stores with ones that are wrong.

use std::cell::RefCell;
use std::panic::catch_unwind;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use super::files::TestDirectory;
use super::*;

/// What a store does wrong.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Mistake {
    None,
    IgnoresExpected,
    IgnoresMissing,
    ComparesFirst,
    ComparesContents,
    WritesAtConflict,
    RefusesRepeated,
    AcceptsChangedContents,
    LosesHash,
    IsNotShared,
    ReturnsOldRecords,
}

#[derive(Clone)]
struct MemoryStore {
    /// All records that were ever there.
    records: Arc<Mutex<Vec<Record>>>,
    mistake: Mistake,
}

impl MemoryStore {
    fn pair(mistake: Mistake) -> (Self, Self) {
        let new = || Self {
            records: Arc::default(),
            mistake,
        };
        let store = new();
        match mistake {
            Mistake::IsNotShared => (store, new()),
            _ => (store.clone(), store),
        }
    }
}

impl RecordStore for MemoryStore {
    fn read(&self) -> Result<Option<Record>, StoreError> {
        let records = self.records.lock().unwrap();
        let old = match self.mistake {
            // Every tenth time.
            Mistake::ReturnsOldRecords if records.len() % 10 == 9 => 2,
            _ => 1,
        };
        let index = records.len().checked_sub(old);
        Ok(index.map(|index| records[index].clone()))
    }

    fn replace(&self, expected: Option<Revision>, record: &Record) -> Result<(), ReplaceError> {
        let mut records = self.records.lock().unwrap();
        let mut stored = records.last().cloned();
        if self.mistake == Mistake::ComparesFirst {
            drop(records);
            thread::sleep(Duration::from_millis(10));
            records = self.records.lock().unwrap();
        }
        let repeated = match self.mistake {
            Mistake::RefusesRepeated => false,
            Mistake::AcceptsChangedContents => {
                stored.as_ref().map(Record::revision) == Some(record.revision())
            }
            _ => stored.as_ref() == Some(record),
        };
        let found = stored.as_ref().map(Record::revision);
        let conflict = match self.mistake {
            Mistake::IgnoresExpected => found.is_some() != expected.is_some(),
            Mistake::IgnoresMissing => found != expected && expected.is_some(),
            Mistake::ComparesContents => {
                let old = records.iter().find(|r| Some(r.revision()) == expected);
                stored.as_ref().map(Record::contents) != old.map(Record::contents)
            }
            _ => found != expected,
        };
        let same = found == Some(record.revision()) && !repeated;
        let conflict = !repeated && (conflict || same);
        if conflict && self.mistake != Mistake::WritesAtConflict {
            return Err(ReplaceError::Conflict);
        }
        stored = Some(record.clone());
        if self.mistake == Mistake::LosesHash {
            let mut contents = record.contents().clone();
            contents.generations = Generations::default();
            stored = Some(record.with_contents(contents));
        }
        records.extend(stored);
        if conflict {
            return Err(ReplaceError::Conflict);
        }
        Ok(())
    }
}

#[test]
fn both_implementations_pass_the_test_of_stores() {
    conformance::check(|| MemoryStore::pair(Mistake::None));
    let mut directories = Vec::new();
    conformance::check(|| {
        let directory = TestDirectory::new();
        let stores = (directory.store(), directory.store());
        directories.push(directory);
        stores
    });
}

#[test]
fn the_test_of_stores_finds_mistakes() {
    for mistake in [
        Mistake::IgnoresExpected,
        Mistake::IgnoresMissing,
        Mistake::ComparesFirst,
        Mistake::ComparesContents,
        Mistake::WritesAtConflict,
        Mistake::RefusesRepeated,
        Mistake::AcceptsChangedContents,
        Mistake::LosesHash,
        Mistake::IsNotShared,
        Mistake::ReturnsOldRecords,
    ] {
        let check = || conformance::check(|| MemoryStore::pair(mistake));
        assert!(catch_unwind(check).is_err(), "{mistake:?} was not found");
    }
}

/// What happens in a call of `replace`.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Event {
    Works,
    Fails,
    /// The answer is lost before or after the change.
    UnknownBefore,
    UnknownAfter,
    /// Somebody else is faster.
    Registers,
    /// The answer is lost after the change, and then somebody else changes the record.
    UnknownThenRegisters,
    GivesAway,
}

use Event::*;

/// Does one event after the other, and then works.
struct Script {
    store: MemoryStore,
    events: RefCell<Vec<Event>>,
}

impl Script {
    fn new(record: Option<Contents>, events: &[Event]) -> Self {
        let (store, _) = MemoryStore::pair(Mistake::None);
        if let Some(contents) = record {
            store
                .replace(None, &Record::new(contents).unwrap())
                .unwrap();
        }
        let events = RefCell::new(events.iter().rev().copied().collect());
        Self { store, events }
    }

    fn contents(&self) -> Option<Contents> {
        let record = self.store.read().unwrap();
        record.map(|record| record.contents().clone())
    }

    fn change(&self, change: impl Fn(&mut Contents)) {
        let old = self.store.read().unwrap().unwrap();
        let mut contents = old.contents().clone();
        change(&mut contents);
        let new = Record::new(contents).unwrap();
        self.store.replace(Some(old.revision()), &new).unwrap();
    }
}

fn lost<T>() -> Result<T, ReplaceError> {
    Err(ReplaceError::Unknown(io::Error::other("lost")))
}

impl RecordStore for Script {
    fn read(&self) -> Result<Option<Record>, StoreError> {
        self.store.read()
    }

    fn replace(&self, expected: Option<Revision>, record: &Record) -> Result<(), ReplaceError> {
        let event = self.events.borrow_mut().pop().unwrap_or(Works);
        match event {
            Fails => return Err(io::Error::other("failed").into()),
            UnknownBefore => return lost(),
            Registers => self.change(|c| c.rollback = Some(DISK)),
            GivesAway => self.change(give_away),
            Works | UnknownAfter | UnknownThenRegisters => {}
        }
        self.store.replace(expected, record)?;
        match event {
            UnknownAfter => lost(),
            UnknownThenRegisters => {
                self.change(|c| c.rollback = Some(DISK));
                lost()
            }
            _ => Ok(()),
        }
    }
}

const DISK: Rollback = match Rollback::new(true, false, false) {
    Some(rollback) => rollback,
    None => unreachable!(),
};

fn give_away(contents: &mut Contents) {
    contents.owner = Owner {
        host: host("elsewhere"),
        number: contents.owner.number + 1,
    };
}

fn stopped() -> Contents {
    Contents {
        usage: Usage::Stopped,
        generation_id: [1; 16],
        ..empty()
    }
}

fn start_request() -> StartRequest {
    StartRequest {
        host: stopped().owner.host,
        number: Some(stopped().owner.number),
        cause: Cause::Automatic,
        found: Generations::default(),
        unverified: Unverified::Start,
        new_generation_id: [2; 16],
    }
}

#[test]
fn a_vm_only_starts_if_the_record_says_so() {
    let directory = TestDirectory::new();
    let lock = directory.store().lock().unwrap();
    // The events, whether the VM starts, and otherwise the error.
    for (events, error) in [
        (&[][..], ""),
        (&[UnknownBefore], ""),
        (&[UnknownAfter], ""),
        (&[UnknownAfter, UnknownAfter], ""),
        (&[Fails], "store"),
        (&[Registers], "conflict"),
        (&[GivesAway], "conflict"),
        (&[UnknownThenRegisters], "conflict"),
        (&[UnknownBefore, GivesAway], "conflict"),
        (&[UnknownBefore; 3], "unknown"),
        (&[UnknownAfter; 3], "unknown"),
        (&[UnknownAfter, Fails, Fails], "unknown"),
    ] {
        let store = Script::new(Some(stopped()), events);
        let result = begin(&store, &lock, &start_request());
        let found = match &result {
            Ok(_) => "",
            Err(OwnershipError::Store(_)) => "store",
            Err(OwnershipError::Conflict) => "conflict",
            Err(OwnershipError::Unknown(_)) => "unknown",
            Err(OwnershipError::Refused(_)) => "refused",
        };
        assert_eq!(found, error, "{events:?}");
        if let Ok(started) = result {
            let expected = Contents {
                usage: Usage::InUse,
                ..stopped()
            };
            assert_eq!(started.record.contents(), &expected);
            assert_eq!(store.contents(), Some(expected));
            assert!(!started.generation_id_changed);
        }
    }

    let store = Script::new(None, &[]);
    let result = begin(&store, &lock, &start_request());
    assert!(matches!(
        result,
        Err(OwnershipError::Refused(Refusal::NoRecord))
    ));
    assert_eq!(store.contents(), None);
    let create = StartRequest {
        cause: Cause::Create,
        ..start_request()
    };
    let started = begin(&store, &lock, &create).unwrap();
    assert!(started.generation_id_changed);
    assert_eq!(store.contents().as_ref(), Some(started.record.contents()));
}

#[test]
fn a_stopped_vm_is_recorded_unless_it_has_another_owner() {
    let directory = TestDirectory::new();
    let lock = directory.store().lock().unwrap();
    let in_use = Contents {
        usage: Usage::InUse,
        ..stopped()
    };
    let last = Generations {
        variables: Some(generation(0x0102, 9, b"x")),
        tpm: None,
    };
    let done = Contents {
        generations: last.clone(),
        ..stopped()
    };
    let registered = Contents {
        rollback: Some(DISK),
        ..done.clone()
    };
    for (events, expected) in [
        (&[][..], Some(&done)),
        (&[UnknownBefore], Some(&done)),
        (&[UnknownAfter], Some(&done)),
        // What was registered while the VM ran must not be lost.
        (&[Registers], Some(&registered)),
        (&[UnknownThenRegisters], Some(&registered)),
        (&[Fails], None),
        (&[UnknownBefore; 3], None),
    ] {
        let store = Script::new(Some(in_use.clone()), events);
        let result = finish(&store, &lock, &in_use.owner, &last);
        assert_eq!(result.is_ok(), expected.is_some(), "{events:?}");
        assert_eq!(store.contents().as_ref(), expected.or(Some(&in_use)));
    }

    let store = Script::new(Some(in_use.clone()), &[GivesAway]);
    let result = finish(&store, &lock, &in_use.owner, &last);
    let mut elsewhere = in_use.clone();
    give_away(&mut elsewhere);
    match result {
        Err(OwnershipError::Refused(Refusal::NotOwner(owner))) => {
            assert_eq!(owner, elsewhere.owner);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(store.contents(), Some(elsewhere));

    // Somebody always wins.
    let store = Script::new(Some(in_use.clone()), &[Registers; 1000]);
    let result = finish(&store, &lock, &in_use.owner, &last);
    assert!(matches!(result, Err(OwnershipError::Conflict)));
}

#[test]
fn rollbacks_are_registered_until_the_next_start() {
    let store = Script::new(Some(stopped()), &[Registers, UnknownAfter]);
    let tpm = Rollback::new(false, false, true).unwrap();
    let record = register_rollback(&store, tpm).unwrap();
    // The disk was registered by somebody else at the same time.
    assert_eq!(record.contents().rollback, Rollback::new(true, false, true));
    let expected = Contents {
        rollback: Rollback::new(true, false, true),
        ..stopped()
    };
    assert_eq!(store.contents(), Some(expected));

    let directory = TestDirectory::new();
    let lock = directory.store().lock().unwrap();
    let started = begin(&store, &lock, &start_request()).unwrap();
    assert!(started.generation_id_changed);
    let expected = Contents {
        usage: Usage::InUse,
        generation_id: [2; 16],
        ..stopped()
    };
    assert_eq!(store.contents(), Some(expected));
    // If the guest never saw the new ID, the next start still has it.
    let started = begin(&store, &lock, &start_request()).unwrap();
    assert!(!started.generation_id_changed);
    assert_eq!(started.record.contents().generation_id, [2; 16]);

    let result = register_rollback(&Script::new(None, &[]), tpm);
    assert!(matches!(
        result,
        Err(OwnershipError::Refused(Refusal::NoRecord))
    ));
}
