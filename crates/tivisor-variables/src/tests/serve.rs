//! From the first request of a VMM to the last one, with a store in memory whose operations can fail.
//! `tests/process.rs` does this with the real process.

use std::collections::BTreeMap;
use std::rc::Rc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use tivisor_common::variables as messages;
use tivisor_common::variables::{
    Client, Fault, GuestRequest, Hello, Image, Outcome, Phase, Reply, Request, Saved, Server,
    Timeouts,
};

use super::memory::{Memory, Operation, Plan};
use super::requests::{Random, error, get, request, set};
use super::rules::empty;
use super::*;
use crate::log::Log;
use crate::rate::{PERIOD, Rate};
use crate::serve::{End, describe_error, serve_with};
use crate::store::Damage;

use super::variable_peer::{Packet, Raw, pair};

type Files = BTreeMap<String, Vec<u8>>;

/// A process with variables, as a thread.
struct Service(JoinHandle<(End, Files)>);

#[derive(Clone)]
struct Setup {
    files: Files,
    /// Counted from `Activate`.
    plan: Plan,
    is_for_restore: bool,
    is_new: bool,
}

impl Setup {
    /// One generation, which the record names.
    fn new(content: &Content) -> (Self, Generation) {
        Self::at(number(1, 1), content)
    }

    fn at(number: GenerationNumber, content: &Content) -> (Self, Generation) {
        let (generation, data) =
            Stored::to_file(STORE, number, &about(Reason::Guest), content).unwrap();
        let name = Name::Generation(number, Kind::Valid).to_string();
        let setup = Self {
            files: Files::from([(name, data)]),
            plan: Plan::Works,
            is_for_restore: false,
            is_new: false,
        };
        (setup, generation)
    }

    fn start(self) -> (Vmm, Service) {
        let (own, other) = pair();
        let mut server = Server::new(other, self.is_for_restore).unwrap();
        let thread = thread::spawn(move || {
            let memory = Rc::new(Memory::of(self.files));
            let files = memory.clone();
            let open = |recorded: Recorded| {
                let locked = Locked::of(files.clone());
                let opened = match self.is_new {
                    true => locked.open_new(recorded),
                    false => locked.open(recorded),
                };
                // The operations until here depend on the files.
                memory.set_plan(self.plan);
                opened.map_err(|e| e.to_string().into())
            };
            let end = serve_with(&mut server, open, Rate::default(), &mut Log::default());
            memory.set_plan(Plan::Works);
            (end, memory.contents())
        });
        let client = Client::new(own, Timeouts::USUAL).unwrap();
        (Vmm(client), Service(thread))
    }
}

impl Service {
    fn end(self) -> (End, Files) {
        self.0.join().expect("no panic")
    }
}

struct Vmm(Client);

impl Vmm {
    fn ask(&mut self, request: Request) -> Reply {
        self.0.call(request, None).unwrap()
    }

    fn open(&mut self, generation: Option<Generation>) -> messages::Opened {
        let hello = self.ask(Request::Hello(Hello::new(Image::Variables)));
        assert!(matches!(hello, Reply::Hello { .. }));
        let owner = 1;
        match self.ask(Request::Open(messages::Recorded { owner, generation })) {
            Reply::Opened(opened) => *opened,
            other => panic!("{other:?}"),
        }
    }

    fn prepare(&mut self, creates: bool) -> Generation {
        match self.ask(Request::Prepare { creates }) {
            Reply::Prepared { generation, .. } => generation,
            other => panic!("{other:?}"),
        }
    }

    /// Everything until the guest runs, without a new generation.
    fn run(&mut self, generation: &Generation) {
        self.open(Some(generation.clone()));
        let generation = self.prepare(false);
        let activated = self.ask(Request::Activate(generation));
        assert!(matches!(activated, Reply::Activated { .. }));
    }

    /// The result of a request of the guest.
    fn guest(&mut self, request: Vec<u8>) -> u64 {
        let bytes = self.guest_answer(request);
        u64::from_le_bytes(bytes[32..40].try_into().unwrap())
    }

    fn guest_answer(&mut self, request: Vec<u8>) -> Vec<u8> {
        match self.ask(Request::Guest(GuestRequest::new(request).unwrap())) {
            Reply::Guest(answer) => answer,
            other => panic!("{other:?}"),
        }
    }

    fn save(&mut self) -> Saved {
        match self.ask(Request::Save) {
            Reply::Saved(saved) => saved,
            other => panic!("{other:?}"),
        }
    }

    fn finish(&mut self) -> Option<Generation> {
        match self.ask(Request::Finish) {
            Reply::Finished(last) => last,
            other => panic!("{other:?}"),
        }
    }
}

fn stored(files: &Files, generation: &Generation) -> Stored {
    let name = Name::Generation(generation.number, Kind::Valid).to_string();
    Stored::from_bytes(&files[&name]).unwrap()
}

#[test]
fn each_change_is_in_the_store_before_the_answer() {
    let (setup, first) = Setup::new(&empty());
    let (mut vmm, service) = setup.start();
    vmm.run(&first);
    assert_eq!(vmm.guest(set("a", 7, b"1")), 0);
    let one = vmm.save();
    assert_eq!(one.generation.number, number(1, 2));
    // None of these changes what stays.
    assert_eq!(vmm.guest(set("a", 7, b"1")), 0);
    assert_eq!(vmm.guest(set("a", 0x47, b"")), 0);
    assert_eq!(vmm.guest(set("b", 6, b"2")), 0);
    assert_eq!(vmm.guest(set("c", 0x47, b"")), 0);
    assert_eq!(vmm.guest(set("a", 3, b"1")), error(2));
    assert_eq!(vmm.save().generation, one.generation);
    assert_eq!(vmm.guest(set("a", 0x47, b"2")), 0);
    let last = vmm.finish().unwrap();
    assert_eq!(last.number, number(1, 3));
    let (end, files) = service.end();
    assert_eq!(end, End::Finished);
    let stored = stored(&files, &last);
    assert_eq!(stored.about, about(Reason::Guest));
    let [variable] = &stored.content.variables[..] else {
        panic!("{stored:?}");
    };
    assert_eq!((variable.attributes, &variable.value[..]), (7, &b"12"[..]));
}

#[test]
fn a_start_can_create_a_generation_with_the_same_variables() {
    let (setup, first) = Setup::new(&content(5));
    let (mut vmm, service) = setup.start();
    let opened = vmm.open(Some(first.clone()));
    let candidate = opened.candidate.unwrap();
    assert_eq!(candidate.generation, first);
    assert!(candidate.secure_boot && !opened.is_new);
    let new = vmm.prepare(true);
    assert_eq!(new.number, number(1, 2));
    // The VM can be saved and reset while it waits.
    assert_eq!(vmm.save().generation, new);
    assert!(matches!(vmm.ask(Request::Reset), Reply::Reset));
    vmm.ask(Request::Activate(new.clone()));
    assert_eq!(vmm.finish(), Some(new.clone()));
    let (end, files) = service.end();
    assert_eq!(end, End::Finished);
    let stored = stored(&files, &new);
    assert_eq!(
        (stored.about, stored.content),
        (about(Reason::Start), content(5))
    );
}

/// A reset forgets what is volatile, the phase and the policies.
#[test]
fn a_reset_begins_again() {
    let (setup, first) = Setup::new(&empty());
    let (mut vmm, service) = setup.start();
    vmm.run(&first);
    assert_eq!(vmm.guest(set("kept", 7, b"1")), 0);
    assert_eq!(vmm.guest(set("lost", 6, b"1")), 0);
    assert!(matches!(
        vmm.ask(Request::Phase(Phase::Runtime)),
        Reply::Phase
    ));
    assert_eq!(vmm.guest(set("new", 6, b"1")), error(2));
    assert_eq!(vmm.save().phase, Phase::Runtime);
    assert!(matches!(vmm.ask(Request::Reset), Reply::Reset));
    assert_eq!(vmm.save().phase, Phase::Start);
    assert_eq!(vmm.guest(get("kept", 1)), 0);
    assert_eq!(vmm.guest(get("lost", 1)), error(14));
    assert_eq!(vmm.guest(set("new", 6, b"1")), 0);
    vmm.finish();
    assert_eq!(service.end().0, End::Finished);
}

/// Everything goes on after errors that change nothing. The guest gets them.
#[test]
fn failures_to_store_are_errors_of_the_guest() {
    use Operation::{Create, Rename, Sync, Write};
    // `write_file` first removes an old `writing`, and these come after that.
    for (operation, errno, expected) in [
        (Create, libc::ENOSPC, 9),
        (Write, libc::ENOSPC, 9),
        (Sync, libc::EDQUOT, 9),
        (Create, libc::EACCES, 7),
        (Write, libc::EIO, 7),
        (Sync, libc::EIO, 7),
        (Rename, libc::EEXIST, 7),
    ] {
        let (setup, first) = Setup::new(&empty());
        let position = |wanted| {
            let order = operations_of_a_change();
            order.iter().position(|o| *o == wanted).unwrap()
        };
        let setup = Setup {
            plan: Plan::FailsAt(position(operation), errno),
            ..setup
        };
        let (mut vmm, service) = setup.start();
        vmm.run(&first);
        assert_eq!(
            vmm.guest(set("a", 7, b"1")),
            error(expected),
            "{operation:?}"
        );
        assert_eq!(vmm.guest(get("a", 1)), error(14));
        assert_eq!(vmm.save().generation, first);
        // The next one works.
        assert_eq!(vmm.guest(set("a", 7, b"2")), 0);
        assert_eq!(vmm.guest(get("a", 1)), 0);
        let last = vmm.finish().unwrap();
        let (end, files) = service.end();
        assert_eq!(end, End::Finished);
        assert_eq!(stored(&files, &last).content.variables[0].value, b"2");
    }
}

/// What the store does from [`Setup`]'s plan until the first change is done.
fn operations_of_a_change() -> Vec<Operation> {
    let (setup, first) = Setup::new(&empty());
    let memory = Rc::new(Memory::of(setup.files));
    let recorded = Recorded {
        owner: 1,
        generation: Some(first),
    };
    let opened = Locked::of(memory.clone()).open(recorded).unwrap();
    memory.set_plan(Plan::Works);
    let mut active = opened.prepare(None).unwrap().activate().unwrap();
    active.commit(&about(Reason::Guest), &content(1)).unwrap();
    memory.log()
}

/// Nobody may believe in one of the two.
#[test]
fn a_change_with_an_unknown_result_ends_the_connection() {
    let order = operations_of_a_change();
    let last_sync = order
        .iter()
        .rposition(|o| *o == Operation::SyncNames)
        .unwrap();
    let (setup, first) = Setup::new(&empty());
    let setup = Setup {
        plan: Plan::FailsAt(last_sync, libc::EIO),
        ..setup
    };
    let (mut vmm, service) = setup.start();
    vmm.run(&first);
    let request = GuestRequest::new(set("a", 7, b"1")).unwrap();
    let result = vmm.0.call(Request::Guest(request), None);
    assert_eq!(result, Err(Fault::Closed));
    let End::Lost(text) = service.end().0 else {
        panic!("this is no usual end");
    };
    assert!(text.contains("it is not known whether"), "{text}");
}

#[test]
fn the_vmm_learns_whether_activation_has_changed_something() {
    // The new generation gets its final name, and then the names are synced.
    let (setup, first) = Setup::new(&empty());
    let mut found = Vec::new();
    for (at, errno) in (0..12).flat_map(|at| [(at, libc::EIO), (at, libc::EEXIST)]) {
        let setup = Setup {
            plan: Plan::FailsAt(at, errno),
            ..setup.clone()
        };
        let (mut vmm, service) = setup.start();
        vmm.open(Some(first.clone()));
        let prepared = match vmm.ask(Request::Prepare { creates: true }) {
            Reply::Prepared { generation, .. } => generation,
            Reply::Refused(refusal) => {
                assert_eq!(refusal.outcome, Outcome::Unchanged);
                assert!(matches!(service.end().0, End::NotActivated(_)));
                continue;
            }
            other => panic!("{other:?}"),
        };
        match vmm.ask(Request::Activate(prepared)) {
            Reply::Refused(refusal) => {
                assert!(!refusal.note.is_empty());
                match (refusal.outcome, service.end().0) {
                    (Outcome::Unchanged, End::NotActivated(_)) => {}
                    (Outcome::Unknown, End::Lost(_)) => {}
                    (outcome, end) => panic!("{outcome:?} {end:?}"),
                }
                found.push(refusal.outcome);
            }
            Reply::Activated { .. } => {
                vmm.finish();
                assert_eq!(service.end().0, End::Finished);
            }
            other => panic!("{other:?}"),
        }
    }
    assert!(found.contains(&Outcome::Unchanged) && found.contains(&Outcome::Unknown));
}

/// The number of the last possible change. Nothing more can be stored, but everything can be read.
#[test]
fn reading_goes_on_without_numbers_for_changes() {
    let (setup, first) = Setup::at(number(1, u64::MAX - 1), &empty());
    let (mut vmm, service) = setup.start();
    vmm.run(&first);
    assert_eq!(vmm.guest(set("a", 7, b"1")), 0);
    for _ in 0..3 {
        assert_eq!(vmm.guest(set("a", 7, b"2")), error(7));
        assert_eq!(vmm.guest(set("a", 7, b"")), error(7));
    }
    let read = vmm.guest_answer(get("a", 1));
    assert_eq!(read.last(), Some(&b'1'));
    // What is not stored still works.
    assert_eq!(vmm.guest(set("v", 6, b"1")), 0);
    assert_eq!(vmm.save().generation.number, number(1, u64::MAX));
    let last = vmm.finish().unwrap();
    assert_eq!(service.end().0, End::Finished);

    // The next start can still use it, but cannot create another one for this owner.
    let (setup, _) = Setup::at(last.number, &content(1));
    let generation = Stored::to_file(STORE, last.number, &about(Reason::Guest), &content(1));
    let generation = generation.unwrap().0;
    let (mut vmm, service) = setup.start();
    vmm.run(&generation);
    vmm.finish();
    assert_eq!(service.end().0, End::Finished);
}

fn saved(change: impl FnOnce(&mut Vmm)) -> (Setup, Generation, Saved) {
    let (setup, first) = Setup::new(&empty());
    let (mut vmm, service) = setup.start();
    vmm.run(&first);
    change(&mut vmm);
    let saved = vmm.save();
    let last = vmm.finish().unwrap();
    let (_, files) = service.end();
    let setup = Setup {
        files,
        plan: Plan::Works,
        is_for_restore: true,
        is_new: false,
    };
    (setup, last, saved)
}

fn load(vmm: &mut Vmm, saved: &Saved) -> bool {
    match vmm.ask(Request::Load(saved.clone())) {
        Reply::Loaded { is_candidate } => is_candidate,
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_restored_vm_has_its_variables_again() {
    let (setup, last, saved) = saved(|vmm| {
        assert_eq!(vmm.guest(set("kept", 7, b"1")), 0);
        assert_eq!(vmm.guest(set("volatile", 6, b"2")), 0);
        vmm.ask(Request::Phase(Phase::Runtime));
    });
    assert_eq!(saved.generation, last);
    let check = |vmm: &mut Vmm| {
        // The phase is the same, so this is still not possible.
        assert_eq!(vmm.guest(set("new", 6, b"1")), error(2));
        assert_eq!(vmm.guest_answer(get("kept", 1)).last(), Some(&b'1'));
        assert_eq!(vmm.guest_answer(get("volatile", 1)).last(), Some(&b'2'));
        assert_eq!(vmm.guest(set("volatile", 6, b"3")), error(8));
    };

    // The store has the same variables.
    let (mut vmm, service) = setup.clone().start();
    vmm.open(Some(last.clone()));
    assert!(load(&mut vmm, &saved));
    assert_eq!(vmm.prepare(false), last);
    vmm.ask(Request::Activate(last.clone()));
    check(&mut vmm);
    let again = vmm.save();
    assert_eq!(again, saved);
    vmm.finish();
    assert_eq!(service.end().0, End::Finished);

    // The store has changed since then.
    let mut later = setup.clone();
    later.is_for_restore = false;
    let (mut vmm, service) = later.start();
    vmm.run(&last);
    assert_eq!(vmm.guest(set("kept", 7, b"changed")), 0);
    let changed = vmm.finish().unwrap();
    let setup = Setup {
        files: service.end().1,
        ..setup
    };
    let (mut vmm, service) = setup.clone().start();
    vmm.open(Some(changed.clone()));
    assert!(!load(&mut vmm, &saved));
    let new = vmm.prepare(true);
    assert_eq!(new.number, number(1, 4));
    vmm.ask(Request::Activate(new.clone()));
    check(&mut vmm);
    vmm.finish();
    let stored = stored(&service.end().1, &new);
    assert_eq!(stored.about.reason, Reason::Restored);
    assert_eq!(stored.about.source, Some(saved.generation.clone()));

    // Without a new generation, the VM would not have the variables of the store.
    let (mut vmm, service) = setup.clone().start();
    vmm.open(Some(changed.clone()));
    load(&mut vmm, &saved);
    let refused = vmm.ask(Request::Prepare { creates: false });
    assert!(matches!(refused, Reply::Refused(_)), "{refused:?}");
    let (end, files) = service.end();
    assert!(matches!(end, End::NotActivated(_)));
    assert_eq!(files, setup.files);

    // An empty directory.
    let new = Setup {
        files: Files::new(),
        is_new: true,
        ..setup
    };
    let (mut vmm, service) = new.start();
    let opened = vmm.open(Some(changed));
    assert!(opened.is_new && opened.candidate.is_none());
    load(&mut vmm, &saved);
    let first = vmm.prepare(true);
    assert_ne!(first.store, STORE);
    vmm.ask(Request::Activate(first));
    check(&mut vmm);
    vmm.finish();
    assert_eq!(service.end().0, End::Finished);
}

/// A restored VM that is reset while it waits starts its firmware again, and must not be in the phase of
/// the save.
#[test]
fn a_reset_before_the_activation_begins_again() {
    let (setup, last, saved) = saved(|vmm| {
        assert_eq!(vmm.guest(set("kept", 7, b"1")), 0);
        assert_eq!(vmm.guest(set("volatile", 6, b"2")), 0);
        vmm.ask(Request::Phase(Phase::Runtime));
    });
    let (mut vmm, service) = setup.start();
    vmm.open(Some(last.clone()));
    assert!(load(&mut vmm, &saved));
    vmm.prepare(false);
    assert_eq!(vmm.save(), saved);
    assert!(matches!(vmm.ask(Request::Reset), Reply::Reset));
    assert_eq!(vmm.save().phase, Phase::Start);
    vmm.ask(Request::Activate(last));
    assert_eq!(vmm.guest(get("kept", 1)), 0);
    assert_eq!(vmm.guest(get("volatile", 1)), error(14));
    assert_eq!(vmm.guest(set("volatile", 6, b"3")), 0);
    vmm.finish();
    assert_eq!(service.end().0, End::Finished);
}

/// Somebody may have changed the keys in a file that is removed, and has to look at one that keeps its
/// name.
#[test]
fn the_vmm_learns_what_happened_to_other_files() {
    let (mut setup, first) = Setup::at(number(1, 3), &empty());
    let good = |sequence| file(number(1, sequence), 1).1;
    for (name, data) in [
        // An error, because the new name exists.
        ("0000000000000001-0000000000000001.valid", b"bad".to_vec()),
        ("0000000000000001-0000000000000001.broken", b"old".to_vec()),
        // This one gets its new name.
        ("0000000000000001-0000000000000002.valid", b"bad".to_vec()),
        ("0000000000000001-0000000000000004.prepared", good(4)),
        (
            "0000000000000001-0000000000000005.prepared",
            b"bad".to_vec(),
        ),
    ] {
        setup.files.insert(name.into(), data);
    }
    let (mut vmm, service) = setup.start();
    vmm.open(Some(first));
    let reply = vmm.ask(Request::Prepare { creates: false });
    let Reply::Prepared { generation, note } = reply else {
        panic!("{reply:?}");
    };
    assert_eq!(
        note.text(),
        "0000000000000001-0000000000000004.prepared was removed. It was never used. \
         0000000000000001-0000000000000005.prepared was removed. It was never used, and damaged: it has \
         no UEFI variables of TiVisor"
    );
    let reply = vmm.ask(Request::Activate(generation));
    let Reply::Activated { note } = reply else {
        panic!("{reply:?}");
    };
    let text = note.text();
    let start = "0000000000000001-0000000000000001.valid is damaged, and cannot be renamed: ";
    assert!(text.starts_with(start), "{text}");
    assert_eq!(text.matches(".valid").count(), 1, "{text}");
    vmm.finish();
    let (end, files) = service.end();
    assert_eq!(end, End::Finished);
    let names: Vec<_> = files.keys().map(|name| &name[31..]).collect();
    assert_eq!(names, ["01.broken", "01.valid", "02.broken", "03.valid"]);
}

/// The administrator has changed the settings, or somebody the saved data.
#[test]
fn saved_variables_that_do_not_fit_are_refused() {
    let (setup, last, saved) = saved(|_| {});
    let refused = |setup: Setup, generation: &Generation, saved: Saved| {
        let before = setup.files.clone();
        let (mut vmm, service) = setup.start();
        vmm.open(Some(generation.clone()));
        let reply = vmm.ask(Request::Load(saved));
        let Reply::Refused(refusal) = reply else {
            panic!("{reply:?}");
        };
        assert_eq!(refusal.outcome, Outcome::Unchanged);
        let (end, files) = service.end();
        assert!(matches!(end, End::NotActivated(_)));
        assert_eq!(files, before);
        refusal.note.text().to_string()
    };
    let mut other = empty();
    other.settings.secure_boot = false;
    let (changed, generation) = Setup::new(&other);
    let changed = Setup {
        is_for_restore: true,
        ..changed
    };
    let text = refused(changed, &generation, saved.clone());
    assert!(text.contains("settings"), "{text}");
    let mut damaged = saved.clone();
    damaged.state[100] ^= 1;
    let text = refused(setup.clone(), &last, damaged);
    assert!(text.contains("saved UEFI variables"), "{text}");
}

/// Nothing checks the form of keys yet, and nobody could have stored the others.
#[test]
fn stores_with_impossible_variables_are_refused() {
    let variable = |guid, name: &str, attributes, signer| Variable {
        guid,
        name: name.encode_utf16().collect(),
        attributes,
        value: vec![1],
        time: None,
        signer,
    };
    let global = crate::names::GLOBAL;
    let signed = "signed variables";
    let reserved = "can never be stored";
    let form = "UEFI does not allow";
    for (expected, variable) in [
        (signed, variable(global, "PK", 7, None)),
        (signed, variable(global, "KEK", 0x27, None)),
        (signed, variable(SECURITY, "db", 0x27, None)),
        (signed, variable(SECURITY, "dbt", 7, None)),
        (signed, variable([1; 16], "x", 0x27, None)),
        (signed, variable([1; 16], "x", 0x27, Some([1; 32]))),
        (reserved, variable(global, "SetupMode", 7, None)),
        // A list of numbers with two bytes each, and an error record that not everybody can read.
        (form, variable(global, "BootOrder", 7, None)),
        (form, variable([1; 16], "x", 0xb, None)),
        // Nobody can access them. The guest would remove the variable with these attributes.
        (form, variable([1; 16], "x", 1, None)),
        (form, variable([1; 16], "x", 9, None)),
    ] {
        let mut content = empty();
        content.variables.push(variable);
        let (setup, first) = Setup::new(&content);
        let (mut vmm, service) = setup.start();
        vmm.ask(Request::Hello(Hello::new(Image::Variables)));
        let recorded = messages::Recorded {
            owner: 1,
            generation: Some(first),
        };
        let reply = vmm.ask(Request::Open(recorded));
        let Reply::Refused(refusal) = reply else {
            panic!("{reply:?}");
        };
        let text = refusal.note.text();
        assert!(text.contains(expected), "{text}");
        assert!(matches!(service.end().0, End::NotActivated(_)));
    }
}

/// Requests in an order that no VMM has. After the start, no way leads back to other keys.
#[test]
fn nothing_that_comes_too_late_or_too_early_is_accepted() {
    let (setup, last, saved) = saved(|_| {});
    let content_of = |kind: &str| -> (u16, Vec<u8>) {
        let generation = {
            let mut out = Vec::new();
            tivisor_common::codec::Item::<tivisor_common::codec::Error>::write(&last, &mut out)
                .unwrap();
            out
        };
        match kind {
            "Load" => {
                let mut out = Vec::new();
                tivisor_common::codec::Item::<tivisor_common::codec::Error>::write(
                    &saved, &mut out,
                )
                .unwrap();
                (3, out)
            }
            "Prepare" => (4, vec![0]),
            "Activate" => (5, generation),
            "Request" => (6, get("a", 1)),
            "Phase" => (7, vec![1]),
            "Reset" => (8, vec![]),
            "Save" => (9, vec![]),
            "Finish" => (10, vec![]),
            _ => unreachable!(),
        }
    };
    let all = [
        "Load", "Prepare", "Activate", "Request", "Phase", "Reset", "Save", "Finish",
    ];
    // What is possible after these, each time from the beginning.
    let paths: [(&[&str], &[&str]); 5] = [
        (&[], &["Load", "Prepare", "Finish"]),
        (&["Load"], &["Prepare", "Finish"]),
        (&["Prepare"], &["Activate", "Reset", "Save", "Finish"]),
        (
            &["Prepare", "Activate"],
            &["Request", "Phase", "Reset", "Save", "Finish"],
        ),
        (&["Prepare", "Activate", "Finish"], &[]),
    ];
    for (path, possible) in paths {
        for next in all {
            let (own, other) = pair();
            let mut server = Server::new(other, true).unwrap();
            let files = setup.files.clone();
            let thread = thread::spawn(move || {
                let open = |recorded: Recorded| {
                    let locked = Locked::of(Rc::new(Memory::of(files)));
                    locked.open(recorded).map_err(|e| e.to_string().into())
                };
                serve_with(&mut server, open, Rate::default(), &mut Log::default())
            });
            let raw = Raw::new(own);
            let hello = [
                &b"TVVARS\r\n\x01\0\x01\0"[..],
                &(messages::PROGRAM.len() as u32).to_le_bytes(),
                messages::PROGRAM.as_bytes(),
                &[1],
            ];
            let mut open = 1_u64.to_le_bytes().to_vec();
            open.push(1);
            open.extend(content_of("Activate").1);
            let mut number = 0;
            let mut send = |kind: u16, content: &[u8]| {
                number += 1;
                let _ = raw.send_message(kind, number, content);
                loop {
                    match raw.receive_message() {
                        Some((0xc001, _)) => {}
                        other => return other.map(|(kind, _)| kind),
                    }
                }
            };
            assert_eq!(send(1, &hello.concat()), Some(0x8001));
            assert_eq!(send(2, &open), Some(0x8002));
            for step in path {
                let (kind, content) = content_of(step);
                assert_eq!(send(kind, &content), Some(0x8000 | kind), "{step}");
            }
            let (kind, content) = content_of(next);
            let expected = possible.contains(&next).then_some(0x8000 | kind);
            assert_eq!(send(kind, &content), expected, "{next} after {path:?}");
            drop(raw);
            thread.join().expect("no panic");
        }
    }
}

/// Bytes of a VMM that somebody has taken over.
#[test]
fn a_hostile_vmm_only_ends_the_connection() {
    let mut random = Random(60);
    let (setup, last, saved) = saved(|_| {});
    for _ in 0..3_000 {
        let (own, other) = pair();
        let mut server = Server::new(other, random.below(2) == 0).unwrap();
        let files = setup.files.clone();
        let thread = thread::spawn(move || {
            let open = |recorded: Recorded| {
                let locked = Locked::of(Rc::new(Memory::of(files)));
                locked.open(recorded).map_err(|e| e.to_string().into())
            };
            serve_with(&mut server, open, Rate::default(), &mut Log::default())
        });
        let correct = random.below(5);
        let raw = Raw::new(own.try_clone().unwrap());
        let mut vmm = Vmm(Client::new(own, Timeouts::USUAL).unwrap());
        let mut number = 0;
        let steps = [
            Request::Hello(Hello::new(Image::Variables)),
            Request::Open(messages::Recorded {
                owner: 1,
                generation: Some(last.clone()),
            }),
            Request::Prepare { creates: false },
            Request::Activate(last.clone()),
        ];
        for step in steps.into_iter().take(correct) {
            vmm.ask(step);
            number += 1;
        }
        let kind = random.one(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 0, 0x8001]);
        let mut content = match random.below(3) {
            0 => saved.state.clone(),
            1 => request(3, &[0; 60]),
            _ => (0..random.below(300))
                .map(|_| random.next() as u8)
                .collect(),
        };
        content.truncate(random.below(4000));
        let mut packet = Packet::split(kind, number + 1, &content).remove(0);
        match random.below(6) {
            0 => packet.total = random.next() as u32,
            1 => packet.len = random.next() as u32,
            2 => packet.number = random.next(),
            _ => {}
        }
        let _ = raw.send(&packet.to_bytes());
        drop((raw, vmm));
        let end = thread.join().expect("no panic");
        let is_possible = match correct {
            4 => matches!(end, End::Lost(_) | End::Finished),
            _ => !matches!(end, End::Lost(_)),
        };
        assert!(is_possible, "{end:?}");
    }
}

/// No change waits longer than one period, however many there are, and none fails.
#[test]
fn many_changes_wait_but_never_for_long() {
    let mut rate = Rate::default();
    let mut now = Instant::now();
    let start = now;
    let mut waits = Vec::new();
    for _ in 0..200 {
        let wait = rate.add(now);
        waits.push(wait);
        now += wait;
    }
    assert!(waits[..64].iter().all(Duration::is_zero));
    assert!(waits[64..].iter().all(|wait| *wait == PERIOD));
    // Four in each second after the first ones.
    assert_eq!(now - start, 136 * Duration::from_millis(250));
    // After some time without changes, many are possible again.
    assert_eq!(rate.add(now + Duration::from_secs(1)), Duration::ZERO);
    now += Duration::from_secs(3600);
    assert!((0..64).all(|_| rate.add(now).is_zero()));
    assert_eq!(rate.add(now), PERIOD);

    // Each answer comes in time, and the VMM learns that it had to wait.
    let (setup, first) = Setup::new(&empty());
    let (mut vmm, service) = setup.start();
    vmm.run(&first);
    // Longest wait that a stop of the VM could have to add to its own work.
    let limit = Duration::from_secs(5);
    let (first_change, mut delayed, mut changes) = (Instant::now(), 0, 0);
    // On a slow host, more than the first 64 are possible without a wait.
    while delayed < 6 {
        let i: u32 = changes;
        changes += 1;
        assert!(changes < 10_000);
        let request = GuestRequest::new(set("a", 7, &i.to_le_bytes())).unwrap();
        let start = Instant::now();
        vmm.0
            .start(Request::Guest(request), Some(start + limit))
            .unwrap();
        loop {
            wait(&vmm.0);
            match vmm.0.proceed().unwrap() {
                messages::Progress::Waiting => {}
                messages::Progress::Saving { was_delayed } => {
                    assert!(!was_delayed || i >= 64, "{i}");
                    delayed += u32::from(was_delayed);
                    // 4.1 counts this wait as a part of the check.
                    assert!(start.elapsed() < limit);
                }
                messages::Progress::Reply(_) => break,
            }
        }
    }
    assert!(first_change.elapsed() >= (changes - 64) * PERIOD);
    let start = Instant::now();
    vmm.finish();
    assert!(start.elapsed() < limit);
    assert_eq!(service.end().0, End::Finished);
}

/// What the user can lose depends on this: a file that cannot be read now can be good the next time, but
/// going back removes it.
#[test]
fn the_advice_about_damaged_variables_is_right() {
    let name = Name::Generation(number(1, 2), Kind::Valid);
    let unreadable = || Damage::Unreadable("Input/output error".into());
    let wrong = || Damage::Number(number(1, 3));
    const NEWEST: &str = "the newest UEFI variables (FILE) are damaged: DAMAGE. Older ones are not used \
        by themselves, because changes of the keys would get lost. ";
    const RECORDED: &str = "the UEFI variables for the next start (FILE) are damaged: DAMAGE. If you go \
        back to the ones before, changes of the keys may get lost. ";
    const KEEP: &str = "Keep the store as it is";
    for (error, about, advice) in [
        (
            OpenError::NewestDamaged(name, unreadable()),
            NEWEST,
            "Check the disk first: if it can be read again, nothing is lost",
        ),
        (
            OpenError::RecordedDamaged(name, unreadable()),
            RECORDED,
            "Check the disk first, and start again: if it can be read then, nothing is lost. If you go \
             back, it is removed, even if it is good",
        ),
        (OpenError::NewestDamaged(name, wrong()), NEWEST, KEEP),
        (OpenError::RecordedDamaged(name, wrong()), RECORDED, KEEP),
    ] {
        let damage = match advice {
            KEEP => "it belongs to the number 0000000000000001-0000000000000003",
            _ => "it cannot be read: Input/output error",
        };
        let file = "0000000000000001-0000000000000002.valid";
        let expected = about.replace("FILE", file).replace("DAMAGE", damage) + advice;
        let why = describe_error(&error);
        assert_eq!(why.note, expected);
        assert_eq!(why.log, expected);
    }
}

fn wait(client: &Client) {
    let mut entry = libc::pollfd {
        fd: client.descriptor().unwrap(),
        events: client.events(),
        revents: 0,
    };
    // SAFETY: there is one entry, which is valid for the call.
    unsafe { libc::poll(&raw mut entry, 1, 100) };
}
