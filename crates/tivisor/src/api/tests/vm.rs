//! The methods of the interface of the VM, with a VM that only the test knows.

use super::*;
use crate::api::request::{Question, answer_question};
use crate::api::{Operator, Status, Vm};
use crate::control::{ResetReason, VcpuThread};
use crate::devices::Health;
use crate::isolation::{Files, IsolationStatus, SystemCalls};
use crate::json::Object;
use crate::machine::{Activity, MachineStatus, ResetStatistics, VmState};

const VM: &str = "io.github.tjst-t.tivisor.vm0";
const STATUS: &str = r#"{"method":"io.github.tjst-t.tivisor.vm0.GetStatus"}"#;
const CAPABILITIES: &str = r#"{"method":"io.github.tjst-t.tivisor.vm0.GetCapabilities"}"#;

/// Calls the closure for each status.
pub(super) struct Fake(Box<dyn Fn() -> Status + Send>);

impl Fake {
    pub(super) fn new(status: impl Fn() -> Status + Send + 'static) -> Self {
        Self(Box::new(status))
    }
}

impl Operator for Fake {
    fn instance(&self) -> &str {
        "00ff"
    }

    fn status(&self) -> Status {
        (self.0)()
    }
}

pub(super) fn running() -> MachineStatus {
    MachineStatus {
        state: VmState::Running,
        has_started: true,
        activity: None,
        boot: 0,
        vcpus: vec![VcpuThread {
            vcpu: 0,
            thread: 77,
        }],
        devices: vec![(1, Health::Works)],
        resets: ResetStatistics::default(),
        error: None,
    }
}

pub(super) fn status(vm: Vm) -> Status {
    Status {
        sequence: 5,
        vm,
        is_shutting_down: false,
        ram: 64 << 20,
        names: vec![(1, "rng/rng0".into())],
        isolation: IsolationStatus {
            system_calls: SystemCalls::Restricted,
            files: Files::Restricted,
        },
    }
}

/// The largest one that is possible, with texts that need as much room as they can.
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
            .map(|slot| (slot, Health::Failed(text.clone())))
            .collect(),
        resets: ResetStatistics {
            count: u64::MAX,
            last: Some(ResetReason::TripleFault),
            last_triple_fault: Some(text.clone()),
        },
        error: Some(text.clone()),
        ..running()
    };
    Status {
        sequence: u64::MAX,
        ram: u64::MAX,
        names: (1..32)
            .map(|slot| (slot, format!("disks/disk{slot}")))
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
fn read(reply: &[u8]) -> (Option<String>, Value) {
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
fn at<'a>(value: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('.').try_fold(value, |value, name| match value {
        Value::Object(object) => {
            let mut members = object.members().iter();
            members.find(|(n, _)| n == name).map(|(_, value)| value)
        }
        Value::Array(values) => values.get(name.parse::<usize>().unwrap()),
        _ => None,
    })
}

fn text(text: &str) -> Value {
    Value::String(text.into())
}

/// Checks a value against a type of the definition.
fn check(kind: &str, value: Option<&Value>) {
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
fn fields(keyword: &str, name: &str) -> &'static str {
    let start = DEFINITION.find(&format!("\n{keyword} {name}")).unwrap();
    let line = DEFINITION[start + 1..].lines().next().unwrap();
    &line[line.rfind('(').unwrap()..]
}

#[test]
fn the_replies_are_as_defined() {
    let creating = status(Vm::Creating);
    let all = [
        creating.clone(),
        status(Vm::NotCreated("why".into())),
        status(Vm::Created(running())),
        largest(),
    ];
    for status in &all {
        check(
            fields("method", "GetStatus"),
            Some(&parameters(Question::Status, status)),
        );
        let reply = answer_question(Question::ExtraDescriptors, "00ff", status).unwrap();
        let (error, parameters) = read(&reply);
        assert_eq!(error, Some(format!("{VM}.DescriptorRejected")));
        check(fields("error", "DescriptorRejected"), Some(&parameters));
        assert_eq!(at(&parameters, "reason"), Some(&text("extra")));
        assert_eq!(at(&parameters, "retry"), Some(&text("never")));
    }
    let capabilities = parameters(Question::Capabilities, &creating);
    check(fields("method", "GetCapabilities"), Some(&capabilities));
    assert_eq!(at(&capabilities, "instance"), Some(&text("00ff")));
}

/// `GetCapabilities` has exactly those methods of the definition that can be used.
#[test]
fn the_features_are_the_methods_that_work() {
    let capabilities = parameters(Question::Capabilities, &status(Vm::Creating));
    let methods = DEFINITION.lines().filter_map(|line| {
        let (name, _) = line.strip_prefix("method ")?.split_once('(')?;
        let request = format!(r#"{{"method":"{VM}.{name}"}}"#);
        match answer(request.as_bytes(), false) {
            Answer::Ask(_) => Some(text(name)),
            Answer::Reply(reply) => {
                let error = Some("org.varlink.service.MethodNotImplemented".into());
                assert_eq!(parse(&reply).0, error, "{name}");
                None
            }
            answer => panic!("{name}: {answer:?}"),
        }
    });
    let methods = Value::Array(methods.collect());
    assert_eq!(at(&capabilities, "features"), Some(&methods));
}

#[test]
fn a_request_is_checked_before_the_vm_is_asked() {
    let ask = |request: &str, has_descriptors| answer(request.as_bytes(), has_descriptors);
    assert_eq!(ask(STATUS, false), Answer::Ask(Question::Status));
    let expected = Answer::Ask(Question::Capabilities);
    assert_eq!(ask(CAPABILITIES, false), expected);
    let more = STATUS.replace('}', r#","more":true,"parameters":{}}"#);
    assert_eq!(ask(&more, false), Answer::Ask(Question::Status));
    assert_eq!(ask(STATUS, true), Answer::Ask(Question::ExtraDescriptors));
    let oneway = STATUS.replace('}', r#","oneway":true}"#);
    for has_descriptors in [false, true] {
        assert_eq!(ask(&oneway, has_descriptors), Answer::Nothing);
        for wrong in [r#","parameters":{"a":null}}"#, r#","a":1}"#] {
            let Answer::Reply(reply) = ask(&STATUS.replace('}', wrong), has_descriptors) else {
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

/// The names of the definition for everything that a VM can be doing (6.1).
#[test]
fn every_state_has_its_name() {
    let machine = |state, activity| MachineStatus {
        state,
        activity,
        ..running()
    };
    let starting = |state| MachineStatus {
        has_started: false,
        ..machine(state, None)
    };
    for (vm, state, activity) in [
        (Vm::Creating, "creating", None),
        (Vm::NotCreated("why".into()), "ended", None),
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
        }
    }
}

#[test]
fn the_status_has_the_details() {
    let vm = MachineStatus {
        boot: 3,
        devices: vec![
            (0, Health::Works),
            (1, Health::Works),
            (2, Health::Failed("broken".into())),
            (31, Health::Waits("full".into())),
        ],
        resets: ResetStatistics {
            count: 3,
            last: Some(ResetReason::TripleFault),
            last_triple_fault: Some("vCPU 0:\n  rip  1".into()),
        },
        error: Some("no\n  more".into()),
        ..running()
    };
    let mut status = status(Vm::Created(vm));
    status.names.push((2, "disks/disk0".into()));
    status.names.push((31, "nics/nic0".into()));
    // This one does not exist now.
    status.names.push((3, "disks/disk1".into()));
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
        ("resets.count", Some(Value::Integer(3))),
        ("resets.last_reason", Some(text("triple_fault"))),
        ("resets.last_triple_fault", Some(text("vCPU 0: rip 1"))),
        ("error", Some(text("no more"))),
    ] {
        let path = format!("status.{path}");
        assert_eq!(at(&parameters, &path), expected.as_ref(), "{path}");
    }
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
    assert_eq!(pair.connection.take_question(), Some(Question::Status));
    assert_eq!(pair.connection.take_question(), None);
    assert_eq!(pair.at(3_600_000 * MS).work(), Ok(Next::Answered));
    assert_eq!(pair.received(), b"");

    let (now, limits) = (pair.now, Limits::DEFAULT);
    pair.connection.reply(b"it runs\0".into(), &limits, now);
    assert_eq!(pair.work(), Ok(Next::Answered));
    assert_eq!(pair.received(), [b"it runs\0", &reply(INFO)[..]].concat());
    let question = pair.connection.take_question();
    assert_eq!(question, Some(Question::Capabilities));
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
