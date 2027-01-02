//! `scripts/try-ubuntu.sh`, with programs that imitate TiVisor, the network and the download.
//!
//! No KVM and no network are needed. The locks are real. Nothing here checks the real VM: follow
//! docs/try-ubuntu.md for that.

use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[path = "common/directory.rs"]
mod directory;
use directory::Directory;

const SCRIPT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts/try-ubuntu.sh");

/// Has the name of each program. @ROOT@ is the directory of the test.
///
/// The file `block` stops the download as long as it exists, and `no-download` lets it fail. The VM
/// runs until there is the file `off`, and does not answer while there is the file `no-answer`. The
/// sockets are normal files, see [`Host::new`].
const PROGRAMS: &str = r##"#!/bin/sh
set -eu
root=@ROOT@
case ${0##*/} in
tivisor)
    case $1 in
    check) ;;
    run)
        : >api/socket
        while [ -e "$root" ] && [ ! -e "$root/off" ]; do /usr/bin/sleep 0.02; done
        ;;
    status) echo status >>"$root/asked"; [ ! -e "$root/no-answer" ] ;;
    console) echo "console of the VM" ;;
    esac
    ;;
curl)
    while [ "$1" != --output ]; do shift; done
    echo download >>"$root/log"
    while [ -e "$root/block" ]; do /usr/bin/sleep 0.02; done
    [ ! -e "$root/no-download" ] || exit 22
    printf image >"$2"
    ;;
genisoimage) : >"$3" ;;
openssl) echo hash ;;
ssh-keygen)
    while [ "$1" != -f ]; do shift; done
    echo key | tee "$2" >"$2.pub"
    ;;
qemu-img) while [ $# -gt 1 ]; do shift; done; echo disk >"$1" ;;
unshare)
    while [ "${1#--}" != "$1" ]; do shift; done
    [ "$1" = ip ] || export NEW_NAMESPACE=yes
    exec "$@"
    ;;
readlink) echo "net:${NEW_NAMESPACE-}" ;;
ip) ;;
setpriv)
    while [ "${1#--}" != "$1" ]; do
        [ "$1" != --pdeathsig ] || shift
        shift
    done
    exec "$@"
    ;;
socat)
    [ -e "$root/no-socket" ] || : >ssh.sock
    while [ -e "$root" ]; do /usr/bin/sleep 0.1; done
    ;;
ssh)
    [ -e ssh.sock ] && [ -s id_ed25519 ] || exit 9
    shift 3
    echo "in the guest: $*"
    ;;
flock) echo "$*" >>"$root/locks"; exec /usr/bin/flock "$@" ;;
# Not the short time of the script, so that a wait for something that never comes is over soon.
sleep) /usr/bin/sleep 0.02 ;;
esac
"##;

struct Host(Directory);

/// A command, and everything that it has started.
struct Started {
    child: Child,
    errors: Arc<Mutex<String>>,
    reader: Option<thread::JoinHandle<()>>,
}

impl Drop for Started {
    fn drop(&mut self) {
        self.signal(libc::SIGKILL);
        let _ = self.child.wait();
    }
}

impl Started {
    fn signal(&self, signal: libc::c_int) {
        // SAFETY: this only sends a signal to the process group of the child, which was not waited for.
        unsafe { libc::kill(-(self.child.id() as libc::pid_t), signal) };
    }

    fn has_ended(&mut self) -> bool {
        self.child.try_wait().unwrap().is_some()
    }

    /// Waits until it has said that it waits for the VM.
    #[track_caller]
    fn waits(&mut self) {
        let start = Instant::now();
        while *self.errors.lock().unwrap() != WAITS {
            let errors = self.errors.lock().unwrap().clone();
            assert!(!self.has_ended(), "it has ended: {errors}");
            assert!(start.elapsed() < Duration::from_secs(60), "{errors}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// The exit code, the output and the errors.
    fn end(mut self) -> (Option<i32>, String, String) {
        let start = Instant::now();
        while !self.has_ended() {
            assert!(start.elapsed() < Duration::from_secs(60), "it does not end");
            thread::sleep(Duration::from_millis(5));
        }
        let code = self.child.wait().unwrap().code();
        let mut output = String::new();
        let mut stdout = self.child.stdout.take().unwrap();
        stdout.read_to_string(&mut output).unwrap();
        self.reader.take().unwrap().join().unwrap();
        let errors = self.errors.lock().unwrap().clone();
        (code, output, errors)
    }
}

const WAITS: &str = "The VM has not started yet, so this waits for it. Ctrl-C ends this.\n";
const NOT_RUNNING: &str = "error: the VM is not running. Run: scripts/try-ubuntu.sh start\n";
const RUNNING: &str = "error: the VM is running, or a start prepares it\n";

impl Host {
    fn new() -> Self {
        let host = Self(Directory::new_in(&std::env::temp_dir()));
        let root = host.0.0.to_str().unwrap();
        for directory in ["bin", "scripts", "programs"] {
            fs::create_dir(host.path(directory)).unwrap();
        }
        let mut script = fs::read_to_string(SCRIPT).unwrap();
        // The checksum of the word that the imitated download contains.
        let sum = Command::new("sh")
            .args(["-c", "printf image | sha256sum | cut -d' ' -f1"])
            .output()
            .unwrap();
        let sum = String::from_utf8(sum.stdout).unwrap();
        for name in ["image", "kernel", "initramfs"] {
            let start = script.find(&format!("\n{name}_sum=")).unwrap() + 1;
            let end = start + script[start..].find('\n').unwrap();
            script.replace_range(start..end, &format!("{name}_sum={}", sum.trim()));
        }
        // A shell cannot create a socket.
        let script = script.replace("[ -S ", "[ -e ");
        assert!(script.contains("/dev/net/tun"));
        let script = script.replace("/dev/net/tun", &format!("{root}/tun"));
        host.set("tun", "");
        host.set("log", "");
        host.set("new-script", &script);
        host.set("new-programs", &PROGRAMS.replace("@ROOT@", root));
        // Another process writes the files, see `systemd_script.rs`.
        for (from, to) in [
            ("new-script", "scripts/try-ubuntu.sh"),
            ("new-programs", "bin/tivisor"),
        ] {
            let mut install = Command::new("install");
            install.args(["-m", "755", from, to]).current_dir(root);
            assert!(install.status().unwrap().success());
        }
        for name in [
            "curl",
            "genisoimage",
            "openssl",
            "ssh-keygen",
            "qemu-img",
            "unshare",
            "readlink",
            "ip",
            "setpriv",
            "socat",
            "ssh",
            "sleep",
            "flock",
        ] {
            symlink("../bin/tivisor", host.path("programs").join(name)).unwrap();
        }
        host
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.0.join(name)
    }

    /// A file of the VM.
    fn file(&self, name: &str) -> PathBuf {
        self.path(".tmp/try-ubuntu").join(name)
    }

    fn set(&self, name: &str, text: &str) {
        fs::write(self.path(name), text).unwrap();
    }

    fn remove(&self, name: &str) {
        fs::remove_file(self.path(name)).unwrap();
    }

    fn spawn(&self, arguments: &[&str]) -> Started {
        let path = format!(
            "{}:/usr/sbin:/usr/bin:/sbin:/bin",
            self.path("programs").display()
        );
        let mut command = Command::new(self.path("scripts/try-ubuntu.sh"));
        command.args(arguments).env("PATH", path).process_group(0);
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().unwrap();
        let errors = Arc::<Mutex<String>>::default();
        let all = Arc::clone(&errors);
        let stderr = BufReader::new(child.stderr.take().unwrap());
        let reader = thread::spawn(move || {
            for line in stderr.lines() {
                *all.lock().unwrap() += &(line.unwrap() + "\n");
            }
        });
        Started {
            child,
            errors,
            reader: Some(reader),
        }
    }

    fn run(&self, arguments: &[&str]) -> (Option<i32>, String, String) {
        self.spawn(arguments).end()
    }

    /// Waits until the programs have written so many lines to this file.
    #[track_caller]
    fn wait_for_lines(&self, name: &str, count: usize) {
        self.wait(name);
        let start = Instant::now();
        while fs::read_to_string(self.path(name)).unwrap().lines().count() < count {
            assert!(start.elapsed() < Duration::from_secs(60), "{name}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[track_caller]
    fn wait(&self, name: &str) {
        let start = Instant::now();
        while !self.path(name).exists() {
            assert!(
                start.elapsed() < Duration::from_secs(60),
                "{name} does not come"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// As another terminal that looks whether the VM runs, but for longer.
    fn hold(&self, name: &str) -> File {
        self.lock(name, libc::LOCK_SH)
    }

    fn lock(&self, name: &str, kind: libc::c_int) -> File {
        fs::create_dir_all(self.file("")).unwrap();
        let file = File::create(self.file(name)).unwrap();
        // SAFETY: the descriptor is open.
        assert_eq!(unsafe { libc::flock(file.as_raw_fd(), kind) }, 0);
        file
    }

    fn start(&self) -> Started {
        let vm = self.spawn(&["start", "--direct"]);
        self.wait(".tmp/try-ubuntu/api/socket");
        vm
    }
}

/// #398: a look at the lock made `start` fail, as if the VM was running.
#[test]
fn a_start_while_others_look_whether_the_vm_runs() {
    for lock in ["lock", "start.lock"] {
        let host = Host::new();
        let held = host.hold(lock);
        let mut vm = host.spawn(&["start", "--direct"]);
        host.wait_for_lines("locks", if lock == "lock" { 2 } else { 1 });
        thread::sleep(Duration::from_millis(400));
        assert!(!vm.has_ended(), "{:?}", vm.end());
        drop(held);
        host.wait(".tmp/try-ubuntu/api/socket");
        host.set("off", "");
        let (code, _, errors) = vm.end();
        assert_eq!((code, &*errors), (Some(0), ""));
    }
}

/// Several terminals can look at the same time. None of them may take another one for the VM.
#[test]
fn others_that_look_are_not_the_vm() {
    let host = Host::new();
    let _held = ["lock", "start.lock"].map(|name| host.hold(name));
    for command in ["ssh", "console", "save"] {
        assert_eq!(
            host.run(&[command]),
            (Some(1), "".into(), NOT_RUNNING.into())
        );
    }
}

/// A VM that was killed leaves its sockets.
#[test]
fn sockets_of_an_earlier_vm() {
    let host = Host::new();
    fs::create_dir_all(host.file("api")).unwrap();
    for name in ["ssh.sock", "api/socket"] {
        fs::write(host.file(name), "").unwrap();
    }
    for command in ["ssh", "console", "save"] {
        assert_eq!(
            host.run(&[command]),
            (Some(1), "".into(), NOT_RUNNING.into())
        );
    }
    // A new start has not removed them yet.
    let start = host.lock("start.lock", libc::LOCK_EX);
    let mut waiting = ["ssh", "console"].map(|command| host.spawn(&[command]));
    waiting.iter_mut().for_each(Started::waits);
    drop(start);
    for command in waiting {
        let expected = format!("{WAITS}{NOT_RUNNING}");
        assert_eq!(command.end(), (Some(1), "".into(), expected));
    }
}

/// This is neither a VM that runs, nor one that does not.
#[test]
fn a_lock_that_cannot_be_used() {
    for lock in ["lock", "start.lock"] {
        for command in ["ssh", "console", "save"] {
            let host = Host::new();
            fs::create_dir_all(host.file("")).unwrap();
            // Also root cannot open this.
            symlink("missing/lock", host.file(lock)).unwrap();
            let (code, output, errors) = host.run(&[command]);
            assert_eq!((code, &*output), (Some(1), ""), "{errors}");
            // `save` does not need the other one.
            let expected = match (command, lock) {
                ("save", "start.lock") => NOT_RUNNING,
                _ => "error: nobody can tell whether the VM runs, because flock cannot use",
            };
            assert_eq!(errors.matches("error: ").count(), 1, "{errors}");
            assert!(errors.contains(expected), "{errors}");
        }
    }
}

/// What `start` checks can change until it has the locks.
#[test]
fn a_vm_that_is_saved_while_a_start_waits() {
    let host = Host::new();
    let held = host.hold("lock");
    let vm = host.spawn(&["start", "--direct"]);
    // It waits for the second lock.
    host.wait_for_lines("locks", 2);
    thread::sleep(Duration::from_millis(400));
    fs::create_dir(host.file("saved")).unwrap();
    drop(held);
    let (code, _, errors) = vm.end();
    assert_eq!(code, Some(1), "{errors}");
    assert!(
        errors.starts_with("error: there is a saved VM."),
        "{errors}"
    );
    assert!(!host.file("disk.raw").exists());
}

#[test]
fn many_logins_at_the_same_time_as_a_start() {
    for _ in 0..5 {
        let host = Host::new();
        host.set("block", "");
        let vm = host.spawn(&["start", "--direct"]);
        // From here on, the start has the lock.
        host.wait_for_lines("log", 1);
        let mut logins: Vec<_> = (0..6)
            .map(|_| host.spawn(&["ssh", "uname", "-a"]))
            .collect();
        let mut console = host.spawn(&["console"]);
        logins.iter_mut().for_each(Started::waits);
        console.waits();
        host.remove("block");
        for login in logins {
            let (code, output, errors) = login.end();
            assert_eq!(code, Some(0), "{errors}");
            // The output is only that of the command.
            assert_eq!(output, "in the guest: uname -a\n");
            assert_eq!(errors, WAITS);
        }
        let (code, output, errors) = console.end();
        assert_eq!((code, &*errors), (Some(0), WAITS));
        assert!(output.ends_with("console of the VM\n"), "{output}");
        host.set("off", "");
        let (code, _, errors) = vm.end();
        assert_eq!((code, &*errors), (Some(0), ""));
        assert_eq!(host.run(&["ssh"]), (Some(1), "".into(), NOT_RUNNING.into()));
    }
}

/// Otherwise a login would wait for ever.
#[test]
fn a_start_that_fails_ends_the_wait() {
    let host = Host::new();
    host.set("block", "");
    host.set("no-download", "");
    let vm = host.spawn(&["start", "--direct"]);
    host.wait_for_lines("log", 1);
    let mut interrupted = host.spawn(&["ssh"]);
    let mut waiting = [host.spawn(&["ssh"]), host.spawn(&["console"])];
    interrupted.waits();
    waiting.iter_mut().for_each(Started::waits);
    let start = Instant::now();
    interrupted.signal(libc::SIGINT);
    let (code, _, errors) = interrupted.end();
    assert_ne!(code, Some(0), "{errors}");
    assert!(start.elapsed() < Duration::from_secs(5));
    host.remove("block");
    for command in waiting {
        let (code, output, errors) = command.end();
        assert_eq!((code, &*output), (Some(1), ""));
        assert_eq!(errors, format!("{WAITS}{NOT_RUNNING}"));
    }
    assert_ne!(vm.end().0, Some(0));
}

#[test]
fn a_vm_without_its_socket() {
    let host = Host::new();
    host.set("no-socket", "");
    let _vm = host.start();
    let (code, _, errors) = host.run(&["ssh"]);
    assert_eq!(code, Some(1), "{errors}");
    assert!(errors.contains("ssh.sock does not work"), "{errors}");
}

/// The socket exists before TiVisor accepts connections (#416).
#[test]
fn the_console_waits_until_the_vm_answers() {
    let host = Host::new();
    host.set("no-answer", "");
    let _vm = host.start();
    let mut console = host.spawn(&["console"]);
    console.waits();
    // It asks several times.
    host.wait_for_lines("asked", 3);
    assert!(!console.has_ended(), "{:?}", console.end());
    // The socket for SSH is another one.
    assert_eq!(host.run(&["ssh", "uname"]).0, Some(0));
    host.remove("no-answer");
    let (code, output, errors) = console.end();
    assert_eq!((code, &*errors), (Some(0), WAITS));
    assert!(output.ends_with("console of the VM\n"), "{output}");
}

/// If the VM ends before it has answered, nobody waits for the answer any more.
#[test]
fn the_console_does_not_wait_for_a_vm_that_has_ended() {
    let host = Host::new();
    host.set("no-answer", "");
    let vm = host.start();
    let mut console = host.spawn(&["console"]);
    console.waits();
    host.wait_for_lines("asked", 3);
    let start = Instant::now();
    host.set("off", "");
    let (code, output, errors) = console.end();
    assert_eq!((code, &*output), (Some(1), ""));
    assert_eq!(errors, format!("{WAITS}{NOT_RUNNING}"));
    // Without this, it gives up after 30 seconds.
    assert!(start.elapsed() < Duration::from_secs(15));
    assert_eq!(vm.end().0, Some(0));
}

#[test]
fn a_running_vm_is_not_disturbed() {
    let host = Host::new();
    let mut vm = host.start();
    for arguments in [&["start", "--direct"][..], &["restore"], &["remove"]] {
        assert_eq!(host.run(arguments), (Some(1), "".into(), RUNNING.into()));
    }
    let (code, output, errors) = host.run(&["ssh"]);
    assert_eq!((code, &*errors), (Some(0), ""), "{output}");
    assert!(!vm.has_ended() && host.file("disk.raw").exists());
}

/// #403: this must not only fail after a long download.
#[test]
fn a_host_without_access_to_the_network_device() {
    for exists in [true, false] {
        let host = Host::new();
        match exists {
            true => {
                let mode = fs::Permissions::from_mode(0o444);
                fs::set_permissions(host.path("tun"), mode).unwrap();
            }
            false => host.remove("tun"),
        }
        let (code, output, errors) = host.run(&["start", "--direct"]);
        assert_eq!((code, &*output), (Some(1), ""), "{errors}");
        assert!(errors.starts_with("error: you cannot use "), "{errors}");
        assert!(errors.contains("modprobe tun"), "{errors}");
        assert!(!host.path("tun").exists() || exists, "it was created");
        assert_eq!(fs::read_to_string(host.path("log")).unwrap(), "");
    }
}
