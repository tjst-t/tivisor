//! Which generation a start uses, and which stores are refused (6.4 and 6.5).

use std::rc::Rc;

use super::memory::{Memory, Operation, Plan};
use super::*;

/// The files of a directory: numbers of the owner and the sequence, the end of the name, and data.
#[derive(Clone, Default)]
struct Builder(Vec<(String, Vec<u8>)>);

impl Builder {
    fn data(mut self, owner: u64, sequence: u64, end: &str, data: Vec<u8>) -> Self {
        self.0
            .push((format!("{owner:016x}-{sequence:016x}.{end}"), data));
        self
    }

    /// The content is the sequence.
    fn good(self, owner: u64, sequence: u64, end: &str) -> Self {
        let (_, data) = file(number(owner, sequence), sequence as u32);
        self.data(owner, sequence, end, data)
    }

    fn bad(self, owner: u64, sequence: u64, end: &str) -> Self {
        let (_, mut data) = file(number(owner, sequence), sequence as u32);
        data[60] ^= 1;
        self.data(owner, sequence, end, data)
    }

    fn named(mut self, name: &str) -> Self {
        self.0.push((name.into(), vec![1, 2, 3]));
        self
    }

    fn files(&self) -> Rc<Memory> {
        Rc::new(Memory::of(self.0.clone()))
    }

    fn open(&self, recorded: &Recorded) -> Result<Opened<Rc<Memory>>, OpenError> {
        let files = self.files();
        let before = files.contents();
        let result = Locked::of(files.clone()).open(recorded.clone());
        assert_eq!(files.contents(), before, "opening changes nothing");
        result
    }

    /// The sequences of the candidate and of the unused ones.
    fn finds(&self, recorded: &Recorded) -> (Option<u64>, Vec<u64>) {
        let opened = self.open(recorded).unwrap();
        let candidate = opened.candidate().map(|candidate| {
            let sequence = candidate.generation.number.sequence;
            assert_eq!(u64::from(value(&candidate.content)), sequence);
            sequence
        });
        let unused = opened.unused().iter().map(|g| g.number.sequence);
        (candidate, unused.collect())
    }

    fn fails(&self, recorded: &Recorded) -> OpenError {
        let error = self.open(recorded).map(|_| ()).unwrap_err();
        assert!(!error.to_string().is_empty());
        error
    }
}

fn files() -> Builder {
    Builder::default()
}

fn recorded(owner: u64, sequence: u64) -> Recorded {
    let (generation, _) = file(number(owner, sequence), sequence as u32);
    Recorded {
        owner,
        generation: Some(generation),
    }
}

/// The record belongs to a new owner, who has not written any variables yet.
fn moved(owner: u64, recorded: Recorded) -> Recorded {
    Recorded { owner, ..recorded }
}

macro_rules! assert_matches {
    ($value:expr, $pattern:pat $(if $guard:expr)?) => {{
        let value = $value;
        assert!(matches!(&value, $pattern $(if $guard)?), "{value:?}");
    }};
}

#[test]
fn the_newest_valid_generation_is_the_candidate() {
    let two = files().good(1, 1, "valid").good(1, 2, "valid");
    assert_eq!(two.finds(&recorded(1, 2)), (Some(2), vec![]));
    // The VMM compares these with the record.
    assert_eq!(two.finds(&recorded(1, 1)), (Some(2), vec![]));
    assert_eq!(two.finds(&recorded(1, 3)), (Some(2), vec![]));
    let mut other = recorded(1, 2);
    other.generation.as_mut().unwrap().hash[5] ^= 1;
    assert_eq!(two.finds(&other), (Some(2), vec![]));
    let none = Recorded {
        owner: 1,
        generation: None,
    };
    assert_eq!(two.finds(&none), (Some(2), vec![]));
    // Files that nobody uses.
    let more = two.good(9, 9, "broken").named("writing").named("notes.txt");
    assert_eq!(more.finds(&recorded(1, 2)), (Some(2), vec![]));
    let opened = more.open(&recorded(1, 2)).unwrap();
    assert_eq!(opened.notices().unknown, ["\"notes.txt\""]);
    assert_eq!(opened.notices().damaged, []);
}

#[test]
fn a_prepared_generation_counts_only_if_the_record_names_it() {
    let store = files().good(1, 1, "valid").good(1, 2, "prepared");
    assert_eq!(store.finds(&recorded(1, 1)), (Some(1), vec![2]));
    assert_eq!(store.finds(&recorded(1, 2)), (Some(2), vec![]));
    assert!(
        store
            .open(&recorded(1, 2))
            .unwrap()
            .candidate()
            .unwrap()
            .is_prepared
    );
    assert!(
        !store
            .open(&recorded(1, 1))
            .unwrap()
            .candidate()
            .unwrap()
            .is_prepared
    );
    // Every part has to be right.
    for change in [
        |g: &mut Generation| g.hash[7] ^= 1,
        |g: &mut Generation| g.number.sequence = 3,
    ] {
        let mut other = recorded(1, 2);
        change(other.generation.as_mut().unwrap());
        assert_eq!(store.finds(&other), (Some(1), vec![2]));
    }
    // It is not newer than a valid one.
    for sequence in [2, 3] {
        let store = store.clone().good(1, sequence, "valid");
        let found = store.open(&recorded(1, 2)).unwrap();
        assert!(!found.candidate().unwrap().is_prepared);
        assert_eq!(store.finds(&recorded(1, 2)), (Some(sequence), vec![]));
    }
    // Nor is it unused if the valid one has the same number.
    let store = files().good(1, 2, "valid").good(1, 2, "prepared");
    let other = recorded(1, 1);
    assert_eq!(store.finds(&other), (Some(2), vec![]));
    // Also if both have the same number, but not the same content.
    let (_, other) = file(number(1, 2), 9);
    let store = files().data(1, 2, "valid", other).good(1, 2, "prepared");
    let found = store.open(&recorded(1, 2)).unwrap();
    assert_eq!(found.unused(), []);
    assert_eq!(value(&found.candidate().unwrap().content), 9);
    assert!(!found.candidate().unwrap().is_prepared);
    // An older one does not even count for a new owner, who has nothing else.
    let store = files().good(1, 3, "valid").good(1, 2, "prepared");
    assert_eq!(store.finds(&moved(2, recorded(1, 2))), (None, vec![]));
    // Without a valid one, all are shown.
    let store = files().good(1, 1, "prepared").good(1, 2, "prepared");
    assert_eq!(store.finds(&recorded(1, 7)), (None, vec![2, 1]));
    assert_eq!(store.finds(&recorded(1, 1)), (Some(1), vec![2]));
}

#[test]
fn at_most_16_unused_generations_are_shown() {
    let mut store = files().good(1, 1, "valid");
    for sequence in 2..=20 {
        store = store.good(1, sequence, "prepared");
    }
    let (candidate, unused) = store.finds(&recorded(1, 20));
    assert_eq!(candidate, Some(20));
    assert_eq!(unused, (4..=19).rev().collect::<Vec<_>>());
}

/// The record comes from the VMM. If an attacker has written it, the answer is never an older one.
#[test]
fn older_variables_are_refused() {
    let two = files().good(1, 1, "valid").good(1, 2, "valid");
    // The new owner has written one, and the record says that there is another owner now.
    let store = files().good(1, 8, "valid").good(2, 1, "valid");
    assert_matches!(store.fails(&recorded(1, 8)), OpenError::OwnerTooSmall(2));
    assert_eq!(store.finds(&recorded(2, 1)), (Some(1), vec![]));
    let older = moved(2, recorded(1, 8));
    assert_eq!(store.finds(&older), (Some(1), vec![]));
    let error = store.fails(&moved(3, recorded(1, 8)));
    assert_matches!(error, OpenError::Older(n) if *n == number(2, 1));
    let error = two.fails(&moved(2, recorded(1, 1)));
    assert_matches!(error, OpenError::Older(n) if *n == number(1, 2));
    // The owner has changed, and the last one is named.
    assert_eq!(two.finds(&moved(2, recorded(1, 2))), (Some(2), vec![]));
    // Nothing leads to these variables. The VMM refuses that.
    assert_eq!(two.finds(&moved(2, recorded(1, 7))), (None, vec![]));
    // A damaged file counts with its name.
    let damaged = files()
        .good(1, 8, "valid")
        .bad(2, 1, "valid")
        .good(2, 2, "valid");
    assert_matches!(damaged.fails(&recorded(1, 8)), OpenError::OwnerTooSmall(2));
    // No record has this.
    let wrong = Recorded {
        owner: 1,
        ..recorded(2, 1)
    };
    assert_matches!(store.fails(&wrong), OpenError::OwnerTooSmall(2));
    let new = Locked::of(files().files()).open_new(wrong);
    assert_matches!(new, Err(OpenError::OwnerTooSmall(2)));
}

#[test]
fn a_damaged_newest_generation_is_not_replaced_by_an_older_one() {
    let is_newest = |e: OpenError, sequence| {
        let name = Name::Generation(number(1, sequence), Kind::Valid);
        assert_matches!(e, OpenError::NewestDamaged(n, _) if *n == name);
    };
    let store = files().good(1, 1, "valid").bad(1, 2, "valid");
    is_newest(store.fails(&recorded(1, 1)), 2);
    is_newest(store.fails(&recorded(1, 2)), 2);
    is_newest(files().bad(1, 1, "valid").fails(&recorded(1, 1)), 1);
    // One that nobody chose does not help.
    let store = store.good(1, 3, "prepared");
    is_newest(store.fails(&recorded(1, 1)), 2);
    is_newest(store.fails(&recorded(1, 2)), 2);
    assert_eq!(store.finds(&recorded(1, 3)), (Some(3), vec![]));
    let opened = store.open(&recorded(1, 3)).unwrap();
    let name = Name::Generation(number(1, 2), Kind::Valid);
    let damaged = [(name, Damage::Format(FormatError::Hash))];
    assert_eq!(opened.notices().damaged, damaged);
    // An older one does no harm.
    let store = files().bad(1, 1, "valid").good(1, 2, "valid");
    assert_eq!(store.finds(&recorded(1, 2)), (Some(2), vec![]));
    assert_eq!(
        store.open(&recorded(1, 2)).unwrap().notices().damaged.len(),
        1
    );
}

#[test]
fn a_damaged_prepared_generation_of_the_record_is_not_ignored() {
    let store = files().good(1, 1, "valid").bad(1, 2, "prepared");
    let name = Name::Generation(number(1, 2), Kind::Prepared);
    let error = store.fails(&recorded(1, 2));
    assert_matches!(error, OpenError::RecordedDamaged(n, _) if *n == name);
    let alone = files().bad(1, 2, "prepared");
    let error = alone.fails(&recorded(1, 2));
    assert_matches!(error, OpenError::RecordedDamaged(n, _) if *n == name);
    // The user chooses the one before. Then it is removed, and the caller hears of it.
    let opened = store.open(&recorded(1, 1)).unwrap();
    assert_eq!(opened.candidate().unwrap().generation.number, number(1, 1));
    assert_eq!(opened.unused(), []);
    let damage = Damage::Format(FormatError::Hash);
    assert_eq!(opened.notices().damaged, [(name, damage.clone())]);
    let prepared = opened.prepare(None).unwrap();
    assert_eq!(prepared.removed(), [(name, Some(damage))]);
    // It is not newer than the valid one, so it could not be used in any case.
    let store = files().good(1, 2, "valid").bad(1, 2, "prepared");
    assert_eq!(store.finds(&recorded(1, 2)), (Some(2), vec![]));
    let opened = store.open(&recorded(1, 2)).unwrap();
    assert_eq!(opened.prepare(None).unwrap().removed().len(), 1);
    // Without any that can be read, nothing can be written either.
    let opened = alone.open(&recorded(1, 1)).unwrap();
    assert_eq!((opened.candidate(), opened.store()), (None, None));
    let new = new_generation(Reason::Changed, content(5));
    assert_matches!(opened.prepare(new), Err(PrepareError::NoCandidate));
}

/// `change --recover` keeps the damaged file of the record. Otherwise, a user who stops there would not
/// hear of the damage again (10.3).
#[test]
fn a_damaged_generation_of_the_record_stays_until_the_record_changes() {
    let name = Name::Generation(number(1, 2), Kind::Prepared);
    let store = files()
        .good(1, 1, "valid")
        .bad(1, 2, "prepared")
        .bad(1, 3, "prepared");
    let files = store.files();
    let locked = Locked::of(files.clone());
    let opened = locked.open_undamaged(recorded(1, 2)).unwrap();
    assert_eq!(opened.candidate().unwrap().generation.number, number(1, 1));
    let prepared = opened.prepare(new_generation(Reason::Changed, content(5)));
    let prepared = prepared.unwrap();
    let removed: Vec<_> = prepared.removed().iter().map(|(name, _)| *name).collect();
    assert_eq!(removed, [Name::Generation(number(1, 3), Kind::Prepared)]);
    let used = prepared.finish();
    assert_eq!(used.number, number(1, 4));
    let again = Locked::of(files.clone()).open(recorded(1, 2));
    assert_matches!(again, Err(OpenError::RecordedDamaged(n, _)) if *n == name);
    // The record names the new one now.
    let recorded = Recorded {
        owner: 1,
        generation: Some(used),
    };
    let opened = Locked::of(files.clone()).open(recorded).unwrap();
    let prepared = opened.prepare(None).unwrap();
    assert_eq!(prepared.removed().len(), 1);
    prepared.activate().unwrap();
    assert!(files.names().iter().all(|name| name.ends_with(".valid")));

    // Without a valid one, there is nothing to go back to. A prepared one does not count.
    let alone = self::files().bad(1, 2, "prepared");
    for (store, unused) in [(alone.clone(), 0), (alone.good(1, 3, "prepared"), 1)] {
        for sequence in [2, 3] {
            let locked = Locked::of(store.files());
            let opened = locked.open_undamaged(self::recorded(1, sequence)).unwrap();
            assert_eq!((opened.candidate(), opened.newest()), (None, None));
            assert_eq!(opened.unused().len(), unused);
            let new = new_generation(Reason::Changed, content(5));
            assert_matches!(opened.prepare(new), Err(PrepareError::NoCandidate));
        }
    }
}

/// Going back would lose a prepared generation of the record that is good. The caller sees it.
#[test]
fn a_good_prepared_generation_of_the_record_is_shown_when_going_back() {
    let store = files().good(1, 1, "valid").good(1, 2, "prepared");
    let recorded = recorded(1, 2);
    let locked = Locked::of(store.files());
    let opened = locked.open_undamaged(recorded.clone()).unwrap();
    assert_eq!(opened.candidate().unwrap().generation.number, number(1, 1));
    assert_eq!(opened.unused(), [recorded.generation.unwrap()]);
}

/// Going back does not help whoever has taken the VMM over either.
#[test]
fn going_back_does_not_lead_to_an_earlier_owner() {
    let store = files().good(1, 8, "valid").bad(2, 1, "valid");
    let back = |recorded| Locked::of(store.files()).open_undamaged(recorded);
    assert_matches!(back(recorded(1, 8)), Err(OpenError::OwnerTooSmall(2)));
    let opened = back(moved(2, recorded(1, 8))).unwrap();
    assert_eq!(opened.candidate().unwrap().generation.number, number(1, 8));
}

/// An error of the disk can be over the next time. Then the file is as good as before.
#[test]
fn only_a_file_with_wrong_content_is_put_aside() {
    let store = files().good(1, 1, "valid").good(1, 2, "valid");
    let files = store.files();
    // The names come first, and then the files in the order of their numbers.
    files.set_plan(Plan::FailsAt(1, libc::EIO));
    let opened = Locked::of(files.clone()).open(recorded(1, 2)).unwrap();
    let name = Name::Generation(number(1, 1), Kind::Valid);
    assert_matches!(&opened.notices().damaged[..], [(n, Damage::Unreadable(_))] if *n == name);
    let mut active = opened.prepare(None).unwrap().activate().unwrap();
    assert!(active.not_renamed().is_empty());
    let one = "0000000000000001-0000000000000001.valid";
    assert_eq!(files.names()[0], one);
    active.commit(&about(Reason::Guest), &content(3)).unwrap();
    active.commit(&about(Reason::Guest), &content(4)).unwrap();
    assert_eq!(files.names()[0], one);
    let last = active.finish().unwrap();

    // It can be used to go back.
    let mut contents = files.contents();
    for name in files.names().iter().filter(|name| *name != one) {
        contents.get_mut(name).unwrap()[60] ^= 1;
    }
    let recorded = Recorded {
        owner: 1,
        generation: Some(last),
    };
    let locked = Locked::of(Rc::new(Memory::of(contents)));
    let opened = locked.open_undamaged(recorded).unwrap();
    assert_eq!(opened.candidate().unwrap().generation.number, number(1, 1));

    // Wrong content does not get better, even if it is a correct file with another number.
    let other = file(number(1, 7), 7).1;
    let wrong = self::files().data(1, 1, "valid", other);
    for store in [wrong, self::files().bad(1, 1, "valid")] {
        let files = store.good(1, 2, "valid").files();
        let opened = Locked::of(files.clone())
            .open(self::recorded(1, 2))
            .unwrap();
        opened.prepare(None).unwrap().activate().unwrap();
        assert_eq!(files.names()[0], one.replace("valid", "broken"));
    }
}

/// Nobody else writes here. If somebody did, the content would be that of another generation.
#[test]
fn a_candidate_that_changes_while_it_is_read_is_not_used() {
    let other_number = files().good(1, 1, "valid").good(1, 2, "valid");
    // This file is not read, but the candidate gets its content.
    let mut other_content = files().good(1, 2, "valid");
    let (_, data) = file(number(1, 2), 9);
    other_content.0.push(("writing".into(), data));
    // Before the candidate is read again: the names, and each generation.
    for (store, before) in [(other_number, 3), (other_content, 2)] {
        let files = store.files();
        files.set_plan(Plan::ExchangesAt(before));
        let result = Locked::of(files.clone()).open(recorded(1, 2));
        assert_matches!(&result, Err(OpenError::Io(e)) if e.to_string().contains("has changed"));
        assert_eq!(files.log().len(), before + 1);
    }
}

/// The disk fails only when the candidate is read again. Nobody has changed the file then.
#[test]
fn an_error_of_the_disk_is_no_change() {
    let valid = files().good(1, 1, "valid").good(1, 2, "valid");
    let prepared = files().good(1, 1, "valid").good(1, 2, "prepared");
    for (store, kind) in [(valid, Kind::Valid), (prepared, Kind::Prepared)] {
        // After the names and each generation.
        let files = store.files();
        files.set_plan(Plan::FailsAt(3, libc::EIO));
        let result = Locked::of(files.clone()).open(recorded(1, 2));
        let Err(OpenError::File(name, e)) = &result else {
            panic!("{result:?}");
        };
        assert_eq!(*name, Name::Generation(number(1, 2), kind));
        let expected = std::io::Error::from_raw_os_error(libc::EIO).to_string();
        assert_eq!(e.to_string(), expected);
        assert_eq!(files.log().len(), 4);
        // Nothing is lost.
        files.set_plan(Plan::Works);
        Locked::of(files).open(recorded(1, 2)).unwrap();
    }
}

/// The owner has changed since the copy, so nothing in it can be used without a choice.
#[test]
fn a_copy_from_before_another_owner_shows_what_it_has() {
    let store = files().good(1, 7, "valid").good(1, 8, "valid");
    let opened = store.open(&recorded(2, 3)).unwrap();
    assert_eq!(opened.candidate(), None);
    let newest = opened.newest().unwrap().clone();
    assert_eq!(newest.number, number(1, 8));
    let new = new_generation(Reason::Restored, content(5));
    assert_matches!(opened.prepare(new), Err(PrepareError::NoCandidate));
    let chosen = Recorded {
        owner: 2,
        generation: Some(newest),
    };
    assert_eq!(store.finds(&chosen), (Some(8), vec![]));
    assert_eq!(prepares(&store, &chosen).unwrap(), number(2, 1));
}

#[test]
fn each_kind_of_damage_is_found() {
    let two = file(number(1, 2), 2).1;
    let wrong_number = Damage::Number(number(1, 2));
    for (data, expected) in [
        (vec![], Damage::Format(FormatError::NotVariables)),
        (two[..80].to_vec(), Damage::Format(FormatError::Hash)),
        (two.clone(), wrong_number),
    ] {
        let store = files().data(1, 3, "valid", data);
        let error = store.fails(&recorded(1, 3));
        assert_matches!(error, OpenError::NewestDamaged(_, damage) if *damage == expected);
    }
}

/// A file of a later TiVisor is good, so it must not be removed or put aside.
#[test]
fn a_file_of_another_version_stops_everything() {
    let mut data = file(number(1, 1), 1).1;
    data[8] = 2;
    for end in ["valid", "prepared"] {
        let store = files().data(1, 1, end, data.clone()).good(1, 2, "valid");
        let error = store.fails(&recorded(1, 2));
        assert_matches!(error, OpenError::Version(_, 2));
    }
}

#[test]
fn strange_names_are_refused_if_they_look_like_generations() {
    let good = "0000000000000001-0000000000000002";
    for name in [
        format!("{good}.valid"),
        format!("{good}.prepared"),
        format!("{good}.broken"),
    ] {
        let parsed = crate::directory::Name::parse(name.as_bytes());
        let crate::directory::Parsed::Known(known) = parsed else {
            panic!("{name}");
        };
        assert_eq!(known.to_string(), name);
    }
    for name in [
        ".valid",
        "1-2.valid",
        "0000000000000001-0000000000000002 .prepared",
        "0000000000000001-000000000000000A.valid",
        "0000000000000000-0000000000000002.valid",
        "+000000000000001-0000000000000002.valid",
        "0000000000000001_0000000000000002.valid",
        "00000000000000001-0000000000000002.valid",
        "0000000000000001-0000000000000002-3.valid",
        "a\n\u{1b}.valid",
    ] {
        let store = files().good(1, 1, "valid").named(name);
        let error = store.fails(&recorded(1, 1));
        assert_matches!(&error, OpenError::StrangeName(shown) if *shown == format!("{name:?}"));
        assert!(!error.to_string().contains(char::is_control));
    }
    for name in [
        "old.broken",
        "0000000000000001-0000000000000002.valid~",
        "0000000000000001-0000000000000002.valid.gz",
        "0000000000000001-0000000000000002",
        "Writing",
        "writing.valid.old",
    ] {
        let store = files().good(1, 1, "valid").named(name);
        assert_eq!(store.finds(&recorded(1, 1)), (Some(1), vec![]));
        let opened = store.open(&recorded(1, 1)).unwrap();
        assert_eq!(opened.notices().unknown, [format!("{name:?}")]);
    }
}

#[test]
fn an_empty_directory_is_only_for_a_new_store() {
    for store in [
        files(),
        files().named("writing"),
        files().good(1, 1, "broken"),
    ] {
        assert_matches!(store.fails(&recorded(1, 1)), OpenError::Empty);
    }
    for name in ["writing", "x", "0000000000000001-0000000000000002.valid"] {
        let store = Locked::of(files().named(name).files());
        let error = store.open_new(recorded(1, 1)).map(|_| ());
        let shown = format!("{name:?}");
        assert_matches!(error, Err(OpenError::NotEmpty(n)) if *n == shown);
    }
}

#[test]
fn too_many_files_are_refused_but_damaged_ones_that_were_put_aside_do_not_count() {
    let mut store = files();
    for sequence in 1..=64 {
        store = store.good(1, sequence, "valid");
    }
    for sequence in 100..1000 {
        store = store.data(1, sequence, "broken", vec![]);
    }
    assert_eq!(store.finds(&recorded(1, 64)), (Some(64), vec![]));
    let more = store.clone().good(1, 65, "prepared");
    let error = more.fails(&recorded(1, 64));
    assert_matches!(error, OpenError::TooManyGenerations);
    for i in 0..60 {
        store = store.named(&format!("{i}"));
    }
    assert_eq!(store.finds(&recorded(1, 64)), (Some(64), vec![]));
    let error = store.named("last").fails(&recorded(1, 64));
    assert_matches!(error, OpenError::TooManyNames);
}

fn of_other_store(owner: u64, sequence: u64) -> Vec<u8> {
    let store = StoreId::from_bytes([0x88; 16]);
    let number = number(owner, sequence);
    let new = Stored::to_file(
        store,
        number,
        &about(Reason::Guest),
        &content(sequence as u32),
    );
    new.unwrap().1
}

#[test]
fn files_of_two_stores_are_never_used_together() {
    let store = files().good(1, 1, "valid");
    for end in ["valid", "prepared"] {
        let store = store.clone().data(1, 2, end, of_other_store(1, 2));
        for sequence in [1, 2] {
            let error = store.fails(&recorded(1, sequence));
            assert_matches!(error, OpenError::MixedStores(..));
        }
    }
    // Nobody can believe what a damaged file says.
    let mut data = of_other_store(1, 0);
    data[70] ^= 1;
    let store = store.data(1, 0, "valid", data);
    assert_eq!(store.finds(&recorded(1, 1)), (Some(1), vec![]));
}

/// The VMM refuses it, and tells the user what is there.
#[test]
fn another_store_than_that_of_the_record_is_only_shown() {
    let mut other = recorded(1, 1);
    other.generation.as_mut().unwrap().store = StoreId::from_bytes([0x88; 16]);
    let of_valid = files()
        .good(2, 1, "valid")
        .good(2, 2, "valid")
        .good(2, 3, "prepared");
    let of_prepared = files().good(2, 4, "prepared").good(2, 5, "prepared");
    let of_older = files().good(2, 1, "prepared").good(2, 2, "valid");
    for (store, sequence, unused) in [
        (of_valid, 2, vec![3]),
        (of_prepared, 5, vec![5, 4]),
        (of_older, 2, vec![]),
    ] {
        assert_eq!(store.finds(&other), (Some(sequence), unused));
        for new in [None, new_generation(Reason::Start, content(1))] {
            let files = store.files();
            let before = files.contents();
            let opened = Locked::of(files.clone()).open(other.clone()).unwrap();
            assert_eq!(opened.store(), Some(STORE));
            assert_matches!(opened.prepare(new), Err(PrepareError::OtherStore));
            assert_eq!(files.contents(), before);
        }
    }
    let damaged = files().good(1, 1, "valid").bad(1, 2, "valid");
    assert_matches!(damaged.fails(&other), OpenError::NewestDamaged(..));
}

#[test]
fn prepared_generations_without_a_valid_one_are_shown() {
    let store = files().good(1, 4, "prepared").good(1, 5, "prepared");
    for sequence in [3, 6] {
        assert_eq!(store.finds(&recorded(1, sequence)), (None, vec![5, 4]));
    }
}

/// The random identity of a new store cannot be an earlier one, unless a program is wrong.
#[test]
fn a_new_store_never_has_an_earlier_identity() {
    let other = StoreId::from_bytes([0x88; 16]);
    let of = |store| Generation {
        store,
        ..recorded(1, 1).generation.unwrap()
    };
    for (saved, named, is_same) in [
        (Some(STORE), None, true),
        (Some(other), Some(STORE), true),
        (None, Some(STORE), true),
        (Some(other), Some(other), false),
        (None, None, false),
    ] {
        let files = files().files();
        let recorded = Recorded {
            owner: 1,
            generation: named.map(of),
        };
        let mut opened = Locked::of(files.clone()).open_new(recorded).unwrap();
        opened.set_store(STORE);
        let mut new = new_generation(Reason::Restored, content(1)).unwrap();
        new.about.source = saved.map(of);
        let result = opened.prepare(Some(new));
        assert_eq!(matches!(result, Err(PrepareError::SameStore)), is_same);
        assert_eq!(result.is_ok(), !is_same);
        assert_eq!(files.contents().is_empty(), is_same);
    }
}

/// The record says nothing about the files of another store, whatever numbers they have.
#[test]
fn damage_in_another_store_is_that_of_its_newest_generation() {
    let other = files().data(1, 1, "valid", of_other_store(1, 1));
    let store = other.clone().bad(1, 2, "prepared");
    let opened = store.open(&recorded(1, 2)).unwrap();
    let candidate = opened.candidate().unwrap();
    assert_eq!(candidate.generation.number, number(1, 1));
    let store = other.bad(1, 3, "valid").bad(1, 4, "prepared");
    let name = Name::Generation(number(1, 3), Kind::Valid);
    assert_matches!(store.fails(&recorded(1, 4)), OpenError::NewestDamaged(n, _) if *n == name);
}

fn prepares(store: &Builder, recorded: &Recorded) -> Result<GenerationNumber, PrepareError> {
    let files = store.files();
    let before = files.contents();
    let opened = Locked::of(files.clone()).open(recorded.clone()).unwrap();
    let result = opened.prepare(new_generation(Reason::Start, content(77)));
    if result.is_err() {
        assert_eq!(files.contents(), before);
    }
    result.map(|prepared| prepared.used().number)
}

/// 6.5: larger than all numbers of this owner that were ever seen.
#[test]
fn a_new_generation_has_an_unused_number() {
    let store = files().good(1, 4, "valid").good(1, 5, "valid");
    assert_eq!(prepares(&store, &recorded(1, 5)).unwrap(), number(1, 6));
    assert_eq!(prepares(&store, &recorded(1, 9)).unwrap(), number(1, 10));
    let moved = moved(3, recorded(1, 5));
    assert_eq!(prepares(&store, &moved).unwrap(), number(3, 1));
    for (end, sequence) in [("prepared", 8), ("broken", 8)] {
        let store = store.clone().bad(1, sequence, end);
        assert_eq!(prepares(&store, &recorded(1, 5)).unwrap(), number(1, 9));
        let store = store.bad(2, 30, "broken");
        assert_eq!(prepares(&store, &recorded(1, 5)).unwrap(), number(1, 9));
    }
}

#[test]
fn numbers_that_nobody_can_reach_are_refused() {
    const FAR: u64 = 1 << 32;
    let store = files().good(1, 5, "valid");
    // Whoever has taken the VMM over writes the sequence of the record.
    let far = |sequence| {
        let mut recorded = recorded(1, 5);
        recorded.generation.as_mut().unwrap().number.sequence = sequence;
        recorded
    };
    let next = prepares(&store, &far(5 + FAR - 1)).unwrap();
    assert_eq!(next, number(1, 5 + FAR));
    for sequence in [5 + FAR, u64::MAX] {
        assert_matches!(prepares(&store, &far(sequence)), Err(PrepareError::TooFar));
    }
    // And the number of the owner.
    let next = prepares(&store, &moved(FAR, recorded(1, 5))).unwrap();
    assert_eq!(next, number(FAR, 1));
    for owner in [1 + FAR, u64::MAX] {
        let result = prepares(&store, &moved(owner, recorded(1, 5)));
        assert_matches!(result, Err(PrepareError::TooFar));
        // Also if somebody says that no new generation is needed.
        let opened = store.open(&moved(owner, recorded(1, 5))).unwrap();
        assert_matches!(opened.prepare(None), Err(PrepareError::TooFar));
    }
    // A new store is compared with the saved data.
    let new_store = |source: Option<u64>, sequence| {
        let mut new = new_generation(Reason::Restored, content(1)).unwrap();
        new.about.source = source.map(|sequence| file(number(1, sequence), 1).0);
        let opened = Locked::of(files().files()).open_new(far(sequence)).unwrap();
        opened.prepare(Some(new)).map(|p| p.used().number)
    };
    assert_eq!(new_store(Some(FAR), 9).unwrap(), number(1, 10));
    let next = new_store(Some(100), 99 + FAR).unwrap();
    assert_eq!(next, number(1, 100 + FAR));
    assert_matches!(new_store(Some(100), 100 + FAR), Err(PrepareError::TooFar));
    assert_eq!(new_store(None, FAR - 1).unwrap(), number(1, FAR));
    assert_matches!(new_store(None, FAR), Err(PrepareError::TooFar));
}

/// The VM still runs, and can read its variables (6.2).
#[test]
fn the_last_number_only_stops_changes() {
    let last = u64::MAX;
    let store = files().good(1, last, "valid");
    let result = prepares(&store, &recorded(1, last));
    assert_matches!(result, Err(PrepareError::SequenceFull));
    let files = store.files();
    let opened = Locked::of(files.clone()).open(recorded(1, last)).unwrap();
    let mut active = opened.prepare(None).unwrap().activate().unwrap();
    let before = files.contents();
    for _ in 0..2 {
        let result = active.commit(&about(Reason::Guest), &content(1));
        assert_matches!(result, Err(CommitError::SequenceFull));
    }
    assert_eq!(files.contents(), before);
    assert_eq!(active.finish().ok(), recorded(1, last).generation);
}

/// Only the candidate that the record names can be used without a new one.
#[test]
fn a_new_generation_is_needed_if_the_record_differs() {
    let store = files().good(1, 1, "valid").good(1, 2, "valid");
    for recorded in [
        recorded(1, 1),
        recorded(1, 3),
        moved(2, recorded(1, 2)),
        Recorded {
            owner: 1,
            generation: None,
        },
    ] {
        let opened = store.open(&recorded).unwrap();
        assert_matches!(opened.prepare(None), Err(PrepareError::NeedsNew));
    }
    let opened = store.open(&recorded(1, 2)).unwrap();
    assert_eq!(opened.prepare(None).unwrap().used().number, number(1, 2));
    let new = Locked::of(files().files())
        .open_new(recorded(1, 1))
        .unwrap();
    assert!(new.is_new());
    assert_matches!(new.prepare(None), Err(PrepareError::NeedsNew));
}

/// 6.3: it could be used by whoever takes the VMM over.
#[test]
fn an_unused_generation_that_stays_stops_the_start() {
    let store = files()
        .good(1, 1, "valid")
        .good(1, 2, "prepared")
        .good(1, 3, "prepared");
    for new in [None, new_generation(Reason::Start, content(5))] {
        let files = store.files();
        files.forbid_removing(".prepared");
        let before = files.contents();
        let opened = Locked::of(files.clone()).open(recorded(1, 1)).unwrap();
        let result = opened.prepare(new);
        let name = Name::Generation(number(1, 2), Kind::Prepared);
        assert_matches!(result, Err(PrepareError::Remove(n, _)) if *n == name);
        assert_eq!(files.contents(), before);
    }
    // The one of the record stays until another one is in use, so that the record can be set back.
    let files = store.files();
    let opened = Locked::of(files.clone()).open(recorded(1, 3)).unwrap();
    let new = new_generation(Reason::Restored, content(5));
    let prepared = opened.prepare(new).unwrap();
    let removed: Vec<_> = prepared
        .removed()
        .iter()
        .map(|(n, _)| n.to_string())
        .collect();
    assert_eq!(removed, ["0000000000000001-0000000000000002.prepared"]);
    let end = |name: &String| name[32..].to_string();
    let names: Vec<_> = files.names().iter().map(end).collect();
    assert_eq!(names, ["1.valid", "3.prepared", "4.prepared"]);
    let before = files.contents();
    files.forbid_removing(".prepared");
    assert_matches!(prepared.activate(), Err(ActivateError::Unknown(_)));
    let files = Rc::new(Memory::of(before));
    let mut recorded = recorded(1, 4);
    recorded.generation = Some(
        Stored::to_file(STORE, number(1, 4), &about(Reason::Restored), &content(5))
            .unwrap()
            .0,
    );
    let opened = Locked::of(files.clone()).open(recorded).unwrap();
    opened.prepare(None).unwrap().activate().unwrap();
    let names: Vec<_> = files.names().iter().map(end).collect();
    assert_eq!(names, ["1.valid", "4.valid"]);
}

/// Nobody but this process writes here, but if somebody did, nothing would be replaced.
#[test]
fn a_file_that_appears_is_not_replaced() {
    let files = files().good(1, 1, "valid").files();
    let opened = Locked::of(files.clone()).open(recorded(1, 1)).unwrap();
    let new = new_generation(Reason::Start, content(5));
    let prepared = opened.prepare(new).unwrap();
    files.add("0000000000000001-0000000000000002.valid", b"other");
    let before = files.contents();
    assert_matches!(prepared.activate(), Err(ActivateError::NotChanged(_)));
    assert_eq!(files.contents(), before);

    let files = self::files().good(1, 1, "valid").files();
    let opened = Locked::of(files.clone()).open(recorded(1, 1)).unwrap();
    let mut active = opened.prepare(None).unwrap().activate().unwrap();
    files.add("0000000000000001-0000000000000002.valid", b"other");
    let before = files.contents();
    let result = active.commit(&about(Reason::Guest), &content(5));
    assert_matches!(result, Err(CommitError::NotChanged(_)));
    assert_eq!(files.contents(), before);
}

/// `change --recover` (10.3). Until the record names the result, nothing is different.
#[test]
fn somebody_can_go_back_from_a_damaged_generation() {
    let store = files()
        .good(1, 1, "valid")
        .bad(1, 2, "valid")
        .good(1, 3, "prepared");
    let files = store.files();
    let opened = Locked::of(files.clone())
        .open_undamaged(recorded(1, 2))
        .unwrap();
    let candidate = opened.candidate().unwrap().clone();
    assert_eq!(candidate.generation.number, number(1, 1));
    // It must not be used itself.
    let again = Locked::of(files.clone())
        .open_undamaged(recorded(1, 1))
        .unwrap();
    assert_matches!(again.prepare(None), Err(PrepareError::NeedsNew));
    let new = new_generation(Reason::Changed, candidate.content);
    let used = opened.prepare(new).unwrap().finish();
    assert_eq!(used.number, number(1, 4));
    let old = Locked::of(files.clone()).open(recorded(1, 2));
    assert_matches!(old, Err(OpenError::NewestDamaged(..)));

    let recorded = Recorded {
        owner: 1,
        generation: Some(used.clone()),
    };
    let before = files.contents();
    for is_renamed in [false, true] {
        let files = Rc::new(Memory::of(before.clone()));
        if !is_renamed {
            files.add("0000000000000001-0000000000000002.broken", b"old");
        }
        let opened = Locked::of(files.clone()).open(recorded.clone()).unwrap();
        assert_eq!(value(&opened.candidate().unwrap().content), 1);
        let mut active = opened.prepare(None).unwrap().activate().unwrap();
        assert_eq!(active.not_renamed().is_empty(), is_renamed);
        active.commit(&about(Reason::Guest), &content(8)).unwrap();
        let last = active.finish().unwrap();
        // The damaged file is still there, and the next start works.
        let names = files.names().join(" ");
        assert!(names.contains("2.broken"), "{names}");
        assert_eq!(names.contains("2.valid"), !is_renamed, "{names}");
        let recorded = Recorded {
            owner: 1,
            generation: Some(last),
        };
        Locked::of(files).open(recorded).unwrap();
    }
}

#[test]
fn the_texts_of_all_errors_differ() {
    let name = Name::Generation(number(1, 2), Kind::Valid);
    let io = || std::io::Error::other("x");
    let damage = || Damage::Unreadable("x".into());
    let texts = [
        OpenError::Empty.to_string(),
        OpenError::NotEmpty("x".into()).to_string(),
        OpenError::StrangeName("x".into()).to_string(),
        OpenError::TooManyGenerations.to_string(),
        OpenError::TooManyNames.to_string(),
        OpenError::Access(name).to_string(),
        OpenError::Version(name, 2).to_string(),
        OpenError::MixedStores(name, name).to_string(),
        OpenError::NewestDamaged(name, damage()).to_string(),
        OpenError::RecordedDamaged(name, damage()).to_string(),
        OpenError::Older(number(1, 2)).to_string(),
        OpenError::OwnerTooSmall(2).to_string(),
        OpenError::File(name, io()).to_string(),
        OpenError::Io(io()).to_string(),
        PrepareError::OtherStore.to_string(),
        PrepareError::SameStore.to_string(),
        PrepareError::NoCandidate.to_string(),
        PrepareError::NeedsNew.to_string(),
        PrepareError::SequenceFull.to_string(),
        PrepareError::TooFar.to_string(),
        PrepareError::Remove(name, io()).to_string(),
        PrepareError::Io(io()).to_string(),
        ActivateError::NotChanged(io()).to_string(),
        ActivateError::Unknown(io()).to_string(),
        PrepareError::Remove(Name::Writing, io()).to_string(),
        CommitError::NotChanged(io()).to_string(),
        CommitError::Unknown(io()).to_string(),
        LockError::Busy.to_string(),
        LockError::Io(io()).to_string(),
        Lost.to_string(),
    ];
    let different: std::collections::BTreeSet<_> = texts.iter().collect();
    assert_eq!(different.len(), texts.len());
}

/// The generation that the record named before is removed after the new one is in use, and for good.
#[test]
fn the_generation_from_before_does_not_come_back() {
    use Operation::*;
    let files = files().good(1, 1, "valid").good(1, 3, "prepared").files();
    let opened = Locked::of(files.clone()).open(recorded(1, 3)).unwrap();
    let new = new_generation(Reason::Restored, content(5));
    opened.prepare(new).unwrap().activate().unwrap();
    let log = files.log();
    assert_eq!(log[log.len() - 4..], [Rename, SyncNames, Remove, SyncNames]);
}

/// What was removed could come back after a loss of power, so the record must not be written.
#[test]
fn a_failure_to_remove_for_good_stops_the_start() {
    for store in [
        files().good(1, 1, "valid"),
        files().good(1, 1, "valid").good(1, 2, "prepared"),
    ] {
        let files = store.files();
        let opened = Locked::of(files.clone()).open(recorded(1, 1)).unwrap();
        let at = store.0.len() - 1;
        files.set_plan(Plan::FailsAt(at, libc::EIO));
        assert_matches!(opened.prepare(None), Err(PrepareError::Io(_)));
        assert_eq!(files.log()[at], Operation::SyncNames);
    }
}
