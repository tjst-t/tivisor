//! `Save` and the jobs, with a VM that only the test knows.

use std::fs::{File, OpenOptions};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::sync::Mutex;

use super::operations::{Gate, Model, ask, error_of, machine, paused_by, saved, with_id};
use super::vm::{asked, at, read, text};
use super::*;
use crate::api::Status;
use crate::api::Vm;
use crate::api::control::{Answering, Next, Reply};
use crate::api::descriptors::Descriptor;
use crate::api::jobs::MAX_JOBS;
use crate::api::records::KEPT;
use crate::api::request::{Asked, Question, SAVE_TIMEOUT};
use crate::api::stream::{Closing, Received, Stream};
use crate::blockers::{Blocker, Code};
use crate::device_names::DeviceNames;
use crate::devices::{NotStopped, Unfinished};
use crate::json::Value;
use crate::machine::{Activity, LateAnswer, OperationError, PauseReasons, VmState};
use crate::pci::PciSlot;
use crate::pci::{PartlyRecorded, RecordedContent};
use crate::save::{SaveError, Saved, SavedMoment, Success};
use crate::saved::SavedId;
use crate::saved::{RamFileError, SavedStateError};

const SAVE: Question = Question::Save {
    state: 0,
    ram: 1,
    timeout: SAVE_TIMEOUT,
};

/// A new file, which is only in memory.
fn memfd() -> File {
    // SAFETY: the name is a valid string, and the result is a new descriptor.
    unsafe {
        let fd = libc::memfd_create(c"saved".as_ptr(), libc::MFD_CLOEXEC);
        assert!(fd >= 0, "{}", io::Error::last_os_error());
        File::from_raw_fd(fd)
    }
}

/// These files, as a client would send them.
fn sent(files: &[&File]) -> Vec<Descriptor> {
    // They are closed when the thread has got the last one.
    sent_to(files, &Closer::new().unwrap())
}

fn sent_to(files: &[&File], closer: &Closer) -> Vec<Descriptor> {
    let (client, server) = UnixStream::pair().unwrap();
    let numbers: Vec<_> = files.iter().map(|file| file.as_raw_fd()).collect();
    send_descriptors(&client, b"a", &numbers).unwrap();
    let mut stream = Stream::new(server.into(), closer);
    let received = stream.receive(&mut [0], |_| true).unwrap();
    // The other thread does not get the connection.
    assert_eq!(stream.close(), Closing::Done);
    match received {
        Received::Data { descriptors, .. } => descriptors,
        received => panic!("{received:?}"),
    }
}

pub(super) fn two_files() -> Vec<Descriptor> {
    let [state, ram] = [0; 2].map(|_| memfd());
    sent(&[&state, &ram])
}

pub(super) fn with_two(question: Question, id: &str) -> Asked {
    Asked {
        descriptors: 2,
        ..with_id(question, id)
    }
}

/// The reply to a save, which also ends on this thread.
pub(super) fn save(answering: &Answering, asked: &Asked, files: Vec<Descriptor>) -> Vec<u8> {
    let before = match answering.answer(asked) {
        Next::Reply(Reply::Send(reply)) => return reply,
        Next::Reply(_) => panic!("{asked:?}: there is no reply"),
        Next::Operate(before) => before,
    };
    let mut replies = Vec::new();
    answering.operate(asked, files, &before, &mut |reply| replies.push(reply));
    let [Reply::Send(_)] = &replies[..] else {
        panic!("{asked:?}: {} replies", replies.len());
    };
    let Some(Reply::Send(reply)) = replies.pop() else {
        unreachable!();
    };
    reply
}

/// The members of a job, one after the other. Also checks the reply against the definition.
#[track_caller]
fn job(answering: &Answering, number: u64) -> String {
    let question = Question::GetJob { number };
    let reply = ask(answering, &asked(question));
    match error_of(question, &reply) {
        Some(error) => error,
        None => describe(&read(&reply).1),
    }
}

fn describe(reply: &Value) -> String {
    let names = [
        "id",
        "request_id",
        "state",
        "done_bytes",
        "total_bytes",
        "boot",
        "disks_not_flushed.0",
        "disks_partly_recorded.0.disk",
        "disks_partly_recorded.0.recorded",
        "disks_partly_recorded.0.chosen",
        "error.code",
        "error.retry",
        "error.device",
        "error.blockers.0.code",
    ];
    let values = names.iter().filter_map(|name| {
        let value = at(reply, &format!("job.{name}"))?;
        Some(match value {
            Value::String(text) => text.clone(),
            Value::Integer(number) => number.to_string(),
            value => panic!("{value:?}"),
        })
    });
    values.collect::<Vec<_>>().join(" ")
}

/// The kind, the code and the job of all events.
pub(super) fn events(model: &Model) -> Vec<String> {
    let message = model.events.after(0).write().unwrap().message;
    let (_, parameters) = read(&message);
    let Some(Value::Array(events)) = at(&parameters, "events") else {
        panic!("{parameters:?}");
    };
    let of_event = |event: &Value| {
        let members = ["kind", "code", "job"].map(|name| match at(event, name) {
            Some(Value::String(text)) => text.clone(),
            _ => "-".into(),
        });
        members.join(" ")
    };
    events.iter().map(of_event).collect()
}

pub(super) fn running_vm() -> (Arc<Model>, Answering) {
    let mut now = machine(VmState::Running, None);
    now.names.push((2.into(), "disks/disk0".into()));
    let model = Arc::new(Model::new(now));
    let answering = Answering::new(Arc::clone(&model) as _);
    (model, answering)
}

pub(super) fn error(
    answering: &Answering,
    asked: &Asked,
    files: Vec<Descriptor>,
) -> Option<String> {
    error_of(asked.question, &save(answering, asked, files))
}

#[test]
fn a_save_writes_the_files_of_the_client_and_is_a_job() {
    let (model, answering) = running_vm();
    let [state, ram] = [0; 2].map(|_| memfd());
    let shared = Arc::clone(&model);
    *model.save.lock().unwrap() = Box::new(move |files, canceled, progress| {
        files.state.write_all_at(b"state", 0).unwrap();
        files.ram.write_all_at(b"ram", 0).unwrap();
        assert!(!canceled());
        progress.set(1 << 20);
        assert!(shared.jobs.running().is_some());
        Ok(saved())
    });
    let first = Asked {
        // The numbers count, and not the order.
        question: Question::Save {
            state: 1,
            ram: 0,
            timeout: Duration::from_millis(1234),
        },
        ..with_two(SAVE, "a")
    };
    let reply = save(&answering, &first, sent(&[&ram, &state]));
    assert_eq!(error_of(first.question, &reply), None);
    // The reply comes before the save has begun.
    assert_eq!(describe(&read(&reply).1), "job-1 a running 0 67108864");
    assert_eq!(fs_text(&state), "state");
    assert_eq!(fs_text(&ram), "ram");
    assert_eq!(*model.timeouts(), [Duration::from_millis(1234)]);
    let expected = "job-1 a succeeded 1048576 67108864 0";
    assert_eq!(job(&answering, 1), expected);
    assert_eq!(events(&model), ["job running job-1", "job succeeded job-1"]);

    // Whoever has not received the reply gets the newest state, also with other descriptors or
    // without any, and nothing is done.
    for (count, files) in [(2, two_files()), (0, Vec::new())] {
        let again = Asked {
            descriptors: count,
            ..first.clone()
        };
        let reply = save(&answering, &again, files);
        assert_eq!(describe(&read(&reply).1), expected);
    }
    assert_eq!(events(&model).len(), 2);
    let other = with_two(SAVE, "a");
    let reused = error(&answering, &other, two_files());
    assert_eq!(reused.as_deref(), Some("RequestIdReused"));
    assert_eq!(error(&answering, &with_two(SAVE, "b"), two_files()), None);
    assert_eq!(job(&answering, 2), "job-2 b succeeded 1048576 67108864 0");
    let list = ask(&answering, &asked(Question::ListJobs));
    assert_eq!(error_of(Question::ListJobs, &list), None);
    let (_, list) = read(&list);
    for (path, expected) in [("0", Some("job-1")), ("1", Some("job-2")), ("2", None)] {
        let id = at(&list, &format!("jobs.{path}.id"));
        assert_eq!(id, expected.map(text).as_ref());
    }
}

fn fs_text(file: &File) -> String {
    let mut data = vec![0; file.metadata().unwrap().len() as usize];
    file.read_exact_at(&mut data, 0).unwrap();
    String::from_utf8(data).unwrap()
}

/// The table of 6.2.
#[test]
fn each_state_allows_a_save_or_not() {
    use VmState::{Ended, Failed, NotStarted, Paused, Prepared, Running};
    let blocked = |status: Status, code| Status {
        blockers: vec![Blocker::new(code, None, None)],
        ..status
    };
    let shutting_down = Status {
        is_shutting_down: true,
        ..machine(Running, None)
    };
    let busy = Some("OperationBlocked busy");
    for (now, expected) in [
        (machine(NotStarted, None), Some("NotAllowed")),
        (
            blocked(machine(Prepared, None), Code::VmNotResumed),
            Some("OperationBlocked vm_not_resumed"),
        ),
        (machine(Running, None), None),
        (machine(Paused, None), None),
        (machine(Running, Some(Activity::Resetting)), None),
        (machine(Paused, Some(Activity::Resetting)), None),
        // The VM does not always tell it in the list yet.
        (machine(Running, Some(Activity::Pausing)), busy),
        (machine(Paused, Some(Activity::Resuming)), busy),
        (machine(Paused, Some(Activity::Saving)), busy),
        (
            blocked(machine(Paused, Some(Activity::Saving)), Code::Busy),
            busy,
        ),
        (shutting_down, Some("Ending")),
        (machine(Paused, Some(Activity::Ending)), Some("Ending")),
        (
            blocked(machine(Failed, None), Code::VmFailed),
            Some("OperationBlocked vm_failed"),
        ),
        (machine(Ended, None), Some("NotAllowed")),
        (
            blocked(machine(Running, None), Code::MachineNotSaveable),
            Some("OperationBlocked machine_not_saveable"),
        ),
        (
            blocked(machine(Paused, None), Code::FailedIoHeld),
            Some("OperationBlocked failed_io_held"),
        ),
        // This only prevents a migration.
        (
            blocked(machine(Running, None), Code::DeviceNoDirtyLog),
            None,
        ),
    ] {
        let model = Arc::new(Model::new(now.clone()));
        let answering = Answering::new(Arc::clone(&model) as _);
        let result = error(&answering, &with_two(SAVE, "a"), two_files());
        assert_eq!(result.as_deref(), expected, "{now:?}");
        assert_eq!(model.timeouts().len(), usize::from(expected.is_none()));
        assert_eq!(events(&model).is_empty(), expected.is_some());
        // The jobs can be read and canceled in every state.
        for question in [
            Question::GetJob { number: 7 },
            Question::CancelJob { number: 7 },
        ] {
            let reply = ask(&answering, &asked(question));
            assert_eq!(error_of(question, &reply).as_deref(), Some("JobNotFound"));
        }
        let list = ask(&answering, &asked(Question::ListJobs));
        assert_eq!(error_of(Question::ListJobs, &list), None);
    }
}

/// Nothing is written to a file that the client may not mean, and the VM does not even pause.
#[test]
fn a_file_that_is_not_new_is_rejected_before_the_vm_is_asked() {
    let directory = Directory::for_sockets();
    let path = directory.0.join("file");
    let open = |flags: i32, options: &mut OpenOptions| {
        let _ = std::fs::remove_file(&path);
        File::create(&path).unwrap();
        options.custom_flags(flags).open(&path).unwrap()
    };
    let new = || memfd();
    let full = new();
    full.write_all_at(b"data", 0).unwrap();
    let (pipe, socket) = (std::io::pipe().unwrap(), UnixStream::pair().unwrap());
    let ram = "RAM";
    let mut cases: Vec<(&str, Vec<File>, String)> = Vec::new();
    for (reason, make) in [
        ("not_a_regular_file", File::from(OwnedFd::from(pipe.1))),
        ("not_a_regular_file", File::from(OwnedFd::from(socket.0))),
        ("not_a_regular_file", File::open("/dev/null").unwrap()),
        ("not_a_regular_file", File::open("/").unwrap()),
        ("wrong_access", open(0, File::options().read(true))),
        (
            "wrong_access",
            open(libc::O_PATH, File::options().read(true)),
        ),
        ("append", open(0, File::options().append(true))),
        (
            "append",
            open(libc::O_APPEND, File::options().read(true).write(true)),
        ),
        ("not_empty", full.try_clone().unwrap()),
    ] {
        let second = make.try_clone().unwrap();
        cases.push((
            reason,
            vec![make, new()],
            format!("state_descriptor {reason}"),
        ));
        cases.push((ram, vec![new(), second], format!("ram_descriptor {reason}")));
    }
    // Not every file system has direct I/O.
    let direct = File::options()
        .write(true)
        .custom_flags(libc::O_DIRECT)
        .open(&path);
    if let Ok(direct) = direct {
        let expected = "state_descriptor direct".to_owned();
        cases.push(("direct", vec![direct, new()], expected));
    } else {
        println!("NOT TESTED: direct I/O");
    }
    let same = new();
    let again = same.try_clone().unwrap();
    let expected = "ram_descriptor same_file".to_owned();
    cases.push(("same", vec![same, again], expected));
    let one = open(0, File::options().write(true));
    let other = File::options().read(true).write(true).open(&path).unwrap();
    let expected = "ram_descriptor same_file".to_owned();
    cases.push(("two names", vec![one, other], expected));

    let (model, answering) = running_vm();
    for (case, files, expected) in cases {
        let files: Vec<_> = files.iter().collect();
        // The same ID can be used again, because nothing has happened.
        let result = error(&answering, &with_two(SAVE, "a"), sent(&files));
        let expected = format!("DescriptorRejected {expected}");
        assert_eq!(result.as_deref(), Some(&*expected), "{case}");
    }
    assert_eq!(model.timeouts().len(), 0);
    assert!(events(&model).is_empty());
    assert_eq!(fs_text(&full), "data");
    // A file that is only for writing is enough.
    let files = [0; 2].map(|_| open(0, File::options().write(true)));
    let [state, ram] = &files;
    assert_eq!(
        error(&answering, &with_two(SAVE, "a"), sent(&[state, ram])),
        None
    );
}

#[test]
fn the_indices_have_to_fit_to_the_descriptors() {
    let (model, answering) = running_vm();
    let file = memfd();
    for (state, ram, count, expected) in [
        (0, 1, 0, "state_descriptor missing"),
        (0, 1, 1, "ram_descriptor missing"),
        (2, 0, 2, "state_descriptor missing"),
        (0, u64::MAX, 2, "ram_descriptor missing"),
        (0, 1, 3, "extra"),
        (2, 3, 4, "extra"),
        (0, 0, 1, "ram_descriptor same_file"),
        (1, 1, 2, "ram_descriptor same_file"),
    ] {
        let question = Question::Save {
            state,
            ram,
            timeout: SAVE_TIMEOUT,
        };
        let asked = Asked {
            descriptors: count,
            ..with_id(question, "a")
        };
        let result = error(&answering, &asked, sent(&vec![&file; count]));
        let expected = format!("DescriptorRejected {expected}");
        assert_eq!(result.as_deref(), Some(&*expected), "{state} {ram} {count}");
    }
    // The state is checked first, and then nobody looks at the files.
    *model.status.lock().unwrap() = machine(VmState::Ended, None);
    let result = error(&answering, &with_two(SAVE, "a"), sent(&[&file]));
    assert_eq!(result.as_deref(), Some("NotAllowed"));
}

/// Every error of a save has a name for programs.
#[test]
fn a_save_that_fails_or_is_canceled_tells_why() {
    let io = || io::Error::from_raw_os_error(libc::ENOSPC);
    let unfinished = Unfinished {
        slot: 2.into(),
        since: None,
    };
    let blocker = Blocker::new(Code::FailedIoHeld, Some(2.into()), None);
    let not_flushed = SaveError::Flush {
        slot: 2.into(),
        error: "bad".into(),
    };
    // Whether a later end of the VM loses data.
    for (error, expected, is_loss) in [
        (
            SaveError::Ram(RamFileError::Io(io())),
            "failed 0 67108864 FileNotWritten after_change",
            true,
        ),
        (
            SaveError::State(SavedStateError::Io(io())),
            "failed 0 67108864 FileNotWritten after_change",
            true,
        ),
        (
            SaveError::File(io()),
            "failed 0 67108864 FileNotWritten after_change",
            true,
        ),
        (
            SaveError::Operation(OperationError::TimedOut(LateAnswer::NextVm)),
            "failed 0 67108864 TimedOut now",
            true,
        ),
        (
            SaveError::Devices(NotStopped::Unfinished(vec![unfinished])),
            "failed 0 67108864 TimedOut now disks/disk0",
            true,
        ),
        (
            not_flushed,
            "failed 0 67108864 DiskNotFlushed after_change disks/disk0",
            true,
        ),
        (
            SaveError::Blocked(vec![blocker]),
            "failed 0 67108864 OperationBlocked after_change failed_io_held",
            true,
        ),
        (
            SaveError::Id(io()),
            "failed 0 67108864 Internal never",
            true,
        ),
        (SaveError::Reset, "canceled 0 67108864 Reset now", false),
        (
            SaveError::Canceled,
            "canceled 0 67108864 Ending never",
            true,
        ),
        (
            SaveError::Operation(OperationError::Ended),
            "canceled 0 67108864 Ending never",
            true,
        ),
    ] {
        let (model, answering) = running_vm();
        let name = error.to_string();
        let mut error = Some(error);
        *model.save.lock().unwrap() = Box::new(move |_, _, _| Err(error.take().unwrap()));
        assert_eq!(
            self::error(&answering, &with_two(SAVE, "a"), two_files()),
            None
        );
        assert_eq!(job(&answering, 1), format!("job-1 a {expected}"), "{name}");
        let state = expected.split(' ').next().unwrap();
        let expected = ["job running job-1".into(), format!("job {state} job-1")];
        assert_eq!(events(&model), expected);
        assert_eq!(model.jobs.loss(0).is_some(), is_loss, "{name}");
        // The VM was reset since then, so its data are something else.
        assert_eq!(model.jobs.loss(1), None);
        // It is the same request, and the client can see what has happened.
        assert_eq!(
            self::error(&answering, &with_two(SAVE, "a"), two_files()),
            None
        );
        assert_eq!(events(&model).len(), 2);
    }
}

/// The end of the VM without good data has to be noticed, but not one that the operator wants.
#[test]
fn only_a_success_or_a_resume_makes_up_for_a_save_that_has_failed() {
    let (model, answering) = running_vm();
    let result = Arc::new(Mutex::new(None::<SaveError>));
    let next = Arc::clone(&result);
    *model.save.lock().unwrap() =
        Box::new(move |_, _, _| next.lock().unwrap().take().map_or(Ok(saved()), Err));
    let mut count = 0;
    let mut try_to_save = |error| {
        *result.lock().unwrap() = error;
        count += 1;
        let asked = with_two(SAVE, &count.to_string());
        assert_eq!(self::error(&answering, &asked, two_files()), None);
        model.jobs.loss(0).is_some()
    };
    let failure = || Some(SaveError::Ram(RamFileError::Canceled));
    assert!(try_to_save(failure()));
    assert!(!try_to_save(None));
    assert!(try_to_save(failure()));
    // This one was stopped by somebody, but there is still no good save.
    assert!(try_to_save(Some(SaveError::Reset)));
    *model.status.lock().unwrap() = machine(VmState::Paused, None);
    let resume = with_id(
        Question::Resume {
            reasons: PauseReasons::OPERATOR,
            timeout: SAVE_TIMEOUT,
        },
        "resume",
    );
    assert_eq!(error_of(resume.question, &ask(&answering, &resume)), None);
    assert_eq!(model.jobs.loss(0), None);
}

/// While the operator's own pause stays, a resume for the disks does not mean that the operator does
/// not want the save any more.
#[test]
fn a_resume_for_the_disks_only_makes_up_for_a_failed_save_if_nobody_else_has_paused() {
    let [operator, disk_error] = [PauseReasons::OPERATOR, PauseReasons::DISK_ERROR];
    let both = PauseReasons {
        operator: true,
        disk_error: true,
    };
    for (now, reasons, is_loss) in [
        (both, disk_error, true),
        (both, operator, false),
        (both, both, false),
        (disk_error, disk_error, false),
    ] {
        let (model, answering) = running_vm();
        *model.save.lock().unwrap() =
            Box::new(|_, _, _| Err(SaveError::Ram(RamFileError::Canceled)));
        let asked = with_two(SAVE, "save");
        assert_eq!(error(&answering, &asked, two_files()), None);
        assert!(model.jobs.loss(0).is_some());
        *model.status.lock().unwrap() = paused_by(now, VmState::Paused, None);
        let timeout = SAVE_TIMEOUT;
        let resume = with_id(Question::Resume { reasons, timeout }, "resume");
        assert_eq!(error_of(resume.question, &ask(&answering, &resume)), None);
        let name = format!("{now:?} {reasons:?}");
        assert_eq!(model.jobs.loss(0).is_some(), is_loss, "{name}");
    }
}

/// The client can end it, and only sees the result later.
#[test]
fn a_job_can_be_canceled_while_it_runs() {
    let (model, answering) = running_vm();
    let begun = Arc::<Gate>::default();
    let for_save = Arc::clone(&begun);
    *model.save.lock().unwrap() = Box::new(move |_, canceled, _| {
        for_save.open();
        let start = Instant::now();
        while !canceled() {
            assert!(start.elapsed() < TIMEOUT);
            thread::yield_now();
        }
        Err(SaveError::Canceled)
    });
    let first = with_two(SAVE, "a");
    thread::scope(|scope| {
        let saving = scope.spawn(|| save(&answering, &first, two_files()));
        begun.wait();
        // Nothing else that needs the VM can begin, and the errors tell which job it is.
        let pause = with_id(
            Question::Pause {
                timeout: SAVE_TIMEOUT,
            },
            "b",
        );
        let status = model.status.lock().unwrap().clone();
        *model.status.lock().unwrap() = Status {
            job: model.jobs.running(),
            ..status
        };
        for (asked, member) in [(&pause, "job"), (&with_two(SAVE, "b"), "blockers.0.job")] {
            let reply = ask(&answering, asked);
            assert!(error_of(asked.question, &reply).is_some());
            assert_eq!(at(&read(&reply).1, member), Some(&text("job-1")));
        }
        let reply = ask(&answering, &asked(Question::ListJobs));
        let cancelable = Some(&Value::Boolean(true));
        assert_eq!(at(&read(&reply).1, "jobs.0.cancelable"), cancelable);
        let cancel = Question::CancelJob { number: 1 };
        // Nobody needs the reply.
        let oneway = Asked {
            wants_reply: false,
            ..asked(cancel)
        };
        assert!(matches!(
            answering.answer(&oneway),
            Next::Reply(Reply::Nothing)
        ));
        saving.join().unwrap();
        // It is too late now, and the reply tells it.
        let reply = ask(&answering, &asked(cancel));
        assert_eq!(error_of(cancel, &reply), None);
        let expected = "job-1 a canceled 0 67108864 Canceled now";
        assert_eq!(describe(&read(&reply).1), expected);
        assert_eq!(
            at(&read(&reply).1, "job.cancelable"),
            Some(&Value::Boolean(false))
        );
    });
    // This is what the client wanted.
    assert_eq!(model.jobs.loss(0), None);
}

/// Whatever the thread of the save does after that, the first decision counts.
#[test]
fn the_end_of_the_process_decides_about_a_job_that_runs() {
    for is_canceled in [false, true] {
        let (model, answering) = running_vm();
        let shared = Arc::clone(&model);
        *model.save.lock().unwrap() = Box::new(move |_, canceled, _| {
            if is_canceled {
                shared.jobs.cancel(1).unwrap();
            }
            let start = Instant::now();
            shared.jobs.wait(Duration::from_millis(1));
            assert!(start.elapsed() >= Duration::from_millis(1));
            shared.jobs.end(0);
            shared
                .events
                .add_end(0, crate::api::EndReason::Terminated, None);
            assert_eq!(canceled(), is_canceled);
            Ok(saved())
        });
        assert_eq!(error(&answering, &with_two(SAVE, "a"), two_files()), None);
        let expected = match is_canceled {
            true => "job-1 a canceled 0 67108864 Canceled now",
            false => "job-1 a canceled 0 67108864 Ending never",
        };
        assert_eq!(job(&answering, 1), expected);
        assert_eq!(model.jobs.loss(0).is_some(), !is_canceled);
        let expected = [
            "job running job-1",
            "job canceled job-1",
            "ended terminated -",
        ];
        assert_eq!(events(&model), expected);
        // The state can still be an old one for the thread.
        let late = error(&answering, &with_two(SAVE, "b"), two_files());
        assert_eq!(late.as_deref(), Some("Ending"));
        model.jobs.wait(TIMEOUT);
    }
}

/// Its files are complete, and the VM is gone, so nothing else has the data.
#[test]
fn a_vm_that_was_saved_before_the_end_of_the_process_is_a_success() {
    for is_canceled in [false, true] {
        let (model, answering) = running_vm();
        let shared = Arc::clone(&model);
        *model.save.lock().unwrap() = Box::new(move |_, _, progress| {
            let saved = saved_at(0, 7);
            assert!(progress.succeed(Success {
                moment: saved.moment,
                id: saved.id,
                disks_not_flushed: vec![2.into()],
                disks_partly_recorded: Vec::new(),
            }));
            if is_canceled {
                shared.jobs.cancel(1).unwrap();
            }
            shared.jobs.end(0);
            Ok(saved)
        });
        assert_eq!(error(&answering, &with_two(SAVE, "a"), two_files()), None);
        let ended = job(&answering, 1);
        assert!(ended.starts_with("job-1 a succeeded"), "{ended}");
        let moment = SavedMoment { boot: 0, stop: 7 };
        assert_eq!(model.jobs.get(1).unwrap().moment(), Some(moment));
        assert_eq!(model.jobs.loss(0), None);
        assert_eq!(events(&model), ["job running job-1", "job succeeded job-1"]);
    }
}

#[test]
fn a_defect_during_a_save_ends_the_job() {
    let (model, answering) = running_vm();
    let mut is_first = true;
    *model.save.lock().unwrap() = Box::new(move |_, _, _| {
        assert!(!std::mem::take(&mut is_first), "as the test wants");
        Ok(saved())
    });
    assert_eq!(error(&answering, &with_two(SAVE, "a"), two_files()), None);
    assert_eq!(
        job(&answering, 1),
        "job-1 a failed 0 67108864 Internal never"
    );
    assert_eq!(error(&answering, &with_two(SAVE, "b"), two_files()), None);
    assert_eq!(job(&answering, 2), "job-2 b succeeded 0 67108864 0");
}

/// The files are complete then, and can become the only data of the guest.
#[test]
fn a_defect_after_the_vm_was_saved_does_not_hide_the_success() {
    let (model, answering) = running_vm();
    *model.save.lock().unwrap() = Box::new(|_, _, progress| {
        let moment = saved_at(0, 7).moment;
        let disks_not_flushed = vec![2.into()];
        assert!(progress.succeed(Success {
            moment,
            id: SavedId([7; 16]),
            disks_not_flushed,
            disks_partly_recorded: Vec::new(),
        }));
        panic!("as the test wants");
    });
    assert_eq!(error(&answering, &with_two(SAVE, "a"), two_files()), None);
    let ended = job(&answering, 1);
    assert!(ended.starts_with("job-1 a succeeded"), "{ended}");
    assert!(ended.ends_with("disks/disk0"), "{ended}");
    assert_eq!(model.jobs.loss(0), None);
}

/// Whatever happens to the slot later, the warning is about the disk that was saved.
#[test]
fn a_job_keeps_the_names_of_its_devices() {
    let (model, answering) = running_vm();
    model.names.add(2.into(), "nics/before");
    let slots = [2, 9].map(PciSlot::from);
    let content = RecordedContent {
        recorded: 1,
        chosen: 2,
    };
    let names = model.names.clone();
    *model.save.lock().unwrap() = Box::new(move |_, _, progress| {
        let slot = slots[0];
        // The slot gets another device before the VM has stopped.
        names.add(slot, "disks/disk0");
        progress.read_names();
        Ok(Saved {
            disks_not_flushed: slots.into(),
            disks_partly_recorded: vec![PartlyRecorded { slot, content }],
            ..saved()
        })
    });
    assert_eq!(error(&answering, &with_two(SAVE, "a"), two_files()), None);
    *model.save.lock().unwrap() = Box::new(move |_, _, _| {
        Err(SaveError::Flush {
            slot: slots[0],
            error: "why".into(),
        })
    });
    assert_eq!(error(&answering, &with_two(SAVE, "b"), two_files()), None);
    *model.save.lock().unwrap() = Box::new(move |_, _, _| {
        Err(SaveError::Blocked(vec![Blocker::new(
            Code::FailedIoHeld,
            Some(slots[0]),
            None,
        )]))
    });
    assert_eq!(error(&answering, &with_two(SAVE, "c"), two_files()), None);
    let first = "job-1 a succeeded 0 67108864 0 disks/disk0 disks/disk0 1 2";
    let second = "job-2 b failed 0 67108864 DiskNotFlushed after_change disks/disk0";
    for change in 0..3 {
        match change {
            0 => {}
            1 => drop(model.names.add(slots[0], "nics/nic7")),
            _ => model.names.remove(slots[0]),
        }
        model.status.lock().unwrap().names = model.names.all();
        assert_eq!(job(&answering, 1), first);
        assert_eq!(job(&answering, 2), second);
        let list = read(&ask(&answering, &asked(Question::ListJobs))).1;
        // Nobody knows the name of this one. It must not be left out.
        for (path, name) in [("0", "disks/disk0"), ("1", "PCI slot 9")] {
            let found = at(&list, &format!("jobs.0.disks_not_flushed.{path}"));
            assert_eq!(found, Some(&text(name)));
        }
        let found = at(&list, "jobs.1.error.device");
        assert_eq!(found, Some(&text("disks/disk0")));
        let blocked = read(&ask(&answering, &asked(Question::GetJob { number: 3 }))).1;
        let found = at(&blocked, "job.error.blockers.0.device");
        assert_eq!(found, Some(&text("disks/disk0")));
    }
}

/// A success does not hide that the disks can lack data.
#[test]
fn a_success_tells_which_disks_were_not_flushed() {
    let (model, answering) = running_vm();
    *model.save.lock().unwrap() = Box::new(|_, _, _| {
        Ok(Saved {
            disks_not_flushed: vec![2.into()],
            ..saved()
        })
    });
    assert_eq!(error(&answering, &with_two(SAVE, "a"), two_files()), None);
    let expected = "job-1 a succeeded 0 67108864 0 disks/disk0";
    assert_eq!(job(&answering, 1), expected);
}

/// Otherwise nobody would know before the restore that it cannot find a wrong disk.
#[test]
fn a_success_tells_which_disks_were_partly_recorded() {
    let (model, answering) = running_vm();
    *model.save.lock().unwrap() = Box::new(|_, _, _| {
        let content = RecordedContent {
            recorded: 3,
            chosen: 210,
        };
        Ok(Saved {
            disks_partly_recorded: vec![PartlyRecorded {
                slot: 2.into(),
                content,
            }],
            ..saved()
        })
    });
    assert_eq!(error(&answering, &with_two(SAVE, "a"), two_files()), None);
    let expected = "job-1 a succeeded 0 67108864 0 disks/disk0 3 210";
    assert_eq!(job(&answering, 1), expected);
}

/// The VM can be reset before it is paused, and also just after the save has succeeded. Only the save
/// itself knows which one it was.
#[test]
fn a_success_tells_which_vm_was_saved() {
    let (model, answering) = running_vm();
    let status = Arc::clone(&model.status);
    *model.save.lock().unwrap() = Box::new(move |_, _, _| {
        let Vm::Created(vm) = &mut status.lock().unwrap().vm else {
            unreachable!();
        };
        vm.boot += 3;
        Ok(saved_at(2, 1))
    });
    assert_eq!(error(&answering, &with_two(SAVE, "a"), two_files()), None);
    let expected = "job-1 a succeeded 0 67108864 2";
    assert_eq!(job(&answering, 1), expected);
}

/// A save without a problem, of the VM with this number.
fn saved_at(boot: u64, stop: u64) -> Saved {
    Saved {
        moment: SavedMoment { boot, stop },
        ..saved()
    }
}

/// Somebody who ends the VM because of its saved data would otherwise lose what it has done since
/// then.
#[test]
fn the_end_can_depend_on_whether_the_vm_has_continued_since_a_save() {
    let (model, answering) = running_vm();
    let shared = Arc::clone(&model);
    let mut stops = 0;
    *model.save.lock().unwrap() = Box::new(move |_, _, _| {
        stops += 1;
        let saved = saved_at(0, stops);
        *shared.unchanged_since.lock().unwrap() = Some(saved.moment);
        Ok(saved)
    });
    let end = |number| {
        let question = Question::Terminate {
            unchanged_since: Some(number),
        };
        error_of(question, &ask(&answering, &asked(question)))
    };
    let unchanged = |number| {
        let reply = ask(&answering, &asked(Question::GetJob { number }));
        match at(&read(&reply).1, "job.vm_unchanged") {
            Some(Value::Boolean(is_unchanged)) => Some(*is_unchanged),
            None | Some(Value::Null) => None,
            other => panic!("{other:?}"),
        }
    };
    assert_eq!(end(1).as_deref(), Some("JobNotFound"));
    assert_eq!(end(0).as_deref(), Some("JobNotFound"));
    for id in ["a", "b"] {
        assert_eq!(error(&answering, &with_two(SAVE, id), two_files()), None);
    }
    let changed = Some("ChangedSinceSave");
    assert_eq!(end(1).as_deref(), changed);
    assert_eq!([unchanged(1), unchanged(2)], [Some(false), Some(true)]);
    // The data are the same, whatever the VM does.
    let has_id = |number| {
        let reply = ask(&answering, &asked(Question::GetJob { number }));
        let reply = read(&reply).1;
        assert_eq!(at(&reply, "job.saved_id"), Some(&text(&"07".repeat(16))));
    };
    has_id(1);
    has_id(2);
    let list = ask(&answering, &asked(Question::ListJobs));
    for (i, expected) in [(0, false), (1, true)] {
        let (_, list) = read(&list);
        let found = at(&list, &format!("jobs.{i}.vm_unchanged"));
        assert_eq!(found, Some(&Value::Boolean(expected)));
    }
    assert!(model.ends.lock().unwrap().is_empty());
    assert_eq!(end(2), None);
    let moment = SavedMoment { boot: 0, stop: 2 };
    assert_eq!(*model.ends.lock().unwrap(), [Some(moment)]);

    // A job without data is never enough, also if it still runs.
    let begun = Arc::<Gate>::default();
    let (for_save, end_it) = (Arc::clone(&begun), Arc::<Gate>::default());
    let is_over = Arc::clone(&end_it);
    *model.save.lock().unwrap() = Box::new(move |_, _, _| {
        for_save.open();
        is_over.wait();
        Err(SaveError::Reset)
    });
    thread::scope(|scope| {
        let third = with_two(SAVE, "c");
        let answering = &answering;
        let saving = scope.spawn(move || save(answering, &third, two_files()));
        begun.wait();
        let (while_it_runs, is_unchanged) = (end(3), unchanged(3));
        // The end would destroy the data that the client of the third one waits for.
        let of_another = end(2);
        end_it.open();
        saving.join().unwrap();
        assert_eq!(while_it_runs.as_deref(), changed);
        assert_eq!(is_unchanged, None);
        assert_eq!(of_another.as_deref(), Some("Busy save"));
    });
    // If the VM ends anyway, the data of the fourth one are lost already.
    let shutting_down = Status {
        is_shutting_down: true,
        ..machine(VmState::Paused, None)
    };
    for (id, now) in [
        ("ending", machine(VmState::Paused, Some(Activity::Ending))),
        ("ended", machine(VmState::Ended, None)),
        ("shutting down", shutting_down),
    ] {
        let status = Arc::clone(&model.status);
        let (answering_2, of_another) = (answering.clone(), Arc::<Mutex<_>>::default());
        let for_save = Arc::clone(&of_another);
        *model.save.lock().unwrap() = Box::new(move |_, _, _| {
            let before = std::mem::replace(&mut *status.lock().unwrap(), now.clone());
            let question = Question::Terminate {
                unchanged_since: Some(2),
            };
            let reply = ask(&answering_2, &asked(question));
            *for_save.lock().unwrap() = Some(error_of(question, &reply));
            *status.lock().unwrap() = before;
            Err(SaveError::Operation(OperationError::Ended))
        });
        assert_eq!(error(&answering, &with_two(SAVE, id), two_files()), None);
        assert_eq!(*of_another.lock().unwrap(), Some(None), "{id}");
        assert_eq!(model.ends.lock().unwrap().pop(), Some(Some(moment)));
    }
    assert_eq!(end(3).as_deref(), changed);
    assert_eq!(unchanged(3), None);
    assert_eq!(model.ends.lock().unwrap().len(), 1);

    // Without the condition, the VM ends in any case.
    *model.unchanged_since.lock().unwrap() = None;
    let question = Question::Terminate {
        unchanged_since: None,
    };
    assert_eq!(error_of(question, &ask(&answering, &asked(question))), None);
    assert_eq!(model.ends.lock().unwrap().last(), Some(&None));
}

/// Whoever learns the end of a job can ask for the next operation at once, and use the files.
#[test]
fn nothing_is_in_progress_when_the_end_of_a_job_is_told() {
    let (model, answering) = running_vm();
    let [state, ram] = [0; 2].map(|_| memfd());
    let (closer, closing) = Closer::stuck();
    let files = sent_to(&[&state, &ram], &closer);
    let mut closing = Some(closing);
    let (shared, other) = (Arc::clone(&model), answering.clone());
    let was_asked = Arc::new(Mutex::new(false));
    let for_save = Arc::clone(&was_asked);
    *model.save.lock().unwrap() = Box::new(move |_, _, _| {
        let (other, was_asked) = (other.clone(), Arc::clone(&for_save));
        let closing = closing.take().expect("there is one save");
        // The next one to look at the jobs is the end of this job.
        *shared.before_jobs.lock().unwrap() = Some(Box::new(move || {
            let pause = Question::Pause {
                timeout: SAVE_TIMEOUT,
            };
            assert!(matches!(other.answer(&asked(pause)), Next::Operate(_)));
            assert_eq!(
                closing.try_iter().count(),
                2,
                "the descriptors are given up"
            );
            *was_asked.lock().unwrap() = true;
        }));
        Ok(saved())
    });
    assert_eq!(error(&answering, &with_two(SAVE, "a"), files), None);
    assert!(*was_asked.lock().unwrap());
    assert_eq!(events(&model), ["job running job-1", "job succeeded job-1"]);
}

/// Otherwise somebody could not find out how the last save has ended.
#[test]
fn jobs_are_kept_for_some_time_and_then_there_is_room_again() {
    let jobs = crate::api::Jobs::default();
    let start = Instant::now();
    let ended = |number: u64| crate::api::jobs::Ended::Succeeded {
        disks_not_flushed: Vec::new(),
        disks_partly_recorded: Vec::new(),
        moment: SavedMoment::default(),
        id: SavedId([number as u8; 16]),
    };
    let saved_id = |number: u64| {
        let job = crate::api::request::answer_job(&jobs.get(number).unwrap(), &|_| true);
        match at(&read(&job.unwrap()).1, "job.saved_id") {
            Some(Value::String(id)) => id.clone(),
            other => panic!("{other:?}"),
        }
    };
    for number in 1..=MAX_JOBS as u64 {
        let job = jobs
            .begin("a", 1, 0, DeviceNames::default(), start)
            .unwrap();
        assert_eq!(job.number, number);
        let end = if number == 2 { start + KEPT } else { start };
        jobs.finish(number, ended(number), 0, end);
    }
    let last = start + KEPT - Duration::from_nanos(1);
    assert!(!jobs.has_room(last) && jobs.begin("a", 1, 0, DeviceNames::default(), last).is_err());
    assert!(jobs.get(1).is_some());
    assert!(jobs.has_room(start + KEPT));
    assert!(jobs.get(1).is_none() && jobs.get(2).is_some());
    // Somebody can still ask whether that VM has continued. It has no other name for the save.
    assert!(jobs.has_room(start + 10 * KEPT));
    let numbers = |jobs: &crate::api::Jobs| -> Vec<_> {
        (1..=20).filter(|n| jobs.get(*n).is_some()).collect()
    };
    assert_eq!(numbers(&jobs), [MAX_JOBS as u64]);
    assert_eq!(saved_id(MAX_JOBS as u64), "10".repeat(16));
    let job = jobs
        .begin("a", 1, 0, DeviceNames::default(), start + KEPT)
        .unwrap();
    assert_eq!(job.number, MAX_JOBS as u64 + 1);
    // However long it runs. Until it has succeeded, the last success is the one before it.
    assert!(jobs.has_room(start + 100 * KEPT));
    assert_eq!(numbers(&jobs), [MAX_JOBS as u64, job.number]);
    jobs.finish(job.number, ended(job.number), 0, start + 100 * KEPT);
    assert!(jobs.has_room(start + 101 * KEPT));
    assert_eq!(numbers(&jobs), [job.number]);
    assert_eq!(saved_id(job.number), "11".repeat(16));
    // The ownership record needs it at the end of the VM, whenever that is.
    assert!(jobs.last_success().is_some());
}

#[test]
fn too_many_jobs_are_refused() {
    let (model, answering) = running_vm();
    for i in 0..MAX_JOBS {
        let asked = with_two(SAVE, &i.to_string());
        assert_eq!(error(&answering, &asked, two_files()), None);
    }
    let more = error(&answering, &with_two(SAVE, "more"), two_files());
    assert_eq!(more.as_deref(), Some("TooManyRequests"));
    assert_eq!(model.timeouts().len(), MAX_JOBS);
}

/// With texts that need as much room as they can.
#[test]
fn the_list_of_the_largest_jobs_fits() {
    let jobs = crate::api::Jobs::default();
    let blocker = Blocker::new(
        Code::DeviceStateNotSaveable,
        Some(31.into()),
        Some(Instant::now()),
    );
    let names = DeviceNames::default();
    names.add(31.into(), "disks/disk31");
    for _ in 0..MAX_JOBS {
        let job = jobs.begin(&"a".repeat(64), u64::MAX, 0, names.clone(), Instant::now());
        let job = job.unwrap();
        job.progress.set(u64::MAX);
        let error = crate::api::jobs::JobError {
            slot: Some(31.into()),
            blockers: vec![blocker; 97],
            ..crate::api::jobs::JobError::new(
                "OperationBlocked",
                crate::api::request::Retry::AfterChange,
                "\u{1}€\"".repeat(5000),
            )
        };
        let ended = crate::api::jobs::Ended::Failed(error);
        jobs.finish(job.number, ended, 0, Instant::now());
    }
    let list = crate::api::request::answer_jobs(&jobs.all(), &|_| true).unwrap();
    let one = crate::api::request::answer_job(&jobs.all()[0], &|_| true).unwrap();
    println!("{} and {} bytes", list.len(), one.len());
    assert!(at(&read(&list).1, "jobs.15.error.message").is_some());
    assert_eq!(at(&read(&list).1, "jobs.0.error.blockers.0"), None);
    assert!(at(&read(&one).1, "job.error.blockers.96").is_some());
}

/// Every disk has a warning.
#[test]
fn the_list_of_the_largest_successes_fits() {
    let jobs = crate::api::Jobs::default();
    let slots = || (1..=30).map(PciSlot::from);
    let names = DeviceNames::default();
    slots().for_each(|n| drop(names.add(n, format!("disks/disk{n}"))));
    let content = RecordedContent {
        recorded: 362,
        chosen: 363,
    };
    for _ in 0..MAX_JOBS {
        let job = jobs.begin(&"a".repeat(64), u64::MAX, 0, names.clone(), Instant::now());
        let partly = slots().map(|slot| PartlyRecorded { slot, content });
        let ended = crate::api::jobs::Ended::Succeeded {
            disks_not_flushed: slots().collect(),
            disks_partly_recorded: partly.collect(),
            moment: SavedMoment::default(),
            id: SavedId([7; 16]),
        };
        jobs.finish(job.unwrap().number, ended, 0, Instant::now());
    }
    let list = crate::api::request::answer_jobs(&jobs.all(), &|_| true).unwrap();
    let list = read(&list).1;
    let last = at(&list, "jobs.15.disks_partly_recorded.29.chosen");
    assert_eq!(last, Some(&Value::Integer(363)));
}

#[test]
fn a_job_has_exactly_one_name() {
    use crate::api::jobs::{name, number};
    assert_eq!(name(12), "job-12");
    for (name, expected) in [
        ("job-1", 1),
        ("job-12", 12),
        ("job-18446744073709551615", u64::MAX),
        ("job-0", 0),
        ("job-01", 0),
        ("job-+1", 0),
        ("job-", 0),
        ("job-18446744073709551616", 0),
        ("1", 0),
        ("Job-1", 0),
        ("", 0),
    ] {
        assert_eq!(number(name), expected, "{name}");
    }
}

#[test]
fn the_requests_about_jobs_need_their_parameters() {
    let ask = |name: &str, parameters: &str| {
        let request = format!(
            r#"{{"method":"io.github.tjst-t.tivisor.vm0.{name}","parameters":{parameters}}}"#
        );
        match answer(request.as_bytes(), 0) {
            Answer::Ask(asked) => Ok(asked),
            Answer::Reply(reply) => match &parse(&reply).1[..] {
                [(_, Value::String(name))] => Err(name.clone()),
                other => panic!("{other:?}"),
            },
            other => panic!("{other:?}"),
        }
    };
    let save = r#""state_descriptor":0,"ram_descriptor":1"#;
    let found = ask("Save", &format!(r#"{{{save},"request_id":"a"}}"#));
    assert_eq!(found, Ok(with_id(SAVE, "a")));
    let timeout = Duration::from_secs(1);
    let found = ask(
        "Save",
        &format!(r#"{{{save},"request_id":"a","timeout_ms":1000,"instance":"b"}}"#),
    );
    let expected = Asked {
        instance: Some("b".into()),
        ..with_id(
            Question::Save {
                state: 0,
                ram: 1,
                timeout,
            },
            "a",
        )
    };
    assert_eq!(found, Ok(expected));
    for (name, parameters, wrong) in [
        ("Save", format!("{{{save}}}"), "request_id"),
        (
            "Save",
            format!(r#"{{{save},"request_id":"a b"}}"#),
            "request_id",
        ),
        (
            "Save",
            format!(r#"{{{save},"request_id":"a","timeout_ms":0}}"#),
            "timeout_ms",
        ),
        (
            "Save",
            r#"{"state_descriptor":0,"request_id":"a"}"#.into(),
            "ram_descriptor",
        ),
        (
            "Save",
            r#"{"state_descriptor":-1,"ram_descriptor":1,"request_id":"a"}"#.into(),
            "state_descriptor",
        ),
        ("GetJob", "{}".into(), "id"),
        ("CancelJob", r#"{"id":1}"#.into(), "id"),
        ("ListJobs", r#"{"id":"job-1"}"#.into(), "id"),
    ] {
        assert_eq!(ask(name, &parameters), Err(wrong.into()), "{parameters}");
    }
    let job = Question::CancelJob { number: 12 };
    let expected = Asked {
        instance: Some("b".into()),
        ..asked(job)
    };
    let found = ask("CancelJob", r#"{"id":"job-12","instance":"b"}"#);
    assert_eq!(found, Ok(expected));
    let none = Question::GetJob { number: 0 };
    assert_eq!(ask("GetJob", r#"{"id":"12"}"#), Ok(asked(none)));
}
