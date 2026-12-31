//! The jobs that add or remove a device, which nothing in the program begins yet. The tests have a
//! request of their own for them, and the rest is what a client would use.

use std::os::unix::fs::FileExt;
use std::sync::atomic::Ordering;

use super::operations::{Model, ask, error_of, machine, with_id};
use super::save::{error, events, running_vm, two_files, with_two};
use super::vm::{VM, asked, at, read, text};
use super::*;
use crate::api::control::Answering;
use crate::api::device_jobs::{
    Change, Ended, Flush, MAX_KEPT, MAX_LISTED, NewChange, NoChange, Phase, Written, canceled,
};
use crate::api::jobs::{Ended as SaveEnded, JobError, MAX_JOBS};
use crate::api::operation::Failure;
use crate::api::records::{Found, KEPT, Records};
use crate::api::request::{
    Answer, Asked, Question, Retry, SAVE_TIMEOUT, answer, answer_job, answer_jobs, write_failure,
};
use crate::api::{EndReason, Jobs};
use crate::blockers::{Blocker, Code};
use crate::device_names::{DeviceId, DeviceNames};
use crate::json::Value;
use crate::machine::{Activity, PauseReasons, VmState};
use crate::pci::{PartlyRecorded, PciSlot, RecordedContent};
use crate::save::SavedMoment;
use crate::saved::SavedId;

const SAVE: Question = Question::Save {
    state: 0,
    ram: 1,
    timeout: SAVE_TIMEOUT,
};

fn change(device: u8, port: u8) -> Question {
    Question::ChangeDevice {
        change: Change::Remove,
        device,
        port,
    }
}

/// A member of a job in the reply. Also checks the reply against the definition.
#[track_caller]
fn member(answering: &Answering, asked: &Asked, path: &str) -> Option<String> {
    let reply = ask(answering, asked);
    assert_eq!(error_of(asked.question, &reply), None);
    plain(at(&read(&reply).1, &format!("job.{path}"))?)
}

fn plain(value: &Value) -> Option<String> {
    Some(match value {
        Value::String(text) => text.clone(),
        Value::Integer(number) => number.to_string(),
        Value::Boolean(value) => value.to_string(),
        _ => return None,
    })
}

/// What tells the state of a job.
#[track_caller]
fn describe(answering: &Answering, asked: &Asked) -> String {
    let reply = ask(answering, asked);
    if let Some(error) = error_of(asked.question, &reply) {
        return error;
    }
    let reply = read(&reply).1;
    let names = [
        "id",
        "kind",
        "request_id",
        "state",
        "cancelable",
        "change.device",
        "change.number",
        "change.port",
        "change.phase",
        "change.flush",
        "change.writes_lost",
        "change.writes_unknown",
        "error.code",
        "error.retry",
    ];
    let values = names.iter().filter_map(|name| {
        let value = plain(at(&reply, &format!("job.{name}"))?);
        value.map(|value| if value.is_empty() { "-".into() } else { value })
    });
    values.collect::<Vec<_>>().join(" ")
}

fn get(number: u64) -> Asked {
    asked(Question::GetJob { number })
}

fn cancel(number: u64) -> Asked {
    asked(Question::CancelJob { number })
}

/// The IDs of the list.
fn list(answering: &Answering) -> Vec<String> {
    let reply = ask(answering, &asked(Question::ListJobs));
    assert_eq!(error_of(Question::ListJobs, &reply), None);
    let reply = read(&reply).1;
    let Some(Value::Array(jobs)) = at(&reply, "jobs") else {
        panic!("{reply:?}");
    };
    let ids = jobs.iter().map(|job| plain(at(job, "id").unwrap()));
    ids.map(Option::unwrap).collect()
}

fn failed(message: &str) -> Ended {
    let error = JobError::new("GuestDidNotRespond", Retry::AfterChange, message);
    Ended::Failed(error)
}

fn new(port: u8, request_id: Option<&str>) -> NewChange<'_> {
    NewChange {
        request_id,
        change: Change::Add,
        device: DeviceId {
            id: "nics/a".into(),
            number: 3,
        },
        port,
    }
}

fn ago(time: Duration) -> Instant {
    Instant::now().checked_sub(time).unwrap()
}

#[test]
fn a_change_of_a_device_is_a_job() {
    let (model, answering) = running_vm();
    let first = with_id(change(1, 4), "a");
    let running = "job-1 remove_device a running true disks/disk1 101 4";
    assert_eq!(
        describe(&answering, &first),
        format!("{running} checking"),
        "the reply"
    );
    let second = with_id(change(2, 5), "b");
    assert!(describe(&answering, &second).starts_with("job-2 remove_device b running"));
    for (phase, name) in [
        (Phase::WaitingForOs, "waiting_for_os"),
        (Phase::WaitingForGuest, "waiting_for_guest"),
        (Phase::WaitingForIo, "waiting_for_io"),
        (Phase::WaitingForResume, "waiting_for_resume"),
    ] {
        assert!(model.jobs.advance(1, phase));
        assert_eq!(describe(&answering, &get(1)), format!("{running} {name}"));
    }
    assert!(model.jobs.advance(1, Phase::Destroying));
    let written = Written {
        flush: None,
        lost: Some(2),
        unknown: Some(0),
    };
    model.jobs.set_written(1, written);
    let last = "job-1 remove_device a running false disks/disk1 101 4 destroying 2 0";
    assert_eq!(describe(&answering, &get(1)), last);
    let written = Written {
        flush: Some(Flush::Failed),
        ..written
    };
    model.jobs.set_written(1, written);
    model
        .jobs
        .finish_change(1, Ended::Succeeded, 0, Instant::now());
    let ended =
        "job-1 remove_device a succeeded false disks/disk1 101 4 destroying failed 2 0".to_owned();
    assert_eq!(describe(&answering, &get(1)), ended);
    // Whoever has not received the reply gets the newest state, and nothing is done.
    assert_eq!(describe(&answering, &first), ended);
    // The result does not change any more.
    model
        .jobs
        .finish_change(1, failed("late"), 0, Instant::now());
    model.jobs.set_written(1, Written::default());
    assert!(!model.jobs.advance(1, Phase::Checking));
    assert_eq!(describe(&answering, &get(1)), ended);

    model
        .jobs
        .finish_change(2, failed("why"), 0, Instant::now());
    let ended = "job-2 remove_device b failed false disks/disk2 102 5 checking \
                 GuestDidNotRespond after_change";
    assert_eq!(describe(&answering, &get(2)), ended);
    let expected = [
        "job running job-1",
        "job running job-2",
        "job succeeded job-1",
        "job failed job-2",
    ];
    assert_eq!(events(&model), expected);
    let message = model.events.after(3).write().unwrap().message;
    let (_, last) = read(&message);
    assert_eq!(at(&last, "events.0.device"), Some(&text("disks/disk2")));
    assert_eq!(at(&last, "events.0.message"), Some(&text("why")));

    // A save never has the member, and a change has nothing of a save.
    assert_eq!(error(&answering, &with_two(SAVE, "c"), two_files()), None);
    let reply = read(&ask(&answering, &asked(Question::ListJobs))).1;
    assert_eq!(at(&reply, "jobs.2.kind"), Some(&text("save")));
    assert_eq!(at(&reply, "jobs.2.change"), None);
    for name in ["boot", "vm_unchanged", "disks_left_out"] {
        assert_eq!(at(&reply, &format!("jobs.0.{name}")), None);
    }
    for name in ["done_bytes", "total_bytes"] {
        let value = at(&reply, &format!("jobs.0.{name}"));
        assert_eq!(value, Some(&Value::Integer(0)));
    }
}

/// The same ID does not begin a second change, whatever the request is.
#[test]
fn a_request_id_belongs_to_one_change() {
    let (_, answering) = running_vm();
    let first = with_id(change(1, 4), "a");
    assert!(describe(&answering, &first).starts_with("job-1"));
    for other in [change(2, 4), change(1, 5), Question::Reset] {
        let error = describe(&answering, &with_id(other, "a"));
        assert_eq!(error, "RequestIdReused");
    }
    let save = error(&answering, &with_two(SAVE, "a"), two_files());
    assert_eq!(save.as_deref(), Some("RequestIdReused"));
    assert_eq!(list(&answering), ["job-1"]);
}

/// The other direction is in [`a_save_and_its_job_do_not_depend_on_the_changes`].
#[test]
fn a_change_does_not_wait_for_a_save_or_a_paused_vm() {
    use VmState::{Ended, Failed, NotStarted, Paused, Prepared, Running};
    let shutting_down = crate::api::Status {
        is_shutting_down: true,
        ..machine(Running, None)
    };
    for (now, expected) in [
        (machine(Running, None), None),
        (machine(Paused, None), None),
        (machine(Paused, Some(Activity::Saving)), None),
        (machine(Running, Some(Activity::Pausing)), None),
        (machine(Paused, Some(Activity::Resuming)), None),
        (machine(Running, Some(Activity::Resetting)), None),
        (machine(NotStarted, None), Some("NotAllowed")),
        (machine(Prepared, None), Some("NotAllowed")),
        (machine(Failed, None), Some("NotAllowed")),
        (machine(Ended, None), Some("NotAllowed")),
        (machine(Running, Some(Activity::Ending)), Some("Ending")),
        (shutting_down, Some("Ending")),
    ] {
        let name = format!("{now:?}");
        let model = Arc::new(Model::new(now));
        let answering = Answering::new(Arc::clone(&model) as _);
        let asked = with_id(change(1, 4), "a");
        let error = error_of(asked.question, &ask(&answering, &asked));
        assert_eq!(error.as_deref(), expected, "{name}");
        assert_eq!(model.jobs.all().len(), usize::from(expected.is_none()));
        if expected.is_some() {
            // It can be repeated when the state is another one.
            *model.status.lock().unwrap() = machine(Running, None);
            assert_eq!(error_of(asked.question, &ask(&answering, &asked)), None);
        }
    }
}

#[test]
fn each_port_has_one_change_and_only_some_run() {
    let (model, answering) = running_vm();
    for port in 1..=MAX_LISTED as u8 {
        let asked = asked(change(port, port));
        assert_eq!(error_of(asked.question, &ask(&answering, &asked)), None);
    }
    let same = asked(change(20, 3));
    let reply = ask(&answering, &same);
    assert_eq!(
        error_of(same.question, &reply).as_deref(),
        Some("Busy remove_device")
    );
    assert_eq!(at(&read(&reply).1, "job"), Some(&text("job-3")));
    // A request that is refused can be repeated.
    let more = with_id(change(20, 20), "more");
    let reply = ask(&answering, &more);
    let refused = error_of(more.question, &reply);
    assert_eq!(refused.as_deref(), Some("TooManyRequests"));
    let message = plain(at(&read(&reply).1, "message").unwrap()).unwrap();
    assert!(message.starts_with("8 other devices"), "{message}");
    model
        .jobs
        .finish_change(3, Ended::Succeeded, 0, Instant::now());
    // The refused ones have no number.
    assert!(describe(&answering, &more).starts_with("job-9 remove_device more running"));
    let busy = model.jobs.begin_change(new(4, None), 0, Instant::now());
    let NoChange::PortInUse(number, change) = busy.unwrap_err() else {
        panic!("the port is not in use");
    };
    assert_eq!((number, change), (4, Change::Remove));
}

/// The list has the last eight. The ones that have ended first leave it, whatever their numbers are.
#[test]
fn old_changes_leave_the_list_but_their_requests_do_not_begin_again() {
    let (model, answering) = running_vm();
    let id = |n: u64| format!("id-{n}");
    let first = |n: u64| with_id(change(n as u8, n as u8), &id(n));
    for n in 1..=8 {
        assert!(describe(&answering, &first(n)).starts_with(&format!("job-{n} ")));
    }
    let written = Written {
        flush: Some(Flush::Flushed),
        lost: Some(1),
        unknown: Some(4),
    };
    // The third one ends first, and the second one is the only one that is a success. The seventh and
    // the eighth one still run.
    let time = Instant::now();
    for (order, number) in [3, 2, 5, 1, 4, 6].into_iter().enumerate() {
        assert!(model.jobs.advance(number, Phase::WaitingForGuest));
        model.jobs.set_written(number, written);
        let ended = match number {
            2 => Ended::Succeeded,
            _ => failed("a secret of the first reply"),
        };
        let end = time + Duration::from_millis(order as u64);
        model.jobs.finish_change(number, ended, 0, end);
    }
    let before: Vec<_> = (1..=8).map(|n| describe(&answering, &get(n))).collect();
    for (new, gone) in [(9, 3), (10, 2), (11, 5)] {
        assert!(list(&answering).contains(&format!("job-{gone}")));
        assert!(describe(&answering, &first(new)).starts_with(&format!("job-{new} ")));
        let list = list(&answering);
        assert!(!list.contains(&format!("job-{gone}")), "{list:?}");
        assert_eq!(list.len(), MAX_LISTED);
    }
    let count = events(&model).len();
    for n in 1..=8 {
        // Everything but the message is as before, on both ways.
        let expected = &before[n as usize - 1];
        assert_eq!(&describe(&answering, &get(n)), expected);
        assert_eq!(&describe(&answering, &first(n)), expected);
        assert_eq!(&describe(&answering, &cancel(n)), expected);
        let message = member(&answering, &get(n), "error.message");
        match n {
            1 | 4 | 6 => assert_eq!(message.unwrap(), "a secret of the first reply"),
            3 | 5 => assert!(message.unwrap().contains("not kept any more")),
            _ => assert_eq!(message, None),
        }
    }
    assert_eq!(events(&model).len(), count, "nothing has begun");
    let error = describe(&answering, &with_id(change(9, 9), &id(3)));
    assert_eq!(error, "RequestIdReused");
}

/// Nobody can ask for this one again, except with its number.
#[test]
fn a_change_without_a_request_id_is_only_kept_in_the_list() {
    let (model, answering) = running_vm();
    for n in 1..=100 {
        let asked = asked(change(1, 1));
        assert!(describe(&answering, &asked).starts_with(&format!("job-{n} remove_device - ")));
        model
            .jobs
            .finish_change(n, Ended::Succeeded, 0, Instant::now());
    }
    let expected: Vec<_> = (93..=100).map(|n| format!("job-{n}")).collect();
    assert_eq!(list(&answering), expected);
    assert_eq!(describe(&answering, &get(92)), "JobNotFound");
}

/// The time counts from the end, and a change that runs is never forgotten.
#[test]
fn the_result_of_a_change_is_kept_for_ten_minutes() {
    let (model, answering) = running_vm();
    let first = with_id(change(1, 1), "a");
    assert!(describe(&answering, &first).starts_with("job-1 "));
    let end = ago(KEPT - Duration::from_secs(60));
    model.jobs.finish_change(1, Ended::Succeeded, 0, end);
    // Also when it is not in the list any more.
    for n in 2..=9 {
        assert!(describe(&answering, &asked(change(n, n))).starts_with("job-"));
    }
    assert!(!list(&answering).contains(&"job-1".to_owned()));
    assert!(describe(&answering, &first).starts_with("job-1 remove_device a succeeded"));

    let (model, answering) = running_vm();
    assert!(describe(&answering, &first).starts_with("job-1 "));
    model.jobs.finish_change(1, Ended::Succeeded, 0, ago(KEPT));
    assert!(describe(&answering, &first).starts_with("job-2 remove_device a running"));
    assert_eq!(describe(&answering, &get(1)), "JobNotFound");

    // The same with a time that the test chooses.
    let (jobs, start) = (Jobs::default(), Instant::now());
    let mut records = Records::default();
    let question = change(1, 1);
    let found = |records: &mut Records, now| {
        jobs.has_room(now);
        records.begin("a", question, now, |n| jobs.get(n).is_some())
    };
    assert_eq!(found(&mut records, start), Found::New);
    let running = jobs.begin_change(new(1, Some("a")), 0, start).unwrap();
    records.begins_job("a", running.number);
    // As after an error of the reply.
    records.finish("a", Some(b"Internal".into()), start);
    records.finish("a", None, start);
    let end = start + 100 * KEPT;
    assert_eq!(found(&mut records, end), Found::Job(1));
    jobs.finish_change(1, Ended::Succeeded, 0, end);
    let last = end + KEPT - Duration::from_nanos(1);
    assert_eq!(found(&mut records, last), Found::Job(1));
    assert_eq!(found(&mut records, end + KEPT), Found::New);
}

/// The most changes that are possible refuse nothing else, and do not hide a save.
#[test]
fn a_save_and_its_job_do_not_depend_on_the_changes() {
    let (model, answering) = running_vm();
    let moment = SavedMoment::default();
    *model.unchanged_since.lock().unwrap() = Some(moment);
    assert_eq!(
        error(&answering, &with_two(SAVE, "first"), two_files()),
        None
    );
    // With and without an ID, until each limit is reached.
    let mut refused = [0; 2];
    for round in 0..100_u32 {
        for port in 0..=MAX_LISTED as u8 {
            let question = change(port, port);
            let id = format!("{round}-{port}");
            let (is_named, asked) = match round % 2 {
                0 => (0, asked(question)),
                _ => (1, with_id(question, &id)),
            };
            let error = error_of(question, &ask(&answering, &asked));
            refused[is_named] += u32::from(error.is_some());
        }
        let running = model.jobs.all().into_iter().map(|job| job.number());
        let running: Vec<_> = running.filter(|n| *n != 1).collect();
        assert_eq!(running.len().min(MAX_LISTED), MAX_LISTED);
        let status = |state| *model.status.lock().unwrap() = machine(state, None);
        let ids = ["pause", "resume"].map(|name| format!("{name}-{round}"));
        // Those of the operations have their own limit.
        let with = |question, id: &str| match round {
            0..20 => with_id(question, id),
            _ => asked(question),
        };
        let pause = with(
            Question::Pause {
                timeout: SAVE_TIMEOUT,
            },
            &ids[0],
        );
        assert_eq!(error_of(pause.question, &ask(&answering, &pause)), None);
        status(VmState::Paused);
        let resume = with(
            Question::Resume {
                reasons: PauseReasons::OPERATOR,
                timeout: SAVE_TIMEOUT,
            },
            &ids[1],
        );
        assert_eq!(error_of(resume.question, &ask(&answering, &resume)), None);
        status(VmState::Running);
        if round > 0 && round < MAX_JOBS as u32 {
            let save = with_two(SAVE, &format!("save-{round}"));
            assert_eq!(error(&answering, &save, two_files()), None, "{round}");
        }
        for number in running {
            model
                .jobs
                .finish_change(number, failed("why"), 0, Instant::now());
        }
        assert_eq!(member(&answering, &get(1), "state").unwrap(), "succeeded");
        assert_eq!(member(&answering, &get(1), "vm_unchanged").unwrap(), "true");
    }
    assert!(refused.iter().all(|n| *n >= 50), "{refused:?}");
    let saves = list(&answering);
    let is_save = |id: &&String| {
        let number = crate::api::jobs::number(id);
        member(&answering, &get(number), "kind").unwrap() == "save"
    };
    assert_eq!(saves.iter().filter(is_save).count(), MAX_JOBS);
    assert!(model.jobs.last_success().is_some());
    assert_eq!(model.jobs.running(), None);
    assert_eq!(model.jobs.loss(0), None);
    let terminate = asked(Question::Terminate {
        unchanged_since: Some(1),
    });
    assert_eq!(
        error_of(terminate.question, &ask(&answering, &terminate)),
        None
    );
    // A change has no saved data.
    let number = model.jobs.all().last().unwrap().number();
    let terminate = asked(Question::Terminate {
        unchanged_since: Some(number),
    });
    let refused = error_of(terminate.question, &ask(&answering, &terminate));
    assert_eq!(refused.as_deref(), Some("ChangedSinceSave"));
    // However old the last success is.
    assert!(model.jobs.has_room(Instant::now() + 2 * KEPT));
    let left = model.jobs.all();
    assert_eq!(left.len(), 1);
    assert!(left[0].moment().is_some());
}

/// Each limit refuses only its own kind. The error tells when the next change is possible.
#[test]
fn too_many_changes_with_an_id_are_refused_for_some_time() {
    let (model, answering) = running_vm();
    let start = Instant::now();
    for n in 1..=MAX_KEPT as u64 {
        let asked = with_id(change(1, 1), &n.to_string());
        assert!(describe(&answering, &asked).starts_with(&format!("job-{n} ")));
        // The newest ones do not have the earliest end.
        let end = start.checked_sub(Duration::from_secs(n)).unwrap();
        model.jobs.finish_change(n, Ended::Succeeded, 0, end);
    }
    let more = with_id(change(1, 1), "more");
    let reply = ask(&answering, &more);
    assert_eq!(
        error_of(more.question, &reply).as_deref(),
        Some("TooManyRequests")
    );
    let message = plain(at(&read(&reply).1, "message").unwrap()).unwrap();
    let left = KEPT.as_secs() - MAX_KEPT as u64;
    // The test can take some seconds.
    let is_near = |n| message.contains(&format!("in about {} seconds", left + 1 - n));
    assert!((0..60).any(is_near), "{message}");
    assert!(message.contains("save the VM, are still possible"));
    // Nothing of the others has gone, and a request without an ID is possible.
    assert!(describe(&answering, &with_id(change(1, 1), "64")).starts_with("job-64 "));
    assert!(describe(&answering, &asked(change(1, 1))).starts_with("job-65 "));
    assert_eq!(
        error(&answering, &with_two(SAVE, "save"), two_files()),
        None
    );
    // Never too early, and not a second later than necessary.
    for (time, seconds) in [
        (Duration::from_secs(2), 2),
        (Duration::from_millis(2001), 3),
        (Duration::from_nanos(1), 1),
    ] {
        let reply = write_failure(&Failure::TooManyChanges(time), &model.status().summary());
        let message = plain(at(&read(&reply.unwrap()).1, "message").unwrap()).unwrap();
        let expected = format!("in about {seconds} seconds");
        assert!(message.contains(&expected), "{message}");
    }
    // The jobs have the same limit, whoever begins them.
    let jobs = &model.jobs;
    let refused = jobs.begin_change(new(2, Some("x")), 0, start).unwrap_err();
    assert_eq!(
        refused,
        NoChange::FullOfResults(KEPT - Duration::from_secs(64))
    );
    let later = start + KEPT - Duration::from_secs(64);
    assert_eq!(jobs.time_until_room(start), later - start);
    assert!(jobs.begin_change(new(2, Some("x")), 0, later).is_ok());
}

/// Whoever wants the end comes too late in the last phase only.
#[test]
fn a_change_can_be_canceled_until_the_device_is_gone() {
    let (model, answering) = running_vm();
    let jobs = &model.jobs;
    for phase in [
        Phase::Checking,
        Phase::WaitingForOs,
        Phase::WaitingForGuest,
        Phase::WaitingForIo,
        Phase::WaitingForResume,
    ] {
        let running = jobs.begin_change(new(1, None), 0, Instant::now()).unwrap();
        assert!(jobs.advance(running.number, phase));
        assert!(!running.cancel.load(Ordering::Relaxed));
        assert!(describe(&answering, &cancel(running.number)).contains(" running true "));
        assert!(running.cancel.load(Ordering::Relaxed));
        // Its thread learns that also here, and the phase tells what can have happened.
        assert!(!jobs.advance(running.number, Phase::Destroying));
        jobs.finish_change(running.number, canceled(), 0, Instant::now());
        let ended = describe(&answering, &get(running.number));
        assert!(ended.contains(" canceled false "), "{ended}");
        assert!(!ended.contains("destroying"), "{ended}");
        assert!(ended.ends_with("Canceled now"), "{ended}");
    }
    let running = jobs.begin_change(new(1, None), 0, Instant::now()).unwrap();
    assert!(jobs.advance(running.number, Phase::Destroying));
    let found = describe(&answering, &cancel(running.number));
    assert!(found.contains(" running false "), "{found}");
    assert!(!running.cancel.load(Ordering::Relaxed));
    // There is no way back to a phase in which that would be possible.
    for phase in [
        Phase::Checking,
        Phase::WaitingForOs,
        Phase::WaitingForGuest,
        Phase::WaitingForIo,
        Phase::WaitingForResume,
    ] {
        assert!(!jobs.advance(running.number, phase));
        assert_eq!(describe(&answering, &get(running.number)), found);
    }
    assert!(jobs.advance(running.number, Phase::Destroying));
    jobs.finish_change(running.number, Ended::Succeeded, 0, Instant::now());
}

/// The error of a change is about its own device, and has no list without a limit.
#[test]
fn the_error_of_a_change_names_its_device() {
    let (model, answering) = running_vm();
    let (slot, now) = (Some(PciSlot::from(2)), Instant::now());
    let running = model.jobs.begin_change(new(1, None), 0, now).unwrap();
    let blocker = Blocker {
        code: Code::FailedIoHeld,
        slot,
        since: None,
    };
    let error = JobError {
        slot,
        blockers: vec![blocker; 97],
        ..JobError::new("TimedOut", Retry::Now, "why")
    };
    (model.jobs).finish_change(running.number, Ended::Failed(error), 0, now);
    let reply = read(&ask(&answering, &get(running.number))).1;
    assert_eq!(at(&reply, "job.error.device"), Some(&text("nics/a")));
    let none = Some(&Value::Array(Vec::new()));
    assert_eq!(at(&reply, "job.error.blockers"), none);
}

/// The events of a change have the number of the VM.
#[test]
fn the_events_of_a_change_tell_its_vm() {
    let (model, _) = running_vm();
    let (jobs, now) = (&model.jobs, Instant::now());
    for (port, boot) in [(1, 3), (2, 4)] {
        jobs.begin_change(new(port, None), boot, now).unwrap();
    }
    jobs.finish_change(1, Ended::Succeeded, 5, now);
    jobs.end(6);
    let events = read(&model.events.after(0).write().unwrap().message).1;
    for (index, boot) in [3, 4, 5, 6].into_iter().enumerate() {
        let found = at(&events, &format!("events.{index}.boot"));
        assert_eq!(found, Some(&Value::Integer(boot)));
    }
}

/// Nobody waits for them, and the last event comes after theirs.
#[test]
fn the_end_of_the_process_ends_all_changes() {
    let (model, answering) = running_vm();
    let jobs = &model.jobs;
    let start = Instant::now();
    let running = [1, 2, 3, 4].map(|port| jobs.begin_change(new(port, None), 0, start).unwrap());
    jobs.advance(2, Phase::Destroying);
    jobs.cancel(3).unwrap();
    jobs.finish_change(4, Ended::Succeeded, 0, start);
    jobs.wait(TIMEOUT);
    assert!(start.elapsed() < TIMEOUT);
    for _ in 0..2 {
        jobs.end(0);
    }
    // Those that still ran learn it without another question.
    let is_told = running.map(|job| job.cancel.load(Ordering::Relaxed));
    assert_eq!(is_told, [true, true, true, false]);
    model.events.add_end(0, EndReason::Terminated, None);
    let describe = |n| describe(&answering, &get(n));
    assert!(describe(1).ends_with("checking Ending never"));
    assert!(describe(2).ends_with("destroying Ending never"));
    assert!(describe(3).ends_with("checking Canceled now"));
    assert!(describe(4).contains(" succeeded "));
    // This must not look as if the files were free.
    let message = member(&answering, &get(2), "error.message").unwrap();
    assert!(message.contains("can still use the files"), "{message}");
    let expected = [
        "job running job-1",
        "job running job-2",
        "job running job-3",
        "job running job-4",
        "job succeeded job-4",
        "job canceled job-1",
        "job canceled job-2",
        "job canceled job-3",
        "ended terminated -",
    ];
    assert_eq!(events(&model), expected);
    assert_eq!(jobs.loss(0), None);
    // Its thread comes later, and changes nothing.
    jobs.finish_change(2, Ended::Succeeded, 0, start);
    assert!(!jobs.advance(1, Phase::WaitingForGuest));
    assert!(describe(2).contains(" canceled "));
    let refused = jobs.begin_change(new(9, None), 0, start);
    assert_eq!(refused.unwrap_err(), NoChange::Over);
    let late = ask(&answering, &asked(change(9, 9)));
    assert_eq!(error_of(change(9, 9), &late).as_deref(), Some("Ending"));
}

/// Changes and saves at random. Every step keeps the limits, and no save goes away because of a
/// change.
#[test]
fn the_limits_hold_after_any_order() {
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let mut random = move |below: u64| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state % below
    };
    for _ in 0..20 {
        let jobs = Jobs::default();
        let mut now = Instant::now();
        let mut running: Vec<(u64, u8)> = Vec::new();
        // The number, the ID and the end of all with an ID.
        let mut named: Vec<(u64, String, Option<Instant>)> = Vec::new();
        let mut last_save = None;
        for step in 0..2000 {
            now += Duration::from_millis(random(20_000));
            jobs.has_room(now);
            named.retain(|(.., end)| end.is_none_or(|end| now - end < KEPT));
            match random(10) {
                0..5 => {
                    let port = random(12) as u8;
                    let id = (random(4) > 0).then(|| format!("id-{step}"));
                    let begun = jobs.begin_change(new(port, id.as_deref()), 0, now);
                    let in_use = running.iter().find(|(_, p)| *p == port);
                    match (begun, in_use) {
                        (Ok(job), None) => {
                            running.push((job.number, port));
                            if let Some(id) = id {
                                named.push((job.number, id, None));
                            }
                        }
                        (Err(NoChange::PortInUse(number, _)), Some((n, _))) => {
                            assert_eq!(number, *n);
                        }
                        (Err(NoChange::Full), None) => assert_eq!(running.len(), MAX_LISTED),
                        (Err(NoChange::FullOfResults(_)), None) => {
                            assert!(id.is_some());
                            assert_eq!(named.len(), MAX_KEPT);
                        }
                        other => panic!("{other:?}"),
                    }
                }
                5..9 if !running.is_empty() => {
                    let index = random(running.len() as u64) as usize;
                    let (number, _) = running.swap_remove(index);
                    jobs.finish_change(number, Ended::Succeeded, 0, now);
                    if let Some((.., end)) = named.iter_mut().find(|(n, ..)| *n == number) {
                        *end = Some(now);
                    }
                }
                9 if jobs.has_room(now) => {
                    let save = jobs.begin("s", 1, 0, DeviceNames::default(), now).unwrap();
                    jobs.finish(save.number, saved(Vec::new(), Vec::new()), 0, now);
                    last_save = Some(save.number);
                }
                _ => {}
            }
            let all = jobs.all();
            let is_save = |job: &&crate::api::jobs::Job| job.moment().is_some();
            let saves = all.iter().filter(is_save).count();
            assert!(saves <= MAX_JOBS && all.len() - saves <= MAX_LISTED);
            assert!(all.is_sorted_by_key(|job| job.number()));
            for (number, _) in &running {
                assert!(all.iter().any(|job| job.number() == *number));
            }
            assert!(named.iter().all(|(n, ..)| jobs.get(*n).is_some()));
            assert!(last_save.is_none_or(|n| jobs.get(n).is_some()));
        }
    }
}

fn saved(disks_not_flushed: Vec<PciSlot>, partly: Vec<PartlyRecorded>) -> SaveEnded {
    SaveEnded::Succeeded {
        disks_not_flushed,
        disks_partly_recorded: partly,
        moment: SavedMoment::default(),
        id: SavedId([7; 16]),
    }
}

/// As many jobs as there can be, with the longest texts and all disks. The IDs of the disks have
/// this length.
fn largest(length: usize, fails: bool) -> Jobs {
    let jobs = Jobs::default();
    let slots = || (1..=30).map(PciSlot::from);
    let names = DeviceNames::default();
    for slot in slots() {
        names.add(slot, format!("disks/{:0>length$}", slot.to_string()));
    }
    let content = RecordedContent {
        recorded: 362,
        chosen: 363,
    };
    let message = "\u{1}€\"".repeat(5000);
    let id = |n: usize| format!("{n:0>64}");
    let now = Instant::now();
    for n in 0..MAX_JOBS {
        let job = jobs.begin(&id(n), u64::MAX, 0, names.clone(), now).unwrap();
        job.progress.set(u64::MAX);
        let partly = slots().map(|slot| PartlyRecorded { slot, content });
        let ended = match fails {
            false => saved(slots().collect(), partly.collect()),
            true => SaveEnded::Failed(JobError {
                slot: Some(1.into()),
                blockers: vec![
                    Blocker {
                        code: Code::DeviceStateNotSaveable,
                        slot: Some(1.into()),
                        since: Some(now),
                    };
                    97
                ],
                ..JobError::new("OperationBlocked", Retry::AfterChange, &*message)
            }),
        };
        jobs.finish(job.number, ended, u64::MAX, now);
    }
    for n in 0..MAX_KEPT + MAX_LISTED {
        let id = id(100 + n);
        let new = NewChange {
            request_id: (n < MAX_KEPT).then_some(&*id),
            change: Change::Remove,
            device: DeviceId {
                id: format!("disks/{n:0>32}"),
                number: u64::MAX,
            },
            port: u8::MAX,
        };
        let job = jobs.begin_change(new, u64::MAX, now).unwrap();
        assert!(jobs.advance(job.number, Phase::WaitingForResume));
        let written = Written {
            flush: Some(Flush::NotNeeded),
            lost: Some(u64::MAX),
            unknown: Some(u64::MAX),
        };
        jobs.set_written(job.number, written);
        let blocker = Blocker {
            code: Code::DeviceStateNotSaveable,
            slot: Some(1.into()),
            since: Some(now),
        };
        let error = JobError {
            slot: Some(1.into()),
            blockers: vec![blocker; 97],
            ..JobError::new("GuestDidNotRespond", Retry::AfterChange, &*message)
        };
        jobs.finish_change(job.number, Ended::Failed(error), u64::MAX, now);
    }
    jobs
}

/// The reply never becomes an error, and tells what is missing.
#[test]
fn the_list_of_the_most_jobs_fits() {
    for (length, fails, is_short) in [
        (6, false, false),
        (32, false, true),
        (6, true, false),
        (32, true, false),
    ] {
        let jobs = largest(length, fails);
        let list = answer_jobs(&jobs.all(), &|_| true).unwrap();
        println!("names of {length}, fails: {fails}: {} bytes", list.len());
        assert!(list.len() <= 64 * 1024);
        let list = read(&list).1;
        assert!(at(&list, "jobs.23.change.phase").is_some());
        assert_eq!(at(&list, "jobs.24"), None);
        let disks = |value: &Value, path: &str| match at(value, path) {
            Some(Value::Array(disks)) => disks.len(),
            other => panic!("{other:?}"),
        };
        let all = if fails { 0 } else { 30 };
        for (path, value) in [
            ("jobs.0", &list),
            (
                "job",
                &read(&answer_job(&jobs.get(1).unwrap(), &|_| true).unwrap()).1,
            ),
        ] {
            let is_short = is_short && path != "job";
            let expected = if is_short { 8 } else { all };
            for name in ["disks_not_flushed", "disks_partly_recorded"] {
                assert_eq!(disks(value, &format!("{path}.{name}")), expected);
            }
            // Those with the lowest slots, in this order.
            for index in 0..expected {
                let name = format!(
                    "disks/{:0>length$}",
                    PciSlot::from(index as u8 + 1).to_string()
                );
                for list in [
                    format!("{path}.disks_not_flushed.{index}"),
                    format!("{path}.disks_partly_recorded.{index}.disk"),
                ] {
                    assert_eq!(at(value, &list), Some(&text(&name)));
                }
            }
            let left_out = at(value, &format!("{path}.disks_left_out"));
            assert_eq!(left_out, is_short.then_some(&Value::Integer(44)));
        }
    }
}

/// `MemoryMax=` of the service has to be enough.
#[test]
fn the_memory_for_the_jobs_has_a_limit() {
    let memory = [false, true].map(|fails| {
        let jobs = largest(32, fails);
        assert_eq!(jobs.all().len(), MAX_JOBS + MAX_LISTED);
        jobs.memory()
    });
    println!("{memory:?} bytes");
    assert!(memory.iter().all(|bytes| *bytes <= 192 * 1024));
    // A message that nobody can read is not kept.
    let jobs = Jobs::default();
    let job = jobs.begin_change(new(1, None), 0, Instant::now()).unwrap();
    let text = "x".repeat(1 << 20);
    jobs.finish_change(job.number, failed(&text), 0, Instant::now());
    assert!(jobs.memory() < 2048);
}

/// The request of these tests does not exist for a client.
#[test]
fn no_method_begins_a_change() {
    let capabilities = ask_capabilities();
    let definition = DEFINITION;
    for name in ["ChangeDevice", "AddDisk", "AddNic", "RemoveDevice"] {
        assert!(!capabilities.contains(name));
        assert!(!definition.contains(&format!("method {name}")));
        let request = format!(r#"{{"method":"{VM}.{name}"}}"#);
        let Answer::Reply(reply) = answer(request.as_bytes(), 0) else {
            panic!("{name}: there is no reply");
        };
        let (error, _) = read(&reply);
        assert_eq!(error.as_deref(), Some("org.varlink.service.MethodNotFound"));
    }
}

fn ask_capabilities() -> String {
    let (_, answering) = running_vm();
    String::from_utf8(ask(&answering, &asked(Question::Capabilities))).unwrap()
}

/// The commands of a release that knows only saves, `TIVISOR_OLD_CLIENT`, while there are changes.
#[test]
#[ignore = "needs the program of a release"]
fn an_older_client_works_while_there_are_changes() {
    let Some(program) = std::env::var_os("TIVISOR_OLD_CLIENT") else {
        println!("NOT TESTED: TIVISOR_OLD_CLIENT does not name the program of a release");
        return;
    };
    let model = Arc::new(Model::new(machine(VmState::Running, None)));
    let jobs = model.jobs.clone();
    let status = Arc::clone(&model.status);
    *model.save.lock().unwrap() = Box::new(move |files, _, _| {
        // Long enough that the client has to ask for the job more than once.
        thread::sleep(Duration::from_secs(1));
        files.state.write_all_at(b"state", 0).unwrap();
        files.ram.write_all_at(b"ram", 0).unwrap();
        *status.lock().unwrap() = machine(VmState::Paused, None);
        Ok(super::operations::saved())
    });
    *model.unchanged_since.lock().unwrap() = Some(SavedMoment::default());
    for port in 1..=4 {
        jobs.begin_change(new(port, None), 0, Instant::now())
            .unwrap();
    }
    jobs.finish_change(2, failed("why"), 0, Instant::now());
    let server = Running::with_shared(Arc::clone(&model) as _);
    let directory = Directory::for_sockets();
    let saved = directory.0.join("saved");
    let run = |arguments: &[&str]| {
        let mut command = std::process::Command::new(&program);
        let output = command
            .args(arguments)
            .arg("--api")
            .arg(&server.path)
            .output()
            .unwrap();
        println!("{arguments:?}: {output:?}");
        output
    };
    let status = run(&["status"]);
    assert!(status.status.success());
    let output = run(&["save", saved.to_str().unwrap()]);
    assert!(output.status.success());
    assert_eq!(std::fs::read(saved.join("state")).unwrap(), b"state");
    assert!(jobs.last_success().is_some());
    assert!(run(&["status"]).status.success());
    // One of the changes has no saved data, and the job of the save is not hidden.
    let terminate = |job| run(&["terminate", "--instance", "00ff", "--unchanged-since", job]);
    assert!(!terminate("job-1").status.success());
    assert!(model.ends.lock().unwrap().is_empty());
    assert!(terminate("job-5").status.success());
    assert_eq!(model.ends.lock().unwrap().len(), 1);
}
