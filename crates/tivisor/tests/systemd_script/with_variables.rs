//! The VMs of `tivisor-launch@.service`, which keep their UEFI variables.

use std::fs;

// The same tests for another kind of VMs, which differ in these constants.
#[allow(clippy::duplicate_mod)]
#[path = "commands.rs"]
mod commands;
use commands::{Host, end, signal_group};

const KEEPS_VARIABLES: bool = true;
const NORMAL: &str = "tivisor-launch@vm1";
const RESTORE: &str = "tivisor-launch-restore@vm1";
const USERS: &[&str] = &["tivisor-vm1", "tiop-vm1", "tivars-vm1"];
const OPERATOR: &str = "tiop-vm1";
const DISK: &str = "disks/disk.raw";
/// The owner of `saved`, and `sync`.
const EXTRA_CALLS: u32 = 2;

/// Nobody but the ownership record decides whether the saved VM can continue. So `continue` can always be
/// tried again.
#[test]
fn a_vm_that_has_perhaps_run() {
    for result in ["ran-3", "ran-130", "ran-143", "ran-1", "ends"] {
        let host = Host::new();
        host.start_vm();
        host.check("save", 0, "");
        host.set("start", result);
        // Even if the exit code said that it had not run.
        host.check("continue", 1, "");
        host.set("start", "runs");
        let (disk, data) = (host.get("disk"), host.data());
        for _ in 0..3 {
            host.check("continue", 1, "saved is as before. If the reason is the ownership record or the UEFI variables, first read \"If such a VM does not start or continue\" in docs/systemd.md. Otherwise, correct the reason");
            assert_eq!(
                (host.get("disk"), host.data()),
                (disk.clone(), data.clone()),
                "{result}"
            );
            assert_eq!(host.places(), ["saved"], "{result}");
            assert!(host.active().is_empty(), "{result}");
        }
        host.check("start-from-disk", 0, "has started from its disk");
        assert!(!host.is_corrupted());
    }
}

/// Without the record, nobody would notice that the guest has run.
#[test]
fn a_second_try_needs_the_record() {
    let host = Host::new();
    host.start_vm();
    host.check("save", 0, "");
    host.set("start", "3");
    host.check("continue", 1, "perhaps run already");
    host.set("start", "runs");
    let record = host.file("ownership/record");
    fs::rename(&record, host.file("ownership/other")).unwrap();
    let text =
        "or it is not a regular file, so nothing was changed. First check whether its file system";
    let before = host.all();
    host.check("continue", 1, text);
    assert_eq!(host.all(), before);
    std::os::unix::fs::symlink("other", &record).unwrap();
    let before = host.all();
    host.check("continue", 1, text);
    assert_eq!(host.all(), before);
    fs::remove_file(&record).unwrap();
    fs::rename(host.file("ownership/other"), &record).unwrap();
    host.check("continue", 0, "the saved VM is back");
    assert!(!host.is_corrupted());
}

/// The store is older than the record, for example. The saved VM must not look given up then.
#[test]
fn a_start_from_the_disk_that_is_refused() {
    for (result, has_run) in [
        ("1", false),
        ("2", false),
        ("203", false),
        ("not-started", false),
        ("3", true),
        ("ran-3", true),
        // An error of a command after the VM.
        ("0", true),
        ("killed", true),
        ("ends", true),
    ] {
        for name in ["saved", "restored"] {
            let host = Host::new();
            host.start_vm();
            host.check("save", 0, "");
            if name == "restored" {
                host.set("start", "3");
                host.start_restore_by_hand();
            }
            let data = host.data();
            host.set("start", result);
            let text = if has_run {
                "the VM has ended again already"
            } else {
                "the guest has not run. Correct the reason, and try it again. If it is the ownership record or the UEFI variables"
            };
            host.check("start-from-disk", 1, text);
            assert_eq!(host.data(), data, "{result}");
            assert!(!host.claims_a_rollback(), "{result}");
            let old = format!("old-{name}");
            let expected = if has_run { &old } else { name };
            assert_eq!(host.places(), [expected], "{result}");
            if !has_run {
                host.set("start", "runs");
                host.check("continue", 0, "the saved VM is back");
            }
            assert!(!host.is_corrupted(), "{result}");
        }
    }
}

/// The names are on the disk before the user reads that they are back.
#[test]
fn names_that_come_back_are_stored() {
    let host = Host::new();
    host.start_vm();
    host.check("save", 0, "");
    host.set("start", "1");
    host.set("log", "");
    host.check("start-from-disk", 1, "saved has its name again");
    let log = host.get("log");
    let log: Vec<_> = log.lines().collect();
    let back = log
        .iter()
        .position(|line| line.starts_with("mv ") && line.ends_with(" saved"));
    assert_eq!(log.get(back.unwrap() + 1), Some(&"sync ."), "{log:?}");
}

/// `create` was killed, or could not create something. `remove` finds everything.
#[test]
fn a_vm_that_is_not_complete() {
    for user in USERS.iter().copied().chain([""]) {
        let host = Host::without_vm();
        host.set("source", "disk");
        if user.is_empty() {
            host.set("no-store", "");
        } else {
            host.set("stops-after", user);
        }
        let done = host.create();
        assert_ne!(done.code, Some(0), "{user}: {}", done.text);
        assert!(!host.file("vm").exists());
        host.set("stops-after", "");
        let _ = fs::remove_file(host.path("no-store"));
        let done = host.create();
        assert!(done.text.contains("exists, but not"), "{}", done.text);
        host.check("start-from-disk", 1, "");
        assert!(host.active().is_empty());
        host.check("remove", 0, "the files of the VM vm1 are in");
        assert!(!host.has_user(), "{user}");
        assert_eq!(fs::read_dir(host.path("etc")).unwrap().count(), 0);
        let done = host.create();
        assert_eq!(done.code, Some(0), "{user}: {}", done.text);
    }
}

#[test]
fn a_program_that_is_missing() {
    for name in ["tivisor-launch", "tivisor-variables"] {
        let host = Host::without_vm();
        host.set("source", "disk");
        fs::remove_file(host.path("bin").join(name)).unwrap();
        let before = host.all();
        let done = host.create();
        assert_eq!(done.code, Some(1), "{}", done.text);
        assert!(done.text.contains("there is no program "), "{}", done.text);
        assert_eq!(host.all(), before);
        assert!(!host.has_user());
    }
}

/// Settings for both kinds: nobody can say which services have the VM.
#[test]
fn settings_of_two_kinds() {
    let host = Host::new();
    host.start_vm();
    fs::create_dir(host.path("etc/tivisor@vm1.service.d")).unwrap();
    let before = host.all();
    let is_refused = |before: &[_]| {
        for command in [
            "save",
            "continue",
            "start-from-disk",
            "remove",
            "resume",
            "status",
        ] {
            host.check(
                command,
                1,
                "are for two kinds of VMs with the same name, so nothing was changed",
            );
            assert_eq!(host.all(), before, "{command}");
        }
    };
    is_refused(&before);
    // The settings of one service are enough.
    let restore = host.path("etc/tivisor-restore@vm1.service.d");
    fs::rename(host.path("etc/tivisor@vm1.service.d"), restore).unwrap();
    is_refused(&host.all());
}

/// Each condition of the units alone stops a start, also one without the script.
#[test]
fn every_condition_of_the_services() {
    let make = |name: &'static str| move |host: &Host| fs::create_dir_all(host.path(name)).unwrap();
    let link = |name: &'static str| {
        move |host: &Host| std::os::unix::fs::symlink("/nothing", host.path(name)).unwrap()
    };
    let remove = |name: &'static str| move |host: &Host| fs::remove_file(host.path(name)).unwrap();
    let saved = |host: &Host| {
        fs::create_dir(host.file("saved")).unwrap();
        fs::write(host.file("saved/state"), "0").unwrap();
    };
    type Change<'a> = &'a dyn Fn(&Host);
    let both: [Change; 7] = [
        &make("vms/vm1/restored"),
        &link("vms/vm1/restored"),
        &make("vms/vm1/discarding-saved"),
        &make("vms/vm1/discarding-restored"),
        &make("etc/tivisor@vm1.service.d"),
        &make("etc/tivisor-restore@vm1.service.d"),
        &remove("etc/tivisor-launch@vm1.service.d/vm.conf"),
    ];
    let normal: [Change; 4] = [
        &saved,
        &link("vms/vm1/saved"),
        &remove("vms/vm1/vm"),
        &make("run-tivisor-launch-restore/vm1"),
    ];
    let restore: [Change; 3] = [
        &make("run-tivisor-launch/vm1"),
        &|host| {
            fs::rename(host.file("saved"), host.file("other")).unwrap();
            std::os::unix::fs::symlink("other", host.file("saved")).unwrap();
        },
        // A save that was interrupted.
        &|host| fs::rename(host.file("saved/state"), host.file("saved/state.partial")).unwrap(),
    ];
    for (unit, changes) in [
        (NORMAL, both.iter().chain(&normal)),
        (RESTORE, both.iter().chain(&restore)),
    ] {
        let start = |change: Option<Change>| {
            let host = Host::new();
            if unit == RESTORE {
                saved(&host);
                host.set("record", "saved");
            }
            if let Some(change) = change {
                change(&host);
            }
            let places = host.places();
            if unit == RESTORE {
                host.start_restore_by_hand();
            } else {
                host.start_by_hand();
            }
            assert_eq!(host.get("wrong"), "");
            let has_started = host.active().len() == 1;
            // Otherwise not even the first step of the service has happened.
            assert!(has_started || host.places() == places, "{unit}");
            has_started
        };
        assert!(start(None), "{unit}");
        for (i, change) in changes.enumerate() {
            assert!(!start(Some(*change)), "{unit} {i}");
        }
    }
}

impl Host {
    /// Without looking at the result.
    fn start_by_hand(&self) {
        std::process::Command::new(self.path("bin/systemctl"))
            .args(["start", NORMAL])
            .status()
            .unwrap();
    }

    /// As after a power failure of the host: systemd has forgotten everything, and /run is empty.
    fn restart(&self) {
        let _ = fs::remove_file(self.path("vm"));
        for name in [
            "run",
            "locks",
            "run-tivisor-launch",
            "run-tivisor-launch-restore",
        ] {
            let _ = fs::remove_dir_all(self.path(name));
        }
        fs::remove_dir_all(self.path("units")).unwrap();
        fs::create_dir(self.path("units")).unwrap();
    }
}

/// `start-from-disk` was killed at any step, and perhaps the host has restarted then. The saved VM is only
/// given up if the guest has run from its disk.
#[test]
fn a_start_from_the_disk_that_is_interrupted() {
    std::thread::scope(|scope| {
        for name in ["saved", "restored"] {
            for result in ["1", "3", "not-started", "runs"] {
                scope.spawn(move || check_interrupted(name, result));
            }
        }
    });
}

fn check_interrupted(name: &str, result: &str) {
    for restarts in [false, true] {
        let commands = ["continue", "start-from-disk", "save", "resume", "remove"];
        // After a restart, the others do the same as without one.
        for next in commands.into_iter().take(if restarts { 2 } else { 5 }) {
            let mut step = 0;
            loop {
                step += 1;
                let mut was_killed = false;
                for when in ["before", "after"] {
                    let host = Host::new();
                    host.start_vm();
                    host.check("save", 0, "");
                    if name == "restored" {
                        host.set("start", "3");
                        host.start_restore_by_hand();
                    }
                    host.set("start", result);
                    let data = host.data();
                    let calls: u32 = host.get("calls").parse().unwrap();
                    host.set("kill", &format!("{} {when}", calls + step));
                    let code = host.run(&["start-from-disk", "vm1"]).code;
                    host.set("kill", "");
                    was_killed |= code.is_none();
                    let what = format!(
                        "{name} {result} {restarts} {next} {when} {step} {:?}",
                        host.places()
                    );
                    if restarts {
                        host.restart();
                        // Whatever starts with the host, it is not a VM without its memory.
                        let has_run = host.get("record") == "used";
                        host.start_by_hand();
                        assert!(has_run || host.active().is_empty(), "{what}");
                        host.crash_vm();
                    }
                    let has_run = host.get("record") == "used";
                    let is_up = host.active().len() == 1;
                    let was_given_up =
                        host.places() == ["old-saved"] || host.places() == ["old-restored"];
                    assert!(!was_given_up || has_run || result == "3", "{what}");
                    host.set("start", "runs");
                    let done = host.run(&[next, "vm1"]);
                    let what = format!("{what}: {}", done.text);
                    assert!(!host.is_corrupted(), "{what}");
                    if next != "remove" || is_up {
                        assert_eq!(
                            host.data(),
                            if next == "save" && is_up {
                                host.data()
                            } else {
                                data
                            },
                            "{what}"
                        );
                    }
                    match next {
                        // Nobody knows whether the guest has run with exit code 3, so the command
                        // has given the saved VM up.
                        "continue" if !has_run && !was_given_up => {
                            assert_eq!(done.code, Some(0), "{what}");
                            assert_eq!(host.active(), [RESTORE], "{what}");
                        }
                        "continue" | "resume" => {
                            assert_eq!(
                                done.code,
                                Some(if next == "resume" && is_up { 0 } else { 1 }),
                                "{what}"
                            );
                        }
                        "save" => {
                            assert_eq!(done.code, Some(if is_up { 0 } else { 1 }), "{what}");
                        }
                        "remove" => {
                            assert_eq!(done.code, Some(if is_up { 1 } else { 0 }), "{what}");
                            continue;
                        }
                        _ => {
                            assert_eq!(done.code, Some(0), "{what}");
                            assert_eq!(host.active(), [NORMAL], "{what}");
                        }
                    }
                    // Whatever has happened, this always goes on, and leaves nothing.
                    host.check("start-from-disk", 0, "");
                    let places = host.places();
                    assert!(
                        places.iter().all(|place| place.starts_with("old-")),
                        "{what}: {places:?}"
                    );
                    assert!(!host.is_corrupted(), "{what}");
                }
                if !was_killed {
                    break;
                }
            }
            assert!(step > 3, "{step}");
        }
    }
}

/// The same, but the user presses Ctrl-C while the command waits for the VM, which is refused then.
#[test]
fn a_signal_while_the_vm_starts_from_the_disk() {
    let host = Host::new();
    host.start_vm();
    host.check("save", 0, "");
    let data = host.data();
    host.set("starts", "creating");
    let child = host.spawn(&["start-from-disk", "vm1"]);
    host.wait(|| host.get("vm") == "creating");
    host.wait(|| host.get("sleeps").lines().count() > 3);
    signal_group(&child, libc::SIGINT);
    let done = end(child);
    assert_ne!(done.code, Some(0), "{}", done.text);
    assert_eq!(host.places(), ["discarding-saved"]);
    // It is not certain yet.
    let before = host.all();
    host.check(
        "save",
        1,
        "a start of the VM from its disk was interrupted, so nothing was saved now",
    );
    host.check("start-from-disk", 1, "so nothing was changed");
    assert_eq!(host.all(), before);
    // The store refuses it.
    host.crash_vm();
    host.set("record", "saved");
    host.set("disk", &data[0].replace("ram ", ""));
    // Without the record, nobody would notice that the guest has run.
    let record = host.file("ownership/record");
    fs::rename(&record, host.path("aside")).unwrap();
    let before = host.all();
    host.check(
        "continue",
        1,
        "or it is not a regular file, so nothing was changed",
    );
    assert_eq!(host.all(), before);
    fs::rename(host.path("aside"), &record).unwrap();
    host.check("continue", 0, "saved has its name again");
    assert_eq!(host.data(), data);
    assert!(!host.is_corrupted());
}

/// The names only come back when it is certain that nothing uses the VM any more.
#[test]
fn a_start_from_the_disk_that_has_not_ended() {
    // systemd still ends the service.
    let host = Host::new();
    host.start_vm();
    host.check("save", 0, "");
    host.set("start", "not-ended");
    host.check("start-from-disk", 1, "could not start the service");
    assert_eq!(host.places(), ["discarding-saved"]);
    host.set(&format!("units/{NORMAL}.ActiveState"), "failed");
    host.set("start", "runs");
    host.check("continue", 0, "saved has its name again");
    assert!(!host.is_corrupted());

    // A process is left.
    for result in ["not-started", "1"] {
        let host = Host::new();
        host.start_vm();
        host.check("save", 0, "");
        host.set("start", result);
        host.set("hangs", "");
        host.check("start-from-disk", 1, "it still has a process");
        assert_eq!(host.places(), ["discarding-saved"], "{result}");
        host.set("start", "runs");
        for command in ["save", "continue", "start-from-disk", "remove"] {
            let before = host.all();
            host.check(command, 1, "nothing was changed: ");
            assert_eq!(host.all(), before);
        }
        fs::remove_dir_all(host.path("cgroup/vm1")).unwrap();
        host.check("continue", 0, "saved has its name again");
        assert!(!host.is_corrupted());
    }
}

/// The guest has perhaps run, so nobody may use the old data any more.
#[test]
fn a_vm_that_fails_or_waits_after_a_start_from_the_disk() {
    let host = Host::new();
    host.start_vm();
    host.check("save", 0, "");
    host.set("starts", "creating");
    let child = host.spawn(&["start-from-disk", "vm1"]);
    host.wait(|| host.get("vm") == "creating");
    assert_eq!(host.places(), ["discarding-saved"]);
    host.set("vm", "failed");
    let done = end(child);
    assert_eq!(done.code, Some(1), "{}", done.text);
    assert!(done.text.contains("the VM has failed"), "{}", done.text);
    assert_eq!(host.places(), ["old-saved"]);

    let host = Host::new();
    host.start_vm();
    host.check("save", 0, "");
    host.set("starts", "creating");
    let child = host.spawn(&["start-from-disk", "vm1"]);
    host.wait(|| host.get("vm") == "creating");
    host.wait(|| host.get("sleeps").lines().count() > 3);
    signal_group(&child, libc::SIGINT);
    end(child);
    assert_eq!(host.places(), ["discarding-saved"]);
    host.set("vm", "paused");
    host.check("resume", 0, "discarding-saved has the name");
    assert_eq!(host.places(), ["old-saved"]);
}

/// Somebody has given one of the names by hand. The script cannot know which data are the right ones.
#[test]
fn saved_data_with_two_names() {
    for name in ["saved", "restored"] {
        for other in ["", "saved", "restored"] {
            for keep in [false, true] {
                let host = Host::new();
                host.start_vm();
                host.check("save", 0, "");
                let discarding = format!("discarding-{name}");
                host.put(&discarding, "state", false);
                if name == "restored" {
                    fs::rename(host.file("saved"), host.file(name)).unwrap();
                }
                if !other.is_empty() && other != name {
                    host.put(other, "state", false);
                }
                let before = host.all();
                let text =
                    format!("/vm1/{discarding}, so nothing was changed. TiVisor cannot know");
                for command in ["continue", "start-from-disk", "continue"] {
                    host.check(command, 1, &text);
                    assert_eq!(host.all(), before, "{command} {name} {other}");
                    assert!(!host.claims_a_rollback());
                }
                host.check("save", 1, "so nothing was saved now");
                assert_eq!(host.all(), before, "{name} {other}");
                if !other.is_empty() {
                    continue;
                }
                // As the documentation says.
                let aside = if keep { &discarding } else { name };
                fs::rename(host.file(aside), host.file("old-20260101-000000-saved")).unwrap();
                if keep {
                    host.check("continue", 0, "the saved VM is back");
                } else {
                    host.check("start-from-disk", 0, "has started from its disk");
                }
                assert!(!host.is_corrupted());
            }
        }
    }
}

/// The VM has run with `restored`, and was saved again. Only the new data can get their name back.
#[test]
fn a_start_from_the_disk_with_older_data() {
    let host = Host::new();
    host.start_vm();
    host.check("save", 0, "");
    host.start_restore_by_hand();
    host.check("save", 0, "");
    assert_eq!(host.places(), ["restored", "saved"]);
    host.set("start", "1");
    host.check("start-from-disk", 1, "the guest has not run");
    assert_eq!(host.places(), ["old-restored", "saved"]);
    host.set("start", "runs");
    host.check("continue", 0, "the saved VM is back");
    assert!(!host.is_corrupted());
}

/// With another claim, the record would accept the saved VM after the guest has run.
#[test]
fn settings_with_another_claim() {
    for name in ["saved", "restored", "discarding-saved"] {
        for claim in [
            "TIVISOR_CLAIM=rolled-back",
            "TIVISOR_CLAIM=",
            "TIVISOR_CLAIM=continues-not",
            "TIVISOR_CLAIM=continues TIVISOR_CLAIM=rolled-back",
            "\"TIVISOR_CLAIM=continues --time real\"",
        ] {
            let host = Host::new();
            host.start_vm();
            host.check("save", 0, "");
            if name == "restored" {
                host.set("start", "3");
                host.start_restore_by_hand();
                host.set("start", "runs");
            }
            if name == "discarding-saved" {
                fs::rename(host.file("saved"), host.file(name)).unwrap();
            }
            host.set("claim", claim);
            let before = host.all();
            let text = "the settings of the VM contain TIVISOR_CLAIM with another value than continues, so nothing was changed";
            host.check("continue", 1, text);
            assert_eq!(host.all(), before, "{claim}");
            host.set("claim", "TIVISOR_CLAIM=continues");
            host.check("continue", 0, "the saved VM is back");
        }
    }
    // The service does not use the settings for this.
    let unit = format!(
        "{}/../../examples/systemd/tivisor-launch-restore@.service",
        env!("CARGO_MANIFEST_DIR")
    );
    let unit = fs::read_to_string(unit).unwrap();
    assert!(unit.contains("--ownership-claim continues\n") && !unit.contains("TIVISOR_CLAIM"));
}

/// A guest that has run with the saved VM, whose name is `saved` again after another `continue`.
#[test]
fn a_save_after_the_record_has_refused_it() {
    let host = Host::new();
    host.start_vm();
    host.check("save", 0, "");
    host.set("start", "ran-3");
    host.check("continue", 1, "");
    host.set("start", "runs");
    host.check("continue", 1, "saved is as before");
    let before = host.all();
    host.check("save", 1, "there is a saved VM already");
    assert_eq!(host.all(), before);
}

/// A save that was killed before it could save anything.
#[test]
fn an_empty_directory() {
    let host = Host::new();
    host.start_vm();
    fs::create_dir(host.file("saved")).unwrap();
    host.check("save", 0, "is saved");
    host.check("continue", 0, "the saved VM is back");
    fs::create_dir(host.file("saved")).unwrap();
    host.check("resume", 0, "");
    fs::create_dir(host.file("saved")).unwrap();
    host.check("start-from-disk", 0, "runs already");
    assert_eq!(host.places(), ["old-restored"]);
    assert!(!host.is_corrupted());
}

/// The second service names the first one in its settings, and both have the same limits.
#[test]
fn both_services_have_the_same_settings() {
    let read = |name: &str| {
        let path = format!(
            "{}/../../examples/systemd/{name}@.service",
            env!("CARGO_MANIFEST_DIR")
        );
        let text = fs::read_to_string(path).unwrap();
        let service = text.split_once("[Service]\n").unwrap().1;
        // Each one on its own: they could both be wrong in the same way. The first two are one setting, and
        // the time to stop must be enough for a guest and for a VM that waits for a reset.
        let lines = service
            .lines()
            .map(|line| line.trim().trim_end_matches(" \\"));
        let lines = lines.collect::<Vec<_>>();
        for line in [
            "--failure-timeout=${TIVISOR_FAILURE_TIMEOUT}",
            "Environment=TIVISOR_FAILURE_TIMEOUT=600",
            "TimeoutStopSec=300",
        ] {
            let count = lines.iter().filter(|other| **other == line).count();
            assert_eq!(count, 1, "{name}: {line}");
        }
        let service = service.split("\n[Install]").next().unwrap();
        let mut is_command = false;
        let lines = service.lines().filter(|line| {
            let is_part = is_command;
            is_command = (is_part || line.starts_with("Exec")) && line.ends_with('\\');
            !is_part
                && !line.starts_with("Exec")
                && !line.starts_with("EnvironmentFile=")
                && !line.starts_with("Environment=TIVISOR_CLAIM=")
                && !line.starts_with('#')
                && !line.is_empty()
        });
        lines.map(String::from).collect::<Vec<_>>()
    };
    let normal = read("tivisor-launch");
    assert!(normal.len() > 30);
    assert_eq!(normal, read("tivisor-launch-restore"));
}
