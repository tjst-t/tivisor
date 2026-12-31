//! The VMs of `tivisor-launch@.service`, which keep their UEFI variables.

use std::fs;

// The same tests for another kind of VMs, which differ in these constants.
#[allow(clippy::duplicate_mod)]
#[path = "commands.rs"]
mod commands;
use commands::Host;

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
        let service = service.split("\n[Install]").next().unwrap();
        let mut is_command = false;
        let lines = service.lines().filter(|line| {
            let is_part = is_command;
            is_command = (is_part || line.starts_with("Exec")) && line.ends_with('\\');
            !is_part
                && !line.starts_with("Exec")
                && !line.starts_with("EnvironmentFile=")
                && !line.starts_with('#')
                && !line.is_empty()
        });
        lines.map(String::from).collect::<Vec<_>>()
    };
    let normal = read("tivisor-launch");
    assert!(normal.len() > 30);
    assert_eq!(normal, read("tivisor-launch-restore"));
}
