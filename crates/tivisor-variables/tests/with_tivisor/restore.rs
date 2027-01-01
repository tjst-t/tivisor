//! `tivisor save` and `tivisor restore` with the real process for the variables.

use std::sync::mpsc::channel;

use tivisor::saved::SavedState;
use tivisor_common::variables::Phase;

use super::*;

/// The kinds of the messages (3.3 in `docs/spec/03-firmware-boot/06-variable-service.md`), in the order in
/// which a restore sends them. The record is written before [`ACTIVATE`].
const LOAD: u16 = 3;
const LOADED: u16 = 0x8003;
const PREPARE: u16 = 4;
const PREPARED: u16 = 0x8004;
const ACTIVATE: u16 = 5;
const ACTIVATED: u16 = 0x8005;

const FOR_RESTORE: &[&str] = &["--for-restore"];
const NEW_STORE: &[&str] = &["--for-restore", "--new-store"];

impl Vm {
    /// Saves the running VM to this directory, and ends it. Returns the output of the guest.
    #[track_caller]
    pub(super) fn save(&self, processes: Processes, to: &str) -> String {
        let mut save = tivisor();
        save.args(["save", "--terminate", "--api"])
            .arg(&processes.api);
        let (code, _, errors) = run_to_end(save.arg(self.path(to)));
        assert_eq!(code, Some(0), "{errors}");
        let (code, output, errors) = processes.vmm.wait();
        assert_eq!(code, Some(0), "{errors}");
        let (code, _, errors) = processes.service.wait();
        assert_eq!(code, Some(0), "{errors}");
        let record = self.record();
        assert_eq!(record.contents().usage, Usage::Stopped);
        assert_eq!(record.contents().saved_state, Some(self.state(to).id));
        output
    }

    fn state(&self, saved: &str) -> SavedState {
        let file = fs::File::open(self.path(saved).join("state")).unwrap();
        SavedState::read_from_file(&file).unwrap()
    }

    pub(super) fn restore(&self, from: &str, claim: &str, arguments: &[&str]) -> Processes {
        self.start_with(self.restore_command(from), claim, arguments, false)
    }

    fn restore_command(&self, from: &str) -> Command {
        let mut vmm = tivisor();
        vmm.arg("restore").arg(self.path(from));
        vmm
    }

    /// The restore is refused, and changes nothing.
    #[track_caller]
    pub(super) fn is_restore_refused(&self, from: &str, claim: &str, expected: &str) {
        let before = (self.record(), files(&self.store));
        let processes = self.restore(from, claim, FOR_RESTORE);
        let (code, output, errors) = processes.vmm.wait();
        println!("refused: {errors}");
        assert_eq!((code, &*output), (Some(1), ""), "{errors}");
        assert!(errors.contains(expected), "{errors}");
        processes.service.wait();
        assert!((self.record(), files(&self.store)) == before, "{errors}");
    }

    /// Both are small, so each case can have its own copy.
    pub(super) fn set_back(&self, copy: &Copy) {
        for (directory, files) in [
            (&self.store, &copy.store),
            (&self.path("record"), &copy.record),
        ] {
            for (path, _) in self::files(directory) {
                fs::remove_file(path).unwrap();
            }
            for (path, content) in files {
                fs::write(path, content).unwrap();
                fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
            }
        }
    }

    pub(super) fn copy(&self) -> Copy {
        Copy {
            store: files(&self.store),
            record: files(&self.path("record")),
        }
    }

    /// As `docs/uefi-variables.md` describes it.
    #[track_caller]
    fn choose(&self, to: &Generation) {
        let shown = self.ownership("show", &[]);
        let revision = shown
            .lines()
            .find_map(|line| line.strip_prefix("Revision:"));
        let revision = revision.unwrap().trim();
        self.ownership(
            "set-variables",
            &["--revision", revision, "--to", &to.to_string()],
        );
    }
}

impl Processes {
    /// From this message on, the VM can be saved and resumed.
    #[track_caller]
    fn wait_until_paused(&mut self) {
        let text = "the VM waits for tivisor resume";
        wait_until(text, || {
            assert!(!self.vmm.has_ended(), "{}", self.vmm.errors());
            self.vmm.errors().contains(text)
        });
    }

    #[track_caller]
    fn wait_until_running(&mut self) {
        self.wait_for_state("the VM runs", &["running"]);
    }

    #[track_caller]
    fn wait_for_state(&mut self, what: &str, states: &[&str]) {
        wait_until(what, || {
            assert!(!self.vmm.has_ended(), "{}", self.vmm.errors());
            let mut status = tivisor();
            let status = run_to_end(status.args(["status", "--api"]).arg(&self.api));
            status.1.lines().any(|line| {
                line.starts_with("State:") && states.iter().any(|state| line.contains(state))
            })
        });
    }
}

/// The files of the store and of the record at one moment.
pub(super) struct Copy {
    store: Vec<(PathBuf, Vec<u8>)>,
    record: Vec<(PathBuf, Vec<u8>)>,
}

fn files(directory: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let files = fs::read_dir(directory).unwrap();
    let read = |path: PathBuf| (path.clone(), fs::read(path).unwrap());
    let mut files: Vec<_> = files.map(|file| read(file.unwrap().path())).collect();
    files.sort();
    files
}

fn with_end<'a>(files: &'a [(PathBuf, Vec<u8>)], end: &str) -> Vec<&'a (PathBuf, Vec<u8>)> {
    let has_end = |path: &Path| path.extension().is_some_and(|found| found == end);
    files.iter().filter(|(path, _)| has_end(path)).collect()
}

fn number(name: &str, default: u64) -> u64 {
    std::env::var(name).map_or(default, |value| value.parse().expect("it is a number"))
}

/// Saves at any moment, also while the firmware starts, and restores with and without a pause. No change of
/// the guest is lost, and none comes twice.
#[test]
#[ignore = "needs the firmware and minutes"]
fn a_restored_vm_always_has_the_variables_of_the_save() {
    let rounds = number("TIVISOR_VARIABLE_SAVES", 25);
    let seed = number("TIVISOR_VARIABLE_SAVES_SEED", 1);
    println!("TIVISOR_VARIABLE_SAVES_SEED={seed}");
    let mut random = Random(seed);
    let vm = Vm::new();
    let mut order = Order::default();
    let mut phases = Vec::new();
    let mut processes = vm.start("continues", false);
    let mut output = String::new();
    // The first requests of the firmware are over soon, so the random moments can all miss them. More saves
    // follow then, each of a VM that has just started, and each a bit closer to them than the last one.
    let mut wanted = vec![(Phase::Start, true), (Phase::Runtime, true)];
    let mut closer = 300;
    for round in 0.. {
        let is_more = round >= rounds;
        if is_more && (rounds < 25 || wanted.is_empty()) {
            break;
        }
        assert!(round < rounds + 60, "no save hit {wanted:?}: {phases:?}");
        processes.wait_until_running();
        // The firmware asks for the first variables within the first second.
        let limit = if round % 2 == 0 { 1500 } else { 10_000 };
        let time = if is_more {
            closer
        } else {
            random.next() % limit
        };
        let time = Duration::from_millis(time);
        thread::sleep(time);
        let name = format!("saved {round}");
        output += &vm.save(processes, &name);
        let state = vm.state(&name);
        let variables = state.contents.variables.unwrap();
        assert_eq!(variables.generation, vm.generation());
        let phase = (variables.device.phase, variables.device.was_used);
        phases.push(phase);
        wanted.retain(|wanted| *wanted != phase);
        if is_more {
            let is_too_early = match wanted.first() {
                Some((Phase::Start, _)) => phase == (Phase::Start, false),
                _ => phase.0 != Phase::Runtime,
            };
            closer = match is_too_early {
                true => closer + closer / 10 + 1,
                false => closer - closer / 10,
            };
        }

        // These are the last disks, so both are right.
        let claim = ["continues", "rolled-back"][random.below(2)];
        let mut command = vm.restore_command(&name);
        let is_paused = random.below(2) == 0;
        command.args(is_paused.then_some("--paused"));
        let has_name = random.below(2) == 0;
        let mut restored = vm.start_with(command, claim, FOR_RESTORE, has_name);
        println!(
            "{round}: {time:?}, {:?}, {claim}, {is_paused}, {has_name}",
            phases.last()
        );
        if is_paused {
            restored.wait_until_paused();
            // Nothing has changed until then.
            assert_eq!(vm.record().contents().saved_state, Some(state.id));
            assert_eq!(vm.generation(), variables.generation);
            let mut resume = tivisor();
            resume.args(["resume", "--api"]).arg(&restored.api);
            let (code, _, errors) = run_to_end(&mut resume);
            assert_eq!(code, Some(0), "{errors}");
        }
        // It does not need the saved data any more.
        restored.wait_until_running();
        fs::remove_dir_all(vm.path(&name)).unwrap();
        if random.below(2) == 0 && round + 1 < rounds {
            // The next save is that of a restored VM.
            processes = restored;
            continue;
        }
        // It works on, also over a restart.
        for step in [0, 1] {
            wait_until("the guest goes on", || {
                assert!(
                    !restored.vmm.has_ended(),
                    "{step}: {}",
                    restored.vmm.errors()
                );
                steps(&restored.vmm.output()).len() > step
            });
        }
        output += &restored.terminate();
        boot::has_no_problems_with_firmware(&output);
        order.add(&std::mem::take(&mut output));
        processes = vm.start("continues", false);
    }
    // The API can be there before the VM can end in the usual way.
    processes.wait_until_running();
    let output = output + &processes.terminate();
    order.add(&output);
    println!("{phases:?}");
}

/// Something ends in each step of a restore. Until the VM continues, the variables from before are there
/// without a change, and the user can always go on: with the saved data again, or with those variables.
#[test]
#[ignore = "needs the firmware and minutes"]
fn an_unfinished_restore_changes_no_variables() {
    let mut vm = Vm::new();
    let mut processes = vm.start("continues", false);
    processes.wait_for(VARIABLE_STEPS[0]);
    let output = vm.save(processes, "old");
    let old = vm.state("old").contents.variables.unwrap().generation;
    assert_eq!(steps(&output), [0]);
    let mut processes = vm.restore("old", "continues", FOR_RESTORE);
    processes.wait_for(VARIABLE_STEPS[1]);
    let output = vm.save(processes, "last");
    assert_eq!(steps(&output), [1]);
    let last = vm.generation();
    assert!(last.number > old.number);
    let before = vm.copy();
    let old_record = vm.record();

    for (from, claim) in [("last", "continues"), ("old", "rolled-back")] {
        for kind in [LOAD, LOADED, PREPARE, PREPARED, ACTIVATE, ACTIVATED] {
            for kills_vmm in [true, false] {
                let case = format!("{from}, {claim}, {kind:#x}, {kills_vmm}");
                vm.set_back(&before);
                let (stopped, stops) = channel();
                vm.stops_at = Some((kind, stopped));
                let mut processes = vm.restore(from, claim, FOR_RESTORE);
                vm.stops_at = None;
                stops.recv_timeout(TIMEOUT).expect(&case);
                match kills_vmm {
                    true => processes.vmm.child.kill().unwrap(),
                    false => processes.service.child.kill().unwrap(),
                }
                let (code, output, errors) = processes.vmm.wait();
                processes.service.wait();
                println!("{case}: {code:?} {errors}");
                assert_eq!(output, "", "{case}");
                let expected = if kind < ACTIVATE || matches!(kind, LOADED | PREPARED) {
                    1
                } else {
                    3
                };
                assert_eq!(code, (!kills_vmm).then_some(expected), "{case}: {errors}");

                // The valid ones from before are still there. A restore with other variables adds one.
                let now = vm.copy();
                let valid = with_end(&now.store, "valid");
                for file in with_end(&before.store, "valid") {
                    let is_there = valid.contains(&file);
                    // Only the last two stay.
                    let is_newest = with_end(&before.store, "valid").last() == Some(&file);
                    assert!(is_there || (kind == ACTIVATED && !is_newest), "{case}");
                }
                assert!(kind == ACTIVATED || valid == with_end(&before.store, "valid"));
                let record = vm.record();
                if expected == 1 {
                    assert_eq!(record, old_record, "{case}");
                    if claim == "continues" || kind == PREPARED {
                        let mut processes = vm.restore("last", "continues", FOR_RESTORE);
                        processes.wait_for(VARIABLE_STEPS[2]);
                        processes.terminate();
                    }
                    continue;
                }
                let contents = record.contents();
                assert_eq!((contents.usage, contents.saved_state), (Usage::InUse, None));
                vm.is_restore_refused(from, "continues", "");
                let now = vm.copy();
                let generation = vm.generation();
                match claim {
                    "continues" => assert_eq!(generation, last),
                    _ => assert!(generation.number > last.number),
                }
                // The same saved data again.
                let next = |vm: &Vm, mut processes: Processes, step: usize| {
                    let expected = VARIABLE_STEPS[step];
                    wait_until("the next step", || {
                        assert!(!processes.vmm.has_ended(), "{case}");
                        !steps(&processes.vmm.output()).is_empty()
                    });
                    let output = processes.vmm.output();
                    assert!(output.contains(expected), "{case}: {output}");
                    let errors = processes.vmm.errors.lock().unwrap().clone();
                    processes.vmm.child.kill().unwrap();
                    processes.vmm.wait();
                    processes.service.wait();
                    vm.set_back(&now);
                    String::from_utf8(errors).unwrap()
                };
                let from_old = if from == "old" { 1 } else { 2 };
                next(&vm, vm.restore(from, "rolled-back", FOR_RESTORE), from_old);
                if claim == "continues" {
                    continue;
                }
                // Without more, the next start has the variables of the save. That has a warning as long as
                // there is a way back.
                let errors = next(&vm, vm.start("continues", false), from_old);
                let warning = format!(
                    "a tivisor restore has made the UEFI variables {generation} from saved data, but the \
                     VM has never run with them, and the ownership record could not be set back. This \
                     start uses them, with the keys and the revocation list (dbx) of the save. The last \
                     ones before them are {last}."
                );
                assert_eq!(
                    errors.contains(&warning),
                    kind == ACTIVATE,
                    "{case}: {errors}"
                );
                if kind == ACTIVATE {
                    vm.choose(&last);
                    next(&vm, vm.start("continues", false), 2);
                }
            }
        }
    }
}

/// The first restore was killed after it had written the record. The second one cannot set the record
/// back. Both have made their variables from the save, so nobody may take the first ones for those from
/// before.
#[test]
#[ignore = "needs the firmware and minutes"]
fn two_restores_that_fail_name_the_variables_from_before_both() {
    let mut vm = Vm::new();
    let mut processes = vm.start("continues", false);
    processes.wait_for(VARIABLE_STEPS[0]);
    vm.save(processes, "old");
    let saved = Instant::now();
    let mut processes = vm.start_with(vm.run(), "discards-saved", &[], false);
    processes.wait_for(VARIABLE_STEPS[1]);
    processes.terminate();
    let last = vm.generation();

    let (stopped, stops) = channel();
    vm.stops_at = Some((ACTIVATE, stopped));
    let mut processes = vm.restore("old", "rolled-back", FOR_RESTORE);
    vm.stops_at = None;
    stops.recv_timeout(TIMEOUT).unwrap();
    processes.vmm.child.kill().unwrap();
    processes.vmm.wait();
    processes.service.wait();
    let first = vm.generation();
    assert!(first.number > last.number);

    // Its clocks are refused after the record was written, and then nobody can change the record.
    let limit = saved.elapsed() + Duration::from_secs(10);
    let mut command = vm.restore_command("old");
    command.args(["--paused", "--time=real"]);
    command.arg(format!("--max-stopped-seconds={}", limit.as_secs()));
    let mut processes = vm.start_with(command, "rolled-back", FOR_RESTORE, false);
    processes.wait_until_paused();
    thread::sleep(limit.saturating_sub(saved.elapsed()) + Duration::from_secs(1));
    let (record, old) = (vm.path("record"), first.clone());
    let blocks = thread::spawn(move || {
        let store = FileStore::open(&record).unwrap();
        let start = Instant::now();
        loop {
            let record = store.read().unwrap().unwrap();
            if record.contents().generations.variables.as_ref() != Some(&old) {
                break;
            }
            assert!(start.elapsed() < TIMEOUT, "the record does not change");
        }
        fs::create_dir(record.join("record.new"))
    });
    let mut resume = tivisor();
    let resume = resume.args(["resume", "--api"]).arg(&processes.api);
    assert_eq!(run_to_end(resume).0, Some(1));
    let (code, output, errors) = processes.vmm.wait();
    processes.service.wait();
    println!("{errors}");
    assert_eq!((code, &*output), (Some(1), ""), "{errors}");
    let second = vm.generation();
    if blocks.join().unwrap().is_err() || second == first {
        // The process was faster than this test.
        println!("no verdict");
        return;
    }
    assert!(second.number > first.number);
    fs::remove_dir(vm.path("record").join("record.new")).unwrap();
    let told = format!("The variables from before are {last}.");
    assert!(errors.contains(&told), "{errors}");

    // What the message says works.
    vm.choose(&last);
    let mut processes = vm.start("continues", false);
    processes.wait_for(VARIABLE_STEPS[2]);
    processes.terminate();
}

/// Whoever controls the VMM could write any generation into the record. What a restore has prepared and
/// not used must be gone before the next guest runs, or its old keys would come back.
#[test]
#[ignore = "needs the firmware and minutes"]
fn what_an_unfinished_restore_has_prepared_is_never_used() {
    let mut vm = Vm::new();
    let mut processes = vm.start("continues", false);
    processes.wait_for(VARIABLE_STEPS[0]);
    vm.save(processes, "old");
    let mut processes = vm.restore("old", "continues", FOR_RESTORE);
    processes.wait_for(VARIABLE_STEPS[1]);
    processes.terminate();

    let (stopped, stops) = channel();
    vm.stops_at = Some((PREPARED, stopped));
    let mut processes = vm.restore("old", "rolled-back", FOR_RESTORE);
    vm.stops_at = None;
    stops.recv_timeout(TIMEOUT).unwrap();
    processes.vmm.child.kill().unwrap();
    processes.vmm.wait();
    processes.service.wait();
    let after = files(&vm.store);
    let prepared = with_end(&after, "prepared");
    let [(path, content)] = prepared[..] else {
        panic!("{:?}", fs::read_dir(&vm.store).unwrap().collect::<Vec<_>>());
    };
    // The last 32 bytes are its hash.
    let name = path.file_stem().unwrap().to_str().unwrap();
    let hash: String = content[content.len() - 32..]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let store = vm.generation().store;
    let unused: Generation = format!("{store}:{name}:01{hash}").parse().unwrap();
    assert!(unused.number > vm.generation().number);

    // As soon as the guest runs, it is gone.
    let mut processes = vm.start("continues", false);
    wait_until("the guest runs", || {
        assert!(!processes.vmm.has_ended());
        !processes.vmm.output().is_empty()
    });
    assert!(!path.exists());
    processes.wait_for(VARIABLE_STEPS[2]);
    processes.terminate();
    let last = vm.record();
    let mut contents = last.contents().clone();
    contents.generations.variables = Some(unused);
    let changed = Record::new(contents).unwrap();
    let store = FileStore::open(&vm.path("record")).unwrap();
    store.replace(Some(last.revision()), &changed).unwrap();
    vm.is_refused("continues");
    vm.is_refused("rolled-back");
}

/// The VM is there, but has never run after its start. Its generation can still be a prepared one.
#[test]
#[ignore = "needs the firmware and minutes"]
fn a_vm_that_is_saved_before_it_runs_can_be_restored() {
    let vm = Vm::new();
    let save = |claim: &str, to: &str| {
        let mut command = vm.run();
        command.arg("--paused");
        let mut processes = vm.start_with(command, claim, &[], false);
        processes.wait_until_paused();
        assert_eq!(vm.save(processes, to), "");
    };
    let is_prepared = || {
        let files = files(&vm.store);
        let generation = vm.generation().to_string();
        let name = format!("{}.prepared", generation.split(':').nth(1).unwrap());
        with_end(&files, "prepared")
            .iter()
            .any(|(path, _)| path.ends_with(&name))
    };
    let mut order = Order::default();
    for is_chosen in [false, true] {
        // The one from the creation of the store, then one that the start has made.
        if is_chosen {
            vm.choose(&vm.generation());
        }
        save("continues", "saved");
        assert!(is_prepared(), "{is_chosen}");
        let (copy, generation) = (vm.copy(), vm.generation());
        let mut orders = Vec::new();
        for claim in ["continues", "rolled-back"] {
            vm.set_back(&copy);
            let mut processes = vm.restore("saved", claim, FOR_RESTORE);
            processes.wait_for("TiVisor: ");
            let mut order = Order { ..order };
            order.add(&processes.terminate());
            orders.push(order);
            assert!(vm.generation().number > generation.number);
        }
        fs::remove_dir_all(vm.path("saved")).unwrap();
        order = orders.pop().unwrap();
    }
}

/// The variables in the saved data are only what the other process has written there.
#[test]
#[ignore = "needs the firmware and minutes"]
fn changed_saved_variables_are_refused() {
    let vm = Vm::new();
    let mut processes = vm.start("continues", false);
    processes.wait_for(VARIABLE_STEPS[0]);
    vm.save(processes, "first");
    let mut processes = vm.restore("first", "continues", FOR_RESTORE);
    processes.wait_for(VARIABLE_STEPS[1]);
    vm.save(processes, "second");
    let write = |change: &dyn Fn(&mut SavedState)| {
        let mut state = vm.state("second");
        change(&mut state);
        fs::write(vm.path("second/state"), state.to_bytes().unwrap()).unwrap();
    };
    let original = fs::read(vm.path("second/state")).unwrap();
    // Any byte of what the other process has written. The VMM does not look at it.
    let state = vm.state("second").contents.variables.unwrap().state;
    let place = state.windows(4).position(|bytes| bytes == [5, 6, 7, 8]);
    let place = place.expect("the value of the guest");
    write(&|state| state.contents.variables.as_mut().unwrap().state[place] = 0);
    vm.is_restore_refused("second", "continues", "");
    vm.is_restore_refused("second", "rolled-back", "");
    fs::write(vm.path("second/state"), &original).unwrap();
    // Correct ones, but from an earlier save.
    let first = vm.state("first").contents.variables.unwrap();
    write(&|state| {
        let variables = state.contents.variables.as_mut().unwrap();
        variables.generation = first.generation.clone();
        variables.state = first.state.clone();
    });
    vm.is_restore_refused(
        "second",
        "continues",
        "docs/uefi-variables.md has the steps",
    );
    fs::write(vm.path("second/state"), &original).unwrap();
    // The process has to be started for this.
    let before = (vm.record(), files(&vm.store));
    let processes = vm.restore("second", "continues", &[]);
    let (code, _, errors) = processes.vmm.wait();
    println!("{errors}");
    assert_eq!(code, Some(1), "{errors}");
    assert!(
        errors.contains("was started without --for-restore"),
        "{errors}"
    );
    assert!((vm.record(), files(&vm.store)) == before);

    let socket = vm.path("variables");
    let command = vm.restore_command("second");
    let mut processes = vm.start_with(command, "continues", FOR_RESTORE, true);
    processes.wait_for(VARIABLE_STEPS[2]);
    // Nobody can connect again, so nobody can load other variables.
    let error = std::os::unix::net::UnixStream::connect(&socket).unwrap_err();
    let kinds = [
        std::io::ErrorKind::NotFound,
        std::io::ErrorKind::ConnectionRefused,
    ];
    assert!(kinds.contains(&error.kind()), "{error}");
    processes.terminate();
}

/// The store is lost, but the saved data have the variables (7.6).
#[test]
#[ignore = "needs the firmware and minutes"]
fn a_lost_store_comes_back_from_the_saved_data() {
    let mut vm = Vm::new();
    let mut processes = vm.start("continues", false);
    processes.wait_for(VARIABLE_STEPS[0]);
    processes.wait_for(VARIABLE_STEPS[1]);
    let output = vm.save(processes, "saved");
    let step = *steps(&output).last().unwrap();
    let old = vm.generation();
    let directory = |vm: &Vm, name: &str| {
        let path = vm.path(name);
        fs::create_dir(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        path
    };
    let new = directory(&vm, "new");
    let lost = std::mem::replace(&mut vm.store, new);
    // The wrong path is not taken for a new store, and only this claim gives the old one up.
    vm.is_restore_refused("saved", "rolled-back", "");
    let before = vm.record();
    let processes = vm.restore("saved", "continues", NEW_STORE);
    let (code, _, errors) = processes.vmm.wait();
    assert_eq!(code, Some(1), "{errors}");
    processes.service.wait();
    assert_eq!((vm.record(), files(&vm.store)), (before.clone(), vec![]));

    // It ends before the VM continues. The record is as before, and the directory is not empty any more.
    for (name, kind) in [("third", LOADED), ("fourth", PREPARED)] {
        let (stopped, stops) = channel();
        vm.stops_at = Some((kind, stopped));
        let mut processes = vm.restore("saved", "rolled-back", NEW_STORE);
        vm.stops_at = None;
        stops.recv_timeout(TIMEOUT).unwrap();
        processes.vmm.child.kill().unwrap();
        processes.vmm.wait();
        processes.service.wait();
        assert_eq!(vm.record(), before);
        let is_used = !files(&vm.store).is_empty();
        assert_eq!(is_used, kind == PREPARED);
        if is_used {
            let processes = vm.restore("saved", "rolled-back", NEW_STORE);
            assert_eq!(processes.vmm.wait().0, Some(1));
            processes.service.wait();
            assert_eq!(vm.record(), before);
        }
        vm.store = directory(&vm, name);
    }
    let mut processes = vm.restore("saved", "rolled-back", NEW_STORE);
    processes.wait_for(VARIABLE_STEPS[(step + 1) % 3]);
    processes.terminate();
    let generation = vm.generation();
    assert_ne!(generation.store, old.store);
    assert!(generation.number > old.number);
    let mut processes = vm.start("continues", false);
    processes.wait_for("TiVisor: ");
    processes.terminate();
    // Somebody finds the old one again.
    vm.store = lost;
    vm.is_refused("continues");
    vm.is_refused("rolled-back");
}
