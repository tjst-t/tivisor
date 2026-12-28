//! A real process is killed at each step. This does not show what a loss of power does.

use std::cell::Cell;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::rc::Rc;
use std::time::{Duration, Instant};

use super::files::TestDirectory;
use super::vm::{Host, Record, Truth, Use, run};
use super::*;
use crate::directory::{Files, LoadError};

/// Calls something before each operation of the real files, and before the record is written.
struct Watched<'a> {
    directory: Directory,
    before: &'a dyn Fn(),
    /// Where the record is, and what the guest has heard.
    path: PathBuf,
}

impl Files for Watched<'_> {
    type File = fs::File;

    fn names(&self, max: usize) -> io::Result<Vec<Vec<u8>>> {
        self.directory.names(max)
    }
    fn load(&self, name: Name) -> Result<Vec<u8>, LoadError> {
        self.directory.load(name)
    }
    fn create(&self) -> io::Result<fs::File> {
        (self.before)();
        self.directory.create()
    }
    fn write(&self, file: &fs::File, data: &[u8]) -> io::Result<()> {
        (self.before)();
        let half = data.len() / 2;
        self.directory.write(file, &data[..half])?;
        (self.before)();
        self.directory.write(file, data)
    }
    fn sync(&self, file: &fs::File) -> io::Result<()> {
        (self.before)();
        self.directory.sync(file)
    }
    fn rename(&self, from: Name, to: Name) -> io::Result<()> {
        (self.before)();
        self.directory.rename(from, to)
    }
    fn remove(&self, name: Name) -> io::Result<()> {
        (self.before)();
        self.directory.remove(name)
    }
    fn sync_names(&self) -> io::Result<()> {
        (self.before)();
        self.directory.sync_names()
    }
}

impl Host for Rc<Watched<'_>> {
    fn write_record(&self, record: &Record) -> io::Result<()> {
        (self.before)();
        write_record(&self.path, record);
        Ok(())
    }

    fn confirmed(&self, value: u32) {
        write(&self.path, "heard", &value.to_string());
    }
}

/// Only whole files are visible.
fn write(directory: &Path, name: &str, text: &str) {
    fs::write(directory.join("next"), text).unwrap();
    fs::rename(directory.join("next"), directory.join(name)).unwrap();
}

fn write_record(directory: &Path, record: &Record) {
    let generation = record.recorded.generation.as_ref().unwrap();
    write(
        directory,
        "record",
        &format!("{generation} {}", record.is_in_use),
    );
}

fn read_record(directory: &Path) -> Record {
    let text = fs::read_to_string(directory.join("record")).unwrap();
    let (generation, is_in_use) = text.split_once(' ').unwrap();
    Record {
        is_in_use: is_in_use.parse().unwrap(),
        ..Record::stopped(&generation.parse().unwrap())
    }
}

/// The number of different ways to use the store.
const KINDS: u32 = 3;

/// One use of the store, and the values that it can have after it, from the first to the last.
fn uses(round: u32) -> (Use, Vec<u32>, Vec<u32>) {
    let value = round * 10;
    match round % KINDS {
        0 => (Use::Start, vec![value, value + 1], vec![value, value + 1]),
        1 => (Use::Restore(value), vec![value + 1], vec![value, value + 1]),
        _ => (Use::Change(value), vec![], vec![value]),
    }
}

const VARIABLE: &str = "TIVISOR_TEST_VARIABLES";

/// Runs the test below in a process of its own, which is killed after this number of steps.
fn use_until(directory: &Path, steps: usize, round: u32) -> Output {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--ignored", "--exact", "--test-threads=1"])
        .arg("tests::killed::use_in_another_process")
        .env(VARIABLE, format!("{steps}:{round}:{}", directory.display()))
        .stdin(Stdio::null());
    command.output().unwrap()
}

#[test]
#[ignore = "only a part of other tests"]
fn use_in_another_process() {
    let Ok(value) = std::env::var(VARIABLE) else {
        return;
    };
    let mut parts = value.splitn(3, ':');
    let mut next = || parts.next().unwrap();
    let left = Cell::new(next().parse::<usize>().unwrap());
    let round = next().parse().unwrap();
    let path = PathBuf::from(next());
    let before = || {
        let Some(next) = left.get().checked_sub(1) else {
            // SAFETY: the call has no memory operand.
            unsafe { libc::kill(libc::getpid(), libc::SIGKILL) };
            unreachable!("the process was killed");
        };
        left.set(next);
    };
    let mut record = read_record(&path);
    let heard = fs::read_to_string(path.join("heard")).unwrap();
    let host = Rc::new(Watched {
        directory: Directory::open(&path.join("store")).unwrap(),
        before: &before,
        path,
    });
    let (how, changes, _) = uses(round);
    let mut truth = Truth::of(heard.parse().unwrap());
    run(&host, &mut record, &mut truth, how, &changes).unwrap();
    before();
}

/// Kills a process at each step in turn, until it was killed `count` times. Each one starts with what
/// the one before has left.
fn kill_while_using(count: usize) {
    let test = TestDirectory::new();
    let store = test.0.join("store");
    fs::create_dir(&store).unwrap();
    fs::set_permissions(&store, fs::Permissions::from_mode(0o700)).unwrap();
    let (first, data) = file(number(1, 1), 1);
    let path = store.join(format!("{:016x}-{:016x}.valid", 1, 1));
    fs::write(&path, data).unwrap();
    // Whatever the umask is.
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    write_record(&test.0, &Record::stopped(&first));
    write(&test.0, "heard", "1");

    let locked = || {
        let directory = Directory::open(&store).unwrap();
        Locked::lock(directory, Instant::now() + Duration::from_secs(60)).unwrap()
    };
    let mut current = 1;
    let mut killed = 0;
    let mut not_killed = 0;
    let mut round = 1;
    let mut steps = 0;
    while killed < count {
        // A stop at a later step than before, until the use has come to its end.
        let output = use_until(&test.0, steps, round);
        let is_killed = output.status.signal() == Some(libc::SIGKILL);
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(is_killed || output.status.success(), "{text}");
        let (_, _, values) = uses(round);
        let all = [&[current][..], &values].concat();
        let heard = fs::read_to_string(test.0.join("heard")).unwrap();
        let heard: u32 = heard.parse().unwrap();
        let record = read_record(&test.0);
        let opened = locked().open(record.recorded.clone()).unwrap();
        let candidate = opened.candidate().unwrap();
        assert!(record.accepts(&candidate.generation));
        let found = value(&candidate.content);
        let position = |value| all.iter().position(|v| *v == value);
        let (found_at, heard_at) = (position(found).unwrap(), position(heard).unwrap());
        assert!(found_at >= heard_at, "{found} after {heard}, step {steps}");
        assert!(is_killed || found == *all.last().unwrap());
        // For the next process, and so that the values are always in this order.
        current = found;
        write(&test.0, "heard", &found.to_string());
        drop(opened);
        match is_killed {
            true => {
                killed += 1;
                steps += 1;
                // The next value has to differ from this one.
                round += KINDS;
            }
            false => {
                not_killed += 1;
                steps = 0;
                round += 1;
            }
        }
    }
    println!("{killed} were killed, and {not_killed} have come to their end");
    // Every kind of use has come to its end, so no step was left out.
    assert!(not_killed >= KINDS);
}

#[test]
fn a_killed_process_leaves_the_variables_before_or_after_the_change() {
    kill_while_using(100);
}

#[test]
#[ignore = "takes a minute"]
fn a_killed_process_leaves_the_variables_before_or_after_the_change_long() {
    kill_while_using(2000);
}
