//! The ownership record with several processes.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::Duration;
use std::{env, ffi, fs, io};

use tivisor::ownership::{
    Cause, Claim, Contents, FileStore, Generations, HostId, LockError, Owner, Problems, Record,
    RecordStore, ReplaceError, StartRequest, Started, Unverified, Usage, begin, finish,
};

/// Is removed with everything in it.
struct Directory(PathBuf);

impl Directory {
    fn new() -> Self {
        let template = env::temp_dir().join("tivisor-ownership-XXXXXX");
        let template = ffi::CString::new(template.into_os_string().into_vec()).unwrap();
        let name = template.into_raw();
        // SAFETY: the name ends with a zero, and only its last characters change.
        let failed = unsafe { libc::mkdtemp(name) }.is_null();
        // SAFETY: it comes from `into_raw`, and has the same length.
        let name = unsafe { ffi::CString::from_raw(name) };
        assert!(!failed, "{}", io::Error::last_os_error());
        Self(ffi::OsString::from_vec(name.into_bytes()).into())
    }

    fn store(&self) -> FileStore {
        open(&self.0)
    }
}

/// With other tests on the same disk, the usual time to wait can be too short.
fn open(path: &Path) -> FileStore {
    let store = FileStore::open(path).unwrap();
    store.with_timeout(Duration::from_secs(600))
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn record(number: u64) -> Record {
    // Different lengths, so that a mixture would be found.
    let host = vec![number as u8; 1 + number as usize * 37 % 255];
    let contents = Contents {
        owner: Owner {
            host: HostId::new(&host).unwrap(),
            number,
        },
        generations: Generations::default(),
        variables_chosen: false,
        usage: Usage::Stopped,
        generation_id: [number as u8; 16],
        rollback: None,
        saved_state: None,
    };
    Record::new(contents).unwrap()
}

fn request(cause: Cause) -> StartRequest {
    StartRequest {
        host: HostId::new(b"host").unwrap(),
        number: None,
        cause,
        restored: None,
        found: Generations::default(),
        variables: None,
        unverified: Unverified::Start,
        new_generation_id: [7; 16],
    }
}

const VARIABLE: &str = "TIVISOR_TEST_OWNERSHIP";

/// Another process that runs one of the ignored tests. It is killed at the end.
struct Process {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

impl Process {
    /// Returns when the test has written "ready".
    fn start(test: &str, directory: &Path) -> Self {
        let mut command = Command::new(env::current_exe().unwrap());
        command
            .args(["--ignored", "--exact", "--nocapture", "--test-threads=1"])
            .arg(test)
            .env(VARIABLE, directory)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        let mut child = command.spawn().unwrap();
        let input = child.stdin.take().unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        let mut process = Self {
            child,
            input,
            output,
        };
        // The test program writes something before, also on the same line.
        while !process.line().ends_with("ready") {}
        process
    }

    fn line(&mut self) -> String {
        let mut line = String::new();
        let len = self.output.read_line(&mut line).unwrap();
        assert!(len > 0, "the other process ended");
        line.trim_end().to_owned()
    }

    fn send(&mut self, line: &str) {
        writeln!(self.input, "{line}").unwrap();
    }

    fn kill(&mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The directory, if this is the other process.
fn from_parent() -> Option<FileStore> {
    let path = env::var_os(VARIABLE)?;
    Some(open(path.as_ref()))
}

#[test]
#[ignore = "only a part of other tests"]
fn change_when_told() {
    let Some(store) = from_parent() else {
        return;
    };
    println!("ready");
    let mut expected = None;
    for line in io::stdin().lines() {
        match line.unwrap().as_str() {
            "read" => {
                expected = store.read().unwrap().map(|record| record.revision());
                println!("{expected:?}");
            }
            "change" => {
                let new = record(1 + u64::from(std::process::id()));
                match store.replace(expected, &new) {
                    Ok(()) => println!("{:?}", Some(new.revision())),
                    Err(ReplaceError::Conflict) => println!("conflict"),
                    Err(e) => panic!("{e}"),
                }
            }
            other => panic!("{other}"),
        }
    }
}

/// Two processes change the same record, `rounds` times.
fn two_processes_compete(rounds: usize) {
    let directory = Directory::new();
    let mut processes = [(); 2].map(|()| Process::start("change_when_told", &directory.0));
    let mut stored = "None".to_owned();
    let mut wins = [0; 2];
    for round in 0..rounds {
        // Both have read the same record before one of them changes it.
        processes.iter_mut().for_each(|p| p.send("read"));
        for process in &mut processes {
            assert_eq!(process.line(), stored, "round {round}");
        }
        // Each is the first one that hears it, in turn.
        let first = round % 2;
        processes[first].send("change");
        processes[1 - first].send("change");
        let results = [0, 1].map(|i| processes[i].line());
        let winners: Vec<_> = (0..2).filter(|i| results[*i] != "conflict").collect();
        let [winner] = winners[..] else {
            panic!("round {round}: {results:?}");
        };
        wins[winner] += 1;
        stored.clone_from(&results[winner]);
    }
    println!("the two processes succeeded {wins:?} times");
}

#[test]
fn only_one_of_two_processes_changes_the_record() {
    two_processes_compete(200);
}

#[test]
#[ignore = "takes minutes"]
fn only_one_of_two_processes_changes_the_record_long() {
    two_processes_compete(10_000);
}

#[test]
#[ignore = "only a part of other tests"]
fn change_until_killed() {
    let Some(store) = from_parent() else {
        return;
    };
    let mut current = store.read().unwrap().unwrap();
    println!("ready");
    loop {
        let next = record(current.contents().owner.number + 1);
        store.replace(Some(current.revision()), &next).unwrap();
        current = next;
    }
}

/// Kills a process at any time while it changes the record, and not only between the steps. This
/// does not show what a loss of power does.
fn kill_at_any_time(rounds: u64) {
    let directory = Directory::new();
    let store = directory.store();
    store.replace(None, &record(1)).unwrap();
    let mut last = 1;
    let mut check = || {
        let found = store.read().unwrap().unwrap();
        let number = found.contents().owner.number;
        assert!(number >= last, "{number} after {last}");
        assert_eq!(found.contents(), record(number).contents());
        last = number;
    };
    for round in 0..rounds {
        let mut process = Process::start("change_until_killed", &directory.0);
        for _ in 0..round * 7 % 31 {
            check();
        }
        process.kill();
        check();
    }
}

#[test]
fn a_process_can_be_killed_at_any_time() {
    kill_at_any_time(10);
}

#[test]
#[ignore = "takes a minute"]
fn a_process_can_be_killed_at_any_time_long() {
    kill_at_any_time(1000);
}

#[test]
#[ignore = "only a part of other tests"]
fn run_until_killed() {
    let Some(store) = from_parent() else {
        return;
    };
    let lock = store.lock().unwrap();
    let create = Cause::Create {
        prepared: Generations::default(),
    };
    let _started = begin(&store, lock, &request(create)).unwrap();
    // It gets everything that this process does not keep for itself.
    let mut child = Command::new("sleep");
    child.arg("600").stdin(Stdio::null()).stdout(Stdio::null());
    let mut child = child.stderr(Stdio::null()).spawn().unwrap();
    println!("ready");
    println!("{}", child.id());
    child.wait().unwrap();
}

fn start(store: &FileStore) -> Started {
    let lock = store.lock().unwrap();
    begin(store, lock, &request(Cause::Automatic)).unwrap()
}

/// The record says the same in both cases: while the VM runs, and after its process was killed.
#[test]
fn a_running_vm_is_not_a_killed_one() {
    let directory = Directory::new();
    let store = directory.store();
    let mut process = Process::start("run_until_killed", &directory.0);
    let child: libc::pid_t = process.line().parse().unwrap();
    let signal = |signal| {
        // SAFETY: the call has no memory operand.
        unsafe { libc::kill(child, signal) }
    };
    for _ in 0..100 {
        assert!(matches!(store.lock(), Err(LockError::Running)));
    }
    let running = store.read().unwrap().unwrap();
    assert_eq!(running.contents().usage, Usage::InUse);

    process.kill();
    assert_eq!(store.read().unwrap().as_ref(), Some(&running));
    let lock = store.lock();
    let child_lives = signal(0) == 0;
    signal(libc::SIGKILL);
    assert!(child_lives, "the child did not run long enough");
    drop(lock.expect("the child does not have the lock"));

    let unverified = Problems {
        unverified: true,
        ..Problems::default()
    };
    let started = start(&store);
    assert_eq!(*started.problems(), unverified);
    assert!(!*started.generation_id_changed());

    let generations = started.record().contents().generations.clone();
    finish(&store, started, &generations, None).unwrap();
    let started = start(&store);
    assert_eq!(*started.problems(), Problems::default());
    drop(started);

    let lock = store.lock().unwrap();
    let unknown = Cause::Requested {
        claim: Claim::Unknown,
        accepted: None,
    };
    let other = StartRequest {
        new_generation_id: [8; 16],
        ..request(unknown)
    };
    let started = begin(&store, lock, &other).unwrap();
    assert!(*started.generation_id_changed());
    assert_eq!(started.record().contents().generation_id, [8; 16]);
}
