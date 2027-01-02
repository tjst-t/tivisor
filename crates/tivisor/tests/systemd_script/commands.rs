//! The tests for both kinds of VMs. The parent module says which kind this is about.

use std::ffi::CString;
use std::fs::{self, File};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use super::{DISK, EXTRA_CALLS, KEEPS_VARIABLES, NORMAL, OPERATOR, RESTORE, USERS};
use crate::directory::Directory;

const EXAMPLES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../examples/systemd");

/// What the script uses, instead of the real programs. It has the name of each of them, and @ROOT@
/// is the directory of the test.
///
/// Each call counts, except for those that only read. The file `kill` has the number of the call
/// that kills the script and everything it has started, before or after the call has its effect.
///
/// The file `log` has what they were asked to do, and `wrong` what the script must never do.
///
/// The file `record` is the ownership record of the VM, if it has one: `saved`, or `used`.
const PROGRAMS: &str = r##"#!/bin/sh
set -eu
root=@ROOT@
name=${0##*/}
PATH=/usr/sbin:/usr/bin:/sbin:/bin
here=$PWD
cd "$root"

die() {
    kill -9 0
}
count=
begin() {
    count=$(($(cat calls) + 1))
    echo $count >calls
    [ "$(cat kill)" != "$count before" ] || die
}
end() {
    [ "$(cat kill)" != "$count after" ] || die
}
get() {
    cat "units/$1.$2" 2>/dev/null || true
}
set_unit() {
    echo "$2" >"units/$1.ActiveState"
    echo "$3" >"units/$1.Result"
    echo "$4" >"units/$1.ExecMainStatus"
}
has_record() {
    [ -e record ]
}
# The guest runs, and changes its disk.
run_guest() {
    ! has_record || echo used >record
    echo running >vm
    echo $(($(cat disk) + 1)) >disk
}
end_vm() {
    rm -rf vm run/vm1
    for one in @NORMAL@ @RESTORE@; do
        rm -rf "run-${one%%@*}"
        [ "$(get $one ActiveState)" != active ] || set_unit $one inactive success 0
    done
}
# The conditions in the real unit.
is_accepted() {
    file=@EXAMPLES@/${1%%@*}@.service
    # At least one of the lines with `|` has to be true.
    any=none
    sed "s,%n,$1.service,; s,%i,vm1,g; s,%t/tivisor/,run/,; s,%t/,run-,; s,/run/tivisor-vm/,locks/,; s,/var/lib/tivisor,vms,; s,/etc/systemd/system,etc," "$file" >conditions
    while IFS='=' read -r key value; do
        rest=${value#|}
        path=${rest#!}
        case $key in
        AssertPathExists) test=-e ;;
        AssertPathExistsGlob) test=-e; set -- $path; path=$1 ;;
        AssertPathIsSymbolicLink) test=-L ;;
        Assert*) echo "unknown: $key" >>wrong ;;
        *) continue ;;
        esac
        if [ $test "$path" ]; then is=yes; else is=no; fi
        case $rest in !*) wanted=no ;; *) wanted=yes ;; esac
        if [ "$rest" != "$value" ]; then
            [ $any = yes ] || any=no
            [ $is != $wanted ] || any=yes
        else
            [ $is = $wanted ] || return 1
        fi
    done <conditions
    [ $any != no ]
}
start() {
    unit=$1
    code=0
    [ "$(get "$unit" ActiveState)" != active ] || return 0
    is_accepted "$unit" || { echo "Assertion failed for $unit" >&2; return 1; }
    echo "$(cat calls)" >"units/$unit.InvocationID"
    result=$(cat start)
    [ "$unit" = @NORMAL@ ] || [ "$result" = not-renamed ] || mv -T vms/vm1/saved vms/vm1/restored
    [ ! -e locks/vm1.from-disk ] || has_record || echo "a claim without a record" >>wrong
    # What the record refuses.
    if has_record && [ "$result" = runs ]; then
        if [ "$unit" != @NORMAL@ ]; then
            [ "$(cat record)" = saved ] || result=1
        elif [ -e locks/vm1.from-disk ]; then
            claim="TIVISOR_OWNERSHIP=--ownership $root/vms/vm1/ownership --ownership-claim rolled-back"
            [ @KEEPS@ = no ] || claim=TIVISOR_CLAIM=discards-saved
            echo "$claim" |
                cmp - locks/vm1.from-disk || result=2
        elif [ "$(cat record)" = saved ]; then
            result=1
        fi
    fi
    case $result in
    runs | ends | ran-*)
        [ "$unit" = @NORMAL@ ] || [ "$(cat vms/vm1/restored/state)" = "$(cat disk)" ] || touch corrupted
        set_unit "$unit" active success 0
        # Only one kind has the second one.
        mkdir -p run/vm1 "run-${unit%%@*}/vm1"
        run_guest
        [ ! -e starts ] || mv -T starts vm
        [ "$result" = runs ] || end_vm
        # As systemd does with a service that has ended without an error.
        [ "$result" != ends ] || rm "units/$unit."*
        # The guest has run, and then the VM has ended with this exit code.
        case $result in ran-*) end_vm; set_unit "$unit" failed exit-code "${result#ran-}" ;; esac
        ;;
    killed) set_unit "$unit" failed signal 9 ;;
    # An error before the start of the main process.
    not-renamed) set_unit "$unit" failed exit-code 0 ;;
    # For example, a directory is missing.
    not-started) set_unit "$unit" failed exit-code 0; echo "Job for $unit failed" >&2; code=1 ;;
    # systemd still ends it.
    not-ended) set_unit "$unit" deactivating exit-code 1; code=1 ;;
    *) set_unit "$unit" failed exit-code "$result" ;;
    esac
    # For systemd, it has ended.
    [ ! -e hangs ] || { rm hangs; mkdir -p cgroup/vm1; echo "populated 1" >cgroup/vm1/cgroup.events
        echo /vm1 >"units/$unit.ControlGroup"; }
    return $code
}

case $name in
systemctl)
    case $1 in
    show)
        # The call with this number gets no answer.
        if [ -e no-answer ]; then
            left=$(($(cat no-answer) - 1))
            echo $left >no-answer
            [ $left -ne 0 ] || { rm no-answer; echo "no connection" >&2; exit 1; }
        fi
        case $2 in
        --property=Environment)
            if [ @KEEPS@ = yes ]; then
                # Its settings do not decide about the record.
                echo "\"TIVISOR_BOTH=--disk disk.raw\" $(cat claim 2>/dev/null)"
            elif has_record; then
                echo "TIVISOR_OWNERSHIP=--ownership DIR --ownership-claim continues"
            else
                echo "TIVISOR_OWNERSHIP="
            fi
            ;;
        --property=ActiveState) [ -s "units/$4.ActiveState" ] || echo inactive ;;
        esac
        get "$4" "${2#--property=}"
        ;;
    start)
        begin
        [ ! -e signal-start ] || { rm signal-start; kill -INT 0; }
        code=0
        start "$2" || code=$?
        end
        exit $code
        ;;
    disable | daemon-reload)
        begin
        echo "systemctl $*" >>log
        end
        ;;
    esac
    ;;
tivisor)
    # Only this command gets the lock, and cannot write to its file.
    if [ -e /proc/self/fd/9 ]; then has_lock=yes; else has_lock=no; fi
    if [ "$1" = save ]; then wants_lock=yes; else wants_lock=no; fi
    [ $has_lock = $wants_lock ] || echo "lock for $1: $has_lock" >>wrong
    ! (echo >&9) 2>/dev/null || echo "$1 can write to the lock" >>wrong
    case $1 in
    status)
        [ -e vm ] || exit 1
        read -r state activity <vm || true
        [ "$state" != silent ] || exit 1
        echo "State:          $state"
        [ -z "$activity" ] || echo "Activity:       $activity"
        [ ! -e reasons ] || echo "Paused by:      $(cat reasons)"
        echo "Error:          Error: State: running"
        ;;
    save)
        [ -e vm ] || { echo "tivisor: there is no VM" >&2; exit 1; }
        begin
        state=$(cat vm)
        echo paused >vm
        directory=$4
        # For the other kind, the script has created it, because this user cannot do that.
        if [ @KEEPS@ = yes ]; then
            [ "$(stat -c %a "$directory")" = 700 ] || echo "the mode of $directory" >>wrong
            rmdir "$directory"
        fi
        mkdir "$directory"
        cp disk "$directory/ram.partial"
        cp disk "$directory/state.partial"
        end
        [ ! -e block ] || { touch blocked; while [ -e block ]; do sleep 0.01; done; }
        code=$(cat save)
        case $code in
        0 | 3 | 4) ;;
        *)
            echo "$state" >vm
            rm "$directory/ram.partial" "$directory/state.partial"
            exit "$code"
            ;;
        esac
        begin
        mv -T "$directory/ram.partial" "$directory/ram"
        end
        begin
        [ "$code" != 4 ] || exit 4
        mv -T "$directory/state.partial" "$directory/state"
        end
        [ "$code" = 0 ] || exit "$code"
        begin
        ! has_record || echo saved >record
        # The process of the VM can need a moment more than this command. It does not have its lock.
        if [ -e stays ]; then
            # The service, or only its directory.
            [ ! -s stays ] || { end_vm; mkdir -p run/vm1; }
        elif [ -e slow ]; then (/usr/bin/sleep 0.3; end_vm) >/dev/null 2>&1 9>&- & else end_vm; fi
        end
        ;;
    resume)
        case $(cat vm) in running | paused) begin ;; *) exit 1 ;; esac
        echo "resume${4+ $4}" >>log
        # Each way only ends its own reason for the pause.
        case "${4-} $(cat reasons 2>/dev/null)" in
        "--retry-disks operator"*) echo operator >reasons; exit 3 ;;
        " "*disk_error) exit 1 ;;
        *) rm -f reasons ;;
        esac
        run_guest
        end
        ;;
    ownership)
        [ @KEEPS@ = yes ] || echo "tivisor $*" >>wrong
        [ "$2 $4 $5" = "create --variables GENERATION" ] || exit 2
        mkdir "$3"
        : >"$3/record"
        echo used >record
        echo "ownership create" >>log
        ;;
    *) echo "tivisor $*, $LC_ALL" ;;
    esac
    ;;
tivisor-variables)
    [ ! -e /proc/self/fd/9 ] || echo "lock for $name" >>wrong
    [ "$1 $3 $4" = "create --template none" ] && [ -d "$2" ] || exit 2
    echo "variables create" >>log
    [ ! -e no-store ] || exit 1
    echo GENERATION
    ;;
setpriv)
    user=@OPERATOR@
    [ "${7##*/}" != tivisor-variables ] || user=tivars-vm1
    [ "$1 $2 $3 $4 $5 $6" = "--reuid $user --regid $user --init-groups --" ] || exit 99
    shift 6
    exec "$@"
    ;;
mv | sync)
    begin
    echo "$name $*" >>log
    [ $name = sync ] || [ ! -e signal ] || { rm signal; kill -INT 0; }
    # Somebody else creates the new name just before.
    [ $name = sync ] || [ ! -e race ] || { rm race; mkdir "$here/$3"; }
    (cd "$here" && "/usr/bin/$name" "$@")
    end
    ;;
id) [ "$1" = -u ] || [ -e "users/$1" ] || exit 1; echo 0 ;;
useradd)
    [ ! -e block ] || { touch blocked; while [ -e block ]; do sleep 0.01; done; }
    for last in "$@"; do :; done
    mkdir "users/$last"
    [ "$(cat stops-after)" != "$last" ] || die
    ;;
userdel)
    begin
    rmdir "users/$1"
    end
    ;;
date) if [ -e now ]; then cat now; else /usr/bin/date "$@"; fi ;;
sleep)
    echo sleep >>sleeps
    rm -f now
    # The last process ends, and with it the group.
    [ ! -e ends-soon ] || rm -rf cgroup/vm1 ends-soon units/*.ControlGroup
    /usr/bin/sleep 0.01
    ;;
chown | journalctl)
    [ @KEEPS@ = no ] || [ $name != chown ] || begin
    # The user of the VM is faster than the script.
    [ ! -e link ] || ln -s "$root/outside" vms/vm1/vm
    echo "$name $*" >>log
    [ @KEEPS@ = no ] || [ $name != chown ] || end
    ;;
esac
"##;

pub(super) struct Host(Directory);

pub(super) struct Done {
    pub(super) code: Option<i32>,
    pub(super) text: String,
}

fn create_arguments() -> Vec<&'static str> {
    let mut arguments = vec!["create", "vm1", "source"];
    if KEEPS_VARIABLES {
        arguments.push("--variables");
    }
    arguments
}

impl Host {
    /// With the VM `vm1`, which does not run.
    pub(super) fn new() -> Self {
        let host = Self::without_vm();
        fs::write(host.path("source"), "disk").unwrap();
        let done = host.create();
        assert_eq!(done.code, Some(0), "{}", done.text);
        assert!(done.text.contains("the VM vm1 is ready\n"), "{}", done.text);
        fs::write(host.path("calls"), "0").unwrap();
        host
    }

    pub(super) fn without_vm() -> Self {
        let host = Self(Directory::new_in(&std::env::temp_dir()));
        let root = host.0.0.to_str().unwrap();
        for directory in ["bin", "etc", "units", "users", "cgroup"] {
            fs::create_dir(host.path(directory)).unwrap();
        }
        for (file, text) in [
            ("calls", "0"),
            ("kill", ""),
            ("stops-after", ""),
            ("disk", "0"),
            ("start", "runs"),
            ("save", "0"),
            ("cgroup/cgroup.controllers", ""),
        ] {
            fs::write(host.path(file), text).unwrap();
        }
        let mut script = fs::read_to_string(format!("{EXAMPLES}/tivisor-vm")).unwrap();
        for (real, test) in [
            ("vms=/var/lib/tivisor\n", format!("vms={root}/vms\n")),
            ("runs=/run/tivisor\n", format!("runs={root}/run\n")),
            ("locks=/run/tivisor-vm\n", format!("locks={root}/locks\n")),
            (
                "cgroups=/sys/fs/cgroup\n",
                format!("cgroups={root}/cgroup\n"),
            ),
            ("units=/etc/systemd/system\n", format!("units={root}/etc\n")),
            (
                "\ntivisor=/usr/local/bin/tivisor\n",
                format!("\ntivisor={root}/bin/tivisor\n"),
            ),
            (
                "\ntemplate=/usr/local/share/tivisor/vm.conf\n",
                format!("\ntemplate={EXAMPLES}/vm.conf\n"),
            ),
            (
                "launch=/usr/local/bin/tivisor-launch\n",
                format!("launch={root}/bin/tivisor-launch\n"),
            ),
            (
                "\nvariables=/usr/local/bin/tivisor-variables\n",
                format!("\nvariables={root}/bin/tivisor-variables\n"),
            ),
            (
                "variables_template=/usr/local/share/tivisor/vm-variables.conf\n",
                format!("variables_template={EXAMPLES}/vm-variables.conf\n"),
            ),
            (" PATH=/usr/sbin:", format!(" PATH={root}/bin:/usr/sbin:")),
        ] {
            assert_eq!(script.matches(real).count(), 1, "{real}");
            script = script.replace(real, &test);
        }
        fs::write(host.path("script"), script).unwrap();
        let programs = PROGRAMS
            .replace("@ROOT@", root)
            .replace("@EXAMPLES@", EXAMPLES)
            .replace("@NORMAL@", NORMAL)
            .replace("@RESTORE@", RESTORE)
            .replace("@OPERATOR@", OPERATOR)
            .replace("@KEEPS@", if KEEPS_VARIABLES { "yes" } else { "no" });
        // Another process writes the file. If this one did, a program that another thread starts at the
        // same time could inherit the descriptor, and Linux does not run a file that is open for writing.
        host.set("programs", &programs);
        let status = Command::new("install")
            .args(["-m", "755", "programs", "bin/systemctl"])
            .current_dir(root)
            .status()
            .unwrap();
        assert!(status.success());
        for name in [
            "tivisor",
            "tivisor-launch",
            "tivisor-variables",
            "setpriv",
            "mv",
            "sync",
            "id",
            "useradd",
            "userdel",
            "date",
            "sleep",
            "chown",
            "journalctl",
        ] {
            symlink("systemctl", host.path(&format!("bin/{name}"))).unwrap();
        }
        host
    }

    pub(super) fn create(&self) -> Done {
        self.run(&create_arguments())
    }

    /// Whether a user of the VM exists.
    pub(super) fn has_user(&self) -> bool {
        fs::read_dir(self.path("users")).unwrap().next().is_some()
    }

    pub(super) fn path(&self, name: &str) -> PathBuf {
        self.0.0.join(name)
    }

    /// A file of the VM.
    pub(super) fn file(&self, name: &str) -> PathBuf {
        self.path("vms/vm1").join(name)
    }

    pub(super) fn set(&self, name: &str, text: &str) {
        fs::write(self.path(name), text).unwrap();
    }

    /// The settings have a record, and it exists.
    fn use_record(&self) {
        // This kind always has one.
        if KEEPS_VARIABLES {
            return;
        }
        self.set("record", "used");
        fs::create_dir(self.file("ownership")).unwrap();
        fs::write(self.file("ownership/record"), "").unwrap();
    }

    pub(super) fn get(&self, name: &str) -> String {
        fs::read_to_string(self.path(name))
            .unwrap_or_default()
            .trim()
            .into()
    }

    /// The script waits a second so many times, which takes less here. On a busy computer, it can
    /// still take long, so only each of them has a limit.
    #[track_caller]
    fn wait_for_sleeps(&self, count: usize) {
        let all = || self.get("sleeps").lines().count();
        let end = all() + count;
        while all() < end {
            let before = all();
            self.wait(|| all() > before);
        }
    }

    /// In a process group of its own, which includes everything that it starts.
    pub(super) fn spawn(&self, arguments: &[&str]) -> Child {
        Command::new("sh")
            .arg("script")
            .args(arguments)
            .current_dir(&self.0.0)
            .env("LC_ALL", "C.UTF-8")
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    pub(super) fn run(&self, arguments: &[&str]) -> Done {
        let done = end(self.spawn(arguments));
        assert_eq!(self.get("wrong"), "", "{arguments:?}: {}", done.text);
        done
    }

    /// Runs the command, and returns what it has asked for, with `TIME` instead of the times.
    #[track_caller]
    fn log(&self, arguments: &[&str]) -> Vec<String> {
        self.set("log", "");
        let done = self.run(arguments);
        assert_eq!(done.code, Some(0), "{arguments:?}: {}", done.text);
        let root = format!("{}/", self.0.0.display());
        let without_time = |text: &str| {
            let mut parts: Vec<_> = text.split('-').collect();
            let is_time =
                |part: &&str| part.len() >= 6 && part.bytes().all(|byte| byte.is_ascii_digit());
            if let Some(at) = parts.iter().position(is_time) {
                parts.splice(at..at + 2, ["TIME"]);
            }
            parts.join("-")
        };
        self.get("log")
            .replace(&root, "")
            .lines()
            .map(|line| {
                line.split('/')
                    .map(without_time)
                    .collect::<Vec<_>>()
                    .join("/")
            })
            .collect()
    }

    fn mode(&self, name: &str) -> u32 {
        fs::metadata(self.path(name)).unwrap().mode() & 0o7777
    }

    /// Runs the command, which must have this exit code and print this text.
    #[track_caller]
    pub(super) fn check(&self, command: &str, code: i32, text: &str) {
        let done = self.run(&[command, "vm1"]);
        assert_eq!(done.code, Some(code), "{command}: {}", done.text);
        assert!(done.text.contains(text), "{command}: {}", done.text);
    }

    #[track_caller]
    pub(super) fn wait(&self, condition: impl Fn() -> bool) {
        let start = Instant::now();
        while !condition() {
            assert!(
                start.elapsed() < Duration::from_secs(60),
                "it does not happen"
            );
            thread::sleep(Duration::from_millis(2));
        }
    }

    /// The files of all saved data with their numbers, wherever they are now.
    pub(super) fn data(&self) -> Vec<String> {
        let mut found = Vec::new();
        for directory in fs::read_dir(self.path("vms/vm1")).unwrap() {
            let directory = directory.unwrap().path();
            for name in ["ram", "state"] {
                for path in [name.into(), format!("{name}.partial")] {
                    if let Ok(number) = fs::read_to_string(directory.join(path)) {
                        found.push(format!("{name} {}", number.trim()));
                    }
                }
            }
        }
        found.sort();
        found
    }

    /// The names of the directories with saved data, without their times.
    pub(super) fn places(&self) -> Vec<String> {
        let mut found: Vec<_> = fs::read_dir(self.path("vms/vm1"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| {
                let others = ["vm", "disk.raw", "disks", "ownership", "variables"];
                !others.contains(&name.as_str())
            })
            .map(|name| match name.rsplit_once('-') {
                Some((_, kind)) if name.starts_with("old-") => format!("old-{kind}"),
                _ => name,
            })
            .collect();
        found.sort();
        found
    }

    /// Everything that a command could change, but not the lock.
    pub(super) fn all(&self) -> Vec<(PathBuf, String)> {
        fn add(path: &Path, found: &mut Vec<(PathBuf, String)>) {
            for entry in fs::read_dir(path).unwrap() {
                let path = entry.unwrap().path();
                let kind = path.symlink_metadata().unwrap();
                if kind.is_dir() {
                    found.push((path.clone(), String::new()));
                    add(&path, found);
                } else {
                    // To open a pipe would wait for a writer.
                    let content = match kind.is_file() || kind.is_symlink() {
                        true => fs::read(&path).unwrap_or_default(),
                        false => Vec::new(),
                    };
                    found.push((path, String::from_utf8_lossy(&content).into()));
                }
            }
        }
        let mut found = Vec::new();
        for name in ["vms", "etc", "units", "run"] {
            if self.path(name).exists() {
                add(&self.path(name), &mut found);
            }
        }
        found.push((self.path("vm"), self.get("vm")));
        found.sort();
        found
    }

    pub(super) fn start_vm(&self) {
        let status = Command::new(self.path("bin/systemctl"))
            .args(["start", NORMAL])
            .status()
            .unwrap();
        assert!(status.success());
    }

    /// Ends the VM as a crash does.
    pub(super) fn crash_vm(&self) {
        let _ = fs::remove_file(self.path("vm"));
        let _ = fs::remove_dir_all(self.path("run/vm1"));
        for unit in [NORMAL, RESTORE] {
            let name = unit.split('@').next().unwrap();
            let _ = fs::remove_dir_all(self.path(&format!("run-{name}")));
        }
        for unit in [NORMAL, RESTORE] {
            let state = self.get(&format!("units/{unit}.ActiveState"));
            if state == "active" || state == "deactivating" {
                self.set(&format!("units/{unit}.ActiveState"), "failed");
                self.set(&format!("units/{unit}.Result"), "signal");
            }
        }
    }

    /// Whether the next start would give up saved data.
    pub(super) fn claims_a_rollback(&self) -> bool {
        self.path("locks/vm1.from-disk").exists()
    }

    pub(super) fn is_corrupted(&self) -> bool {
        self.path("corrupted").exists()
    }

    pub(super) fn active(&self) -> Vec<&'static str> {
        [NORMAL, RESTORE]
            .into_iter()
            .filter(|unit| self.get(&format!("units/{unit}.ActiveState")) == "active")
            .collect()
    }
}

pub(super) fn signal_group(child: &Child, signal: libc::c_int) {
    // SAFETY: this has no pointers, and the group exists because nobody has waited for the child.
    assert_eq!(
        unsafe { libc::kill(-(child.id() as libc::pid_t), signal) },
        0
    );
}

pub(super) fn end(mut child: Child) -> Done {
    // A command that waits forever must not stop all tests, or stay when they have ended.
    let limit = Instant::now() + Duration::from_secs(120);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() > limit {
            signal_group(&child, libc::SIGKILL);
            panic!("the command has not ended");
        }
        thread::sleep(Duration::from_millis(2));
    }
    let Output {
        status,
        stdout,
        stderr,
    } = child.wait_with_output().unwrap();
    Done {
        code: status.code(),
        text: [stdout, stderr]
            .map(|text| String::from_utf8(text).unwrap())
            .concat(),
    }
}

#[test]
fn save_continue_and_start_from_the_disk() {
    let host = Host::new();
    host.check(
        "continue",
        1,
        "there is no complete saved VM, so nothing was changed",
    );
    host.check("save", 1, "tivisor save has ended with exit code 1");
    assert!(host.places().is_empty());

    host.check("start-from-disk", 0, "the VM vm1 has started from its disk");
    host.check("start-from-disk", 0, "the VM vm1 runs already");
    host.check(
        "continue",
        1,
        &format!("the VM is in the service {NORMAL}, so nothing was changed"),
    );
    host.check("save", 0, "the VM vm1 is saved, and its service has ended");
    assert_eq!(host.places(), ["saved"]);
    host.check("save", SAVED_ALREADY.0, SAVED_ALREADY.1);
    host.check(
        "continue",
        0,
        &format!("the saved VM is back, in the service {RESTORE}. It is running"),
    );
    host.check("continue", 0, "the saved VM is back");
    assert_eq!(host.places(), ["old-restored"]);
    host.set("slow", "");
    host.check("save", 0, "the VM vm1 is saved");
    assert!(host.active().is_empty());
    host.check("start-from-disk", 0, "the VM vm1 has started from its disk");
    assert_eq!(host.places(), ["old-restored", "old-saved"]);
    assert_eq!(host.active(), [NORMAL]);
    assert!(!host.is_corrupted());
}

/// Finding 1 of #283: the old data must not become the state of a VM that has run on.
#[test]
fn a_vm_that_is_newer_than_its_saved_data() {
    for unit in [NORMAL, RESTORE] {
        let host = Host::new();
        host.start_vm();
        if unit == RESTORE {
            host.check("save", 0, "");
            host.check("continue", 0, "");
        }
        // Killed after the files are complete, before the VM ends.
        let calls: u32 = host.get("calls").parse().unwrap();
        host.set("kill", &format!("{} after", calls + 3 + EXTRA_CALLS));
        assert_eq!(host.run(&["save", "vm1"]).code, None);
        host.set("kill", "");
        assert!(host.file("saved/state").exists());
        assert_eq!(host.get("vm"), "paused");
        let old = host.data();

        for state in ["paused", "running"] {
            host.set("vm", state);
            let before = host.all();
            host.check("continue", 1, &format!("the VM is {state}, and "));
            host.check(
                "continue",
                1,
                "/saved is perhaps older than it, so nothing was changed",
            );
            assert_eq!(host.all(), before);
        }
        host.set("disk", "77");

        if unit == NORMAL {
            host.check("save", 0, "the VM vm1 is saved");
            assert_eq!(host.places(), ["old-saved", "saved"]);
            host.check("continue", 0, "the saved VM is back");
        } else {
            host.check("start-from-disk", 0, "the VM vm1 runs already");
            assert!(!host.places().contains(&"saved".to_owned()));
            assert_eq!(host.active(), [unit]);
            host.crash_vm();
            host.check("continue", 1, "there is no complete saved VM");
        }
        assert!(old.iter().all(|data| host.data().contains(data)));
        assert!(!host.is_corrupted());
    }
}

/// A user lets the VM run on after a save that was killed, and it ends later.
#[test]
fn a_vm_that_was_resumed() {
    let host = Host::new();
    host.start_vm();
    host.check("resume", 0, "");
    host.set(
        "kill",
        &format!(
            "{} after",
            host.get("calls").parse::<u32>().unwrap() + 3 + EXTRA_CALLS
        ),
    );
    assert_eq!(host.run(&["save", "vm1"]).code, None);
    host.set("kill", "");
    host.check("resume", 0, "It uses as much space as before");
    assert_eq!(host.get("vm"), "running");
    assert_eq!(host.places(), ["old-saved"]);
    host.crash_vm();
    host.check("continue", 1, "there is no complete saved VM");
    host.check("start-from-disk", 0, "");
    // Without a VM, the data can be the newest.
    host.check("save", 0, "");
    let before = host.all();
    host.check("resume", 1, "");
    assert_eq!(host.all(), before);
    host.check("continue", 0, "the saved VM is back");
    assert!(!host.is_corrupted());
}

/// Finding 2 of #283: the files can be the only copy of the memory of the guest.
#[test]
fn a_save_without_the_last_names() {
    for calls in [1, 2] {
        let host = Host::new();
        host.start_vm();
        let before: u32 = host.get("calls").parse().unwrap();
        host.set("kill", &format!("{} after", before + calls + EXTRA_CALLS));
        assert_eq!(host.run(&["save", "vm1"]).code, None);
        host.set("kill", "");
        // The VM is paused, and ends without having run again.
        host.crash_vm();

        let before = host.all();
        host.check(
            "continue",
            1,
            "are perhaps complete, and then only they have the memory",
        );
        host.check("save", 1, "exists already, so nothing was saved now");
        assert_eq!(host.all(), before);

        // As docs/save-restore.md describes.
        for name in ["ram", "state"] {
            let _ = fs::rename(
                host.file(&format!("saved/{name}.partial")),
                host.file(&format!("saved/{name}")),
            );
        }
        if KEEPS_VARIABLES {
            // The record does not know that these data are complete, so the guest starts from its disk.
            host.check("continue", 1, "the guest has not run this time");
            host.check("start-from-disk", 0, "has started from its disk");
        } else {
            host.check("continue", 0, "the saved VM is back");
        }
        assert!(!host.is_corrupted());
    }
}

/// Finding 3 of #283: the second save must not touch the data of the first one.
#[test]
fn only_one_command_at_a_time() {
    let host = Host::new();
    host.start_vm();
    for is_killed in [false, true] {
        host.set("block", "");
        let mut first = host.spawn(&["save", "vm1"]);
        host.wait(|| host.path("blocked").exists());
        let before = host.all();
        let first = if is_killed {
            // Only the script. `tivisor save` goes on, and still has the lock.
            first.kill().unwrap();
            assert_eq!(first.wait().unwrap().signal(), Some(libc::SIGKILL));
            None
        } else {
            Some(first)
        };
        let is_refused = || {
            for command in ["save", "continue", "start-from-disk", "remove", "resume"] {
                host.check(
                    command,
                    1,
                    "another tivisor-vm works on the VM vm1 just now, so nothing was changed",
                );
            }
        };
        is_refused();
        // The other command can be creating a VM of another kind just now, so nothing may look at the
        // settings before.
        let other = if KEEPS_VARIABLES {
            "tivisor@vm1"
        } else {
            "tivisor-launch@vm1"
        };
        let other = host.path(&format!("etc/{other}.service.d"));
        fs::create_dir(&other).unwrap();
        is_refused();
        fs::remove_dir(&other).unwrap();
        assert_eq!(host.all(), before);
        fs::remove_file(host.path("block")).unwrap();
        fs::remove_file(host.path("blocked")).unwrap();
        if let Some(first) = first {
            let done = end(first);
            assert_eq!(done.code, Some(0), "{}", done.text);
        } else {
            host.wait(|| !host.path("run/vm1").exists());
        }
        assert_eq!(fs::read_dir(host.file("saved")).unwrap().count(), 2);
        // The program that had the lock can still need a moment.
        host.wait(|| host.run(&["continue", "vm1"]).code == Some(0));
    }
    assert!(!host.is_corrupted());
}

#[test]
fn signals_during_a_save() {
    for signal in [libc::SIGINT, libc::SIGHUP, libc::SIGTERM] {
        let host = Host::new();
        host.start_vm();
        host.set("block", "");
        let child = host.spawn(&["save", "vm1"]);
        host.wait(|| host.path("blocked").exists());
        signal_group(&child, signal);
        // The imitation dies at once and leaves its files. The script still cleans up.
        let done = end(child);
        assert_eq!(done.code, Some(1), "{}", done.text);
        let code = 128 + signal;
        assert!(
            done.text.contains(&format!("exit code {code}")),
            "{}",
            done.text
        );
        assert_eq!(host.places(), ["old-saved"]);
        assert_eq!(host.data().len(), 2);
    }
}

/// A second Ctrl-C, while the script moves the data that nobody may use.
#[test]
fn a_signal_after_a_save_that_failed() {
    let host = Host::new();
    host.start_vm();
    host.set("save", "3");
    host.set("signal", "");
    let done = host.run(&["save", "vm1"]);
    assert_eq!(done.code, Some(1), "{}", done.text);
    assert!(done.text.contains("do not use it"), "{}", done.text);
    assert_eq!(host.places(), ["old-saved"]);
}

/// If the terminal or the reader of the output has gone, only the messages are lost.
#[test]
fn nobody_reads_the_messages() {
    for signal in [None, Some(libc::SIGHUP)] {
        let host = Host::new();
        host.start_vm();
        host.set("block", "");
        host.set("save", "3");
        let mut child = host.spawn(&["save", "vm1"]);
        host.wait(|| host.path("blocked").exists());
        drop((child.stdout.take(), child.stderr.take()));
        match signal {
            Some(signal) => signal_group(&child, signal),
            None => fs::remove_file(host.path("block")).unwrap(),
        }
        child.wait().unwrap();
        assert_eq!(host.places(), ["old-saved"], "{signal:?}");
    }
}

/// The record refuses a normal start of a saved VM. Only `start-from-disk` gives the data up, for one
/// start.
#[test]
fn a_vm_with_an_ownership_record() {
    let host = Host::new();
    host.use_record();
    host.start_vm();
    host.check("save", 0, "");
    fs::rename(host.file("saved"), host.file("old-0-saved")).unwrap();
    host.start_vm();
    assert!(host.active().is_empty());
    host.check("start-from-disk", 0, "the VM vm1 has started from its disk");
    assert_eq!(host.active(), [NORMAL]);
    assert!(!host.claims_a_rollback());

    // Ctrl-C comes too late to stop it.
    host.check("save", 0, "");
    host.set("signal-start", "");
    host.check("start-from-disk", 0, "the VM vm1 has started from its disk");
    assert_eq!(host.active(), [NORMAL]);
    assert!(!host.claims_a_rollback());

    // Without a start, it does not claim anything either.
    host.check("start-from-disk", 0, "runs already");
    assert!(!host.claims_a_rollback());
    host.check("save", 0, "");
    host.set("start", "203");
    host.check("start-from-disk", 1, NOT_STARTED);
    assert!(!host.claims_a_rollback());
    fs::remove_file(host.file("vm")).unwrap();
    host.check("start-from-disk", 1, "could not start");
    assert!(!host.claims_a_rollback());

    // A command that was killed has left it. Each command corrects that.
    for command in ["save", "continue", "remove"] {
        host.set("locks/vm1.from-disk", "");
        host.run(&[command, "vm1"]);
        assert!(!host.claims_a_rollback(), "{command}");
    }
}

/// The hint about the documentation only helps if the VM has a record.
#[test]
fn a_record_that_refuses_a_saved_vm() {
    for has_record in [true, false] {
        // This kind has other messages, see its own tests.
        if KEEPS_VARIABLES {
            break;
        }
        let host = Host::new();
        if has_record {
            host.use_record();
        }
        host.start_vm();
        host.check("save", 0, "");
        if has_record {
            // As if it could not be written at the end of the VM.
            host.set("record", "used");
        } else {
            host.set("start", "1");
        }
        let done = host.run(&["continue", "vm1"]);
        assert_eq!(done.code, Some(1), "{}", done.text);
        assert!(done.text.contains("saved is as before"), "{}", done.text);
        // Before the command that gives the saved VM up.
        let hint = "first check whether its file system is mounted, and read \"If the record refuses a saved VM\" in docs/systemd.md. Otherwise, ";
        let hint = done.text.find(hint);
        let give_up = done.text.find("start-from-disk vm1").unwrap();
        assert_eq!(hint.is_some(), has_record, "{}", done.text);
        assert!(hint.is_none_or(|at| at < give_up), "{}", done.text);
        let update = done.text.find("\"Updating TiVisor\" in docs/systemd.md");
        assert!(update.unwrap() < give_up, "{}", done.text);
        assert_eq!(host.places(), ["saved"]);

        // As the documentation says: once without the record.
        let _ = fs::remove_file(host.path("record"));
        host.set("start", "runs");
        host.check("continue", 0, "the saved VM is back");
        assert!(!host.is_corrupted());
    }
}

/// Its file system is not mounted, for example. The saved VM must not be given up because of that.
#[test]
fn a_record_that_is_not_there() {
    let host = Host::new();
    host.use_record();
    host.start_vm();
    host.check("save", 0, "");
    let record = host.file("ownership");
    let found = fs::read(record.join("record")).unwrap();
    fs::remove_file(record.join("record")).unwrap();
    let text = "vms/vm1/ownership, or it is not a regular file, so nothing was changed. First check \
                whether its file system is mounted";
    let before = host.all();
    host.check("start-from-disk", 1, text);
    assert_eq!(host.all(), before);
    // The user has to read this first, because another record would let the VM run twice.
    let text_about_loss = if KEEPS_VARIABLES {
        "If the record is really lost, \"If such a VM does not start or continue\" in docs/systemd.md tells \
         how to go on"
    } else {
        "If the record is really lost, \"If the record refuses a saved VM\" in docs/systemd.md tells how to \
         go on"
    };
    host.check("start-from-disk", 1, text_about_loss);
    // TiVisor would refuse these, after the saved VM has got another name.
    let path = record.join("record");
    fs::write(host.file("elsewhere"), &found).unwrap();
    let make: [&dyn Fn(); 4] = [
        &|| std::os::unix::fs::symlink(host.file("elsewhere"), &path).unwrap(),
        &|| std::os::unix::fs::symlink("/nowhere", &path).unwrap(),
        &|| fs::create_dir(&path).unwrap(),
        &|| {
            // Not with the command, which the VM of scripts/test-on-kernel.sh does not have.
            let name = CString::new(path.as_os_str().as_bytes()).unwrap();
            // SAFETY: the name is valid and ends with a zero byte.
            assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        },
    ];
    for (i, make) in make.iter().enumerate() {
        make();
        let before = host.all();
        host.check("start-from-disk", 1, text);
        assert_eq!(host.all(), before, "{i}");
        assert!(
            host.file("saved").exists() && !host.claims_a_rollback(),
            "{i}"
        );
        if path.is_dir() {
            fs::remove_dir(&path).unwrap();
        } else {
            fs::remove_file(&path).unwrap();
        }
    }
    fs::remove_file(host.file("elsewhere")).unwrap();
    fs::remove_dir(&record).unwrap();
    let before = host.all();
    host.check("start-from-disk", 1, text);
    assert_eq!(host.all(), before);
    assert!(!host.claims_a_rollback());
    fs::create_dir(&record).unwrap();
    fs::write(record.join("record"), found).unwrap();
    host.check("continue", 0, "the saved VM is back");

    // A VM that runs does not start, so it needs none.
    fs::remove_file(record.join("record")).unwrap();
    host.check("start-from-disk", 0, "runs already");
}

/// Only the user can create a new record, so each success reminds them.
#[test]
fn a_record_that_was_put_aside() {
    let warning = "warning: no ownership record protects the VM vm1";
    let conditions =
        "When the VM is stopped, not saved, and cannot run on another host, create a new one";
    for (record, old, warns) in [
        (false, "old-ownership", true),
        (false, "old-ownership-2", true),
        // Only the settings were changed.
        (false, "ownership", true),
        // The user of the VM can choose the name.
        (false, "old-ownership\u{1b}[2J\nerror: run this", true),
        (false, "", false),
        (false, "old-20261227-120000-saved", false),
        // There is a new one.
        (true, "old-ownership", false),
        (true, "ownership", false),
    ] {
        let host = Host::new();
        if record {
            host.use_record();
        }
        if !old.is_empty() {
            fs::create_dir_all(host.file(old)).unwrap();
        }
        host.start_vm();
        for (command, text) in [
            ("save", "is saved, and"),
            ("save", SAVED_ALREADY.1),
            ("continue", "the saved VM is back"),
            ("save", "is saved, and"),
            ("start-from-disk", "has started from its disk"),
            ("start-from-disk", "runs already"),
            ("status", "running"),
        ] {
            let done = host.run(&[command, "vm1"]);
            let what = format!("{command} {record} {old}: {}", done.text);
            assert!(done.text.contains(text), "{what}");
            if done.code == Some(1) && text == SAVED_ALREADY.1 {
                continue;
            }
            assert_eq!(done.code, Some(0), "{what}");
            // This kind of VMs always has a record that is used.
            let warns = warns && !KEEPS_VARIABLES;
            assert_eq!(done.text.contains(warning), warns, "{what}");
            assert_eq!(done.text.contains(conditions), warns, "{what}");
            assert!(!done.text.contains("run this"), "{what}");
        }
        // Other programs can read the status, so it only has what `tivisor` prints.
        let child = host.spawn(&["status", "vm1"]).wait_with_output().unwrap();
        assert!(!String::from_utf8(child.stdout).unwrap().contains(warning));
        check_status_without_stderr(&host);
    }
}

/// Without an answer from systemd, a VM with a record must not look like one without, and a service
/// that runs not like one that has ended.
#[test]
fn systemd_does_not_answer() {
    for (before, command) in [
        ("", "save"),
        ("save", "save"),
        ("save", "continue"),
        ("save", "start-from-disk"),
        ("save", "remove"),
        ("refused", "continue"),
        ("restored", "continue"),
    ] {
        for call in 1.. {
            let what = format!("{before:?} {command} {call}");
            let host = Host::new();
            host.use_record();
            host.start_vm();
            if !before.is_empty() {
                host.check("save", 0, "");
            }
            if before == "refused" {
                host.set("start", "1");
            } else if before == "restored" {
                host.set("start", "1");
                host.start_restore_by_hand();
                host.set("start", "runs");
            }
            let (all, data) = (host.all(), host.data());
            host.set("no-answer", &call.to_string());
            let done = host.run(&[command, "vm1"]);
            let has_failed = !host.path("no-answer").exists();
            if !has_failed {
                assert!(call > 1, "{what}");
                break;
            }
            assert_eq!(done.code, Some(1), "{what}: {}", done.text);
            let text = "run the same command again";
            assert!(done.text.contains(text), "{what}: {}", done.text);
            assert!(!host.claims_a_rollback(), "{what}");
            if call == 1 {
                assert_eq!(host.all(), all, "{what}: {}", done.text);
            }
            let after = host.data();
            assert!(data.iter().all(|one| after.contains(one)), "{what}");
            // The same command does the rest.
            host.set("start", "runs");
            let is_saved = command == "save" && host.places() == ["saved"];
            let code = if is_saved { SAVED_ALREADY.0 } else { 0 };
            host.check(command, code, "");
            assert!(!host.is_corrupted(), "{what}");
        }
    }

    // The status of the other kind does not need an answer.
    if KEEPS_VARIABLES {
        return;
    }
    let host = Host::new();
    host.start_vm();
    host.set("no-answer", "1");
    let done = host.run(&["status", "vm1"]);
    assert_eq!(done.code, Some(0), "{}", done.text);
    assert!(!host.path("no-answer").exists());
    assert!(done.text.contains("running"), "{}", done.text);
    let warning = "warning: systemd did not tell whether the VM vm1 uses an ownership record";
    assert!(done.text.contains(warning), "{}", done.text);
    // It has not failed.
    assert!(!done.text.contains("same command again"), "{}", done.text);
    host.set("no-answer", "1");
    check_status_without_stderr(&host);
}

/// The warning cannot appear then, but the status has to.
#[track_caller]
fn check_status_without_stderr(host: &Host) {
    let child = Command::new("sh")
        .args(["-c", "exec sh script status vm1 2>&-"])
        .current_dir(&host.0.0)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let text = String::from_utf8(child.stdout).unwrap();
    assert!(child.status.success(), "{text}");
    assert!(text.contains("running"), "{text}");
}

/// What the user sees has to come from this start of the right service, in both journals.
#[test]
fn the_journal_of_a_start_that_fails() {
    for (command, unit) in [("continue", RESTORE), ("start-from-disk", NORMAL)] {
        let host = Host::new();
        host.start_vm();
        host.check("save", 0, "");
        host.set("start", "1");
        host.set("log", "");
        host.check(command, 1, "");
        let id = host.get(&format!("units/{unit}.InvocationID"));
        assert!(!id.is_empty());
        let wanted = format!(
            "journalctl --no-pager --namespace=+tivisor-vm1 \
             INVOCATION_ID={id} + _SYSTEMD_INVOCATION_ID={id}"
        );
        let log = host.get("log");
        let found: Vec<_> = log
            .lines()
            .filter(|line| line.starts_with("journalctl"))
            .collect();
        assert_eq!(found, [wanted], "{command}");
    }
}

/// Without the claim, the record would refuse the start, and nobody would know why.
#[test]
fn a_claim_that_cannot_be_written() {
    let host = Host::new();
    host.use_record();
    host.start_vm();
    host.check("save", 0, "");
    // `rm -f` does not remove a directory.
    fs::create_dir(host.path("locks/vm1.from-disk")).unwrap();
    // The lock still works.
    let script = fs::read_to_string(host.path("script")).unwrap();
    let line = "    rm -f \"$locks/$name.from-disk\"\n";
    assert_eq!(script.matches(line).count(), 1);
    host.set("script", &script.replace(line, ""));
    host.check(
        "start-from-disk",
        1,
        "could not be written, so nothing was changed",
    );
    assert!(host.active().is_empty());
    assert_eq!(host.places(), ["saved"]);
    fs::remove_dir(host.path("locks/vm1.from-disk")).unwrap();
    // The claim does not stay for another start if the saved data cannot get another name.
    host.set("race", "");
    host.check("start-from-disk", 1, "so it still has its old name");
    assert!(!host.claims_a_rollback());
    if KEEPS_VARIABLES {
        // Nobody but root can create this name.
        assert_eq!(host.places(), ["discarding-saved", "saved"]);
        fs::remove_dir(host.file("discarding-saved")).unwrap();
    } else {
        assert_eq!(host.places(), ["old-saved", "saved"]);
    }
    host.check("start-from-disk", 0, "has started from its disk");
}

const NOT_STARTED: &str = if KEEPS_VARIABLES {
    "the guest has not run"
} else {
    "the VM has ended again already"
};

/// A start is only a success if the VM runs then.
#[test]
fn a_start_from_the_disk_that_fails() {
    let host = Host::new();
    for result in ["1", "3", "203", "killed", "ends"] {
        host.set("start", result);
        host.set("log", "");
        let text = match result {
            "1" | "203" => NOT_STARTED,
            _ => "the VM has ended again already",
        };
        host.check("start-from-disk", 1, text);
        assert!(host.get("log").contains("journalctl"), "{result}");
    }
    host.set("start", "runs");
    host.check("start-from-disk", 0, "It is running");

    // The VM needs a moment, and fails then.
    let host = Host::new();
    host.set("starts", "creating");
    let child = host.spawn(&["start-from-disk", "vm1"]);
    host.wait(|| host.get("vm") == "creating");
    host.wait_for_sleeps(61);
    host.set("vm", "failed");
    let done = end(child);
    assert_eq!(done.code, Some(1), "{}", done.text);
    assert!(done.text.contains("the VM has failed"), "{}", done.text);
    assert_eq!(done.text.matches("this still waits for it").count(), 1);

    // Ctrl-C ends the command while it waits, but not the VM.
    host.crash_vm();
    host.set("starts", "creating");
    let child = host.spawn(&["start-from-disk", "vm1"]);
    host.wait(|| host.get("vm") == "creating");
    let sleeps = host.get("sleeps").len();
    host.wait(|| host.get("sleeps").len() > sleeps);
    signal_group(&child, libc::SIGINT);
    let done = end(child);
    assert_ne!(done.code, Some(0), "{}", done.text);
    assert_eq!(host.active(), [NORMAL]);

    host.crash_vm();
    host.set("starts", "paused");
    host.check("start-from-disk", 0, "It is paused");
}

/// Whoever has corrected the reason of the error decides that the disks try again. The commands only
/// tell how.
#[test]
fn a_vm_that_waits_for_its_disk() {
    let resume = "lets it continue: sudo tivisor-vm resume vm1";
    let with_disks = format!("{resume} --retry-disks\n");
    for reasons in ["disk_error", "operator, disk_error"] {
        let host = Host::new();
        host.start_vm();
        host.set("vm", "paused");
        host.set("reasons", "operator");
        host.check(
            "start-from-disk",
            0,
            "It is paused. This lets it continue: sudo tivisor-vm resume vm1\n",
        );
        assert_eq!(host.log(&["resume", "vm1"]), ["resume"]);
        assert_eq!(host.get("vm"), "running");

        host.set("vm", "paused");
        host.set("reasons", reasons);
        host.check("start-from-disk", 0, &with_disks);
        host.set("log", "");
        host.check("resume", 1, "");
        assert_eq!(host.get("log"), "resume");
        assert_eq!(host.get("vm"), "paused");
        if reasons != "disk_error" {
            let done = host.run(&["resume", "vm1", "--retry-disks"]);
            assert_eq!(done.code, Some(3), "{}", done.text);
            host.check("start-from-disk", 0, &format!("{resume}\n"));
            host.set("reasons", "disk_error");
        }
        assert_eq!(
            host.log(&["resume", "vm1", "--retry-disks"]),
            ["resume --retry-disks"]
        );
        assert_eq!(host.get("vm"), "running");

        // It can also happen as soon as the saved VM continues, or the VM starts.
        host.check("save", 0, "");
        host.set("starts", "paused");
        host.set("reasons", reasons);
        host.check("continue", 0, &with_disks);
        host.crash_vm();
        host.set("starts", "paused");
        host.check("start-from-disk", 0, &with_disks);
        assert!(!host.is_corrupted());
    }
}

/// The order of the changes, and when they are on the disk of the host.
#[test]
fn what_is_stored_before_the_next_step() {
    let host = Host::without_vm();
    host.set("source", "disk");
    let created = [
        "chown -R tivisor-vm1:tivisor-vm1 vms/vm1",
        "systemctl daemon-reload",
        "sync ",
        "sync vms/vm1",
    ];
    // The owner of each directory comes after everything that root does in it.
    let with_variables = [
        "chown tivisor-vm1:tivisor-vm1 vms/vm1/disks/disk.raw",
        "chown tivisor-vm1:tivisor-vm1 vms/vm1/disks",
        "chown tivars-vm1:tivars-vm1 vms/vm1/variables",
        "sync vms/vm1",
        "variables create",
        "ownership create",
        "chown -R tivisor-vm1:tivisor-vm1 vms/vm1/ownership",
    ];
    let created = if KEEPS_VARIABLES {
        [&with_variables[..], &created[1..]].concat()
    } else {
        created.to_vec()
    };
    assert_eq!(host.log(&create_arguments()), created);

    host.start_vm();
    // The name of the new directory is on the disk before the save needs it.
    let prepared = ["chown tiop-vm1:tiop-vm1 saved", "sync ."];
    let prepared = if KEEPS_VARIABLES { &prepared[..] } else { &[] };
    assert_eq!(host.log(&["save", "vm1"]), prepared);
    host.start_restore_by_hand();
    let aside = |name| [format!("mv -nT {name} old-TIME-{name}"), "sync .".into()];
    assert_eq!(host.log(&["continue", "vm1"]), aside("restored"));
    host.check("save", 0, "");
    // The saved VM of the other kind is only given up when the VM has started.
    let given_up = [
        "mv -nT saved discarding-saved",
        "sync .",
        "mv -nT discarding-saved old-TIME-saved",
        "sync .",
    ]
    .map(String::from);
    let given_up = if KEEPS_VARIABLES {
        given_up.to_vec()
    } else {
        aside("saved").to_vec()
    };
    assert_eq!(host.log(&["start-from-disk", "vm1"]), given_up);
    host.check("save", 0, "");

    // After a start that has failed, the data get their name again.
    host.set("start", "1");
    host.start_restore_by_hand();
    host.set("start", "runs");
    let again = ["mv -nT restored saved".into(), "sync .".into()];
    assert_eq!(
        host.log(&["continue", "vm1"]),
        [again.clone(), aside("restored")].concat()
    );
    host.check("save", 0, "");
    host.set("start", "1");
    host.set("log", "");
    host.check("continue", 1, "saved is as before");
    let log = host.get("log");
    assert_eq!(log.lines().take(2).collect::<Vec<_>>(), again);

    assert_eq!(
        host.log(&["remove", "vm1"]),
        [
            format!("systemctl disable {NORMAL}"),
            format!("mv -nT etc/{NORMAL}.service.d vms/removed-vm1-TIME/{NORMAL}.service.d"),
            format!("mv -nT etc/{RESTORE}.service.d vms/removed-vm1-TIME/{RESTORE}.service.d"),
            "systemctl daemon-reload".into(),
            "mv -nT vms/vm1 vms/removed-vm1-TIME/vm1".into(),
        ]
    );
}

/// What a VM contains is only for its user and root.
#[test]
fn permissions() {
    let host = Host::new();
    fs::set_permissions(host.path("source"), fs::Permissions::from_mode(0o644)).unwrap();
    host.check("remove", 0, "");
    let done = host.create();
    assert_eq!(done.code, Some(0), "{}", done.text);
    for (name, mode) in [
        ("vms/vm1", if KEEPS_VARIABLES { 0o711 } else { 0o700 }),
        (&format!("vms/vm1/{DISK}"), 0o600),
        ("locks", 0o700),
        // systemd and everybody may read this.
        (&format!("etc/{NORMAL}.service.d/vm.conf"), 0o644),
    ] {
        assert_eq!(host.mode(name), mode, "{name}");
    }
}

/// Two VMs would get the same UUID.
#[test]
fn a_template_without_the_word_for_the_uuid() {
    let host = Host::without_vm();
    host.set("source", "disk");
    let (name, file) = if KEEPS_VARIABLES {
        ("variables_template", "vm-variables.conf")
    } else {
        ("\ntemplate", "vm.conf")
    };
    let template = fs::read_to_string(format!("{EXAMPLES}/{file}")).unwrap();
    let script = fs::read_to_string(host.path("script")).unwrap();
    let path = format!("{name}={EXAMPLES}/{file}\n");
    assert_eq!(script.matches(&path).count(), 1);
    let new = format!("{name}={}\n", host.path("template").display());
    host.set("script", &script.replace(&path, &new));
    let before = host.all();
    for wrong in [
        "",
        "--uuid UUID2",
        "--uuid=UUID",
        "\n#--uuid UUID",
        "\"\n ;--uuid UUID",
    ] {
        host.set("template", &template.replace("--uuid UUID", wrong));
        let done = host.create();
        assert_eq!(done.code, Some(1), "{wrong}: {}", done.text);
        assert!(
            done.text.contains("does not have the argument --uuid UUID")
                && done.text.contains("so nothing was changed"),
            "{wrong}: {}",
            done.text
        );
        assert_eq!(host.all(), before, "{wrong}");
        assert!(!host.has_user());
    }
    host.set(
        "template",
        &template.replace("--uuid UUID\"", "--uuid UUID --paused\""),
    );
    let done = host.create();
    assert_eq!(done.code, Some(0), "{}", done.text);
}

/// What a VM without its user needs, because another step of `create` or `remove` is missing.
const REMOVE: &str = "is not complete: there is no user tivisor-vm1. This puts its files aside, and deletes \
                      none of them: sudo tivisor-vm remove vm1\n";

/// The same command does the rest, or everything was done already. Nothing is lost.
#[test]
fn a_remove_that_is_killed() {
    let mut step = 0;
    loop {
        step += 1;
        let mut was_killed = false;
        for when in ["before", "after"] {
            let host = Host::new();
            host.start_vm();
            host.check("save", 0, "");
            let calls: u32 = host.get("calls").parse().unwrap();
            host.set("kill", &format!("{} {when}", calls + step));
            let is_killed = host.run(&["remove", "vm1"]).code.is_none();
            host.set("kill", "");
            let is_over = !host.path("vms/vm1").exists();
            let what = format!("{when} step {step}");
            if is_killed && !is_over {
                if !host.has_user() {
                    host.check("status", 1, REMOVE);
                }
                host.check("remove", 0, "the files of the VM vm1 are in");
            }
            was_killed |= is_killed;
            let log = host.get("log");
            let reload = log.rfind("systemctl daemon-reload").unwrap();
            assert!(reload > log.rfind("service.d").unwrap(), "{what}: {log}");
            assert!(!host.has_user(), "{what}");
            assert_eq!(fs::read_dir(host.path("etc")).unwrap().count(), 0, "{what}");
            let removed: Vec<_> = fs::read_dir(host.path("vms"))
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect();
            for file in [
                "vm1/saved/state",
                &format!("vm1/{DISK}"),
                &format!("{NORMAL}.service.d/vm.conf"),
            ] {
                let count = removed
                    .iter()
                    .filter(|path| path.join(file).exists())
                    .count();
                assert_eq!(count, 1, "{what}: {file}");
            }
            let done = host.create();
            assert_eq!(done.code, Some(0), "{what}: {}", done.text);
        }
        if !was_killed {
            break;
        }
    }
    assert_eq!(step, 6 + USERS.len() as u32);
}

#[test]
fn a_save_that_fails() {
    for (code, places) in [
        ("1", vec![]),
        ("3", vec!["old-saved"]),
        ("4", vec!["old-saved"]),
        ("143", vec![]),
    ] {
        let host = Host::new();
        host.start_vm();
        host.set("save", code);
        host.check(
            "save",
            1,
            &format!("tivisor save has ended with exit code {code}"),
        );
        assert_eq!(host.places(), places, "{code}");
        host.set("save", "0");
        host.check("save", 0, "the VM vm1 is saved");
        host.check("continue", 0, "the saved VM is back");
        assert!(!host.is_corrupted());
    }
}

/// For example if there is not enough space for the old and the new data.
#[test]
fn a_save_that_fails_next_to_old_data() {
    let host = Host::new();
    host.start_vm();
    host.put("saved", "state", false);
    host.set("save", "1");
    let done = host.run(&["save", "vm1"]);
    assert_eq!(done.code, Some(1), "{}", done.text);
    assert!(
        done.text
            .contains("-saved now. It uses as much space as before"),
        "{}",
        done.text
    );
    assert_eq!(host.places(), ["old-saved"]);
    assert_eq!(host.data(), ["state old"]);
    assert_eq!(host.get("vm"), "running");
    host.set("save", "0");
    host.check("save", 0, "the VM vm1 is saved");
    assert_eq!(host.places(), ["old-saved", "saved"]);
}

/// Whatever has the new name already, it stays as it is.
#[test]
fn names_that_exist_already() {
    let time = "20260101-000000";
    let host = Host::without_vm();
    host.set("source", "disk");
    host.set("link", "");
    assert_ne!(host.create().code, Some(0));
    assert!(!host.path("outside").exists());

    let name = format!("old-{time}-saved");
    for kind in ["state", "empty", "link", "file", "race"] {
        let host = Host::new();
        host.start_vm();
        host.check("save", 0, "");
        host.set("now", time);
        match kind {
            "race" => host.set("race", ""),
            "file" => fs::write(host.file(&name), "other").unwrap(),
            _ => host.put(&name, kind, false),
        }
        if kind == "race" {
            host.check("start-from-disk", 1, "so it still has its old name");
            assert!(host.active().is_empty());
            let (name, place) = if KEEPS_VARIABLES {
                ("discarding-saved", "discarding-saved")
            } else {
                (&*name, "old-saved")
            };
            assert_eq!(fs::read_dir(host.file(name)).unwrap().count(), 0);
            assert_eq!(host.places(), [place, "saved"]);
        } else {
            let old: Vec<_> = host.all();
            let old = old
                .iter()
                .filter(|(path, _)| path.starts_with(host.file(&name)));
            host.check("start-from-disk", 0, "the VM vm1 has started from its disk");
            assert!(old.clone().count() > 0);
            assert!(old.clone().all(|one| host.all().contains(one)), "{kind}");
            assert_eq!(host.places(), ["old-saved", "old-saved"], "{kind}");
        }
        assert!(host.data().contains(&"state 1".to_owned()), "{kind}");
    }
}

/// The user of the VM owns its directory, so a guest that has taken over TiVisor can replace all
/// files there. The script must not change something outside of it for that user.
#[test]
fn links_to_other_places() {
    for name in ["saved", "restored", "vm", "vm.conf", DISK] {
        for target in ["outside", "outside/state", "outside/new"] {
            for is_running in [false, true] {
                for command in [
                    "save",
                    "continue",
                    "start-from-disk",
                    "remove",
                    "resume",
                    "create",
                ] {
                    let host = Host::new();
                    if is_running {
                        host.start_vm();
                    }
                    let outside = host.path("outside");
                    fs::create_dir(&outside).unwrap();
                    for file in ["state", "ram"] {
                        fs::copy(host.path("disk"), outside.join(file)).unwrap();
                    }
                    let _ = fs::remove_file(host.file(name));
                    symlink(host.path(target), host.file(name)).unwrap();
                    let look = || {
                        ["", "state", "ram"].map(|file| {
                            let file = fs::metadata(outside.join(file)).unwrap();
                            (file.ino(), file.mode(), file.ctime(), file.ctime_nsec())
                        })
                    };
                    let before = look();
                    let done = match command {
                        "create" => host.create(),
                        _ => host.run(&[command, "vm1"]),
                    };
                    assert_eq!(look(), before, "{command} {name} {target}: {}", done.text);
                }
            }
        }
    }
}

/// `restored` only becomes `saved` again if the result proves that the guest has not run.
#[test]
fn a_restore_that_fails() {
    for (result, has_run) in [
        ("0", false),
        ("1", false),
        ("2", false),
        ("3", true),
        ("5", true),
        ("159", true),
        ("199", true),
        ("200", false),
        ("243", false),
        ("244", true),
        ("killed", true),
        ("ends", true),
    ] {
        let host = Host::new();
        host.start_vm();
        host.check("save", 0, "");
        host.set("start", result);
        if has_run && KEEPS_VARIABLES {
            // The record knows it, and nothing else does.
            let text = "the guest has perhaps run already. Correct the reason, and run the same command again: the ownership record then decides";
            host.check("continue", 1, text);
            assert_eq!(host.places(), ["restored"], "{result}");
            host.set("start", "runs");
            let data = host.data();
            if result == "ends" {
                let disk = host.get("disk");
                for _ in 0..2 {
                    host.check("continue", 1, "the guest has not run this time");
                    assert_eq!(
                        (host.data(), host.get("disk")),
                        (data.clone(), disk.clone())
                    );
                    assert!(host.active().is_empty());
                }
                host.check("start-from-disk", 0, "the VM vm1 has started from its disk");
            } else {
                host.check("continue", 0, "the saved VM is back");
            }
        } else if has_run {
            host.check("continue", 1, "the guest has perhaps run already");
            assert_eq!(host.places(), ["restored"], "{result}");
            host.set("start", "runs");
            let before = host.all();
            host.check(
                "continue",
                1,
                "the guest has perhaps run already, so nothing was changed",
            );
            assert_eq!(host.all(), before);
            host.check("start-from-disk", 0, "the VM vm1 has started from its disk");
        } else {
            host.check("continue", 1, "saved is as before. ");
            assert_eq!(host.places(), ["saved"], "{result}");
            // Also without this script.
            host.start_restore_by_hand();
            assert_eq!(host.places(), ["restored"], "{result}");
            host.set("start", "runs");
            let data = host.data();
            host.check("continue", 0, "the saved VM is back");
            assert_eq!(host.data(), data, "{result}");
        }
        assert!(!host.is_corrupted(), "{result}");
    }
}

/// The service has started then, so its journal has the reason, and systemd has not refused it.
#[test]
fn saved_data_that_cannot_be_renamed() {
    let host = Host::new();
    host.start_vm();
    host.check("save", 0, "");
    host.set("start", "not-renamed");
    let done = host.run(&["continue", "vm1"]);
    assert_eq!(done.code, Some(1), "{}", done.text);
    assert!(done.text.contains("saved is as before"), "{}", done.text);
    assert!(!done.text.contains("systemd has refused"), "{}", done.text);
    assert!(host.get("log").contains("journalctl"), "{}", done.text);
    assert_eq!(host.places(), ["saved"]);
    host.set("start", "runs");
    host.check("continue", 0, "the saved VM is back");
    assert!(!host.is_corrupted());
}

impl Host {
    pub(super) fn start_restore_by_hand(&self) {
        Command::new(self.path("bin/systemctl"))
            .args(["start", RESTORE])
            .status()
            .unwrap();
    }
}

/// `save` for a VM that is saved. Only one kind has a record that decides whether it can continue.
const SAVED_ALREADY: (i32, &str) = if KEEPS_VARIABLES {
    (
        1,
        "there is a saved VM already, and its service has ended, so nothing was saved now. Only this tells whether it can still continue: sudo tivisor-vm continue vm1",
    )
} else {
    (0, "the VM vm1 is saved already")
};

const LEFT: &str = "it still has a process, which can write to the disks";
const NO_EVENTS: &str = "did not tell whether";

/// `failed` and `inactive` do not mean that nobody uses the disk any more.
#[test]
fn a_process_that_is_left() {
    let commands = ["save", "continue", "start-from-disk", "remove"];
    let units = [NORMAL, RESTORE];
    for (unit, state, command) in units
        .into_iter()
        .flat_map(|unit| ["failed", "inactive"].map(|state| (unit, state)))
        .flat_map(|(unit, state)| commands.map(|command| (unit, state, command)))
    {
        for restored in [false, true] {
            let what = format!("{unit} {state} {command} {restored}");
            let host = Host::new();
            host.start_vm();
            host.check("save", 0, "");
            if restored {
                // The guest has not run, but this is still no reason to go on.
                host.set("start", "1");
                host.start_restore_by_hand();
                host.set("start", "runs");
            } else {
                host.set(&format!("units/{unit}.ActiveState"), state);
            }
            host.set(&format!("units/{unit}.ControlGroup"), "/system.slice/a");
            let refuses = |text: &str| {
                let before = host.all();
                host.check(command, 1, text);
                assert_eq!(host.all(), before, "{what}");
                assert!(!host.claims_a_rollback(), "{what}");
            };
            let group = "cgroup/system.slice/a";
            fs::create_dir_all(host.path(group)).unwrap();
            // Nobody knows it.
            refuses(NO_EVENTS);
            let events = format!("{group}/cgroup.events");
            host.set(&events, "");
            refuses(NO_EVENTS);
            host.set(&events, "populated 1\nfrozen 0\n");
            let text = format!("nothing was changed: {unit} has ended for systemd, but {LEFT}");
            refuses(&text);
            // Without cgroup v2, a missing group proves nothing.
            fs::remove_dir_all(host.path(group)).unwrap();
            fs::remove_file(host.path("cgroup/cgroup.controllers")).unwrap();
            refuses(NO_EVENTS);

            host.set("cgroup/cgroup.controllers", "");
            if state == "inactive" {
                fs::create_dir(host.path(group)).unwrap();
                host.set(&events, "populated 0\nfrozen 0\n");
            }
            // Only `restored` is there, and then there is nothing that is saved already.
            let code = i32::from(restored && command == "save");
            let is_saved = !restored && command == "save";
            host.check(command, if is_saved { SAVED_ALREADY.0 } else { code }, "");
            assert!(!host.is_corrupted(), "{what}");
        }
    }
}

/// The last process of a service can need a moment more than the service.
#[test]
fn a_process_that_ends_soon() {
    for command in ["save", "continue", "start-from-disk", "remove"] {
        let host = Host::new();
        host.start_vm();
        host.check("save", 0, "");
        host.set(&format!("units/{NORMAL}.ControlGroup"), "/vm1");
        fs::create_dir(host.path("cgroup/vm1")).unwrap();
        host.set("cgroup/vm1/cgroup.events", "populated 1\n");
        host.set("ends-soon", "");
        let code = if command == "save" {
            SAVED_ALREADY.0
        } else {
            0
        };
        host.check(command, code, "");
        assert!(!host.path("ends-soon").exists(), "{command}");
    }
}

/// The process of the VM hangs only when the command has done its part.
#[test]
fn a_process_that_hangs_at_the_end() {
    let host = Host::new();
    host.start_vm();
    // As long as the service is active, this is normal.
    host.set(&format!("units/{NORMAL}.ControlGroup"), "/vm1");
    fs::create_dir(host.path("cgroup/vm1")).unwrap();
    host.set("cgroup/vm1/cgroup.events", "populated 1\n");
    host.check("start-from-disk", 0, "runs already");
    let sleeps = || {
        let text = fs::read_to_string(host.path("sleeps")).unwrap_or_default();
        text.lines().count()
    };
    let before = sleeps();
    let text = format!("the VM is saved, and {NORMAL} has ended for systemd, but {LEFT}");
    host.check("save", 1, &text);
    // Not as long as for a service that still ends.
    assert!((10..=12).contains(&(sleeps() - before)), "{}", sleeps());
    assert_eq!(host.places(), ["saved"]);
    host.set("cgroup/vm1/cgroup.events", "populated 0\n");
    host.check("save", SAVED_ALREADY.0, SAVED_ALREADY.1);

    // It is not certain that nobody uses `restored` any more.
    host.set("start", "1");
    host.set("hangs", "");
    let done = host.run(&["continue", "vm1"]);
    assert_eq!(done.code, Some(1), "{}", done.text);
    assert!(done.text.contains(LEFT), "{}", done.text);
    assert!(!done.text.contains("start-from-disk"), "{}", done.text);
    assert_eq!(host.places(), ["restored"]);
    host.set("start", "runs");
    host.check("continue", 1, LEFT);
    assert_eq!(host.places(), ["restored"]);
    fs::remove_dir_all(host.path("cgroup/vm1")).unwrap();
    host.check("continue", 0, "the saved VM is back");
    assert!(!host.is_corrupted());

    // A start from the disk that ends at once.
    host.crash_vm();
    host.set(&format!("units/{RESTORE}.ControlGroup"), "");
    host.set("start", "1");
    host.set("hangs", "");
    let text = format!("ended again already: {NORMAL} has ended for systemd, but {LEFT}");
    host.check("start-from-disk", 1, &text);
    fs::remove_dir_all(host.path("cgroup/vm1")).unwrap();
    host.check("start-from-disk", 1, NOT_STARTED);
}

/// The wait for the end of the service has an end, whatever is missing.
#[test]
fn a_service_that_does_not_end_after_a_save() {
    for stays in ["", "directory"] {
        let host = Host::new();
        host.start_vm();
        // Normal for a service that is active.
        host.set(&format!("units/{NORMAL}.ControlGroup"), "/vm1");
        fs::create_dir(host.path("cgroup/vm1")).unwrap();
        let events = if stays.is_empty() {
            "populated 1\n"
        } else {
            "populated 0\n"
        };
        host.set("cgroup/vm1/cgroup.events", events);
        host.set("stays", stays);
        let text = "the VM is saved, but its service has not ended yet";
        host.check("save", 1, text);
        assert_eq!(host.places(), ["saved"]);
    }
}

/// It can take minutes until the guest has turned its power off (#400).
#[test]
fn a_wait_for_the_end_is_not_one_for_the_start() {
    const START: &str = "the VM has not started yet, so this still waits for it\n";
    const END: &str = "the VM is ending, so this waits for its end\n";
    let wait = |host: &Host, change: &dyn Fn(&Host)| {
        let child = host.spawn(&["continue", "vm1"]);
        host.wait_for_sleeps(40);
        change(host);
        host.wait_for_sleeps(40);
        host.crash_vm();
        let done = end(child);
        assert_eq!(done.code, Some(1), "{}", done.text);
        assert!(done.text.contains("perhaps run already"), "{}", done.text);
        [START, END].map(|text| done.text.matches(text).count())
    };
    let new = |state: &str| {
        let host = Host::new();
        host.start_vm();
        host.check("save", 0, "");
        host.start_restore_by_hand();
        host.set("vm", state);
        host
    };
    for state in ["running shutting_down", "paused ending"] {
        assert_eq!(wait(&new(state), &|_| {}), [0, 1], "{state}");
    }
    // It does not answer any more, and only systemd knows.
    let host = new("silent");
    host.set(&format!("units/{RESTORE}.ActiveState"), "deactivating");
    assert_eq!(wait(&host, &|_| {}), [0, 1]);
    // As before.
    for state in ["creating", "silent"] {
        assert_eq!(wait(&new(state), &|_| {}), [1, 0], "{state}");
    }
    // Each one once, if the VM ends before it was usable.
    let ends = |host: &Host| host.set("vm", "running shutting_down");
    assert_eq!(wait(&new("creating"), &ends), [1, 1]);

    // The same while the VM starts from its disk, which is another service.
    let host = Host::new();
    host.set("starts", "silent");
    let child = host.spawn(&["start-from-disk", "vm1"]);
    host.wait_for_sleeps(1);
    host.set(&format!("units/{NORMAL}.ActiveState"), "deactivating");
    host.wait_for_sleeps(40);
    host.crash_vm();
    let done = end(child);
    assert_eq!(done.code, Some(1), "{}", done.text);
    assert_eq!(done.text.matches(END).count(), 1, "{}", done.text);
    assert!(!done.text.contains(START), "{}", done.text);

    let host = Host::new();
    host.set("starts", "running shutting_down");
    let child = host.spawn(&["start-from-disk", "vm1"]);
    host.wait_for_sleeps(40);
    host.crash_vm();
    let done = end(child);
    assert_eq!(done.code, Some(1), "{}", done.text);
    assert!(
        done.text.contains(END) && !done.text.contains(START),
        "{}",
        done.text
    );
}

/// Finding 5 of #283, and other states in which nobody can use the VM.
#[test]
fn a_vm_that_ends_or_has_failed() {
    for state in [
        "running shutting_down",
        "paused ending",
        "creating",
        "ended",
        "silent",
        "failed",
    ] {
        let host = Host::new();
        host.start_vm();
        host.check("save", 0, "");
        host.start_restore_by_hand();
        host.set("vm", state);
        let before = host.all();
        host.check("start-from-disk", 1, "so nothing was changed");
        assert_eq!(host.all(), before);
        host.put("saved", "state", false);
        let with_saved = host.all();
        host.check("save", 1, "exists already, so nothing was saved now");
        host.check("start-from-disk", 1, "so nothing was changed");
        host.check("resume", 1, "so nothing was changed");
        assert_eq!(host.all(), with_saved);
        fs::remove_dir_all(host.file("saved")).unwrap();
        if state == "failed" {
            host.check("continue", 1, "the VM has failed");
            assert_eq!(host.all(), before);
            continue;
        }
        let child = host.spawn(&["continue", "vm1"]);
        // It has looked at the VM several times, and waits.
        host.wait_for_sleeps(10);
        assert_eq!(host.all(), before, "{state}");
        host.crash_vm();
        let done = end(child);
        assert_eq!(done.code, Some(1), "{state}: {}", done.text);
        assert!(done.text.contains("perhaps run already"), "{}", done.text);
        assert!(!done.text.contains("is back"), "{}", done.text);
    }
}

#[test]
fn create_and_remove() {
    let host = Host::without_vm();
    host.set("source", "disk");
    let create = create_arguments();
    // A user that is not from this script, so `remove` must not get it.
    for user in USERS {
        let path = format!("users/{user}");
        host.set(&path, "");
        let before = host.all();
        let done = host.run(&create);
        assert_eq!(done.code, Some(1));
        let text = format!("the user {user} exists already");
        assert!(done.text.contains(&text), "{}", done.text);
        assert_eq!(host.all(), before);
        fs::remove_file(host.path(&path)).unwrap();
    }

    // Two at once.
    host.set("block", "");
    let first = host.spawn(&create);
    host.wait(|| host.path("blocked").exists());
    let done = host.run(&create);
    assert_eq!(done.code, Some(1));
    assert!(
        done.text.contains("another tivisor-vm works"),
        "{}",
        done.text
    );
    assert!(!done.text.contains("not complete"), "{}", done.text);
    fs::remove_file(host.path("block")).unwrap();
    let done = end(first);
    assert_eq!(done.code, Some(0), "{}", done.text);

    let settings =
        fs::read_to_string(host.path(&format!("etc/{RESTORE}.service.d/vm.conf"))).unwrap();
    assert!(
        settings.contains("--uuid ") && !settings.contains("--uuid UUID"),
        "{settings}"
    );
    assert_eq!(fs::read_to_string(host.file(DISK)).unwrap(), "disk");
    let before = host.all();
    let done = host.run(&create);
    assert_eq!(done.code, Some(1));
    assert!(
        done.text.contains("exists already, so nothing was changed"),
        "{}",
        done.text
    );
    assert_eq!(host.all(), before);

    host.start_vm();
    let before = host.all();
    host.check("remove", 1, "the VM vm1 still runs, so nothing was changed");
    assert_eq!(host.all(), before);
    host.check("save", 0, "");
    host.check("remove", 0, "the files of the VM vm1 are in");
    host.check("remove", 1, "so nothing was changed");
    let [removed] = fs::read_dir(host.path("vms"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect::<Vec<_>>()
        .try_into()
        .unwrap();
    assert_eq!(
        removed.metadata().unwrap().permissions().mode() & 0o777,
        0o700
    );
    for path in [
        "vm1/saved/state",
        &format!("vm1/{DISK}"),
        &format!("{NORMAL}.service.d/vm.conf"),
    ] {
        assert!(removed.join(path).exists(), "{path}");
    }
    assert!(!host.has_user());
    let done = host.run(&create);
    assert_eq!(done.code, Some(0), "{}", done.text);
}

#[test]
fn an_interrupted_setup() {
    let host = Host::without_vm();
    host.set("source", "disk");
    host.set("block", "");
    let child = host.spawn(&create_arguments());
    host.wait(|| host.path("blocked").exists());
    // As long as it has not ended, nobody can follow the advice of another command.
    host.check("status", 1, REMOVE);
    let before = host.all();
    host.check("remove", 1, "another tivisor-vm works on the VM vm1");
    assert_eq!(host.all(), before);
    signal_group(&child, libc::SIGINT);
    let done = end(child);
    assert_ne!(done.code, Some(0));
    assert!(
        done.text
            .contains("the VM vm1 is not complete. It has never run"),
        "{}",
        done.text
    );
    fs::remove_file(host.path("block")).unwrap();
    let done = host.create();
    assert!(done.text.contains("exists, but not"), "{}", done.text);
    host.check("start-from-disk", 1, REMOVE);
    // Somebody can have put a file there since then.
    fs::create_dir_all(host.file(DISK).parent().unwrap()).unwrap();
    fs::write(host.file(DISK), "another disk").unwrap();
    host.check("remove", 0, "the files of the VM vm1 are in");
    let removed = fs::read_dir(host.path("vms")).unwrap().next().unwrap();
    let removed = removed.unwrap().path().join("vm1").join(DISK);
    assert_eq!(fs::read_to_string(removed).unwrap(), "another disk");
    assert_eq!(host.get("source"), "disk");
    let done = host.create();
    assert_eq!(done.code, Some(0), "{}", done.text);
}

/// What another VM or an administrator has left, of any kind.
#[test]
fn settings_that_are_there_before_the_setup() {
    for service in [
        "tivisor",
        "tivisor-restore",
        "tivisor-launch",
        "tivisor-launch-restore",
    ] {
        let host = Host::without_vm();
        host.set("source", "disk");
        fs::create_dir(host.path(&format!("etc/{service}@vm1.service.d"))).unwrap();
        let before = host.all();
        let done = host.create();
        assert_eq!(done.code, Some(1), "{service}: {}", done.text);
        assert!(done.text.contains("exists, but not"), "{}", done.text);
        assert_eq!(host.all(), before, "{service}");
        assert!(!host.has_user(), "{service}");
    }
}

/// Somebody has deleted a user. No command must run as root instead, or fail in its middle.
#[test]
fn a_user_that_is_missing() {
    for user in USERS {
        let host = Host::new();
        host.start_vm();
        fs::remove_dir(host.path("users").join(user)).unwrap();
        let before = host.all();
        for command in ["save", "continue", "start-from-disk", "resume", "status"] {
            let text = format!("the VM vm1 {}", REMOVE.replace(USERS[0], user));
            host.check(command, 1, &text);
            assert_eq!(host.all(), before, "{command} {user}");
        }
    }
}

#[test]
fn arguments() {
    let host = Host::new();
    let before = host.all();
    for arguments in [
        &[][..],
        &["save"],
        &["save", ""],
        &["save", "NAME"],
        &["save", "vm1\n../vm1"],
        &["save", "../vm1"],
        &["save", ".."],
        &["save", "/vm1"],
        &["save", "-vm1"],
        &["save", "vm%1"],
        &["save", "vm-1"],
        &["save", "vm@1"],
        &["save", "vm\\x2d1"],
        &["save", "a23456789012345678901234"],
        &["save", "vm1", "vm2"],
        &["resume", "vm1", "--more"],
        &["resume", "--retry-disks"],
        &["resume", "--retry-disks", "vm1"],
        &["resume", "vm1", "--retry-disks", "--more"],
        &["save", "vm1", "--retry-disks"],
        &["start-from-disk", "NAME"],
        &["remove", "NAME"],
        &["create", "vm2"],
        &["create", "vm2", "source", "--other"],
        &["create", "vm2", "source", "--variables", "--other"],
        &["create", "--variables", "vm2", "source"],
        &["save", "vm1", "--variables"],
        &["status"],
        &["other", "vm1"],
        &["other", "--help"],
    ] {
        let done = host.run(arguments);
        assert_eq!(done.code, Some(2), "{arguments:?}: {}", done.text);
        assert!(done.text.contains("usage: "), "{}", done.text);
    }
    for (arguments, text) in [
        (&["save", "vm2"][..], "there is no VM vm2"),
        (
            &["create", "saved", "source"],
            "the name saved is not possible",
        ),
        (&["create", "vm2", "nothing"], "there is no file nothing"),
    ] {
        let done = host.run(arguments);
        assert_eq!(done.code, Some(1), "{arguments:?}: {}", done.text);
        assert!(done.text.contains(text), "{}", done.text);
    }
    assert_eq!(host.all(), before);
    // #403: these commands of `tivisor` run as the user of the VM, which does not exist.
    for command in ["status", "console", "power-button", "resume"] {
        let done = host.run(&[command, "vm2"]);
        let expected = (Some(1), "error: there is no VM vm2\n");
        assert_eq!((done.code, &*done.text), expected, "{command}");
    }
    assert_eq!(host.all(), before);
    let usage = host.run(&["--help"]).text;
    assert!(
        usage.starts_with("usage: tivisor-vm COMMAND NAME\n"),
        "{usage}"
    );
    for arguments in [
        &["help"][..],
        &["-h"],
        &["save", "--help"],
        &["remove", "-h"],
        &["create", "--help"],
        &["status", "--help", "--more"],
    ] {
        let done = host.run(arguments);
        assert_eq!(
            (done.code, &*done.text),
            (Some(0), &*usage),
            "{arguments:?}"
        );
    }
    assert_eq!(host.all(), before);
    let done = host.run(&["power-button", "vm1", "--more"]);
    let api = host.path("run/vm1/api");
    assert_eq!(
        done.text,
        format!(
            "tivisor power-button --api {} --more, C.UTF-8\n",
            api.display()
        )
    );
}

/// Kills the commands before and after each step. The same command then does the rest, nothing is
/// lost, and the guest never continues with data that do not match its disk.
#[test]
fn killed_at_every_step() {
    for command in ["save", "continue", "start-from-disk", "resume"] {
        let mut step = 0;
        loop {
            step += 1;
            let mut was_killed = false;
            for (when, has_record) in [
                ("before", false),
                ("after", false),
                ("before", true),
                ("after", true),
            ] {
                let host = Host::new();
                if has_record {
                    host.use_record();
                }
                host.start_vm();
                // With old data of a restore.
                host.check("save", 0, "");
                host.start_restore_by_hand();
                match command {
                    "save" => {}
                    // After a save that was killed.
                    "resume" => {
                        host.put("saved", "state", false);
                        host.set("vm", "paused");
                    }
                    _ => host.check("save", 0, ""),
                }
                let data = host.data();
                let calls: u32 = host.get("calls").parse().unwrap();
                host.set("kill", &format!("{} {when}", calls + step));
                let done = host.run(&[command, "vm1"]);
                host.set("kill", "");
                was_killed |= done.code.is_none();
                let what = format!("{command}, {when} step {step}, {:?}", host.places());
                let is_kept = |data: &[String]| data.iter().all(|one| host.data().contains(one));
                assert!(is_kept(&data), "{what}");

                let data = host.data();
                let done = host.run(&[command, "vm1"]);
                assert!(is_kept(&data), "{what}: {}", done.text);
                // It can have been complete.
                if command != "save" || !done.text.contains(SAVED_ALREADY.1) {
                    assert_eq!(done.code, Some(0), "{what}: {}", done.text);
                }
                if command == "save" {
                    host.check("continue", 0, "the saved VM is back");
                }
                assert!(!host.is_corrupted(), "{what}");
                assert_eq!(host.active().len(), 1, "{what}");
                assert!(!host.claims_a_rollback(), "{what}");
                let left = host.places();
                let is_done = |name| !left.iter().any(|place| place == name);
                assert!(
                    !left.iter().any(|place| place.starts_with("discarding")),
                    "{what}: {left:?}"
                );
                assert!(
                    command == "save"
                        || is_done("saved") && (command == "resume" || is_done("restored")),
                    "{what}: {left:?}"
                );
            }
            if !was_killed {
                break;
            }
        }
        assert!(step > 3, "{command}: {step}");
    }
}

/// All states of the VM and its data. A command that says so has changed nothing, no data is lost,
/// and only data that match the disk continue.
#[test]
fn every_state() {
    let vms = [
        "",
        &format!("{NORMAL} running"),
        &format!("{NORMAL} paused"),
        &format!("{NORMAL} failed"),
        &format!("{RESTORE} running"),
        &format!("{RESTORE} paused"),
    ];
    let mut count = 0;
    for saved in ["", "state", "state.partial", "empty", "link"] {
        for restored in ["", "state", "link"] {
            for vm in vms {
                for result in ["success 0", "exit-code 1", "exit-code 3"] {
                    // The result of an earlier start only matters for the data of that start.
                    if result != "success 0" && (restored != "state" || !vm.is_empty()) {
                        continue;
                    }
                    for command in ["save", "continue", "start-from-disk", "remove", "resume"] {
                        let what = format!("{command}: {saved:?} {restored:?} {vm:?} {result:?}");
                        let host = Host::new();
                        for (name, kind) in [("saved", saved), ("restored", restored)] {
                            // With this result, the guest has not run since the save.
                            let is_new = name == "saved" || result == "exit-code 1";
                            host.put(name, kind, is_new && (name == "saved" || saved != "state"));
                        }
                        let (state, code) = result.split_once(' ').unwrap();
                        if state == "exit-code" {
                            host.set(&format!("units/{RESTORE}.ActiveState"), "failed");
                        }
                        host.set(&format!("units/{RESTORE}.Result"), state);
                        host.set(&format!("units/{RESTORE}.ExecMainStatus"), code);
                        if let Some((unit, state)) = vm.split_once(' ') {
                            host.set(&format!("units/{unit}.ActiveState"), "active");
                            fs::create_dir_all(host.path("run/vm1")).unwrap();
                            host.set("vm", state);
                            host.set("disk", "99");
                        }
                        if KEEPS_VARIABLES {
                            // It knows which data are the last ones.
                            let is_new = saved == "state" || result == "exit-code 1";
                            let is_saved = vm.is_empty() && is_new;
                            host.set("record", if is_saved { "saved" } else { "used" });
                        }
                        let (before, data) = (host.all(), host.data());
                        let done = host.run(&[command, "vm1"]);
                        assert!(
                            [Some(0), Some(1)].contains(&done.code),
                            "{what}: {}",
                            done.text
                        );
                        if done.text.contains("nothing was") {
                            assert_eq!(done.code, Some(1), "{what}: {}", done.text);
                            // Of a save that was killed at its beginning. Nobody needs it.
                            if !(KEEPS_VARIABLES && saved == "empty") {
                                assert_eq!(host.all(), before, "{what}: {}", done.text);
                            }
                        }
                        assert!(!host.is_corrupted(), "{what}: {}", done.text);
                        if command != "remove" || done.code == Some(1) {
                            let after = host.data();
                            assert!(
                                data.iter().all(|one| after.contains(one)),
                                "{what}: {after:?}"
                            );
                        }
                        if done.code == Some(0) {
                            let places = host.places_or_nothing();
                            let has = |name: &str| places.iter().any(|place| place == name);
                            match command {
                                "save" => {
                                    assert!(has("saved") && host.active().is_empty(), "{what}")
                                }
                                "remove" => assert!(vm.is_empty(), "{what}"),
                                "resume" => assert!(!vm.is_empty() && !has("saved"), "{what}"),
                                _ => {
                                    assert!(
                                        !has("saved") && !has("restored"),
                                        "{what}: {places:?}"
                                    );
                                    assert_eq!(host.active().len(), 1, "{what}");
                                }
                            }
                        }
                        count += 1;
                    }
                }
            }
        }
    }
    assert_eq!(count, 5 * 5 * (3 * 6 + 2));
}

impl Host {
    /// Creates `saved` or `restored`. Data that are not new have another number than the disk.
    pub(super) fn put(&self, name: &str, kind: &str, is_new: bool) {
        let path = self.file(name);
        match kind {
            "" => {}
            "link" => symlink("/nothing", path).unwrap(),
            _ => {
                fs::create_dir(&path).unwrap();
                let number = if is_new {
                    self.get("disk")
                } else {
                    "old\n".into()
                };
                if kind != "empty" {
                    fs::write(path.join(kind), number).unwrap();
                }
            }
        }
    }

    fn places_or_nothing(&self) -> Vec<String> {
        if self.path("vms/vm1").exists() {
            self.places()
        } else {
            Vec::new()
        }
    }
}

#[test]
fn the_script_is_executable() {
    let mode = File::open(format!("{EXAMPLES}/tivisor-vm"))
        .and_then(|file| file.metadata())
        .unwrap()
        .permissions()
        .mode();
    assert_ne!(mode & 0o100, 0);
}
