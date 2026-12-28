//! The implementation for one host.

use std::cell::{Cell, RefCell};
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use super::super::file::{Directory, Files, Lock, read, replace};
use super::*;

/// Is removed with everything in it.
pub(super) struct TestDirectory(pub PathBuf);

impl TestDirectory {
    pub(super) fn new() -> Self {
        static COUNT: AtomicU32 = AtomicU32::new(0);
        let count = COUNT.fetch_add(1, Ordering::Relaxed);
        let name = format!("tivisor-ownership-{}-{count}", std::process::id());
        let path = std::env::temp_dir().join(name);
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    /// With many threads on a slow disk, the usual time to wait can be too short.
    pub(super) fn store(&self) -> FileStore {
        let store = FileStore::open(&self.0).unwrap();
        store.with_timeout(Duration::from_secs(600))
    }

    fn names(&self) -> Vec<OsString> {
        let entries = fs::read_dir(&self.0).unwrap();
        let mut names: Vec<_> = entries.map(|entry| entry.unwrap().file_name()).collect();
        names.sort();
        names
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn numbered(number: u64) -> Record {
    let mut contents = empty();
    contents.owner.number = number;
    // The length changes too.
    let name = "x".repeat(1 + number as usize * 37 % 255);
    contents.owner.host = host(&name);
    Record::new(contents).unwrap()
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Step {
    Exclusive,
    Load,
    Create,
    Write,
    /// After half of the data.
    WriteRest,
    Sync,
    Rename,
    SyncNames,
    Remove,
    End,
}

const STEPS: [Step; 8] = [
    Step::Exclusive,
    Step::Load,
    Step::Create,
    Step::Write,
    Step::WriteRest,
    Step::Sync,
    Step::Rename,
    Step::SyncNames,
];

/// Calls something before each step of the real operations.
struct Watched<F> {
    directory: Directory,
    before: F,
}

impl<F: Fn(Step) -> io::Result<()>> Files for Watched<F> {
    type File = <Directory as Files>::File;
    type Exclusive = <Directory as Files>::Exclusive;

    fn exclusive(&self) -> io::Result<Self::Exclusive> {
        (self.before)(Step::Exclusive)?;
        self.directory.exclusive()
    }

    fn load(&self) -> io::Result<Option<Vec<u8>>> {
        (self.before)(Step::Load)?;
        self.directory.load()
    }

    fn create(&self) -> io::Result<Self::File> {
        (self.before)(Step::Create)?;
        self.directory.create()
    }

    fn write(&self, file: &Self::File, data: &[u8]) -> io::Result<()> {
        (self.before)(Step::Write)?;
        let (first, rest) = data.split_at(data.len() / 2);
        self.directory.write(file, first)?;
        (self.before)(Step::WriteRest)?;
        self.directory.write(file, rest)
    }

    fn sync(&self, file: &Self::File) -> io::Result<()> {
        (self.before)(Step::Sync)?;
        self.directory.sync(file)
    }

    fn rename(&self) -> io::Result<()> {
        (self.before)(Step::Rename)?;
        self.directory.rename()
    }

    fn sync_names(&self) -> io::Result<()> {
        (self.before)(Step::SyncNames)?;
        self.directory.sync_names()
    }

    fn remove(&self) -> io::Result<()> {
        (self.before)(Step::Remove)?;
        self.directory.remove()
    }
}

#[test]
fn each_step_can_fail() {
    let test = TestDirectory::new();
    let store = test.store();
    let mut stored = numbered(1);
    store.replace(None, &stored).unwrap();
    for (failing, number) in STEPS.into_iter().zip(2..) {
        let steps = RefCell::new(Vec::new());
        let files = Watched {
            directory: Directory::open(&test.0).unwrap(),
            before: |step| {
                steps.borrow_mut().push(step);
                match step == failing {
                    true => Err(io::Error::other("this step fails")),
                    false => Ok(()),
                }
            },
        };
        let next = numbered(number);
        let result = replace(&files, Some(stored.revision()), &next);
        let position = STEPS.iter().position(|step| *step == failing).unwrap();
        let mut expected = STEPS[..=position].to_vec();
        match failing {
            Step::Rename | Step::SyncNames => {
                assert!(
                    matches!(result, Err(ReplaceError::Unknown(_))),
                    "{result:?}"
                );
            }
            _ => {
                let kept = matches!(result, Err(ReplaceError::NotReplaced(StoreError::Io(_))));
                assert!(kept, "{failing:?}: {result:?}");
            }
        }
        if matches!(
            failing,
            Step::Create | Step::Write | Step::WriteRest | Step::Sync
        ) {
            expected.push(Step::Remove);
            assert_eq!(test.names(), ["lock", "record"], "after {failing:?}");
        }
        assert_eq!(*steps.borrow(), expected);
        let visible = match failing {
            Step::SyncNames => &next,
            _ => &stored,
        };
        assert_eq!(store.read().unwrap().as_ref(), Some(visible));

        // The same change again always works, and does everything again.
        let steps = RefCell::new(Vec::new());
        let files = Watched {
            directory: Directory::open(&test.0).unwrap(),
            before: |step| {
                steps.borrow_mut().push(step);
                Ok(())
            },
        };
        replace(&files, Some(stored.revision()), &next).unwrap();
        assert_eq!(*steps.borrow(), STEPS);
        assert_eq!(read(&files).unwrap().as_ref(), Some(&next));
        assert_eq!(test.names(), ["lock", "record"]);
        stored = next;
    }
}

const VARIABLE: &str = "TIVISOR_TEST_OWNERSHIP";

/// Runs the test below in a process of its own.
fn change_until(directory: &TestDirectory, step: usize) -> ExitStatus {
    let mut value = OsString::from(format!("{step}:"));
    value.push(&directory.0);
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--ignored", "--exact", "--test-threads=1"])
        .arg("ownership::tests::files::change_in_another_process")
        .env(VARIABLE, value)
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    command.status().unwrap()
}

#[test]
#[ignore = "only a part of other tests"]
fn change_in_another_process() {
    let Some(value) = std::env::var_os(VARIABLE) else {
        return;
    };
    let value = value.into_string().unwrap();
    let (step, path) = value.split_once(':').unwrap();
    let left = Cell::new(step.parse::<usize>().unwrap());
    let before = |_| {
        let Some(next) = left.get().checked_sub(1) else {
            // SAFETY: the call has no memory operand.
            unsafe { libc::kill(libc::getpid(), libc::SIGKILL) };
            unreachable!("the process was killed");
        };
        left.set(next);
        Ok(())
    };
    let directory = Directory::open(path.as_ref()).unwrap();
    let files = Watched { directory, before };
    let stored = read(&files.directory).unwrap().unwrap();
    let next = numbered(stored.contents().owner.number + 1);
    replace(&files, Some(stored.revision()), &next).unwrap();
    let _ = (files.before)(Step::End);
}

/// Kills a process before each step in turn. This does not show what a loss of power does.
fn kill_while_changing(count: usize) {
    let test = TestDirectory::new();
    let store = test.store();
    store.replace(None, &numbered(1)).unwrap();
    let mut number = 1;
    for step in (0..=STEPS.len()).cycle().take(count) {
        let status = change_until(&test, step);
        assert_eq!(status.signal(), Some(libc::SIGKILL), "{status}");
        if step >= STEPS.len() - 1 {
            number += 1;
        }
        let record = store.read().unwrap().unwrap();
        let expected = numbered(number);
        assert_eq!(record.contents(), expected.contents(), "step {step}");
        // The next process starts from what this one left, so that it is also checked that the
        // lock is free and that the unfinished file does no harm.
    }
    let record = store.read().unwrap().unwrap();
    store
        .replace(Some(record.revision()), &numbered(number + 1))
        .unwrap();
    assert_eq!(test.names(), ["lock", "record"]);
}

#[test]
fn a_killed_process_leaves_a_whole_record() {
    kill_while_changing(2 * (STEPS.len() + 1));
}

#[test]
#[ignore = "takes a minute"]
fn a_killed_process_leaves_a_whole_record_long() {
    kill_while_changing(1000);
}

#[test]
fn a_change_without_failing_steps_ends() {
    let test = TestDirectory::new();
    test.store().replace(None, &numbered(1)).unwrap();
    assert!(change_until(&test, STEPS.len() + 1).success());
    let record = test.store().read().unwrap().unwrap();
    assert_eq!(record.contents(), numbered(2).contents());
}

#[test]
fn only_the_owner_has_access_to_the_files() {
    let test = TestDirectory::new();
    let store = test.store();
    let _lock = store.lock().unwrap();
    store.replace(None, &numbered(1)).unwrap();
    for name in ["record", "lock"] {
        let mode = fs::metadata(test.0.join(name))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "{name}");
    }
}

#[test]
fn damaged_and_strange_files_are_errors() {
    let test = TestDirectory::new();
    let store = test.store();
    let path = test.0.join("record");
    let fails = |what: &str| {
        let result = store.read();
        assert!(result.is_err(), "{what}: {result:?}");
        for expected in [None, Some(numbered(1).revision())] {
            let result = store.replace(expected, &numbered(2));
            let kept = matches!(result, Err(ReplaceError::NotReplaced(_)));
            assert!(kept, "{what}: {result:?}");
        }
        assert_eq!(test.names(), ["lock", "record"], "{what}");
    };
    // An empty file is damaged. Only a missing one means that there is no record.
    for data in [&b""[..], b"TVOWNER\0", &[0; 100_000]] {
        fs::write(&path, data).unwrap();
        fails("damaged");
        assert_eq!(fs::read(&path).unwrap(), data);
    }
    let good = numbered(1).to_bytes().unwrap();
    fs::write(&path, [&good[..], &[0; 2000]].concat()).unwrap();
    assert!(matches!(
        store.read(),
        Err(StoreError::Record(RecordError::TooLong))
    ));
    fs::remove_file(&path).unwrap();

    let other = TestDirectory::new();
    fs::write(other.0.join("target"), &good).unwrap();
    symlink(other.0.join("target"), &path).unwrap();
    fails("a symbolic link");
    fs::remove_file(&path).unwrap();

    fs::create_dir(&path).unwrap();
    fails("a directory");
    fs::remove_dir(&path).unwrap();

    fs::write(&path, &good).unwrap();
    assert!(FileStore::open(&path).is_err());
    fs::remove_file(&path).unwrap();

    // Reading this must not wait for a writer.
    make_fifo(&path);
    fails("a FIFO");
    assert!(matches!(store.read(), Err(StoreError::Io(_))));
}

fn make_fifo(path: &std::path::Path) {
    let name = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
    // SAFETY: the name ends with a zero.
    let result = unsafe { libc::mkfifo(name.as_ptr(), 0o600) };
    assert_eq!(result, 0);
}

#[test]
fn a_link_as_the_next_record_is_not_followed() {
    let test = TestDirectory::new();
    let other = TestDirectory::new();
    let target = other.0.join("target");
    fs::write(&target, "keep").unwrap();
    symlink(&target, test.0.join("record.new")).unwrap();
    test.store().replace(None, &numbered(1)).unwrap();
    assert_eq!(fs::read(&target).unwrap(), b"keep");
    assert_eq!(test.names(), ["lock", "record"]);
    assert!(test.store().read().unwrap().is_some());
}

#[test]
fn the_lock_has_only_one_holder() {
    let test = TestDirectory::new();
    let store = test.store();
    let lock = store.lock().unwrap();
    assert!(matches!(store.lock(), Err(LockError::Running)));
    assert!(matches!(test.store().lock(), Err(LockError::Running)));
    assert!(matches!(RunLock::take(&test.0), Err(LockError::Running)));
    // The record can still change.
    store.replace(None, &numbered(1)).unwrap();
    drop(lock);
    let _lock = RunLock::take(&test.0).unwrap();
    assert!(matches!(store.lock(), Err(LockError::Running)));
}

/// A child has copies of all descriptors until it starts its program.
#[test]
fn a_dropped_lock_is_free_although_there_are_copies() {
    let test = TestDirectory::new();
    let lock = test.store().lock().unwrap();
    let _copy = lock.0.file.try_clone().unwrap();
    drop(lock);
    let _lock = test.store().lock().unwrap();

    let directory = Directory::open(&test.0).unwrap();
    let exclusive = directory.exclusive().unwrap();
    let _copy = exclusive.file.try_clone().unwrap();
    // This does not wait, unlike `exclusive`.
    let other = fs::File::open(test.0.join("lock")).unwrap();
    assert!(other.try_lock().is_err());
    drop(exclusive);
    other.try_lock().unwrap();
}

/// A child that was forked, but does not start a program, also has a copy of the value.
#[test]
fn a_child_does_not_free_the_lock_of_its_parent() {
    /// Drops the copy in a child.
    fn drop_copy(lock: Lock) -> Lock {
        // SAFETY: the child only does what is allowed in a process that had several threads: it
        // makes system calls, and does not use the heap.
        let child = unsafe { libc::fork() };
        assert!(child >= 0, "{}", io::Error::last_os_error());
        if child == 0 {
            drop(lock);
            // SAFETY: the call has no memory operand.
            unsafe { libc::_exit(0) };
        }
        let mut status = -1;
        // SAFETY: the kernel only writes the status.
        let waited = unsafe { libc::waitpid(child, &mut status, 0) };
        assert_eq!((waited, status), (child, 0));
        lock
    }

    let test = TestDirectory::new();
    let lock = drop_copy(test.store().lock().unwrap().0);
    assert!(matches!(test.store().lock(), Err(LockError::Running)));
    drop(lock);
    let _lock = test.store().lock().unwrap();

    let directory = Directory::open(&test.0).unwrap();
    let exclusive = drop_copy(directory.exclusive().unwrap());
    let other = fs::File::open(test.0.join("lock")).unwrap();
    assert!(other.try_lock().is_err());
    drop(exclusive);
    other.try_lock().unwrap();
}

/// Neither the file for changes nor the path decides whether the VM runs.
#[test]
fn replaced_files_do_not_let_a_vm_start_twice() {
    let start = |test: &TestDirectory, lock| {
        let contents = numbered(1).contents().clone();
        let request = StartRequest {
            restored: None,
            host: contents.owner.host,
            number: None,
            cause: Cause::Automatic,
            found: contents.generations,
            variables: None,
            unverified: Unverified::Start,
            new_generation_id: [0; 16],
        };
        begin(&test.store(), lock, &request)
    };
    let test = TestDirectory::new();
    let store = test.store();
    store.replace(None, &numbered(1)).unwrap();
    let started = start(&test, store.lock().unwrap()).unwrap();
    for is_replaced in [false, true] {
        fs::remove_file(test.0.join("lock")).unwrap();
        if is_replaced {
            fs::write(test.0.join("lock"), "").unwrap();
        }
        assert!(matches!(test.store().lock(), Err(LockError::Running)));
        // Changes are still possible, and create the file again.
        register_rollback(&test.store(), Rollback::ALL).unwrap();
        assert_eq!(test.names(), ["lock", "record"]);
    }

    let moved = TestDirectory::new();
    fs::rename(&test.0, &moved.0).unwrap();
    fs::create_dir(&test.0).unwrap();
    let result = start(&test, test.store().lock().unwrap());
    let refused = matches!(result, Err(OwnershipError::Refused(Refusal::NoRecord)));
    assert!(refused, "{result:?}");
    assert!(matches!(moved.store().lock(), Err(LockError::Running)));
    // The VM that runs goes on with its own directory.
    finish(&store, started, &Generations::default(), None).unwrap();
    let record = moved.store().read().unwrap().unwrap();
    assert_eq!(record.contents().usage, Usage::Stopped);
}

#[test]
fn a_change_does_not_wait_forever() {
    let test = TestDirectory::new();
    let directory = Directory::open(&test.0).unwrap();
    // The document has this number.
    assert_eq!(directory.timeout, Duration::from_secs(10));
    let timeout = Duration::from_millis(50);
    let store = test.store().with_timeout(timeout);
    let start = Instant::now();
    let (sender, receiver) = mpsc::channel();
    let exclusive = directory.exclusive().unwrap();
    let result = thread::scope(|scope| {
        scope.spawn(|| sender.send(store.replace(None, &numbered(1))).unwrap());
        // If this change waits forever, the test still ends, because the other one does.
        let result = receiver.recv_timeout(Duration::from_secs(300));
        drop(exclusive);
        result.expect("the change ends before the other one")
    });
    assert!(start.elapsed() >= timeout);
    match result {
        Err(ReplaceError::NotReplaced(StoreError::Io(e))) => {
            assert_eq!(e.kind(), io::ErrorKind::TimedOut);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(store.read().unwrap(), None);
    // Even without time to wait, it tries once.
    let store = store.with_timeout(Duration::ZERO);
    store.replace(None, &numbered(1)).unwrap();
}

#[test]
fn a_deadline_ends_the_wait_earlier() {
    let test = TestDirectory::new();
    let directory = Directory::open(&test.0).unwrap();
    let start = Instant::now();
    let store = test.store().with_timeout(Duration::from_secs(60));
    let store = store.with_deadline(start + Duration::from_millis(50));
    let exclusive = directory.exclusive().unwrap();
    for _ in 0..2 {
        let result = store.replace(None, &numbered(1));
        assert!(matches!(result, Err(ReplaceError::NotReplaced(_))));
    }
    assert!(start.elapsed() < Duration::from_secs(60));
    // It still tries once after that.
    drop(exclusive);
    store.replace(None, &numbered(1)).unwrap();
}

/// Descriptors that cannot be written to a disk show that the right one is used, and that errors
/// are not lost. They do not show what a loss of power does.
#[test]
fn failures_to_write_to_the_disk_are_errors() {
    let test = TestDirectory::new();
    let directory = Directory::open(&test.0).unwrap();
    let file = directory.create().unwrap();
    directory.sync(&file).unwrap();
    directory.sync_names().unwrap();

    let (_reader, writer) = io::pipe().unwrap();
    let pipe = fs::File::from(std::os::fd::OwnedFd::from(writer));
    assert!(directory.sync(&pipe).is_err());
    let virtual_directory = Directory::open("/proc/self".as_ref()).unwrap();
    assert!(virtual_directory.sync_names().is_err());
    // This only depends on the file.
    virtual_directory.sync(&file).unwrap();
}

#[test]
fn only_the_beginning_of_a_long_file_is_read() {
    let test = TestDirectory::new();
    fs::write(test.0.join("record"), [0; 100_000]).unwrap();
    let data = Directory::open(&test.0).unwrap().load().unwrap().unwrap();
    // One byte more than the longest record, so that it is known to be too long.
    assert_eq!(data.len(), 1025);
}

#[test]
fn a_strange_file_as_the_lock_is_an_error() {
    let test = TestDirectory::new();
    let path = test.0.join("lock");
    let fails = || {
        let result = test.store().replace(None, &numbered(1));
        let kept = matches!(result, Err(ReplaceError::NotReplaced(StoreError::Io(_))));
        assert!(kept, "{result:?}");
        assert_eq!(test.names(), ["lock"]);
    };
    symlink(test.0.join("target"), &path).unwrap();
    fails();
    fs::remove_file(&path).unwrap();
    make_fifo(&path);
    fails();
}
