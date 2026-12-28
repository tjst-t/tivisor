use std::cell::Cell;
use std::fs::File;
use std::hint::black_box;
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::os::unix::process::ExitStatusExt;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use super::*;

/// `AUDIT_ARCH_X86_64` and `AUDIT_ARCH_I386` in `linux/audit.h`.
const X86_64: u32 = 0xc000_003e;
const I386: u32 = 0x4000_0003;

thread_local! {
    /// How many threads [`with_helpers`] can create, when this thread calls it.
    pub(crate) static MOST_HELPERS: Cell<usize> = const { Cell::new(usize::MAX) };
}

impl Allowed {
    /// What the kernel does for a call. This executes the program like the kernel.
    fn action(&self, arch: u32, call: u32, arguments: [u64; 6]) -> u32 {
        let data = |offset: u32| match offset {
            0 => call,
            4 => arch,
            _ => {
                let offset = offset as usize - 16;
                (arguments[offset / 8] >> (offset % 8 * 8)) as u32
            }
        };
        let program = self.program();
        assert!(program.len() <= libc::BPF_MAXINSNS as usize);
        let (mut position, mut value) = (0, 0);
        loop {
            let instruction = program[position];
            position += 1;
            let k = instruction.k;
            let test = match u32::from(instruction.code) {
                0x20 => {
                    value = data(k);
                    continue;
                }
                0x06 => return k,
                0x15 => value == k,
                0x45 => value & k != 0,
                code => panic!("unexpected instruction {code:#x}"),
            };
            position += usize::from(if test { instruction.jt } else { instruction.jf });
        }
    }

    /// What the kernel does for a call, for example `SECCOMP_RET_ALLOW`.
    pub(crate) fn action_of<const N: usize>(&self, call: libc::c_long, arguments: [u64; N]) -> u32 {
        let mut all = [0; 6];
        all[..N].copy_from_slice(&arguments);
        self.action(X86_64, call as u32, all)
    }

    pub(crate) fn permits<const N: usize>(&self, call: libc::c_long, arguments: [u64; N]) -> bool {
        match self.action_of(call, arguments) {
            libc::SECCOMP_RET_ALLOW => true,
            libc::SECCOMP_RET_KILL_PROCESS => false,
            action => panic!("unexpected action {action:#x}"),
        }
    }
}

#[test]
fn only_the_calls_in_the_list_are_allowed() {
    let mut allowed = Allowed::common();
    allowed.add_for_file(libc::SYS_fdatasync, 7);
    allowed.add(
        libc::SYS_ioctl,
        [Argument::Is(0, 7), Argument::Is(1, 0x1277)],
    );
    assert!(allowed.permits(libc::SYS_futex, []));
    assert!(allowed.permits(libc::SYS_fdatasync, [7]));
    assert!(!allowed.permits(libc::SYS_fdatasync, [8]));
    assert!(allowed.permits(libc::SYS_ioctl, [7, 0x1277]));
    assert!(!allowed.permits(libc::SYS_ioctl, [7, 0x1278]));
    assert!(!allowed.permits(libc::SYS_ioctl, [6, 0x1277]));
    for call in [libc::SYS_mmap, libc::SYS_mprotect] {
        for (protection, expected) in [(0, true), (3, true), (4, false), (5, false), (7, false)] {
            let arguments = [0, 4096, protection, 0, u64::MAX];
            assert_eq!(allowed.permits(call, arguments), expected);
        }
    }
    // The kernel ignores the upper half of a descriptor, but not of the protection.
    let upper = 1 << 32;
    // Only memory without a file.
    for (file, expected) in [
        (upper - 1, true),
        (0, false),
        (7, false),
        (upper | 7, false),
        (upper - 2, false),
    ] {
        assert_eq!(
            allowed.permits(libc::SYS_mmap, [0, 4096, 3, 0, file]),
            expected
        );
    }
    for (file, expected) in [(2, true), (upper | 2, true), (1, false), (7, false)] {
        assert_eq!(allowed.permits(libc::SYS_writev, [file, 0, 1]), expected);
    }
    assert!(allowed.permits(libc::SYS_fdatasync, [upper | 7]));
    assert!(!allowed.permits(libc::SYS_mprotect, [0, 4096, upper | 1]));
    // An eventfd or the standard error.
    for (file, len, expected) in [
        (7, 8, true),
        (7, 0, false),
        (7, 7, false),
        (7, 512, false),
        (7, upper | 8, false),
        (1, 9, false),
        (2, 9, true),
        (upper | 2, 9, true),
    ] {
        assert_eq!(allowed.permits(libc::SYS_write, [file, 0, len]), expected);
    }
    assert!(!allowed.permits(libc::SYS_read, [7, 0, 8]));
    let name = [libc::PR_SET_VMA as u64, 0];
    assert!(allowed.permits(libc::SYS_prctl, name));
    assert!(!allowed.permits(libc::SYS_prctl, [name[0], 1]));
    assert!(!allowed.permits(libc::SYS_prctl, [name[0], upper]));
    for option in (0..100).chain([libc::PR_SET_VMA as u64 + 1]) {
        assert!(!allowed.permits(libc::SYS_prctl, [option, 0]), "{option}");
    }
    let process = u64::from(std::process::id());
    assert!(allowed.permits(libc::SYS_tgkill, [process, 1, 6]));
    assert!(!allowed.permits(libc::SYS_tgkill, [process, 1, 9]));
    assert!(!allowed.permits(libc::SYS_tgkill, [process + 1, 1, 6]));
    assert!(allowed.permits(libc::SYS_fcntl, [3, 1]));
    assert!(!allowed.permits(libc::SYS_fcntl, [3, 4, 0]));
    // No thread without the filter can be created, and no other program can run.
    for call in [
        libc::SYS_clone,
        libc::SYS_clone3,
        libc::SYS_fork,
        libc::SYS_vfork,
        libc::SYS_execve,
        libc::SYS_execveat,
    ] {
        assert!(!allowed.permits(call, []));
    }
    // Everything else.
    let rules = || allowed.rules.iter().chain(&allowed.refused);
    let listed = |call| rules().any(|rule| rule.call == call);
    for call in (0..1000).filter(|&call| !listed(call)) {
        assert!(!allowed.permits(call, []), "{call}");
    }
    for call in 0..1000 {
        // Programs with 32 bits, and the x32 ABI.
        for (arch, call) in [(I386, call), (X86_64, call | 0x4000_0000)] {
            let action = allowed.action(arch, call, [0; 6]);
            assert_eq!(
                action,
                libc::SECCOMP_RET_KILL_PROCESS,
                "{arch:#x} {call:#x}"
            );
        }
    }
}

#[test]
fn an_exception_is_stronger_than_a_refusal() {
    let mut allowed = Allowed::common();
    let refused = libc::SECCOMP_RET_ERRNO | libc::EACCES as u32;
    assert_eq!(allowed.action_of(libc::SYS_statx, [1]), refused);
    assert_eq!(
        allowed.action_of(libc::SYS_uname, [1]),
        libc::SECCOMP_RET_KILL_PROCESS
    );
    allowed.add(libc::SYS_statx, [Argument::HasOneOf(0, 6)]);
    allowed.add(libc::SYS_uname, [Argument::HasOneOf(0, 6)]);
    allowed.refuse(libc::SYS_uname, libc::ENOSYS);
    for (value, is_allowed) in [
        (0, false),
        (1, false),
        (2, true),
        (5, true),
        (6 << 32, false),
    ] {
        for (call, error) in [
            (libc::SYS_statx, libc::EACCES),
            (libc::SYS_uname, libc::ENOSYS),
        ] {
            let expected = match is_allowed {
                true => libc::SECCOMP_RET_ALLOW,
                false => libc::SECCOMP_RET_ERRNO | error as u32,
            };
            assert_eq!(allowed.action_of(call, [value]), expected, "{call} {value}");
        }
    }
}

/// This is how the list of the process is compared with those of its threads.
#[test]
fn what_a_list_lacks_is_known() {
    const CALL: libc::c_long = libc::SYS_ioctl;
    let list = |rules: &[&[Argument]]| {
        let rule = |conditions: &&[Argument]| Rule {
            call: CALL,
            conditions: conditions.to_vec(),
            action: libc::SECCOMP_RET_ALLOW,
        };
        Allowed {
            rules: rules.iter().map(rule).collect(),
            ..Allowed::common()
        }
    };
    let [first, second] = [Argument::Is(0, 7), Argument::Is(1, 8)];
    let long = Argument::LongIs(1, 8);
    let whole: &[&[Argument]] = &[&[]];
    for (own, other, is_missing) in [
        (whole, whole, false),
        (whole, &[&[first]], false),
        (&[&[first]], whole, true),
        (&[&[first]], &[&[first]], false),
        (&[&[first]], &[&[first, second]], false),
        (&[&[first, second]], &[&[first]], true),
        (&[&[first, second]], &[&[second, first]], false),
        (&[&[first], &[second]], &[&[second]], false),
        (&[&[first]], &[&[first], &[second]], true),
        // The longer comparison is the stricter one.
        (&[&[second]], &[&[long]], false),
        (&[&[long]], &[&[second]], true),
        (&[&[Argument::LongIs(1, 9)]], &[&[long]], true),
        (&[&[Argument::Is(2, 8)]], &[&[long]], true),
    ] {
        let missing = list(own).missing(&list(other));
        assert_eq!(!missing.is_empty(), is_missing, "{own:?} {other:?}");
    }
    let other = Allowed {
        rules: Vec::new(),
        ..Allowed::common()
    };
    assert_eq!(other.missing(&list(&[&[first]])).len(), 1);
}

/// The threads that send interrupts, and stop vCPUs, can do nothing else with a VM.
#[test]
fn the_calls_for_a_vm_are_exact() {
    let process = u64::from(std::process::id());
    let mut timer = Allowed::common();
    timer.add_interrupts();
    let mut handle = Allowed::common();
    handle.add_machine_handle();
    let common = Allowed::common();
    for operation in 0..0x100 {
        for size in [0, 0x10, 0x20, 0x90, 0x1000] {
            for direction in [0, 1, 2, 3_u64] {
                let number = direction << 30 | size << 16 | 0xae00 | operation;
                // KVM_SIGNAL_MSI and KVM_SET_GSI_ROUTING.
                let expected = [0x4020_aea5, 0x4008_ae6a].contains(&number);
                let permits = |list: &Allowed| list.permits(libc::SYS_ioctl, [7, number]);
                assert!(!permits(&common));
                assert_eq!((permits(&timer), permits(&handle)), (expected, expected));
            }
        }
    }
    for number in [0x4020_aea5, 0x4008_ae6a] {
        assert!(timer.permits(libc::SYS_ioctl, [7, number]), "{number:#x}");
    }
    for signal in 0..65 {
        let abort = signal == libc::SIGABRT as u64;
        let stop = signal == libc::SIGUSR1 as u64;
        let permits = |list: &Allowed, p| list.permits(libc::SYS_tgkill, [p, 1, signal]);
        assert_eq!(permits(&timer, process), abort, "{signal}");
        assert_eq!(permits(&handle, process), abort || stop, "{signal}");
        assert!(!permits(&handle, process + 1), "{signal}");
    }
}

/// `prepare` is not restricted.
#[test]
fn a_thread_can_prepare_itself_before_it_is_restricted() {
    let (sender, results) = mpsc::channel();
    let open = move || sender.send(File::open("/dev/null").map(drop)).unwrap();
    let again = open.clone();
    let thread = start("restricted", Allowed::common(), open, again).unwrap();
    thread.wait().unwrap().join().unwrap();
    assert!(results.recv().unwrap().is_ok());
    let error = results.recv().unwrap().unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
}

/// Nothing continues without the filter.
#[test]
fn a_thread_that_cannot_be_restricted_does_nothing() {
    let mut allowed = Allowed::common();
    // More than the kernel accepts.
    for _ in 0..libc::BPF_MAXINSNS {
        allowed.add(libc::SYS_futex, []);
    }
    let (sender, receiver) = mpsc::channel();
    let error = spawn("restricted", allowed, move || sender.send(()).unwrap()).unwrap_err();
    assert!(error.to_string().contains("seccomp"), "{error}");
    // It ends without a message.
    assert!(receiver.recv().is_err());
}

/// Tells the process below what its restricted thread does.
const SCENARIO: &str = "TIVISOR_TEST_SECCOMP";
/// Longer than everything on a busy host.
const LIMIT: Duration = Duration::from_secs(120);

/// The exit code if the thread did everything and has ended.
const FINISHED: i32 = 40;
/// The exit code if the thread has panicked.
const PANICKED: i32 = 41;

#[expect(unconditional_recursion, reason = "the test needs an overflow")]
fn overflow_the_stack(depth: u64) -> u64 {
    let large = black_box([depth; 1000]);
    overflow_the_stack(depth + 1) + large[1]
}

/// The thread that ends the process second, or 0.
static SECOND: AtomicI32 = AtomicI32::new(0);
static IS_ENDING: AtomicBool = AtomicBool::new(false);

/// Runs while the process ends. Returns when [`SECOND`] waits for that, or lets the test fail.
extern "C" fn wait_for_second_end() {
    IS_ENDING.store(true, Ordering::SeqCst);
    let start = Instant::now();
    while start.elapsed() < LIMIT / 2 {
        let thread = SECOND.load(Ordering::SeqCst);
        // The number of the call in which the thread waits comes first.
        let call = std::fs::read_to_string(format!("/proc/self/task/{thread}/syscall"));
        if call.is_ok_and(|call| call.starts_with(&format!("{} ", libc::SYS_pause))) {
            return;
        }
        thread::sleep(Duration::from_millis(1));
    }
    // SAFETY: the call has no preconditions.
    unsafe { libc::_exit(1) };
}

/// How much more address space the process gets if there shall be little.
const LITTLE_MEMORY: usize = 64 << 20;
/// How much memory the thread returns.
const RETURNED: usize = 32 << 20;

/// How much memory the process uses. `status` is `/proc/self/statm`.
fn resident(status: &File) -> usize {
    let mut text = [0; 100];
    let len = status.read_at(&mut text, 0).unwrap();
    let text = str::from_utf8(&text[..len]).unwrap();
    text.split(' ').nth(1).unwrap().parse::<usize>().unwrap() * 4096
}

fn act(scenario: &str, other_file: &File) {
    let number = |call: libc::c_long, a: u64, b: u64, c: u64| {
        // SAFETY: none of these calls has access to memory that is in use.
        unsafe { libc::syscall(call, a, b, c) }
    };
    match scenario {
        "socket" => drop(std::net::UdpSocket::bind("127.0.0.1:0")),
        "execute" => drop(Command::new("/bin/true").spawn()),
        "thread" => drop(thread::spawn(|| {})),
        "signal" => {
            number(libc::SYS_kill, u64::from(std::process::id()), 0, 0);
        }
        "executable memory" => {
            number(libc::SYS_mmap, 0, 4096, libc::PROT_EXEC as u64);
        }
        "other file" => {
            number(libc::SYS_fdatasync, other_file.as_raw_fd() as u64, 0, 0);
        }
        "ioctl" => {
            number(libc::SYS_ioctl, 2, libc::TCGETS, 0);
        }
        "write" => {
            let data = [0_u8; 512];
            number(
                libc::SYS_write,
                other_file.as_raw_fd() as u64,
                data.as_ptr() as u64,
                data.len() as u64,
            );
        }
        "file as memory" => {
            // SAFETY: a new mapping does not affect other memory.
            unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    4096,
                    libc::PROT_READ,
                    libc::MAP_SHARED,
                    other_file.as_raw_fd(),
                    0,
                )
            };
        }
        // From here on, nothing is forbidden.
        "memory" => {
            let mut parts = Vec::new();
            for i in 0..2000 {
                parts.push(vec![1_u8; i * 1000]);
                if i % 3 == 0 {
                    parts.swap_remove(i / 2);
                }
            }
            let mut long: Vec<u8> = Vec::new();
            for _ in 0..100 {
                long.extend([2; 100_000]);
            }
            black_box((parts, long));
        }
        "waits" => {
            let start = Instant::now();
            thread::sleep(Duration::from_millis(2));
            thread::yield_now();
            let (_sender, receiver) = mpsc::channel::<()>();
            assert!(receiver.recv_timeout(Duration::from_millis(2)).is_err());
            assert!(start.elapsed() >= Duration::from_millis(4));
            let map: std::collections::HashMap<_, _> = [(1, 2)].into();
            assert_eq!(map[&1], 2);
        }
        // The rest of the memory that `restricted_process` allows is used, and freed again.
        "little memory" => {
            for _ in 0..3 {
                let mut parts: Vec<Vec<u8>> = Vec::with_capacity(LITTLE_MEMORY / 1000);
                for size in (1000..).step_by(100) {
                    let mut part = Vec::new();
                    if part.try_reserve_exact(size).is_err() {
                        break;
                    }
                    part.resize(size, 1);
                    parts.push(part);
                }
                assert!(parts.len() > 100, "{}", parts.len());
                black_box(parts);
            }
        }
        "no memory" => {
            black_box(vec![1_u8; 2 * LITTLE_MEMORY]);
        }
        "return memory" => {
            // Small parts, which are in an arena and not in mappings of their own.
            let parts: Vec<_> = (0..RETURNED / 1000).map(|_| vec![1_u8; 1000]).collect();
            let before = resident(other_file);
            drop(black_box(parts));
            let after = resident(other_file);
            assert!(after + RETURNED / 2 < before, "{before} {after}");
        }
        "open" => {
            let error = File::open("/dev/null").unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        }
        "second end" => {
            // SAFETY: the call has no preconditions.
            SECOND.store(unsafe { libc::gettid() }, Ordering::SeqCst);
            // The other thread is faster.
            while !IS_ENDING.load(Ordering::SeqCst) {
                thread::yield_now();
            }
            std::process::exit(2);
        }
        "panic" => panic!("the reason"),
        "abort" => std::process::abort(),
        "stack" => {
            black_box(overflow_the_stack(0));
        }
        "broken heap" => {
            let mut memory = [0_u8; 64];
            let wrong = black_box(memory.as_mut_ptr().wrapping_add(8));
            // SAFETY: this is wrong on purpose. The allocator notices that the address is not
            // aligned, and ends the process.
            unsafe { libc::free(wrong.cast()) };
        }
        _ => unreachable!("{scenario}"),
    }
}

/// What the tests below run in a process of its own, because it can end.
#[test]
#[ignore = "another test runs this"]
fn restricted_process() {
    // Not together with other tests.
    let Ok(scenario) = std::env::var(SCENARIO) else {
        return;
    };
    let null = File::open("/dev/null").unwrap();
    let mut allowed = Allowed::common();
    allowed.add_for_file(libc::SYS_fdatasync, null.as_raw_fd());
    let mut other = null.try_clone().unwrap();
    match &*scenario {
        "little memory" | "no memory" => {
            let used = std::fs::read_to_string("/proc/self/statm").unwrap();
            let used: usize = used.split(' ').next().unwrap().parse().unwrap();
            let limit = (used * 4096 + LITTLE_MEMORY) as u64;
            let limit = libc::rlimit {
                rlim_cur: limit,
                rlim_max: limit,
            };
            // SAFETY: the kernel only reads the limit.
            assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_AS, &limit) }, 0);
        }
        "return memory" => {
            other = File::open("/proc/self/statm").unwrap();
            allowed.add_for_file(libc::SYS_pread64, other.as_raw_fd());
        }
        _ => {}
    }
    let thread = spawn("restricted", allowed, move || act(&scenario, &other)).unwrap();
    if std::env::var(SCENARIO).unwrap() == "second end" {
        // SAFETY: the function has the right type and does not unwind.
        assert_eq!(unsafe { libc::atexit(wait_for_second_end) }, 0);
        std::process::exit(FINISHED);
    }
    let code = match thread.join() {
        Ok(()) => FINISHED,
        Err(_) => PANICKED,
    };
    // Only that thread is restricted.
    drop(std::net::UdpSocket::bind("127.0.0.1:0"));
    std::process::exit(code);
}

fn run(scenario: &str, backtrace: &str) -> (ExitStatus, String) {
    run_with(scenario, &[("RUST_BACKTRACE", backtrace)])
}

fn run_with(scenario: &str, variables: &[(&str, &str)]) -> (ExitStatus, String) {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "seccomp::tests::restricted_process"])
        // Otherwise the tests keep what the standard library writes.
        .arg("--nocapture")
        .env(SCENARIO, scenario)
        .envs(variables.iter().copied())
        .env_remove("RUST_LIB_BACKTRACE")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let reading = thread::spawn(move || {
        let mut text = Vec::new();
        let _ = stderr.read_to_end(&mut text);
        String::from_utf8_lossy(&text).into_owned()
    });
    let start = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if start.elapsed() > LIMIT {
            let _ = child.kill();
            let _ = child.wait();
            panic!("{scenario} does not end");
        }
        thread::sleep(Duration::from_millis(1));
    };
    (status, reading.join().unwrap())
}

#[test]
fn a_forbidden_call_ends_the_process() {
    for scenario in [
        "socket",
        "execute",
        "thread",
        "signal",
        "executable memory",
        "other file",
        "ioctl",
        "write",
        "file as memory",
    ] {
        let (status, text) = run(scenario, "0");
        assert_eq!(status.signal(), Some(libc::SIGSYS), "{scenario}: {text}");
    }
}

#[test]
fn everything_a_thread_needs_is_allowed() {
    for scenario in [
        "memory",
        "little memory",
        "return memory",
        "waits",
        "open",
        "second end",
    ] {
        let (status, text) = run(scenario, "0");
        assert_eq!(status.code(), Some(FINISHED), "{scenario}: {text}");
    }
}

/// The user can change what the allocator does: name its memory, or use huge pages.
#[test]
fn the_allocator_can_have_other_settings() {
    for setting in [
        "glibc.mem.decorate_maps=1",
        "glibc.malloc.hugetlb=1",
        "glibc.malloc.hugetlb=2",
        // With more than one arena, and if it calculates the number, the allocator tries to open
        // files. It has to go on without them.
        "glibc.malloc.arena_max=1",
        "glibc.malloc.arena_max=2",
        "glibc.malloc.arena_max=0",
    ] {
        for (scenario, backtrace, code) in [
            ("memory", "0", FINISHED),
            ("little memory", "0", FINISHED),
            ("return memory", "0", FINISHED),
            ("waits", "0", FINISHED),
            ("panic", "full", PANICKED),
        ] {
            if setting == "glibc.malloc.hugetlb=2" && scenario == "return memory" {
                // The allocator keeps more memory then, so there is no fixed limit to compare.
                continue;
            }
            let variables = [("RUST_BACKTRACE", backtrace), ("GLIBC_TUNABLES", setting)];
            let (status, text) = run_with(scenario, &variables);
            assert_eq!(status.code(), Some(code), "{setting} {scenario}: {text}");
        }
    }
}

/// These calls are easy to forget, because they are rare.
#[test]
fn a_thread_can_report_its_errors() {
    for backtrace in ["0", "1", "full"] {
        let (status, text) = run("panic", backtrace);
        assert_eq!(status.code(), Some(PANICKED), "{backtrace}: {text}");
        assert!(text.contains("the reason"), "{text}");
        assert_eq!(text.contains("stack backtrace:"), backtrace != "0");
    }
    for (scenario, reason) in [
        ("abort", ""),
        ("no memory", "memory allocation of"),
        ("stack", "has overflowed its stack"),
        ("broken heap", "invalid pointer"),
    ] {
        let (status, text) = run(scenario, "0");
        assert_eq!(status.signal(), Some(libc::SIGABRT), "{scenario}: {text}");
        assert!(text.contains(reason), "{text}");
    }
}

#[test]
fn helpers_are_restricted_and_have_ended_before_the_result() {
    /// Counts a thread when it ends. This is later than the end of `help`, and takes some time, so
    /// that a missing wait is noticed.
    struct End;
    static ENDED: AtomicUsize = AtomicUsize::new(0);
    impl Drop for End {
        fn drop(&mut self) {
            let start = Instant::now();
            while start.elapsed() < Duration::from_millis(20) {
                thread::yield_now();
            }
            ENDED.fetch_add(1, Ordering::Relaxed);
        }
    }
    thread_local!(static END: End = const { End });
    let help = || {
        END.with(|_| ());
        let error = File::open("/dev/null").unwrap_err();
        (thread::current().name().map(String::from), error.kind())
    };
    let (own, helped) = with_helpers("helper", &Allowed::common(), 3, help, || 7);
    assert_eq!(own, 7);
    let expected = (Some("helper".into()), io::ErrorKind::PermissionDenied);
    assert_eq!(helped, vec![expected; 3]);
    assert_eq!(ENDED.load(Ordering::Relaxed), 3);
}

/// Without a list, `help` must not run. `work` can do it alone.
#[test]
fn a_helper_that_cannot_be_restricted_does_nothing() {
    let mut allowed = Allowed::common();
    // More than the kernel accepts.
    for _ in 0..libc::BPF_MAXINSNS {
        allowed.add(libc::SYS_futex, []);
    }
    let help = || panic!("it has no list");
    let (own, helped) = with_helpers::<_, ()>("helper", &allowed, 2, help, || 7);
    assert_eq!((own, helped.len()), (7, 0));
}
