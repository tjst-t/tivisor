//! VMs whose RAM is in pages that the host has reserved (hugetlb, D-11, D-52).
//!
//! The pages belong to the whole host, so most of these tests only run where that does no harm:
//!
//! ```text
//! HUGE_PAGES_2M=1024 HUGE_PAGES_1G=4 TEST_AS_ROOT=1 scripts/test-on-kernel.sh 6.12
//! ```

use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use tivisor::api::client::{self, Identity, Operation};
use tivisor::control::Event;
use tivisor::machine::End;
use tivisor::vm::{HugePagePool, HugePageSize, RamAllocation};

#[macro_use]
mod common;
#[path = "common/boot.rs"]
mod boot;
#[path = "common/busy_linux.rs"]
mod busy_linux;
#[path = "common/directory.rs"]
mod directory;
#[path = "common/linux_events.rs"]
mod linux_events;
#[path = "common/remote.rs"]
mod remote;
#[path = "common/stuck.rs"]
mod stuck;
#[path = "common/wait.rs"]
mod wait;
use HugePageSize::{OneGib, TwoMib};
use directory::Directory;
use remote::{Remote, TIMEOUT, nothing};

/// Enough for a page of 1 GiB.
const RAM: u64 = 1 << 30;

// Tells that it runs, and waits for the end.
machine_code!(
    hello,
    "mov edx, 0x3f8",
    "mov al, 0x41",
    "out dx, al",
    "mov al, 10",
    "out dx, al",
    "1: hlt",
    "jmp 1b",
);

/// Lets one test after the other use the pages of the host, or says that nothing is tested.
fn pages_for_tests() -> Option<MutexGuard<'static, ()>> {
    static LOCK: Mutex<()> = Mutex::new(());
    if std::env::var_os("TIVISOR_HUGE_PAGES").is_none() {
        println!("NOT TESTED, because TIVISOR_HUGE_PAGES is not set");
        return None;
    }
    Some(LOCK.lock().unwrap_or_else(PoisonError::into_inner))
}

/// The same for tests that change the number of pages or use a cgroup.
fn pages_for_root() -> Option<MutexGuard<'static, ()>> {
    let pages = pages_for_tests()?;
    // SAFETY: the calls have no operands.
    let is_root = unsafe { libc::geteuid() } == 0;
    // Only the VM of the script has this. Elsewhere, somebody could need the settings.
    if !is_root || std::env::var_os("TIVISOR_TEST_VM").is_none() {
        println!("NOT TESTED, because this is not root in the VM for tests");
        return None;
    }
    Some(pages)
}

fn directory_of(page: HugePageSize) -> PathBuf {
    let name = format!("hugepages-{}kB", page.bytes() >> 10);
    Path::new("/sys/kernel/mm/hugepages").join(name)
}

fn number(page: HugePageSize, name: &str) -> u64 {
    let text = fs::read_to_string(directory_of(page).join(name)).unwrap();
    text.trim().parse().unwrap()
}

fn pool(page: HugePageSize) -> HugePagePool {
    HugePagePool {
        free: number(page, "free_hugepages"),
        reserved: number(page, "resv_hugepages"),
        can_add: 0,
        added: number(page, "surplus_hugepages"),
    }
}

fn name(page: HugePageSize) -> &'static str {
    match page {
        TwoMib => "hugetlb-2m",
        OneGib => "hugetlb-1g",
    }
}

#[test]
fn every_reset_returns_the_pages_and_takes_new_ones() {
    let Some(_pages) = pages_for_tests() else {
        return;
    };
    for page in [TwoMib, OneGib] {
        let before = pool(page);
        let allocation = RamAllocation::Reserved(page);
        let mut guest = Remote::start(Remote::create_with(1, nothing(), |config| {
            config.ram = RAM;
            config.ram_allocation = allocation;
        }));
        let resets: [fn(&mut Remote); 4] = [
            |_| (),
            |guest| guest.last_out8(0xcf9, 0x06),
            |guest| {
                guest.handle.reset().unwrap();
            },
            |guest| guest.triple_fault(),
        ];
        for reset in resets {
            reset(&mut guest);
            guest.wait_for_start();
            let status = guest.handle.ram_status();
            assert_eq!(status.allocation, allocation);
            assert_eq!((status.checked, status.checked_huge), (RAM, RAM));
            assert!(status.check_passed());
            // Neither the old pages nor pages of another kind.
            let expected = HugePagePool {
                free: before.free - RAM / page.bytes(),
                ..before
            };
            assert_eq!(pool(page), expected);
            // The last bytes too. The next guest does not see them.
            let last = (RAM - 4) as u32;
            assert_eq!(guest.read(last), 0);
            guest.write(last, 0x1234_5678);
            assert_eq!(guest.read(last), 0x1234_5678);
        }
        assert!(guest.handle.end());
        let events: Vec<_> = guest.events.try_iter().map(|(event, _)| event).collect();
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, Event::HugePagesMissing(_) | Event::HugePagesUnknown(_))),
            "{events:?}"
        );
        assert_eq!(guest.join().1.unwrap(), End::Requested);
        assert_eq!(pool(page), before);
    }
}

/// How many pages of this size KVM uses for the VMs of this process. Only root can read it.
///
/// KVM names the directory of a VM after the thread that created it, not after the process.
fn pages_of_kvm(name: &str) -> Option<u64> {
    let vms = fs::read_dir("/sys/kernel/debug/kvm").ok()?;
    let mut counts = Vec::new();
    for vm in vms.map(|vm| vm.unwrap()) {
        let directory = vm.file_name().into_string().unwrap();
        let Some((thread, _)) = directory.split_once('-') else {
            continue;
        };
        if Path::new("/proc/self/task").join(thread).exists() {
            let count = fs::read_to_string(vm.path().join(name)).unwrap();
            counts.push(count.trim().parse::<u64>().unwrap());
        }
    }
    assert_eq!(counts.len(), 1, "{name} of the VMs of this process");
    Some(counts[0])
}

#[test]
fn linux_runs_in_reserved_pages() {
    let Some(_pages) = pages_for_tests() else {
        return;
    };
    if pages_for_debugging() {
        println!("the pages that KVM uses can be checked");
    }
    for (page, name, least) in [(TwoMib, "pages_2m", 64), (OneGib, "pages_1g", 1)] {
        let guest = busy_linux::Guest::with_allocation(RAM, true, RamAllocation::Reserved(page));
        match pages_of_kvm(name) {
            Some(count) => assert!(count >= least, "KVM uses only {count} pages of {page}"),
            None => println!("NOT TESTED: whether KVM uses pages of {page}"),
        }
        guest.end();
    }
}

/// Mounts the file system with the numbers of KVM, if this is root in the VM for tests.
fn pages_for_debugging() -> bool {
    // SAFETY: the call has no operands.
    if unsafe { libc::geteuid() } != 0 || std::env::var_os("TIVISOR_TEST_VM").is_none() {
        return false;
    }
    let (source, target) = (c"debugfs", c"/sys/kernel/debug");
    // SAFETY: the names are valid strings, and there are no options.
    let result = unsafe {
        libc::mount(
            source.as_ptr(),
            target.as_ptr(),
            source.as_ptr(),
            0,
            std::ptr::null(),
        )
    };
    let error = std::io::Error::last_os_error();
    assert!(
        result == 0 || error.raw_os_error() == Some(libc::EBUSY),
        "{error}"
    );
    true
}

/// A process with a VM. It has the usual isolation.
struct Process {
    child: Child,
    output: BufReader<std::process::ChildStdout>,
    socket: PathBuf,
    _files: Directory,
}

impl Process {
    fn new(page: HugePageSize, ram: u64, change: impl FnOnce(&mut Command)) -> Self {
        let files = Directory::for_sockets();
        let kernel = files.0.join("kernel");
        fs::write(&kernel, boot::bzimage(hello())).unwrap();
        let socket = files.0.join("api");
        let mut command = Command::new(env!("CARGO_BIN_EXE_tivisor"));
        command.args(["run", "--cpus=1", "--memory-allocation", name(page)]);
        command.arg(format!("--memory-mib={}", ram >> 20));
        command
            .arg("--kernel")
            .arg(kernel)
            .arg("--api")
            .arg(&socket);
        command.stdin(Stdio::null());
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        change(&mut command);
        let mut child = command.spawn().unwrap();
        Self {
            output: BufReader::new(child.stdout.take().unwrap()),
            child,
            socket,
            _files: files,
        }
    }

    fn wait_for_guest(&mut self) {
        let mut line = String::new();
        self.output.read_line(&mut line).unwrap();
        if line != "A\n" {
            let mut errors = String::new();
            let _ = self.child.kill();
            let mut stderr = self.child.stderr.take().unwrap();
            stderr.read_to_string(&mut errors).unwrap();
            panic!("{line:?}: {errors}");
        }
    }

    fn operate(&self, operation: Operation) {
        let start = Instant::now();
        let identity = loop {
            match Identity::new(&self.socket, None, None) {
                Ok(identity) => break identity,
                Err(e) => assert!(start.elapsed() < TIMEOUT, "{e:?}"),
            }
            std::thread::sleep(Duration::from_millis(1));
        };
        client::operate(&self.socket, operation, &identity).unwrap();
    }

    /// The exit code and the messages.
    fn finish(mut self) -> (Option<i32>, String) {
        // A VM that was wrongly not refused would run forever.
        let start = Instant::now();
        while self.child.try_wait().unwrap().is_none() && start.elapsed() < TIMEOUT {
            std::thread::sleep(Duration::from_millis(10));
        }
        let ended = self.child.try_wait().unwrap();
        let _ = self.child.kill();
        let mut errors = String::new();
        let mut stderr = self.child.stderr.take().unwrap();
        stderr.read_to_string(&mut errors).unwrap();
        let ended = ended.unwrap_or_else(|| panic!("the process has not ended: {errors}"));
        (ended.code(), errors)
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// This does not need any pages, and no host has so many.
#[test]
fn a_host_with_too_few_pages_runs_no_vm() {
    for page in [TwoMib, OneGib] {
        let ram = 1000 << 30;
        let (code, errors) = Process::new(page, ram, |_| ()).finish();
        assert_eq!(code, Some(1), "{errors}");
        if page == OneGib && errors.contains("the host has no reserved pages of 1 GiB") {
            println!("NOT TESTED for {page}, because this host has no such pages");
            continue;
        }
        for expected in [
            &format!("did not reserve {} pages of {page}", ram / page.bytes()),
            "Cannot allocate memory",
            " free ones now, of which ",
            "tivisor: hint: the administrator of the host can reserve more pages.",
        ] {
            assert!(errors.contains(expected), "{expected}: {errors}");
        }
    }
}

/// The pages are taken away while the VM uses them, so they disappear when it returns them. The
/// process has its isolation then, and can still tell the numbers.
#[test]
fn a_reset_without_pages_is_an_error() {
    let Some(_pages) = pages_for_root() else {
        return;
    };
    for page in [TwoMib, OneGib] {
        let count = directory_of(page).join("nr_hugepages");
        let before = number(page, "nr_hugepages");
        assert_eq!(pool(page).reserved, 0);
        let mut process = Process::new(page, RAM, |_| ());
        process.wait_for_guest();
        fs::write(&count, "0").unwrap();
        process.operate(Operation::Reset);
        let (code, errors) = process.finish();
        fs::write(&count, before.to_string()).unwrap();
        assert_eq!(number(page, "nr_hugepages"), before);
        assert_eq!(code, Some(3), "{errors}");
        let expected = format!(
            "did not reserve {} pages of {page} for the guest RAM: Cannot allocate memory (os error \
             12); it has 0 free ones now",
            RAM / page.bytes()
        );
        assert!(errors.contains(&expected), "{errors}");
    }
}

/// Lets the kernel add this many pages, and has no others, until this is dropped.
struct OnlyAdded {
    page: HugePageSize,
    count: u64,
}

impl OnlyAdded {
    /// `None` if the kernel does not add pages of this size.
    fn new(page: HugePageSize, most: u64) -> Option<Self> {
        let count = number(page, "nr_hugepages");
        let this = Self { page, count };
        if let Err(e) = this.set("nr_overcommit_hugepages", most) {
            println!("this kernel does not add pages of {page}: {e}");
            return None;
        }
        this.set("nr_hugepages", 0).unwrap();
        assert_eq!(number(page, "nr_hugepages"), 0);
        Some(this)
    }

    fn set(&self, name: &str, value: u64) -> std::io::Result<()> {
        fs::write(directory_of(self.page).join(name), value.to_string())
    }
}

impl Drop for OnlyAdded {
    fn drop(&mut self) {
        let _ = self.set("nr_overcommit_hugepages", 0);
        let _ = self.set("nr_hugepages", self.count);
        // The next test would find too few.
        assert_eq!(number(self.page, "nr_hugepages"), self.count);
    }
}

#[test]
fn a_vm_can_use_pages_that_the_kernel_adds() {
    let Some(_pages) = pages_for_root() else {
        return;
    };
    for page in [TwoMib, OneGib] {
        let needed = RAM / page.bytes();
        let Some(_added) = OnlyAdded::new(page, needed) else {
            // Linux 6.12 only adds the smaller ones.
            assert_eq!(page, OneGib);
            continue;
        };
        let mut process = Process::new(page, RAM, |_| ());
        process.wait_for_guest();
        assert_eq!(number(page, "surplus_hugepages"), needed);
        process.operate(Operation::Reset);
        process.wait_for_guest();
        assert_eq!(number(page, "surplus_hugepages"), needed);
        // SAFETY: the call has no memory operand, and the process is a child of this one.
        let result = unsafe { libc::kill(process.child.id() as libc::pid_t, libc::SIGTERM) };
        assert_eq!(result, 0);
        let (code, errors) = process.finish();
        assert_eq!(code, Some(143), "{errors}");
        assert_eq!(number(page, "surplus_hugepages"), 0);
        // One more than the kernel may add.
        let (code, errors) = Process::new(page, RAM + page.bytes(), |_| ()).finish();
        assert_eq!(code, Some(1), "{errors}");
        let expected = format!(
            "needs {} pages of {page}, but the host has only 0 free ones that are not promised to \
             others, and may add only {needed}",
            needed + 1
        );
        assert!(errors.contains(&expected), "{errors}");
        assert_eq!(number(page, "surplus_hugepages"), 0);
    }
}

/// The kernel would end processes, this one or others, to find the memory for the pages.
#[test]
fn more_pages_than_the_memory_of_the_host_are_refused() {
    let Some(_pages) = pages_for_root() else {
        return;
    };
    let _added = OnlyAdded::new(TwoMib, 100_000_000).unwrap();
    let start = Instant::now();
    let (code, errors) = Process::new(TwoMib, 200 << 30, |_| ()).finish();
    assert_eq!(code, Some(1), "{errors}");
    assert!(
        errors.contains("It may add more, but 204800 MiB are"),
        "{errors}"
    );
    assert!(start.elapsed() < Duration::from_secs(10), "{errors}");
}

/// Bytes that the host has available.
fn available_memory() -> u64 {
    let text = fs::read_to_string("/proc/meminfo").unwrap();
    let mut lines = text.lines();
    let value = lines.find_map(|l| l.strip_prefix("MemAvailable:")).unwrap();
    let value = value.trim().strip_suffix(" kB").unwrap();
    value.parse::<u64>().unwrap() << 10
}

/// Memory that this process uses, so that the host has less.
struct Used {
    address: *mut libc::c_void,
    len: usize,
}

impl Used {
    /// Leaves this many bytes available.
    fn leave(left: u64) -> Self {
        let len = (available_memory() - left) as usize;
        let access = libc::PROT_READ | libc::PROT_WRITE;
        let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_POPULATE;
        // SAFETY: this creates a mapping where nothing else is.
        let address = unsafe { libc::mmap(std::ptr::null_mut(), len, access, flags, -1, 0) };
        assert_ne!(address, libc::MAP_FAILED);
        Self { address, len }
    }
}

impl Drop for Used {
    fn drop(&mut self) {
        // SAFETY: the mapping belongs to this value, and nobody has a reference to it.
        unsafe { libc::munmap(self.address, self.len) };
    }
}

/// The kernel uses less memory for its own data about the pages, until this is dropped.
struct Optimized(String);

impl Optimized {
    const PATH: &str = "/proc/sys/vm/hugetlb_optimize_vmemmap";

    fn new() -> Self {
        let before = fs::read_to_string(Self::PATH).unwrap();
        fs::write(Self::PATH, "1").unwrap();
        Self(before)
    }
}

impl Drop for Optimized {
    fn drop(&mut self) {
        let _ = fs::write(Self::PATH, &self.0);
    }
}

/// With this setting, the kernel returns the memory of pages that it has added only after some
/// seconds. A reset that does not wait for it would find too little.
#[test]
fn a_reset_waits_until_the_memory_of_its_pages_is_back() {
    let Some(_pages) = pages_for_root() else {
        return;
    };
    let _added = OnlyAdded::new(TwoMib, 100_000_000).unwrap();
    let _used = Used::leave(RAM + RAM / 4 * 3);
    let _optimized = Optimized::new();
    let mut process = Process::new(TwoMib, RAM, |_| ());
    process.wait_for_guest();
    for reset in 0..6 {
        // The test would otherwise show nothing.
        let available = available_memory();
        assert!(available < RAM - (100 << 20), "{} MiB", available >> 20);
        let start = Instant::now();
        process.operate(Operation::Reset);
        process.wait_for_guest();
        println!("reset {reset}: {:?}", start.elapsed());
    }
    // The reset waits for some seconds now. It does not keep the process from ending.
    process.operate(Operation::Reset);
    let start = Instant::now();
    while number(TwoMib, "surplus_hugepages") != 0 {
        assert!(start.elapsed() < TIMEOUT);
        std::thread::sleep(Duration::from_millis(1));
    }
    let start = Instant::now();
    // SAFETY: the call has no memory operand, and the process is a child of this one.
    let result = unsafe { libc::kill(process.child.id() as libc::pid_t, libc::SIGTERM) };
    assert_eq!(result, 0);
    let (code, errors) = process.finish();
    println!("the end: {:?}", start.elapsed());
    assert_eq!(code, Some(143), "{errors}");
    assert!(start.elapsed() < Duration::from_secs(2), "{errors}");
    // The test took more than a minute, or not.
    let count = errors.matches("the restart waits until the host has the memory");
    assert!((1..7).contains(&count.count()), "{errors}");
}

/// Reserved pages can be used without their numbers, for example in a container without `/sys`.
#[test]
fn pages_whose_number_is_unknown_give_a_warning() {
    use std::os::unix::process::CommandExt;
    let Some(_pages) = pages_for_root() else {
        return;
    };
    let hide = || {
        let (none, all) = (c"none", c"/");
        let (kind, target) = (c"tmpfs", c"/sys/kernel/mm/hugepages");
        let null = std::ptr::null();
        // SAFETY: the names are valid strings, and there are no options. The other processes do not
        // see the change, because this one has mounts of its own.
        let result = unsafe {
            libc::unshare(libc::CLONE_NEWNS)
                | libc::mount(
                    none.as_ptr(),
                    all.as_ptr(),
                    null,
                    libc::MS_REC | libc::MS_PRIVATE,
                    null.cast(),
                )
                | libc::mount(
                    none.as_ptr(),
                    target.as_ptr(),
                    kind.as_ptr(),
                    0,
                    null.cast(),
                )
        };
        match result {
            0 => Ok(()),
            _ => Err(std::io::Error::last_os_error()),
        }
    };
    let mut process = Process::new(TwoMib, RAM, |command| {
        // SAFETY: the function only makes system calls.
        unsafe { command.pre_exec(hide) };
    });
    process.wait_for_guest();
    process.operate(Operation::Reset);
    process.wait_for_guest();
    // SAFETY: the call has no memory operand, and the process is a child of this one.
    let result = unsafe { libc::kill(process.child.id() as libc::pid_t, libc::SIGTERM) };
    assert_eq!(result, 0);
    let (code, errors) = process.finish();
    assert_eq!(code, Some(143), "{errors}");
    let warning = "warning: cannot find out how many reserved pages of 2 MiB the host has";
    assert_eq!(errors.matches(warning).count(), 1, "{errors}");
}

/// A cgroup of its own, which is removed at the end.
struct Group(PathBuf);

impl Group {
    fn new() -> Self {
        let root = Path::new("/tmp/tivisor-cgroup");
        fs::create_dir_all(root).unwrap();
        if !root.join("cgroup.procs").exists() {
            let (kind, target) = (c"cgroup2", c"/tmp/tivisor-cgroup");
            // SAFETY: the names are valid strings, and there are no options.
            let result = unsafe {
                libc::mount(
                    kind.as_ptr(),
                    target.as_ptr(),
                    kind.as_ptr(),
                    0,
                    std::ptr::null(),
                )
            };
            assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
        }
        fs::write(root.join("cgroup.subtree_control"), "+hugetlb").unwrap();
        let group = Self(root.join("test"));
        fs::create_dir(&group.0).unwrap();
        group
    }

    fn set(&self, page: HugePageSize, limit: &str, value: &str) {
        let size = if page == TwoMib { "2MB" } else { "1GB" };
        let path = self.0.join(format!("hugetlb.{size}.{limit}"));
        fs::write(path, value).unwrap();
    }

    /// Lets the process start in this group.
    fn contain(&self, command: &mut Command) {
        use std::os::unix::process::CommandExt;
        let path = self.0.join("cgroup.procs");
        // SAFETY: opening and writing a file is allowed after a fork.
        unsafe {
            command.pre_exec(move || fs::write(&path, "0"));
        }
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        let _ = fs::remove_dir(&self.0);
    }
}

/// Without the check, the first of these would end the process with SIGBUS.
#[test]
fn a_limit_of_the_cgroup_is_an_error_before_the_guest_runs() {
    let Some(_pages) = pages_for_root() else {
        return;
    };
    let group = Group::new();
    // One page of 1 GiB would be the smallest limit that is not 0.
    let ram = 2 * RAM;
    for page in [TwoMib, OneGib] {
        let before = pool(page);
        let (too_little, enough) = ((ram - page.bytes()).to_string(), ram.to_string());
        for (limit, message) in [
            ("max", "but did not give all of them: Bad address"),
            (
                "rsvd.max",
                "This looks like enough, so possible reasons are",
            ),
        ] {
            group.set(page, limit, &too_little);
            let (code, errors) = Process::new(page, ram, |c| group.contain(c)).finish();
            assert_eq!(code, Some(1), "{limit}: {errors}");
            assert!(errors.contains(message), "{limit}: {errors}");
            let size = if page == TwoMib { "2MB" } else { "1GB" };
            assert!(
                errors.contains(&format!("hugetlb.{size}.{limit}")),
                "{errors}"
            );
            assert_eq!(pool(page), before, "a page was lost");

            // A limit that is just enough, also for a reset.
            group.set(page, limit, &enough);
            let mut process = Process::new(page, ram, |c| group.contain(c));
            process.wait_for_guest();
            process.operate(Operation::Reset);
            process.wait_for_guest();
            // SAFETY: the call has no memory operand, and the process is a child of this one.
            let result = unsafe { libc::kill(process.child.id() as libc::pid_t, libc::SIGTERM) };
            assert_eq!(result, 0);
            let (code, errors) = process.finish();
            assert_eq!(code, Some(143), "{limit}: {errors}");
            group.set(page, limit, "max");
        }
    }
}
