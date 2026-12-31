//! `Pause`, `Resume`, `PressPowerButton` and `Reset`, with a VM that only the test knows. What the
//! real one does is tested together with the commands of `tivisor`.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use super::vm::{VM, asked, at, check, fields, read, running, status, text};
use super::*;
use crate::api::control::{Answering, Next, Reply};
use crate::api::request::{Asked, Question, TIMEOUT as DEFAULT_TIMEOUT};
use crate::api::status::Summary;
use crate::api::{Console, Jobs, Status, Vm};
use crate::device_names::DeviceNames;
use crate::machine::{
    Activity, ChangedSinceSave, LateAnswer, MachineStatus, OperationError, PauseReasons,
    PowerButtonError, VmState,
};
use crate::save::{Progress, SaveError, SaveFiles, SaveTimes, Saved, SavedMoment};
use crate::saved::SavedId;
use crate::serial::SerialInput;

const PAUSE: Question = Question::Pause {
    timeout: DEFAULT_TIMEOUT,
};
const RESUME: Question = resume(PauseReasons::OPERATOR, DEFAULT_TIMEOUT);
const BUTTON: Question = Question::PressPowerButton;
const RESET: Question = Question::Reset;
const OPERATIONS: [Question; 4] = [PAUSE, RESUME, BUTTON, RESET];

const fn resume(reasons: PauseReasons, timeout: Duration) -> Question {
    Question::Resume { reasons, timeout }
}

fn name(question: Question) -> &'static str {
    match question {
        Question::Pause { .. } => "Pause",
        Question::Resume { .. } => "Resume",
        BUTTON => "PressPowerButton",
        RESET => "Reset",
        // The reply is a job too.
        Question::Save { .. } | Question::ChangeDevice { .. } => "Save",
        Question::GetJob { .. } => "GetJob",
        Question::CancelJob { .. } => "CancelJob",
        Question::ListJobs => "ListJobs",
        Question::Terminate { .. } => "Terminate",
        question => panic!("{question:?}"),
    }
}

type Act<T, E> = Mutex<Box<dyn FnMut(&mut Status) -> Result<T, E> + Send>>;

pub(super) type Save =
    Box<dyn FnMut(&SaveFiles<'_>, &dyn Fn() -> bool, &Progress) -> Result<Saved, SaveError> + Send>;

/// What a save without any problem tells.
pub(super) fn saved() -> Saved {
    Saved {
        id: SavedId([7; 16]),
        moment: SavedMoment::default(),
        discarded_smis: Vec::new(),
        discarded_shadows: Vec::new(),
        corrected_inputs: 0,
        had_common_clock: true,
        clock_error: Duration::ZERO,
        disks_not_flushed: Vec::new(),
        disks_partly_recorded: Vec::new(),
        times: SaveTimes::default(),
    }
}

/// A VM that does what the test wants.
pub(super) struct Model {
    pub(super) status: Arc<Mutex<Status>>,
    pub(super) events: Events,
    /// At first those of the status.
    pub(super) names: DeviceNames,
    console: Console,
    operate: Act<(), OperationError>,
    button: Act<(), PowerButtonError>,
    reset: Act<u64, OperationError>,
    pub(super) save: Mutex<Save>,
    pub(super) jobs: Jobs,
    /// Called once, when somebody next wants the jobs.
    pub(super) before_jobs: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// The last save, if the VM has not continued since then.
    pub(super) unchanged_since: Mutex<Option<SavedMoment>>,
    /// The condition of each successful request to end the VM.
    pub(super) ends: Mutex<Vec<Option<SavedMoment>>>,
    /// How often each function was called.
    calls: Mutex<BTreeMap<&'static str, u32>>,
    timeouts: Mutex<Vec<Duration>>,
    /// Those of each resume.
    reasons: Mutex<Vec<PauseReasons>>,
}

impl Model {
    /// Everything that is asked for succeeds, but changes nothing.
    pub(super) fn new(status: Status) -> Self {
        let events = Events::default();
        let names = DeviceNames::default();
        for (slot, device) in &status.names {
            names.add(*slot, &*device.id);
        }
        Self {
            names,
            status: Arc::new(Mutex::new(status)),
            events: events.clone(),
            console: Console::new(SerialInput::new()),
            operate: Mutex::new(Box::new(|_| Ok(()))),
            button: Mutex::new(Box::new(|_| Ok(()))),
            reset: Mutex::new(Box::new(|_| Ok(7))),
            save: Mutex::new(Box::new(|_, _, _| Ok(saved()))),
            jobs: Jobs::new(events.clone()),
            before_jobs: Mutex::default(),
            unchanged_since: Mutex::default(),
            ends: Mutex::default(),
            calls: Mutex::default(),
            timeouts: Mutex::default(),
            reasons: Mutex::default(),
        }
    }

    fn call<T, E>(&self, name: &'static str, act: &Act<T, E>) -> Result<T, E> {
        *self.calls.lock().unwrap().entry(name).or_default() += 1;
        let mut act = act.lock().unwrap_or_else(|e| e.into_inner());
        // Without the lock, so that others can ask for the status meanwhile.
        let mut status = self.status();
        let before = status.clone();
        let result = act(&mut status);
        if status != before {
            *self.status.lock().unwrap() = status;
        }
        result
    }

    /// Those of all calls that have one.
    pub(super) fn timeouts(&self) -> std::sync::MutexGuard<'_, Vec<Duration>> {
        self.timeouts.lock().unwrap()
    }

    fn calls(&self) -> u32 {
        self.calls.lock().unwrap().values().sum()
    }
}

impl Operator for Model {
    fn instance(&self) -> &str {
        "00ff"
    }
    fn requires_instance(&self) -> bool {
        false
    }
    fn status(&self) -> Status {
        self.status.lock().unwrap().clone()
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
        self.timeouts.lock().unwrap().push(timeout);
        self.call("Pause", &self.operate)
    }
    fn resume(&self, reasons: PauseReasons, timeout: Duration) -> Result<(), OperationError> {
        self.reasons.lock().unwrap().push(reasons);
        self.timeouts.lock().unwrap().push(timeout);
        self.call("Resume", &self.operate)
    }
    fn jobs(&self) -> &Jobs {
        let act = self.before_jobs.lock().unwrap().take();
        if let Some(act) = act {
            act();
        }
        &self.jobs
    }
    fn save(
        &self,
        files: &SaveFiles<'_>,
        timeout: Duration,
        canceled: &dyn Fn() -> bool,
        progress: &Progress,
    ) -> Result<Saved, SaveError> {
        self.timeouts.lock().unwrap().push(timeout);
        *self.calls.lock().unwrap().entry("Save").or_default() += 1;
        let mut save = self.save.lock().unwrap_or_else(|e| e.into_inner());
        save(files, canceled, progress)
    }
    fn press_power_button(&self) -> Result<(), PowerButtonError> {
        self.call("PressPowerButton", &self.button)
    }
    fn reset(&self) -> Result<u64, OperationError> {
        self.call("Reset", &self.reset)
    }
    fn is_unchanged_since(&self, moment: SavedMoment) -> bool {
        *self.unchanged_since.lock().unwrap() == Some(moment)
    }
    fn terminate(&self, unchanged_since: Option<SavedMoment>) -> Result<(), ChangedSinceSave> {
        if unchanged_since.is_some_and(|moment| !self.is_unchanged_since(moment)) {
            return Err(ChangedSinceSave);
        }
        self.ends.lock().unwrap().push(unchanged_since);
        Ok(())
    }
}

pub(super) fn machine(state: VmState, activity: Option<Activity>) -> Status {
    let reasons = match state {
        VmState::Paused => PauseReasons::OPERATOR,
        _ => PauseReasons::default(),
    };
    paused_by(reasons, state, activity)
}

pub(super) fn paused_by(
    pause_reasons: PauseReasons,
    state: VmState,
    activity: Option<Activity>,
) -> Status {
    status(Vm::Created(MachineStatus {
        state,
        pause_reasons,
        activity,
        ..running()
    }))
}

/// What the thread for the operations does, without descriptors.
fn operate(answering: &Answering, asked: &Asked, before: &Summary) -> Reply {
    let mut replies = Vec::new();
    answering.operate(asked, Vec::new(), before, &mut |reply| replies.push(reply));
    assert_eq!(replies.len(), 1);
    replies.remove(0)
}

/// Does everything of a request on this thread.
pub(super) fn ask(answering: &Answering, asked: &Asked) -> Vec<u8> {
    let reply = match answering.answer(asked) {
        Next::Reply(reply) => reply,
        Next::Operate(before) => operate(answering, asked, &before),
    };
    match reply {
        Reply::Send(reply) => reply,
        _ => panic!("{asked:?}: there is no reply"),
    }
}

/// The error of the reply without the interface. Also checks it against the definition.
#[track_caller]
pub(super) fn error_of(question: Question, reply: &[u8]) -> Option<String> {
    let (error, parameters) = read(reply);
    let Some(error) = error else {
        check(fields("method", name(question)), Some(&parameters));
        return None;
    };
    let error = error.strip_prefix(&format!("{VM}.")).unwrap();
    check(fields("error", error), Some(&parameters));
    let retry = match error {
        "NotAllowed" | "Busy" | "TooManyRequests" => "after_change",
        // It depends on the reasons.
        "OperationBlocked" => match at(&parameters, "blockers.0.kind") {
            Some(Value::String(kind)) if kind == "configuration" => "never",
            _ => "after_change",
        },
        "TimedOut" | "GuestNotReady" | "RequestInProgress" => "now",
        _ => "never",
    };
    assert_eq!(at(&parameters, "retry"), Some(&text(retry)), "{error}");
    let details = [
        "operation",
        "parameter",
        "reason",
        "waiting_for",
        "blockers.0.code",
    ]
    .map(|name| at(&parameters, name));
    let details = details.into_iter().flatten().map(|value| match value {
        Value::String(value) => format!(" {value}"),
        value => panic!("{value:?}"),
    });
    Some(format!("{error}{}", details.collect::<String>()))
}

const OK: Option<&str> = None;
const NOT_ALLOWED: Option<&str> = Some("NotAllowed");
const ENDING: Option<&str> = Some("Ending");
const PAUSING: Option<&str> = Some("Busy pause");
const RESUMING: Option<&str> = Some("Busy resume");
const SAVING: Option<&str> = Some("Busy save");
const RESETTING: Option<&str> = Some("GuestNotReady resetting");

/// The table of 6.2 for everything that a VM can be doing, also for two things at once. The order
/// of the results is that of [`OPERATIONS`].
#[test]
fn each_state_allows_the_operations_of_the_table() {
    use VmState::{Ended, Failed, NotStarted, Paused, Prepared, Running};
    let starting = |state| {
        status(Vm::Created(MachineStatus {
            state,
            has_started: false,
            ..running()
        }))
    };
    let shutting_down = |status| Status {
        is_shutting_down: true,
        ..status
    };
    let over = |status| Status {
        is_over: true,
        ..status
    };
    let failing = |status| Status {
        error: Some("a defect".into()),
        ..status
    };
    let nothing = [NOT_ALLOWED; 4];
    let ending = [ENDING; 4];
    let paused = [NOT_ALLOWED, OK, OK, OK];
    let runs = [OK, NOT_ALLOWED, OK, OK];
    let (pausing, resuming) = (Some(Activity::Pausing), Some(Activity::Resuming));
    let (resetting, saving) = (Some(Activity::Resetting), Some(Activity::Saving));
    let is_ending = Some(Activity::Ending);
    let both = PauseReasons {
        operator: true,
        disk_error: true,
    };
    let table = [
        ("creating", status(Vm::Creating), nothing),
        ("created", starting(NotStarted), nothing),
        ("starting", starting(Running), nothing),
        ("starting and paused", starting(Paused), nothing),
        (
            "prepared",
            machine(Prepared, None),
            [NOT_ALLOWED, OK, NOT_ALLOWED, NOT_ALLOWED],
        ),
        (
            "prepared, and continues",
            machine(Prepared, resuming),
            [RESUMING, RESUMING, NOT_ALLOWED, NOT_ALLOWED],
        ),
        ("running", machine(Running, None), runs),
        ("paused", machine(Paused, None), paused),
        (
            "paused by a disk",
            paused_by(PauseReasons::DISK_ERROR, Paused, None),
            [OK, NOT_ALLOWED, OK, OK],
        ),
        ("paused by both", paused_by(both, Paused, None), paused),
        (
            "paused by a disk, and also by the operator soon",
            paused_by(PauseReasons::DISK_ERROR, Paused, pausing),
            [PAUSING, PAUSING, OK, OK],
        ),
        (
            "resetting",
            machine(Running, resetting),
            [OK, NOT_ALLOWED, RESETTING, OK],
        ),
        (
            "resetting, paused",
            machine(Paused, resetting),
            [NOT_ALLOWED, OK, RESETTING, OK],
        ),
        (
            "pausing",
            machine(Running, pausing),
            [PAUSING, PAUSING, OK, OK],
        ),
        (
            "resuming",
            machine(Paused, resuming),
            [RESUMING, RESUMING, OK, OK],
        ),
        (
            "saving, running",
            machine(Running, saving),
            [SAVING, SAVING, SAVING, OK],
        ),
        (
            "saving, paused",
            machine(Paused, saving),
            [SAVING, SAVING, SAVING, OK],
        ),
        (
            "shutting down",
            shutting_down(machine(Running, None)),
            ending,
        ),
        (
            "shutting down, pausing",
            shutting_down(machine(Running, pausing)),
            ending,
        ),
        (
            "shutting down, resetting",
            shutting_down(machine(Running, resetting)),
            ending,
        ),
        (
            "shutting down, paused",
            shutting_down(machine(Paused, None)),
            ending,
        ),
        (
            "shutting down, failed",
            shutting_down(machine(Failed, None)),
            ending,
        ),
        ("ending", machine(Running, is_ending), ending),
        ("ending, paused", machine(Paused, is_ending), ending),
        ("ending, prepared", machine(Prepared, is_ending), ending),
        ("ending, failed", machine(Failed, is_ending), ending),
        (
            "ending because of the process",
            failing(machine(Running, pausing)),
            ending,
        ),
        (
            "failed",
            machine(Failed, None),
            [NOT_ALLOWED, NOT_ALLOWED, NOT_ALLOWED, OK],
        ),
        (
            "failed while it was paused",
            machine(Failed, pausing),
            [NOT_ALLOWED, NOT_ALLOWED, NOT_ALLOWED, OK],
        ),
        ("ended", machine(Ended, None), nothing),
        (
            "ended after a signal",
            shutting_down(machine(Ended, None)),
            nothing,
        ),
        ("over", over(machine(Running, None)), nothing),
        ("over without a VM", over(status(Vm::Creating)), nothing),
    ];
    for (case, now, expected) in table {
        for (question, expected) in OPERATIONS.into_iter().zip(expected) {
            let model = Arc::new(Model::new(now.clone()));
            let answering = Answering::new(Arc::clone(&model) as _);
            let reply = ask(&answering, &asked(question));
            let error = error_of(question, &reply);
            assert_eq!(error.as_deref(), expected, "{case}, {question:?}");
            // Nothing was done if there is an error.
            assert_eq!(
                model.calls(),
                u32::from(expected.is_none()),
                "{case}, {question:?}"
            );
            if let Some(count) = model.calls.lock().unwrap().get(name(question)) {
                assert_eq!(*count, 1);
            }
            if question == RESET && error.is_none() {
                assert_eq!(at(&read(&reply).1, "boot"), Some(&Value::Integer(7)));
            }
        }
        for question in [Question::Capabilities, Question::Status] {
            let answering = Answering::new(Arc::new(Model::new(now.clone())));
            let reply = ask(&answering, &asked(question));
            assert_eq!(read(&reply).0, None, "{case}, {question:?}");
        }
    }
}

/// The other thread has not begun yet, or the VM shows something more important.
#[test]
fn an_operation_is_in_progress_as_soon_as_it_is_accepted() {
    for (first, state, expected) in [
        (PAUSE, VmState::Running, PAUSING),
        (RESUME, VmState::Paused, RESUMING),
    ] {
        for activity in [None, Some(Activity::Resetting)] {
            let model = Arc::new(Model::new(machine(state, activity)));
            let answering = Answering::new(Arc::clone(&model) as _);
            let Next::Operate(before) = answering.answer(&asked(first)) else {
                panic!("{first:?}");
            };
            for second in [PAUSE, RESUME] {
                let reply = ask(&answering, &asked(second));
                assert_eq!(error_of(second, &reply).as_deref(), expected);
            }
            // The others do not wait.
            let reply = ask(&answering, &asked(RESET));
            assert_eq!(error_of(RESET, &reply), None);
            let reply = ask(&answering, &asked(BUTTON));
            let button = activity.map_or(OK, |_| RESETTING);
            assert_eq!(error_of(BUTTON, &reply).as_deref(), button);
            assert!(matches!(
                operate(&answering, &asked(first), &before),
                Reply::Send(_)
            ));
            // The model has not changed.
            let reply = ask(&answering, &asked(first));
            assert_eq!(error_of(first, &reply), None);
        }
    }
}

/// The state changes after the decision, so the VM refuses what was possible before.
#[test]
fn a_change_after_the_decision_has_the_error_of_the_new_state() {
    use VmState::{Ended, Failed, Paused, Prepared, Running};
    let failed = |status: Status| match status.vm {
        Vm::Created(vm) => Status {
            vm: Vm::Created(MachineStatus {
                error: Some("why".into()),
                ..vm
            }),
            ..status
        },
        Vm::Creating => panic!("there is a VM"),
    };
    let shutting_down = |state| Status {
        is_shutting_down: true,
        ..machine(state, None)
    };
    let is_ending = Some(Activity::Ending);
    type Late = OperationError;
    for (question, before, error, after, expected) in [
        (
            PAUSE,
            Running,
            Late::Ended,
            machine(Running, is_ending),
            "Ending",
        ),
        (PAUSE, Running, Late::Ended, machine(Ended, None), "Ending"),
        (
            PAUSE,
            Running,
            Late::Ended,
            machine(Failed, None),
            "NotAllowed",
        ),
        // It is about to wait for the operator.
        (
            PAUSE,
            Running,
            Late::Ended,
            failed(machine(Running, None)),
            "NotAllowed",
        ),
        (
            PAUSE,
            Running,
            Late::Canceled,
            shutting_down(Running),
            "Ending",
        ),
        (
            RESUME,
            Paused,
            Late::Canceled,
            machine(Paused, is_ending),
            "Ending",
        ),
        (RESUME, Paused, Late::Ended, machine(Ended, None), "Ending"),
        // The VM has ended before the operation could begin.
        (
            RESUME,
            Paused,
            Late::NotAllowed(Ended),
            machine(Ended, None),
            "Ending",
        ),
        (PAUSE, Running, Late::Busy, machine(Ended, None), "Ending"),
        (
            PAUSE,
            Running,
            Late::NotAllowed(Paused),
            machine(Paused, None),
            "NotAllowed",
        ),
        (
            PAUSE,
            Running,
            Late::Busy,
            machine(Running, Some(Activity::Resuming)),
            "Busy resume",
        ),
        (
            PAUSE,
            Running,
            Late::TimedOut(LateAnswer::Vcpus(vec![0, 3])),
            machine(Running, None),
            "TimedOut vcpus",
        ),
        (
            PAUSE,
            Running,
            Late::TimedOut(LateAnswer::ControlThread),
            machine(Running, None),
            "TimedOut control_thread",
        ),
        (
            RESUME,
            Paused,
            Late::TimedOut(LateAnswer::NextVm),
            machine(Paused, None),
            "TimedOut next_vm",
        ),
        (
            RESUME,
            Paused,
            Late::ResumedLate(vec![1]),
            machine(Running, None),
            "ResumedLate",
        ),
        // The devices of a saved VM have continued, and then there was no VM after a reset.
        (
            RESUME,
            Paused,
            Late::ResumeInterrupted,
            failed(machine(Failed, None)),
            "ResumeInterrupted",
        ),
        (
            RESUME,
            Paused,
            Late::ResumeInterrupted,
            machine(Running, is_ending),
            "ResumeInterrupted",
        ),
        (
            RESUME,
            Prepared,
            Late::ResumeInterrupted,
            failed(machine(Ended, None)),
            "ResumeInterrupted",
        ),
        (
            RESUME,
            Prepared,
            Late::Ended,
            failed(machine(Ended, None)),
            "StartFailed",
        ),
        // The same if it has ended before the operation could begin.
        (
            RESUME,
            Prepared,
            Late::NotAllowed(Ended),
            failed(machine(Ended, None)),
            "StartFailed",
        ),
        (
            RESUME,
            Prepared,
            Late::Ended,
            machine(Prepared, is_ending),
            "Ending",
        ),
        (
            PAUSE,
            Running,
            Late::WrongThread,
            machine(Running, None),
            "Internal",
        ),
        (
            RESET,
            Running,
            Late::Ended,
            machine(Running, is_ending),
            "Ending",
        ),
        (
            RESET,
            Running,
            Late::Ended,
            shutting_down(Running),
            "Ending",
        ),
        (RESET, Failed, Late::Ended, machine(Ended, None), "Ending"),
    ] {
        let model = Model::new(machine(before, None));
        let mut late = Some((error, after));
        let mut refuse = move |status: &mut Status| {
            let (error, after) = late.take().unwrap();
            *status = after;
            error
        };
        if question == RESET {
            *model.reset.lock().unwrap() = Box::new(move |status| Err(refuse(status)));
        } else {
            *model.operate.lock().unwrap() = Box::new(move |status| Err(refuse(status)));
        }
        let reply = ask(&Answering::new(Arc::new(model)), &asked(question));
        let error = error_of(question, &reply);
        assert_eq!(error.as_deref(), Some(expected), "{question:?}");
        if expected == "TimedOut vcpus" {
            assert_eq!(at(&read(&reply).1, "vcpus.1"), Some(&Value::Integer(3)));
        }
    }
    type Button = PowerButtonError;
    for (error, after, expected) in [
        (
            Button::NotEnabled,
            machine(Running, None),
            "GuestNotReady not_enabled",
        ),
        (
            Button::Starting,
            machine(Running, Some(Activity::Resetting)),
            "GuestNotReady resetting",
        ),
        // The guest wants a reset, or turns its power off.
        (
            Button::Ending,
            machine(Running, None),
            "GuestNotReady resetting",
        ),
        (Button::Ending, machine(Running, is_ending), "Ending"),
        (Button::Ending, machine(Ended, None), "Ending"),
        (Button::NotRunning, shutting_down(Running), "Ending"),
        (Button::NotRunning, machine(Failed, None), "NotAllowed"),
        (Button::Saving, machine(Running, None), "Busy save"),
    ] {
        let model = Model::new(machine(Running, None));
        let mut after = Some(after);
        *model.button.lock().unwrap() = Box::new(move |status| {
            *status = after.take().unwrap();
            Err(error)
        });
        let reply = ask(&Answering::new(Arc::new(model)), &asked(BUTTON));
        assert_eq!(error_of(BUTTON, &reply).as_deref(), Some(expected));
    }
}

fn request(question: Question, parameters: &str) -> String {
    let name = name(question);
    format!(r#"{{"method":"{VM}.{name}","parameters":{parameters}}}"#)
}

#[test]
fn the_parameters_are_checked() {
    let ask = |request: &str| answer(request.as_bytes(), 0);
    let all = r#"{"instance":"a","request_id":"-_.aZ09"}"#;
    for question in OPERATIONS {
        assert_eq!(ask(&request(question, "{}")), Answer::Ask(asked(question)));
        let expected = Asked {
            instance: Some("a".into()),
            request_id: Some("-_.aZ09".into()),
            ..asked(question)
        };
        assert_eq!(ask(&request(question, all)), Answer::Ask(expected));
    }
    let ms = |ms| Duration::from_millis(ms);
    for (value, timeout) in [("1", ms(1)), ("600000", ms(600_000)), ("null", ms(30_000))] {
        let parameters = format!(r#"{{"timeout_ms":{value}}}"#);
        for question in [
            Question::Pause { timeout },
            resume(PauseReasons::OPERATOR, timeout),
        ] {
            let expected = Answer::Ask(asked(question));
            assert_eq!(ask(&request(question, &parameters)), expected);
        }
    }
    let both = PauseReasons {
        operator: true,
        disk_error: true,
    };
    for (names, reasons) in [
        ("null", PauseReasons::OPERATOR),
        (r#"["operator"]"#, PauseReasons::OPERATOR),
        (r#"["disk_error"]"#, PauseReasons::DISK_ERROR),
        (r#"["disk_error","operator"]"#, both),
    ] {
        let parameters = format!(r#"{{"reasons":{names}}}"#);
        let expected = Answer::Ask(asked(resume(reasons, DEFAULT_TIMEOUT)));
        assert_eq!(ask(&request(RESUME, &parameters)), expected);
    }
    let long = format!(r#""{}""#, "a".repeat(65));
    let wrong = [
        ("timeout_ms", "0", &[PAUSE, RESUME][..]),
        ("timeout_ms", "600001", &[PAUSE, RESUME]),
        ("timeout_ms", "-1", &[PAUSE, RESUME]),
        ("timeout_ms", r#""1""#, &[PAUSE, RESUME]),
        ("timeout_ms", "1", &[BUTTON, RESET]),
        ("reasons", "[]", &[RESUME]),
        ("reasons", r#"["operator","operator"]"#, &[RESUME]),
        ("reasons", r#"["disk_error","disk_error"]"#, &[RESUME]),
        ("reasons", r#"["disk_error"]"#, &[PAUSE, BUTTON, RESET]),
        ("reasons", r#"["operator","no"]"#, &[RESUME]),
        ("reasons", r#""operator""#, &[RESUME]),
        ("reasons", r#"["operator"]"#, &[PAUSE, BUTTON, RESET]),
        ("request_id", r#""""#, &OPERATIONS),
        ("request_id", r#""a b""#, &OPERATIONS),
        ("request_id", r#""é""#, &OPERATIONS),
        ("request_id", "1", &OPERATIONS),
        ("request_id", &long, &OPERATIONS),
        ("instance", "1", &OPERATIONS),
    ];
    for (parameter, value, questions) in wrong {
        for question in questions {
            let request = request(*question, &format!(r#"{{"{parameter}":{value}}}"#));
            let Answer::Reply(reply) = ask(&request) else {
                panic!("{request}");
            };
            let error = Some("org.varlink.service.InvalidParameter".into());
            let expected = (error, vec![("parameter".into(), text(parameter))]);
            assert_eq!(parse(&reply), expected, "{request}");
        }
    }
    let most = "a".repeat(64);
    let longest = request(RESET, &format!(r#"{{"request_id":"{most}"}}"#));
    assert!(matches!(ask(&longest), Answer::Ask(_)));
    // Terminate can be repeated without one.
    let terminate = format!(r#"{{"method":"{VM}.Terminate","parameters":{{"request_id":"a"}}}}"#);
    assert!(matches!(ask(&terminate), Answer::Reply(_)));
}

pub(super) fn with_id(question: Question, id: &str) -> Asked {
    Asked {
        request_id: Some(id.into()),
        ..asked(question)
    }
}

/// The time for the vCPUs arrives where it counts.
#[test]
fn the_vm_gets_the_time_that_the_client_wants() {
    let model = Arc::new(Model::new(machine(VmState::Running, None)));
    let answering = Answering::new(Arc::clone(&model) as _);
    let timeout = Duration::from_millis(1234);
    ask(&answering, &asked(Question::Pause { timeout }));
    *model.status.lock().unwrap() = machine(VmState::Paused, None);
    ask(&answering, &asked(resume(PauseReasons::OPERATOR, timeout)));
    assert_eq!(*model.timeouts.lock().unwrap(), [timeout, timeout]);
}

/// Which reasons the client can remove, and what the VM gets. The reply tells what is left.
#[test]
fn a_resume_is_only_possible_for_a_reason_that_the_vm_has() {
    let [operator, disk] = [PauseReasons::OPERATOR, PauseReasons::DISK_ERROR];
    let both = PauseReasons {
        operator: true,
        disk_error: true,
    };
    for (now, reasons, is_possible) in [
        (operator, operator, true),
        (operator, disk, false),
        (operator, both, true),
        (disk, operator, false),
        (disk, disk, true),
        (disk, both, true),
        (both, operator, true),
        (both, disk, true),
        (both, both, true),
    ] {
        let model = Arc::new(Model::new(paused_by(now, VmState::Paused, None)));
        *model.operate.lock().unwrap() = Box::new(move |status| {
            let Vm::Created(vm) = &mut status.vm else {
                panic!("there is a VM");
            };
            vm.pause_reasons.operator &= !reasons.operator;
            vm.pause_reasons.disk_error &= !reasons.disk_error;
            if vm.pause_reasons.is_empty() {
                vm.state = VmState::Running;
            }
            Ok(())
        });
        let answering = Answering::new(Arc::clone(&model) as _);
        let question = resume(reasons, DEFAULT_TIMEOUT);
        let reply = ask(&answering, &asked(question));
        let expected = if is_possible { OK } else { NOT_ALLOWED };
        assert_eq!(error_of(question, &reply).as_deref(), expected);
        let asked: &[_] = if is_possible { &[reasons] } else { &[] };
        assert_eq!(*model.reasons.lock().unwrap(), asked, "{now:?} {reasons:?}");
        let left = |of: bool, removed: bool| of && !(is_possible && removed);
        let names = [
            ("operator", left(now.operator, reasons.operator)),
            ("disk_error", left(now.disk_error, reasons.disk_error)),
        ];
        let names = names.into_iter().filter(|(_, is_left)| *is_left);
        let names: Vec<_> = names.map(|(name, _)| text(name)).collect();
        let state = if names.is_empty() {
            "running"
        } else {
            "paused"
        };
        let parameters = read(&reply).1;
        assert_eq!(at(&parameters, "summary.state"), Some(&text(state)));
        let reasons = at(&parameters, "summary.pause_reasons");
        assert_eq!(reasons, Some(&Value::Array(names)));
    }
}

/// Each check comes before the next ones, so only the first error is told (6.4).
#[test]
fn the_checks_have_an_order() {
    let model = Arc::new(Model::new(machine(VmState::Running, None)));
    let answering = Answering::new(Arc::clone(&model) as _);
    let error = |asked: &Asked| error_of(asked.question, &ask(&answering, asked));
    assert_eq!(error(&with_id(RESET, "a")), None);
    let mut wrong = Asked {
        instance: Some("00fe".into()),
        descriptors: 1,
        ..with_id(RESUME, "a")
    };
    assert_eq!(error(&wrong).as_deref(), Some("OtherInstance"));
    wrong.instance = Some("00ff".into());
    assert_eq!(error(&wrong).as_deref(), Some("RequestIdReused"));
    wrong.request_id = Some("b".into());
    assert_eq!(error(&wrong).as_deref(), Some("NotAllowed"));
    wrong.question = PAUSE;
    assert_eq!(error(&wrong).as_deref(), Some("DescriptorRejected extra"));
    assert_eq!(model.calls(), 1);
    // None of them was remembered.
    assert_eq!(error(&with_id(BUTTON, "b")), None);
}

#[test]
fn a_repeated_request_has_the_same_reply_and_is_not_done_again() {
    for question in OPERATIONS {
        let state = match question {
            RESUME => VmState::Paused,
            _ => VmState::Running,
        };
        let model = Arc::new(Model::new(machine(state, None)));
        let answering = Answering::new(Arc::clone(&model) as _);
        let first = ask(&answering, &with_id(question, "a"));
        assert_eq!(error_of(question, &first), None);
        // It is not possible any more, and the number of the events is another one.
        *model.status.lock().unwrap() = Status {
            sequence: 100,
            ..machine(VmState::Ended, None)
        };
        for instance in [None, Some("00ff".to_owned())] {
            let again = Asked {
                instance,
                descriptors: 1,
                ..with_id(question, "a")
            };
            assert!(ask(&answering, &again) == first);
        }
        assert_eq!(model.calls(), 1);
        for other in OPERATIONS.into_iter().filter(|other| *other != question) {
            let reply = ask(&answering, &with_id(other, "a"));
            assert_eq!(error_of(other, &reply).as_deref(), Some("RequestIdReused"));
        }
        // Another time is another request.
        let other = Question::Pause {
            timeout: Duration::from_secs(1),
        };
        let reply = ask(&answering, &with_id(other, "a"));
        assert_eq!(error_of(other, &reply).as_deref(), Some("RequestIdReused"));
        // Without the ID, it is a new one.
        let reply = ask(&answering, &asked(question));
        assert_eq!(error_of(question, &reply).as_deref(), Some("NotAllowed"));
    }
}

/// Only what may have changed something is remembered.
#[test]
fn a_request_without_an_effect_can_be_done_later_with_its_id() {
    for (error, is_kept) in [
        (OperationError::TimedOut(LateAnswer::NextVm), false),
        (OperationError::ResumedLate(vec![0]), true),
        (OperationError::ResumeInterrupted, true),
        (OperationError::Ended, false),
        (OperationError::WrongThread, true),
    ] {
        let model = Arc::new(Model::new(machine(VmState::Paused, None)));
        let mut error = Some(error);
        *model.operate.lock().unwrap() = Box::new(move |_| error.take().map_or(Ok(()), Err));
        let answering = Answering::new(Arc::clone(&model) as _);
        let first = ask(&answering, &with_id(RESUME, "a"));
        assert!(error_of(RESUME, &first).is_some());
        let second = ask(&answering, &with_id(RESUME, "a"));
        assert_eq!(second == first, is_kept);
        assert_eq!(error_of(RESUME, &second).is_some(), is_kept);
        assert_eq!(model.calls(), if is_kept { 1 } else { 2 });
    }
}

#[test]
fn a_repeated_request_is_in_progress_until_the_first_one_has_ended() {
    let model = Arc::new(Model::new(machine(VmState::Running, None)));
    let answering = Answering::new(Arc::clone(&model) as _);
    let first = with_id(PAUSE, "a");
    let Next::Operate(before) = answering.answer(&first) else {
        panic!("it is not possible");
    };
    let reply = ask(&answering, &first);
    assert_eq!(
        error_of(PAUSE, &reply).as_deref(),
        Some("RequestInProgress")
    );
    let Reply::Send(done) = operate(&answering, &first, &before) else {
        panic!("there is no reply");
    };
    assert!(ask(&answering, &first) == done);
    assert_eq!(model.calls(), 1);
}

#[test]
fn too_many_ids_are_refused_but_not_the_other_requests() {
    let model = Arc::new(Model::new(machine(VmState::Running, None)));
    let answering = Answering::new(Arc::clone(&model) as _);
    let error = |asked: &Asked| error_of(asked.question, &ask(&answering, asked));
    // Those without an effect take no room.
    for i in 0..100 {
        let refused = with_id(RESUME, &format!("no-{i}"));
        assert_eq!(error(&refused).as_deref(), Some("NotAllowed"));
    }
    for i in 0..56 {
        assert_eq!(error(&with_id(RESET, &i.to_string())), None);
    }
    let more = with_id(RESET, "more");
    assert_eq!(error(&more).as_deref(), Some("TooManyRequests"));
    assert_eq!(error(&with_id(RESET, "0")), None);
    assert_eq!(model.calls(), 56);
    assert_eq!(error(&asked(RESET)), None);
    assert_eq!(model.calls(), 57);
}

/// Otherwise the VM would stay paused until the oldest requests are forgotten.
#[test]
fn there_is_always_room_to_resume_a_vm_after_a_pause() {
    // The other requests before that decide whether a pause or a resume would get the last room.
    for others in 0..2 {
        let model = Arc::new(Model::new(machine(VmState::Running, None)));
        let answering = Answering::new(Arc::clone(&model) as _);
        let error = |asked: &Asked| error_of(asked.question, &ask(&answering, asked));
        for i in 0..others {
            assert_eq!(error(&with_id(RESET, &format!("o-{i}"))), None);
        }
        let mut pauses = 0;
        for i in 0..100 {
            *model.status.lock().unwrap() = machine(VmState::Running, None);
            match error(&with_id(PAUSE, &format!("p-{i}"))) {
                None => pauses += 1,
                Some(name) => {
                    assert_eq!(name, "TooManyRequests");
                    continue;
                }
            }
            *model.status.lock().unwrap() = machine(VmState::Paused, None);
            assert_eq!(error(&with_id(RESUME, &format!("r-{i}"))), None, "{i}");
        }
        assert_eq!(pauses, 28);
    }
}

/// Nobody knows what has happened, so it must not happen twice.
#[test]
fn a_defect_during_an_operation_is_an_error_and_the_next_one_works() {
    for question in [PAUSE, RESET] {
        let model = Arc::new(Model::new(machine(VmState::Running, None)));
        let mut is_first = true;
        let mut fail = move || assert!(!std::mem::take(&mut is_first), "as the test wants");
        if question == RESET {
            *model.reset.lock().unwrap() = Box::new(move |_| {
                fail();
                Ok(1)
            });
        } else {
            *model.operate.lock().unwrap() = Box::new(move |_| {
                fail();
                Ok(())
            });
        }
        let answering = Answering::new(Arc::clone(&model) as _);
        let first = ask(&answering, &with_id(question, "a"));
        assert_eq!(error_of(question, &first).as_deref(), Some("Internal"));
        assert!(ask(&answering, &with_id(question, "a")) == first);
        assert_eq!(model.calls(), 1);
        let next = ask(&answering, &with_id(question, "b"));
        assert_eq!(error_of(question, &next), None);
    }
}

/// Something that threads wait for.
#[derive(Default)]
pub(super) struct Gate(Mutex<bool>, Condvar);

impl Gate {
    pub(super) fn open(&self) {
        *self.0.lock().unwrap() = true;
        self.1.notify_all();
    }

    pub(super) fn wait(&self) {
        let is_open = self.0.lock().unwrap();
        let wait = self.1.wait_timeout_while(is_open, TIMEOUT, |open| !*open);
        assert!(!wait.unwrap().1.timed_out());
    }
}

/// A pause that ends when the test wants it, on the threads of the product.
#[test]
fn a_pause_stops_no_other_client_and_goes_on_without_its_own() {
    let model = Model::new(machine(VmState::Running, None));
    let (begun, go) = (Arc::<Gate>::default(), Arc::<Gate>::default());
    let (for_pause, may_end) = (Arc::clone(&begun), Arc::clone(&go));
    *model.operate.lock().unwrap() = Box::new(move |status| {
        for_pause.open();
        may_end.wait();
        *status = machine(VmState::Paused, None);
        Ok(())
    });
    let shared = Arc::clone(&model.status);
    let server = Running::with_operator(0, Limits::DEFAULT, answer, model);
    let pause = request(PAUSE, r#"{"request_id":"a"}"#);
    let mut client = server.connect();
    client.write_all(&terminated(&pause)).unwrap();
    begun.wait();
    // The operation does not belong to the connection.
    drop(client);
    let mut other = server.connect();
    let mut error = |question, parameters| {
        let reply = call(&mut other, &request(question, parameters)).unwrap();
        error_of(question, &reply.unwrap())
    };
    assert_eq!(error(RESET, "{}"), None);
    assert_eq!(error(BUTTON, "{}"), None);
    assert_eq!(error(PAUSE, "{}").as_deref(), PAUSING);
    let again = r#"{"request_id":"a"}"#;
    assert_eq!(error(PAUSE, again).as_deref(), Some("RequestInProgress"));
    go.open();
    let start = Instant::now();
    while shared.lock().unwrap().vm != machine(VmState::Paused, None).vm {
        assert!(start.elapsed() < TIMEOUT);
        thread::sleep(Duration::from_millis(1));
    }
    loop {
        match error(PAUSE, again).as_deref() {
            None => break,
            Some("RequestInProgress") if start.elapsed() < TIMEOUT => {}
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(error(RESUME, "{}"), None);
}

/// The client goes at each moment around the reply. It then repeats the request, as somebody does
/// who does not know whether there was a reply.
#[test]
fn a_reset_is_done_once_whenever_its_client_goes() {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Moment {
        /// The server may not have read the request.
        Sent,
        /// The VM is asked for its state before the reset.
        Decided,
        /// The reset is done, and there is no reply.
        Done,
        /// The reply was sent, and is not read.
        Replied,
        Read,
    }
    for moment in [
        Moment::Sent,
        Moment::Decided,
        Moment::Done,
        Moment::Replied,
        Moment::Read,
    ] {
        let model = Model::new(machine(VmState::Running, None));
        let resets = Arc::<AtomicU64>::default();
        let count = Arc::clone(&resets);
        let [begun, go] = [(); 2].map(|()| Arc::<Gate>::default());
        let (for_reset, may_end) = (Arc::clone(&begun), Arc::clone(&go));
        *model.reset.lock().unwrap() = Box::new(move |_| {
            if moment == Moment::Decided {
                for_reset.open();
                may_end.wait();
            }
            let boot = count.fetch_add(1, Ordering::SeqCst) + 1;
            if moment == Moment::Done {
                for_reset.open();
                may_end.wait();
            }
            Ok(boot)
        });
        let server = Running::with_operator(0, Limits::DEFAULT, answer, model);
        let reset = request(RESET, r#"{"request_id":"a","instance":"00ff"}"#);
        let mut client = server.connect();
        client.write_all(&terminated(&reset)).unwrap();
        match moment {
            Moment::Sent => {}
            Moment::Decided | Moment::Done => begun.wait(),
            Moment::Replied => assert_eq!(client.peek_one(), b'{'),
            Moment::Read => {
                let mut reply = [0; 4096];
                assert!(client.read(&mut reply).unwrap() > 0);
            }
        }
        drop(client);
        go.open();
        for _ in 0..3 {
            let reply = call(&mut server.connect(), &reset).unwrap().unwrap();
            assert_eq!(error_of(RESET, &reply), None, "{moment:?}");
            let boot = Value::Integer(1);
            assert_eq!(at(&read(&reply).1, "boot"), Some(&boot), "{moment:?}");
        }
        assert_eq!(resets.load(Ordering::SeqCst), 1, "{moment:?}");
    }
}

/// Waits until there is something to read, and leaves it there.
trait PeekOne {
    fn peek_one(&self) -> u8;
}

impl PeekOne for UnixStream {
    fn peek_one(&self) -> u8 {
        let mut byte = 0u8;
        // SAFETY: the call writes at most one byte.
        let result =
            unsafe { libc::recv(self.as_raw_fd(), (&raw mut byte).cast(), 1, libc::MSG_PEEK) };
        assert_eq!(result, 1, "{}", io::Error::last_os_error());
        byte
    }
}
