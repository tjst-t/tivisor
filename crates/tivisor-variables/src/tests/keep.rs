//! `keep` with shorter times, in processes of their own, whatever fails there. `tests/process.rs` uses the
//! real program.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use tivisor_common::variables::restart::{Restart, RestartClient};
use tivisor_common::variables::{
    Client, Fault, GuestRequest, Hello, Image, Phase, Reply, Request, Saved, Server, Timeouts,
};

use super::files::TestDirectory;
use super::requests::{get, long, set};
use super::variable_peer::pair;
use super::*;
use crate::arguments::Start;
use crate::keep::{Body, Limits, keep_with};
use crate::log::Log;
use crate::program::exit_code;
use crate::rate::Rate;
use crate::serve::{End, Store, serve};

mod attacks;
mod trace;

const VARIABLE: &str = "TIVISOR_TEST_KEEP";
/// No test waits longer for something that should happen at once.
const LIMIT: Duration = Duration::from_secs(60);

/// What the other process does.
#[derive(Debug, Clone, Copy)]
struct Other {
    /// `BODIES`.
    body: usize,
    start: Start,
    total: u32,
    /// How many restarts do not wait, and how long the others do, in milliseconds.
    burst: u32,
    period: u32,
    /// In milliseconds.
    alone: u32,
}

const USUAL: Other = Other {
    body: 0,
    start: Start::Usual,
    total: 100,
    burst: 100,
    period: 1,
    alone: 60_000,
};
/// Until a child has ended after it was killed, in milliseconds.
const KILLED: u64 = 500;

/// The first ones serve. The second one changes the variables without waiting.
const BODIES: [Body; 3] = [serve, serve_at_once, attacks::attack];

fn serve_at_once(server: &mut Server, store: Store, _: Rate, log: &mut Log) -> End {
    serve(server, store, Rate::default(), log)
}

/// The command for `keep`, whose descriptors are given to it.
fn command(store: &Path, other: Other, given: [&OwnedFd; 2]) -> Command {
    let given = given.map(AsRawFd::as_raw_fd);
    let is_for_restore = u8::from(other.start != Start::Usual);
    let numbers = [
        given[0] as u32,
        given[1] as u32,
        other.body as u32,
        is_for_restore.into(),
        other.total,
        other.burst,
        other.period,
        other.alone,
    ];
    let numbers = numbers.map(|number| number.to_string()).join(":");
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .env(VARIABLE, format!("{numbers}:{}", store.display()))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let share = move || {
        for number in given {
            // SAFETY: the call has no memory operand.
            if unsafe { libc::fcntl(number, libc::F_SETFD, 0) } == -1 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    };
    // SAFETY: the closure only makes system calls.
    unsafe { command.pre_exec(share) };
    command
}

/// The library that runs the tests would create threads, but `keep` has only one. So this comes before it,
/// and before `main`.
#[used]
#[unsafe(link_section = ".init_array")]
static BEFORE_MAIN: extern "C" fn() = keep_in_another_process;

extern "C" fn keep_in_another_process() {
    let Ok(value) = std::env::var(VARIABLE) else {
        return;
    };
    let mut rest = value.as_str();
    let numbers: [u32; 8] = std::array::from_fn(|_| {
        let (number, after) = rest.split_once(':').unwrap();
        rest = after;
        number.parse().unwrap()
    });
    let [one, two, body, is_for_restore, total, burst, period, alone] = numbers;
    let limits = Limits {
        killed: Duration::from_millis(KILLED),
        alone: Duration::from_millis(alone.into()),
        rate: Rate::new(burst, Duration::from_millis(period.into())),
        total,
    };
    let start = match is_for_restore {
        0 => Start::Usual,
        _ => Start::Restore { is_new: false },
    };
    // As `main` of the standard library.
    // SAFETY: there is no handler.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) };
    attacks::remember_parent();
    let mut log = Log::default();
    let given = [one as RawFd, two as RawFd];
    let end = keep_with(
        Path::new(rest),
        given,
        start,
        limits,
        BODIES[body as usize],
        &mut log,
    );
    if let End::NotActivated(text) | End::Lost(text) = &end {
        log.write(text);
    }
    // SAFETY: the call has no memory operand.
    unsafe { libc::_exit(exit_code(&end).into()) }
}

/// A store with the value 0 for the variable `a`, and the generation that the record names.
fn new_store() -> (TestDirectory, Generation) {
    let test = TestDirectory::new();
    let recorded = Recorded {
        owner: 1,
        generation: None,
    };
    let mut content = content(0);
    content.variables = Vec::new();
    let opened = test.locked().open_new(recorded).unwrap();
    let prepared = opened.prepare(new_generation(Reason::Created, content));
    let first = prepared.unwrap().finish();
    (test, first)
}

/// A process of a test, which does not outlive it.
struct Process(std::process::Child);

impl Process {
    fn start(command: &mut Command) -> Self {
        Self(command.spawn().unwrap())
    }

    /// Returns the exit code, if there is one, and the messages.
    fn end(mut self) -> (Option<i32>, String) {
        let mut text = String::new();
        let mut errors = self.0.stderr.take().unwrap();
        errors.read_to_string(&mut text).unwrap();
        (self.0.wait().unwrap().code(), text)
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// `keep` with the two connections of the VMM.
fn start(store: &Path, other: Other) -> (Process, OwnedFd, RestartClient) {
    let (own, connection) = pair();
    let (own_control, control) = pair();
    let mut command = command(store, other, [&connection, &control]);
    let process = Process::start(&mut command);
    (process, own, RestartClient::new(own_control).unwrap())
}

/// What the VMM knows about the last change.
#[derive(Debug)]
struct Known {
    /// The record.
    recorded: Generation,
    /// The last value that was confirmed or read, and one that may be there instead.
    value: u32,
    maybe: Option<u32>,
    has_finished: bool,
}

impl Known {
    fn new(first: &Generation) -> Self {
        Self {
            recorded: first.clone(),
            value: 0,
            maybe: None,
            has_finished: false,
        }
    }

    fn see(&mut self, value: u32) {
        assert!(
            value == self.value || Some(value) == self.maybe,
            "{value}, but {self:?}"
        );
        self.value = value;
        self.maybe = None;
    }
}

struct Vmm(Client);

impl Vmm {
    fn new(socket: OwnedFd) -> Result<Self, Fault> {
        Ok(Self(Client::new(socket, Timeouts::USUAL)?))
    }

    /// Fails also after a refusal.
    fn ask(&mut self, request: Request) -> Result<Reply, Fault> {
        match self.0.call(request, None)? {
            Reply::Refused(_) => Err(Fault::Closed),
            reply => Ok(reply),
        }
    }

    fn open(&mut self, recorded: &Generation) -> Result<(), Fault> {
        self.ask(Request::Hello(Hello::new(Image::Variables)))?;
        self.ask(Request::Open(tivisor_common::variables::Recorded {
            owner: 1,
            generation: Some(recorded.clone()),
        }))?;
        Ok(())
    }

    fn guest(&mut self, request: Vec<u8>) -> Result<Vec<u8>, Fault> {
        match self.ask(Request::Guest(GuestRequest::new(request).unwrap()))? {
            Reply::Guest(answer) => Ok(answer),
            other => panic!("{other:?}"),
        }
    }

    /// `None` if the guest gets an error.
    fn read(&mut self) -> Result<Option<u32>, Fault> {
        let answer = self.guest(get("a", 4))?;
        let value = answer[answer.len() - 4..].try_into().unwrap();
        Ok((long(&answer, 32) == 0).then(|| u32::from_le_bytes(value)))
    }

    /// Whether the guest hears of a success.
    fn write(&mut self, value: u32) -> Result<bool, Fault> {
        let answer = self.guest(set("a", 7, &value.to_le_bytes()))?;
        Ok(long(&answer, 32) == 0)
    }

    /// From the first request until the guest runs.
    fn begin(&mut self, known: &mut Known) -> Result<(), Fault> {
        self.open(&known.recorded)?;
        let Reply::Prepared { generation, .. } = self.ask(Request::Prepare { creates: true })?
        else {
            panic!("nothing was prepared");
        };
        known.recorded = generation.clone();
        self.ask(Request::Activate(generation))?;
        // Whoever has missed a value does not see it later either.
        known.see(self.read()?.unwrap_or(0));
        Ok(())
    }

    fn change(&mut self, known: &mut Known, value: u32) -> Result<(), Fault> {
        known.maybe = Some(value);
        if self.write(value)? {
            known.value = value;
        }
        // Without a success, nothing has changed.
        known.maybe = None;
        Ok(())
    }

    fn finish(&mut self) -> Result<Generation, Fault> {
        match self.ask(Request::Finish)? {
            Reply::Finished(last) => Ok(last.unwrap()),
            other => panic!("{other:?}"),
        }
    }
}

/// A VM that is reset twice with a new process each time, and whenever something fails.
fn use_it(first: OwnedFd, control: &mut RestartClient, known: &mut Known, what: &str) {
    let mut connection = Some(first);
    let mut done = 0;
    // Each change of a test makes one step fail, and one more restart may follow.
    for _ in 0..8 {
        if let Some(socket) = connection.take() {
            let run = |known: &mut Known| -> Result<(), Fault> {
                let mut vmm = Vmm::new(socket)?;
                vmm.begin(known)?;
                for _ in 0..2 {
                    vmm.change(known, known.value + 1)?;
                }
                if done == 2 {
                    known.recorded = vmm.finish()?;
                    known.has_finished = true;
                }
                Ok(())
            };
            if run(known).is_ok() {
                done += 1;
            }
            if known.has_finished {
                return;
            }
        }
        let answer = control
            .ask()
            .and_then(|()| control.wait(Instant::now() + LIMIT));
        match answer {
            Ok(answer) => {
                if let Restart::Started(socket) = answer.result {
                    connection = Some(socket);
                }
            }
            Err(Fault::TimedOut) => panic!("{what}: there is no answer"),
            Err(_) => return,
        }
    }
    panic!("{what}: it never ends: {known:?}");
}

/// Whatever has happened, the store has the last change, and can be used at once.
fn check_store(test: &TestDirectory, known: &mut Known) {
    let recorded = Recorded {
        owner: 1,
        generation: Some(known.recorded.clone()),
    };
    let opened = test.locked().open(recorded).unwrap();
    let candidate = opened.candidate().unwrap();
    let value = candidate.content.variables.first();
    let value = value.map_or(0, |a| u32::from_le_bytes(a.value[..].try_into().unwrap()));
    known.see(value);
}

#[test]
fn the_limits_are_those_of_the_specification() {
    let mut limits = Limits::usual();
    assert_eq!(limits.killed, Duration::from_secs(10));
    assert_eq!(limits.alone, Duration::from_secs(30));
    assert_eq!(limits.total, 100);
    let mut now = Instant::now();
    let waits: Vec<_> = (0..12)
        .map(|_| {
            let wait = limits.rate.add(now);
            now += wait;
            wait.as_secs()
        })
        .collect();
    assert_eq!(waits, [0, 0, 0, 0, 0, 0, 0, 0, 10, 10, 10, 10]);
}

/// The next `serve` cannot store more often because it is a new one.
#[test]
fn a_new_process_has_no_changes_without_a_wait() {
    let now = Instant::now();
    let mut rate = Rate::default().used_up(now);
    assert_eq!(rate.add(now), crate::rate::PERIOD);
    let mut rate = Rate::default().used_up(now);
    let later = now + 10 * crate::rate::PERIOD;
    let waits: Vec<_> = (0..11).map(|_| rate.add(later).is_zero()).collect();
    assert_eq!(waits.iter().filter(|is_zero| **is_zero).count(), 10);
}

#[test]
fn there_is_an_end_of_all_restarts() {
    let (test, first) = new_store();
    let limited = Other { total: 3, ..USUAL };
    let (process, socket, mut control) = start(&test.0, limited);
    let mut known = Known::new(&first);
    let mut vmm = Vmm::new(socket).unwrap();
    vmm.begin(&mut known).unwrap();
    for left in [2, 1, 0] {
        control.ask().unwrap();
        let answer = control.wait(Instant::now() + LIMIT).unwrap();
        assert_eq!(answer.left, left);
        let Restart::Started(socket) = answer.result else {
            panic!("{answer:?}");
        };
        vmm = Vmm::new(socket).unwrap();
        vmm.begin(&mut known).unwrap();
        vmm.change(&mut known, left + 10).unwrap();
    }
    for _ in 0..3 {
        control.ask().unwrap();
        let answer = control.wait(Instant::now() + LIMIT).unwrap();
        assert_eq!(answer.left, 0);
        assert!(matches!(answer.result, Restart::NoneLeft), "{answer:?}");
    }
    // The last one still works.
    vmm.change(&mut known, 20).unwrap();
    known.recorded = vmm.finish().unwrap();
    assert_eq!(process.end().0, Some(0));
    check_store(&test, &mut known);
    assert_eq!(known.value, 20);
}

/// Requests that come too fast wait, but the end of the VMM does not.
#[test]
fn restarts_wait_for_their_turn() {
    let (test, _) = new_store();
    let slow = Other {
        burst: 2,
        period: 700,
        ..USUAL
    };
    let (process, _socket, mut control) = start(&test.0, slow);
    // Two of the four wait. A slow start takes time from the waits, but not from the sum.
    let begin = Instant::now();
    for _ in 0..4 {
        control.ask().unwrap();
        let answer = control.wait(Instant::now() + LIMIT).unwrap();
        assert!(matches!(answer.result, Restart::Started(_)));
    }
    let time = begin.elapsed();
    assert!(time >= Duration::from_millis(2 * 700), "{time:?}");
    drop(control);
    assert_eq!(process.end().0, Some(3));

    let slow = Other {
        burst: 1,
        period: 60_000,
        ..USUAL
    };
    let (process, _socket, mut control) = start(&test.0, slow);
    let begin = Instant::now();
    control.ask().unwrap();
    control.wait(Instant::now() + LIMIT).unwrap();
    control.ask().unwrap();
    thread::sleep(Duration::from_millis(200));
    assert!(control.receive().unwrap().is_none());
    drop(control);
    assert_eq!(process.end().0, Some(3));
    assert!(begin.elapsed() < Duration::from_secs(30));
}

/// Its connection stays open, so it does not notice that the VMM has ended.
#[test]
fn a_child_that_does_not_end_is_killed() {
    let (test, first) = new_store();
    let short = Other {
        alone: 700,
        ..USUAL
    };
    let (process, socket, control) = start(&test.0, short);
    let mut vmm = Vmm::new(socket).unwrap();
    vmm.begin(&mut Known::new(&first)).unwrap();
    let begin = Instant::now();
    drop(control);
    let (code, text) = process.end();
    assert_eq!(code, Some(3));
    assert!(text.contains("was killed"), "{text}");
    assert!(begin.elapsed() >= Duration::from_millis(600));
    drop(test.locked());
}

/// `Load` can replace the keys without a signature. So a VMM that somebody has taken over must not get it
/// again.
#[test]
fn only_the_first_process_accepts_saved_variables() {
    let (test, first) = new_store();
    let restore = Other {
        start: Start::Restore { is_new: false },
        ..USUAL
    };
    let (process, socket, mut control) = start(&test.0, restore);
    let mut known = Known::new(&first);
    let mut vmm = Vmm::new(socket).unwrap();
    vmm.begin(&mut known).unwrap();
    let Reply::Saved(saved) = vmm.ask(Request::Save).unwrap() else {
        panic!("nothing was saved");
    };
    vmm.finish().unwrap();
    assert_eq!(process.end().0, Some(0));

    let (process, socket, mut second_control) = start(&test.0, restore);
    std::mem::swap(&mut control, &mut second_control);
    let load = |vmm: &mut Vmm, saved: &Saved| {
        vmm.open(&known.recorded).unwrap();
        vmm.ask(Request::Load(saved.clone()))
    };
    let mut vmm = Vmm::new(socket).unwrap();
    assert!(matches!(load(&mut vmm, &saved), Ok(Reply::Loaded { .. })));
    // Also if the first one was never activated.
    for _ in 0..2 {
        control.ask().unwrap();
        let answer = control.wait(Instant::now() + LIMIT).unwrap();
        let Restart::Started(socket) = answer.result else {
            panic!("{answer:?}");
        };
        let mut vmm = Vmm::new(socket).unwrap();
        assert_eq!(load(&mut vmm, &saved), Err(Fault::Closed));
    }
    drop(control);
    let (code, text) = process.end();
    assert_eq!(code, Some(3));
    assert_eq!(text.matches("at the wrong time").count(), 2, "{text}");
}

/// The VMM asks for another process as soon as the last one has failed, and that ends it at once. So the
/// reason has to be there before the VMM can notice anything.
#[test]
fn every_reason_is_written_before_the_vmm_hears_of_the_failure() {
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Failure {
        Version,
        Record,
        Packet,
        Device,
        Restrictions,
    }
    const ALL: [(Failure, &str); 5] = [
        (Failure::Version, "the versions do not fit"),
        (
            Failure::Record,
            "the owner in the ownership record has a smaller number",
        ),
        (Failure::Packet, "a message is not correct: "),
        (Failure::Device, "a request that its device has to refuse"),
        (
            Failure::Restrictions,
            "cannot restrict the files (Landlock)",
        ),
    ];
    for (failure, expected) in ALL {
        let (test, first) = new_store();
        let (own, connection) = pair();
        let (own_control, control) = pair();
        let command = command(&test.0, USUAL, [&connection, &control]);
        let mut control_client = RestartClient::new(own_control).unwrap();
        // The first process needs a long time for each message, so nothing depends on luck.
        let trace = thread::spawn(move || {
            trace::run_slowly(command, [connection, control], |number| {
                if number == libc::SYS_write {
                    thread::sleep(Duration::from_millis(200));
                }
                let fails =
                    failure == Failure::Restrictions && number == libc::SYS_landlock_create_ruleset;
                fails.then_some(trace::Change::Error(libc::ENOSYS))
            })
        });

        let mut raw = None;
        if failure == Failure::Packet {
            // SAFETY: the bytes are valid for the call.
            let sent = unsafe { libc::send(own.as_raw_fd(), [7_u8; 40].as_ptr().cast(), 40, 0) };
            assert_eq!(sent, 40);
            let mut byte = 0_u8;
            // SAFETY: the byte is valid for the call, which waits for the end of the connection.
            let got = unsafe { libc::recv(own.as_raw_fd(), (&raw mut byte).cast(), 1, 0) };
            assert!(got <= 0, "{got}");
            raw = Some(own);
        } else {
            let mut vmm = Vmm::new(own).unwrap();
            let result = match failure {
                Failure::Version => {
                    let mut hello = Hello::new(Image::Variables);
                    hello.versions = [1_000; 2];
                    vmm.ask(Request::Hello(hello)).map(|_| ())
                }
                Failure::Record => {
                    let mut later = first.clone();
                    later.number.owner = 2;
                    vmm.open(&later)
                }
                _ => {
                    let mut known = Known::new(&first);
                    vmm.begin(&mut known)
                        .and_then(|()| vmm.guest(vec![0; 24]).map(|_| ()))
                }
            };
            assert!(result.is_err(), "{failure:?}");
        }
        control_client.ask().unwrap();
        let answer = control_client.wait(Instant::now() + LIMIT).unwrap();
        assert!(matches!(answer.result, Restart::Started(_)), "{answer:?}");
        drop((answer, control_client, raw));
        let errors = trace.join().unwrap().errors();
        assert_eq!(errors.matches(expected).count(), 1, "{failure:?}: {errors}");
    }
}

/// A restart gives nothing that `Reset` does not give (6.3).
#[test]
fn a_new_process_is_as_after_a_reset() {
    let (test, first) = new_store();
    let (process, socket, mut control) = start(&test.0, USUAL);
    let mut known = Known::new(&first);
    let mut vmm = Vmm::new(socket).unwrap();
    vmm.begin(&mut known).unwrap();
    for (name, attributes) in [("a", 7), ("b", 3), ("volatile", 6), ("early", 2)] {
        let answer = vmm.guest(set(name, attributes, &[1; 4])).unwrap();
        assert_eq!(long(&answer, 32), 0, "{name}");
    }
    known.value = 0x0101_0101;
    vmm.ask(Request::Phase(Phase::Runtime)).unwrap();
    let state = |vmm: &mut Vmm| match vmm.ask(Request::Save).unwrap() {
        // Everything that decides what the guest can do. The rest is where the generation comes from.
        Reply::Saved(saved) => crate::state::load(&saved).unwrap().variables,
        other => panic!("{other:?}"),
    };
    let before = state(&mut vmm);
    vmm.ask(Request::Reset).unwrap();
    let after_reset = state(&mut vmm);
    assert_ne!(before, after_reset);

    control.ask().unwrap();
    let answer = control.wait(Instant::now() + LIMIT).unwrap();
    let Restart::Started(socket) = answer.result else {
        panic!("{answer:?}");
    };
    let mut vmm = Vmm::new(socket).unwrap();
    vmm.begin(&mut known).unwrap();
    let after_restart = state(&mut vmm);
    assert_eq!(after_restart, after_reset);
    vmm.finish().unwrap();
    assert_eq!(process.end().0, Some(0));
}

/// Without it, only the files of its own user would be safe from `keep`. A child restricts itself, so the
/// attacks of a child do not show this.
#[test]
fn the_parent_restricts_its_files_before_the_first_child() {
    let (test, first) = new_store();
    let (own, connection) = pair();
    let (own_control, control) = pair();
    let command = command(&test.0, USUAL, [&connection, &control]);
    let trace = thread::spawn(move || {
        trace::run(command, [connection, control], trace::Target::Keep, None)
    });
    let mut vmm = Vmm::new(own).unwrap();
    vmm.begin(&mut Known::new(&first)).unwrap();
    vmm.finish().unwrap();
    drop(own_control);
    let traced = trace.join().unwrap();
    assert_eq!(traced.code, Some(0));
    let place = |number| traced.calls.iter().position(|call| *call == number);
    let restricted = place(libc::SYS_landlock_restrict_self).expect("Landlock is not used");
    assert!(Some(restricted) < place(libc::SYS_clone));
}

/// Every system call of `keep`, and of one of its children, is changed once.
#[test]
fn whatever_fails_there_is_one_process_and_no_change_gets_lost() {
    use trace::{Change, Target, run};
    let once = |target, change| {
        let (test, first) = new_store();
        let mut known = Known::new(&first);
        let other = Other {
            body: 1,
            alone: 2_000,
            ..USUAL
        };
        let (own, connection) = pair();
        let (own_control, control) = pair();
        let command = command(&test.0, other, [&connection, &control]);
        let mut control_client = RestartClient::new(own_control).unwrap();
        let traced = thread::scope(|scope| {
            let trace = scope.spawn(move || run(command, [connection, control], target, change));
            let what = format!("{target:?}, {change:?}");
            use_it(own, &mut control_client, &mut known, &what);
            drop(control_client);
            trace.join().unwrap()
        });
        check_store(&test, &mut known);
        (traced, known)
    };

    for target in [Target::Keep, Target::Child(3)] {
        let (usual, known) = once(target, None);
        assert_eq!((usual.code, known.value), (Some(0), 6), "{target:?}");
        assert!(known.has_finished);
        let mut changes = Vec::new();
        for (index, number) in usual.calls.iter().enumerate() {
            let before = &usual.calls[..index];
            let call = (
                *number,
                before.iter().filter(|other| *other == number).count(),
            );
            let all = [
                Change::Kill,
                Change::Error(libc::EPERM),
                Change::Error(libc::EINTR),
                Change::Error(libc::ENOMEM),
                Change::Pretend,
            ];
            let possible = all.into_iter().filter(|change| change.is_possible(*number));
            changes.extend(possible.map(|change| (call, change)));
        }
        let next = AtomicUsize::new(0);
        let results = Mutex::new(BTreeMap::<_, usize>::new());
        let missed = AtomicUsize::new(0);
        thread::scope(|scope| {
            for _ in 0..12 {
                scope.spawn(|| {
                    while let Some(change) =
                        changes.get(next.fetch_add(1, Ordering::Relaxed)).copied()
                    {
                        let (traced, known) = once(target, Some(change));
                        let changed = traced.changed;
                        let what = format!("{target:?}, {change:?}, {changed:?}");
                        let (code, were_two, is_left) =
                            (traced.code, traced.were_two, traced.is_left);
                        let errors = traced.errors();
                        // Only the end of both is a proof that nobody uses the store.
                        assert!(!were_two, "{what}: {errors}");
                        if let Some(0 | 1) = code {
                            assert!(!is_left, "{what}: {errors}");
                        }
                        if code == Some(0) {
                            assert!(known.has_finished, "{what}: {errors}");
                        }
                        if changed.is_none() {
                            missed.fetch_add(1, Ordering::Relaxed);
                        }
                        let result = (code, known.has_finished);
                        *results.lock().unwrap().entry(result).or_default() += 1;
                    }
                });
            }
        });
        // Those that wait can be fewer than in the first run.
        let missed = missed.into_inner();
        assert!(missed <= changes.len() / 10, "{missed}");
        println!(
            "{target:?}: {} calls, {} changes, {missed} missed: {:?}",
            usual.calls.len(),
            changes.len(),
            results.lock().unwrap()
        );
    }
}

/// The last process ends between the request and the signal. The VMM has everything then, so a new one
/// would only use the store after the end of the VM.
#[test]
fn nothing_follows_a_finished_process() {
    let (test, first) = new_store();
    let (own, connection) = pair();
    let (own_control, control) = pair();
    let command = command(&test.0, USUAL, [&connection, &control]);
    let mut client = RestartClient::new(own_control).unwrap();
    let (go, may_go) = mpsc::channel();
    let trace =
        thread::spawn(move || trace::run_until_kill(command, [connection, control], may_go));
    let mut known = Known::new(&first);
    let copy = own.try_clone().unwrap();
    let mut vmm = Vmm::new(own).unwrap();
    vmm.begin(&mut known).unwrap();
    client.ask().unwrap();
    known.recorded = vmm.finish().unwrap();
    // Its exit code is certain before its descriptors are closed.
    let mut entry = libc::pollfd {
        fd: copy.as_raw_fd(),
        events: 0,
        revents: 0,
    };
    // SAFETY: the entry is valid for the call.
    let count = unsafe { libc::poll(&raw mut entry, 1, LIMIT.as_millis() as libc::c_int) };
    assert_eq!((count, entry.revents), (1, libc::POLLHUP));
    go.send(()).unwrap();
    let answer = client.wait(Instant::now() + LIMIT);
    assert!(matches!(answer, Err(Fault::Closed)), "{answer:?}");
    let traced = trace.join().unwrap();
    assert_eq!((traced.code, traced.forks), (Some(0), 1));
    check_store(&test, &mut known);
}

/// A kill that has no effect, and one whose effect nobody hears of.
#[test]
fn without_a_proof_of_the_end_there_is_no_new_process() {
    use trace::{Change, run_all};
    for change in [Change::Pretend, Change::Error(libc::EPERM)] {
        for number in [libc::SYS_kill, libc::SYS_waitid] {
            if change == Change::Pretend || number == libc::SYS_waitid {
                let (test, first) = new_store();
                let (own, connection) = pair();
                let (own_control, control) = pair();
                let other = Other {
                    alone: 700,
                    ..USUAL
                };
                let command = command(&test.0, other, [&connection, &control]);
                let mut client = RestartClient::new(own_control).unwrap();
                let trace =
                    thread::spawn(move || run_all(command, [connection, control], number, change));
                let mut known = Known::new(&first);
                let mut vmm = Vmm::new(own).unwrap();
                vmm.begin(&mut known).unwrap();
                for left in [99, 98] {
                    let begin = Instant::now();
                    client.ask().unwrap();
                    let answer = client.wait(Instant::now() + LIMIT).unwrap();
                    assert!(matches!(answer.result, Restart::NotEnded), "{answer:?}");
                    assert_eq!(answer.left, left);
                    assert!(begin.elapsed() >= Duration::from_millis(KILLED));
                }
                if number == libc::SYS_kill {
                    // It really runs, and nobody else can use the store.
                    vmm.change(&mut known, 5).unwrap();
                    assert!(fs::File::open(&test.0).unwrap().try_lock().is_err());
                }
                drop(client);
                let traced = trace.join().unwrap();
                assert_eq!((traced.code, traced.forks), (Some(3), 1));
                assert!(!traced.were_two);
                assert_eq!(traced.is_left, number == libc::SYS_kill);
                drop(vmm);
                let errors = traced.errors();
                assert!(
                    errors.contains("may still use the UEFI variables"),
                    "{errors}"
                );
            }
        }
    }
}
