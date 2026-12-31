//! One version of `tivisor` saves a VM, and a newer one continues it (S-L3, D-14). Everything is as a
//! user does it, only with the commands.
//!
//! `scripts/release-compat.sh` runs this with the program of a release. In `cargo test`, both are the
//! same program, which only shows that the test itself works.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::thread;
use std::time::{Duration, Instant};

#[macro_use]
mod common;
#[path = "common/boot.rs"]
mod boot;
#[path = "common/busy_linux.rs"]
mod busy_linux;
#[path = "common/directory.rs"]
mod directory;
#[path = "common/efi.rs"]
mod efi;
#[path = "common/linux_events.rs"]
mod linux_events;
#[path = "common/programs.rs"]
mod programs;
#[path = "common/remote.rs"]
mod remote;
#[path = "common/stuck.rs"]
mod stuck;
#[path = "common/uefi.rs"]
mod uefi;
#[path = "common/wait.rs"]
mod wait;
#[path = "common/writing_linux.rs"]
mod writing_linux;
use boot::{has_no_problems, has_no_problems_with_firmware, program_output};
use busy_linux::VCPUS;
use directory::Directory;
use writing_linux::{BLOCKS, LETTER, SIZE, check_disk, initramfs};

/// Only for something that has gone wrong, also on a busy host.
const TIMEOUT: Duration = Duration::from_secs(600);
const COMMAND_LINE: &str = "console=ttyS0 panic=-1";
/// With so many letters, a process has used all of its blocks since the start of Linux.
const ALL_BLOCKS: usize = BLOCKS / LETTER as usize + 1;
/// The first line of Linux has this.
const START: &str = "Linux version";

/// A VM that writes to its disk all the time, in one process after another.
struct Vm {
    directory: Directory,
    sockets: Directory,
    with_firmware: bool,
    /// How often it was saved and restored.
    moves: u32,
    process: Option<Child>,
}

impl Vm {
    fn new(with_firmware: bool) -> Self {
        let directory = Directory::new_in(Path::new(env!("CARGO_TARGET_TMPDIR")));
        let vm = Self {
            directory,
            sockets: Directory::for_sockets(),
            with_firmware,
            moves: 0,
            process: None,
        };
        fs::write(vm.path("disk"), vec![0; SIZE]).unwrap();
        if with_firmware {
            fs::write(vm.path("firmware"), uefi::firmware()).unwrap();
            let (disk, initramfs) = (vm.path("boot-disk"), initramfs('b'));
            efi::create_linux_disk(&disk, &boot::kernel(), &initramfs, COMMAND_LINE);
            vm.run_to_end(vm.tivisor("ownership").arg("create").arg(vm.path("record")));
        } else {
            fs::write(vm.path("kernel"), boot::kernel()).unwrap();
            fs::write(vm.path("initramfs"), initramfs('a')).unwrap();
        }
        vm
    }

    fn path(&self, name: &str) -> PathBuf {
        self.directory.0.join(name)
    }

    fn socket(&self) -> PathBuf {
        self.sockets.0.join("api")
    }

    /// With the program that this process of the VM uses.
    fn tivisor(&self, name: &str) -> Command {
        let mut command = Command::new(programs::of_move(self.moves));
        command.arg(name);
        command
    }

    fn run_to_end(&self, command: &mut Command) {
        let result = command.output().unwrap();
        assert!(result.status.success(), "{result:?}\n{}", self.describe());
    }

    /// Starts the first process, or the one after a save.
    fn start(&mut self) {
        let mut command = if self.moves == 0 {
            let mut command = self.tivisor("run");
            command.args([&*format!("--cpus={VCPUS}"), "--memory-mib=256"]);
            if self.with_firmware {
                command.arg("--firmware").arg(self.path("firmware"));
            }
            command
        } else {
            let mut command = self.tivisor("restore");
            command.arg(self.path(&format!("saved-{}", self.moves)));
            command
        };
        // Together, the two VMs have most of what a saved disk can have.
        if self.with_firmware {
            command.arg("--read-only-disk").arg(self.path("boot-disk"));
            command.arg("--disk-with");
            command.arg(format!("discard,file={}", self.path("disk").display()));
            command.arg("--ownership").arg(self.path("record"));
            command.args(["--ownership-claim", "continues"]);
        } else {
            command.arg("--kernel").arg(self.path("kernel"));
            command.arg("--initramfs").arg(self.path("initramfs"));
            command.arg("--cmdline").arg(COMMAND_LINE);
            command.arg("--disk").arg(self.path("disk"));
        }
        command.arg("--api").arg(self.socket());
        command.stdout(File::create(self.path("output")).unwrap());
        command.stderr(File::create(self.path("messages")).unwrap());
        self.process = Some(command.spawn().unwrap());
    }

    fn output(&self) -> String {
        String::from_utf8_lossy(&fs::read(self.path("output")).unwrap()).into_owned()
    }

    fn describe(&self) -> String {
        let messages = fs::read(self.path("messages")).unwrap_or_default();
        let output = fs::read(self.path("output")).unwrap_or_default();
        let [messages, output] =
            [messages, output].map(|t| String::from_utf8_lossy(&t).into_owned());
        format!("after {} moves:\n{messages}\n{output}", self.moves)
    }

    /// Waits until Linux has started this many times in this process, and until each process of the
    /// guest has then printed at least so many letters.
    fn wait_for(&mut self, starts: usize, letters: usize) {
        let begin = Instant::now();
        loop {
            let ended = self.process.as_mut().unwrap().try_wait().unwrap();
            assert!(ended.is_none(), "{ended:?} {}", self.describe());
            let output = self.output();
            let found = output.matches(START).count();
            assert!(found <= starts, "{}", self.describe());
            if found == starts {
                let mut last = output.rsplit(START).next().unwrap();
                if starts > 0 {
                    // The rest of that line is from the kernel too.
                    last = last.split_once('\n').map_or("", |(_, last)| last);
                }
                let last = program_output(last);
                // Something that the guest has read was wrong, or a system call has failed.
                assert!(!last.contains('X'), "{}", self.describe());
                let mut counts = (b'a'..).take(VCPUS as usize);
                if counts.all(|letter| last.bytes().filter(|&b| b == letter).count() >= letters) {
                    return;
                }
            }
            assert!(begin.elapsed() < TIMEOUT, "{}", self.describe());
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn ask(&self, name: &str) {
        self.run_to_end(self.tivisor(name).arg("--api").arg(self.socket()));
    }

    /// The process has ended without a problem.
    fn check_end(&mut self) {
        let status = self.process.take().unwrap().wait().unwrap();
        assert!(status.success(), "{status} {}", self.describe());
        if self.with_firmware {
            has_no_problems_with_firmware(&self.output());
        } else {
            has_no_problems(&self.output());
        }
    }

    /// Saves the VM with the version that runs it. The next process is one of the new version.
    fn move_to_next(&mut self) {
        let saved = self.path(&format!("saved-{}", self.moves + 1));
        let mut save = self.tivisor("save");
        save.arg("--api").arg(self.socket()).arg(&saved);
        // A slow host is no reason to fail.
        save.args(["--terminate", "--timeout-seconds=600"]);
        self.run_to_end(&mut save);
        self.check_end();
        let saved_by = programs::version(self.moves);
        self.moves += 1;
        // The new version tells which one has saved the VM.
        let shown = self.tivisor("saved").arg("show").arg(saved).output();
        let shown = String::from_utf8(shown.unwrap().stdout).unwrap();
        let line = shown.lines().find_map(|l| l.strip_prefix("Saved by:"));
        assert_eq!(line.map(str::trim), Some(&*saved_by), "{shown}");
        self.start();
    }
}

impl Drop for Vm {
    fn drop(&mut self) {
        if let Some(process) = &mut self.process {
            let _ = process.kill();
            let _ = process.wait();
        }
    }
}

fn move_to_the_new_version(with_firmware: bool) {
    let mut vm = Vm::new(with_firmware);
    vm.start();
    vm.wait_for(1, ALL_BLOCKS);

    vm.move_to_next();
    // It is the same guest, which goes on.
    vm.wait_for(0, ALL_BLOCKS);
    // Everything that the guest needs for a new start is there too.
    vm.ask("reset");
    vm.wait_for(1, ALL_BLOCKS);

    // What the new version has restored, it can also save.
    vm.move_to_next();
    vm.wait_for(0, 1);
    let before = check_disk_of_paused(&vm);
    vm.ask("resume");
    vm.wait_for(0, 2 * ALL_BLOCKS);
    vm.ask("terminate");
    vm.check_end();
    let after = check_disk(&vm.path("disk"));
    assert!(
        after
            .iter()
            .zip(&before)
            .all(|(after, before)| after > before),
        "{before:?} {after:?}"
    );
    let [old, new] = [0, 1].map(programs::describe);
    println!("firmware: {with_firmware}, saved by {old}, continued by {new}");
}

/// Pauses the VM, and returns the last number that each process has written.
fn check_disk_of_paused(vm: &Vm) -> Vec<u64> {
    vm.ask("pause");
    let begin = Instant::now();
    // The devices of a paused VM go on, so a write can still come.
    loop {
        thread::sleep(Duration::from_millis(100));
        let content = || fs::read(vm.path("disk")).unwrap();
        let first = content();
        thread::sleep(Duration::from_millis(100));
        if first == content() {
            return check_disk(&vm.path("disk"));
        }
        assert!(begin.elapsed() < TIMEOUT, "{}", vm.describe());
    }
}

/// A release that does not know ports for hotplug refuses a VM that has them before it changes anything.
/// The user can then use the newer version.
#[test]
fn an_old_version_refuses_ports_for_hotplug() {
    const STATE: &[u8] = include_bytes!("saved_formats/current/direct.state");
    const WITH_PORTS: &[u8] = include_bytes!("saved_formats/current/direct_hotplug.state");
    const RAM: &[u8] = include_bytes!("saved_formats/current/direct.ram");
    const UNKNOWN: &str = "the kind of a device";
    let version = programs::version(0);
    let directory = Directory::new_in(Path::new(env!("CARGO_TARGET_TMPDIR")));
    let kernel = directory.0.join("kernel");
    fs::write(&kernel, boot::kernel()).unwrap();
    for (name, state) in [("without", STATE), ("with", WITH_PORTS)] {
        let saved = directory.0.join(name);
        fs::create_dir(&saved).unwrap();
        let files = [("ram", RAM), ("state", state)];
        for (name, content) in files {
            fs::write(saved.join(name), content).unwrap();
        }
        let mut command = Command::new(programs::of_move(0));
        command.arg("restore").arg(&saved);
        command.arg("--kernel").arg(&kernel);
        let result = command.output().unwrap();
        let messages = String::from_utf8_lossy(&result.stderr);
        assert_eq!(result.status.code(), Some(1), "{version}: {messages}");
        // These VMs exist nowhere, so every version refuses them. This is the reason only with the ports.
        let expected = name == "with" && version.starts_with("tivisor 0.1.");
        assert_eq!(
            messages.contains(UNKNOWN),
            expected,
            "{version}: {messages}"
        );
        println!("{version}, {name} ports: {messages}");
        if name == "with" && !expected {
            println!("NOT TESTED, this is not an old version that does not know the ports");
        }
        let entries = fs::read_dir(&saved).unwrap();
        let mut names: Vec<_> = entries.map(|e| e.unwrap().file_name()).collect();
        names.sort();
        assert_eq!(names, files.map(|(name, _)| name));
        for (name, content) in files {
            assert!(fs::read(saved.join(name)).unwrap() == content, "{name}");
        }
    }
}

#[test]
fn a_linux_goes_on_in_the_new_version() {
    move_to_the_new_version(false);
}

#[test]
fn a_linux_with_firmware_goes_on_in_the_new_version() {
    move_to_the_new_version(true);
}
