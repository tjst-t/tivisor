//! Tests for implementations of [`RecordStore`] (D-20).
//!
//! An implementation outside of TiVisor calls [`check`] in a test of its own:
//!
//! ```no_run
//! # fn new_name() -> std::path::PathBuf { unimplemented!() }
//! use tivisor::ownership::{FileStore, conformance};
//!
//! conformance::check(|| {
//!     let directory = new_name();
//!     std::fs::create_dir(&directory).unwrap();
//!     let open = || FileStore::open(&directory).unwrap();
//!     (open(), open())
//! });
//! ```
//!
//! They cannot check everything that the trait demands: that a record survives a loss of power,
//! that all hosts see the same record, that [`ReplaceError::Unknown`] is returned whenever a
//! change could still happen, and that `accepts_lock` refuses the lock of another VM. Whoever implements a store has to test these separately.

#![expect(clippy::disallowed_methods, reason = "these threads belong to a test")]

use std::sync::Barrier;
use std::thread;

use super::{
    Contents, Generation, GenerationNumber, Generations, HostId, Owner, Record, RecordStore,
    ReplaceError, Revision, Rollback, StoreId, Usage,
};
use crate::saved::SavedId;

/// How often several threads change the same record.
const ROUNDS: u64 = 100;

/// Panics if the store does something wrong.
///
/// `create` returns two independent connections to a new store without a record, for example
/// those of two hosts. It is called several times.
pub fn check<S: RecordStore + Sync>(mut create: impl FnMut() -> (S, S)) {
    records_are_kept(&create());
    only_the_expected_record_is_replaced(&create());
    a_change_can_be_repeated(&create());
    only_one_of_many_creates(&mut create);
    only_one_of_many_replaces(&create());
    readers_only_see_whole_records(&create());
}

fn contents(number: u64) -> Contents {
    Contents {
        owner: Owner {
            host: HostId::new(b"host").expect("the name is short"),
            number,
        },
        generations: Generations::default(),
        variables_chosen: false,
        usage: Usage::Stopped,
        generation_id: [0; 16],
        rollback: None,
        saved_state: None,
    }
}

fn record(number: u64) -> Record {
    Record::new(contents(number)).expect("the record is correct")
}

/// The longest one, with every item.
fn long_record(number: u64) -> Record {
    let generation = |sequence, byte| {
        Some(Generation {
            store: StoreId::from_bytes([byte ^ 0x3c; 16]),
            number: GenerationNumber {
                owner: number,
                sequence,
            },
            hash: vec![byte; 64],
        })
    };
    let contents = Contents {
        owner: Owner {
            host: HostId::new(&[0xff; 255]).expect("the name is not too long"),
            number,
        },
        generations: Generations {
            variables: generation(u64::MAX, 0),
            tpm: generation(0, 0xff),
        },
        variables_chosen: false,
        usage: Usage::Stopped,
        generation_id: [0xa5; 16],
        rollback: Some(Rollback::ALL),
        saved_state: Some(SavedId([0x5a; 16])),
    };
    Record::new(contents).expect("the record is correct")
}

#[track_caller]
fn stored(store: &impl RecordStore) -> Option<Record> {
    store.read().expect("the store can be read")
}

#[track_caller]
fn replace(store: &impl RecordStore, expected: Option<Revision>, record: &Record) {
    let result = store.replace(expected, record);
    result.expect("the expected record is replaced");
}

#[track_caller]
fn conflicts(store: &impl RecordStore, expected: Option<Revision>, record: &Record) {
    let before = stored(store);
    let result = store.replace(expected, record);
    assert!(
        matches!(result, Err(ReplaceError::Conflict)),
        "another record than the expected one is a conflict, not {result:?}"
    );
    assert_eq!(stored(store), before, "a conflict changes nothing");
}

fn records_are_kept((a, b): &(impl RecordStore, impl RecordStore)) {
    assert_eq!(stored(a), None, "a new store has no record");
    let (short, long) = (record(1), long_record(u64::MAX));
    replace(a, None, &short);
    assert_eq!(stored(a).as_ref(), Some(&short));
    assert_eq!(stored(b).as_ref(), Some(&short), "both have the same store");
    replace(b, Some(short.revision()), &long);
    assert_eq!(stored(a).as_ref(), Some(&long));
    replace(a, Some(long.revision()), &short);
    assert_eq!(stored(b), Some(short), "nothing is left of a longer record");
}

fn only_the_expected_record_is_replaced((a, b): &(impl RecordStore, impl RecordStore)) {
    let (first, second, third) = (record(1), record(1), record(1));
    conflicts(a, Some(first.revision()), &second);
    replace(a, None, &first);
    conflicts(b, None, &second);
    conflicts(b, Some(third.revision()), &second);
    replace(b, Some(first.revision()), &second);
    // These have the same contents as the stored one.
    conflicts(a, Some(first.revision()), &third);
    // Only a mistake of the caller uses a revision twice.
    conflicts(
        a,
        Some(second.revision()),
        &second.with_contents(contents(2)),
    );
}

fn a_change_can_be_repeated((a, b): &(impl RecordStore, impl RecordStore)) {
    let (first, second, third) = (record(1), record(1), record(1));
    replace(a, None, &first);
    replace(b, None, &first);
    replace(a, Some(first.revision()), &second);
    replace(b, Some(first.revision()), &second);
    // The record is there already, so it makes no difference what is expected.
    for expected in [None, Some(second.revision()), Some(third.revision())] {
        replace(a, expected, &second);
    }
    assert_eq!(stored(a).as_ref(), Some(&second));
    replace(a, Some(second.revision()), &third);
    conflicts(b, Some(first.revision()), &second);
}

/// Lets two threads for each connection make different changes at the same time. Returns the
/// record of the only one that succeeded.
fn compete<S: RecordStore + Sync>((a, b): &(S, S), expected: Option<Revision>) -> Record {
    let barrier = Barrier::new(4);
    let change = |store: &S| {
        let record = record(1);
        barrier.wait();
        match store.replace(expected, &record) {
            Ok(()) => Some(record),
            Err(ReplaceError::Conflict) => None,
            Err(e) => panic!("the store failed: {e}"),
        }
    };
    let mut changed: Vec<_> = thread::scope(|scope| {
        let threads = [a, b, a, b].map(|store| scope.spawn(|| change(store)));
        let results = threads.map(|thread| thread.join().expect("the store works"));
        results.into_iter().flatten().collect()
    });
    assert_eq!(changed.len(), 1, "exactly one of the changes succeeds");
    let changed = changed.remove(0);
    assert_eq!(
        stored(a).as_ref(),
        Some(&changed),
        "the store has the change"
    );
    changed
}

fn only_one_of_many_creates<S: RecordStore + Sync>(create: &mut impl FnMut() -> (S, S)) {
    for _ in 0..ROUNDS / 10 {
        compete(&create(), None);
    }
}

fn only_one_of_many_replaces<S: RecordStore + Sync>(stores: &(S, S)) {
    let mut expected = None;
    for _ in 0..ROUNDS {
        expected = Some(compete(stores, expected).revision());
    }
}

fn readers_only_see_whole_records<S: RecordStore + Sync>((a, b): &(S, S)) {
    let first = record(1);
    replace(a, None, &first);
    let write = || {
        let mut expected = first.revision();
        for number in 2..=ROUNDS {
            let next = match number % 2 {
                0 => long_record(number),
                _ => record(number),
            };
            replace(a, Some(expected), &next);
            expected = next.revision();
        }
    };
    thread::scope(|scope| {
        let writer = scope.spawn(write);
        let mut last = 0;
        loop {
            let is_last = writer.is_finished();
            let record = stored(b).expect("there is always a record");
            let number = record.contents().owner.number;
            assert!(number >= last, "an old record came back");
            last = number;
            if is_last {
                break;
            }
        }
        writer.join().expect("the store works");
        assert_eq!(last, ROUNDS, "the last record stays");
    });
}
