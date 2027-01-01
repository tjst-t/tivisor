//! The methods of the interface of the VM, with a VM that only the test knows.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{RecvTimeoutError, TryRecvError};
use std::sync::{Arc, Mutex, PoisonError};

use super::*;
use crate::api::control::{self, Answering, Reply};
use crate::api::request::{Asked, NotAsked, Question, answer_question, write_refusal};
use crate::api::{Console, Events, Jobs, Operator, Status, Vm};
use crate::blockers::{Blocker, Code};
use crate::control::{ResetReason, VcpuThread};
use crate::device_names::DeviceNames;
use crate::devices::Health;
use crate::isolation::{Files, IsolationStatus, SystemCalls};
use crate::json::Object;
use crate::machine::{
    Activity, ChangedSinceSave, MachineStatus, OperationError, PauseReasons, PowerButtonError,
    ResetStatistics, VmState,
};
use crate::pci::PciSlot;
use crate::save::{Progress, SaveError, SaveFiles, Saved, SavedMoment};
use crate::serial::SerialInput;

pub(super) const VM: &str = "io.github.tjst-t.tivisor.vm0";
const STATUS: &str = r#"{"method":"io.github.tjst-t.tivisor.vm0.GetStatus"}"#;
const CAPABILITIES: &str = r#"{"method":"io.github.tjst-t.tivisor.vm0.GetCapabilities"}"#;

/// Calls the closure for each status.
pub(super) struct Fake {
    status: Mutex<Box<dyn Fn() -> Status + Send>>,
    /// Called for each attempt to end the VM.
    terminate: Mutex<Box<dyn Fn() + Send>>,
    pub(super) events: Events,
    jobs: Jobs,
    pub(super) console: Console,
}

impl Fake {
    pub(super) fn new(status: impl Fn() -> Status + Send + 'static) -> Self {
        Self::with_terminate(status, || panic!("nobody has asked for this"))
    }

    fn with_terminate(
        status: impl Fn() -> Status + Send + 'static,
        terminate: impl Fn() + Send + 'static,
    ) -> Self {
        Self {
            status: Mutex::new(Box::new(status)),
            terminate: Mutex::new(Box::new(terminate)),
            events: Events::default(),
            jobs: Jobs::default(),
            console: Console::new(SerialInput::new()),
        }
    }
}

impl Operator for Fake {
    fn instance(&self) -> &str {
        "00ff"
    }
    fn requires_instance(&self) -> bool {
        false
    }

    fn status(&self) -> Status {
        let status = self.status.lock().unwrap_or_else(PoisonError::into_inner);
        status()
    }

    fn events(&self) -> &Events {
        &self.events
    }

    fn names(&self) -> DeviceNames {
        unreachable!("the tests of the operations have another VM");
    }

    fn console(&self) -> &Console {
        &self.console
    }

    fn pause(&self, _: Duration) -> Result<(), OperationError> {
        unreachable!("the tests of the operations have another VM");
    }

    fn resume(&self, _: PauseReasons, _: Duration) -> Result<(), OperationError> {
        unreachable!("the tests of the operations have another VM");
    }

    fn jobs(&self) -> &Jobs {
        &self.jobs
    }

    fn save(
        &self,
        _: &SaveFiles<'_>,
        _: Duration,
        _: &dyn Fn() -> bool,
        _: &Progress,
    ) -> Result<Saved, SaveError> {
        unreachable!("the tests of the operations have another VM");
    }

    fn press_power_button(&self) -> Result<(), PowerButtonError> {
        unreachable!("the tests of the operations have another VM");
    }

    fn reset(&self) -> Result<u64, OperationError> {
        unreachable!("the tests of the operations have another VM");
    }

    fn is_unchanged_since(&self, _: SavedMoment) -> bool {
        unreachable!("the tests of the operations have another VM");
    }

    fn terminate(&self, unchanged_since: Option<SavedMoment>) -> Result<(), ChangedSinceSave> {
        assert_eq!(unchanged_since, None);
        let terminate = self.terminate.lock();
        terminate.unwrap_or_else(PoisonError::into_inner)();
        Ok(())
    }
}

pub(super) fn running() -> MachineStatus {
    MachineStatus {
        state: VmState::Running,
        pause_reasons: PauseReasons::default(),
        has_started: true,
        activity: None,
        boot: 0,
        vcpus: vec![VcpuThread {
            vcpu: 0,
            thread: 77,
        }],
        devices: vec![(1.into(), Health::Works)],
        variables: None,
        variables_can_restart: false,
        resets: ResetStatistics::default(),
        error: None,
    }
}

pub(super) fn status(vm: Vm) -> Status {
    Status {
        sequence: 5,
        vm,
        is_shutting_down: false,
        is_over: false,
        error: None,
        ram: 64 << 20,
        names: vec![(1.into(), "rng/rng0".into())],
        blockers: Vec::new(),
        job: None,
        isolation: IsolationStatus {
            system_calls: SystemCalls::Restricted,
            files: Files::Restricted,
        },
    }
}

/// There is no VM, and will not be one.
fn not_created() -> Status {
    Status {
        is_over: true,
        error: Some("why".into()),
        ..status(Vm::Creating)
    }
}

/// Only what the client can choose is not the usual.
pub(super) fn asked(question: Question) -> Asked {
    Asked {
        question,
        instance: None,
        request_id: None,
        descriptors: 0,
        wants_reply: true,
        has_room: true,
    }
}

/// The largest one that is possible: no list of the rules in `Facts::blockers` is longer. With texts
/// that need as much room as they can.
fn largest() -> Status {
    let text = "\u{1}€\"".repeat(5000);
    let vm = MachineStatus {
        activity: Some(Activity::Ending),
        boot: u64::MAX,
        vcpus: (0..255)
            .map(|vcpu| VcpuThread {
                vcpu,
                thread: i32::MAX,
            })
            .collect(),
        devices: (1..32)
            .map(|slot: u8| (slot.into(), Health::Failed(text.clone())))
            .collect(),
        variables: Some(Health::Failed(text.clone())),
        resets: ResetStatistics {
            count: u64::MAX,
            last: Some(ResetReason::TripleFault),
            last_triple_fault: Some(text.clone()),
        },
        error: Some(text.clone()),
        ..running()
    };
    let of_vm = [
        Code::VmNotResumed,
        Code::Busy,
        Code::TscFrequencyUnknown,
        Code::MachineNotSaveable,
    ];
    let of_devices = [
        Code::IoNotFinished,
        Code::FailedIoHeld,
        Code::DeviceStateNotSaveable,
    ];
    let of_devices =
        (1..32).flat_map(|slot| of_devices.map(|code| (code, Some(PciSlot::from(slot)))));
    let blockers = of_vm.map(|code| (code, None)).into_iter().chain(of_devices);
    Status {
        sequence: u64::MAX,
        job: Some(u64::MAX),
        blockers: blockers
            .map(|(code, slot)| Blocker::new(code, slot, Some(Instant::now())))
            .collect(),
        ram: u64::MAX,
        names: (1..32)
            .map(|slot: u8| (slot.into(), format!("disks/disk{slot}").into()))
            .collect(),
        isolation: IsolationStatus {
            system_calls: SystemCalls::Restricted,
            files: Files::Unsupported(text),
        },
        ..status(Vm::Created(vm))
    }
}

/// The parameters of a reply without an error.
fn parameters(question: Question, status: &Status) -> Value {
    let (error, parameters) = read(&answer_question(question, "00ff", status).unwrap());
    assert_eq!(error, None);
    parameters
}

/// The error of a reply, and its parameters.
pub(super) fn read(reply: &[u8]) -> (Option<String>, Value) {
    let (&nul, message) = reply.split_last().unwrap();
    assert_eq!(nul, 0);
    let object = read_message(message, json::Limits::RESPONSE).unwrap();
    let (mut error, mut parameters) = (None, None);
    object
        .read_known(|members| {
            error = members.optional("error")?;
            parameters = members.optional("parameters")?;
            Ok::<_, json::InvalidParameter>(())
        })
        .unwrap();
    (error, parameters.unwrap())
}

/// A member of an object in an object, and so on. A number is the place in an array.
pub(super) fn at<'a>(value: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('.').try_fold(value, |value, name| match value {
        Value::Object(object) => {
            let mut members = object.members().iter();
            members.find(|(n, _)| n == name).map(|(_, value)| value)
        }
        Value::Array(values) => values.get(name.parse::<usize>().unwrap()),
        _ => None,
    })
}

pub(super) fn text(text: &str) -> Value {
    Value::String(text.into())
}

/// Checks a value against a type of the definition.
pub(super) fn check(kind: &str, value: Option<&Value>) {
    if let Some(kind) = kind.strip_prefix('?') {
        return value.map_or((), |value| check(kind, Some(value)));
    }
    let value = value.unwrap_or_else(|| panic!("a {kind} is missing"));
    match (kind, value) {
        ("bool", Value::Boolean(_)) | ("int", Value::Integer(_)) | ("string", Value::String(_)) => {
        }
        (_, Value::Array(values)) if kind.starts_with("[]") => {
            for value in values {
                check(&kind[2..], Some(value));
            }
        }
        (_, Value::Object(object)) => {
            let fields = match kind.strip_prefix('(') {
                Some(_) => kind,
                None => {
                    let start = DEFINITION.find(&format!("\ntype {kind} (")).unwrap();
                    &DEFINITION[start + "\ntype  ".len() + kind.len()..]
                }
            };
            check_fields(fields, object);
        }
        _ => panic!("{kind}: {value:?}"),
    }
}

/// `fields` begins with those of the object, in parentheses.
fn check_fields(fields: &str, object: &Object) {
    let (fields, _) = fields[1..].split_once(')').unwrap();
    let fields: Vec<_> = fields
        .split(',')
        .map(|field| field.trim().split_once(": ").unwrap())
        .collect();
    let mut left: Vec<_> = object.members().iter().collect();
    for (name, kind) in fields {
        let index = left.iter().position(|(n, _)| n == name);
        check(kind, index.map(|index| &left.remove(index).1));
    }
    assert!(left.is_empty(), "not in the definition: {left:?}");
}

/// The output of a method, or the parameters of an error, as the definition has them.
pub(super) fn fields(keyword: &str, name: &str) -> &'static str {
    let start = DEFINITION.find(&format!("\n{keyword} {name}")).unwrap();
    let rest = &DEFINITION[start + 1..];
    // The parameters of a method can need more than one line.
    let before = if keyword == "method" { "-> " } else { name };
    rest[rest.find(before).unwrap() + before.len()..].trim_start()
}

#[test]
fn the_replies_are_as_defined() {
    let creating = status(Vm::Creating);
    let all = [
        creating.clone(),
        not_created(),
        status(Vm::Created(running())),
        largest(),
    ];
    for status in &all {
        check(
            fields("method", "GetStatus"),
            Some(&parameters(Question::Status, status)),
        );
        check(
            fields("method", "Terminate"),
            Some(&parameters(END, status)),
        );
        for (refusal, name, value, retry) in [
            (
                NotAsked::ExtraDescriptors,
                "DescriptorRejected",
                Some(("reason", "extra")),
                "never",
            ),
            (
                NotAsked::OtherInstance,
                "OtherInstance",
                Some(("instance", "00ff")),
                "never",
            ),
            (NotAsked::NoRoom, "TooManyConnections", None, "after_change"),
            (NotAsked::ConsoleInUse, "ConsoleInUse", None, "after_change"),
        ] {
            let (error, parameters) =
                read(&write_refusal(refusal, "00ff", &status.summary()).unwrap());
            assert_eq!(error, Some(format!("{VM}.{name}")));
            check(fields("error", name), Some(&parameters));
            if let Some((member, value)) = value {
                assert_eq!(at(&parameters, member), Some(&text(value)));
            }
            assert_eq!(at(&parameters, "retry"), Some(&text(retry)));
        }
    }
    let capabilities = parameters(Question::Capabilities, &creating);
    check(fields("method", "GetCapabilities"), Some(&capabilities));
    assert_eq!(at(&capabilities, "instance"), Some(&text("00ff")));
}

/// `GetCapabilities` has exactly those methods of the definition that can be used, and then what was
/// added to them.
#[test]
fn the_features_are_the_methods_that_work() {
    let capabilities = parameters(Question::Capabilities, &status(Vm::Creating));
    let methods = DEFINITION.lines().filter_map(|line| {
        let (name, _) = line.strip_prefix("method ")?.split_once('(')?;
        let flag = if name == "OpenConsole" {
            "upgrade"
        } else {
            "more"
        };
        let request = format!(r#"{{"method":"{VM}.{name}","{flag}":true}}"#);
        match answer(request.as_bytes(), 0) {
            Answer::Ask(_) => Some(text(name)),
            // Some have parameters that are necessary.
            Answer::Reply(reply) => match parse(&reply).0.as_deref() {
                Some("org.varlink.service.InvalidParameter") => Some(text(name)),
                Some("org.varlink.service.MethodNotImplemented") => None,
                error => panic!("{name}: {error:?}"),
            },
            answer => panic!("{name}: {answer:?}"),
        }
    });
    let additions = [
        "Resume.disk_error",
        "Terminate.unchanged_since",
        "Job.vm_unchanged",
        "Job.saved_id",
        "Job.disks_partly_recorded",
        "Status.uefi_variables",
    ];
    let features = Value::Array(methods.chain(additions.map(text)).collect());
    assert_eq!(at(&capabilities, "features"), Some(&features));
}

#[test]
fn a_request_is_checked_before_the_vm_is_asked() {
    let ask = |request: &str, descriptors| answer(request.as_bytes(), descriptors);
    assert_eq!(ask(STATUS, 0), Answer::Ask(asked(Question::Status)));
    let expected = Answer::Ask(asked(Question::Capabilities));
    assert_eq!(ask(CAPABILITIES, 0), expected);
    let more = STATUS.replace('}', r#","more":true,"parameters":{}}"#);
    assert_eq!(ask(&more, 0), Answer::Ask(asked(Question::Status)));
    let with_descriptors = Asked {
        descriptors: 1,
        ..asked(Question::Status)
    };
    assert_eq!(ask(STATUS, 1), Answer::Ask(with_descriptors));
    let oneway = STATUS.replace('}', r#","oneway":true}"#);
    for descriptors in [0, 1] {
        assert_eq!(ask(&oneway, descriptors), Answer::Nothing);
        for wrong in [r#","parameters":{"a":null}}"#, r#","a":1}"#] {
            let Answer::Reply(reply) = ask(&STATUS.replace('}', wrong), descriptors) else {
                panic!("{wrong}");
            };
            let error = Some("org.varlink.service.InvalidParameter".into());
            assert_eq!(
                parse(&reply),
                (error, vec![("parameter".into(), text("a"))])
            );
        }
    }
}

/// Also checks that nothing is told about the threads and the devices of a VM that is over.
fn state_and_activity(status: &Status) -> (String, Option<&'static str>) {
    let parameters = parameters(Question::Status, status);
    let member = |path| match at(&parameters, path) {
        Some(Value::String(text)) => Some(text.clone()),
        _ => None,
    };
    if status.is_over {
        for path in ["status.vcpus.0", "status.devices.0"] {
            assert_eq!(at(&parameters, path), None);
        }
    }
    assert_eq!(member("status.error"), status.error);
    let activity = member("status.summary.activity");
    let activity = activity.map(|activity| match &*activity {
        "ending" => "ending",
        other => panic!("{other}"),
    });
    (member("status.summary.state").unwrap(), activity)
}

/// The names of the definition for everything that a VM can be doing (6.1).
#[test]
fn every_state_has_its_name() {
    let machine = |state, activity| MachineStatus {
        state,
        activity,
        pause_reasons: match state {
            VmState::Paused => PauseReasons::OPERATOR,
            _ => PauseReasons::default(),
        },
        ..running()
    };
    let starting = |state| MachineStatus {
        has_started: false,
        ..machine(state, None)
    };
    for (vm, state, activity) in [
        (Vm::Creating, "creating", None),
        (Vm::Created(starting(VmState::NotStarted)), "creating", None),
        // The first VM is not complete yet.
        (Vm::Created(starting(VmState::Running)), "creating", None),
        (Vm::Created(starting(VmState::Paused)), "creating", None),
        (Vm::Created(starting(VmState::Prepared)), "prepared", None),
        (Vm::Created(starting(VmState::Ended)), "ended", None),
        (
            Vm::Created(machine(VmState::Running, None)),
            "running",
            None,
        ),
        (Vm::Created(machine(VmState::Paused, None)), "paused", None),
        (Vm::Created(machine(VmState::Failed, None)), "failed", None),
        (Vm::Created(machine(VmState::Ended, None)), "ended", None),
        (
            Vm::Created(machine(VmState::Running, Some(Activity::Resetting))),
            "running",
            Some("resetting"),
        ),
        (
            Vm::Created(machine(VmState::Running, Some(Activity::Pausing))),
            "running",
            Some("pausing"),
        ),
        (
            Vm::Created(machine(VmState::Paused, Some(Activity::Resuming))),
            "paused",
            Some("resuming"),
        ),
        (
            Vm::Created(machine(VmState::Paused, Some(Activity::Saving))),
            "paused",
            Some("saving"),
        ),
        (
            Vm::Created(machine(VmState::Running, Some(Activity::Ending))),
            "running",
            Some("ending"),
        ),
    ] {
        for is_shutting_down in [false, true] {
            // This counts more than all others, except for the end.
            let is_visible = matches!(vm, Vm::Created(_)) && state != "ended";
            let before = activity;
            let activity = match activity {
                Some("ending") => activity,
                _ if is_shutting_down && is_visible => Some("shutting_down"),
                _ => activity,
            };
            let status = Status {
                is_shutting_down,
                ..status(vm.clone())
            };
            let parameters = parameters(Question::Status, &status);
            let summary = at(&parameters, "status.summary").unwrap();
            assert_eq!(at(summary, "state"), Some(&text(state)), "{vm:?}");
            assert_eq!(
                at(summary, "activity"),
                activity.map(text).as_ref(),
                "{vm:?}"
            );
            let reasons = match state {
                "paused" => vec![text("operator")],
                _ => Vec::new(),
            };
            assert_eq!(at(summary, "pause_reasons"), Some(&Value::Array(reasons)));
            assert_eq!(at(summary, "sequence"), Some(&Value::Integer(5)));

            // The process ends because of a defect, but the VM does not know that.
            let error = Some("a defect".into());
            let failing = Status { error, ..status };
            let ending = (state != "ended").then_some("ending");
            assert_eq!(
                state_and_activity(&failing),
                (state.into(), ending),
                "{before:?}"
            );
            // Then it is decided how, whatever the VM still does.
            let over = Status {
                is_over: true,
                ..failing
            };
            assert_eq!(state_and_activity(&over), ("ended".into(), None));
        }
    }
}

#[test]
fn the_status_has_the_details() {
    let vm = MachineStatus {
        boot: 3,
        devices: vec![
            (0.into(), Health::Works),
            (1.into(), Health::Works),
            (2.into(), Health::Failed("broken".into())),
            (31.into(), Health::Waits("full".into())),
        ],
        variables: Some(Health::Failed("gone".into())),
        variables_can_restart: true,
        resets: ResetStatistics {
            count: 3,
            last: Some(ResetReason::TripleFault),
            last_triple_fault: Some("vCPU 0:\n  rip  1".into()),
        },
        error: Some("no\n  more".into()),
        ..running()
    };
    let mut status = status(Vm::Created(vm));
    status.names.push((2.into(), "disks/disk0".into()));
    status.names.push((31.into(), "nics/nic0".into()));
    // This one does not exist now.
    status.names.push((3.into(), "disks/disk1".into()));
    let parameters = parameters(Question::Status, &status);
    for (path, expected) in [
        ("instance", Some(text("00ff"))),
        ("summary.boot", Some(Value::Integer(3))),
        ("vcpus.0.id", Some(Value::Integer(0))),
        ("vcpus.0.thread", Some(Value::Integer(77))),
        ("ram_bytes", Some(Value::Integer(64 << 20))),
        ("devices.0.id", Some(text("rng/rng0"))),
        ("devices.0.slot", Some(Value::Integer(1))),
        ("devices.0.state", Some(text("active"))),
        ("devices.0.error", None),
        ("devices.1.id", Some(text("disks/disk0"))),
        ("devices.1.state", Some(text("failed"))),
        ("devices.1.error", Some(text("broken"))),
        ("devices.2.id", Some(text("nics/nic0"))),
        ("devices.2.slot", Some(Value::Integer(31))),
        ("devices.2.state", Some(text("waiting"))),
        ("devices.2.error", Some(text("full"))),
        ("devices.3", None),
        ("uefi_variables.state", Some(text("failed"))),
        ("uefi_variables.error", Some(text("gone"))),
        ("uefi_variables.can_restart", Some(Value::Boolean(true))),
        ("resets.count", Some(Value::Integer(3))),
        ("resets.last_reason", Some(text("triple_fault"))),
        ("resets.last_triple_fault", Some(text("vCPU 0: rip 1"))),
        ("error", Some(text("no more"))),
    ] {
        let path = format!("status.{path}");
        assert_eq!(at(&parameters, &path), expected.as_ref(), "{path}");
    }

    let check = |variables, state: Option<&str>| {
        let vm = MachineStatus {
            variables,
            ..running()
        };
        let status = self::status(Vm::Created(vm));
        let parameters = self::parameters(Question::Status, &status);
        assert_eq!(at(&parameters, "status.uefi_variables.error"), None);
        let found = at(&parameters, "status.uefi_variables.state");
        assert_eq!(found, state.map(text).as_ref());
    };
    check(Some(Health::Works), Some("active"));
    // Most VMs do not have them.
    check(None, None);
}

#[test]
fn the_status_has_the_reasons_against_a_save() {
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    let now = now.unwrap().as_millis() as i64;
    let blocker = |code, slot, since| Blocker::new(code, slot, since);
    let ago = Instant::now().checked_sub(Duration::from_secs(60));
    let mut status = status(Vm::Created(running()));
    status.names.push((2.into(), "disks/disk0".into()));
    status.blockers = vec![
        blocker(Code::MachineNotSaveable, None, None),
        blocker(Code::IoNotFinished, Some(2.into()), ago),
        // Nobody has given it a name.
        blocker(Code::DeviceNoDirtyLog, Some(9.into()), None),
    ];
    let parameters_now = parameters(Question::Status, &status);
    for (path, expected) in [
        ("0.code", Some(text("machine_not_saveable"))),
        ("0.kind", Some(text("configuration"))),
        ("0.operations.0", Some(text("save"))),
        ("0.operations.1", Some(text("migrate"))),
        ("0.operations.2", None),
        ("0.device", None),
        ("0.since_ms", None),
        ("0.actions.0", Some(text("terminate"))),
        ("1.code", Some(text("io_not_finished"))),
        ("1.device", Some(text("disks/disk0"))),
        ("1.actions.0", Some(text("wait"))),
        ("1.actions.2", Some(text("terminate"))),
        ("2.operations.0", Some(text("migrate"))),
        ("2.operations.1", None),
        ("2.device", None),
        ("3", None),
    ] {
        let path = format!("status.blockers.{path}");
        assert_eq!(at(&parameters_now, &path), expected.as_ref(), "{path}");
    }
    let since = at(&parameters_now, "status.blockers.1.since_ms");
    let Some(Value::Integer(since)) = since else {
        panic!("{since:?}");
    };
    let since = *since;
    // The clock of the host can be corrected meanwhile.
    assert!((now - 60_000 - since).abs() < 30_000, "{since} {now}");

    // When the process ends, nothing is left that could be saved.
    status.is_over = true;
    let after = parameters(Question::Status, &status);
    assert_eq!(at(&after, "status.blockers.0"), None);
}

#[test]
fn the_isolation_is_part_of_the_status() {
    for (system_calls, files, expected) in [
        (
            SystemCalls::Pending,
            Files::Pending,
            (true, "pending", "pending", None),
        ),
        (
            SystemCalls::Restricted,
            Files::Restricted,
            (true, "all", "active", None),
        ),
        (
            SystemCalls::Restricted,
            Files::Unsupported("old".into()),
            (true, "all", "unsupported", Some("old")),
        ),
        (
            SystemCalls::SomeThreads,
            Files::Off,
            (false, "some", "off", None),
        ),
    ] {
        let status = Status {
            isolation: IsolationStatus {
                system_calls,
                files,
            },
            ..status(Vm::Creating)
        };
        let parameters = parameters(Question::Status, &status);
        let isolation = at(&parameters, "status.isolation").unwrap();
        let (enabled, seccomp, landlock, error) = expected;
        assert_eq!(at(isolation, "enabled"), Some(&Value::Boolean(enabled)));
        assert_eq!(at(isolation, "seccomp"), Some(&text(seccomp)));
        assert_eq!(at(isolation, "landlock"), Some(&text(landlock)));
        assert_eq!(at(isolation, "error"), error.map(text).as_ref());
    }
}

#[test]
fn the_status_of_the_largest_vm_fits() {
    let reply = answer_question(Question::Status, &"f".repeat(32), &largest()).unwrap();
    assert!(reply.len() <= MESSAGE_SIZE, "{}", reply.len());
    let (_, parameters) = read(&reply);
    let last = |path| at(&parameters, path).is_some();
    assert!(last("status.vcpus.254") && last("status.devices.30.error"));
    assert!(last("status.blockers.96.device"));
    println!("{} bytes", reply.len());
}

/// The client gets the answers in the order of its requests, and there is no limit for the
/// thread that asks the VM.
#[test]
fn the_next_request_waits_for_the_answer_of_the_vm() {
    let mut pair = Pair::new();
    pair.send(
        &[
            terminated(STATUS),
            terminated(INFO),
            terminated(CAPABILITIES),
        ]
        .concat(),
    );
    assert_eq!(pair.connection.take_question(), None);
    assert_eq!(pair.work(), Ok(Next::Answered));
    assert_eq!(
        pair.connection.take_question(),
        Some(asked(Question::Status))
    );
    assert_eq!(pair.connection.take_question(), None);
    assert_eq!(pair.at(3_600_000 * MS).work(), Ok(Next::Answered));
    assert_eq!(pair.received(), b"");

    let (now, limits) = (pair.now, Limits::DEFAULT);
    pair.connection.reply(b"it runs\0".into(), &limits, now);
    assert_eq!(pair.work(), Ok(Next::Answered));
    assert_eq!(pair.received(), [b"it runs\0", &reply(INFO)[..]].concat());
    let question = pair.connection.take_question();
    assert_eq!(question, Some(asked(Question::Capabilities)));
    // The time for the client begins with the answer.
    pair.at(3_600_000 * MS);
    pair.shrink_buffer();
    let now = pair.now;
    pair.connection.reply(vec![1; MESSAGE_SIZE], &limits, now);
    assert_eq!(pair.work(), Ok(Next::Writable(now + limits.reply)));
}

/// A client that asks the VM does not stop the others.
#[test]
fn the_others_do_not_wait_for_the_vm() {
    let (go, wait) = mpsc::channel::<()>();
    let operator = Fake::new(move || {
        wait.recv().unwrap();
        status(Vm::Created(running()))
    });
    let server = Running::with_operator(0, Limits::DEFAULT, answer, operator);
    let mut waiting: Vec<_> = (0..3).map(|_| server.connect()).collect();
    for client in &mut waiting {
        client.write_all(&terminated(STATUS)).unwrap();
    }
    // This one does not wait for its answer.
    let gone = server.connect();
    (&gone).write_all(&terminated(STATUS)).unwrap();
    drop(gone);
    for _ in 0..10 {
        let info = call(&mut server.connect(), INFO).unwrap();
        assert_eq!(info, Some(reply(INFO)));
    }
    (0..5).for_each(|_| go.send(()).unwrap());
    let expected = answer_question(Question::Status, "00ff", &status(Vm::Created(running())));
    let expected = expected.unwrap();
    for client in &mut waiting {
        let mut received = vec![0; expected.len()];
        client.read_exact(&mut received).unwrap();
        assert!(received == expected);
    }
    let last = call(&mut server.connect(), CAPABILITIES).unwrap().unwrap();
    assert_eq!(read(&last).0, None);
}

/// Only the request that has met the defect fails.
#[test]
fn a_panic_while_the_vm_is_asked_is_an_error() {
    let (sender, statuses) = mpsc::channel::<Option<Status>>();
    let operator = Fake::new(move || statuses.recv().unwrap().expect("as the test wants"));
    let server = Running::with_operator(0, Limits::DEFAULT, answer, operator);
    let mut client = server.connect();
    // The state is not known yet, so there is no correct error.
    sender.send(None).unwrap();
    assert!(!matches!(call(&mut client, STATUS), Ok(Some(_))));

    let mut client = server.connect();
    sender.send(Some(status(Vm::Created(running())))).unwrap();
    let reply = call(&mut client, STATUS).unwrap().unwrap();
    assert_eq!(read(&reply).0, None);
    sender.send(None).unwrap();
    let reply = call(&mut client, STATUS).unwrap().unwrap();
    let (error, parameters) = read(&reply);
    assert_eq!(error, Some(format!("{VM}.Internal")));
    check(fields("error", "Internal"), Some(&parameters));
    assert_eq!(at(&parameters, "summary.state"), Some(&text("running")));
    sender.send(Some(status(Vm::Creating))).unwrap();
    let reply = call(&mut client, STATUS).unwrap().unwrap();
    assert_eq!(read(&reply).0, None);
    assert!(server.failure.try_recv().is_err());
}

const TERMINATE: &str = r#"{"method":"io.github.tjst-t.tivisor.vm0.Terminate"}"#;

const END: Question = Question::Terminate {
    unchanged_since: None,
};

/// `TERMINATE` with these further members.
fn terminate(more: &str) -> String {
    TERMINATE.replace('}', &format!(",{more}}}"))
}

#[test]
fn a_request_to_end_is_checked_before_it_is_done() {
    let ask = |request: &str, descriptors| answer(request.as_bytes(), descriptors);
    let plain = asked(END);
    assert_eq!(ask(TERMINATE, 0), Answer::Ask(plain.clone()));
    for (parameters, instance, unchanged_since) in [
        ("{}", None, None),
        (r#"{"instance":null,"unchanged_since":null}"#, None, None),
        (r#"{"instance":""}"#, Some(String::new()), None),
        (r#"{"instance":"00fe"}"#, Some("00fe".into()), None),
        (
            r#"{"instance":"00fe","unchanged_since":"job-3"}"#,
            Some("00fe".into()),
            Some(3),
        ),
        // There is no such job. It must not mean the same as without one.
        (r#"{"unchanged_since":""}"#, None, Some(0)),
    ] {
        for descriptors in [0, 1] {
            for wants_reply in [false, true] {
                let more = format!(r#""parameters":{parameters},"oneway":{}"#, !wants_reply);
                let expected = Asked {
                    question: Question::Terminate { unchanged_since },
                    instance: instance.clone(),
                    request_id: None,
                    descriptors,
                    wants_reply,
                    has_room: true,
                };
                let request = terminate(&more);
                assert_eq!(ask(&request, descriptors), Answer::Ask(expected));
            }
        }
    }
    for (wrong, name) in [
        (r#"{"instance":1}"#, "instance"),
        (r#"{"unchanged_since":3}"#, "unchanged_since"),
        (r#"{"force":true}"#, "force"),
    ] {
        let request = terminate(&format!(r#""parameters":{wrong}"#));
        let Answer::Reply(reply) = ask(&request, 0) else {
            panic!("{wrong}");
        };
        let error = Some("org.varlink.service.InvalidParameter".into());
        assert_eq!(
            parse(&reply),
            (error, vec![("parameter".into(), text(name))])
        );
        // Nothing is done, although nobody learns that.
        let request = request.replacen('{', r#"{"oneway":true,"#, 1);
        assert_eq!(ask(&request, 0), Answer::Nothing);
    }

    for (instance, descriptors, expected) in [
        (None, 0, None),
        (Some("00ff"), 0, None),
        (Some("00ff"), 1, Some("DescriptorRejected")),
        (None, 1, Some("DescriptorRejected")),
        (Some("00FF"), 0, Some("OtherInstance")),
        (Some(""), 0, Some("OtherInstance")),
        // The order of 6.4.
        (Some("00fe"), 1, Some("OtherInstance")),
    ] {
        let count = Arc::new(AtomicUsize::new(0));
        let for_end = Arc::clone(&count);
        let operator = Fake::with_terminate(
            || status(Vm::Created(running())),
            move || {
                for_end.fetch_add(1, Ordering::SeqCst);
            },
        );
        let asked = Asked {
            instance: instance.map(str::to_owned),
            descriptors,
            ..plain.clone()
        };
        let Reply::Send(reply) = decide(operator, &asked) else {
            panic!("{asked:?}");
        };
        let expected = expected.map(|name| format!("{VM}.{name}"));
        assert_eq!(read(&reply).0, expected, "{asked:?}");
        let is_done = expected.is_none();
        assert_eq!(count.load(Ordering::SeqCst), usize::from(is_done));
    }
}

/// What the thread for the requests answers to the only one.
pub(super) fn decide(operator: Fake, asked: &Asked) -> Reply {
    match Answering::new(Arc::new(operator)).answer(asked) {
        control::Next::Reply(reply) => reply,
        control::Next::Operate(_) => panic!("{asked:?}"),
    }
}

/// A server whose VM counts how often it was ended.
fn terminating() -> (Running, Arc<AtomicUsize>) {
    let count = Arc::new(AtomicUsize::new(0));
    let [for_status, for_end] = [0; 2].map(|_| Arc::clone(&count));
    let status = move || {
        let is_ending = for_status.load(Ordering::SeqCst) > 0;
        status(Vm::Created(MachineStatus {
            activity: is_ending.then_some(Activity::Ending),
            ..running()
        }))
    };
    let operator = Fake::with_terminate(status, move || {
        for_end.fetch_add(1, Ordering::SeqCst);
    });
    let server = Running::with_operator(0, Limits::DEFAULT, answer, operator);
    (server, count)
}

#[test]
fn only_the_right_process_is_ended_and_the_reply_tells_it() {
    let (server, count) = terminating();
    let mut client = server.connect();
    let other = terminate(r#""parameters":{"instance":"00fe"}"#);
    let reply = call(&mut client, &other).unwrap().unwrap();
    let (error, parameters) = read(&reply);
    assert_eq!(error, Some(format!("{VM}.OtherInstance")));
    assert_eq!(at(&parameters, "instance"), Some(&text("00ff")));
    assert_eq!(at(&parameters, "summary.activity"), None);
    assert_eq!(count.load(Ordering::SeqCst), 0);
    for (request, expected) in [
        (TERMINATE.into(), 1),
        (terminate(r#""parameters":{"instance":"00ff"}"#), 2),
    ] {
        let reply = call(&mut client, &request).unwrap().unwrap();
        let (error, parameters) = read(&reply);
        assert_eq!(error, None);
        let activity = at(&parameters, "summary.activity");
        assert_eq!(activity, Some(&text("ending")));
        assert_eq!(count.load(Ordering::SeqCst), expected);
    }
}

/// It is done once, and the next reply belongs to the next request.
#[test]
fn the_vm_can_be_ended_without_a_reply() {
    let (server, count) = terminating();
    let mut client = server.connect();
    let requests = [
        terminated(&terminate(r#""oneway":true"#)),
        terminated(&terminate(
            r#""oneway":true,"parameters":{"instance":"00fe"}"#,
        )),
        terminated(CAPABILITIES),
    ];
    client.write_all(&requests.concat()).unwrap();
    let expected = answer_question(
        Question::Capabilities,
        "00ff",
        &status(Vm::Created(running())),
    )
    .unwrap();
    let mut reply = vec![0; expected.len()];
    client.read_exact(&mut reply).unwrap();
    assert!(reply == expected);
    assert_eq!(count.load(Ordering::SeqCst), 1);
}

/// The process ends after that, so the reply would be lost.
#[test]
fn the_end_can_wait_for_the_last_replies() {
    let (go, wait) = mpsc::channel::<()>();
    let (asked, is_asked) = mpsc::channel();
    let ask = move || {
        asked.send(()).unwrap();
        wait.recv().unwrap();
        status(Vm::Created(running()))
    };
    let operator = Fake::with_terminate(ask, || {});
    let mut server = Running::with_operator(0, Limits::DEFAULT, answer, operator);
    let replies = server.server.as_ref().unwrap().replies();
    // Nobody waits for a reply.
    let start = Instant::now();
    let mut idle = server.connect();
    assert_eq!(call(&mut idle, INFO).unwrap(), Some(reply(INFO)));
    replies.finish(TIMEOUT);

    let mut waiting = server.connect();
    waiting.write_all(&terminated(STATUS).repeat(2)).unwrap();
    is_asked.recv_timeout(TIMEOUT).unwrap();
    // The VM does not answer in time.
    let before = Instant::now();
    replies.finish(20 * MS);
    assert!(before.elapsed() >= 20 * MS);
    // The others can still ask.
    assert_eq!(call(&mut idle, INFO).unwrap(), Some(reply(INFO)));

    let expected = answer_question(Question::Status, "00ff", &status(Vm::Created(running())));
    let expected = expected.unwrap();
    let is_sent = replies.when_sent();
    // After the reply to another request, the server knows for which ones somebody waits.
    assert_eq!(call(&mut idle, INFO).unwrap(), Some(reply(INFO)));
    assert_eq!(is_sent.try_recv(), Err(TryRecvError::Empty));
    go.send(()).unwrap();
    // The second request of this client has begun after that, and nobody waits for it.
    assert_eq!(
        is_sent.recv_timeout(TIMEOUT),
        Err(RecvTimeoutError::Disconnected)
    );
    waiting.set_nonblocking(true).unwrap();
    let mut received = vec![0; expected.len()];
    waiting.read_exact(&mut received).unwrap();
    assert!(received == expected);
    assert_eq!(
        waiting.read(&mut [0]).unwrap_err().kind(),
        ErrorKind::WouldBlock
    );

    is_asked.recv_timeout(TIMEOUT).unwrap();
    go.send(()).unwrap();
    // Nobody waits for the second one either if the client wants no replies.
    let mut quiet = server.connect();
    let oneway = format!(r#"{{"method":"{VM}.Terminate","oneway":true}}"#);
    quiet.write_all(&terminated(&oneway).repeat(2)).unwrap();
    is_asked.recv_timeout(TIMEOUT).unwrap();
    let is_sent = replies.when_sent();
    assert_eq!(call(&mut idle, INFO).unwrap(), Some(reply(INFO)));
    assert_eq!(is_sent.try_recv(), Err(TryRecvError::Empty));
    go.send(()).unwrap();
    is_asked.recv_timeout(TIMEOUT).unwrap();
    assert_eq!(
        is_sent.recv_timeout(TIMEOUT),
        Err(RecvTimeoutError::Disconnected)
    );
    assert!(start.elapsed() < TIMEOUT);

    // The server ends, so there will be no reply. This does not wait for one.
    server.server = None;
    replies.finish(TIMEOUT);
    replies.finish(TIMEOUT);
    assert!(start.elapsed() < TIMEOUT);
    go.send(()).unwrap();
}
