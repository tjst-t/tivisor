//! Real files: who has access, strange files, the lock, and the system calls.

use std::fs;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use tivisor_common::seccomp::Allowed;
use tivisor_common::variables::restart::RestartServer;

use super::vm::{Host, Record, Truth, Use, run};
use super::*;
use crate::directory::{ACCESS_STEPS, Files};

/// Is removed with everything in it. Nobody else has access.
pub(crate) struct TestDirectory(pub(crate) PathBuf);

impl TestDirectory {
    pub(crate) fn new() -> Self {
        static COUNT: AtomicU32 = AtomicU32::new(0);
        let count = COUNT.fetch_add(1, Ordering::Relaxed);
        let name = format!("tivisor-variables-{}-{count}", std::process::id());
        let path = std::env::temp_dir().join(name);
        fs::create_dir(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        Self(path)
    }

    pub(crate) fn directory(&self) -> Directory {
        Directory::open(&self.0).unwrap()
    }

    /// A process that is started by another test can keep a copy of the lock for a moment.
    pub(crate) fn locked(&self) -> Locked {
        let deadline = Instant::now() + Duration::from_secs(60);
        Locked::lock(self.directory(), deadline).unwrap()
    }

    fn lock_now(&self) -> Result<Locked, LockError> {
        Locked::lock(self.directory(), Instant::now())
    }

    fn add(&self, name: &str, value: u32) -> Generation {
        let sequence = u64::from_str_radix(&name[17..33], 16).unwrap();
        let (generation, data) = file(number(1, sequence), value);
        self.write(name, &data);
        generation
    }

    fn write(&self, name: &str, data: &[u8]) {
        fs::write(self.0.join(name), data).unwrap();
        self.set_mode(name, 0o600);
    }

    fn set_mode(&self, name: &str, mode: u32) {
        let permissions = fs::Permissions::from_mode(mode);
        fs::set_permissions(self.0.join(name), permissions).unwrap();
    }

    fn names(&self) -> Vec<String> {
        let entries = fs::read_dir(&self.0).unwrap();
        let name = |entry: fs::DirEntry| entry.file_name().into_string().unwrap();
        let mut names: Vec<_> = entries.map(|entry| name(entry.unwrap())).collect();
        names.sort();
        names
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        // A test that has failed may have left it without permissions.
        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
        let _ = fs::remove_dir_all(&self.0);
    }
}

const ONE: &str = "0000000000000001-0000000000000001.valid";
const TWO: &str = "0000000000000001-0000000000000002.valid";
const THREE: &str = "0000000000000001-0000000000000003.valid";

fn recorded(generation: &Generation) -> Recorded {
    Record::stopped(generation).recorded
}

impl Host for std::rc::Rc<Directory> {
    fn write_record(&self, _: &Record) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn a_store_is_created_used_and_opened_again() {
    let test = TestDirectory::new();
    let recorded = Recorded {
        owner: 1,
        generation: None,
    };
    let directory = Directory::open_new(&test.0).unwrap();
    let locked = Locked::lock(directory, Instant::now()).unwrap();
    let opened = locked.open_new(recorded).unwrap();
    let store = opened.store().unwrap();
    let new = new_generation(Reason::Created, full_content(1));
    let first = opened.prepare(new).unwrap().finish();
    assert_eq!((first.store, first.number), (store, number(1, 1)));
    assert_eq!(test.names(), ["0000000000000001-0000000000000001.prepared"]);

    let opened = test.locked().open(self::recorded(&first)).unwrap();
    assert_eq!(opened.candidate().unwrap().content, full_content(1));
    let mut active = opened.prepare(None).unwrap().activate().unwrap();
    for seed in 2..=4 {
        active
            .commit(&about(Reason::Guest), &full_content(seed))
            .unwrap();
    }
    let last = active.finish().unwrap();
    assert_eq!(
        test.names(),
        [THREE, "0000000000000001-0000000000000004.valid"]
    );
    for name in test.names() {
        let mode = fs::metadata(test.0.join(name))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    let opened = test.locked().open(self::recorded(&last)).unwrap();
    assert_eq!(opened.candidate().unwrap().content, full_content(4));
    // Each new store is another one.
    let other = TestDirectory::new();
    let opened = other.locked().open_new(self::recorded(&last)).unwrap();
    assert!(![store, StoreId::from_bytes([0; 16])].contains(&opened.store().unwrap()));
}

/// As root, the commands could change a file outside of the store. The steps tell when they are safe.
fn assert_no_commands(text: &str) {
    assert!(text.ends_with(ACCESS_STEPS), "{text}");
    assert!(!text.contains("chmod") && !text.contains("chown"), "{text}");
    let title = ACCESS_STEPS.split('"').nth(1).unwrap();
    let page = include_str!("../../../../docs/uefi-variables.md");
    assert!(page.contains(&format!("\n## {title}\n")), "{title}");
}

#[test]
fn only_the_owner_may_have_access_to_the_directory() {
    let test = TestDirectory::new();
    for mode in [0o750, 0o701, 0o770, 0o704, 0o720] {
        test.set_mode(".", mode);
        let error = Directory::open(&test.0).unwrap_err();
        let shown = matches!(&error, DirectoryError::Access { mode: found, .. } if *found == mode);
        assert!(shown, "{error:?}");
        assert_no_commands(&error.to_string());
    }
    for mode in [0o700, 0o500] {
        test.set_mode(".", mode);
        Directory::open(&test.0).unwrap();
    }
    test.set_mode(".", 0o700);

    let is_io = |path: &Path| matches!(Directory::open(path), Err(DirectoryError::Io(_)));
    assert!(is_io(&test.0.join("missing")));
    test.write("file", b"");
    assert!(is_io(&test.0.join("file")));
    // `/` belongs to somebody else, except if root runs this in a VM for tests. That is not always
    // root, for example in such a VM.
    // SAFETY: the call has no operands.
    if unsafe { libc::geteuid() } != 0 {
        let expected = std::os::unix::fs::MetadataExt::uid(&fs::metadata("/").unwrap());
        let error = Directory::open("/".as_ref()).unwrap_err();
        assert!(matches!(error, DirectoryError::Access { owner, .. } if owner == expected));
    }
}

#[test]
fn a_file_that_others_can_change_is_refused() {
    let test = TestDirectory::new();
    let one = test.add(ONE, 1);
    for mode in [0o620, 0o602, 0o666] {
        test.set_mode(ONE, mode);
        let error = test.locked().open(recorded(&one)).unwrap_err();
        assert!(matches!(error, OpenError::Access(_)), "{error:?}");
        assert_no_commands(&error.to_string());
    }
    // Reading is prevented by the directory. A second name does not let anybody else write.
    test.set_mode(ONE, 0o644);
    let copy = TestDirectory::new();
    fs::hard_link(test.0.join(ONE), copy.0.join(ONE)).unwrap();
    for test in [test, copy] {
        test.locked().open(recorded(&one)).unwrap();
    }
}

/// Opening them neither waits nor follows a link, and they are as good as a damaged file.
#[test]
fn strange_files_are_damaged_ones() {
    let test = TestDirectory::new();
    let one = test.add(ONE, 1);
    let other = TestDirectory::new();
    let two = other.add(TWO, 2);
    let path = test.0.join(TWO);
    let fails = |what: &str| {
        for generation in [&one, &two] {
            let error = test.locked().open(recorded(generation)).unwrap_err();
            let OpenError::NewestDamaged(name, damage) = error else {
                panic!("{what}: {error:?}");
            };
            assert_eq!(name.to_string(), TWO);
            let expected = if what == "a huge file" {
                Damage::Format(FormatError::TooLong)
            } else {
                assert!(
                    matches!(damage, Damage::Unreadable(_)),
                    "{what}: {damage:?}"
                );
                continue;
            };
            assert_eq!(damage, expected);
        }
    };
    symlink(other.0.join(TWO), &path).unwrap();
    fails("a symbolic link");
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    fails("a directory");
    fs::remove_dir(&path).unwrap();
    let name = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
    // SAFETY: the name ends with a zero.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    fails("a FIFO");
    fs::remove_file(&path).unwrap();
    let socket = UnixListener::bind(&path).unwrap();
    fails("a socket");
    drop(socket);
    fs::remove_file(&path).unwrap();

    // It starts correctly, and needs no space on the disk.
    fs::copy(other.0.join(TWO), &path).unwrap();
    let file = fs::File::options().write(true).open(&path).unwrap();
    file.set_len(1 << 40).unwrap();
    fails("a huge file");
    let name = Name::Generation(number(1, 2), Kind::Valid);
    let data = test.directory().load(name).unwrap();
    assert_eq!(data.len(), MAX_LEN + 1);
}

/// The link stays a link, and what it leads to is not changed.
#[test]
fn a_link_with_the_name_of_the_next_file_is_not_followed() {
    let test = TestDirectory::new();
    let other = TestDirectory::new();
    other.write("target", b"keep");
    let one = test.add(ONE, 1);
    symlink(other.0.join("target"), test.0.join("writing")).unwrap();
    let opened = test.locked().open(recorded(&one)).unwrap();
    let mut active = opened.prepare(None).unwrap().activate().unwrap();
    active.commit(&about(Reason::Guest), &content(2)).unwrap();
    assert_eq!(fs::read(other.0.join("target")).unwrap(), b"keep");
    assert_eq!(test.names(), [ONE, TWO]);

    // This cannot be removed. The guest only gets an error, and the next start works.
    fs::create_dir(test.0.join("writing")).unwrap();
    let result = active.commit(&about(Reason::Guest), &content(3));
    let error = result.unwrap_err();
    assert!(matches!(error, CommitError::NotChanged(_)), "{error:?}");
    let last = active.finish().unwrap();
    let opened = test.locked().open(recorded(&last)).unwrap();
    let new = new_generation(Reason::Start, content(3));
    let result = opened.prepare(new);
    let failed = result.unwrap_err();
    assert!(matches!(failed, PrepareError::Remove(Name::Writing, _)));
    for text in [error.to_string(), failed.to_string()] {
        assert!(text.contains("cannot remove \"writing\""), "{text}");
        assert!(text.contains("Move it to another place"), "{text}");
    }
    // As the text says.
    let other = TestDirectory::new();
    fs::rename(test.0.join("writing"), other.0.join("writing")).unwrap();
    let opened = test.locked().open(recorded(&last)).unwrap();
    let new = new_generation(Reason::Start, content(3));
    opened.prepare(new).unwrap();
}

/// A VM can have a user of its own, who may use the parent but not read it.
#[test]
fn a_new_store_does_not_need_to_read_its_parent() {
    let test = TestDirectory::new();
    let store = test.0.join("store");
    fs::DirBuilder::new().mode(0o700).create(&store).unwrap();
    for mode in [0o300, 0o100] {
        test.set_mode(".", mode);
        // SAFETY: the call has no operands.
        let is_root = unsafe { libc::geteuid() } == 0;
        assert!(fs::read_dir(&test.0).is_err() || is_root);
        let directory = Directory::open_new(&store).unwrap();
        // The host fails, whatever the reason is.
        let failed = std::io::Error::from_raw_os_error(libc::EIO);
        let error = directory.sync_name(Err(failed)).unwrap_err();
        assert!(matches!(error, DirectoryError::Parent(_)));
    }
}

/// A process that this one has started, for example, still has the descriptors.
#[test]
fn a_copy_of_the_descriptors_does_not_keep_the_lock() {
    let test = TestDirectory::new();
    let locked = test.locked();
    // SAFETY: the child only waits, which is allowed after `fork` in a process with several threads.
    let child = unsafe { libc::fork() };
    assert!(child >= 0);
    if child == 0 {
        loop {
            // SAFETY: the call has no operands.
            unsafe { libc::pause() };
        }
    }
    drop(locked);
    let result = Locked::lock(test.directory(), Instant::now() + Duration::from_secs(5));
    // SAFETY: the child exists until `waitpid`, and the status may be null.
    unsafe {
        libc::kill(child, libc::SIGKILL);
        libc::waitpid(child, std::ptr::null_mut(), 0);
    }
    result.unwrap();
}

const CONTEST: &str = "TIVISOR_TEST_LOCK";
const TURNS: usize = 100;

#[test]
#[ignore = "only a part of other tests"]
fn contend_in_another_process() {
    let Some(path) = std::env::var_os(CONTEST).map(PathBuf::from) else {
        return;
    };
    let store = path.join("store");
    for _ in 0..TURNS {
        let directory = Directory::open(&store).unwrap();
        let locked = Locked::lock(directory, Instant::now() + Duration::from_secs(120)).unwrap();
        // Another process with the lock would find it.
        let inside = path.join("inside");
        drop(fs::File::create_new(&inside).unwrap());
        thread::sleep(Duration::from_micros(200));
        fs::remove_file(&inside).unwrap();
        drop(locked);
    }
}

#[test]
fn processes_use_a_store_one_after_the_other() {
    let test = TestDirectory::new();
    let store = test.0.join("store");
    fs::DirBuilder::new().mode(0o700).create(&store).unwrap();
    let start = || {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--ignored", "--exact", "--test-threads=1"])
            .arg("tests::files::contend_in_another_process")
            .env(CONTEST, &test.0)
            .stdin(Stdio::null())
            .stdout(Stdio::piped());
        command.spawn().unwrap()
    };
    let processes = [start(), start(), start()];
    for process in processes {
        let output = process.wait_with_output().unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && text.contains("1 passed"),
            "{text}"
        );
    }
}

/// Nothing in a full directory gets lost, and names that need many calls are found.
#[test]
fn many_names_are_read_completely() {
    let test = TestDirectory::new();
    let one = test.add(ONE, 1);
    let long = |i: usize| format!("{i:04}{}", "x".repeat(240));
    for i in 0..1023 {
        test.write(&long(i), b"");
    }
    let opened = test.locked().open(recorded(&one)).unwrap();
    let mut unknown = opened.notices().unknown.clone();
    unknown.sort();
    let expected: Vec<_> = (0..1023).map(|i| format!("{:?}", long(i))).collect();
    assert_eq!(unknown, expected);
    drop(opened);
    test.write("one more", b"");
    let error = test.locked().open(recorded(&one)).unwrap_err();
    assert!(matches!(error, OpenError::TooManyNames));
    // It stops early.
    let names = test.directory().names(0).unwrap();
    assert!((1..500).contains(&names.len()), "{}", names.len());
}

#[test]
fn a_store_has_one_user() {
    let test = TestDirectory::new();
    let one = test.add(ONE, 1);
    let lock = |wait| Locked::lock(test.directory(), Instant::now() + wait);
    let locked = test.locked();
    let start = Instant::now();
    let busy = |result| assert!(matches!(result, Err(LockError::Busy)));
    busy(lock(Duration::ZERO).map(|_| ()));
    let wait = Duration::from_millis(50);
    busy(lock(wait).map(|_| ()));
    assert!(start.elapsed() >= wait);

    // Through all states, until the end.
    let opened = locked.open(recorded(&one)).unwrap();
    busy(lock(Duration::ZERO).map(|_| ()));
    let prepared = opened.prepare(None).unwrap();
    busy(lock(Duration::ZERO).map(|_| ()));
    let active = prepared.activate().unwrap();
    busy(lock(Duration::ZERO).map(|_| ()));
    active.finish().unwrap();
    // Every other end frees it too.
    test.locked().open(recorded(&one)).unwrap().finish();
    let opened = test.locked().open(recorded(&one)).unwrap();
    opened.prepare(None).unwrap().finish();
    let locked = test.locked();
    drop(locked);

    // Whoever waits gets it as soon as it is free.
    let locked = test.locked();
    thread::scope(|scope| {
        let (sender, receiver) = mpsc::channel();
        let waiting = scope.spawn(move || {
            sender.send(()).unwrap();
            lock(Duration::from_secs(600)).map(|_| ())
        });
        receiver.recv().unwrap();
        thread::sleep(Duration::from_millis(30));
        assert!(!waiting.is_finished());
        drop(locked);
        waiting.join().unwrap().unwrap();
    });
}

/// A thread that may do nothing else uses every operation. Any other call ends the whole process of
/// the tests.
#[test]
fn a_store_needs_only_the_calls_of_its_list() {
    let test = TestDirectory::new();
    let one = test.add(ONE, 1);
    let two = test.add("0000000000000001-0000000000000002.prepared", 2);
    let directory = test.directory();
    let result = thread::spawn(move || {
        let mut allowed = Allowed::common();
        directory.add_calls(&mut allowed);
        allowed.apply().unwrap();
        let locked = Locked::lock(directory, Instant::now() + Duration::from_secs(60));
        let opened = locked.unwrap().open(recorded(&two)).unwrap();
        let new = new_generation(Reason::Start, content(3));
        let mut active = opened.prepare(new).unwrap().activate().unwrap();
        for value in 4..9 {
            active
                .commit(&about(Reason::Guest), &content(value))
                .unwrap();
        }
        active.finish().unwrap()
    });
    let last = result.join().unwrap();
    assert_eq!(last.number, number(1, 8));
    assert!(test.locked().open(recorded(&one)).is_ok());
}

/// The names that a call of the store may not have.
#[test]
fn the_calls_are_only_for_the_directory() {
    let test = TestDirectory::new();
    let directory = test.directory();
    let mut allowed = Allowed::common();
    let before = allowed.clone();
    directory.add_calls(&mut allowed);
    let fd = directory.descriptor();
    let here = |index| format!("Is({index:x}, {fd:x})");
    let mut added = before.missing(&allowed);
    added.sort();
    let mut expected = vec![
        format!("{} [{}]", libc::SYS_openat, here(0)),
        format!(
            "{} [{}, {}, Is(4, 1)]",
            libc::SYS_renameat2,
            here(0),
            here(2)
        ),
        format!("{} [{}, Is(2, 0)]", libc::SYS_unlinkat, here(0)),
    ];
    for call in [
        libc::SYS_getdents64,
        libc::SYS_fstat,
        libc::SYS_pread64,
        libc::SYS_pwrite64,
        libc::SYS_fsync,
        libc::SYS_flock,
    ] {
        expected.push(format!("{call} []"));
    }
    expected.sort();
    assert_eq!(added, expected);
}

/// Everything that the process can still do after its restrictions, besides the common calls that
/// `tests/common/lists.txt` of the crate `tivisor` has. Whoever adds something here has to know why.
#[test]
fn the_calls_of_the_process_are_known() {
    let test = TestDirectory::new();
    let directory = test.directory();
    let mut of_the_store = Allowed::common();
    directory.add_calls(&mut of_the_store);
    let added = |list: Allowed| {
        assert!(list.missing(&of_the_store).is_empty());
        let mut added = of_the_store.missing(&list);
        added.sort();
        added
    };
    let mut expected = vec![
        format!("{} []", libc::SYS_exit_group),
        format!("{} [LongIs(1, 1)]", libc::SYS_poll),
        // Without waiting, and without a signal or an address.
        format!("{} [Is(2, 40)]", libc::SYS_recvmsg),
        format!("{} [Is(3, 4040), LongIs(4, 0)]", libc::SYS_sendto),
    ];
    expected.sort();
    assert_eq!(
        added(crate::process::allowed_to_serve(&directory)),
        expected
    );
    // It shows the generation, and has no connection.
    let mut expected = vec![
        format!("{} []", libc::SYS_exit_group),
        format!("{} [LongIs(1, 1)]", libc::SYS_poll),
        format!("{} [Is(0, 1)]", libc::SYS_write),
    ];
    expected.sort();
    assert_eq!(
        added(crate::process::allowed_to_create(&directory)),
        expected
    );
}

/// `keep` may do more than `serve`, because each child starts with its list. What is here must never get into
/// that of `serve`.
#[test]
fn the_calls_of_the_parent_are_known() {
    let test = TestDirectory::new();
    let directory = test.directory();
    let (one, other) = super::variable_peer::pair();
    let children = OwnedFd::from(fs::File::open("/dev/null").unwrap());
    let control = RestartServer::new(one).unwrap();
    let list = crate::keep::allowed_to_keep(&directory, &control, &children);
    let of_a_child = crate::process::allowed_to_serve(&directory);
    // Otherwise a child could not do what it may do.
    assert!(list.missing(&of_a_child).is_empty());
    let mut added = of_a_child.missing(&list);
    added.sort();
    let (control, children) = (control.descriptor().unwrap(), children.as_raw_fd());
    let mut expected = vec![
        format!("{} [LongIs(1, 2)]", libc::SYS_poll),
        format!("{} [Is(0, {children:x})]", libc::SYS_read),
        // Without waiting and without a signal, and only to the VMM.
        format!("{} [Is(0, {control:x}), Is(2, 4040)]", libc::SYS_sendmsg),
        // CLONE_VM, CLONE_THREAD and all namespaces are among these.
        format!("{} [LongWithout(0, 7e83ef00)]", libc::SYS_clone),
        format!("{} [Is(0, 1)]", libc::SYS_waitid),
        format!("{} [Is(1, 9)]", libc::SYS_kill),
        format!("{} [Is(2, 6)]", libc::SYS_tgkill),
        format!("{} [Is(0, 1)]", libc::SYS_socketpair),
        // From here on, only for the children.
        format!("{} []", libc::SYS_close_range),
        format!("{} []", libc::SYS_getsockopt),
        format!("{} []", libc::SYS_setsockopt),
        format!("{} []", libc::SYS_getpeername),
        format!("{} []", libc::SYS_capset),
        format!("{} []", libc::SYS_landlock_create_ruleset),
        format!("{} []", libc::SYS_landlock_add_rule),
        format!("{} []", libc::SYS_landlock_restrict_self),
        format!("{} []", libc::SYS_seccomp),
        format!("{} [Is(0, 26)]", libc::SYS_prctl),
    ];
    expected.sort();
    assert_eq!(added, expected);
    drop(other);
}

/// The deadlines of the VMM depend on this (06-variable-service.md, 4.1). Whoever receives a descriptor
/// also has to close it, and with some descriptors that takes longer than any deadline.
#[test]
fn the_process_cannot_send_descriptors() {
    let test = TestDirectory::new();
    let directory = test.directory();
    for list in [
        crate::process::allowed_to_serve(&directory),
        crate::process::allowed_to_create(&directory),
    ] {
        let allowed: Vec<_> = list
            .rules()
            .filter(|(_, _, action)| *action == libc::SECCOMP_RET_ALLOW)
            .map(|(call, ..)| call)
            .collect();
        assert!(allowed.contains(&libc::SYS_exit_group));
        for call in [
            libc::SYS_sendmsg,
            libc::SYS_sendmmsg,
            // Another socket or a ring could send them without these calls.
            libc::SYS_socket,
            libc::SYS_socketpair,
            libc::SYS_connect,
            libc::SYS_io_uring_setup,
            libc::SYS_io_uring_enter,
            libc::SYS_io_uring_register,
        ] {
            assert!(!allowed.contains(&call), "{call}");
        }
    }
}

/// Without the filter of the system calls, which would refuse most of this already.
#[test]
fn only_the_store_can_be_used_after_the_restrictions() {
    let test = TestDirectory::new();
    let outside = TestDirectory::new();
    fs::write(outside.0.join("file"), "").unwrap();
    let directory = test.directory();
    let mut calls = crate::process::allowed_to_serve(&directory);
    for call in [
        libc::SYS_openat,
        libc::SYS_write,
        libc::SYS_unlink,
        libc::SYS_mkdir,
        libc::SYS_prctl,
    ] {
        calls.add(call, []);
    }
    let (inside, outside) = (test.0.clone(), outside.0.clone());
    // They stay with this thread.
    let thread = thread::spawn(move || {
        let restrictions = crate::process::Restrictions::new(&directory, calls).unwrap();
        restrictions.apply().unwrap();
        fs::write(inside.join("new"), "text").unwrap();
        assert_eq!(fs::read_dir(&inside).unwrap().count(), 1);
        fs::remove_file(inside.join("new")).unwrap();
        [
            fs::read_dir(&outside).err(),
            fs::read_dir("/").err(),
            fs::read(outside.join("file")).err(),
            fs::write(outside.join("file"), "text").err(),
            fs::write(outside.join("new"), "text").err(),
            fs::remove_file(outside.join("file")).err(),
            fs::read("/proc/self/status").err(),
            // Not even in the store.
            fs::create_dir(inside.join("directory")).err(),
        ]
        .map(|error| error.map(|e| e.kind()))
    });
    let results = thread.join().unwrap();
    assert_eq!(results, [Some(std::io::ErrorKind::PermissionDenied); 8]);
}

/// Descriptors that cannot be written to a disk show that errors are not lost.
#[test]
fn failures_to_write_to_the_disk_are_errors() {
    let test = TestDirectory::new();
    let directory = test.directory();
    let file = directory.create().unwrap();
    directory.sync(&file).unwrap();
    directory.sync_names().unwrap();
    let (_reader, writer) = std::io::pipe().unwrap();
    let pipe = fs::File::from(std::os::fd::OwnedFd::from(writer));
    assert!(directory.sync(&pipe).is_err());
    assert!(directory.write(&pipe, b"x").is_err());
}

/// A copy of the directory is what a child of `keep` has, or somebody else by mistake.
#[test]
fn only_a_finished_store_is_released_if_others_share_it() {
    #[derive(Debug, Clone, Copy)]
    enum Until {
        Locked,
        Opened,
        Prepared,
        Active,
    }
    for until in [Until::Locked, Until::Opened, Until::Prepared, Until::Active] {
        for finishes in [false, true] {
            for is_shared in [false, true] {
                let test = TestDirectory::new();
                let recorded = Recorded {
                    owner: 1,
                    generation: Some(test.add(ONE, 1)),
                };
                let mut directory = test.directory();
                if is_shared {
                    directory.share_lock();
                }
                // SAFETY: the call has no memory operand, and the descriptor is new.
                let copy = unsafe { OwnedFd::from_raw_fd(libc::dup(directory.descriptor())) };
                let locked = Locked::lock(directory, Instant::now()).unwrap();
                let is_locked = || test.lock_now().is_err();
                assert!(is_locked());
                match until {
                    Until::Locked => drop(locked),
                    Until::Opened => {
                        let opened = locked.open(recorded).unwrap();
                        match finishes {
                            true => drop(opened.finish()),
                            false => drop(opened),
                        }
                    }
                    Until::Prepared => {
                        let prepared = locked.open(recorded).unwrap().prepare(None).unwrap();
                        match finishes {
                            true => drop(prepared.finish()),
                            false => drop(prepared),
                        }
                    }
                    Until::Active => {
                        let prepared = locked.open(recorded).unwrap().prepare(None).unwrap();
                        let active = prepared.activate().unwrap();
                        match finishes {
                            true => drop(active.finish().unwrap()),
                            false => drop(active),
                        }
                    }
                }
                let is_released = !is_shared || finishes && !matches!(until, Until::Locked);
                let what = format!("{until:?}, {finishes}, {is_shared}");
                assert_eq!(is_locked(), !is_released, "{what}");
                drop(copy);
                drop(test.locked());
            }
        }
    }
}

/// The same VM as in the memory, once.
#[test]
fn a_vm_uses_real_files() {
    let test = TestDirectory::new();
    let one = test.add(ONE, 1);
    let mut record = Record::stopped(&one);
    let mut truth = Truth::of(1);
    for (how, changes) in [
        (Use::Start, &[2, 3][..]),
        (Use::Change(4), &[]),
        (Use::Restore(5), &[6]),
        (Use::Start, &[]),
    ] {
        let host = std::rc::Rc::new(test.directory());
        run(&host, &mut record, &mut truth, how, changes).unwrap();
    }
    assert_eq!(truth, Truth::of(6));
    assert_eq!(test.names().len(), 2);
}

/// A test with another user would need root.
#[test]
fn only_connections_of_the_same_user_need_a_warning() {
    let warning = |maker| crate::process::warning_about(maker, 1000);
    assert!(
        warning(Some(1000))
            .unwrap()
            .contains("the VMM has this user")
    );
    for maker in [Some(0), Some(999), Some(1001), Some(u32::MAX), None] {
        assert_eq!(warning(maker), None, "{maker:?}");
    }
}
