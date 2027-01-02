//! What the tests with large numbers of random inputs have in common.
//!
//! A guest or a client of the management API chooses these inputs, so none of them may end the
//! process, make it wait forever or let it use more and more memory. A test makes inputs that are
//! nearly right, and compares what happens with a model that follows from the specification and not
//! from the code. Each test also counts which cases it has reached, and fails if some are too rare.
//!
//! Each test runs in a process of its own, and **every panic in it is a failure**. Without that, a
//! panic in the code of a device would stay hidden: it only stops this device.
//!
//! `cargo test` runs a short version with fixed seeds. The long one has other seeds every time. See
//! docs/testing.md for the commands. These variables change both:
//!
//! - `TIVISOR_SEED`: the seed of the first case. The next one has the next number.
//! - `TIVISOR_CASES`: how many cases to run. Then nothing checks how often they reach each path.
//! - `TIVISOR_SECONDS`: how long to begin new cases, if there is no number of cases.
//! - `TIVISOR_KEEP`: the numbers of the steps to do, with one case. The others are left out, which
//!   does not change the random numbers of these.
//!
//! After a failure, the test finds the case, leaves out steps as long as the failure stays the same,
//! and prints the steps that are left. This only works if the failure does not depend on the order
//! of the threads. Otherwise it prints what the threads did last, before the failure.

use std::backtrace::Backtrace;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::FileExt;
use std::os::unix::process::CommandExt;
use std::panic::{self, PanicHookInfo};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, TryLockError};
use std::time::{Duration, Instant};

use crate::virtqueue::{Random, new_seed, variable};

#[cfg(not(miri))]
mod platform;

/// Most cases at the same time. Each one can have some ten threads.
const MAX_THREADS: usize = 16;
/// How long one case may take. Most need some milliseconds.
const CASE_TIMEOUT: Duration = Duration::from_secs(30);
/// How long to look for a shorter list of steps.
const SHORTEN_TIME: Duration = Duration::from_secs(60);
/// How many of the last notes of a case are kept.
const MAX_NOTES: usize = 400;

/// Set in the process that runs the cases.
const ALONE: &str = "TIVISOR_INPUT_TEST_ALONE";
/// Set while only the place of the failure matters. Names in a backtrace take time.
const BRIEF: &str = "TIVISOR_INPUT_TEST_BRIEF";
/// The number of a file, where the process writes what it does. See [`Record`].
const RECORD: &str = "TIVISOR_INPUT_TEST_RECORD";
const SEED: &str = "TIVISOR_SEED";
const CASES: &str = "TIVISOR_CASES";
const SECONDS: &str = "TIVISOR_SECONDS";
const KEEP: &str = "TIVISOR_KEEP";

/// How much a test does unless the variables say something else.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Length {
    /// So many cases with the same seeds every time.
    Short(u64),
    /// As many cases as fit in so many seconds, with new seeds.
    Long(u64),
    /// So many cases with the same seeds, and the variables change nothing. For the tests of this
    /// module.
    Fixed(u64),
}

/// A test, as this module has to know it.
pub(crate) struct Test {
    /// `module_path!()`.
    pub(crate) module: &'static str,
    /// The name of the function with `#[test]`.
    pub(crate) name: &'static str,
    pub(crate) length: Length,
    /// Most memory of the process that is not RAM of a guest.
    pub(crate) max_mib: u64,
}

/// What a case can reach. The test fails if the cases reach one of them too rarely.
pub(crate) struct Paths(Vec<(&'static str, u64, AtomicU64)>);

impl Paths {
    /// Each one has a name, and must be reached at least so many times in 100 cases on average.
    pub(crate) fn new(paths: &[(&'static str, u64)]) -> Self {
        let paths = paths.iter().map(|&(name, least)| (name, least, 0.into()));
        Self(paths.collect())
    }

    #[track_caller]
    pub(crate) fn count(&self, name: &str) {
        self.add(name, 1);
    }

    #[track_caller]
    pub(crate) fn add(&self, name: &str, count: u64) {
        let path = self.0.iter().find(|(known, ..)| *known == name);
        let (.., counter) = path.unwrap_or_else(|| panic!("no path is named {name:?}"));
        counter.fetch_add(count, Ordering::Relaxed);
    }

    /// Only if the variables have not chosen the cases. A few of them reach too little.
    fn check(&self, cases: u64) {
        let mut rare = Vec::new();
        for (name, least, counter) in &self.0 {
            let count = counter.load(Ordering::Relaxed);
            println!("{count:>10} {name}");
            if count * 100 < cases * least {
                rare.push(*name);
            }
        }
        assert!(rare.is_empty(), "too rare in {cases} cases: {rare:?}");
    }
}

/// A case that runs, as the panic hook sees it.
struct Running {
    seed: AtomicU64,
    /// In milliseconds since the start of the process. `u64::MAX` when there is no case.
    since: AtomicU64,
    notes: Mutex<VecDeque<String>>,
}

static RUNNING: Mutex<Vec<Arc<Running>>> = Mutex::new(Vec::new());

thread_local! {
    /// The case that this thread belongs to.
    static OWN: RefCell<Option<Arc<Running>>> = const { RefCell::new(None) };
}

/// One case.
pub(crate) struct Case {
    pub(crate) seed: u64,
    keep: Option<Arc<[u64]>>,
    is_only_one: bool,
    notes: Notes,
}

impl Case {
    /// For everything before the steps.
    pub(crate) fn random(&self) -> Random {
        Random(self.seed)
    }

    /// Whether somebody looks for the reason of a failure in this case. Then the time does not
    /// matter.
    pub(crate) fn is_only_one(&self) -> bool {
        self.is_only_one
    }

    /// The steps with their numbers. Each one has random numbers of its own, so that they stay the
    /// same when other steps are left out.
    pub(crate) fn steps(&self, count: u64) -> impl Iterator<Item = (u64, Random)> + use<'_> {
        for step in self.keep.iter().flat_map(|keep| &**keep) {
            assert!(*step < count, "there is no step {step}");
        }
        let is_kept = |step: &u64| self.keep.as_ref().is_none_or(|keep| keep.contains(step));
        (0..count).filter(is_kept).map(|step| {
            if self.is_only_one {
                Record::begin_step(step);
            }
            (step, self.random_of(step))
        })
    }

    /// Also for another thread of the case, with a number that no step has.
    pub(crate) fn random_of(&self, step: u64) -> Random {
        let mut mixed = Random(self.seed ^ (step + 1).wrapping_mul(0xa076_1d64_78bd_642f));
        Random(mixed.next())
    }

    /// Remembers what the case does, for a failure.
    pub(crate) fn note(&self, text: impl FnOnce() -> String) {
        self.notes.note(text);
    }

    /// For the threads of a machine, which can need it for longer than this borrow.
    pub(crate) fn notes(&self) -> Notes {
        self.notes.clone()
    }
}

/// What a case has done.
#[derive(Clone)]
pub(crate) struct Notes {
    running: Arc<Running>,
    start: Instant,
}

impl Notes {
    pub(crate) fn note(&self, text: impl FnOnce() -> String) {
        let time = self.start.elapsed().as_micros();
        let thread = std::thread::current();
        let name = thread.name().unwrap_or("-");
        let line = format!("{time:>8} us {name}: {}", text());
        let mut notes = lock(&self.running.notes);
        if notes.len() == MAX_NOTES {
            notes.pop_front();
        }
        notes.push_back(line);
    }
}

/// A test that fails must not cause other failures, which hide the first one.
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Runs a test in another process, and fails if that does. `case` gets a value that `new` has made
/// once for each thread.
#[track_caller]
pub(crate) fn run<T>(
    test: &Test,
    paths: &Paths,
    new: impl Fn() -> T + Sync,
    case: impl Fn(&mut T, &Case) + Sync,
) {
    match examine(test, paths, new, case) {
        Ok(text) => println!("{text}"),
        Err(text) => panic!("{text}"),
    }
}

/// As [`run`], but returns what there is to know.
fn examine<T>(
    test: &Test,
    paths: &Paths,
    new: impl Fn() -> T + Sync,
    case: impl Fn(&mut T, &Case) + Sync,
) -> Result<String, String> {
    if std::env::var_os(ALONE).is_some() {
        run_cases(test, paths, new, case);
        return Ok(String::new());
    }
    let seed = variable(SEED).unwrap_or_else(|| match test.length {
        Length::Short(_) | Length::Fixed(_) => 1,
        Length::Long(_) => new_seed(),
    });
    let seed = if test.is_fixed() { 1 } else { seed };
    // Also in the output of a test that does not end.
    println!("{}::{} with {SEED}={seed:#x}", test.module, test.name);
    let first = Attempt::new(test, seed, &[]);
    let Some(failure) = first.failure() else {
        return Ok(first.text);
    };
    let mut result = format!("{}\n", first.text);
    if !test.is_fixed() && std::env::var_os(KEEP).is_some() {
        return Err(result);
    }
    let cases = first.cases();
    if cases.is_empty() {
        result.push_str("No case ran at that time.\n");
        return Err(result);
    }
    let count = cases.len();
    let Some((seed, alone)) = cases.into_iter().find_map(|seed| {
        let alone = Attempt::new(test, seed, &[(CASES, "1")]);
        (alone.failure() == Some(failure)).then_some((seed, alone))
    }) else {
        let _ = writeln!(
            result,
            "{count} cases ran at that time. Each of them was repeated alone, and did not fail like \
             that. So it depends on the order of the threads, or on how busy the host is."
        );
        return Err(result);
    };
    let (keep, last) = shorten(test, seed, alone);
    let list = keep.as_deref().map(list).unwrap_or_default();
    let _ = write!(
        result,
        "=== The same with one case, and with as few steps as possible. To repeat it:\n\
         {SEED}={seed:#x} {CASES}=1{} cargo test -p tivisor --lib {} -- --exact --include-ignored \
         --nocapture\n{}",
        list.iter()
            .map(|l| format!(" {KEEP}={l}"))
            .collect::<String>(),
        full_name(test),
        last.text
    );
    Err(result)
}

fn list(steps: &[u64]) -> Option<String> {
    let steps: Vec<_> = steps.iter().map(u64::to_string).collect();
    Some(steps.join(","))
}

fn full_name(test: &Test) -> String {
    let (_, module) = test.module.split_once("::").unwrap();
    format!("{module}::{}", test.name)
}

impl Test {
    fn is_fixed(&self) -> bool {
        matches!(self.length, Length::Fixed(_))
    }
}

/// What the other process does, in a file of this one. So it is known too if a signal ends the other
/// process, which then prints nothing.
struct Record(File);

impl Record {
    /// The steps of the only case begin here. Before, each thread has the seed of its case, and
    /// whether it runs.
    const STEPS: u64 = 4096;

    /// In the other process.
    fn write(place: u64, values: &[u64]) {
        static FILE: OnceLock<File> = OnceLock::new();
        let file = FILE.get_or_init(|| {
            let number = variable(RECORD).unwrap();
            File::options()
                .write(true)
                .open(format!("/proc/self/fd/{number}"))
                .unwrap()
        });
        let bytes: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()).collect();
        file.write_all_at(&bytes, place).unwrap();
    }

    fn set_case(thread: usize, seed: u64, runs: bool) {
        Self::write(thread as u64 * 16, &[seed, runs.into()]);
    }

    fn begin_step(step: u64) {
        static COUNT: AtomicU64 = AtomicU64::new(0);
        let index = COUNT.fetch_add(1, Ordering::Relaxed);
        Self::write(Self::STEPS + index * 8, &[step]);
    }

    fn new() -> Self {
        // SAFETY: the name is a string that ends with 0.
        let file = unsafe { libc::memfd_create(c"record".as_ptr(), libc::MFD_CLOEXEC) };
        assert!(file >= 0, "{}", io::Error::last_os_error());
        // SAFETY: it was just created and has no other owner.
        let file = unsafe { File::from_raw_fd(file) };
        file.set_len(Self::STEPS).unwrap();
        Self(file)
    }

    /// The seeds of the cases that run, and the steps that the only case has begun.
    fn read(&self) -> (Vec<u64>, Vec<u64>) {
        let mut bytes = vec![0; self.0.metadata().unwrap().len() as usize];
        self.0.read_exact_at(&mut bytes, 0).unwrap();
        let (threads, steps) = bytes.split_at(Self::STEPS as usize);
        let words = |bytes: &[u8]| -> Vec<u64> {
            let (words, _) = bytes.as_chunks();
            words.iter().map(|word| u64::from_le_bytes(*word)).collect()
        };
        let threads = words(threads);
        let (threads, _) = threads.as_chunks::<2>();
        let running = threads.iter().filter(|[_, runs]| *runs != 0);
        (running.map(|[seed, _]| *seed).collect(), words(steps))
    }
}

/// What a process with some cases has printed.
struct Attempt {
    text: String,
    success: bool,
    status: String,
    running: Vec<u64>,
    steps: Vec<u64>,
}

/// At the start of the lines that the other process prints for this one.
const FAILURE: &str = "input test failed: ";
const CASE: &str = "case with seed ";

impl Attempt {
    fn new(test: &Test, seed: u64, variables: &[(&str, &str)]) -> Self {
        let record = Record::new();
        let number = record.0.as_raw_fd();
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--include-ignored", "--exact", "--nocapture"])
            .arg(full_name(test));
        if test.is_fixed() {
            for name in [CASES, SECONDS, KEEP] {
                command.env_remove(name);
            }
        }
        command
            .env(ALONE, "1")
            .env(SEED, format!("{seed:#x}"))
            .env(RECORD, number.to_string())
            .envs(variables.iter().copied());
        let prepare = move || {
            // Linux makes no core dump with this limit, also not for a program of the host that
            // collects them. With 0, such a program still gets one.
            let limit = libc::rlimit {
                rlim_cur: 1,
                rlim_max: 1,
            };
            // SAFETY: the calls only read `limit`.
            let results = unsafe {
                [
                    libc::setrlimit(libc::RLIMIT_CORE, &limit),
                    libc::fcntl(number, libc::F_SETFD, 0),
                ]
            };
            match results {
                [0, 0] => Ok(()),
                _ => Err(io::Error::last_os_error()),
            }
        };
        // SAFETY: after the fork, it only makes two system calls, and allocates nothing.
        unsafe { command.pre_exec(prepare) };
        let output = command.output().unwrap();
        let Output { stdout, stderr, .. } = &output;
        let mut text = String::from_utf8_lossy(stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(stderr));
        // With a wrong name, there would be no test.
        let success = output.status.success() && text.contains("1 passed");
        if !success {
            let _ = writeln!(text, "{}", output.status);
        }
        let (running, steps) = record.read();
        Self {
            text,
            success,
            status: output.status.to_string(),
            running,
            steps,
        }
    }

    /// What has failed. The same for two attempts if the reason is probably the same.
    fn failure(&self) -> Option<&str> {
        if self.success {
            return None;
        }
        let mut lines = self.text.lines();
        Some(
            lines
                .find_map(|line| line.strip_prefix(FAILURE))
                .unwrap_or(&self.status),
        )
    }

    /// The case that has failed if that is known, or else all that ran.
    fn cases(&self) -> Vec<u64> {
        let lines = self.text.lines();
        let seeds = lines.filter_map(|line| line.strip_prefix(CASE)?.strip_prefix("0x"));
        let seeds = seeds.filter_map(|seed| u64::from_str_radix(seed, 16).ok());
        let seeds: Vec<_> = seeds.collect();
        if seeds.is_empty() {
            return self.running.clone();
        }
        seeds
    }
}

/// Leaves out steps as long as the failure stays the same.
fn shorten(test: &Test, seed: u64, full: Attempt) -> (Option<Vec<u64>>, Attempt) {
    let mut keep = full.steps.clone();
    if keep.is_empty() {
        return (None, full);
    }
    let end = Instant::now() + SHORTEN_TIME;
    let failure = full.failure();
    let mut part = keep.len().div_ceil(2);
    while part > 0 {
        let mut start = 0;
        while start < keep.len() && Instant::now() < end {
            let mut fewer = keep.clone();
            fewer.drain(start..(start + part).min(keep.len()));
            let steps = list(&fewer).unwrap();
            let attempt = Attempt::new(test, seed, &[(CASES, "1"), (KEEP, &steps), (BRIEF, "1")]);
            if attempt.failure() == failure {
                keep = fewer;
            } else {
                start += part;
            }
        }
        part = if part == 1 { 0 } else { part.div_ceil(2) };
    }
    let steps = list(&keep).unwrap();
    let last = Attempt::new(test, seed, &[(CASES, "1"), (KEEP, &steps)]);
    (Some(keep), last)
}

// In the other process.

/// A panic, or the end of the time.
struct Failed {
    what: String,
    details: String,
    /// It finds the names when somebody prints it.
    backtrace: Option<Backtrace>,
    /// The case of the thread, if it has one.
    own: Option<Arc<Running>>,
}

/// The first failure ends the process.
static HAS_FAILED: AtomicBool = AtomicBool::new(false);
static FAILED: Mutex<Option<Failed>> = Mutex::new(None);
/// Whether a thread looks for failures. The thread of a device may not read the files that a report
/// needs, and may not end the process.
static IS_WATCHED: AtomicBool = AtomicBool::new(false);

thread_local! {
    static IS_WATCHER: Cell<bool> = const { Cell::new(false) };
}

/// Ends the process without waiting for any thread.
fn fail(failed: Failed) -> ! {
    if !HAS_FAILED.swap(true, Ordering::SeqCst) {
        *lock(&FAILED) = Some(failed);
    }
    if !IS_WATCHED.load(Ordering::SeqCst) || IS_WATCHER.try_with(Cell::get).unwrap_or(false) {
        report();
    }
    loop {
        std::thread::park();
    }
}

/// Prints what is known about the first failure.
fn report() -> ! {
    let failed = loop {
        if let Some(failed) = lock(&FAILED).take() {
            break failed;
        }
        std::thread::yield_now();
    };
    let Failed {
        what,
        details,
        backtrace,
        own,
    } = failed;
    eprintln!("\n{FAILURE}{what}\n{details}");
    if let Some(backtrace) = backtrace {
        eprintln!("{backtrace}");
    }
    let load = std::fs::read_to_string("/proc/loadavg").unwrap_or_default();
    eprintln!("load of the host: {}", load.trim());
    let running = match RUNNING.try_lock() {
        Ok(running) => running.clone(),
        Err(TryLockError::Poisoned(e)) => e.into_inner().clone(),
        Err(TryLockError::WouldBlock) => Vec::new(),
    };
    let is_running = |r: &Arc<Running>| r.since.load(Ordering::Relaxed) != u64::MAX;
    let others = running.into_iter().filter(is_running);
    for case in own.map_or_else(|| others.collect(), |own| vec![own]) {
        eprintln!("{CASE}{:#x}", case.seed.load(Ordering::Relaxed));
        let notes = match case.notes.try_lock() {
            Ok(notes) => notes,
            Err(TryLockError::Poisoned(e)) => e.into_inner(),
            Err(TryLockError::WouldBlock) => continue,
        };
        notes.iter().for_each(|note| eprintln!("  {note}"));
    }
    // SAFETY: the call has no memory operand.
    unsafe { libc::_exit(101) }
}

fn report_panic(info: &PanicHookInfo<'_>) {
    // Not the text, which can have different numbers each time.
    let place = info.location().map(ToString::to_string).unwrap_or_default();
    let payload = info.payload();
    let text = payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("unknown reason");
    let thread = std::thread::current();
    let name = thread.name().unwrap_or("without a name");
    let is_brief = std::env::var_os(BRIEF).is_some();
    let own = OWN.try_with(|own| own.try_borrow().ok()?.clone());
    fail(Failed {
        what: format!("panic at {place}"),
        details: format!("thread '{name}': {text}"),
        backtrace: (!is_brief).then(Backtrace::force_capture),
        own: own.ok().flatten(),
    });
}

/// What all threads of this process do. Each line has the name, the state, the time on a CPU and
/// where the thread waits in the kernel.
fn all_threads() -> String {
    let mut text = String::new();
    let tasks = std::fs::read_dir("/proc/self/task").into_iter().flatten();
    for task in tasks.flatten() {
        let read = |name| std::fs::read_to_string(task.path().join(name)).unwrap_or_default();
        let (stat, place) = (read("stat"), read("wchan"));
        // The name is in parentheses and can have any characters.
        let (name, rest) = stat.rsplit_once(')').unwrap_or_default();
        let name = name.split_once('(').map_or("", |(_, name)| name);
        let fields: Vec<_> = rest.split_whitespace().collect();
        let field = |index: usize| fields.get(index).copied().unwrap_or("?");
        let (state, user, system) = (field(0), field(11), field(12));
        let _ = writeln!(
            text,
            "  {name}: {state}, {user} + {system} ticks on a CPU, waits in {place}"
        );
    }
    text
}

/// The memory of the process that no file has, in KiB. The RAM of the guests is shared memory and is
/// not a part of it.
fn anonymous_memory() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let value = status
        .lines()
        .find_map(|line| line.strip_prefix("RssAnon:"));
    let value = value.and_then(|value| value.trim().strip_suffix(" kB"));
    value.unwrap().parse().unwrap()
}

fn run_cases<T>(
    test: &Test,
    paths: &Paths,
    new: impl Fn() -> T + Sync,
    case: impl Fn(&mut T, &Case) + Sync,
) {
    panic::set_hook(Box::new(report_panic));
    let seed = variable(SEED).unwrap();
    let (count, seconds) = match test.length {
        _ if variable(CASES).is_some() => (variable(CASES).unwrap(), None),
        _ if variable(SECONDS).is_some() => (u64::MAX, variable(SECONDS)),
        Length::Short(count) | Length::Fixed(count) => (count, None),
        Length::Long(seconds) => (u64::MAX, Some(seconds)),
    };
    assert!(count > 0, "a test without any case shows nothing");
    let keep = std::env::var(KEEP).ok();
    assert!(keep.is_none() || count == 1, "{KEEP} needs {CASES}=1");
    let keep = keep.map(|list| {
        let steps = list.split(',').filter(|step| !step.is_empty());
        steps.map(|step| step.parse().unwrap()).collect()
    });
    let cpus = std::thread::available_parallelism().map_or(1, usize::from);
    let threads = cpus
        .min(MAX_THREADS)
        .min(count.try_into().unwrap_or(usize::MAX));
    let start = Instant::now();
    let end = seconds.map(|seconds| start + Duration::from_secs(seconds));
    let (next, active) = (AtomicU64::new(0), AtomicU64::new(threads as u64));
    let now = || start.elapsed().as_millis() as u64;
    let mut most = 0;
    IS_WATCHER.set(true);
    IS_WATCHED.store(true, Ordering::SeqCst);
    std::thread::scope(|scope| {
        for index in 0..threads {
            let (new, case, next, active, keep) = (&new, &case, &next, &active, &keep);
            let running = Arc::new(Running {
                seed: AtomicU64::new(seed),
                since: AtomicU64::new(u64::MAX),
                notes: Mutex::default(),
            });
            lock(&RUNNING).push(Arc::clone(&running));
            let run = move || {
                OWN.set(Some(Arc::clone(&running)));
                // These also have a limit: what `new` makes, a case, and the end of it all.
                let begin = || running.since.store(now(), Ordering::Relaxed);
                let end_part = || running.since.store(u64::MAX, Ordering::Relaxed);
                begin();
                let mut state = new();
                end_part();
                while end.is_none_or(|end| Instant::now() < end) {
                    let number = next.fetch_add(1, Ordering::Relaxed);
                    if number >= count {
                        break;
                    }
                    let seed = seed.wrapping_add(number);
                    lock(&running.notes).clear();
                    running.seed.store(seed, Ordering::Relaxed);
                    Record::set_case(index, seed, true);
                    begin();
                    let this = Case {
                        seed,
                        keep: keep.clone(),
                        is_only_one: count == 1,
                        notes: Notes {
                            running: Arc::clone(&running),
                            start: Instant::now(),
                        },
                    };
                    case(&mut state, &this);
                    end_part();
                    Record::set_case(index, seed, false);
                }
                begin();
                drop(state);
                end_part();
                active.fetch_sub(1, Ordering::Relaxed);
            };
            let builder = std::thread::Builder::new().name(format!("case{index}"));
            builder.spawn_scoped(scope, run).unwrap();
        }
        // A panic does not get here.
        while active.load(Ordering::Relaxed) != 0 {
            std::thread::sleep(Duration::from_millis(20));
            if HAS_FAILED.load(Ordering::SeqCst) {
                report();
            }
            let memory = anonymous_memory();
            most = most.max(memory);
            if memory > test.max_mib << 10 {
                fail(Failed {
                    what: "too much memory".into(),
                    details: format!("{memory} KiB"),
                    backtrace: None,
                    own: None,
                });
            }
            for running in &*lock(&RUNNING) {
                let since = running.since.load(Ordering::Relaxed);
                if Duration::from_millis(now().saturating_sub(since)) > CASE_TIMEOUT {
                    fail(Failed {
                        what: format!("a case has not ended in {CASE_TIMEOUT:?}"),
                        details: format!("the threads of the process:\n{}", all_threads()),
                        backtrace: None,
                        own: Some(Arc::clone(running)),
                    });
                }
            }
        }
    });
    if HAS_FAILED.load(Ordering::SeqCst) {
        report();
    }
    IS_WATCHED.store(false, Ordering::SeqCst);
    let cases = next.load(Ordering::Relaxed).min(count);
    assert!(cases > 0, "a test without any case shows nothing");
    println!(
        "{cases} cases from {SEED}={seed:#x} on {threads} threads in {:.1} s, {} MiB of memory",
        start.elapsed().as_secs_f64(),
        most >> 10
    );
    if variable(CASES).is_none() {
        paths.check(cases);
    }
}

mod tests {
    use super::*;
    use crate::on_panic;

    fn examine_fixed(
        name: &'static str,
        count: u64,
        case: impl Fn(&mut (), &Case) + Sync,
    ) -> Result<String, String> {
        let test = Test {
            module: module_path!(),
            name,
            length: Length::Fixed(count),
            max_mib: 1 << 10,
        };
        examine(&test, &Paths::new(&[]), || (), case)
    }

    /// The sum of random numbers below 4, one for each step.
    fn sum(case: &Case) -> u64 {
        let mut sum = 0;
        for (step, mut random) in case.steps(20) {
            let value = random.within(0..4);
            case.note(|| format!("step {step} adds {value}"));
            sum += value;
        }
        sum
    }

    /// A panic that the code of a device catches is found, also on another thread, and the steps
    /// that do not matter are left out.
    #[test]
    fn a_hidden_panic_is_a_failure_with_few_steps() {
        let name = "a_hidden_panic_is_a_failure_with_few_steps";
        let result = examine_fixed(name, 50, |(), case| {
            let sum = sum(case);
            if sum >= 35 {
                let thread = std::thread::spawn(move || {
                    on_panic::contain(|| panic!("the sum is {sum}"));
                });
                thread.join().unwrap();
            }
        });
        // The other process does not get here.
        let text = result.unwrap_err();
        let (_, last) = text.split_once("with as few steps as possible").unwrap();
        assert!(last.contains("the sum is 3"), "{text}");
        // 35 needs at least 12 steps of 3, and at most 20 are possible.
        let steps = last.lines().filter(|line| line.contains(" adds ")).count();
        assert!((12..20).contains(&steps), "{steps} steps: {text}");
        assert!(!last.contains("adds 0"), "{text}");
    }

    /// A process that a signal ends cannot say which case it was.
    #[test]
    fn a_signal_is_a_failure_with_few_steps() {
        let name = "a_signal_is_a_failure_with_few_steps";
        let result = examine_fixed(name, 50, |(), case| {
            if sum(case) >= 35 {
                std::process::abort();
            }
        });
        let text = result.unwrap_err();
        let (first, last) = text.split_once("with as few steps as possible").unwrap();
        let (_, keep) = last.split_once("TIVISOR_KEEP=").expect(&text);
        let steps = keep.split_whitespace().next().unwrap().split(',').count();
        assert!((12..20).contains(&steps), "{steps} steps: {text}");
        assert!(first.contains("SIGABRT"), "{text}");
        assert!(!text.contains("core dumped"), "{text}");
    }

    #[test]
    fn a_test_without_cases_or_with_unknown_steps_fails() {
        let name = "a_test_without_cases_or_with_unknown_steps_fails";
        let text = examine_fixed(name, 0, |(), _| {}).unwrap_err();
        assert!(text.contains("without any case"), "{text}");
        let keep = Some(Arc::from([3, 20]));
        let notes = Notes {
            running: Arc::new(Running {
                seed: 1.into(),
                since: 0.into(),
                notes: Mutex::default(),
            }),
            start: Instant::now(),
        };
        let case = Case {
            seed: 1,
            keep,
            is_only_one: false,
            notes,
        };
        let result = panic::catch_unwind(panic::AssertUnwindSafe(|| case.steps(20).count()));
        assert!(result.is_err());
        assert_eq!(case.steps(21).count(), 2);
    }
}
