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
    ComparesExpectedOfRepeated,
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
            Mistake::ComparesExpectedOfRepeated => {
                let mut older = records.iter().rev().map(Record::revision);
                let replaced = older.find(|revision| *revision != record.revision());
                stored.as_ref() == Some(record) && replaced == expected
            }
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

    fn accepts_lock(&self, _: &RunLock) -> Result<bool, StoreError> {
        Ok(true)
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
        Mistake::ComparesExpectedOfRepeated,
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
pub(super) enum Event {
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
    /// Somebody has removed the record, or its server says so.
    Removed,
    /// The record is gone, and the store only says that it is not the expected one.
    Vanishes,
    Stale,
    /// Only one of the two is different.
    ChangesHost,
    ChangesNumber,
}

use Event::*;

/// Does one event after the other, and then works.
pub(super) struct Script {
    store: MemoryStore,
    events: RefCell<Vec<Event>>,
}

impl Script {
    pub(super) fn new(record: Option<Contents>, events: &[Event]) -> Self {
        let (store, _) = MemoryStore::pair(Mistake::None);
        if let Some(contents) = record {
            store
                .replace(None, &Record::new(contents).unwrap())
                .unwrap();
        }
        let events = RefCell::new(events.iter().rev().copied().collect());
        Self { store, events }
    }

    pub(super) fn contents(&self) -> Option<Contents> {
        let record = self.store.read().unwrap();
        record.map(|record| record.contents().clone())
    }

    /// What happens next, instead of what is left.
    pub(super) fn then(&self, events: &[Event]) {
        *self.events.borrow_mut() = events.iter().rev().copied().collect();
    }

    pub(super) fn change(&self, change: impl Fn(&mut Contents)) {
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
            Removed => return Err(io::Error::from_raw_os_error(libc::ENOENT).into()),
            Stale => return Err(io::Error::from_raw_os_error(libc::ESTALE).into()),
            UnknownBefore => return lost(),
            Registers => self.change(|c| c.rollback = Some(DISK)),
            GivesAway => self.change(give_away),
            Vanishes => self.store.records.lock().unwrap().clear(),
            ChangesHost => self.change(|c| c.owner.host = host("elsewhere")),
            ChangesNumber => self.change(|c| c.owner.number += 1),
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

    fn accepts_lock(&self, _: &RunLock) -> Result<bool, StoreError> {
        Ok(true)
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
        restored: None,
        found: Generations::default(),
        variables: None,
        unverified: Unverified::Start,
        new_generation_id: [2; 16],
    }
}

#[test]
fn a_vm_only_starts_if_the_record_says_so() {
    let directory = TestDirectory::new();
    let lock = || directory.store().lock().unwrap();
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
        let result = begin(&store, lock(), &start_request());
        let found = match &result {
            Ok(_) => "",
            Err(OwnershipError::Store(_)) => "store",
            Err(OwnershipError::Conflict) => "conflict",
            Err(OwnershipError::Unknown(_)) => "unknown",
            Err(OwnershipError::Refused(_) | OwnershipError::WrongLock) => "refused",
        };
        assert_eq!(found, error, "{events:?}");
        if let Ok(started) = result {
            let expected = Contents {
                usage: Usage::InUse,
                ..stopped()
            };
            assert_eq!(started.record().contents(), &expected);
            assert_eq!(store.contents(), Some(expected));
            assert!(!*started.generation_id_changed());
        }
    }

    let store = Script::new(None, &[]);
    let result = begin(&store, lock(), &start_request());
    assert!(matches!(
        result,
        Err(OwnershipError::Refused(Refusal::NoRecord))
    ));
    assert_eq!(store.contents(), None);
    let create = StartRequest {
        cause: Cause::Create {
            prepared: Generations::default(),
        },
        ..start_request()
    };
    let started = begin(&store, lock(), &create).unwrap();
    assert!(*started.generation_id_changed());
    assert_eq!(store.contents().as_ref(), Some(started.record().contents()));
}

/// Whoever removes the record can also use the VM. That counts more than what was before.
#[test]
fn a_record_that_is_removed_during_a_change_is_noticed() {
    let directory = TestDirectory::new();
    for (events, is_removed) in [
        (&[Removed][..], true),
        (&[Stale], true),
        (&[UnknownBefore, Removed], true),
        (&[UnknownAfter, Stale], true),
        (&[UnknownBefore, UnknownBefore, Removed], true),
        (&[Fails], false),
        (&[UnknownBefore, Fails, Fails], false),
        (&[GivesAway], false),
    ] {
        let store = Script::new(Some(stopped()), &[]);
        let lock = directory.store().lock().unwrap();
        let started = begin(&store, lock, &start_request()).unwrap();
        *store.events.borrow_mut() = events.iter().rev().copied().collect();
        let error = undo(&store, started).unwrap_err().error;
        assert_eq!(error.is_removed(), is_removed, "{events:?}: {error:?}");
        // It is still possible that the record was the old one for some time.
        let is_unknown = matches!(error, OwnershipError::Unknown(_));
        assert_eq!(is_unknown, events.len() > 1, "{events:?}: {error:?}");
    }

    // Files do not have the revision that the VM has written then.
    for removes in [true, false] {
        let directory = TestDirectory::new();
        let store = directory.store();
        store
            .replace(None, &Record::new(stopped()).unwrap())
            .unwrap();
        let started = begin(&store, store.lock().unwrap(), &start_request()).unwrap();
        if removes {
            std::fs::remove_file(directory.0.join("record")).unwrap();
        } else {
            register_rollback(&store, DISK).unwrap();
        }
        let failure = undo(&store, started).unwrap_err();
        assert_eq!(failure.error.is_removed(), removes, "{failure:?}");
        assert!(failure.started.is_none());
    }
}

#[test]
fn a_stopped_vm_is_recorded_unless_it_has_another_owner() {
    let directory = TestDirectory::new();
    let in_use = Contents {
        usage: Usage::InUse,
        ..stopped()
    };
    // Starts the VM, and then stops it while these events happen.
    let run = |events: &[Event], last: &Generations| {
        let store = Script::new(Some(stopped()), &[]);
        let lock = directory.store().lock().unwrap();
        let started = begin(&store, lock, &start_request()).unwrap();
        assert_eq!(store.contents().as_ref(), Some(&in_use));
        *store.events.borrow_mut() = events.iter().rev().copied().collect();
        let result = finish(&store, started, last, None).map_err(|e| {
            // Only a refusal is final.
            let is_refused = matches!(e.error, OwnershipError::Refused(_));
            assert_eq!(e.started.is_none(), is_refused, "{e:?}");
            e.error
        });
        assert!(directory.store().lock().is_ok());
        (result, store.contents())
    };
    let last = Generations {
        variables: Some(generation(0x0102, 9, b"x")),
        tpm: Some(generation(0x0102, 3, b"y")),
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
        let (result, contents) = run(events, &last);
        assert_eq!(result.is_ok(), expected.is_some(), "{events:?}");
        assert_eq!(contents.as_ref(), expected.or(Some(&in_use)));
    }

    let Owner { host: here, number } = in_use.owner.clone();
    for (event, host, number) in [
        (GivesAway, host("elsewhere"), number + 1),
        (ChangesHost, host("elsewhere"), number),
        (ChangesNumber, here, number + 1),
    ] {
        let (result, contents) = run(&[event], &last);
        let owner = Owner { host, number };
        match result {
            Err(OwnershipError::Refused(Refusal::NotOwner(found))) => assert_eq!(found, owner),
            other => panic!("{event:?}: {other:?}"),
        }
        let elsewhere = Contents {
            owner,
            ..in_use.clone()
        };
        assert_eq!(contents, Some(elsewhere));
    }

    // Somebody always wins.
    let (result, _) = run(&[Registers; 1000], &last);
    assert!(matches!(result, Err(OwnershipError::Conflict)));
}

/// The VM has not run, so the record says the same as before. The next start has to find the same
/// saved data, the same problems and the same registered rollback.
#[test]
fn a_start_can_be_undone() {
    let directory = TestDirectory::new();
    let lock = || directory.store().lock();
    let id = SavedId([7; 16]);
    let saved = Contents {
        saved_state: Some(id),
        ..stopped()
    };
    let killed = Contents {
        usage: Usage::InUse,
        ..stopped()
    };
    let set_back = Contents {
        rollback: Some(DISK),
        ..stopped()
    };
    let request = StartRequest {
        cause: Cause::Requested {
            claim: Claim::RolledBack(Rollback::ALL),
            accepted: None,
        },
        ..start_request()
    };
    for before in [&saved, &killed, &set_back] {
        // The events of the undo, and what the record says after it. Everything else is final.
        for (events, is_undone, is_final) in [
            (&[][..], true, true),
            (&[UnknownBefore], true, true),
            (&[UnknownAfter], true, true),
            (&[Registers], false, true),
            (&[GivesAway], false, true),
            (&[Fails], false, false),
            (&[UnknownBefore; 3], false, false),
        ] {
            let store = Script::new(Some(before.clone()), &[]);
            let started = begin(&store, lock().unwrap(), &request).unwrap();
            let in_use = Contents {
                usage: Usage::InUse,
                generation_id: [2; 16],
                ..stopped()
            };
            assert_eq!(store.contents().as_ref(), Some(&in_use));
            *store.events.borrow_mut() = events.to_vec();
            let result = undo(&store, started);
            assert_eq!(result.is_ok(), is_undone, "{events:?}");
            assert_eq!(lock().is_ok(), is_final, "{events:?}");
            let found = store.contents().unwrap();
            match is_undone {
                true => assert_eq!(&found, before, "{events:?}"),
                false => assert_eq!(found.usage, Usage::InUse, "{events:?}"),
            }
        }
    }

    // Somebody has changed the record after the start, and not at the same time as the undo.
    for change in [give_away, |c: &mut Contents| c.rollback = Some(DISK)] {
        let store = Script::new(Some(saved.clone()), &[]);
        let started = begin(&store, lock().unwrap(), &request).unwrap();
        store.change(change);
        let changed = store.store.read().unwrap();
        let error = undo(&store, started).unwrap_err();
        assert!(matches!(error.error, OwnershipError::Conflict), "{error:?}");
        assert_eq!(store.store.read().unwrap(), changed);
        assert!(lock().is_ok());
    }

    // There was no record, and it cannot go away. But the VM is stopped.
    let store = Script::new(None, &[]);
    let create = StartRequest {
        cause: Cause::Create {
            prepared: Generations::default(),
        },
        ..start_request()
    };
    let started = begin(&store, lock().unwrap(), &create).unwrap();
    let expected = Contents {
        usage: Usage::Stopped,
        ..started.record().contents().clone()
    };
    undo(&store, started).unwrap();
    assert_eq!(store.contents(), Some(expected));
}

/// Until the VM really runs, nothing says that it does.
#[test]
fn a_prepared_start_changes_nothing() {
    let directory = TestDirectory::new();
    let store = Script::new(Some(stopped()), &[]);
    let lock = || directory.store().lock();
    let prepared = prepare(&store, lock().unwrap(), &start_request()).unwrap();
    assert_eq!(store.contents(), Some(stopped()));
    assert!(matches!(lock(), Err(LockError::Running)));
    drop(prepared);

    let prepared = prepare(&store, lock().unwrap(), &start_request()).unwrap();
    let expected = prepared.start().contents.clone();
    let started = prepared.begin(&store).unwrap();
    assert_eq!(store.contents(), Some(expected));
    drop(started);

    // Somebody changes the record in between.
    let prepared = prepare(&store, lock().unwrap(), &start_request()).unwrap();
    store.change(|c| c.rollback = Some(DISK));
    let changed = store.contents();
    let result = prepared.begin(&store);
    assert!(matches!(result, Err(OwnershipError::Conflict)));
    assert_eq!(store.contents(), changed);
    assert!(lock().is_ok());
}

/// The user has to look for whoever has done this, so it is not only somebody else's change.
#[test]
fn a_record_that_is_removed_before_the_start_is_no_conflict() {
    let directory = TestDirectory::new();
    let store = directory.store();
    store
        .replace(None, &Record::new(stopped()).unwrap())
        .unwrap();
    let prepared = prepare(&store, store.lock().unwrap(), &start_request()).unwrap();
    std::fs::remove_file(directory.0.join("record")).unwrap();
    let error = prepared.begin(&store).map(drop).unwrap_err();
    assert!(error.is_removed(), "{error:?}");
    assert!(store.read().unwrap().is_none());
}

#[test]
fn a_stop_tells_which_saved_data_have_the_last_state() {
    let directory = TestDirectory::new();
    let lock = || directory.store().lock().unwrap();
    let id = SavedId([7; 16]);
    let store = Script::new(Some(stopped()), &[]);
    let started = begin(&store, lock(), &start_request()).unwrap();
    // It has to survive that somebody else changes the record at the same time.
    *store.events.borrow_mut() = vec![UnknownAfter, Registers];
    finish(&store, started, &Generations::default(), Some(id)).unwrap();
    let expected = Contents {
        saved_state: Some(id),
        rollback: Some(DISK),
        ..stopped()
    };
    assert_eq!(store.contents(), Some(expected));
}

#[test]
fn a_stop_that_was_not_recorded_can_be_repeated() {
    let directory = TestDirectory::new();
    let lock = || directory.store().lock();
    let last = Generations {
        variables: Some(generation(0x0102, 9, b"x")),
        tpm: None,
    };
    for (events, error, rollback) in [
        (&[Fails][..], "store", None),
        (&[UnknownBefore; 3], "unknown", None),
        (&[UnknownAfter; 3], "unknown", None),
        (&[UnknownAfter, Fails, Fails], "unknown", None),
        // One for each attempt.
        (&[Registers; 100], "conflict", Some(DISK)),
    ] {
        for is_repeated in [true, false] {
            let store = Script::new(Some(stopped()), &[]);
            let started = begin(&store, lock().unwrap(), &start_request()).unwrap();
            *store.events.borrow_mut() = events.to_vec();
            store.events.borrow_mut().reverse();
            let failure = finish(&store, started, &last, None).unwrap_err();
            let found = match failure.error {
                OwnershipError::Store(_) => "store",
                OwnershipError::Conflict => "conflict",
                OwnershipError::Unknown(_) => "unknown",
                _ => "refused",
            };
            assert_eq!(found, error, "{events:?}");
            let started = failure.started.expect("the VM comes back");
            assert!(matches!(lock(), Err(LockError::Running)), "{events:?}");
            if is_repeated {
                finish(&store, *started, &last, None).unwrap();
                let expected = Contents {
                    generations: last.clone(),
                    rollback,
                    ..stopped()
                };
                assert_eq!(store.contents(), Some(expected), "{events:?}");
            } else {
                drop(started);
            }
            assert!(lock().is_ok(), "{events:?}");
        }
    }
}

/// Another change can take longer than the time to wait.
#[test]
fn a_stop_can_be_repeated_after_waiting_too_long() {
    let directory = TestDirectory::new();
    let store = directory.store();
    store
        .replace(None, &Record::new(stopped()).unwrap())
        .unwrap();
    let started = begin(&store, store.lock().unwrap(), &start_request()).unwrap();
    let other = std::fs::File::open(directory.0.join("lock")).unwrap();
    other.try_lock().unwrap();
    let impatient = directory.store().with_timeout(Duration::ZERO);
    let failure = finish(&impatient, started, &Generations::default(), None).unwrap_err();
    match &failure.error {
        OwnershipError::Store(StoreError::Io(e)) => assert_eq!(e.kind(), io::ErrorKind::TimedOut),
        e => panic!("{e:?}"),
    }
    assert!(matches!(store.lock(), Err(LockError::Running)));
    other.unlock().unwrap();
    let started = failure.started.expect("the VM comes back");
    finish(&store, *started, &Generations::default(), None).unwrap();
    let record = store.read().unwrap().unwrap();
    assert_eq!(record.contents(), &stopped());
    assert!(store.lock().is_ok());
}

/// Otherwise the next start would find that everything is correct.
#[test]
fn a_vm_with_older_generations_is_not_recorded_as_stopped() {
    let number = 0x0102;
    let at_start = generation(number, 5, b"x");
    let directory = TestDirectory::new();
    let foreign = |kind| Refusal::ForeignGeneration {
        kind,
        generation: generation(number - 1, 9, b"x"),
        owner: number,
    };
    let other = Generation {
        store: StoreId::from_bytes([1; 16]),
        ..generation(number, 6, b"y")
    };
    let found = other.clone();
    let other_store = |kind| {
        Refusal::OtherStore(Box::new(OtherStore {
            kind,
            recorded: at_start.clone(),
            found: found.clone(),
            prepared: Vec::new(),
            owner: number,
        }))
    };
    let at_end = |_| Refusal::RolledBackAtEnd;
    type Expected<'a> = Option<&'a dyn Fn(StoreKind) -> Refusal>;
    let cases: [(_, _, Expected<'_>); 7] = [
        (&at_start, Some(at_start.clone()), None),
        (&at_start, Some(generation(number, 6, b"y")), None),
        (&at_start, Some(generation(number, 4, b"x")), Some(&at_end)),
        (&at_start, Some(generation(number, 5, b"y")), Some(&at_end)),
        (&at_start, None, Some(&at_end)),
        (&at_start, Some(other), Some(&other_store)),
        (
            &generation(number - 1, 8, b"x"),
            Some(generation(number - 1, 9, b"x")),
            Some(&foreign),
        ),
    ];
    for (recorded, last, refusal) in cases {
        for is_tpm in [false, true] {
            // The other one is always correct.
            let generations = |generation: Option<Generation>| match is_tpm {
                false => Generations {
                    variables: generation,
                    tpm: Some(at_start.clone()),
                },
                true => Generations {
                    variables: Some(at_start.clone()),
                    tpm: generation,
                },
            };
            let recorded = generations(Some(recorded.clone()));
            let before = Contents {
                generations: recorded.clone(),
                ..stopped()
            };
            let store = Script::new(Some(before.clone()), &[]);
            let request = StartRequest {
                found: recorded,
                ..start_request()
            };
            let lock = directory.store().lock().unwrap();
            let started = begin(&store, lock, &request).unwrap();
            let last = generations(last.clone());
            let result = finish(&store, started, &last, None);
            // The result still exists, but the VM does not.
            assert!(directory.store().lock().is_ok());
            let found = match result {
                Ok(_) => None,
                Err(FinishError {
                    error: OwnershipError::Refused(refusal),
                    started: None,
                }) => Some(refusal),
                Err(e) => panic!("{e:?}"),
            };
            let kind = match is_tpm {
                false => StoreKind::Variables,
                true => StoreKind::Tpm,
            };
            assert_eq!(found, refusal.map(|refusal| refusal(kind)), "{last:?}");
            let expected = match found {
                None => Contents {
                    generations: last,
                    ..before
                },
                Some(_) => Contents {
                    usage: Usage::InUse,
                    ..before
                },
            };
            assert_eq!(store.contents(), Some(expected));
        }
    }
}

/// Checks that the VM is locked whenever the record changes.
struct Locked<'a>(FileStore, &'a TestDirectory);

impl RecordStore for Locked<'_> {
    fn read(&self) -> Result<Option<Record>, StoreError> {
        self.0.read()
    }

    fn replace(&self, expected: Option<Revision>, record: &Record) -> Result<(), ReplaceError> {
        let is_locked = || assert!(matches!(self.1.store().lock(), Err(LockError::Running)));
        is_locked();
        let result = self.0.replace(expected, record);
        is_locked();
        result
    }

    fn accepts_lock(&self, lock: &RunLock) -> Result<bool, StoreError> {
        self.0.accepts_lock(lock)
    }
}

#[test]
fn a_vm_is_locked_from_the_first_to_the_last_change() {
    let directory = TestDirectory::new();
    let store = Locked(directory.store(), &directory);
    store
        .0
        .replace(None, &Record::new(stopped()).unwrap())
        .unwrap();
    let lock = || directory.store().lock();
    let started = begin(&store, lock().unwrap(), &start_request()).unwrap();
    assert!(matches!(lock(), Err(LockError::Running)));
    // Whoever manages the VM can still do this.
    register_rollback(&directory.store(), DISK).unwrap();
    finish(&store, started, &Generations::default(), None).unwrap();
    // It is free after a VM that does not start, too.
    let request = StartRequest {
        host: host("elsewhere"),
        ..start_request()
    };
    let result = begin(&store, lock().unwrap(), &request);
    assert!(matches!(result, Err(OwnershipError::Refused(_))));
    // Without `finish`, the record still says that the VM is in use.
    drop(begin(&store, lock().unwrap(), &start_request()).unwrap());
    let started = begin(&store, lock().unwrap(), &start_request()).unwrap();
    assert!(started.problems().unverified);
}

#[test]
fn the_lock_of_another_vm_is_refused() {
    let [directory, other] = [(); 2].map(|()| TestDirectory::new());
    let store = directory.store();
    let before = Record::new(stopped()).unwrap();
    store.replace(None, &before).unwrap();
    let result = begin(&store, other.store().lock().unwrap(), &start_request());
    assert!(matches!(result, Err(OwnershipError::WrongLock)));
    assert_eq!(store.read().unwrap(), Some(before));

    // The way to the directory makes no difference.
    let link = other.0.join("link");
    std::os::unix::fs::symlink(&directory.0, &link).unwrap();
    let lock = RunLock::take(&link).unwrap();
    let started = begin(&store, lock, &start_request()).unwrap();
    let other = other.store();
    other.replace(None, started.record()).unwrap();
    let result = finish(&other, started, &Generations::default(), None);
    assert!(matches!(
        result,
        Err(FinishError {
            error: OwnershipError::WrongLock,
            started: None
        })
    ));
    assert!(directory.store().lock().is_ok());
    let record = other.read().unwrap().unwrap();
    assert_eq!(record.contents().usage, Usage::InUse);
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
    let lock = || directory.store().lock().unwrap();
    let started = begin(&store, lock(), &start_request()).unwrap();
    assert!(*started.generation_id_changed());
    drop(started);
    let expected = Contents {
        usage: Usage::InUse,
        generation_id: [2; 16],
        ..stopped()
    };
    assert_eq!(store.contents(), Some(expected));
    // If the guest never saw the new ID, the next start still has it.
    let started = begin(&store, lock(), &start_request()).unwrap();
    assert!(!*started.generation_id_changed());
    assert_eq!(started.record().contents().generation_id, [2; 16]);

    let result = register_rollback(&Script::new(None, &[]), tpm);
    assert!(matches!(
        result,
        Err(OwnershipError::Refused(Refusal::NoRecord))
    ));
}
