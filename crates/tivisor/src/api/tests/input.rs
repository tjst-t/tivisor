//! Random requests to the API, and a model of it that is written from the specification (2.2, 2.3, 5,
//! 6.2 to 6.5 and 8.1 in `docs/spec/02-management-api/02-vmm-socket.md`) and from the definition of
//! the interface. Most requests are correct except for one to three places.
//!
//! One thread decides everything, so a seed always gives the same order. The VM is one of this test,
//! and the time of the connections is not the real one. Another test has real threads.
//!
//! The model shares nothing with the product except the types in which both give their results.

use std::collections::{BTreeMap, VecDeque};
use std::fs::File;
use std::os::fd::IntoRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use super::operations::{error_of, saved};
use super::vm::{VM, at, check, fields, read, running, status};
use super::*;
use crate::api::control::{Answering, Next as NextOf, Reply};
use crate::api::descriptors::Descriptor;
use crate::api::request::{Asked, Question};
use crate::api::status::Summary;
use crate::api::{Console, Jobs, Status, Vm as VmOfStatus};
use crate::bars::BarId;
use crate::blockers::{Blocker, Code};
use crate::control::{Event, ResetReason};
use crate::device_names::DeviceNames;
use crate::input_tests::{Case, Length, Paths, Test, run};
use crate::machine::{
    Activity, ChangedSinceSave, LateAnswer, MachineStatus, OperationError, PauseReasons,
    PowerButtonError, VmState,
};
use crate::save::{Progress, SaveError, SaveFiles, Saved, SavedMoment};
use crate::serial::SerialInput;
use crate::virtqueue::Random;

mod threads;

const INSTANCE: &str = "00ff";
const SERVICE: &str = "org.varlink.service";

// JSON as 2.2 has it.

#[derive(Debug, Clone, PartialEq)]
enum Json {
    Null,
    Bool(bool),
    Int(i64),
    Text(String),
    List(Vec<Json>),
    /// In the order of the text. The model refuses the same name twice when it reads.
    Object(Vec<(String, Json)>),
}

const MOST_ELEMENTS: usize = 1024;
const LONGEST_TEXT: usize = 1024;
const DEEPEST: usize = 8;
const LARGEST: i64 = (1 << 53) - 1;

struct Reader<'a> {
    text: &'a [u8],
    elements: usize,
}

impl Reader<'_> {
    /// `None` if the text is not a request that may be read.
    fn message(text: &[u8]) -> Option<Json> {
        std::str::from_utf8(text).ok()?;
        let mut reader = Reader { text, elements: 0 };
        let value = reader.value(1)?;
        reader.space();
        (reader.text.is_empty() && matches!(value, Json::Object(_))).then_some(value)
    }

    fn space(&mut self) {
        while let [b' ' | b'\t' | b'\n' | b'\r', rest @ ..] = self.text {
            self.text = rest;
        }
    }

    fn take(&mut self, expected: &[u8]) -> Option<()> {
        self.text = self.text.strip_prefix(expected)?;
        Some(())
    }

    fn next_is(&mut self, byte: u8) -> bool {
        self.space();
        self.take(&[byte]).is_some()
    }

    /// The outer object is at depth 1. Each element of an array or an object counts.
    fn value(&mut self, depth: usize) -> Option<Json> {
        self.space();
        match *self.text.first()? {
            b'n' => self.take(b"null").map(|()| Json::Null),
            b't' => self.take(b"true").map(|()| Json::Bool(true)),
            b'f' => self.take(b"false").map(|()| Json::Bool(false)),
            b'"' => self.string().map(Json::Text),
            b'-' | b'0'..=b'9' => self.number(),
            b'[' | b'{' if depth > DEEPEST => None,
            b'[' => {
                self.take(b"[")?;
                let mut values = Vec::new();
                if self.next_is(b']') {
                    return Some(Json::List(values));
                }
                loop {
                    self.count()?;
                    values.push(self.value(depth + 1)?);
                    if self.next_is(b']') {
                        return Some(Json::List(values));
                    }
                    self.take(b",")?;
                }
            }
            b'{' => {
                self.take(b"{")?;
                let mut members: Vec<(String, Json)> = Vec::new();
                if self.next_is(b'}') {
                    return Some(Json::Object(members));
                }
                loop {
                    self.count()?;
                    self.space();
                    let name = self.string()?;
                    if !self.next_is(b':') || members.iter().any(|(n, _)| *n == name) {
                        return None;
                    }
                    members.push((name, self.value(depth + 1)?));
                    if self.next_is(b'}') {
                        return Some(Json::Object(members));
                    }
                    self.take(b",")?;
                }
            }
            _ => None,
        }
    }

    fn count(&mut self) -> Option<()> {
        self.elements += 1;
        (self.elements <= MOST_ELEMENTS).then_some(())
    }

    fn number(&mut self) -> Option<Json> {
        let is_negative = self.take(b"-").is_some();
        let digits = self.text.iter().take_while(|b| b.is_ascii_digit()).count();
        let (number, rest) = self.text.split_at(digits);
        // A fraction and an exponent are not allowed, and neither is a zero before other digits.
        if digits == 0
            || digits > 1 && number[0] == b'0'
            || matches!(rest.first(), Some(b'.' | b'e' | b'E'))
        {
            return None;
        }
        self.text = rest;
        let mut value: i64 = 0;
        for digit in number {
            value = value * 10 + i64::from(digit - b'0');
            if value > LARGEST {
                return None;
            }
        }
        Some(Json::Int(if is_negative { -value } else { value }))
    }

    fn string(&mut self) -> Option<String> {
        self.take(b"\"")?;
        let mut text = Vec::new();
        loop {
            let (&byte, rest) = self.text.split_first()?;
            self.text = rest;
            match byte {
                b'"' => break,
                0..0x20 => return None,
                b'\\' => {
                    let character = self.escaped()?;
                    text.extend(character.encode_utf8(&mut [0; 4]).as_bytes());
                }
                byte => text.push(byte),
            }
        }
        let text = String::from_utf8(text).unwrap();
        (text.len() <= LONGEST_TEXT && !text.contains('\0')).then_some(text)
    }

    fn escaped(&mut self) -> Option<char> {
        let (&byte, rest) = self.text.split_first()?;
        self.text = rest;
        Some(match byte {
            b'"' | b'\\' | b'/' => byte.into(),
            b'b' => '\u{8}',
            b'f' => '\u{c}',
            b'n' => '\n',
            b'r' => '\r',
            b't' => '\t',
            b'u' => {
                let first = self.hex()?;
                if !(0xd800..0xdc00).contains(&first) {
                    // This also refuses the second half of a pair.
                    return char::from_u32(first);
                }
                self.take(b"\\u")?;
                let second = self.hex()?;
                let low = second.checked_sub(0xdc00).filter(|low| *low < 0x400)?;
                char::from_u32(0x1_0000 + ((first - 0xd800) << 10) + low)?
            }
            _ => return None,
        })
    }

    fn hex(&mut self) -> Option<u32> {
        let (digits, rest) = self.text.split_at_checked(4)?;
        self.text = rest;
        digits.iter().try_fold(0, |value, digit| {
            Some(value * 16 + (*digit as char).to_digit(16)?)
        })
    }
}

/// Writes a value in one of the ways that mean the same.
fn write(value: &Json, random: &mut Random, to: &mut Vec<u8>) {
    let space = |random: &mut Random, to: &mut Vec<u8>| {
        while random.one_in(12) {
            to.push(random.pick(b" \t\r\n"));
        }
    };
    space(random, to);
    match value {
        Json::Null => to.extend(b"null"),
        Json::Bool(value) => to.extend(value.to_string().bytes()),
        Json::Int(0) if random.one_in(4) => to.extend(b"-0"),
        Json::Int(value) => to.extend(value.to_string().bytes()),
        Json::Text(text) => write_text(text, random, to),
        Json::List(values) => {
            to.push(b'[');
            for (i, value) in values.iter().enumerate() {
                if i > 0 {
                    to.push(b',');
                }
                write(value, random, to);
            }
            to.push(b']');
        }
        Json::Object(members) => {
            to.push(b'{');
            for (i, (name, value)) in members.iter().enumerate() {
                if i > 0 {
                    to.push(b',');
                }
                space(random, to);
                write_text(name, random, to);
                space(random, to);
                to.push(b':');
                write(value, random, to);
            }
            to.push(b'}');
        }
    }
    space(random, to);
}

fn write_text(text: &str, random: &mut Random, to: &mut Vec<u8>) {
    to.push(b'"');
    let rarely = random.one_in(8);
    for character in text.chars() {
        let must = character < ' ' || matches!(character, '"' | '\\');
        if must || rarely && random.one_in(3) {
            for unit in character.encode_utf16(&mut [0; 2]) {
                to.extend(format!("\\u{unit:04x}").bytes());
            }
        } else {
            to.extend(character.encode_utf8(&mut [0; 4]).bytes());
        }
    }
    to.push(b'"');
}

// What 2.3 says about a message that could be read.

/// An error of `org.varlink.service`, and its parameter.
#[derive(Debug, PartialEq)]
struct Problem(&'static str, Option<(&'static str, String)>);

fn invalid(name: &str) -> Problem {
    Problem("InvalidParameter", Some(("parameter", name.into())))
}

#[derive(Debug)]
enum Syntax {
    Close,
    Nothing,
    /// One of these errors. The order in which the parameters are looked at is not specified.
    Problems(Vec<Problem>),
    Info,
    Describe(String),
    Ask(Wish),
}

/// A correct request to the interface of the VM.
#[derive(Debug, Clone)]
struct Wish {
    question: Question,
    instance: Option<String>,
    request_id: Option<String>,
    is_oneway: bool,
}

/// The parameters of each method, with their types, from the definition.
fn methods() -> BTreeMap<&'static str, Vec<(&'static str, &'static str)>> {
    let mut methods = BTreeMap::new();
    for part in DEFINITION.split("\nmethod ").skip(1) {
        let (name, rest) = part.split_once('(').unwrap();
        let (parameters, _) = rest.split_once(')').unwrap();
        let parameters = parameters
            .split(',')
            .filter_map(|p| p.trim().split_once(": "));
        methods.insert(name, parameters.collect());
    }
    methods
}

/// Whether the value has the type, and is in the range that the specification tells.
fn is_valid(name: &str, kind: &str, value: &Json) -> bool {
    match (kind, value) {
        ("bool", Json::Bool(_)) => true,
        ("string", Json::Text(text)) => {
            let is_possible = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.');
            name != "request_id" || (1..=64).contains(&text.len()) && text.chars().all(is_possible)
        }
        ("int", Json::Int(value)) => match name {
            "timeout_ms" => (1..=600_000).contains(value),
            "recent_bytes" => (0..=65_536).contains(value),
            _ => *value >= 0,
        },
        ("[]string", Json::List(values)) => {
            assert_eq!(name, "reasons");
            let is = |value: &Json, name: &str| *value == Json::Text(name.into());
            let count = |name| values.iter().filter(|v| is(v, name)).count();
            let (operator, disk) = (count("operator"), count("disk_error"));
            !values.is_empty() && operator <= 1 && disk <= 1 && operator + disk == values.len()
        }
        _ => false,
    }
}

/// The number of a job. 0 stands for everything else.
fn job_number(id: &str) -> u64 {
    let digits = id.strip_prefix("job-").unwrap_or_default();
    let is_number = !digits.starts_with('0') && digits.bytes().all(|b| b.is_ascii_digit());
    digits.parse().ok().filter(|_| is_number).unwrap_or(0)
}

fn understand(message: &[u8], descriptors: usize, methods: &Methods) -> Syntax {
    let Some(Json::Object(mut members)) = Reader::message(message) else {
        return Syntax::Close;
    };
    // `null` is the same as no value, but only for names that are known.
    let mut take = |name: &str| {
        let index = members.iter().position(|(n, _)| n == name)?;
        Some(members.remove(index).1).filter(|value| *value != Json::Null)
    };
    let (oneway, method, more, upgrade, parameters) = (
        take("oneway"),
        take("method"),
        take("more"),
        take("upgrade"),
        take("parameters"),
    );
    let is_oneway = match oneway {
        None => false,
        Some(Json::Bool(oneway)) => oneway,
        Some(_) => return Syntax::Close,
    };
    let problem = |problems| match is_oneway {
        true => Syntax::Nothing,
        false => Syntax::Problems(problems),
    };
    let Some((interface, name)) = (match &method {
        Some(Json::Text(method)) => method.rsplit_once('.'),
        _ => None,
    }) else {
        return problem(vec![invalid("method")]);
    };
    let Some(Json::Text(method)) = &method else {
        unreachable!()
    };
    if interface == SERVICE && descriptors > 0 {
        return Syntax::Close;
    }
    let flag = |value: &Option<Json>| match value {
        None => Some(false),
        Some(Json::Bool(value)) => Some(*value),
        Some(_) => None,
    };
    let Some(more) = flag(&more) else {
        return problem(vec![invalid("more")]);
    };
    let Some(upgrade) = flag(&upgrade) else {
        return problem(vec![invalid("upgrade")]);
    };
    if interface == VM && name == "OpenConsole" {
        if upgrade && (more || is_oneway) {
            return Syntax::Close;
        }
        if !upgrade {
            return problem(vec![Problem("ExpectedUpgrade", None)]);
        }
    } else if upgrade {
        return problem(vec![invalid("upgrade")]);
    }
    let known: &[(&str, &str)] = match (interface, name) {
        (SERVICE, "GetInfo") => &[],
        (SERVICE, "GetInterfaceDescription") => &[("interface", "string")],
        (VM, name) if methods.contains_key(name) => &methods[name],
        (SERVICE | VM, _) => {
            return problem(vec![Problem(
                "MethodNotFound",
                Some(("method", method.clone())),
            )]);
        }
        _ => {
            return problem(vec![Problem(
                "InterfaceNotFound",
                Some(("interface", interface.into())),
            )]);
        }
    };
    if interface == VM && name == "Subscribe" && !more {
        return problem(vec![Problem("ExpectedMore", None)]);
    }
    let mut parameters = match parameters {
        None => Vec::new(),
        Some(Json::Object(parameters)) => parameters,
        Some(_) => return problem(vec![invalid("parameters")]),
    };
    let mut problems = Vec::new();
    let mut values = BTreeMap::new();
    for &(name, kind) in known {
        let index = parameters.iter().position(|(n, _)| n == name);
        let value = index.map(|index| parameters.remove(index).1);
        match value.filter(|value| *value != Json::Null) {
            None if kind.starts_with('?') => {}
            Some(value) if is_valid(name, kind.trim_start_matches('?'), &value) => {
                values.insert(name, value);
            }
            _ => problems.push(invalid(name)),
        }
    }
    problems.extend(parameters.iter().map(|(name, _)| invalid(name)));
    let text = |name: &str| match values.get(name) {
        Some(Json::Text(text)) => Some(text.clone()),
        _ => None,
    };
    let described = text("interface");
    if let Some(name) = described
        .as_ref()
        .filter(|name| ![SERVICE, VM].contains(&&***name))
    {
        problems.push(Problem(
            "InterfaceNotFound",
            Some(("interface", name.clone())),
        ));
    }
    if problems.is_empty() {
        problems.extend(members.iter().map(|(name, _)| invalid(name)));
    }
    if !problems.is_empty() {
        return problem(problems);
    }
    if interface == SERVICE {
        return match described {
            _ if is_oneway => Syntax::Nothing,
            Some(name) => Syntax::Describe(name),
            None => Syntax::Info,
        };
    }
    let number = |name: &str| match values.get(name) {
        Some(Json::Int(value)) => Some(*value as u64),
        _ => None,
    };
    let timeout = |default| Duration::from_millis(number("timeout_ms").unwrap_or(default));
    let question = match name {
        "GetCapabilities" => Question::Capabilities,
        "GetStatus" => Question::Status,
        "Subscribe" => Question::Subscribe {
            after: number("after"),
        },
        "Pause" => Question::Pause {
            timeout: timeout(30_000),
        },
        "Resume" => Question::Resume {
            reasons: match values.get("reasons") {
                Some(Json::List(names)) => PauseReasons {
                    operator: names.contains(&Json::Text("operator".into())),
                    disk_error: names.contains(&Json::Text("disk_error".into())),
                },
                _ => PauseReasons {
                    operator: true,
                    disk_error: false,
                },
            },
            timeout: timeout(30_000),
        },
        "PressPowerButton" => Question::PressPowerButton,
        "Reset" => Question::Reset,
        "Terminate" => Question::Terminate {
            unchanged_since: text("unchanged_since").map(|id| job_number(&id)),
        },
        "OpenConsole" => Question::OpenConsole {
            recent_bytes: number("recent_bytes").unwrap_or(0),
            take_over: values.get("take_over") == Some(&Json::Bool(true)),
        },
        "Save" => Question::Save {
            state: number("state_descriptor").unwrap(),
            ram: number("ram_descriptor").unwrap(),
            timeout: timeout(60_000),
        },
        "GetJob" => Question::GetJob {
            number: job_number(&text("id").unwrap()),
        },
        "ListJobs" => Question::ListJobs,
        "CancelJob" => Question::CancelJob {
            number: job_number(&text("id").unwrap()),
        },
        name => panic!("the model does not know the method {name}"),
    };
    let only_reads = matches!(
        question,
        Question::Capabilities
            | Question::Status
            | Question::Subscribe { .. }
            | Question::GetJob { .. }
            | Question::ListJobs
    );
    if is_oneway && only_reads {
        return Syntax::Nothing;
    }
    Syntax::Ask(Wish {
        question,
        instance: text("instance"),
        request_id: text("request_id"),
        is_oneway,
    })
}

type Methods = BTreeMap<&'static str, Vec<(&'static str, &'static str)>>;

// The VM of the test.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Creating,
    Prepared,
    Running,
    Paused,
    Failed,
    Ended,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Work {
    Pause,
    Resume,
    Save,
}

impl Work {
    fn name(self) -> &'static str {
        match self {
            Self::Pause => "pause",
            Self::Resume => "resume",
            Self::Save => "save",
        }
    }
}

#[derive(Debug, Clone)]
struct Vm {
    state: State,
    operator: bool,
    disk: bool,
    is_ending: bool,
    is_shutting_down: bool,
    is_resetting: bool,
    has_error: bool,
    /// The VM knows that this has begun.
    work: Option<Work>,
    boot: u64,
    /// The moment of the last save, if the VM has not continued.
    kept: Option<SavedMoment>,
    stops: u64,
    /// More reasons why it cannot be saved.
    others: Vec<Code>,
    /// Whether the VM itself tells that it is busy.
    tells_busy: bool,
    button_works: bool,
    job: Option<u64>,
}

impl Vm {
    fn running() -> Self {
        Self {
            state: State::Running,
            operator: false,
            disk: false,
            is_ending: false,
            is_shutting_down: false,
            is_resetting: false,
            has_error: false,
            work: None,
            boot: 0,
            kept: None,
            stops: 0,
            others: Vec::new(),
            tells_busy: true,
            button_works: true,
            job: None,
        }
    }

    fn is_last(&self) -> bool {
        self.state == State::Ended || self.is_ending || self.is_shutting_down
    }

    fn state_name(&self) -> &'static str {
        match self.state {
            State::Creating => "creating",
            State::Prepared => "prepared",
            State::Running => "running",
            State::Paused => "paused",
            State::Failed => "failed",
            State::Ended => "ended",
        }
    }

    fn activity_name(&self) -> Option<&'static str> {
        match self.work {
            _ if self.state == State::Ended => None,
            _ if self.is_ending => Some("ending"),
            _ if self.is_shutting_down => Some("shutting_down"),
            _ if self.is_resetting => Some("resetting"),
            Some(Work::Pause) => Some("pausing"),
            Some(Work::Resume) => Some("resuming"),
            Some(Work::Save) => Some("saving"),
            None => None,
        }
    }

    fn reasons(&self) -> PauseReasons {
        let is_paused = self.state == State::Paused;
        PauseReasons {
            operator: is_paused && self.operator,
            disk_error: is_paused && self.disk,
        }
    }

    fn reason_names(&self) -> Vec<&'static str> {
        let PauseReasons {
            operator,
            disk_error,
        } = self.reasons();
        let names = [(operator, "operator"), (disk_error, "disk_error")];
        names
            .iter()
            .filter(|(is, _)| *is)
            .map(|(_, name)| *name)
            .collect()
    }

    fn continues(&mut self) {
        self.kept = None;
        self.state = State::Running;
        (self.operator, self.disk) = (false, false);
    }

    /// After a change of the reasons.
    fn update(&mut self) {
        if matches!(self.state, State::Running | State::Paused) {
            match self.operator || self.disk {
                true => self.state = State::Paused,
                false => self.continues(),
            }
        }
    }

    fn codes(&self) -> Vec<Code> {
        let mut codes = self.others.clone();
        match self.state {
            State::Prepared => codes.push(Code::VmNotResumed),
            State::Failed => codes.push(Code::VmFailed),
            State::Paused if self.disk => codes.push(Code::FailedIoHeld),
            _ => {}
        }
        codes
    }

    fn status(&self, sequence: u64, names: &DeviceNames) -> Status {
        let activity = match self.work {
            _ if self.is_ending => Some(Activity::Ending),
            _ if self.is_resetting => Some(Activity::Resetting),
            Some(Work::Pause) => Some(Activity::Pausing),
            Some(Work::Resume) => Some(Activity::Resuming),
            Some(Work::Save) => Some(Activity::Saving),
            None => None,
        };
        let mut codes = self.codes();
        if self.tells_busy && self.work.is_some() {
            codes.push(Code::Busy);
        }
        let blocker = |code| Blocker::new(code, None, Some(Instant::now()));
        let vm = MachineStatus {
            state: match self.state {
                State::Creating => VmState::NotStarted,
                State::Prepared => VmState::Prepared,
                State::Running => VmState::Running,
                State::Paused => VmState::Paused,
                State::Failed => VmState::Failed,
                State::Ended => VmState::Ended,
            },
            pause_reasons: self.reasons(),
            has_started: self.state != State::Creating,
            activity,
            boot: self.boot,
            error: self.has_error.then(|| "why".into()),
            ..running()
        };
        Status {
            sequence,
            is_shutting_down: self.is_shutting_down,
            blockers: codes.into_iter().map(blocker).collect(),
            names: names.all(),
            job: self.job,
            ..status(VmOfStatus::Created(vm))
        }
    }
}

/// What the thread for the operations tells the test.
enum Told {
    /// The VM was asked to do it, with these values.
    Begun(Work, Duration, Option<PauseReasons>),
    Reply(Reply),
    Done,
}

enum Outcome {
    Operation(Result<(), OperationError>),
    /// Whether the client has canceled it by now, and the result.
    Save(bool, Box<Result<Saved, SaveError>>),
}

struct Machine {
    vm: Mutex<Vm>,
    events: Events,
    names: DeviceNames,
    console: Console,
    jobs: Jobs,
    requires_instance: bool,
    told: Sender<Told>,
    outcomes: Mutex<Receiver<Outcome>>,
}

impl Machine {
    fn vm(&self) -> MutexGuard<'_, Vm> {
        self.vm.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn wait(&self, work: Work, timeout: Duration, reasons: Option<PauseReasons>) -> Outcome {
        self.vm().work = Some(work);
        self.told.send(Told::Begun(work, timeout, reasons)).unwrap();
        let outcomes = self.outcomes.lock().unwrap();
        outcomes.recv().unwrap()
    }

    fn operate(
        &self,
        work: Work,
        timeout: Duration,
        reasons: Option<PauseReasons>,
    ) -> Result<(), OperationError> {
        match self.wait(work, timeout, reasons) {
            Outcome::Operation(result) => result,
            Outcome::Save(..) => unreachable!(),
        }
    }
}

impl Operator for Machine {
    fn instance(&self) -> &str {
        INSTANCE
    }
    fn requires_instance(&self) -> bool {
        self.requires_instance
    }
    fn status(&self) -> Status {
        let sequence = self.events.last();
        self.vm().status(sequence, &self.names)
    }
    fn events(&self) -> &Events {
        &self.events
    }
    fn names(&self) -> DeviceNames {
        self.names.clone()
    }
    fn console(&self) -> &Console {
        &self.console
    }
    fn pause(&self, timeout: Duration) -> Result<(), OperationError> {
        self.operate(Work::Pause, timeout, None)
    }
    fn resume(&self, reasons: PauseReasons, timeout: Duration) -> Result<(), OperationError> {
        self.operate(Work::Resume, timeout, Some(reasons))
    }
    fn jobs(&self) -> &Jobs {
        &self.jobs
    }
    fn save(
        &self,
        _: &SaveFiles<'_>,
        timeout: Duration,
        canceled: &dyn Fn() -> bool,
        _: &Progress,
    ) -> Result<Saved, SaveError> {
        match self.wait(Work::Save, timeout, None) {
            Outcome::Save(is_canceled, result) => {
                assert_eq!(canceled(), is_canceled);
                *result
            }
            Outcome::Operation(_) => unreachable!(),
        }
    }
    fn press_power_button(&self) -> Result<(), PowerButtonError> {
        match self.vm().button_works {
            true => Ok(()),
            false => Err(PowerButtonError::NotEnabled),
        }
    }
    fn reset(&self) -> Result<u64, OperationError> {
        let mut vm = self.vm();
        if !vm.is_resetting {
            vm.boot += 1;
        }
        vm.kept = None;
        vm.disk = false;
        vm.has_error = false;
        match vm.operator {
            true => vm.state = State::Paused,
            false => vm.continues(),
        }
        Ok(vm.boot)
    }
    fn is_unchanged_since(&self, moment: SavedMoment) -> bool {
        self.vm().kept == Some(moment)
    }
    fn terminate(&self, unchanged_since: Option<SavedMoment>) -> Result<(), ChangedSinceSave> {
        let mut vm = self.vm();
        if unchanged_since.is_some() && unchanged_since != vm.kept {
            return Err(ChangedSinceSave);
        }
        vm.is_ending = true;
        Ok(())
    }
}

// What the model knows besides the VM.

struct Record {
    id: String,
    question: Question,
    result: Kept,
}

enum Kept {
    /// It is not finished.
    Nothing,
    /// The reply, if the client has got it.
    Reply(Option<Vec<u8>>),
    Job(u64),
}

struct Job {
    number: u64,
    request_id: String,
    /// `running`, or the end.
    state: &'static str,
    error: Option<&'static str>,
    moment: Option<SavedMoment>,
    boot: u64,
    is_canceled: bool,
}

/// What a reply must be.
#[derive(Debug, Clone)]
struct Want {
    /// Without the interface of the VM.
    error: Option<&'static str>,
    /// Members of the parameters, and their values. `None`: it is not there.
    facts: Vec<(String, Option<Json>)>,
}

impl Want {
    fn new(error: impl Into<Option<&'static str>>) -> Self {
        Self {
            error: error.into(),
            facts: Vec::new(),
        }
    }

    fn with(mut self, name: &str, value: Option<Json>) -> Self {
        self.facts.push((name.into(), value));
        self
    }

    fn text(self, name: &str, value: &str) -> Self {
        self.with(name, Some(Json::Text(value.into())))
    }
}

/// What the model expects of `api-control`.
enum Expect {
    /// One of these, without any effect.
    Refusal(Vec<Want>),
    /// The VM does it at once.
    Act(Want),
    Same(Option<Vec<u8>>),
    /// The state of this job.
    Job(u64),
    Jobs,
    Subscribe(u64),
    Console,
    Operate(Work),
}

fn json_of(value: &Value) -> Json {
    match value {
        Value::Null => Json::Null,
        Value::Boolean(value) => Json::Bool(*value),
        Value::Integer(value) => Json::Int(*value),
        Value::String(text) => Json::Text(text.clone()),
        Value::Array(values) => Json::List(values.iter().map(json_of).collect()),
        Value::Object(object) => {
            let members = object.members().iter();
            Json::Object(members.map(|(n, v)| (n.clone(), json_of(v))).collect())
        }
    }
}

// The connections and the order of everything.

enum Use {
    Free,
    /// The other thread has the request.
    Operation,
    Events,
    Console,
}

struct Client {
    pair: Pair,
    used: Use,
    /// What was sent but not handled. Each has its number of descriptors.
    queue: VecDeque<(Vec<u8>, usize)>,
    /// What has arrived, without the replies that were checked.
    received: Vec<u8>,
    /// What has to wait because the socket is full.
    unsent: Vec<u8>,
    /// The server would not use it any more.
    is_closed: bool,
}

/// An operation that the other thread does.
struct Pending {
    client: usize,
    wish: Wish,
    work: Work,
    /// The state when it was accepted.
    before: State,
    job: Option<u64>,
}

struct Session<'a> {
    case: &'a Case,
    paths: &'a Paths,
    methods: Methods,
    machine: Arc<Machine>,
    answering: Answering,
    clients: Vec<Client>,
    pending: Option<Pending>,
    requests: Option<Sender<(Asked, Vec<Descriptor>, Summary)>>,
    told: Receiver<Told>,
    outcomes: Sender<Outcome>,
    worker: Option<thread::JoinHandle<()>>,
    records: Vec<Record>,
    jobs: Vec<Job>,
    console: Option<usize>,
    /// The descriptors that came with the request, in their order.
    files: Vec<FileKind>,
    /// The numbers of all files that were sent and that nothing else uses.
    sent: Vec<u64>,
    fresh: u64,
    /// The last request with a `request_id`, to repeat it.
    last: Option<Json>,
    /// So that there are too many requests to remember.
    repeats_reset: bool,
}

/// The reasons of `DescriptorRejected` that the file has.
#[derive(Debug, Clone, Copy, PartialEq)]
struct FileKind {
    reasons: &'static [&'static str],
    /// The same for descriptors of the same file.
    identity: usize,
}

const PATHS: [(&str, u64); 26] = [
    ("two requests with descriptors", 50),
    ("the end of a saved VM during another save", 10),
    ("close: not a message", 300),
    ("an error of the service", 2000),
    ("no reply to an error", 50),
    ("a request for the VM", 4000),
    ("refused", 1000),
    ("refused: NotAllowed", 300),
    ("refused: Busy", 50),
    ("refused: Ending", 50),
    ("refused: OperationBlocked", 50),
    ("refused: GuestNotReady", 5),
    ("refused: DescriptorRejected", 50),
    ("refused: OtherInstance", 50),
    ("refused: RequestInProgress", 10),
    ("refused: RequestIdReused", 50),
    ("refused: TooManyRequests", 10),
    ("refused: JobNotFound", 50),
    ("refused: ChangedSinceSave", 10),
    ("refused: ConsoleInUse", 10),
    ("the same reply again", 20),
    ("a job", 50),
    ("an operation ends", 200),
    ("a save succeeds", 30),
    ("events", 30),
    ("the console", 30),
];

/// The first identity of a file that is not only for one request.
const EXECUTABLE: usize = 100;

fn file(kind: u64, number: usize) -> (File, FileKind) {
    let memory = |flags| {
        // SAFETY: the name is a valid string, and the result is a new descriptor.
        unsafe {
            let fd = libc::memfd_create(c"input".as_ptr(), flags);
            assert!(fd >= 0, "{}", io::Error::last_os_error());
            File::from_raw_fd(fd)
        }
    };
    let (file, reasons): (File, &[&str]) = match kind {
        0 => {
            let file = memory(libc::MFD_CLOEXEC);
            file.set_len(1).unwrap();
            (file, &["not_empty"])
        }
        1 => {
            let file = memory(libc::MFD_CLOEXEC);
            // SAFETY: the call has no memory operand.
            let set = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFL, libc::O_APPEND) };
            assert_eq!(set, 0);
            (file, &["append"])
        }
        2 => (
            File::open("/proc/self/exe").unwrap(),
            &["wrong_access", "not_empty"],
        ),
        3 => (
            File::options().write(true).open("/dev/null").unwrap(),
            &["not_a_regular_file"],
        ),
        4 => {
            let (reader, writer) = io::pipe().unwrap();
            drop(reader);
            // SAFETY: nothing else has this descriptor any more.
            let file = unsafe { File::from_raw_fd(OwnedFd::from(writer).into_raw_fd()) };
            (file, &["not_a_regular_file"])
        }
        5 => {
            let path = File::options()
                .read(true)
                .custom_flags(libc::O_PATH)
                .open("/proc/self/exe");
            (path.unwrap(), &["wrong_access", "not_empty"])
        }
        _ => (memory(libc::MFD_CLOEXEC), &[]),
    };
    let identity = match kind {
        // Everybody has these.
        2 | 5 => EXECUTABLE,
        3 => EXECUTABLE + 1,
        _ => number,
    };
    (file, FileKind { reasons, identity })
}

impl<'a> Session<'a> {
    fn new(case: &'a Case, paths: &'a Paths, random: &mut Random) -> Self {
        let (told_by, told) = mpsc::channel();
        let (outcomes, outcomes_of) = mpsc::channel();
        let events = Events::default();
        let names = DeviceNames::default();
        names.add(1.into(), "disks/disk0");
        let machine = Arc::new(Machine {
            vm: Mutex::new(Vm {
                state: random.pick(&[State::Creating, State::Prepared, State::Running]),
                ..Vm::running()
            }),
            events: events.clone(),
            names,
            console: Console::new(SerialInput::new()),
            jobs: Jobs::new(events),
            requires_instance: random.one_in(4),
            told: told_by.clone(),
            outcomes: Mutex::new(outcomes_of),
        });
        let answering = Answering::new(machine.clone());
        let (requests, given) = mpsc::channel::<(Asked, Vec<Descriptor>, Summary)>();
        let operating = answering.clone();
        let worker = thread::Builder::new().name("operation".into());
        let worker = worker
            .spawn(move || {
                for (asked, descriptors, before) in given {
                    operating.operate(&asked, descriptors, &before, &mut |reply| {
                        told_by.send(Told::Reply(reply)).unwrap();
                    });
                    told_by.send(Told::Done).unwrap();
                }
            })
            .unwrap();
        let mut session = Self {
            case,
            paths,
            methods: methods(),
            machine,
            answering,
            clients: Vec::new(),
            pending: None,
            requests: Some(requests),
            told,
            outcomes,
            worker: Some(worker),
            records: Vec::new(),
            jobs: Vec::new(),
            console: None,
            files: Vec::new(),
            sent: Vec::new(),
            fresh: 0,
            last: None,
            repeats_reset: random.one_in(6),
        };
        for _ in 0..3 {
            let client = session.client();
            session.clients.push(client);
        }
        session
    }

    fn vm(&self) -> MutexGuard<'_, Vm> {
        self.machine.vm()
    }

    fn client(&self) -> Client {
        let mut pair = Pair::new();
        pair.shared.events = self.machine.events.clone();
        Client {
            pair,
            used: Use::Free,
            queue: VecDeque::new(),
            received: Vec::new(),
            unsent: Vec::new(),
            is_closed: false,
        }
    }

    /// Replaces a connection that is closed.
    fn reopen(&mut self, index: usize) {
        if self.console == Some(index) {
            self.console = None;
        }
        self.clients[index].pair.close();
        self.close_files(index);
        self.clients[index] = self.client();
    }

    /// Does what the thread for that would do: closes the files of the requests.
    fn close_files(&mut self, index: usize) {
        let pair = &self.clients[index].pair;
        pair.shared
            .closer
            .make_room(pair.closing.try_iter().count());
    }

    // The requests.

    fn request(&mut self, random: &mut Random) -> Json {
        let names: Vec<_> = self.methods.keys().copied().collect();
        let of_service = random.one_in(12);
        let method = match of_service {
            true => random.pick(&["GetInfo", "GetInterfaceDescription"]),
            false if self.repeats_reset && !random.one_in(8) => "Reset",
            // Those with effects are the more interesting ones.
            false if random.one_in(2) => random.pick(&["Save", "Pause", "Resume", "Reset"]),
            false => random.pick(&names),
        };
        if let Some(request) = self.end_of_last_save(random) {
            return request;
        }
        let mut parameters = Vec::new();
        if method == "GetInterfaceDescription" {
            let interface = random.pick(&[SERVICE, VM, VM, "org.example", ""]);
            parameters.push(("interface".into(), Json::Text(interface.into())));
        }
        let known = self.methods.get(method).cloned().unwrap_or_default();
        for (name, kind) in known {
            let is_wanted = match name {
                "instance" if self.machine.requires_instance => !random.one_in(8),
                "take_over" | "reasons" => random.one_in(2),
                "request_id" if self.repeats_reset => true,
                _ => random.one_in(3),
            };
            if kind.starts_with('?') && !is_wanted {
                if random.one_in(6) {
                    parameters.push((name.into(), Json::Null));
                }
                continue;
            }
            parameters.push((name.into(), self.parameter(name, random)));
        }
        let interface = if of_service { SERVICE } else { VM };
        let mut members = vec![("method".into(), Json::Text(format!("{interface}.{method}")))];
        if !parameters.is_empty() || random.one_in(3) {
            members.push(("parameters".into(), Json::Object(parameters)));
        }
        for (name, is_usual) in [
            ("more", method == "Subscribe"),
            ("upgrade", method == "OpenConsole"),
            ("oneway", false),
        ] {
            if is_usual && !random.one_in(20) || random.one_in(20) {
                members.push((name.into(), Json::Bool(is_usual || !random.one_in(3))));
            }
        }
        for i in (1..members.len()).rev() {
            members.swap(i, random.within(0..i as u64 + 1) as usize);
        }
        Json::Object(members)
    }

    /// The VM has been saved and does nothing. While somebody saves it again, a client of the first save
    /// wants to end it.
    fn end_of_last_save(&self, random: &mut Random) -> Option<Json> {
        let pending = self.pending.as_ref()?;
        let kept = self.vm().kept?;
        let job = self.jobs.iter().find(|job| job.moment == Some(kept))?;
        if pending.work != Work::Save || random.one_in(2) {
            return None;
        }
        self.paths
            .count("the end of a saved VM during another save");
        let parameters = [
            ("instance", INSTANCE.to_string()),
            ("unchanged_since", format!("job-{}", job.number)),
        ];
        let parameters = parameters.map(|(name, value)| (name.into(), Json::Text(value)));
        Some(Json::Object(vec![
            ("method".into(), Json::Text(format!("{VM}.Terminate"))),
            ("parameters".into(), Json::Object(parameters.into())),
        ]))
    }

    /// Nobody can say to which of two requests the descriptors belong that arrive with both. The server
    /// has not read the first one yet.
    fn send_two_with_files(&mut self, index: usize, random: &mut Random) {
        let files = [file(9, 0), file(9, 1)];
        self.files.clear();
        let own = files.iter().filter(|(_, kind)| kind.identity < EXECUTABLE);
        self.sent
            .extend(own.map(|(file, _)| file.metadata().unwrap().ino()));
        let numbers = files.each_ref().map(|(file, _)| file.as_raw_fd());
        self.case
            .note(|| format!("client {index}: two requests with descriptors"));
        self.paths.count("two requests with descriptors");
        for numbers in [&[][..], &numbers] {
            let mut text = Vec::new();
            let request = self.request(random);
            write(&request, random, &mut text);
            text.push(0);
            let client = &self.clients[index].pair.client;
            let sent = send_descriptors(client, &text, numbers).unwrap();
            assert_eq!(sent, text.len());
        }
        drop(files);
        assert_eq!(self.work(index), Err(Closed), "nobody knows whose they are");
        assert!(self.clients[index].received.is_empty());
        self.reopen(index);
    }

    fn parameter(&mut self, name: &str, random: &mut Random) -> Json {
        match name {
            "instance" => Json::Text(
                match random.one_in(12) {
                    true => random.pick(&["00fe", "", "00FF", "00ff "]),
                    false => INSTANCE,
                }
                .into(),
            ),
            "request_id" => {
                // A new one, or one that can be known.
                let number = match !self.repeats_reset && random.one_in(3) {
                    true => self.fresh - random.within(0..self.fresh.min(4) + 1),
                    false => {
                        self.fresh += 1;
                        self.fresh
                    }
                };
                Json::Text(match number % 7 {
                    0 => format!("{number:_>64}"),
                    1 => format!("{number}"),
                    _ => format!("r.{number}-A"),
                })
            }
            "timeout_ms" => Json::Int(random.pick(&[1, 2, 1000, 30_000, 599_999, 600_000])),
            "after" => {
                let last = self.machine.events.last();
                Json::Int(random.within(0..last + 2) as i64)
            }
            "recent_bytes" => Json::Int(random.pick(&[0, 1, 4096, 65_535, 65_536])),
            "take_over" => Json::Bool(random.one_in(2)),
            "reasons" => {
                let names: &[&str] = random.pick(&[
                    &["operator"][..],
                    &["disk_error"],
                    &["operator", "disk_error"],
                    &["disk_error", "operator"],
                ]);
                Json::List(
                    names
                        .iter()
                        .map(|name| Json::Text((*name).into()))
                        .collect(),
                )
            }
            "state_descriptor" => Json::Int(random.pick(&[0, 0, 0, 0, 0, 0, 0, 0, 1, 2])),
            "ram_descriptor" => Json::Int(random.pick(&[1, 1, 1, 1, 1, 1, 1, 1, 0, 3])),
            "id" | "unchanged_since" => {
                let last = self.jobs.last().map_or(0, |job| job.number);
                let known = 1 + random.within(last.saturating_sub(3)..last + 1);
                Json::Text(match random.one_in(5) {
                    false => format!("job-{}", known.min(last.max(1))),
                    true => random
                        .pick(&[
                            "job-0",
                            "job-01",
                            "job-+1",
                            "job-",
                            "job-1 ",
                            "1",
                            "",
                            "job-999",
                            "job-18446744073709551615",
                            "job-18446744073709551617",
                        ])
                        .into(),
                })
            }
            name => panic!("the test does not know the parameter {name}"),
        }
    }

    /// Changes one place.
    fn damage(value: &mut Json, random: &mut Random) {
        let replace = |random: &mut Random| match random.within(0..15) {
            0 => Json::Null,
            1 => Json::Bool(random.one_in(2)),
            2 => Json::Int(random.pick(&[
                -1,
                0,
                1,
                2,
                3,
                4,
                65_536,
                65_537,
                600_000,
                600_001,
                i64::from(u32::MAX),
                1 << 32,
                LARGEST - 1,
                LARGEST,
                -LARGEST,
                // These two cannot be read.
                LARGEST + 1,
                i64::MIN,
            ])),
            3 => Json::Text(String::new()),
            4 => Json::Text("x".repeat(random.pick(&[63, 64, 65, 1023, 1024, 1025]))),
            5 => Json::Text("\u{1f600}".repeat(random.pick(&[16, 17, 256, 257]))),
            6 => Json::Text(
                random
                    .pick(&[
                        "\0",
                        "a\0b",
                        "\u{7f}",
                        "é",
                        "a b",
                        "\n\u{1b}[2J",
                        "\u{feff}",
                    ])
                    .into(),
            ),
            7 => Json::List(Vec::new()),
            8 => Json::Object(Vec::new()),
            9 => Json::List(vec![
                Json::Null;
                random.pick(&[1, 2, 900, 1020, 1022, 1023, 1024])
            ]),
            10 => {
                // The deepest place is at about 8.
                let mut value = Json::Int(1);
                for _ in 0..random.within(4..10) {
                    value = match random.one_in(2) {
                        true => Json::List(vec![value]),
                        false => Json::Object(vec![("a".into(), value)]),
                    };
                }
                value
            }
            11 => Json::List(vec![
                Json::Text("operator".into());
                random.within(1..4) as usize
            ]),
            12 => Json::List(vec![Json::Text("operator".into()), Json::Int(1)]),
            13 => {
                let count = random.pick(&[2, 1019, 1020, 1021, 1022, 1023]);
                Json::Object((0..count).map(|i| (i.to_string(), Json::Null)).collect())
            }
            _ => Json::Object(vec![("a".into(), Json::Null)]),
        };
        let Json::Object(members) = value else {
            *value = replace(random);
            return;
        };
        if members.is_empty() || random.one_in(5) {
            let name = random.pick(&["a", "", "Method", "oneway", "instance", "request_id", "é\n"]);
            let place = random.within(0..members.len() as u64 + 1) as usize;
            let new = replace(random);
            members.insert(place, (name.into(), new));
            return;
        }
        let index = random.within(0..members.len() as u64) as usize;
        match random.within(0..9) {
            0 => drop(members.remove(index)),
            1 => {
                let twice = members[index].clone();
                members.push(twice);
            }
            2 => {
                let name = &mut members[index].0;
                match random.within(0..4) {
                    0 => name.push('s'),
                    1 => *name = name.to_uppercase(),
                    2 => drop(name.pop()),
                    _ => *name = name.repeat(1 + 1100 / (name.len() + 1)),
                }
            }
            3 | 4 => members[index].1 = replace(random),
            5 => {
                if let Json::Text(text) = &mut members[index].1 {
                    match random.within(0..5) {
                        0 => text.push('s'),
                        1 => drop(text.pop()),
                        2 => *text = text.replacen('.', "", 1),
                        3 => *text = text.replace("vm0", "vm1"),
                        _ => {
                            *text = text
                                .rsplit_once('.')
                                .map_or_else(String::new, |(a, _)| a.into())
                        }
                    }
                }
            }
            _ => Self::damage(&mut members[index].1, random),
        }
    }

    /// Changes the text, so that it can become anything.
    fn damage_text(text: &mut Vec<u8>, random: &mut Random) {
        let place = random.within(0..text.len() as u64 + 1) as usize;
        let parts: [&[u8]; 23] = [
            b"\\u+123",
            b"\\u12g4",
            b"\\/",
            b"\\x",
            b"\\ud83d\\ude00",
            b"{",
            b"}",
            b"[",
            b"]",
            b"\"",
            b"\\",
            b",",
            b":",
            b"\\u0000",
            b"\\ud800",
            b"\\udc00\\ud800",
            b"\xff",
            b"\xc0\x80",
            b"\xed\xa0\x80",
            b".0",
            b"e1",
            b"0",
            b"\x01",
        ];
        match random.within(0..9) {
            0 => text.truncate(place),
            1 if place < text.len() => text[place] ^= 1 << random.within(0..8),
            2 if place < text.len() => drop(text.remove(place)),
            3 => drop(text.splice(0..0, *b"\xef\xbb\xbf")),
            4 => text.extend(random.pick(&[&b"{}"[..], b"x", b",", b"\n\n", b"}"])),
            5 => {
                // The longest one has 65,536 bytes with the NUL byte.
                let length = random.pick(&[65_534, 65_535, 65_536, 65_537]);
                let at = if random.one_in(2) { 0 } else { text.len() };
                let space = vec![b' '; length - text.len().min(length)];
                text.splice(at..at, space);
            }
            6 if place < text.len() => text[place] = 0,
            _ => drop(text.splice(place..place, random.pick(&parts).iter().copied())),
        }
    }

    /// Sends some requests on a connection that is free, and checks what comes back.
    fn send(&mut self, random: &mut Random) {
        let free = |client: &&usize| matches!(self.clients[**client].used, Use::Free);
        let free: Vec<_> = [0, 1, 2].iter().filter(free).copied().collect();
        if free.is_empty() {
            return;
        }
        let index = random.pick(&free);
        if random.one_in(60) {
            return self.send_two_with_files(index, random);
        }
        let mut bytes = Vec::new();
        let count = random.pick(&[1, 1, 1, 2, 5]);
        let mut wants_files = false;
        for _ in 0..count {
            let is_repeated = random.one_in(8) && self.last.is_some();
            let mut request = match is_repeated {
                true => self.last.clone().unwrap(),
                false => self.request(random),
            };
            let text = format!("{request:?}");
            if text.contains("request_id") {
                self.last = Some(request.clone());
            }
            let is_save = text.contains("vm0.Save");
            if is_save && !bytes.is_empty() {
                break;
            }
            wants_files |= is_save;
            let is_damaged = !is_repeated && random.one_in(2);
            if is_damaged && !random.one_in(3) {
                for _ in 0..random.pick(&[1, 1, 2, 3]) {
                    Self::damage(&mut request, random);
                }
            }
            let mut text = Vec::new();
            write(&request, random, &mut text);
            if is_damaged && random.one_in(3) {
                Self::damage_text(&mut text, random);
            }
            self.case.note(|| {
                let end = text.len().min(300);
                format!("client {index}: {}", text[..end].escape_ascii())
            });
            bytes.extend(text);
            bytes.push(0);
            if wants_files {
                break;
            }
        }
        // Descriptors need a request of their own, and nothing may be before it.
        let has_one = bytes.iter().filter(|b| **b == 0).count() == 1;
        let mut files = Vec::new();
        self.files.clear();
        if has_one && (wants_files && !random.one_in(12) || random.one_in(15)) {
            let count = match random.one_in(12) {
                true => random.within(1..6),
                false => 2,
            };
            for number in 0..count as usize {
                if number > 0 && random.one_in(30) {
                    // The same file twice.
                    let (file, kind): &(File, FileKind) = &files[0];
                    let again = (file.try_clone().unwrap(), *kind);
                    files.push(again);
                    continue;
                }
                let kind = if random.one_in(12) {
                    random.within(0..6)
                } else {
                    9
                };
                files.push(file(kind, number));
            }
            self.files = files.iter().map(|(_, kind)| *kind).collect();
            self.case.note(|| format!("with {:?}", self.files));
        }
        let descriptors = files.len();
        let mut messages: Vec<_> = bytes.split(|b| *b == 0).map(<[u8]>::to_vec).collect();
        messages.pop();
        let too_many = descriptors > 4;
        for (i, message) in messages.into_iter().enumerate() {
            let count = if i == 0 { descriptors } else { 0 };
            self.clients[index].queue.push_back((message, count));
        }
        let pieces = random.pick(&[1, 1, 2, 2, 20]);
        let mut numbers: Vec<_> = files.iter().map(|(file, _)| file.as_raw_fd()).collect();
        let own = files.iter().filter(|(_, kind)| kind.identity < EXECUTABLE);
        self.sent
            .extend(own.map(|(file, _)| file.metadata().unwrap().ino()));
        let mut is_closed = false;
        let mut rest = &bytes[..];
        let mut pieces = (1..=pieces).rev();
        while !rest.is_empty() {
            let end = match pieces.next() {
                None | Some(1) => rest.len(),
                Some(_) => (1 + random.within(0..rest.len() as u64) as usize).min(rest.len()),
            };
            // The socket can have room for less.
            let client = &self.clients[index].pair.client;
            let sent = send_descriptors(client, &rest[..end], &numbers);
            match sent {
                Ok(sent) => rest = &rest[sent..],
                Err(error) => {
                    // The server does not read while it waits for an operation.
                    assert_eq!(error.kind(), ErrorKind::WouldBlock);
                    self.clients[index].unsent = rest.to_vec();
                    break;
                }
            }
            numbers.clear();
            if !is_closed {
                is_closed = self.work(index).is_err();
            }
        }
        drop(files);
        if too_many {
            // Nothing of it is read.
            assert!(
                is_closed,
                "the connection must not go on with 5 descriptors"
            );
            assert!(self.clients[index].received.is_empty());
            self.reopen(index);
            return;
        }
        self.follow(index, random);
    }

    /// Everything that a connection can do now.
    fn work(&mut self, index: usize) -> Result<Next, Closed> {
        loop {
            self.close_files(index);
            let client = &mut self.clients[index];
            if client.is_closed {
                return Err(Closed);
            }
            let sent = (&client.pair.client).write(&client.unsent);
            let sent = sent.unwrap_or_default();
            client.unsent.drain(..sent);
            let next = client.pair.work_later();
            client.received.extend(client.pair.received());
            client.is_closed = next.is_err();
            self.close_files(index);
            match next {
                Ok(Next::Writable(_)) => {}
                Ok(_) if sent > 0 => {}
                next => return next,
            }
        }
    }

    /// Takes the next reply that has arrived.
    fn take_reply(&mut self, index: usize) -> Vec<u8> {
        let received = &mut self.clients[index].received;
        let end = received.iter().position(|b| *b == 0);
        let end = end.unwrap_or_else(|| panic!("a reply is missing, there is only {received:?}"));
        received.drain(..=end).collect()
    }

    /// Checks everything that follows from the requests in the queue, until one has to wait.
    fn follow(&mut self, index: usize, random: &mut Random) {
        while matches!(self.clients[index].used, Use::Free) {
            let next = self.work(index);
            let Some((message, descriptors)) = self.clients[index].queue.pop_front() else {
                assert!(matches!(next, Ok(Next::Readable(_))), "{next:?}");
                let received = &self.clients[index].received;
                assert!(received.is_empty(), "nobody has asked for {received:?}");
                return;
            };
            let syntax = match message.len() {
                0..65_536 => understand(&message, descriptors, &self.methods),
                _ => Syntax::Close,
            };
            match syntax {
                Syntax::Close => {
                    self.paths.count("close: not a message");
                    assert_eq!(next, Err(Closed), "this had to end the connection");
                    assert!(self.clients[index].received.is_empty());
                    self.reopen(index);
                    return;
                }
                Syntax::Nothing => self.paths.count("no reply to an error"),
                Syntax::Problems(problems) => {
                    self.paths.count("an error of the service");
                    let reply = self.take_reply(index);
                    let problem = problem_of(&reply);
                    assert!(
                        problems.contains(&problem),
                        "{problem:?} is none of {problems:?}"
                    );
                }
                Syntax::Info => {
                    let (error, parameters) = read(&self.take_reply(index));
                    assert_eq!(error, None);
                    let interfaces = at(&parameters, "interfaces").map(json_of);
                    let names = [SERVICE, VM].map(|name| Json::Text(name.into()));
                    assert_eq!(interfaces, Some(Json::List(names.into())));
                }
                Syntax::Describe(name) => {
                    let (error, parameters) = read(&self.take_reply(index));
                    assert_eq!(error, None);
                    let Some(Value::String(text)) = at(&parameters, "description") else {
                        panic!("{parameters:?}");
                    };
                    assert!(text.contains(&format!("\ninterface {name}\n")));
                    assert!(name != VM || text == DEFINITION);
                }
                Syntax::Ask(wish) => {
                    self.paths.count("a request for the VM");
                    assert!(self.clients[index].received.is_empty());
                    self.ask(index, wish, descriptors, random);
                }
            }
        }
    }

    /// What `api` does with a request for the VM.
    fn ask(&mut self, index: usize, wish: Wish, descriptors: usize, random: &mut Random) {
        let connection = &mut self.clients[index].pair.connection;
        let mut asked = connection.take_question().expect("the VM has to be asked");
        let files = connection.take_descriptors();
        let expected = Asked {
            question: wish.question,
            instance: wish.instance.clone(),
            request_id: wish.request_id.clone(),
            descriptors,
            wants_reply: !wish.is_oneway,
            has_room: true,
        };
        assert_eq!(asked, expected);
        assert_eq!(files.len(), descriptors);
        asked.has_room = !random.one_in(10);
        self.vm().button_works = !random.one_in(4);

        let expect = self.expect(&wish, descriptors, asked.has_room);
        // Only now it is a new request.
        let is_new = matches!(expect, Expect::Act(_) | Expect::Operate(_));
        let before = self.vm().state;
        let next = self.answering.answer(&asked);
        let reply = match (next, expect) {
            (NextOf::Operate(summary), Expect::Operate(work)) => {
                if let Some(id) = &wish.request_id {
                    self.records.push(Record {
                        id: id.clone(),
                        question: wish.question,
                        result: Kept::Nothing,
                    });
                }
                self.clients[index].used = Use::Operation;
                self.pending = Some(Pending {
                    client: index,
                    wish,
                    work,
                    before,
                    job: None,
                });
                let requests = self.requests.as_ref().unwrap();
                requests.send((asked, files, summary)).unwrap();
                self.begin_operation(random);
                return;
            }
            (NextOf::Operate(_), _) => panic!("this had to be refused: {wish:?}"),
            (NextOf::Reply(Reply::Subscribe(position)), Expect::Subscribe(expected)) => {
                self.paths.count("events");
                assert_eq!(position, expected);
                let client = &mut self.clients[index];
                client.pair.connection.subscribe(position);
                client.used = Use::Events;
                // It reads nothing more.
                client.queue.clear();
                self.check_events(index, position);
                return;
            }
            (NextOf::Reply(Reply::Console(reply, grant)), Expect::Console) => {
                self.paths.count("the console");
                self.check(&wish, &reply, &[Want::new(None).text("instance", INSTANCE)]);
                let client = &mut self.clients[index];
                client.pair.connection.open_console(reply.clone(), grant);
                client.used = Use::Console;
                // The rest is input for the guest.
                client.queue.clear();
                self.work(index).unwrap();
                let received = std::mem::take(&mut self.clients[index].received);
                assert!(received.starts_with(&reply));
                if let Some(other) = self.console.replace(index) {
                    let end = self.work(other);
                    assert_eq!(end, Err(Closed), "only one client has the console");
                    let text = String::from_utf8_lossy(&self.clients[other].received).into_owned();
                    assert!(
                        text.contains("another client has taken over the console"),
                        "{text:?}"
                    );
                    self.console = None;
                    self.reopen(other);
                    self.console = Some(index);
                }
                return;
            }
            (NextOf::Reply(reply), expect) => {
                drop(files);
                let reply = match reply {
                    Reply::Send(reply) => Some(reply),
                    Reply::Nothing => None,
                    Reply::Close => panic!("a defect: there is no reply"),
                    Reply::Subscribe(_) | Reply::Console(..) => panic!("unexpected for {wish:?}"),
                };
                assert_eq!(reply.is_none(), wish.is_oneway, "{wish:?}");
                self.check_reply(&wish, reply.as_deref(), expect, is_new);
                reply
            }
        };
        self.give(index, reply);
    }

    /// The client gets this.
    fn give(&mut self, index: usize, reply: Option<Vec<u8>>) {
        let pair = &mut self.clients[index].pair;
        let limits = pair.shared.limits;
        match &reply {
            Some(reply) => pair.connection.reply(reply.clone(), &limits, pair.now),
            None => pair.connection.continue_without_reply(&limits, pair.now),
        }
        // Later requests can already have another one.
        if let Some(reply) = reply {
            let mut next = Ok(Next::Now);
            while self.clients[index].received.len() < reply.len() {
                assert!(next.is_ok(), "the reply does not arrive");
                next = self.clients[index].pair.step();
                let client = &mut self.clients[index];
                client.received.extend(client.pair.received());
            }
            assert!(self.take_reply(index) == reply);
        }
    }

    fn check_reply(&mut self, wish: &Wish, reply: Option<&[u8]>, expect: Expect, is_new: bool) {
        match expect {
            Expect::Refusal(wants) => {
                self.paths.count("refused");
                let name = wants[0].error.unwrap();
                let path = PATHS
                    .iter()
                    .find(|(path, _)| path.strip_prefix("refused: ") == Some(name));
                if let Some((path, _)) = path {
                    self.paths.count(path);
                }
                if let Some(reply) = reply {
                    self.check(wish, reply, &wants);
                }
            }
            Expect::Act(mut want) => {
                if let Question::Reset = wish.question {
                    let boot = self.vm().boot as i64;
                    want = want.with("boot", Some(Json::Int(boot)));
                }
                let has_failed = want.error.is_some();
                if let Some(reply) = reply {
                    self.check(wish, reply, &[want]);
                }
                if let Some(id) = wish.request_id.as_ref().filter(|_| is_new && !has_failed) {
                    self.records.push(Record {
                        id: id.clone(),
                        question: wish.question,
                        result: Kept::Reply(reply.map(<[u8]>::to_vec)),
                    });
                }
            }
            Expect::Same(first) => {
                self.paths.count("the same reply again");
                if let (Some(first), Some(reply)) = (first, reply) {
                    assert!(first == reply, "{}", reply.escape_ascii());
                }
            }
            Expect::Job(number) => {
                self.paths.count("a job");
                if let Question::CancelJob { .. } = wish.question {
                    let job = self
                        .jobs
                        .iter_mut()
                        .find(|job| job.number == number)
                        .unwrap();
                    job.is_canceled |= job.state == "running";
                }
                if let Some(reply) = reply {
                    let want = self.job(number, "job", Want::new(None));
                    self.check(wish, reply, &[want]);
                }
            }
            Expect::Jobs => {
                let Some(reply) = reply else { return };
                let mut want = Want::new(None);
                for (i, job) in self.jobs.iter().enumerate() {
                    want = self.job(job.number, &format!("jobs.{i}"), want);
                }
                let (_, parameters) = read(reply);
                let Some(Value::Array(jobs)) = at(&parameters, "jobs") else {
                    panic!("{parameters:?}");
                };
                assert_eq!(jobs.len(), self.jobs.len());
                self.check(wish, reply, &[want]);
            }
            Expect::Subscribe(_) | Expect::Console | Expect::Operate(_) => {
                panic!(
                    "this was not done: {wish:?}, {}",
                    reply.unwrap_or_default().escape_ascii()
                )
            }
        }
    }

    /// What the reply must tell about a job.
    fn job(&self, number: u64, path: &str, want: Want) -> Want {
        let job = self.jobs.iter().find(|job| job.number == number).unwrap();
        let is_running = job.state == "running";
        let path = |name| format!("{path}.{name}");
        let text = |text: &str| Some(Json::Text(text.into()));
        let has_ended_well = job.moment.is_some();
        let is_unchanged = self.vm().kept == job.moment;
        let boot = has_ended_well.then_some(Json::Int(job.boot as i64));
        want.with(&path("id"), text(&format!("job-{number}")))
            .with(&path("kind"), text("save"))
            .with(&path("request_id"), text(&job.request_id))
            .with(&path("state"), text(job.state))
            .with(&path("cancelable"), Some(Json::Bool(is_running)))
            .with(&path("error.code"), job.error.and_then(text))
            .with(
                &path("vm_unchanged"),
                has_ended_well.then_some(Json::Bool(is_unchanged)),
            )
            .with(&path("boot"), boot)
    }

    /// The reply must be one of these, and as the definition has it.
    fn check(&self, wish: &Wish, reply: &[u8], wants: &[Want]) {
        let (error, parameters) = read(reply);
        let error = error.as_deref();
        if let Some(problem) = error.and_then(|e| e.strip_prefix(&format!("{SERVICE}."))) {
            let want = wants
                .iter()
                .find(|want| want.error == Some("InvalidParameter"));
            let want = want.unwrap_or_else(|| panic!("{problem}, but not {wants:?}"));
            assert_eq!(problem, "InvalidParameter");
            assert!(is_as(want, &parameters), "{parameters:?} is not {want:?}");
            return;
        }
        let name = error.map(|error| error.strip_prefix(&format!("{VM}.")).unwrap());
        let want = wants
            .iter()
            .find(|want| want.error == name && is_as(want, &parameters));
        assert!(
            want.is_some(),
            "{name:?} with {:?} is none of {wants:?} for {wish:?}",
            json_of(&parameters)
        );
        match name {
            // Those of 2.3 are only about connections.
            Some("ConsoleInUse" | "TooManyConnections") => {
                check(fields("error", name.unwrap()), Some(&parameters));
                assert_eq!(
                    at(&parameters, "retry"),
                    Some(&Value::String("after_change".into()))
                );
            }
            Some(_) => assert!(error_of(wish.question, reply).is_some()),
            None => {
                let method = match wish.question {
                    Question::Capabilities => "GetCapabilities",
                    Question::Status => "GetStatus",
                    Question::OpenConsole { .. } => "OpenConsole",
                    Question::Pause { .. } => "Pause",
                    Question::Resume { .. } => "Resume",
                    Question::PressPowerButton => "PressPowerButton",
                    Question::Reset => "Reset",
                    Question::Save { .. } => "Save",
                    Question::GetJob { .. } => "GetJob",
                    Question::CancelJob { .. } => "CancelJob",
                    Question::ListJobs => "ListJobs",
                    Question::Terminate { .. } => "Terminate",
                    Question::Subscribe { .. } | Question::ChangeDevice { .. } => unreachable!(),
                };
                check(fields("method", method), Some(&parameters));
            }
        }
        // All of them have the state after the request.
        for path in ["summary", "status.summary"] {
            let Some(summary) = at(&parameters, path) else {
                continue;
            };
            let vm = self.vm();
            let text = |text: &str| Json::Text(text.into());
            for (name, expected) in [
                ("state", Some(text(vm.state_name()))),
                ("activity", vm.activity_name().map(text)),
                ("boot", Some(Json::Int(vm.boot as i64))),
                (
                    "pause_reasons",
                    Some(Json::List(
                        vm.reason_names().into_iter().map(text).collect(),
                    )),
                ),
            ] {
                assert_eq!(at(summary, name).map(json_of), expected, "{name}");
            }
        }
    }

    // The rules.

    /// What has to follow from a request. The order is that of 6.4.
    fn expect(&self, wish: &Wish, descriptors: usize, has_room: bool) -> Expect {
        let question = wish.question;
        let refuse = |want: Want| Expect::Refusal(vec![want]);
        let changes_vm = !matches!(
            question,
            Question::Capabilities
                | Question::Status
                | Question::Subscribe { .. }
                | Question::OpenConsole { .. }
                | Question::GetJob { .. }
                | Question::ListJobs
        );
        // Another process has other events and jobs with the same numbers.
        let is_for_one = changes_vm
            || matches!(
                question,
                Question::Subscribe { after: Some(_) }
                    | Question::OpenConsole { .. }
                    | Question::GetJob { .. }
            );
        match wish.instance.as_deref() {
            None if self.machine.requires_instance && is_for_one => {
                return refuse(Want::new("InvalidParameter").text("parameter", "instance"));
            }
            Some(other) if other != INSTANCE => {
                return refuse(Want::new("OtherInstance").text("instance", INSTANCE));
            }
            _ => {}
        }
        if let Some(id) = &wish.request_id {
            match self.records.iter().find(|record| record.id == *id) {
                Some(record) if record.question != question => {
                    return refuse(Want::new("RequestIdReused"));
                }
                Some(record) => {
                    return match &record.result {
                        Kept::Nothing => refuse(Want::new("RequestInProgress")),
                        Kept::Reply(reply) => Expect::Same(reply.clone()),
                        Kept::Job(number) => Expect::Job(*number),
                    };
                }
                None => {
                    let most = match question {
                        Question::Resume { .. } => 64,
                        _ => 56,
                    };
                    if self.records.len() >= most {
                        return refuse(Want::new("TooManyRequests"));
                    }
                }
            }
        }
        let extra = || {
            Want::new("DescriptorRejected")
                .text("reason", "extra")
                .with("parameter", None)
        };
        let last = self.machine.events.last();
        match question {
            Question::Subscribe { after: Some(after) } if after > last => {
                return refuse(Want::new("InvalidParameter").text("parameter", "after"));
            }
            Question::OpenConsole {
                take_over: false, ..
            } if self.console.is_some() => return refuse(Want::new("ConsoleInUse")),
            Question::Subscribe { .. } | Question::OpenConsole { .. } if !has_room => {
                return refuse(Want::new("TooManyConnections"));
            }
            Question::Subscribe { .. } | Question::OpenConsole { .. } if descriptors > 0 => {
                return refuse(extra());
            }
            Question::Subscribe { after } => return Expect::Subscribe(after.unwrap_or(last)),
            Question::OpenConsole { .. } => return Expect::Console,
            _ => {}
        }
        let vm = self.vm();
        if let Some(want) = self.state_refusal(question, &vm) {
            return refuse(want);
        }
        if let Question::Save { state, ram, .. } = question {
            if self.jobs.len() >= 16 {
                return refuse(Want::new("TooManyRequests"));
            }
            let mut wants = Vec::new();
            let rejected = |parameter: &str, reason| {
                let parameter = Some(Json::Text(parameter.into()));
                Want::new("DescriptorRejected")
                    .text("reason", reason)
                    .with("parameter", parameter)
            };
            for (name, index) in [("state_descriptor", state), ("ram_descriptor", ram)] {
                if index >= descriptors as u64 {
                    wants.push(rejected(name, "missing"));
                }
            }
            if state == ram {
                wants.push(rejected("ram_descriptor", "same_file"));
            }
            if descriptors > 2 {
                wants.push(extra());
            }
            return match wants.is_empty() {
                true => Expect::Operate(Work::Save),
                false => Expect::Refusal(wants),
            };
        }
        if descriptors > 0 {
            return refuse(extra());
        }
        let job = |number| self.jobs.iter().find(|job| job.number == number);
        match question {
            Question::GetJob { number } | Question::CancelJob { number } => match job(number) {
                Some(_) => Expect::Job(number),
                None => refuse(Want::new("JobNotFound")),
            },
            Question::ListJobs => Expect::Jobs,
            Question::Pause { .. } => Expect::Operate(Work::Pause),
            Question::Resume { .. } => Expect::Operate(Work::Resume),
            Question::Terminate {
                unchanged_since: Some(number),
            } => {
                let Some(job) = job(number) else {
                    return refuse(Want::new("JobNotFound"));
                };
                if job.moment.is_none() || job.moment != vm.kept {
                    return refuse(Want::new("ChangedSinceSave"));
                }
                match self.pending.as_ref().map(|pending| pending.work) {
                    Some(Work::Save) if !vm.is_last() => refuse(self.busy(Work::Save)),
                    _ => Expect::Act(Want::new(None)),
                }
            }
            Question::PressPowerButton if !vm.button_works => {
                Expect::Act(Want::new("GuestNotReady").text("reason", "not_enabled"))
            }
            _ => Expect::Act(Want::new(None)),
        }
    }

    fn busy(&self, work: Work) -> Want {
        let job = self.pending.as_ref().and_then(|pending| pending.job);
        let job = job.map(|number| Json::Text(format!("job-{number}")));
        Want::new("Busy")
            .text("operation", work.name())
            .with("job", job)
    }

    /// The table of 6.2. Of several columns, the first one in the order of the text counts.
    fn state_refusal(&self, question: Question, vm: &Vm) -> Option<Want> {
        let is_button = question == Question::PressPowerButton;
        let is_pause = matches!(question, Question::Pause { .. });
        let resumes = match question {
            Question::Resume { reasons, .. } => Some(reasons),
            _ => None,
        };
        let is_save = matches!(question, Question::Save { .. });
        let is_reset = question == Question::Reset;
        if !(is_button || is_pause || resumes.is_some() || is_save || is_reset) {
            return None;
        }
        let not_allowed = Some(Want::new("NotAllowed"));
        let work = self.pending.as_ref().map(|pending| pending.work);
        if vm.state == State::Ended {
            return not_allowed;
        }
        if vm.is_last() {
            return Some(Want::new("Ending"));
        }
        if is_button && vm.is_resetting {
            return Some(Want::new("GuestNotReady").text("reason", "resetting"));
        }
        if vm.state == State::Creating {
            return not_allowed;
        }
        if is_save {
            let mut codes = vm.codes();
            if work.is_some() {
                codes.push(Code::Busy);
            }
            // These prevent something else.
            codes.retain(|code| *code != Code::DeviceNoDirtyLog);
            let retry = match codes.contains(&Code::DeviceStateNotSaveable) {
                true => "never",
                false => "after_change",
            };
            let want = Want::new("OperationBlocked").text("retry", retry);
            let want = want.with(&format!("blockers.{}", codes.len()), None);
            let last = format!("blockers.{}.code", codes.len().saturating_sub(1));
            return match codes.last() {
                None => None,
                Some(Code::Busy) => Some(want.text(&last, "busy")),
                Some(_) => Some(want),
            };
        }
        if vm.state == State::Failed {
            return not_allowed.filter(|_| !is_reset);
        }
        match work {
            Some(work) if is_pause || resumes.is_some() => return Some(self.busy(work)),
            Some(Work::Save) if is_button => return Some(self.busy(Work::Save)),
            _ => {}
        }
        let reasons = vm.reasons();
        let is_possible = match resumes {
            _ if is_pause => vm.state != State::Prepared && !reasons.operator,
            Some(wanted) => {
                vm.state == State::Prepared
                    || wanted.operator && reasons.operator
                    || wanted.disk_error && reasons.disk_error
            }
            // The guest has not run an instruction yet.
            None => vm.state != State::Prepared,
        };
        not_allowed.filter(|_| !is_possible)
    }

    // The operations that take long.

    /// Everything of an operation until the VM has to do something.
    fn begin_operation(&mut self, random: &mut Random) {
        let pending = self.pending.as_ref().unwrap();
        let (index, work, wish) = (pending.client, pending.work, pending.wish.clone());
        if work == Work::Save {
            let Ok(Told::Reply(reply)) = self.told.recv() else {
                panic!("the save has no reply");
            };
            let reply = match reply {
                Reply::Send(reply) => Some(reply),
                _ => None,
            };
            assert_eq!(reply.is_none(), wish.is_oneway);
            let Question::Save { state, ram, .. } = wish.question else {
                unreachable!();
            };
            let (state, ram) = (self.files[state as usize], self.files[ram as usize]);
            let mut wants = Vec::new();
            for (name, file) in [("state_descriptor", state), ("ram_descriptor", ram)] {
                for reason in file.reasons {
                    let want = Want::new("DescriptorRejected").text("parameter", name);
                    wants.push(want.text("reason", reason));
                }
            }
            if state.identity == ram.identity {
                let want = Want::new("DescriptorRejected").text("parameter", "ram_descriptor");
                wants.push(want.text("reason", "same_file"));
            }
            if !wants.is_empty() {
                assert!(matches!(self.told.recv(), Ok(Told::Done)));
                self.pending = None;
                self.forget(&wish);
                self.check_reply(&wish, reply.as_deref(), Expect::Refusal(wants), false);
                self.clients[index].used = Use::Free;
                self.give(index, reply);
                return;
            }
            // The VM tells that it works as soon as it was asked.
            self.wait_until_begun(&wish, work);
            let number = self.jobs.last().map_or(0, |job| job.number) + 1;
            let boot = self.vm().boot;
            self.jobs.push(Job {
                number,
                request_id: wish.request_id.clone().unwrap(),
                state: "running",
                error: None,
                moment: None,
                boot,
                is_canceled: false,
            });
            self.vm().job = Some(number);
            self.pending.as_mut().unwrap().job = Some(number);
            self.keep(&wish, Kept::Job(number));
            if let Some(reply) = &reply {
                let want = self.job(number, "job", Want::new(None));
                self.check(&wish, reply, &[want]);
            }
            self.clients[index].used = Use::Free;
            self.give(index, reply);
        } else {
            self.wait_until_begun(&wish, work);
        }
        if random.one_in(2) {
            self.end_operation(random);
        }
    }

    fn wait_until_begun(&self, wish: &Wish, work: Work) {
        let Ok(Told::Begun(begun, timeout, reasons)) = self.told.recv() else {
            panic!("the VM was not asked");
        };
        assert_eq!(begun, work);
        match wish.question {
            Question::Pause { timeout: wanted }
            | Question::Save {
                timeout: wanted, ..
            } => {
                assert_eq!(timeout, wanted);
            }
            Question::Resume {
                reasons: wanted,
                timeout: time,
            } => assert_eq!((timeout, reasons), (time, Some(wanted))),
            _ => unreachable!(),
        }
    }

    fn keep(&mut self, wish: &Wish, result: Kept) {
        if let Some(id) = &wish.request_id {
            let record = self.records.iter_mut().find(|record| record.id == *id);
            record.unwrap().result = result;
        }
    }

    fn forget(&mut self, wish: &Wish) {
        if let Some(id) = &wish.request_id {
            self.records.retain(|record| record.id != *id);
        }
    }

    /// The VM has done what was asked for, or not.
    fn end_operation(&mut self, random: &mut Random) {
        let Some(pending) = self.pending.take() else {
            return;
        };
        self.paths.count("an operation ends");
        let index = pending.client;
        match pending.work {
            Work::Save => self.end_save(&pending, random),
            Work::Pause | Work::Resume => {
                let (result, want) = self.result(&pending, random);
                self.vm().work = None;
                self.case
                    .note(|| format!("{:?} ends: {result:?}", pending.work));
                self.outcomes.send(Outcome::Operation(result)).unwrap();
                let Ok(Told::Reply(reply)) = self.told.recv() else {
                    panic!("the operation has no reply");
                };
                assert!(matches!(self.told.recv(), Ok(Told::Done)));
                let reply = match reply {
                    Reply::Send(reply) => Some(reply),
                    _ => None,
                };
                assert_eq!(reply.is_none(), pending.wish.is_oneway);
                if let Some(reply) = &reply {
                    self.check(&pending.wish, reply, std::slice::from_ref(&want));
                }
                let is_kept = matches!(
                    want.error,
                    None | Some("ResumedLate" | "ResumeInterrupted" | "StartFailed")
                );
                match is_kept {
                    true => self.keep(&pending.wish, Kept::Reply(reply.clone())),
                    false => self.forget(&pending.wish),
                }
                self.clients[index].used = Use::Free;
                self.give(index, reply);
                // There can be more requests.
                self.follow(index, random);
            }
        }
    }

    /// What the VM does, as the specification of its operations allows it, and what the client has to
    /// learn (6.2 and 6.4).
    fn result(&self, pending: &Pending, random: &mut Random) -> (Result<(), OperationError>, Want) {
        let mut vm = self.vm();
        let has_failed = vm.state == State::Failed;
        let is_resume = pending.work == Work::Resume;
        let was_prepared = pending.before == State::Prepared;
        if vm.is_ending || vm.state == State::Ended {
            let want = match is_resume && was_prepared && vm.has_error {
                true => "StartFailed",
                false => "Ending",
            };
            return (Err(OperationError::Ended), Want::new(want));
        }
        if vm.is_shutting_down {
            return (Err(OperationError::Canceled), Want::new("Ending"));
        }
        if has_failed {
            return match is_resume && random.one_in(2) {
                true => (
                    Err(OperationError::ResumeInterrupted),
                    Want::new("ResumeInterrupted"),
                ),
                false => (
                    Err(OperationError::NotAllowed(VmState::Failed)),
                    Want::new("NotAllowed"),
                ),
            };
        }
        match random.within(0..8) {
            0 => {
                let (answer, name) = match random.within(0..3) {
                    0 => (LateAnswer::Vcpus(vec![0, 3]), "vcpus"),
                    1 => (LateAnswer::ControlThread, "control_thread"),
                    _ => (LateAnswer::NextVm, "next_vm"),
                };
                let want = Want::new("TimedOut").text("waiting_for", name);
                return (Err(OperationError::TimedOut(answer)), want);
            }
            1 if is_resume => {
                vm.continues();
                let vcpus = Json::List(vec![Json::Int(1)]);
                let want = Want::new("ResumedLate").with("vcpus", Some(vcpus));
                return (Err(OperationError::ResumedLate(vec![1])), want);
            }
            2 if is_resume => {
                vm.continues();
                vm.is_ending = random.one_in(2);
                if !vm.is_ending {
                    vm.state = State::Failed;
                    vm.has_error = true;
                }
                return (
                    Err(OperationError::ResumeInterrupted),
                    Want::new("ResumeInterrupted"),
                );
            }
            3 if is_resume && was_prepared => {
                vm.is_ending = true;
                vm.has_error = true;
                return (Err(OperationError::Ended), Want::new("StartFailed"));
            }
            _ => {}
        }
        match pending.wish.question {
            Question::Pause { .. } => {
                vm.operator = true;
                vm.update();
            }
            Question::Resume { .. } if vm.state == State::Prepared => vm.continues(),
            Question::Resume { reasons, .. } => {
                vm.operator &= !reasons.operator;
                vm.disk &= !reasons.disk_error;
                vm.update();
            }
            _ => unreachable!(),
        }
        (Ok(()), Want::new(None))
    }

    fn end_save(&mut self, pending: &Pending, random: &mut Random) {
        let number = pending.job.unwrap();
        let index = self
            .jobs
            .iter()
            .position(|job| job.number == number)
            .unwrap();
        let is_canceled = self.jobs[index].is_canceled;
        let was_reset = self.jobs[index].boot != self.vm().boot;
        let mut vm = self.vm();
        let (result, state, error) = if vm.is_last() {
            let error = if is_canceled { "Canceled" } else { "Ending" };
            (
                Err(SaveError::Operation(OperationError::Ended)),
                "canceled",
                Some(error),
            )
        } else if was_reset {
            let error = if is_canceled { "Canceled" } else { "Reset" };
            (Err(SaveError::Reset), "canceled", Some(error))
        } else {
            match random.within(0..8) {
                // The client can be too late.
                0..3 if is_canceled => (Err(SaveError::Canceled), "canceled", Some("Canceled")),
                0 => {
                    let error = io::Error::from_raw_os_error(libc::ENOSPC);
                    (
                        Err(SaveError::File(error)),
                        "failed",
                        Some("FileNotWritten"),
                    )
                }
                1 => {
                    let error = SaveError::Flush {
                        slot: 1.into(),
                        error: "why".into(),
                    };
                    (Err(error), "failed", Some("DiskNotFlushed"))
                }
                2 => {
                    let error = OperationError::TimedOut(LateAnswer::ControlThread);
                    (Err(SaveError::Operation(error)), "failed", Some("TimedOut"))
                }
                _ => {
                    self.paths.count("a save succeeds");
                    if vm.kept.is_none() {
                        vm.stops += 1;
                        let moment = SavedMoment {
                            boot: vm.boot,
                            stop: vm.stops,
                        };
                        vm.kept = Some(moment);
                    }
                    vm.operator = true;
                    vm.state = State::Paused;
                    let saved = Saved {
                        moment: vm.kept.unwrap(),
                        ..saved()
                    };
                    (Ok(saved), "succeeded", None)
                }
            }
        };
        vm.work = None;
        vm.job = None;
        let moment = vm.kept.filter(|_| state == "succeeded");
        drop(vm);
        self.case.note(|| format!("the save ends: {result:?}"));
        let outcome = Outcome::Save(is_canceled, Box::new(result));
        self.outcomes.send(outcome).unwrap();
        assert!(matches!(self.told.recv(), Ok(Told::Done)));
        let job = &mut self.jobs[index];
        (job.state, job.error, job.moment) = (state, error, moment);
    }

    // The rest.

    /// The guest, the host or a signal changes the VM.
    fn change(&mut self, random: &mut Random) {
        let has_work = self.pending.is_some();
        let mut vm = self.vm();
        vm.tells_busy = random.one_in(2);
        if random.one_in(3) {
            vm.others = match random.within(0..12) {
                0 => vec![Code::DeviceStateNotSaveable],
                1 => vec![Code::IoNotFinished],
                2 => vec![Code::DeviceNoDirtyLog],
                _ => Vec::new(),
            };
        }
        let mut event = Event::BarFailed {
            bar: BarId {
                slot: 1.into(),
                bar: 2,
            },
            error: "why".into(),
        };
        match vm.state {
            State::Creating => vm.state = random.pick(&[State::Running, State::Prepared]),
            State::Ended if !has_work => {
                // No process does that, but so there is more to try.
                vm.is_ending = false;
                vm.is_shutting_down = false;
                vm.is_resetting = false;
                vm.has_error = false;
                vm.boot += 1;
                vm.continues();
                vm.state = random.pick(&[State::Creating, State::Prepared, State::Running]);
            }
            State::Ended => {}
            _ if vm.is_ending => {
                if random.one_in(2) {
                    vm.state = State::Ended;
                }
            }
            _ if vm.is_shutting_down => vm.is_ending = true,
            State::Failed => vm.is_ending = true,
            _ if vm.is_resetting => {
                vm.is_resetting = false;
            }
            State::Prepared if !random.one_in(4) => {}
            State::Running | State::Paused | State::Prepared => match random.within(0..12) {
                0 => {
                    vm.is_ending = true;
                }
                1 => {
                    vm.is_shutting_down = true;
                }
                2 if vm.state != State::Prepared => {
                    vm.kept = None;
                    vm.state = State::Failed;
                    vm.has_error = true;
                    event = Event::Failed {
                        error: "why\0\u{1b}[2J".repeat(300),
                    };
                }
                3..6 if vm.state == State::Running => {
                    vm.disk = true;
                    vm.update();
                    event = Event::PausedForDisk;
                }
                6..9 if vm.state != State::Prepared => {
                    vm.is_resetting = true;
                    vm.boot += 1;
                    vm.kept = None;
                    vm.disk = false;
                    vm.update();
                    event = Event::Reset(ResetReason::TripleFault);
                }
                _ => {}
            },
        }
        let boot = vm.boot;
        self.case.note(|| format!("now the VM is {vm:?}"));
        drop(vm);
        let names = self.machine.names.all();
        self.machine.events.add(boot, &event, &names);
        for index in 0..self.clients.len() {
            if let Use::Events = self.clients[index].used {
                self.check_events(index, self.machine.events.last() - 1);
            }
        }
    }

    /// The events since this one arrive in their order. Older ones can be gone.
    fn check_events(&mut self, index: usize, after: u64) {
        let last = self.machine.events.last();
        self.work(index).unwrap();
        let mut position = None;
        while !self.clients[index].received.is_empty() {
            let reply = self.take_reply(index);
            let (&nul, message) = reply.split_last().unwrap();
            assert_eq!(nul, 0);
            let object = read_message(message, json::Limits::RESPONSE).unwrap();
            let message = json_of(&Value::Object(object));
            let Json::Object(members) = message else {
                unreachable!()
            };
            let member = |name: &str| members.iter().find(|(n, _)| n == name).map(|(_, v)| v);
            assert_eq!(member("continues"), Some(&Json::Bool(true)));
            assert_eq!(member("error"), None);
            let (_, parameters) = read(&reply);
            check(fields("method", "Subscribe"), Some(&parameters));
            let Some(Value::Array(events)) = at(&parameters, "events") else {
                panic!("{parameters:?}");
            };
            for event in events {
                let Some(Value::Integer(sequence)) = at(event, "sequence") else {
                    panic!("{event:?}");
                };
                let sequence = *sequence as u64;
                assert!(position.is_none_or(|p| sequence == p + 1), "{event:?}");
                position = Some(sequence);
            }
        }
        assert!(position.is_none_or(|p| p == last), "{position:?} of {last}");
        assert!(
            position.is_some() || after >= last,
            "the events after {after} are missing"
        );
    }

    /// Ends one of the connections that last, or one that waits.
    fn disconnect(&mut self, random: &mut Random) {
        let index = random.pick(&[0, 1, 2]);
        match self.clients[index].used {
            Use::Operation => {}
            Use::Free | Use::Events | Use::Console => self.reopen(index),
        }
    }

    fn end(mut self, random: &mut Random) {
        // The client can have sent another one.
        while self.pending.is_some() {
            self.end_operation(random);
        }
        self.requests = None;
        self.worker.take().unwrap().join().unwrap();
        for index in 0..self.clients.len() {
            self.reopen(index);
        }
        assert!(!is_open(&self.sent), "a descriptor was not closed");
        // No request has left something behind that prevents another one.
        let limit = 4 << 20;
        let memory = self.machine.jobs.memory();
        assert!(memory < limit, "the jobs need {memory} bytes");
    }
}

fn problem_of(reply: &[u8]) -> Problem {
    const NAMES: [(&str, Option<&str>); 6] = [
        ("InvalidParameter", Some("parameter")),
        ("MethodNotFound", Some("method")),
        ("InterfaceNotFound", Some("interface")),
        ("MethodNotImplemented", Some("method")),
        ("ExpectedMore", None),
        ("ExpectedUpgrade", None),
    ];
    let (error, parameters) = read(reply);
    let error = error.expect("this is not an error");
    let error = error.strip_prefix("org.varlink.service.").unwrap();
    let (name, parameter) = *NAMES.iter().find(|(name, _)| *name == error).unwrap();
    let Json::Object(members) = json_of(&parameters) else {
        panic!("{parameters:?}");
    };
    match (parameter, &members[..]) {
        (None, []) => Problem(name, None),
        (Some(parameter), [(found, Json::Text(value))]) if parameter == found => {
            Problem(name, Some((parameter, value.clone())))
        }
        _ => panic!("{error}: {members:?}"),
    }
}

/// Whether this process still has one of these files. Other cases have others.
fn is_open(files: &[u64]) -> bool {
    let all = fs::read_dir("/proc/self/fd").unwrap().flatten();
    let mut open = all.filter_map(|entry| Some(fs::metadata(entry.path()).ok()?.ino()));
    !files.is_empty() && open.any(|file| files.contains(&file))
}

/// Whether all facts are true.
fn is_as(want: &Want, parameters: &Value) -> bool {
    let is =
        |(path, expected): &(String, Option<Json>)| at(parameters, path).map(json_of) == *expected;
    want.facts.iter().all(is)
}

fn run_case(case: &Case, paths: &Paths) {
    let mut random = case.random();
    let mut session = Session::new(case, paths, &mut random);
    for (_, mut random) in case.steps(150) {
        match random.within(0..100) {
            0..70 => session.send(&mut random),
            70..82 => session.end_operation(&mut random),
            82..94 => session.change(&mut random),
            _ => session.disconnect(&mut random),
        }
        // Most requests are refused then, and always for the same reason.
        let is_over = session.vm().is_last() || session.vm().state == State::Failed;
        if is_over && random.one_in(3) {
            session.change(&mut random);
        }
    }
    session.end(&mut random);
}

fn test(name: &'static str, length: Length) {
    let test = Test {
        module: module_path!(),
        name,
        length,
        max_mib: 1 << 10,
    };
    let paths = Paths::new(&PATHS);
    run(&test, &paths, || (), |(), case| run_case(case, &paths));
}

#[test]
#[cfg_attr(miri, ignore = "needs other processes")]
fn random_messages_are_handled_as_specified() {
    test(
        "random_messages_are_handled_as_specified",
        Length::Short(200),
    );
}

#[test]
#[ignore = "takes minutes"]
fn random_messages_are_handled_as_specified_long() {
    test(
        "random_messages_are_handled_as_specified_long",
        Length::Long(90),
    );
}
