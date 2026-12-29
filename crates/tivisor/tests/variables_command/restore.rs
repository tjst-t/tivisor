//! `tivisor save` and `tivisor restore` of a VM that keeps its UEFI variables.

use super::*;

/// How the messages of a restore end that has changed nothing.
const NOTHING_CHANGED: &str = "this attempt has not run the guest, and has changed nothing in the saved \
                               data and on the disks";
const DO_NOT_REPEAT: &str = "do not restore the same saved data again";

/// A VM that was saved while its guest printed dots.
struct Saved {
    vm: Vm,
    id: String,
}

impl Saved {
    fn new() -> Self {
        let vm = Vm::new();
        let mut process = vm.start(vm.command("continues"), script("", Fault::None).0);
        process.wait_for_output("+");
        process.send(b"p");
        wait_until("the guest prints dots", || {
            process.output.text().contains('.')
        });
        vm.save(&process, true);
        let (code, _, errors, requests) = process.wait();
        assert_eq!(code, 0, "{errors}");
        let requests: Vec<_> = requests.iter().map(name).collect();
        assert_eq!(requests, ["Open", "Prepare", "Activate", "Save", "Finish"]);
        let contents = vm.record().contents().clone();
        assert_eq!(contents.usage, Usage::Stopped);
        assert_eq!(contents.generations.variables, Some(generation(1)));
        let id = contents.saved_state.expect("the record has the saved data");
        let id = id.to_string();
        Self { vm, id }
    }

    /// Without the connection.
    fn command(&self, claim: &str) -> Command {
        let mut command = tivisor(&[&"restore", &self.vm.path("saved")]);
        command.arg("--disk").arg(self.vm.path("disk"));
        command.arg("--ownership").arg(self.vm.path("record"));
        command.args(["--ownership-claim", claim]);
        command.arg("--api").arg(self.vm.path("api"));
        command
    }

    /// What the user learns if only the variables have begun.
    fn is_not_lost(&self) -> String {
        format!(
            "this attempt has not run the guest, and no device has changed the disks. So it has not made \
             the saved data with the ID {} unusable, but the ownership record does not accept them with \
             --ownership-claim continues any more. The disks still fit to the saved data that this \
             tivisor restore was given",
            self.id
        )
    }
}

impl Vm {
    fn save(&self, process: &Process, ends: bool) {
        let mut save = tivisor(&[&"save", &"--api", &process.socket, &self.path("saved")]);
        if ends {
            save.arg("--terminate");
        }
        let (code, _, errors) = run_to_end(&mut save);
        assert_eq!(code, 0, "{errors}");
    }
}

/// The tables in 7.2 and 7.3. The generation 2 is the one that `rolled-back` creates.
const CONTINUES: &[Case] = &[
    // The record decides before the other process gets the saved variables, and before the RAM is read.
    case(("Open", Refuses), (AtRequest, Nobody), 1, Same),
    case(("Open", Ends), (AtRequest, Nobody), 1, Same),
    case(("Load", Refuses), (AtRequest, Nobody), 1, Same),
    case(("Load", Ends), (AtRequest, Nobody), 1, Same),
    case(("Load", Waits), (AtRequest, TERM), 143, Same),
    case(("Load", Waits), (AtRequest, INT), 130, Same),
    case(("Load", Waits), (AtRequest, Terminate), 0, Same),
    // The VM has to continue.
    case(("Prepare", Refuses), (AtRequest, Nobody), 1, Same),
    case(("Prepare", Ends), (AtRequest, Nobody), 1, Same),
    case(("Prepare", Waits), (AtRequest, TERM), 143, Same),
    case(("Prepare", Waits), (AtRequest, INT), 130, Same),
    case(("Prepare", Waits), (AtRequest, Terminate), 0, Same),
    case(("Prepare", EndsLater), (AtRequest, TERM), 143, Same),
    case(("Prepare", EndsLater), (AtRequest, Terminate), 0, Same),
    // It waits, and `Prepare` comes only after the resume.
    case(USUAL, (Paused, TERM), 143, Same),
    case(USUAL, (Paused, INT), 130, Same),
    case(USUAL, (Paused, Terminate), 0, Same),
    case(("Load", Fault::None), (Paused, Nobody), 1, Same),
    // From here on, the record does not accept the saved data any more.
    case(("Activate", Refuses), (AtRequest, Nobody), 3, InUse),
    case(("Activate", Ends), (AtRequest, Nobody), 3, InUse),
    case(("Activate", Waits), (AtRequest, Nobody), 3, InUse),
    case(("Activate", Refuses), (Resumed, Nobody), 3, InUse),
    case(("Activate", Ends), (Resumed, Nobody), 3, InUse),
    case(("Activate", Waits), (AtRequest, TERM), 143, Stopped(1)),
    case(("Activate", Waits), (AtRequest, INT), 130, Stopped(1)),
    case(("Activate", Waits), (AtRequest, Terminate), 0, Stopped(1)),
    case(("Activate", Waits), (Resumed, TERM), 143, Stopped(1)),
    case(("Activate", Waits), (Resumed, Terminate), 0, Stopped(1)),
    // The guest runs.
    case(USUAL, (Runs, PowerOff), 0, Stopped(1)),
    case(USUAL, (Runs, Terminate), 0, Stopped(1)),
    case(("Reset", Refuses), (Runs, Nobody), 3, InUse),
    case(("Reset", Ends), (Runs, Nobody), 3, InUse),
    case(last(Told::Later), (Runs, PowerOff), 0, Stopped(7)),
    case(last(Told::Earlier), (Runs, PowerOff), 0, InUse),
    case(("Finish", Ends), (Runs, PowerOff), 0, InUse),
];
const ROLLED_BACK: &[Case] = &[
    case(("Load", Refuses), (AtRequest, Nobody), 1, Same),
    case(("Prepare", Refuses), (AtRequest, Nobody), 1, Same),
    case(("Prepare", Waits), (AtRequest, TERM), 143, Same),
    case(USUAL, (Paused, Terminate), 0, Same),
    case(("Activate", Refuses), (AtRequest, Nobody), 3, InUse),
    case(("Activate", Waits), (AtRequest, TERM), 143, Stopped(2)),
    case(("Activate", Waits), (AtRequest, Terminate), 0, Stopped(2)),
    case(USUAL, (Runs, PowerOff), 0, Stopped(2)),
    case(USUAL, (Runs, Terminate), 0, Stopped(2)),
];

#[test]
fn every_end_of_a_restored_vm_is_as_in_the_table() {
    let continues = CONTINUES.iter().map(|case| ("continues", case));
    let rolled_back = ROLLED_BACK.iter().map(|case| ("rolled-back", case));
    in_parallel(continues.chain(rolled_back), |(claim, case)| {
        check(claim, case);
    });
}

fn check(claim: &str, case: &Case) {
    let saved = Saved::new();
    let vm = &saved.vm;
    let before = vm.record();
    let (script, go_on, moments) = script(case.at, case.fault);
    let mut command = saved.command(claim);
    if matches!(case.when, Paused | Resumed) {
        command.arg("--paused");
    }
    let (own, other) = pair();
    let leaves = Leaves(Arc::new(Mutex::new(Some(own.try_clone().unwrap()))));
    command.arg(format!("--variables-with=fd={CONNECTION}"));
    pass(&mut command, &other, CONNECTION);
    let service = Service::start(own, true, script);
    let mut process = Process::start(&mut command, vm.path("api"));
    drop(other);
    process.service = Some(service);

    let resumed = reach(case, &mut process, &moments, |process| {
        wait_until("the restored guest runs", || {
            let ended = process.child.try_wait().unwrap();
            assert!(ended.is_none(), "{ended:?}: {}", process.errors.text());
            process.output.text().contains('.')
        });
    });
    if case.end == Nobody && case.when == Paused {
        leaves.now();
    } else {
        end(case, &mut process, &go_on);
    }
    process.wait_for_end();
    drop(go_on);
    let (code, output, errors, requests) = process.wait();
    if let Some(resumed) = resumed {
        assert_eq!(resumed.join().unwrap(), Some(1), "{errors}");
    }
    let requests: Vec<_> = requests.iter().map(name).collect();
    let all = format!("{claim}, {case:?}: {code}, {output:?}, {requests:?}\n{errors}");
    println!("{all}");
    assert_eq!(code, case.code, "{all}");
    if case.fault == Refuses && matches!(case.at, "Open" | "Load" | "Prepare") {
        assert_eq!(errors.matches(REASON).count(), 1, "{all}");
    }

    let has_run = case.when == Runs;
    assert_eq!(output.contains('.'), has_run, "{all}");
    let was_asked = has_run || case.at == "Activate";
    // The order. Nothing of the store changes before `Prepare`, and the VM does not need it before it has
    // to continue.
    let order = ["Open", "Load", "Prepare", "Activate"];
    let expected = match case.at {
        "Open" => 1,
        "Load" => 2,
        "Prepare" => 3,
        "Activate" => 4,
        _ if case.when == Paused => 2,
        _ => 4,
    };
    let rest = requests.strip_prefix(&order[..expected]);
    let rest = rest.unwrap_or_else(|| panic!("{all}"));
    let is_known = |name: &&str| ["Reset", "Finish"].contains(name);
    assert!(rest.iter().all(is_known), "{all}");
    let is_reset = rest.contains(&"Reset");
    assert_eq!(is_reset, case.at == "Reset", "{all}");

    // What the user may do with the saved data.
    let is_error = case.end == Nobody;
    let count = |text: &str| errors.matches(text).count();
    assert_eq!(
        count(NOTHING_CHANGED),
        usize::from(is_error && !was_asked),
        "{all}"
    );
    let has_only_asked = was_asked && !has_run;
    assert_eq!(
        count(&saved.is_not_lost()),
        usize::from(has_only_asked),
        "{all}"
    );
    assert_eq!(
        count(DO_NOT_REPEAT),
        usize::from(is_error && has_run),
        "{all}"
    );
    assert_eq!(count("can still name the UEFI variables"), 0, "{all}");

    let record = vm.record();
    let contents = record.contents();
    let new = Some(generation(if claim == "continues" { 1 } else { 2 }));
    match case.after {
        Same => {
            assert_eq!(contents, before.contents(), "{all}");
            assert_eq!(count("the record can now say"), 0, "{all}");
        }
        InUse => {
            assert_eq!(contents.usage, Usage::InUse, "{all}");
            assert_eq!(contents.generations.variables, new, "{all}");
            assert_eq!(contents.saved_state, None, "{all}");
            assert_eq!(count("the record can now say"), 1, "{all}");
        }
        Stopped(sequence) => {
            assert_eq!(contents.usage, Usage::Stopped, "{all}");
            assert_eq!(contents.generations.variables, Some(generation(sequence)));
            assert_eq!(contents.saved_state, None, "{all}");
            assert_eq!(count("the record can now say"), 0, "{all}");
        }
    }
    let store = FileStore::open(&vm.path("record")).unwrap();
    drop(store.lock().unwrap());

    // The messages are right about the saved data.
    let (again, refused) = match (case.after, has_run) {
        (Same, _) => ("continues", None),
        (_, false) => ("rolled-back", Some("continues")),
        (_, true) => return,
    };
    if let Some(refused) = refused {
        let (code, _, errors, _) = saved.start(refused).wait();
        assert_eq!(code, 1, "{errors}");
        assert_eq!(vm.record(), record);
    }
    let mut process = saved.start(again);
    wait_until("the guest runs after another attempt", || {
        let ended = process.child.try_wait().unwrap();
        assert!(ended.is_none(), "{ended:?}: {}", process.errors.text());
        process.output.text().contains('.')
    });
}

impl Saved {
    /// The other process does everything right, and has the generation of the record.
    fn start(&self, claim: &str) -> Process {
        let variables = self.vm.record().contents().generations.variables.clone();
        let mut usual = Usual {
            generation: variables.unwrap(),
            ..Usual::default()
        };
        let script = move |request: &Request, _: u64| vec![Step::Reply(usual.answer(request))];
        self.start_with(claim, Box::new(script), &[])
    }

    fn start_with(&self, claim: &str, script: Script, arguments: &[&str]) -> Process {
        let (own, other) = pair();
        let mut command = self.command(claim);
        command.args(arguments);
        command.arg(format!("--variables-with=fd={CONNECTION}"));
        pass(&mut command, &other, CONNECTION);
        let service = Service::start(own, true, script);
        let mut process = Process::start(&mut command, self.vm.path("api"));
        process.service = Some(service);
        process
    }
}

/// The saved variables, the generation and the phase come back as they were, and a reset after the restore
/// keeps the connection.
#[test]
fn a_restored_vm_has_the_variables_of_the_save() {
    let saved = Saved::new();
    let mut process = saved.start("continues");
    process.send(b"r");
    wait_until("the guest begins again", || {
        process.output.text().contains('+')
    });
    process.send(b"\x04");
    let (code, _, errors, requests) = process.wait();
    assert_eq!(code, 0, "{errors}");
    let Request::Load(loaded) = &requests[1] else {
        panic!("{requests:?}");
    };
    assert_eq!(loaded.generation, generation(1));
    assert_eq!(loaded.state, b"the variables");
    assert!(matches!(requests[2], Request::Prepare { creates: false }));
    let requests: Vec<_> = requests.iter().map(name).collect();
    assert_eq!(
        requests,
        ["Open", "Load", "Prepare", "Activate", "Reset", "Finish"]
    );
    for warning in ["of the save", "another store", "newer UEFI variables"] {
        assert!(!errors.contains(warning), "{errors}");
    }
}

/// `Load` must not get anything that the record has not accepted. The rules themselves have their own
/// tests.
#[test]
fn a_restore_that_the_record_refuses_changes_nothing() {
    let refused = |claim, change: &dyn Fn(&mut Contents), script, expected: &str| {
        let saved = Saved::new();
        saved.vm.change_record(change);
        let before = saved.vm.record();
        let (code, _, errors, requests) = saved.start_with(claim, script, &[]).wait();
        assert_eq!(code, 1, "{errors}");
        assert_eq!(saved.vm.record(), before);
        let requests: Vec<_> = requests.iter().map(name).collect();
        assert_eq!(requests, ["Open"], "{errors}");
        assert!(errors.contains(expected), "{errors}");
        assert!(errors.contains("connection: --variables-with fd="));
        let own = format!("saved data {}: variables {}", saved.id, generation(1));
        assert!(errors.contains(&own), "{errors}");
        assert!(errors.contains(NOTHING_CHANGED), "{errors}");
    };
    // Somebody has changed the keys after the save.
    refused(
        "continues",
        &|contents| contents.generations.variables = Some(generation(2)),
        opens(|opened| opened.candidate.as_mut().unwrap().generation = generation(2)),
        "docs/uefi-variables.md has the steps",
    );
    // A restore must not write into the store of another VM.
    let other = || {
        let mut other = generation(1);
        other.store = tivisor::ownership::StoreId::from_bytes([1; 16]);
        other
    };
    refused(
        "rolled-back",
        &|_| {},
        opens(move |opened| {
            opened.store = Some(other().store);
            opened.candidate.as_mut().unwrap().generation = other();
        }),
        "warning: this can be the store of another VM",
    );
}

/// What the user has to know although the VM continues.
#[test]
fn a_restore_with_other_variables_has_warnings() {
    const LOSES: &str = "warning: the VM gets the UEFI variables of the save. The keys, the revocation \
                         list (dbx) or other variables were changed after it, or can have been, and these \
                         changes are lost. Make them again, and install the updates of the dbx again\n";
    const OTHER: &str = "warning: the saved UEFI variables are from another store than those of the \
                         ownership record. That is only right if somebody has given this VM a new store \
                         after the save. Otherwise these are the saved data of another VM: end this one at \
                         once. Its store and its disks can have changed already, so follow \
                         docs/uefi-variables.md before you start it again\n";
    let newer = format!(
        "warning: the store has newer UEFI variables, {}, than the ownership record, {}, although that \
         says that the VM was stopped. So the record can be an older copy. Make sure that the VM does not \
         run on another host\n",
        generation(3),
        generation(2)
    );
    let newer = &*newer;
    let all = [LOSES, OTHER, newer];
    let starts = |change: &dyn Fn(&mut Contents), script: Script, expected: &[&str]| {
        let saved = Saved::new();
        saved.vm.change_record(change);
        let process = saved.start_with("rolled-back", script, &["--paused"]);
        process.wait_for_message("the VM waits for tivisor resume");
        process.signal(libc::SIGTERM);
        let (code, _, errors, _) = process.wait();
        assert_eq!(code, 143, "{errors}");
        for warning in all {
            let count = usize::from(expected.contains(&warning));
            assert_eq!(errors.matches(warning).count(), count, "{errors}");
        }
        // They are not used at all, so this does not matter.
        assert!(!errors.contains("are not the last ones that"), "{errors}");
    };
    starts(&|_| {}, opens(|_| {}), &[]);
    let candidate = |sequence| {
        opens(move |opened| opened.candidate.as_mut().unwrap().generation = generation(sequence))
    };
    let has = |sequence: u64| {
        move |contents: &mut Contents| {
            contents.generations.variables = Some(generation(sequence));
        }
    };
    starts(&has(2), candidate(2), &[LOSES]);
    starts(&has(2), candidate(3), &[LOSES, newer]);
    let in_use = |contents: &mut Contents| {
        has(2)(contents);
        contents.usage = Usage::InUse;
        contents.saved_state = None;
    };
    starts(&in_use, candidate(3), &[LOSES]);
    // Somebody has created the store again.
    let other = || {
        let mut other = generation(1);
        other.store = tivisor::ownership::StoreId::from_bytes([1; 16]);
        other
    };
    starts(
        &|contents| contents.generations.variables = Some(other()),
        opens(move |opened| {
            opened.store = Some(other().store);
            opened.candidate.as_mut().unwrap().generation = other();
        }),
        &[LOSES, OTHER],
    );
}

/// A restore that was killed after it has written the record. The next start uses its variables, which can
/// have an old revocation list.
#[test]
fn the_variables_of_an_unfinished_restore_are_a_warning() {
    let warning = |newest: Option<Generation>| {
        let before = match newest {
            Some(newest) => format!("The last ones before them are {newest}"),
            None => "The store has no others".into(),
        };
        format!(
            "warning: a tivisor restore has made the UEFI variables {} from saved data, but the VM has \
             never run with them, and the ownership record could not be set back. This start uses them, \
             with the keys and the revocation list (dbx) of the save. {before}. If the disks are not from \
             the moment of that save, end the VM: \"After a restore that has not run the VM\" in \
             docs/uefi-variables.md tells how to go back to the variables from before. That is not possible \
             any more after the VM has run\n",
            generation(2)
        )
    };
    let prepared = |newest: Option<Generation>, reason, is_prepared| {
        let mut usual = Usual {
            generation: generation(2),
            ..Usual::default()
        };
        let script = move |request: &Request, _: u64| {
            let mut answer = usual.answer(request);
            if let Reply::Opened(opened) = &mut answer {
                opened.newest = newest.clone();
                let candidate = opened.candidate.as_mut().unwrap();
                candidate.reason = reason;
                candidate.is_prepared = is_prepared;
            }
            vec![Step::Reply(answer)]
        };
        Box::new(script) as Script
    };
    let restored = tivisor_common::generation::Reason::Restored;
    let offline = tivisor_common::generation::Reason::Changed;
    for (newest, reason, is_prepared, is_told) in [
        (Some(generation(1)), restored, true, true),
        (None, restored, true, true),
        (Some(generation(2)), restored, false, false),
        (Some(generation(1)), offline, true, false),
    ] {
        let vm = Vm::new();
        vm.change_record(|contents| {
            contents.usage = Usage::InUse;
            contents.generations.variables = Some(generation(2));
        });
        let script = prepared(newest.clone(), reason, is_prepared);
        let mut process = vm.start(vm.command("continues"), script);
        process.wait_for_output("+");
        process.send(b"\x04");
        let (code, _, errors, _) = process.wait();
        assert_eq!(code, 0, "{errors}");
        let count = errors.matches(&warning(newest)).count();
        assert_eq!(count, usize::from(is_told), "{errors}");
        assert_eq!(errors.contains("tivisor restore has made"), is_told);
    }
    // A restore does not use them.
    let saved = Saved::new();
    saved
        .vm
        .change_record(|contents| contents.generations.variables = Some(generation(2)));
    let script = prepared(Some(generation(1)), restored, true);
    let process = saved.start_with("rolled-back", script, &["--paused"]);
    process.wait_for_message("the VM waits for tivisor resume");
    process.signal(libc::SIGTERM);
    let (_, _, errors, _) = process.wait();
    assert!(!errors.contains("tivisor restore has made"), "{errors}");
}

/// The record names the variables of the save, although nothing has run. That must not happen without
/// notice.
#[test]
fn a_restore_that_cannot_take_the_record_back_has_a_warning() {
    let saved = Saved::new();
    // While the VM waits, too much time passes. Its clocks are refused after the record was written.
    const LIMIT: Duration = Duration::from_secs(10);
    let time = [
        "--paused",
        "--time=real",
        &format!("--max-stopped-seconds={}", LIMIT.as_secs()),
    ];
    let process = saved.start_with("rolled-back", script("", Fault::None).0, &time);
    process.wait_for_message("the VM waits for tivisor resume");
    thread::sleep(LIMIT + Duration::from_secs(1));
    // Then the record cannot be changed any more.
    let record = saved.vm.path("record");
    let blocks = thread::spawn(move || {
        let store = FileStore::open(&record).unwrap();
        let start = Instant::now();
        while store.read().unwrap().unwrap().contents().usage != Usage::InUse {
            assert!(start.elapsed() < TIMEOUT, "the record is not in use");
        }
        fs::create_dir(record.join("record.new"))
    });
    assert_eq!(process.ask("resume").0, 1);
    let (code, _, errors, requests) = process.wait();
    assert_eq!(code, 1, "{errors}");
    let requests: Vec<_> = requests.iter().map(name).collect();
    assert_eq!(requests, ["Open", "Load", "Prepare", "Finish"], "{errors}");
    if blocks.join().unwrap().is_err() || saved.vm.record().contents().usage == Usage::Stopped {
        // The process was faster than this test.
        println!("no verdict");
        return;
    }
    let warning = format!(
        "warning: the ownership record can still name the UEFI variables {}, which this tivisor restore \
         has made from the saved data, although the VM has not run with them. The next start then uses \
         them, with the keys and the revocation list (dbx) of the save. The variables from before are {}.",
        generation(2),
        generation(1)
    );
    assert_eq!(errors.matches(&warning).count(), 1, "{errors}");
}

/// Both sides have to agree about whether the VM keeps its variables.
#[test]
fn the_saved_vm_and_the_arguments_have_to_fit() {
    let saved = Saved::new();
    let before = saved.vm.record();
    let (code, _, errors) = run_to_end(&mut saved.command("continues"));
    assert_eq!(code, 1, "{errors}");
    assert!(
        errors.contains(
            "the saved VM keeps its UEFI variables, but the arguments have no --variables-with"
        ),
        "{errors}"
    );
    assert!(errors.contains("--for-restore"), "{errors}");
    let mut command = tivisor(&[&"restore", &saved.vm.path("saved")]);
    command.arg("--disk").arg(saved.vm.path("disk"));
    let (code, _, errors) = run_to_end(command.arg("--variables-with=fd=950"));
    assert_eq!(code, 2, "{errors}");
    assert!(errors.contains("needs --ownership"), "{errors}");
    assert_eq!(saved.vm.record(), before);

    // A VM that keeps none.
    let vm = Vm::new();
    let image = image();
    fs::write(vm.path("image.info"), information("plain", &image)).unwrap();
    vm.change_record(|contents| contents.generations.variables = None);
    let mut process = Process::start(&mut vm.command("continues"), vm.path("api"));
    process.wait_for_output("+");
    vm.save(&process, true);
    assert_eq!(process.wait().0, 0);
    let id = vm.record().contents().saved_state.unwrap().to_string();
    let saved = Saved { vm, id };
    let (code, _, errors, requests) = saved.start_without_record_variables().wait();
    assert_eq!(code, 1, "{errors}");
    assert!(
        errors.contains(
            "the saved VM does not keep its UEFI variables, but the arguments have --variables-with"
        ),
        "{errors}"
    );
    assert_eq!(requests, []);
}

impl Saved {
    fn start_without_record_variables(&self) -> Process {
        let (script, _, _) = script("", Fault::None);
        self.start_with("continues", script, &[])
    }
}

/// After a save, the VM does not continue. If its variables fail then, the saved data still have its last
/// state, although the exit code is that of a failure and the record does not have them any more.
#[test]
fn a_failure_after_a_save_does_not_lose_the_saved_data() {
    for (continues, has_told) in [(false, true), (true, false)] {
        let vm = Vm::new();
        let mut command = vm.command("continues");
        let (own, other) = pair();
        let leaves = Leaves(Arc::new(Mutex::new(Some(own.try_clone().unwrap()))));
        command.arg(format!("--variables-with=fd={CONNECTION}"));
        pass(&mut command, &other, CONNECTION);
        let service = Service::start(own, false, script("", Fault::None).0);
        let mut process = Process::start(&mut command, vm.path("api"));
        drop(other);
        process.service = Some(service);
        process.wait_for_output("+");
        process.send(b"p");
        wait_until("the guest prints dots", || {
            process.output.text().contains('.')
        });
        vm.save(&process, false);
        if continues {
            assert_eq!(process.ask("resume").0, 0);
        }
        leaves.now();
        let (code, _, errors, _) = process.wait();
        assert_eq!(code, 3, "{errors}");
        let mut show = tivisor(&[&"saved", &"show", &vm.path("saved")]);
        let (_, shown, _) = run_to_end(&mut show);
        // This has the same generation as the record.
        let variables = format!("Variables:      {}\n", generation(1));
        assert!(shown.contains(&variables), "{shown}");
        let id = shown
            .lines()
            .find_map(|line| line.strip_prefix("Saved VM:"));
        let id = id.unwrap().trim().to_string();
        let advice = format!("The disks still fit to the saved data with the ID {id}");
        assert_eq!(
            errors.matches(&advice).count(),
            usize::from(has_told),
            "{errors}"
        );
        let contents = vm.record().contents().clone();
        assert_eq!(contents.usage, Usage::InUse);
        assert_eq!(contents.saved_state, None);
        if continues {
            continue;
        }

        // What the message says is right.
        let saved = Saved { vm, id };
        let (code, _, errors, _) = saved.start("continues").wait();
        assert_eq!(code, 1, "{errors}");
        let process = saved.start("rolled-back");
        wait_until("the restored guest runs", || {
            process.output.text().contains('.')
        });
    }
}

/// While the other process takes its time, users can look at the VM and end it.
#[test]
fn the_api_answers_while_the_variables_are_not_ready() {
    // Less than the time after which the VM fails.
    const SOON: Duration = Duration::from_secs(10);
    for is_restored in [false, true] {
        for is_paused in [false, true] {
            let (script, go_on, moments) = script("Activate", Waits);
            let mut arguments = vec![];
            arguments.extend(is_paused.then_some("--paused"));
            let (files, process) = if is_restored {
                let saved = Saved::new();
                let process = saved.start_with("continues", script, &arguments);
                (saved.vm, process)
            } else {
                let vm = Vm::new();
                let mut command = vm.command("continues");
                command.args(arguments);
                let process = vm.start(command, script);
                (vm, process)
            };
            let resumed = is_paused.then(|| {
                process.wait_for_message("the VM waits for tivisor resume");
                let mut resume = tivisor(&[&"resume", &"--api", &process.socket]);
                resume.stdout(Stdio::null()).stderr(Stdio::null());
                resume.spawn().unwrap()
            });
            while moments.recv_timeout(TIMEOUT).unwrap() != "Activate" {}
            let start = Instant::now();
            process.wait_for_api();
            let (code, text) = process.ask("status");
            assert_eq!(code, 0, "{text}");
            let mut events = tivisor(&[&"events", &"--api", &process.socket]);
            let mut events = events.stdout(Stdio::piped()).spawn().unwrap();
            let lines = Bytes::default();
            let reader = lines.collect(events.stdout.take().unwrap());
            // Nothing tells that it has subscribed, which takes milliseconds.
            thread::sleep(Duration::from_secs(1));
            assert_eq!(process.ask("terminate").0, 0);
            let mut process = process;
            process.wait_for_end();
            let took = start.elapsed();
            drop(go_on);
            let (code, _, errors, _) = process.wait();
            assert!(took < SOON, "{took:?}: {errors}");
            assert_eq!(code, 0, "{errors}");
            assert!(events.wait().unwrap().success());
            reader.join().unwrap();
            let lines = lines.text();
            assert!(lines.lines().last().unwrap().contains("ended"), "{lines}");
            if let Some(mut resumed) = resumed {
                assert_eq!(resumed.wait().unwrap().code(), Some(1));
            }
            // The other process has not told its last generation.
            assert_eq!(files.record().contents().usage, Usage::InUse);
        }
    }
}
