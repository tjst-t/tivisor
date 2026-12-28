//! A VM that uses a store, with the smallest VMM that is correct. It ends early if something fails.

use std::io;

use super::*;
use crate::directory::Files;

/// From this value on, a content is as large as a store can have.
pub(crate) const LARGE: u32 = 1_000_000;

fn content_of(value: u32) -> Content {
    match value {
        LARGE.. => full_content(value),
        _ => content(value),
    }
}

pub(crate) fn value_of(content: &Content) -> u32 {
    let is_large = content.variables.len() > 1;
    match is_large {
        true => {
            LARGE
                + (0..64)
                    .find(|i| *content == full_content(LARGE + i))
                    .unwrap()
        }
        false => value(content),
    }
}

/// The ownership record. Writing it is one step, and it is on the disk after that.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Record {
    pub(crate) recorded: Recorded,
    pub(crate) is_in_use: bool,
}

impl Record {
    pub(crate) fn stopped(generation: &Generation) -> Self {
        Self {
            recorded: Recorded {
                owner: generation.number.owner,
                generation: Some(generation.clone()),
            },
            is_in_use: false,
        }
    }

    /// The rules of 6.4 for `continues`.
    pub(crate) fn accepts(&self, found: &Generation) -> bool {
        let Recorded { owner, generation } = &self.recorded;
        let Some(recorded) = generation else {
            return false;
        };
        found == recorded
            || self.is_in_use
                && found.store == recorded.store
                && found.number > recorded.number
                && found.number.owner == *owner
    }
}

/// What the next start may find.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Truth {
    /// The last content for which there was a success.
    pub(crate) confirmed: u32,
    /// The one that is written, or was lost because of an error.
    pub(crate) maybe: Option<u32>,
}

impl Truth {
    pub(crate) fn of(confirmed: u32) -> Self {
        Self {
            confirmed,
            maybe: None,
        }
    }

    pub(crate) fn allows(&self, value: u32) -> bool {
        value == self.confirmed || Some(value) == self.maybe
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Use {
    /// The VM starts with what it has.
    Start,
    /// It is restored, and gets this content.
    Restore(u32),
    /// Somebody changes the content while the VM is stopped.
    Change(u32),
    /// As `Restore`, into a new store.
    NewStore(u32),
}

/// The files, and everything outside of the store.
pub(crate) trait Host: Files + Clone {
    /// Writes the record. An error means that the old one is still there.
    fn write_record(&self, record: &Record) -> io::Result<()>;
    /// The guest has heard that this change was stored.
    fn confirmed(&self, _: u32) {}
    /// From now on, this is what a start after a sudden end gets, and may find. While the guest runs, no
    /// prepared generation may be there, not even after a loss of power (6.3).
    fn changed(&self, _: &Record, _: &Truth, _guest_runs: bool) {}
}

impl Host for std::rc::Rc<memory::Memory> {
    fn write_record(&self, _: &Record) -> io::Result<()> {
        self.before_record()
    }
}

/// Uses the store once, and changes the content to each of `changes`. The error says where it ended;
/// the record and `truth` are always those of this moment.
pub(crate) fn run<H: Host>(
    host: &H,
    record: &mut Record,
    truth: &mut Truth,
    how: Use,
    changes: &[u32],
) -> Result<(), String> {
    let recorded = record.recorded.clone();
    if !matches!(how, Use::NewStore(_)) {
        host.changed(record, truth, false);
    }
    let locked = Locked::of(host.clone());
    let opened = match how {
        Use::NewStore(_) => locked.open_new(recorded),
        _ => locked.open(recorded),
    };
    let opened = opened.map_err(|e| format!("open: {e}"))?;
    let mut found = None;
    let new = match (how, opened.candidate()) {
        (Use::Restore(new), Some(_)) => new_generation(Reason::Restored, content_of(new)),
        (Use::Change(new), Some(_)) => new_generation(Reason::Changed, content_of(new)),
        (Use::NewStore(new), None) => new_generation(Reason::Restored, content_of(new)),
        (Use::Start, Some(candidate)) => {
            let value = value_of(&candidate.content);
            assert!(
                record.accepts(&candidate.generation),
                "{record:?}: {candidate:?}"
            );
            assert!(truth.allows(value), "{value} instead of {truth:?}");
            found = Some(value);
            let is_same = Some(&candidate.generation) == record.recorded.generation.as_ref()
                && candidate.generation.number.owner == record.recorded.owner;
            match is_same {
                true => None,
                false => new_generation(Reason::Start, candidate.content.clone()),
            }
        }
        (_, candidate) => panic!("{how:?} with {candidate:?}"),
    };
    let prepared = opened.prepare(new).map_err(|e| format!("prepare: {e}"))?;
    let before = record.clone();
    let used = prepared.used().clone();
    if let Some(old) = &before.recorded.generation {
        let is_same = used == *old;
        assert!(
            is_same || used.number > old.number,
            "{used:?} after {old:?}"
        );
    }
    assert_eq!(used.number.owner, before.recorded.owner);
    let is_change = matches!(how, Use::Change(_));
    let new = Record {
        recorded: Recorded {
            generation: Some(used),
            ..before.recorded
        },
        is_in_use: !is_change,
    };
    host.write_record(&new)
        .map_err(|e| format!("record: {e}"))?;
    *record = new;
    if let Use::Restore(new) | Use::Change(new) | Use::NewStore(new) = how {
        *truth = Truth::of(new);
    }
    // The guest will see this one. Before the record was written, a loss of power could still bring the
    // other one back, and nobody would know the difference.
    if let Some(found) = found {
        *truth = Truth::of(found);
    }
    host.changed(record, truth, false);
    if is_change {
        prepared.finish();
        return Ok(());
    }
    let mut active = match prepared.activate() {
        Ok(active) => active,
        Err(ActivateError::NotChanged(e)) => panic!("nobody else writes here: {e}"),
        Err(ActivateError::Unknown(e)) => return Err(format!("activate: {e}")),
    };
    host.changed(record, truth, true);
    for change in changes {
        truth.maybe = Some(*change);
        host.changed(record, truth, true);
        match active.commit(&about(Reason::Guest), &content_of(*change)) {
            Ok(_) => {
                *truth = Truth::of(*change);
                host.confirmed(*change);
                host.changed(record, truth, true);
            }
            // The guest gets an error, and goes on with the old value.
            Err(CommitError::NotChanged(_)) => truth.maybe = None,
            Err(e) => {
                let e = e.to_string();
                assert!(active.commit(&about(Reason::Guest), &content(0)).is_err());
                assert_eq!(active.finish(), Err(Lost));
                return Err(format!("commit: {e}"));
            }
        }
    }
    let last = active.finish().unwrap();
    let stopped = Record::stopped(&last);
    host.write_record(&stopped)
        .map_err(|e| format!("record: {e}"))?;
    *record = stopped;
    host.changed(record, truth, false);
    Ok(())
}
