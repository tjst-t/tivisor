//! Somebody has taken the VMM over, and has written the record. The next start is a correct one, and
//! must not use older variables (6.4). Everything that can happen in a few steps, each combination once.

use std::collections::{BTreeMap, HashSet};
use std::rc::Rc;

use super::memory::Memory;
use super::vm::Record;
use super::*;

#[derive(Debug, Clone)]
struct World {
    files: BTreeMap<String, Vec<u8>>,
    record: Record,
    /// What the guest has stored last.
    truth: u32,
    /// All that the VMM has ever heard of.
    seen: Vec<Generation>,
    is_changed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Claim {
    Continues,
    /// The user says that the store was set back, and accepts older variables.
    RolledBack,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum End {
    /// It waited without running, and may have been saved. The record is as before.
    NeverRan,
    /// After the record was written, before the guest runs.
    KilledEarly,
    /// After a change.
    Killed,
    Stopped,
    /// Without a change.
    StoppedUnchanged,
}

impl World {
    fn new() -> Self {
        let (first, data) = file(number(1, 1), 1);
        Self {
            files: [(format!("{:016x}-{:016x}.valid", 1, 1), data)].into(),
            record: Record::stopped(&first),
            truth: 1,
            seen: vec![first],
            is_changed: false,
        }
    }

    /// `None` if it is refused. Then nothing has changed.
    fn start(&self, claim: Claim, end: End) -> Option<Self> {
        let mut new = self.clone();
        let files = Rc::new(Memory::of(self.files.clone()));
        let recorded = self.record.recorded.clone();
        let opened = Locked::of(files.clone()).open(recorded.clone()).ok()?;
        let candidate = opened.candidate()?.clone();
        let found = &candidate.generation;
        let named = recorded.generation.as_ref().unwrap();
        let is_accepted = match claim {
            Claim::Continues => self.record.accepts(found),
            Claim::RolledBack => {
                let is_older = found.number <= named.number
                    && found.number.owner == recorded.owner
                    && opened.unused().is_empty();
                self.record.accepts(found) || is_older
            }
        };
        if !is_accepted {
            return None;
        }
        // The only thing that matters.
        assert_eq!(value(&candidate.content), self.truth, "{self:?}");
        let is_same = found == named && found.number.owner == recorded.owner;
        let same = (!is_same).then(|| candidate.content.clone());
        let same = same.and_then(|same| new_generation(Reason::Guest, same));
        let prepared = opened.prepare(same).ok()?;
        if end == End::NeverRan {
            // The VMM has got the answer to `Prepare`, whatever it does then.
            new.see(prepared.used());
            new.files = files.contents();
            return Some(new);
        }
        let used = prepared.used().clone();
        assert!(is_same || used.number > named.number.max(found.number));
        new.record = Record {
            is_in_use: true,
            ..Record::stopped(&used)
        };
        new.see(&used);
        if end != End::KilledEarly {
            let mut active = prepared.activate().unwrap();
            if end != End::StoppedUnchanged {
                new.truth += 1;
                let change = content(new.truth);
                let changed = active.commit(&about(Reason::Guest), &change).unwrap();
                new.see(changed);
            }
            let last = active.finish().unwrap();
            if end != End::Killed {
                new.record = Record::stopped(&last);
            }
        }
        new.files = files.contents();
        Some(new)
    }

    fn see(&mut self, generation: &Generation) {
        if !self.seen.contains(generation) {
            self.seen.push(generation.clone());
        }
    }

    /// The next owner of a VM that was stopped, as after a move.
    fn moved(&self) -> Option<Self> {
        let mut new = self.clone();
        new.record.recorded.owner += 1;
        (!self.record.is_in_use && self.record.recorded.owner < 3).then_some(new)
    }

    /// All records that somebody could write.
    fn changed(&self) -> Vec<Self> {
        let mut all = Vec::new();
        for owner in 1..=3 {
            for generation in self.seen.iter().filter(|g| g.number.owner <= owner) {
                for is_in_use in [false, true] {
                    let recorded = Recorded {
                        owner,
                        generation: Some(generation.clone()),
                    };
                    let record = Record {
                        recorded,
                        is_in_use,
                    };
                    if record != self.record {
                        all.push(Self {
                            record,
                            is_changed: true,
                            ..self.clone()
                        });
                    }
                }
            }
        }
        all
    }
}

fn check(steps: usize) {
    let mut known = HashSet::new();
    let mut worlds = vec![World::new()];
    let mut starts = 0;
    let mut refused = 0;
    for step in 0..=steps {
        let mut next = Vec::new();
        for world in worlds {
            if !known.insert(format!("{world:?}")) {
                continue;
            }
            for claim in [Claim::Continues, Claim::RolledBack] {
                for end in [
                    End::NeverRan,
                    End::KilledEarly,
                    End::Killed,
                    End::Stopped,
                    End::StoppedUnchanged,
                ] {
                    let started = world.start(claim, end);
                    // Without an attack, no start is ever refused.
                    assert!(started.is_some() || world.is_changed, "{world:?}");
                    match started {
                        Some(_) => starts += 1,
                        None => refused += 1,
                    }
                    if step < steps {
                        next.extend(started);
                    }
                }
            }
            if step < steps {
                next.extend(world.changed());
                next.extend(world.moved());
            }
        }
        worlds = next;
    }
    println!("{} worlds, {starts} starts, {refused} refused", known.len());
    assert!(starts > 1_000 && refused > 1_000);
}

#[test]
fn no_record_leads_to_older_variables() {
    check(4);
}

#[test]
#[ignore = "takes minutes"]
fn no_record_leads_to_older_variables_long() {
    check(6);
}
