//! The process or the host stops at each step, or a step fails (6.2 and 6.3).

use std::collections::{BTreeMap, HashSet};
use std::rc::Rc;

use super::memory::{Memory, Operation, Plan};
use super::vm::{Record, Truth, Use, run};
use super::*;

type Contents = BTreeMap<String, Vec<u8>>;

/// A VM that is off: the files, the record, and what the guest knows.
type Vm = (Contents, Record, Truth);

/// All different ways in which a store can look before a start.
fn beginnings() -> Vec<Vm> {
    let name = |(owner, sequence): (u64, u64), end| format!("{owner:016x}-{sequence:016x}.{end}");
    let valid = |owner, sequence, value| {
        let (generation, data) = file(number(owner, sequence), value);
        (generation, (name((owner, sequence), "valid"), data))
    };
    let prepared = |owner, sequence, value| {
        let (generation, data) = file(number(owner, sequence), value);
        (generation, (name((owner, sequence), "prepared"), data))
    };
    let of = |files: Vec<(String, Vec<u8>)>, record: Record, value| {
        (files.into_iter().collect(), record, Truth::of(value))
    };
    let (g1, one) = valid(1, 1, 1);
    let (g2, two) = valid(1, 2, 2);
    let (p3, three) = prepared(1, 3, 3);
    let (_, other) = prepared(1, 4, 9);
    let (_, broken) = valid(1, 2, 2);
    let broken = (broken.0, broken.1[..100].to_vec());
    let killed = Record {
        is_in_use: true,
        ..Record::stopped(&g1)
    };
    let mut moved = Record::stopped(&g2);
    moved.recorded.owner = 2;
    let writing = ("writing".to_string(), vec![5; 10]);
    vec![
        of(vec![one.clone()], Record::stopped(&g1), 1),
        of(vec![one.clone(), two.clone(), writing], killed, 2),
        // The VM was moved, and the next generation belongs to another owner.
        of(vec![one.clone(), two.clone()], moved, 2),
        // The record names the prepared one, and there is one that nobody needs.
        of(
            vec![one.clone(), two, three, other],
            Record::stopped(&p3),
            3,
        ),
        // The guest had changed 2 to 3 while the file of 2 was damaged.
        {
            let (_, three) = prepared(1, 3, 3);
            of(vec![one, broken, three], Record::stopped(&p3), 3)
        },
        // The first start of a store that was just created.
        {
            let (p1, one) = prepared(1, 1, 1);
            of(vec![one], Record::stopped(&p1), 1)
        },
    ]
}

/// Uses the VM with this plan. Returns the files, whatever has happened.
fn use_once(vm: &Vm, plan: Plan, how: Use, changes: &[u32]) -> (Rc<Memory>, Record, Truth, bool) {
    let (files, mut record, mut truth) = vm.clone();
    let files = Rc::new(Memory::of(files).planned(plan));
    let result = run(&files, &mut record, &mut truth, how, changes);
    (files, record, truth, result.is_ok())
}

fn starts_and_keeps_its_content(vm: &Vm) {
    let (files, record, truth, is_ok) = use_once(vm, Plan::Works, Use::Start, &[]);
    assert!(is_ok, "{vm:?}");
    assert!(vm.2.allows(truth.confirmed));
    // Nothing else is left.
    assert!(
        files
            .names()
            .iter()
            .all(|name| !name.ends_with(".prepared"))
    );
    let (_, _, again, is_ok) = use_once(
        &(files.contents(), record, truth.clone()),
        Plan::Works,
        Use::Start,
        &[],
    );
    assert!(is_ok);
    assert_eq!(again, truth);
}

/// All VMs after the use was stopped at any step, with and without a loss of power, or after one step
/// has failed.
fn after(vm: &Vm, how: Use, changes: &[u32], with_failures: bool) -> Vec<Vm> {
    let (files, _, _, is_ok) = use_once(vm, Plan::Works, how, changes);
    assert!(is_ok, "{how:?}: {vm:?}");
    let steps = files.log().len();
    let mut plans: Vec<_> = (0..=steps).map(Plan::StopsAt).collect();
    if with_failures {
        for error in [libc::EIO, libc::ENOSPC] {
            plans.extend((0..steps).map(|at| Plan::FailsAt(at, error)));
        }
    }
    let mut all = Vec::new();
    for plan in plans {
        let (files, record, truth, _) = use_once(vm, plan, how, changes);
        all.push((files.contents(), record.clone(), truth.clone()));
        for contents in files.after_power_loss() {
            all.push((contents, record.clone(), truth.clone()));
        }
    }
    all
}

fn without_duplicates(vms: Vec<Vm>) -> Vec<Vm> {
    let mut known = HashSet::new();
    let is_new = |vm: &Vm| known.insert(format!("{vm:?}"));
    vms.into_iter().filter(is_new).collect()
}

const USES: [(Use, &[u32]); 4] = [
    (Use::Start, &[20, 21, 22]),
    (Use::Start, &[]),
    (Use::Restore(30), &[31]),
    (Use::Change(40), &[]),
];

#[test]
fn whatever_stops_the_vm_the_variables_are_those_before_or_after_the_change() {
    let mut count = 0;
    for vm in beginnings() {
        starts_and_keeps_its_content(&vm);
        for (how, changes) in USES {
            for vm in without_duplicates(after(&vm, how, changes, true)) {
                starts_and_keeps_its_content(&vm);
                count += 1;
            }
        }
    }
    println!("{count} different stores");
    assert!(count > 700);
}

/// The next start can be stopped too.
#[test]
fn two_stops_one_after_the_other_do_no_harm() {
    let mut count = 0;
    for vm in beginnings() {
        for (how, changes) in USES {
            for vm in without_duplicates(after(&vm, how, changes, false)) {
                for vm in without_duplicates(after(&vm, Use::Start, &[50], false)) {
                    starts_and_keeps_its_content(&vm);
                    count += 1;
                }
            }
        }
    }
    println!("{count} different stores");
    assert!(count > 10_000);
}

/// The power is lost only during the second use. What the first process has left was never synced, and
/// if a sync has failed there, a later one says nothing about it.
#[test]
fn a_loss_of_power_after_a_restart_does_no_harm() {
    let mut count = 0;
    for vm in beginnings() {
        for (how, changes) in USES {
            let (files, ..) = use_once(&vm, Plan::Works, how, changes);
            let steps = files.log().len();
            let stops = (0..=steps).map(Plan::StopsAt);
            let failures = (0..steps).map(|at| Plan::FailsAt(at, libc::EIO));
            for first in stops.chain(failures) {
                let mut all = Vec::new();
                for second in 0.. {
                    let (files, mut record, mut truth, _) = use_once(&vm, first, how, changes);
                    files.set_plan(Plan::StopsAt(second));
                    let _ = run(&files, &mut record, &mut truth, Use::Start, &[50]);
                    for contents in files.after_power_loss() {
                        all.push((contents, record.clone(), truth.clone()));
                    }
                    if files.log().len() < second {
                        break;
                    }
                }
                for vm in without_duplicates(all) {
                    starts_and_keeps_its_content(&vm);
                    count += 1;
                }
            }
        }
    }
    println!("{count} different stores");
    assert!(count > 10_000);
}

#[test]
fn a_new_store_is_only_used_after_the_record_names_it() {
    let (old, _) = file(number(1, 7), 7);
    let vm = (Contents::new(), Record::stopped(&old), Truth::of(7));
    let (_, record, _, is_ok) = use_once(&vm, Plan::Works, Use::NewStore(30), &[31]);
    assert!(is_ok);
    let last = record.recorded.generation.unwrap();
    assert_ne!(last.store, STORE);
    assert_eq!(last.number, number(1, 9));
    for vm in after(&vm, Use::NewStore(30), &[31], true) {
        // Before that, the user goes back to the old store.
        if vm.1.recorded.generation.as_ref() != Some(&old) {
            starts_and_keeps_its_content(&vm);
        }
    }
}

/// A test above that finds nothing could be wrong. This shows the order of the steps.
#[test]
fn each_step_has_its_place() {
    use Operation::*;
    const WRITE: [Operation; 6] = [Remove, Create, Write, Sync, Rename, SyncNames];
    let vm = &beginnings()[1];
    let (files, ..) = use_once(vm, Plan::Works, Use::Start, &[20]);
    let expected = [
        // Two generations, and the candidate again.
        &[Names, Load, Load, Load][..],
        &[SyncNames],
        &WRITE,
        &[Record],
        // The oldest is superfluous now.
        &[Rename, SyncNames, Remove],
        &WRITE,
        &[Remove],
        &[Record],
    ];
    assert_eq!(files.log(), expected.concat());
    assert_eq!(
        files.names(),
        [
            "0000000000000001-0000000000000003.valid",
            "0000000000000001-0000000000000004.valid"
        ]
    );
    // A normal start writes nothing.
    let (files, ..) = use_once(&beginnings()[0], Plan::Works, Use::Start, &[]);
    assert_eq!(files.log(), [Names, Load, Load, SyncNames, Record, Record]);
}

/// The errors say correctly whether something has changed.
#[test]
fn a_change_that_failed_is_not_there_or_nobody_claims_to_know() {
    let (generation, data) = file(number(1, 1), 1);
    let start = |plan| {
        let files = Memory::of([(format!("{:016x}-{:016x}.valid", 1, 1), data.clone())]);
        let files = Rc::new(files);
        let recorded = super::vm::Record::stopped(&generation).recorded;
        let opened = Locked::of(files.clone()).open(recorded).unwrap();
        let active = opened.prepare(None).unwrap().activate().unwrap();
        files.set_plan(plan);
        (files, active)
    };
    let commit = |active: &mut Active<_>, value| {
        active
            .commit(&about(Reason::Guest), &content(value))
            .cloned()
    };
    use Operation::*;
    for (at, step) in [Remove, Create, Write, Sync, Rename, SyncNames]
        .into_iter()
        .enumerate()
    {
        for error in [libc::EIO, libc::ENOSPC, libc::EROFS] {
            let (files, mut active) = start(Plan::FailsAt(at, error));
            let result = commit(&mut active, 2);
            assert_eq!(files.log()[at], step);
            if matches!(step, Rename | SyncNames) {
                assert!(matches!(result, Err(CommitError::Unknown(_))), "{step:?}");
                assert!(matches!(
                    commit(&mut active, 3),
                    Err(CommitError::Unknown(_))
                ));
                assert_eq!(active.finish(), Err(Lost));
                assert!(!files.is_released(), "{step:?}");
                continue;
            }
            let Err(CommitError::NotChanged(e)) = result else {
                panic!("{step:?}: {result:?}");
            };
            let expected = std::io::Error::from_raw_os_error(error);
            assert_eq!(e.kind(), expected.kind());
            assert!(e.to_string().ends_with(&expected.to_string()), "{e}");
            assert_eq!(files.names().len(), 1, "after {step:?}");
            assert_eq!(*active.current(), generation);
            let next = commit(&mut active, 3).unwrap();
            assert_eq!(next.number, number(1, 2));
            assert!(!files.is_released());
            assert_eq!(active.finish(), Ok(next));
            assert!(files.is_released());
        }
    }
    // Removing the old file is not a part of the change, but it is tried again.
    let (files, mut active) = start(Plan::Works);
    commit(&mut active, 2).unwrap();
    files.set_plan(Plan::FailsAt(6, libc::EIO));
    commit(&mut active, 3).unwrap();
    assert_eq!(files.names().len(), 3);
    commit(&mut active, 4).unwrap();
    assert_eq!(files.names().len(), 2);
}

/// Old files that can never be removed do not stop the next start (6.2).
#[test]
fn files_that_stay_only_stop_changes() {
    let (generation, data) = file(number(1, 1), 1);
    let files = Memory::of([(format!("{:016x}-{:016x}.valid", 1, 1), data)]);
    let files = Rc::new(files);
    let recorded = super::vm::Record::stopped(&generation).recorded;
    let opened = Locked::of(files.clone()).open(recorded).unwrap();
    let mut active = opened.prepare(None).unwrap().activate().unwrap();
    files.forbid_removing(".valid");
    let mut last = generation;
    for value in 2.. {
        match active.commit(&about(Reason::Guest), &content(value)) {
            Ok(new) => last = new.clone(),
            Err(CommitError::NotChanged(_)) => break,
            Err(e) => panic!("{e}"),
        }
    }
    assert_eq!(files.names().len(), 16);
    assert_eq!(active.finish(), Ok(last.clone()));
    let recorded = Record::stopped(&last).recorded;
    let opened = Locked::of(files.clone()).open(recorded).unwrap();
    let mut active = opened.prepare(None).unwrap().activate().unwrap();
    files.forbid_removing("nothing");
    active.commit(&about(Reason::Guest), &content(99)).unwrap();
    assert_eq!(files.names().len(), 2);
}
