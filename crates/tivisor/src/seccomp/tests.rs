use std::cell::Cell;
use std::fs::{self, File};
use std::hint::black_box;
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use super::*;
use crate::filter::Evaluate;
use crate::lists;

thread_local! {
    /// How many threads [`with_helpers`] can create, when this thread calls it.
    pub(crate) static MOST_HELPERS: Cell<usize> = const { Cell::new(usize::MAX) };
    /// How many it has created the last time.
    pub(crate) static HELPERS: Cell<usize> = const { Cell::new(0) };
    /// How many threads [`start`] can still create, when this thread calls it.
    pub(crate) static THREADS_LEFT: Cell<usize> = const { Cell::new(usize::MAX) };
}

/// Fails like the host, if a test wants that.
pub(super) fn take_thread() -> io::Result<()> {
    match THREADS_LEFT.get() {
        usize::MAX => Ok(()),
        0 => Err(io::Error::from_raw_os_error(libc::EAGAIN)),
        left => {
            THREADS_LEFT.set(left - 1);
            Ok(())
        }
    }
}

/// Every list begins with what the crate `tivisor-common` has for all programs of TiVisor. So a call
/// that another program needs must not get into the lists of the VMM unnoticed.
#[test]
fn the_list_for_every_thread_is_known() {
    lists::check("common", &Allowed::common(), &[]);
}

/// The part of each source file that is not only for tests, with the name of the file. The second
/// result has all other text.
fn sources() -> (Vec<(String, String)>, String) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let (mut product, mut tests) = (Vec::new(), String::new());
    let mut waiting = vec![root.clone()];
    while let Some(path) = waiting.pop() {
        if path.is_dir() {
            let entries = fs::read_dir(path).unwrap();
            waiting.extend(entries.map(|entry| entry.unwrap().path()));
            continue;
        }
        let name = path.strip_prefix(&root).unwrap().to_str().unwrap();
        let text = fs::read_to_string(&path).unwrap();
        let is_test = name.contains("tests") || name.contains("defects");
        let start = match is_test {
            true => 0,
            false => text.find("#[cfg(test)]\nmod tests {").unwrap_or(text.len()),
        };
        tests += &text[start..];
        product.push((name.to_owned(), text[..start].into()));
    }
    (product, tests)
}

/// The function that has the last line of `text`. A function inside of it is not meant.
fn last_function(text: &str) -> &str {
    let indent = |line: &str| line.len() - line.trim_start().len();
    let last = indent(text.lines().next_back().unwrap_or_default());
    let mut before = text.lines().rev().filter(|line| indent(line) < last);
    let line = before.find(|line| line.contains("fn ")).unwrap_or_default();
    line.split_once("fn ").map_or("", |(_, function)| function)
}

/// The arguments of a call, and what comes after it. The text begins after the opening parenthesis.
fn arguments(text: &str) -> (Vec<&str>, &str) {
    let (mut arguments, mut depth, mut start) = (Vec::new(), 0, 0);
    for (position, character) in text.char_indices() {
        match character {
            '(' | '[' | '{' => depth += 1,
            ',' | ')' if depth == 0 => {
                arguments.push(text[start..position].trim());
                start = position + 1;
                if character == ')' {
                    break;
                }
            }
            ')' | ']' | '}' => depth -= 1,
            _ => {}
        }
    }
    (arguments, &text[start..])
}

/// The function that returns the list of a thread. A file that has two of them needs two names, and
/// the wrong one would be the list of another thread.
fn list_function(name: &str) -> &'static str {
    match name {
        "api-operation" => "allowed_for_operations",
        "virtio-nic" => "allowed_for_nic",
        _ => "allowed",
    }
}

/// Whether this is only a call of the function that a test compares. With anything else, the thread
/// could get another list than the test sees.
fn is_call_of(function: &str, argument: &str) -> bool {
    let argument = argument.trim_start_matches('&');
    let call = argument.strip_prefix(function);
    let call = call.and_then(|call| call.strip_prefix('('));
    call.is_some_and(|call| arguments(call).1.is_empty())
}

/// What each import of the text has between `use` and the semicolon.
fn imports(text: &str) -> impl Iterator<Item = &str> {
    text.match_indices("use ").filter_map(|(position, word)| {
        let line = text[..position].rsplit('\n').next().unwrap_or_default();
        // Also `pub(crate)` and `pub(in crate::run)`.
        let scope = line.trim().strip_prefix("pub").map(str::trim);
        let is_scope = |s: &str| s.is_empty() || s.starts_with('(') && s.ends_with(')');
        let is_import = line.trim().is_empty() || scope.is_some_and(is_scope);
        let statement = text[position + word.len()..].split(';').next();
        statement.filter(|_| is_import)
    })
}

/// The names of the threads in one file of the product.
fn threads(file: &str, text: &str) -> Result<Vec<String>, String> {
    let mut names = Vec::new();
    // The threads must be found by their calls, so nobody may use the functions with other names.
    for statement in imports(text) {
        let mut words = statement.split(|c: char| !c.is_alphanumeric() && !"_*".contains(c));
        let hides = |word| ["spawn", "start", "with_helpers", "*"].contains(&word);
        if statement.contains("seccomp")
            && (words.any(hides)
                || statement.contains("seccomp as")
                || statement.contains("self as"))
        {
            return Err(format!("{file}: do not import this: use {statement}"));
        }
    }
    for part in text.split("seccomp::").skip(1) {
        let length = part.find(|c: char| !c.is_alphanumeric() && c != '_');
        let (function, rest) = part.split_at(length.unwrap_or(part.len()));
        if !["spawn", "start", "with_helpers"].contains(&function) {
            continue;
        }
        let call = rest.strip_prefix('(');
        let call = call.ok_or(format!("{file}: only call {function}, directly"))?;
        let (arguments, _) = arguments(call);
        let [name, list, ..] = arguments[..] else {
            return Err(format!("{file}: {function} without a list"));
        };
        let name = match name.strip_prefix('"').and_then(|n| n.strip_suffix('"')) {
            Some(name) => name,
            // Their name has a number.
            None if file == "vcpu_threads.rs" => "vcpu-N",
            None => return Err(format!("{file}: {name} is not the name of a thread")),
        };
        let function = list_function(name);
        if !is_call_of(function, list) {
            return Err(format!(
                "{file}: the list of {name} has to be a call of `{function}`, not {list}"
            ));
        }
        names.push(name.to_owned());
    }
    Ok(names)
}

/// Whether a test calls `lists::check` for the thread.
fn is_compared(tests: &str, name: &str) -> bool {
    let title = format!("\"{name}\"");
    tests.lines().enumerate().any(|(number, line)| {
        let Some((before, after)) = line.split_once("lists::check(") else {
            return false;
        };
        // The name can be on the next line.
        let next = tests.lines().nth(number + 1).unwrap_or_default();
        let after = if after.trim().is_empty() { next } else { after };
        !before.contains("//") && after.trim_start().starts_with(&title)
    })
}

/// Otherwise nobody would notice that such a thread gets more calls.
///
/// This only knows how the code of TiVisor creates threads and lists. It is against mistakes. That
/// all threads are created with these functions is checked by Clippy (`clippy.toml`).
#[test]
fn the_list_of_each_thread_is_compared() {
    let (product, tests) = sources();
    let mut names = Vec::new();
    for (file, text) in &product {
        names.extend(threads(file, text).unwrap_or_else(|e| panic!("{e}")));
        // A test can only compare what a function returns.
        for (position, _) in text.match_indices("Allowed::common()") {
            let start = text[..position].rfind('\n').map_or(0, |end| end + 1);
            let end = start + text[start..].find('A').unwrap();
            let function = last_function(&text[..end]);
            let known = ["allowed", "calls_of_the_process(", "common("];
            let is_known = known.iter().any(|name| function.starts_with(name));
            assert!(
                is_known,
                "{file}: only `allowed` can create a list, not {function}"
            );
        }
    }
    for name in &names {
        assert!(
            lists::has(name),
            "lists.txt has nothing for the thread {name}"
        );
        assert!(
            is_compared(&tests, name),
            "no test compares the list of {name}"
        );
    }
    // Fewer would mean that this no longer finds them.
    assert_eq!(names.len(), 20, "{names:?}");
}

/// The mistakes that [`the_list_of_each_thread_is_compared`] has to find.
#[test]
fn a_list_that_no_test_compares_is_found() {
    let names = |text: &str| threads("file.rs", text);
    let good =
        "seccomp::spawn(\n    \"a\",\n    allowed(x.map(|y| y.z())),\n    move || run(),\n)?;";
    assert_eq!(names(good), Ok(vec!["a".into()]));
    let good = "use crate::seccomp::{self, Allowed};\nseccomp::with_helpers(\"b\", &allowed(), 1)";
    assert_eq!(names(good), Ok(vec!["b".into()]));
    let good = "seccomp::spawn(\"api-operation\", allowed_for_operations(), run)";
    assert_eq!(names(good), Ok(vec!["api-operation".into()]));
    // The tests call `allowed()` for all others, and could compare the wrong list.
    let bad = "seccomp::spawn(\"api-operation\", allowed(), run)";
    assert!(names(bad).is_err());
    for bad in [
        "let mut allowed = allowed();\nallowed.add(1, []);\nseccomp::spawn(\"a\", allowed, run)",
        "seccomp::spawn(\"a\", allowed.clone(), run)",
        "seccomp::spawn(\"a\", allowed().always(), run)",
        "seccomp::spawn(\"a\", { let mut a = allowed(); a.add(1, []); a }, run)",
        "seccomp::spawn(\"a\", allowed_more(), run)",
        "seccomp::spawn(name, allowed(), run)",
        "seccomp::spawn::<()>(\"a\", allowed(), run)",
        "let create = seccomp::start;\ncreate(\"a\", allowed(), early, run)",
        "\nuse crate::seccomp::spawn;\nspawn(\"a\", allowed(), run)",
        "\nuse crate::seccomp::{self, Allowed, spawn as create};",
        "\nuse crate::seccomp::{\n    Allowed, with_helpers,\n};",
        "\nuse crate::{lists, seccomp::{start}};",
        "\nuse crate::seccomp::*;",
        "\nuse crate::seccomp as threads;",
        "\nuse crate::seccomp::{self as threads};",
        "fn run() {\n    use crate::seccomp::{spawn};\n}",
        "\npub use crate::seccomp::{spawn};",
        "\npub(crate) use crate::seccomp::{spawn};",
        "\n    pub(in crate::run) use crate::seccomp::{start};",
        "seccomp::spawn(\"a\", allowed_for_operations(), run)",
    ] {
        assert!(names(bad).is_err(), "{bad}");
    }

    let compares = |text| is_compared(text, "a");
    assert!(compares("    lists::check(\"a\", &allowed(), &[]);"));
    assert!(compares("lists::check(\n    \"a\",\n    &allowed(),\n);"));
    assert!(!compares("assert_eq!(name, \"a\");"));
    assert!(!compares("// lists::check(\"a\", &allowed(), &[]);"));
    assert!(!compares("lists::check(\"b\", &allowed(), &[(1, \"a\")]);"));
    assert!(!compares("lists::check(\"a b\", &allowed(), &[]);"));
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
