//! `tivisor save`: with a server that answers as the test wants, also in ways that a VMM only does if
//! something is wrong, and with the real one.

use std::collections::HashMap;
use std::iter;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::os::unix::process::CommandExt;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

use super::*;

const SUMMARY: &str = r#""summary":{"state":"paused","activity":null,"pause_reasons":["operator"],"boot":3,"sequence":9}"#;

/// The reply. `None` closes the connection without one.
type Answer = Option<String>;
/// Gets how often the method was called before.
type Rule = Box<dyn FnMut(usize) -> Answer + Send>;

fn reply(parameters: &str) -> Answer {
    Some(format!("{{\"parameters\":{{{parameters}}}}}\0"))
}

fn error(name: &str) -> Answer {
    Some(format!(
        "{{\"error\":\"{VM}.{name}\",\"parameters\":{{{SUMMARY},\"retry\":\"never\",\"message\":\"text\"}}}}\0"
    ))
}

fn status(instance: &str, summary: &str) -> Answer {
    reply(&format!(
        r#""status":{{"instance":"{instance}",{summary}}}"#
    ))
}

fn job(state: &str, disks: &str, error: &str) -> Answer {
    let (boot, unchanged) = match state {
        "succeeded" => ("3", "true"),
        _ => ("null", "null"),
    };
    reply(&format!(
        r#""job":{{"id":"job-1","state":"{state}","done_bytes":5,"total_bytes":10,"boot":{boot},"vm_unchanged":{unchanged},"disks_not_flushed":[{disks}],"error":{error}}}"#
    ))
}

fn ended(state: &str, code: &str) -> Answer {
    let error = format!(r#"{{"code":"{code}","message":"text","device":null}}"#);
    job(state, "", &error)
}

fn succeeded() -> Answer {
    job("succeeded", "", "null")
}

/// Answers for a VM that is saved without a problem, as long as there are no other rules.
struct Server {
    directory: Directory,
    calls: Arc<Mutex<Vec<String>>>,
}

impl Server {
    fn new(rules: Vec<(&'static str, Rule)>) -> Self {
        let directory = directory();
        let listener = UnixListener::bind(directory.socket()).unwrap();
        let calls = Arc::<Mutex<Vec<String>>>::default();
        let log = Arc::clone(&calls);
        let mut rules: HashMap<_, _> = rules.into_iter().collect();
        thread::spawn(move || {
            let mut counts = HashMap::<String, usize>::new();
            for client in listener.incoming() {
                let mut client = client.unwrap();
                // The kernel closes the descriptors that come with it.
                let Ok(text) = receive(&mut client) else {
                    continue;
                };
                let method = member(&text, "method").rsplit('.').next().unwrap();
                log.lock().unwrap().push(text.clone());
                let count = counts.entry(method.into()).or_default();
                let answer = match (rules.get_mut(method), method) {
                    (Some(rule), _) => rule(*count),
                    (None, "GetStatus") => status("i-1", SUMMARY),
                    (None, "Save") => job("running", "", "null"),
                    (None, "GetJob") => succeeded(),
                    (None, "CancelJob") => ended("canceled", "Canceled"),
                    (None, "Terminate") => reply(SUMMARY),
                    _ => panic!("{text}"),
                };
                *count += 1;
                if let Some(answer) = answer {
                    let _ = client.write_all(answer.as_bytes());
                }
            }
        });
        Self { directory, calls }
    }

    fn saved(&self) -> PathBuf {
        self.directory.0.join("saved")
    }

    /// Begins the command.
    fn save(&self, arguments: &[&str]) -> Child {
        begin(&self.directory.socket(), &self.saved(), arguments)
    }

    /// The methods that were called, without repetitions one after the other.
    fn methods(&self) -> Vec<String> {
        let calls = self.calls.lock().unwrap();
        let methods = calls.iter().map(|call| {
            member(call, "method")
                .rsplit('.')
                .next()
                .unwrap()
                .to_owned()
        });
        let mut methods: Vec<_> = methods.collect();
        methods.dedup();
        methods
    }

    fn was_called(&self, method: &str) -> bool {
        self.methods().iter().any(|m| m == method)
    }

    #[track_caller]
    fn wait_for_call(&self, method: &str) {
        let start = Instant::now();
        while !self.was_called(method) {
            assert!(start.elapsed() < TIMEOUT, "{method} is not called");
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[track_caller]
    fn check_files(&self, expected: &[&str]) {
        assert_eq!(names(&self.saved()), expected);
    }

    #[track_caller]
    fn has_no_files(&self) {
        assert!(!self.saved().exists());
    }
}

const COMPLETE: &[&str] = &["ram", "state"];
/// When files without their names can be deleted. A save that has succeeded before them is not enough, and
/// a VM that has gone is never saved again.
const LATER_SAVE: &str = "only when a later save of the same VM (instance i-1), which began after the save \
                          of these files, has ended with exit code 0 or 3. If there is no such save, \
                          and the VM cannot be saved again or does not exist any more, only when a \
                          restored VM has continued from them, or when you do not need the memory of \
                          the guest any more";
/// The same if there is no later save.
const WITHOUT_LATER_SAVE: &str = "only when a restored VM has continued from them, or when you do not need \
                                  the memory of the guest any more";
const PARTIAL: &[&str] = &["ram.partial", "state.partial"];

fn begin(socket: &Path, directory: &Path, arguments: &[&str]) -> Child {
    command(socket, directory, arguments).spawn().unwrap()
}

fn command(socket: &Path, directory: &Path, arguments: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_tivisor"));
    command
        .args(["save", "--api"])
        .arg(socket)
        .arg(directory)
        .args(arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

/// Waits for the end of the command. It prints nothing on the standard output.
#[track_caller]
fn end(command: Child) -> (Option<i32>, String) {
    let output = command.wait_with_output().unwrap();
    assert_eq!(output.stdout, b"");
    let errors = String::from_utf8(output.stderr).unwrap();
    assert!(!errors.contains('\r'), "only a terminal gets the progress");
    (output.status.code(), errors)
}

#[track_caller]
fn check_end(command: Child, code: i32, texts: &[&str]) {
    let (actual, errors) = end(command);
    assert_eq!(actual, Some(code), "{errors}");
    assert_contains(&errors, texts);
}

fn signal(command: &Child, signal: libc::c_int) {
    // SAFETY: the process was not waited for yet, so the ID is still its own.
    assert_eq!(unsafe { libc::kill(command.id() as i32, signal) }, 0);
}

fn names(path: &Path) -> Vec<String> {
    let names = fs::read_dir(path).unwrap();
    let mut names: Vec<_> = names
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

#[test]
fn the_vm_is_only_ended_if_the_user_wants_it() {
    let server = Server::new(vec![]);
    check_end(
        server.save(&[]),
        0,
        &["the VM was saved in", "still paused"],
    );
    server.check_files(COMPLETE);
    let expected = ["GetStatus", "Save", "GetJob", "GetStatus"];
    assert_eq!(server.methods(), expected);

    let server = Server::new(vec![]);
    check_end(server.save(&["--terminate"]), 0, &["The VM ends"]);
    server.check_files(COMPLETE);
    let expected = ["GetStatus", "Save", "GetJob", "Terminate"];
    assert_eq!(server.methods(), expected);
    for call in &server.calls.lock().unwrap()[1..] {
        if !call.contains("GetStatus") {
            assert_eq!(member(call, "instance"), "i-1", "{call}");
        }
    }
    let calls = server.calls.lock().unwrap();
    assert_eq!(member(calls.last().unwrap(), "unchanged_since"), "job-1");
}

/// The user can copy the disks, and then end the VM only if nobody has continued it.
#[test]
fn the_command_shows_how_to_end_the_vm_if_it_has_not_continued() {
    let terminate = |count| match count {
        0 => reply(SUMMARY),
        1 => error("ChangedSinceSave"),
        _ => error("JobNotFound"),
    };
    let server = Server::new(vec![("Terminate", Box::new(terminate))]);
    // The shell has to read the path as it is.
    let directory = &server.directory.0;
    let other_name = directory.join("it's $HOME; the  VM");
    std::os::unix::fs::symlink(directory, &other_name).unwrap();
    let file = server.directory.socket().file_name().unwrap().to_owned();
    let (code, errors) = end(begin(&other_name.join(file), &server.saved(), &[]));
    assert_eq!(code, Some(0), "{errors}");
    let shown = errors.lines().last().unwrap();
    assert!(shown.starts_with("tivisor terminate --api '"), "{shown}");

    let programs = directory.join("bin");
    fs::create_dir(&programs).unwrap();
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_tivisor"), programs.join("tivisor")).unwrap();
    let run = || {
        let mut shell = Command::new("/bin/sh");
        let output = shell.args(["-c", shown]).env("PATH", &programs).output();
        let output = output.unwrap();
        let errors = String::from_utf8(output.stderr).unwrap();
        (output.status.code(), errors)
    };
    assert_eq!(run(), (Some(0), String::new()));
    let last = server.calls.lock().unwrap().last().unwrap().clone();
    assert!(last.contains("Terminate"), "{last}");
    assert_eq!(member(&last, "instance"), "i-1");
    assert_eq!(member(&last, "unchanged_since"), "job-1");

    let copies = "Do not use copies of the disks from after the save either";
    let unknown =
        "Do not use its disks, or copies of them from after the save, with the saved data";
    for (expected, advice) in [
        ("it has continued", copies),
        ("it does not know this job", unknown),
    ] {
        let (code, errors) = run();
        assert_eq!(code, Some(1), "{errors}");
        let expected = format!("the VM was not ended: {expected}");
        assert_contains(&errors, &[&expected, advice]);
    }
}

/// With 1, a script could throw the complete data away.
#[test]
fn a_vm_that_was_saved_but_not_ended_has_its_own_exit_code() {
    let disk = || job("succeeded", r#""disks/disk0""#, "null");
    let server = Server::new(vec![("GetJob", Box::new(move |_| disk()))]);
    let warning = "warning: the host could not flush disks/disk0 before";
    check_end(server.save(&[]), 0, &[warning]);
    server.check_files(COMPLETE);
    let server = Server::new(vec![("GetJob", Box::new(move |_| disk()))]);
    check_end(server.save(&["--terminate"]), 3, &[warning, "are complete"]);
    server.check_files(COMPLETE);
    assert!(!server.was_called("Terminate"));

    let server = Server::new(vec![("Terminate", Box::new(|_| error("NotAllowed")))]);
    check_end(server.save(&["--terminate"]), 3, &["are complete"]);
    server.check_files(COMPLETE);

    let server = Server::new(vec![("Terminate", Box::new(|_| None))]);
    let texts = [
        "are complete, but nobody knows whether the VM ends",
        MAY_HAVE_RUN,
        FROM_DISKS,
        "unless this command succeeds:\ntivisor terminate --api ",
        "--instance i-1 --unchanged-since job-1",
    ];
    check_end(server.save(&["--terminate"]), 4, &texts);
    server.check_files(COMPLETE);
}

const SAVED_ID: &str = "91d3e07ab2c84f56a7e0c91b3d5f2846";

/// The same job with this as the ID of its data.
fn with_id(job: Answer, id: &str) -> Answer {
    let id = format!(r#""saved_id":{id},"disks_not_flushed""#);
    job.map(|job| job.replace(r#""disks_not_flushed""#, &id))
}

/// The ID helps to find the data again, and is not a reason to use them.
#[test]
fn the_id_of_the_saved_data_is_shown_if_the_vm_was_saved() {
    let shown = format!(
        "tivisor: The ID of the saved data is {SAVED_ID}. tivisor saved show prints the same one"
    );
    let quoted = format!("\"{SAVED_ID}\"");
    let succeeded = || with_id(partly_recorded(), &quoted);
    let refuses = || -> Rule { Box::new(|_| error("NotAllowed")) };
    let closes = || -> Rule { Box::new(|_| None) };
    for (arguments, terminate, code) in [
        (&[][..], None, 0),
        (&["--terminate"], None, 0),
        (&["--terminate"], Some(refuses()), 3),
        (&["--terminate"], Some(closes()), 4),
    ] {
        let job = succeeded();
        let mut rules: Vec<(_, Rule)> = vec![("GetJob", Box::new(move |_| job.clone()))];
        rules.extend(terminate.map(|rule| ("Terminate", rule)));
        let server = Server::new(rules);
        let (actual, errors) = end(server.save(arguments));
        assert_eq!(actual, Some(code), "{errors}");
        server.check_files(COMPLETE);
        let lines: Vec<_> = errors.lines().collect();
        assert!(lines[0].starts_with("tivisor: the VM was saved in"));
        assert!(lines[1].contains(PARTLY_RECORDED), "{errors}");
        assert_eq!(lines[2], shown, "{errors}");
        assert_eq!(errors.matches(SAVED_ID).count(), 1, "{errors}");
        let last = lines.last().unwrap();
        assert!(!last.contains(SAVED_ID) && lines.len() > 3, "{errors}");
    }
    // An old or a wrong VMM. The VM was saved nevertheless.
    for id in ["null", "7", "\"\"", "\"91d3\\n\""] {
        let job = with_id(self::succeeded(), id);
        let server = Server::new(vec![("GetJob", Box::new(move |_| job.clone()))]);
        let (code, errors) = end(server.save(&["--terminate"]));
        assert_eq!(code, Some(0), "{errors}");
        assert!(!errors.contains("The ID of"), "{errors}");
        server.check_files(COMPLETE);
    }

    // There are no data, or nobody knows it.
    for (answer, code) in [
        (ended("failed", "FileNotWritten"), 1),
        (ended("canceled", "Reset"), 1),
        (error("JobNotFound"), 4),
    ] {
        let running = with_id(job("running", "", "null"), &quoted);
        let answer = with_id(answer, &quoted);
        let server = Server::new(vec![("GetJob", later(running, answer))]);
        let (actual, errors) = end(server.save(&["--terminate"]));
        assert_eq!(actual, Some(code), "{errors}");
        assert!(!errors.contains(SAVED_ID), "{errors}");
    }
}

/// The line with the ID must not look as if the files could be used as they are.
#[test]
fn the_id_of_files_without_their_names_does_not_recommend_them() {
    let expected = format!(
        "tivisor: The ID of this save is {SAVED_ID}. It only tells which save the files are from, not \
         that they can be used"
    );
    type Change = fn(&Path);
    let blocked: Change = |path| fs::write(path.join("state"), "other").unwrap();
    let missing: Change = |path| fs::remove_file(path.join("ram.partial")).unwrap();
    for (change, is_complete) in [(blocked, true), (missing, false)] {
        for (now, can_be_asked) in [
            (status("i-1", SUMMARY), is_complete),
            (status("i-2", SUMMARY), false),
        ] {
            let place = Arc::new(Mutex::new(PathBuf::new()));
            let path = Arc::clone(&place);
            let get = move |count: usize| {
                if count == 0 {
                    change(&path.lock().unwrap());
                }
                with_id(succeeded(), &format!("\"{SAVED_ID}\""))
            };
            let server = Server::new(vec![
                ("GetStatus", later(status("i-1", SUMMARY), now)),
                ("GetJob", Box::new(get)),
            ]);
            *place.lock().unwrap() = server.saved();
            let (code, errors) = end(server.save(&["--terminate"]));
            assert_eq!(code, Some(4), "{errors}");
            assert!(errors.starts_with("tivisor: error: the VM was saved, but"));
            let lines: Vec<_> = errors.lines().collect();
            // After everything that the user has to do with the files. Only how to end the VM can
            // follow.
            let place = lines.iter().position(|line| *line == expected);
            let place = place.unwrap_or_else(|| panic!("{errors}"));
            let following = lines.len() - 1 - place;
            assert_eq!(following, if can_be_asked { 2 } else { 0 }, "{errors}");
            assert_eq!(errors.matches(SAVED_ID).count(), 1, "{errors}");
            assert!(!errors.contains("tivisor saved show"), "{errors}");
        }
    }
}

/// The VM was saved, but not all blocks of a disk were recorded.
fn partly_recorded() -> Answer {
    let disks =
        r#""disks_partly_recorded":[{"disk":"disks/disk0","recorded":3,"chosen":210}],"error""#;
    succeeded().map(|job| job.replace("\"error\"", disks))
}

const PARTLY_RECORDED: &str = "warning: only 3 of 210 blocks of disks/disk0 were recorded";

/// The saved VM is complete, so this is only a warning.
#[test]
fn a_disk_that_was_partly_recorded_gives_a_warning() {
    for arguments in [&[][..], &["--terminate"]] {
        let server = Server::new(vec![("GetJob", Box::new(|_| partly_recorded()))]);
        check_end(server.save(arguments), 0, &[PARTLY_RECORDED]);
        server.check_files(COMPLETE);
        // Nothing is compared then.
        let nothing = || partly_recorded().map(|job| job.replace(":3,", ":0,"));
        let server = Server::new(vec![("GetJob", Box::new(move |_| nothing()))]);
        let texts = [
            "warning: no block of disks/disk0 was recorded",
            "does not compare its content",
        ];
        check_end(server.save(arguments), 0, &texts);
        server.check_files(COMPLETE);
    }
}

/// Only then, the user may copy the disks.
const PAUSED: &str = "The VM is still paused.";

/// What the VMM can tell about a VM after its save, if it is not certain that the VM stands still: the
/// status, the job, and what the user learns.
fn other_vms() -> [(Answer, Answer, &'static str); 12] {
    let changed = || succeeded().map(|job| job.replace("true", "false"));
    let silent = || succeeded().map(|job| job.replace("true", "null"));
    let same = || status("i-1", SUMMARY);
    let running = SUMMARY.replace("paused\"", "running\"");
    let next = SUMMARY.replace("\"boot\":3", "\"boot\":4");
    let with_activity = |name| SUMMARY.replace("null", &format!("\"{name}\""));
    let has_continued = "has continued, was reset or has failed";
    [
        // It is paused again, so its state looks the same.
        (same(), changed(), has_continued),
        (status("i-1", &running), changed(), has_continued),
        (status("i-1", &next), changed(), has_continued),
        (same(), silent(), "does not tell"),
        (same(), error("JobNotFound"), "is unknown"),
        (status("i-2", SUMMARY), succeeded(), "Another process"),
        (
            status("i-1", &with_activity("resuming")),
            succeeded(),
            "Another operation",
        ),
        // It has failed after the job was read, and its state does not show it yet.
        (
            status("i-1", &format!(r#"{SUMMARY},"error":"text""#)),
            succeeded(),
            has_continued,
        ),
        // It has continued after the job was read.
        (status("i-1", &running), succeeded(), has_continued),
        (
            status("i-1", &SUMMARY.replace("paused\"", "failed\"")),
            succeeded(),
            has_continued,
        ),
        (
            status("i-1", &with_activity("shutting_down")),
            succeeded(),
            "The VM ends",
        ),
        (None, succeeded(), "is unknown"),
    ]
}

const MAY_HAVE_RUN: &str =
    "nobody can tell whether the VM has run after the save. Do not use its disks";
const FROM_DISKS: &str = "from its original disks with tivisor run";
const MAY_BE_OLD: &str = "warning: the VM can have run after the save. Then the files do not fit";
/// Two VMs with the same disks destroy the data on them.
const SAME_DISKS: &str = "warning: the VM that has the socket now can use the same disks";
const SAVE_AGAIN: &str = "with the saved data. Save the VM again";

/// Whether the VM does not know the save.
fn has_forgotten(job: &Answer) -> bool {
    (job.as_ref()).is_some_and(|answer| answer.contains("JobNotFound"))
}

/// What the user has to know besides the text, for these answers: nobody can tell any more what the
/// VM has done. The guest can only start again if the VM is gone.
fn advice(text: &str, job: &Answer) -> Option<&'static str> {
    match text {
        _ if has_forgotten(job) => Some(SAVE_AGAIN),
        // The last one is no answer.
        "Another process" | "is unknown" | "The VM ends" => Some(FROM_DISKS),
        _ => None,
    }
}

/// The files can be too old, or not complete. As nothing only checks them, the warning comes before
/// the instructions.
fn check_unknown_files(errors: &str) {
    let parts = [
        MAY_BE_OLD,
        "If the VM has ended, and you do not know that it has not run, do not use the files",
        FROM_DISKS,
        "only if the VM has ended, and you know that it has not run after the save: move ram.partial \
         to the name ram, and run sync ram .",
        "At the end, run sync .. there",
        "tivisor restore continues the VM at once",
    ];
    let mut rest = errors;
    for part in parts {
        rest = match rest.split_once(part) {
            Some((_, rest)) => rest,
            None => panic!("{part}: {errors}"),
        };
    }
    // That would mean that it can be ended after a sync that has succeeded.
    assert!(!errors.contains("If sync fails"), "{errors}");
}

/// Answers the first request with this, and all others with the second one.
fn later(first: Answer, later: Answer) -> Rule {
    Box::new(move |count| match count {
        0 => first.clone(),
        _ => later.clone(),
    })
}

/// Somebody else ends the VM while the command looks at it. Its job still tells that the VM has done
/// nothing.
#[test]
fn a_vm_that_ends_during_the_look_at_it_is_not_called_paused() {
    for (last, text) in [
        (status("i-2", SUMMARY), "Another process"),
        (None, "is unknown"),
    ] {
        // The first one was for the result of the save.
        let looks = Arc::new(AtomicUsize::new(0));
        let for_job = Arc::clone(&looks);
        let job = Box::new(move |count: usize| {
            for_job.store(count, SeqCst);
            succeeded()
        });
        let state = Box::new(move |_: usize| match looks.load(SeqCst) {
            0 => status("i-1", SUMMARY),
            _ => last.clone(),
        });
        let server = Server::new(vec![("GetStatus", state), ("GetJob", job)]);
        let (code, errors) = end(server.save(&[]));
        assert_eq!(code, Some(0), "{errors}");
        assert_contains(
            &errors,
            &["the VM was saved in", "\ntivisor: warning: ", text],
        );
        assert!(!errors.contains(PAUSED), "{errors}");
        server.check_files(COMPLETE);
    }
}

/// The process has failed, so its VM can still continue for a moment.
fn failing_vm() -> Answer {
    let ending = SUMMARY.replace("null", r#""ending""#);
    status("i-1", &format!(r#"{ending},"error":"text""#))
}

/// A VM whose end is decided, in both ways to tell it.
fn ending_vms() -> [Answer; 2] {
    let ending = SUMMARY.replace("null", r#""ending""#);
    let ended = SUMMARY.replace("paused\"", "ended\"");
    [ending, ended].map(|summary| status("i-1", &summary))
}

/// The job tells before the end that the VM has done nothing, and then this.
fn job_at_the_end(at_the_end: Answer) -> Rule {
    Box::new(move |count| match count {
        0 | 1 => succeeded(),
        _ => at_the_end.clone(),
    })
}

/// The saved data are the only memory of the guest then, so nobody may throw them away without a
/// reason.
#[test]
fn a_vm_that_ends_is_asked_once_more_whether_it_has_run() {
    let changed = succeeded().map(|job| job.replace("true", "false"));
    let has_done_nothing = "The VM ends, and has done nothing since the save";
    let has_continued = "has continued, was reset or has failed";
    for ending in ending_vms() {
        for (last, text) in [
            (succeeded(), has_done_nothing),
            (changed.clone(), has_continued),
            (None, "warning: The VM ends\n"),
        ] {
            let is_unknown = last.is_none();
            for arguments in [&[][..], &["--terminate"]] {
                let server = Server::new(vec![
                    ("GetStatus", later(status("i-1", SUMMARY), ending.clone())),
                    ("GetJob", job_at_the_end(last.clone())),
                    ("Terminate", Box::new(|_| error("Busy"))),
                ]);
                let (code, errors) = end(server.save(arguments));
                let expected = if arguments.is_empty() { 0 } else { 3 };
                assert_eq!(code, Some(expected), "{errors}");
                assert_contains(&errors, &[text]);
                for only_unknown in [
                    MAY_HAVE_RUN,
                    FROM_DISKS,
                    "ends soon, so run it now:\ntivisor terminate --api ",
                ] {
                    assert_eq!(errors.contains(only_unknown), is_unknown, "{errors}");
                }
                if text == has_done_nothing {
                    assert_contains(&errors, &["the saved data fit to its disks"]);
                    assert!(!errors.contains("the VM was not ended"), "{errors}");
                }
                assert!(!errors.contains(PAUSED), "{errors}");
                server.check_files(COMPLETE);
            }
        }
    }
}

#[test]
fn a_vm_that_ends_is_not_always_known_to_have_done_nothing() {
    for (ending, last, texts) in [
        (
            failing_vm(),
            succeeded(),
            [
                "warning: The VM ends\n",
                "so run it now:\ntivisor terminate",
            ],
        ),
        (
            ending_vms()[0].clone(),
            error("OtherInstance"),
            [SAME_DISKS, FROM_DISKS],
        ),
    ] {
        let is_replaced = texts[0] == SAME_DISKS;
        let server = Server::new(vec![
            ("GetStatus", later(status("i-1", SUMMARY), ending)),
            ("GetJob", job_at_the_end(last)),
        ]);
        let (code, errors) = end(server.save(&[]));
        assert_eq!(code, Some(0), "{errors}");
        assert_contains(&errors, &texts);
        assert_contains(&errors, &[MAY_HAVE_RUN]);
        assert_eq!(errors.contains("tivisor terminate"), !is_replaced);
    }
}

/// The user could otherwise copy disks that are written to.
#[test]
fn a_vm_that_may_have_continued_is_not_called_paused() {
    for (status_later, job_later, text) in other_vms() {
        let advice = advice(text, &job_later);
        let server = Server::new(vec![
            ("GetStatus", later(status("i-1", SUMMARY), status_later)),
            ("GetJob", later(succeeded(), job_later)),
        ]);
        // The data are complete, and that is all that the code tells.
        let (code, errors) = end(server.save(&[]));
        assert_eq!(code, Some(0), "{errors}");
        assert_contains(
            &errors,
            &["the VM was saved in", "\ntivisor: warning: ", text],
        );
        match advice {
            Some(advice) => assert_contains(&errors, &[MAY_HAVE_RUN, advice]),
            None => assert_contains(&errors, &["do not fit to its disks"]),
        }
        for other in [FROM_DISKS, SAVE_AGAIN] {
            assert_eq!(errors.contains(other), advice == Some(other), "{errors}");
        }
        assert!(!errors.contains(PAUSED), "{errors}");
        let is_replaced = text == "Another process";
        assert_eq!(errors.contains(SAME_DISKS), is_replaced, "{errors}");
        // Only the process of the VM can still tell what the VM has done.
        let command = "\ntivisor terminate --api ";
        let can_tell = advice == Some(FROM_DISKS) && !is_replaced;
        assert_eq!(errors.contains(command), can_tell, "{errors}");
        server.check_files(COMPLETE);
    }
}

/// Only the VMM can decide this together with the end. The state can look the same as after the save.
#[test]
fn a_vm_that_has_continued_after_its_save_is_not_ended() {
    let refuse = Box::new(|_: usize| error("ChangedSinceSave"));
    let server = Server::new(vec![("Terminate", refuse)]);
    let texts = [
        "are complete, but the VM was not ended: it has continued, was reset or has failed",
        "do not continue the saved VM with them",
    ];
    check_end(server.save(&["--terminate"]), 3, &texts);
    server.check_files(COMPLETE);
}

/// The VMM can be older than the command, or save the VM for somebody else. What the user has to know
/// about the disks is then still true.
#[test]
fn a_vm_that_is_not_ended_for_another_reason_is_described() {
    let old = r#"{"error":"org.varlink.service.InvalidParameter","parameters":{"parameter":"unchanged_since"}}"#;
    let silent = succeeded().map(|job| job.replace("true", "null"));
    let saving = SUMMARY.replace("null", r#""saving""#);
    for (refusal, status_later, job_later, texts) in [
        (
            Some(format!("{old}\0")),
            status("i-1", SUMMARY),
            silent,
            ["unchanged_since", "does not tell"],
        ),
        (
            error("Busy"),
            status("i-1", &saving),
            succeeded(),
            ["Busy", "Another operation"],
        ),
    ] {
        let server = Server::new(vec![
            ("GetStatus", later(status("i-1", SUMMARY), status_later)),
            ("GetJob", later(succeeded(), job_later)),
            ("Terminate", Box::new(move |_| refusal.clone())),
        ]);
        let (code, errors) = end(server.save(&["--terminate"]));
        assert_eq!(code, Some(3), "{errors}");
        assert_contains(&errors, &["the VM was not ended: "]);
        assert_contains(&errors, &texts);
        assert!(!errors.contains(PAUSED), "{errors}");
        server.check_files(COMPLETE);
    }
}

/// The VM can have ended in another way, so the command does not claim that it still exists.
#[test]
fn a_vm_that_is_gone_after_its_save_is_not_called_running() {
    let job_not_found = || (status("i-1", SUMMARY), error("JobNotFound"));
    let other = || (status("i-2", SUMMARY), error("OtherInstance"));
    for (refusal, (status_later, job_later)) in
        [("JobNotFound", job_not_found()), ("OtherInstance", other())]
    {
        let server = Server::new(vec![
            ("GetStatus", later(status("i-1", SUMMARY), status_later)),
            ("GetJob", later(succeeded(), job_later)),
            ("Terminate", Box::new(move |_| error(refusal))),
        ]);
        let (code, errors) = end(server.save(&["--terminate"]));
        assert_eq!(code, Some(3), "{errors}");
        // A process that does not know the save is still there.
        let (not_ended, advice) = match refusal {
            "JobNotFound" => ("the VM was not ended: ", SAVE_AGAIN),
            _ => ("this command has not ended the VM: ", FROM_DISKS),
        };
        assert_contains(&errors, &["are complete, but ", not_ended, refusal]);
        assert_contains(&errors, &[MAY_HAVE_RUN, advice]);
        // The answer is certain, so there is nothing to find out with this command.
        assert!(!errors.contains("tivisor terminate --api"), "{errors}");
        server.check_files(COMPLETE);
    }

    // The process removes its socket when it ends, here after it has told that the save is complete.
    for arguments in [&[][..], &["--terminate"]] {
        let place = Arc::new(Mutex::new(PathBuf::new()));
        let path = Arc::clone(&place);
        let end_it = Box::new(move |_: usize| {
            fs::remove_file(&*path.lock().unwrap()).unwrap();
            succeeded()
        });
        let server = Server::new(vec![("GetJob", end_it)]);
        *place.lock().unwrap() = server.directory.socket();
        let (code, errors) = end(server.save(arguments));
        assert_eq!(
            code,
            Some(if arguments.is_empty() { 0 } else { 3 }),
            "{errors}"
        );
        assert_contains(&errors, &["No such file", MAY_HAVE_RUN, FROM_DISKS]);
        assert!(!errors.contains("the VM was not ended"), "{errors}");
        // The process can also be there without a connection. Then this tells what has happened.
        assert_contains(
            &errors,
            &[
                "if the VM has ended, and the command below has never succeeded, start it",
                "unless this command succeeds:\ntivisor terminate --api ",
            ],
        );
        server.check_files(COMPLETE);
    }
}

/// The user can copy the last line into a shell in another directory, unless no socket can have such
/// a long path.
#[test]
fn the_shown_command_has_an_absolute_path() {
    let server = Server::new(vec![]);
    let socket = server.directory.socket();
    let name = socket.file_name().unwrap().to_str().unwrap();
    let above = format!("../{name}");
    // So that the absolute path has 107 bytes, which is the limit of the kernel, and one more.
    let rest = socket.as_os_str().len() + "/../".len();
    let [longest, too_long] = [107, 108].map(|len| {
        let directory = server.directory.0.join("l".repeat(len - rest));
        fs::create_dir(&directory).unwrap();
        directory
    });
    let shown = longest.join(&above);
    assert_eq!(shown.as_os_str().len(), 107);
    assert_eq!(too_long.join(&above).as_os_str().len(), 108);
    for (directory, given, shown) in [
        (&server.directory.0, name, socket.to_str().unwrap()),
        (&longest, &above, shown.to_str().unwrap()),
        (&too_long, &above, &above),
    ] {
        let mut command = command(Path::new(given), Path::new("saved"), &[]);
        let (code, errors) = end(command.current_dir(directory).spawn().unwrap());
        assert_eq!(code, Some(0), "{errors}");
        let start = format!("tivisor terminate --api {shown} --instance ");
        let last = errors.lines().last().unwrap();
        assert!(last.starts_with(&start), "{errors}");
    }
}

/// The guest can reset itself before it is paused. Then the next VM is the one that was saved.
#[test]
fn a_reset_before_the_vm_is_paused_does_not_matter() {
    let next = SUMMARY.replace("\"boot\":3", "\"boot\":4");
    let saved = succeeded().map(|text| text.replace("\"boot\":3", "\"boot\":4"));
    for (arguments, text) in [(&[][..], PAUSED), (&["--terminate"], "The VM ends")] {
        let (next, saved) = (status("i-1", &next), saved.clone());
        let server = Server::new(vec![
            ("GetStatus", later(status("i-1", SUMMARY), next)),
            ("GetJob", Box::new(move |_| saved.clone())),
        ]);
        check_end(server.save(arguments), 0, &[text]);
        server.check_files(COMPLETE);
    }
}

/// Without the VM, the files are the only data of the guest. Somebody can end it at any time, so it
/// does not matter that it is still there at the last look.
#[test]
fn complete_files_without_their_names_are_never_deleted() {
    let run = |status_later: Answer, mut job_later: Rule| {
        let place = Arc::new(Mutex::new(PathBuf::new()));
        let path = Arc::clone(&place);
        let block = move |count: usize| {
            if count > 0 {
                return job_later(count);
            }
            // So the RAM gets its name, and then the state does not.
            fs::write(path.lock().unwrap().join("state"), "other").unwrap();
            partly_recorded()
        };
        let server = Server::new(vec![
            ("GetStatus", later(status("i-1", SUMMARY), status_later)),
            ("GetJob", Box::new(block)),
        ]);
        *place.lock().unwrap() = server.saved();
        let command = server.save(&["--terminate"]);
        (server, command)
    };
    let paused = (status("i-1", SUMMARY), succeeded(), PAUSED);
    for (status_later, job_later, text) in iter::once(paused).chain(other_vms()) {
        let answer = job_later.clone();
        let (server, command) = run(status_later, Box::new(move |_| job_later.clone()));
        let texts = [
            "which gives the files their names",
            PARTLY_RECORDED,
            "are complete and are not deleted",
            match text {
                "The VM ends" => WITHOUT_LATER_SAVE,
                _ => LATER_SAVE,
            },
            "move ram.partial to the name ram, and run sync ram .",
            "At the end, run sync .. there",
            "to a new directory on the same file system, and do all of this there",
            "Never overwrite another file",
            "fit to",
        ];
        let (code, errors) = end(command);
        assert_eq!(code, Some(4), "{errors}");
        assert_contains(&errors, &texts);
        assert_contains(&errors, &[text, "If sync fails, do not end the VM"]);
        let order =
            "delete the files of this save when the new one has ended with exit code 0 or 3";
        assert_eq!(errors.contains(order), text == PAUSED, "{errors}");
        // Somebody could end the VM before it is saved again.
        assert!(!errors.contains("runs or is paused"), "{errors}");
        let is_doubtful = advice(text, &answer).is_some();
        assert_eq!(errors.contains(MAY_BE_OLD), is_doubtful, "{errors}");
        let last = errors.lines().last().unwrap();
        let shows_the_end = last.starts_with("tivisor terminate --api ");
        // Without an answer, the VM can still be there.
        let can_be_there = matches!(text, PAUSED | "The VM ends")
            || (text == "is unknown" && !has_forgotten(&answer));
        assert_eq!(errors.contains(SAME_DISKS), text == "Another process");
        assert_eq!(shows_the_end, can_be_there, "{errors}");
        server.check_files(&["ram", "state", "state.partial"]);
        assert_eq!(fs::read(server.saved().join("state")).unwrap(), b"other");
        assert!(!server.was_called("Terminate"));
    }

    // It cannot be saved again, and its process does not wait until the files have their names.
    for ending in ending_vms() {
        for (last, texts) in [
            (
                succeeded(),
                [
                    "has done nothing since the save",
                    "are the only data that have",
                ],
            ),
            (None, [MAY_BE_OLD, "run this now, before"]),
        ] {
            let is_known = last.is_some();
            let (server, command) = run(ending.clone(), job_at_the_end(last));
            let (code, errors) = end(command);
            assert_eq!(code, Some(4), "{errors}");
            assert_contains(&errors, &["The VM ends", "cannot be saved again"]);
            // There will be no other save.
            assert_contains(
                &errors,
                &["only when a restored VM has continued from them"],
            );
            assert!(!errors.contains("a later save"), "{errors}");
            assert_contains(&errors, &texts);
            assert_eq!(errors.contains(MAY_BE_OLD), !is_known, "{errors}");
            assert!(!errors.contains("run this only when"), "{errors}");
            let last = errors.lines().last().unwrap();
            let shows_the_end = last.starts_with("tivisor terminate --api ");
            assert_eq!(shows_the_end, !is_known, "{errors}");
            server.check_files(&["ram", "state", "state.partial"]);
        }
    }
}

/// Puts another file under this name.
fn replace(path: &Path) {
    let new = path.with_extension("new");
    fs::write(&new, "other").unwrap();
    fs::rename(new, path).unwrap();
}

/// Only the VM has the memory of the guest then, so nothing may lead the user to end it.
#[test]
fn files_that_another_program_has_changed_are_not_called_complete() {
    type Change = fn(&Path);
    // What another program does, and what is left.
    let changes: [(Change, &[&str]); 6] = [
        (
            |path| fs::remove_file(path.join("ram.partial")).unwrap(),
            &["state.partial"],
        ),
        (
            |path| fs::remove_file(path.join("state.partial")).unwrap(),
            &["ram"],
        ),
        (|path| replace(&path.join("ram.partial")), PARTIAL),
        (
            |path| replace(&path.join("state.partial")),
            &["ram", "state.partial"],
        ),
        (|path| fs::remove_dir_all(path).unwrap(), &[]),
        (
            |path| {
                fs::remove_dir_all(path).unwrap();
                fs::create_dir(path).unwrap();
            },
            &[],
        ),
    ];
    let paused = (
        status("i-1", SUMMARY),
        succeeded(),
        "The VM is still paused, and only it has",
    );
    // The end of the VM and a VM that has continued are told in another way.
    let others = [
        (
            status("i-2", SUMMARY),
            succeeded(),
            "Another process has the socket now",
        ),
        (
            status("i-1", SUMMARY),
            succeeded().map(|job| job.replace(r#""vm_unchanged":true"#, r#""vm_unchanged":false"#)),
            "If it has failed, it cannot be saved any more: then keep what is left",
        ),
        (
            ending_vms()[0].clone(),
            succeeded(),
            "has done nothing since the save\ntivisor: hint: the VM cannot be saved again",
        ),
        (
            failing_vm(),
            succeeded(),
            "The VM ends\ntivisor: hint: the VM cannot be saved again. Keep what is left",
        ),
    ];
    for (status_later, job_later, text) in iter::once(paused).chain(others) {
        for (i, (change, left)) in changes.into_iter().enumerate() {
            let place = Arc::new(Mutex::new(PathBuf::new()));
            let (path, job_later) = (Arc::clone(&place), job_later.clone());
            let get = move |count: usize| {
                if count > 0 {
                    return job_later.clone();
                }
                change(&path.lock().unwrap());
                partly_recorded()
            };
            let server = Server::new(vec![
                (
                    "GetStatus",
                    later(status("i-1", SUMMARY), status_later.clone()),
                ),
                ("GetJob", Box::new(get)),
            ]);
            *place.lock().unwrap() = server.saved();
            let (code, errors) = end(server.save(&["--terminate"]));
            assert_eq!(code, Some(4), "{i}: {errors}");
            let texts = [
                "the saved data are not complete",
                PARTLY_RECORDED,
                match text.contains("the VM cannot be saved") {
                    true => WITHOUT_LATER_SAVE,
                    false => LATER_SAVE,
                },
                "are not deleted",
                text,
            ];
            assert_contains(&errors, &texts);
            let can_be_saved = !text.contains("the VM cannot be saved");
            let save_again = "do not end the VM. Save it again to another directory";
            assert_eq!(errors.contains(save_again), can_be_saved, "{errors}");
            let is_replaced = text.starts_with("Another process");
            assert_eq!(errors.contains(SAME_DISKS), is_replaced, "{errors}");
            // Another VM with this socket is not the right one.
            let condition = "if tivisor status shows the instance i-1, do not";
            assert_eq!(errors.contains(condition), text.starts_with("Another"));
            let is_doubtful = text.starts_with("Another") || text.starts_with("The VM ends");
            assert_eq!(errors.contains(MAY_BE_OLD), is_doubtful, "{errors}");
            let is_old = "the files of this save do not fit to its disks any more";
            assert_eq!(
                errors.contains(is_old),
                text.starts_with("If it has failed")
            );
            for wrong in [
                "are complete",
                "tivisor terminate",
                "tivisor resume",
                "sync",
            ] {
                assert!(!errors.contains(wrong), "{i}: {errors}");
            }
            assert!(!server.was_called("Terminate"));
            match server.saved().exists() {
                true => server.check_files(left),
                false => assert_eq!(i, 4),
            }
        }
    }
}

#[test]
fn a_signal_cancels_the_save() {
    for (number, code) in [
        (libc::SIGHUP, 129),
        (libc::SIGINT, 130),
        (libc::SIGTERM, 143),
    ] {
        let running = Box::new(|_: usize| job("running", "", "null"));
        let server = Server::new(vec![("GetJob", running)]);
        let command = server.save(&["--terminate"]);
        server.wait_for_call("GetJob");
        signal(&command, number);
        check_end(command, code, &["was not saved, and is as before"]);
        server.has_no_files();
        assert!(!server.was_called("Terminate"));
    }
}

/// The reset or the end of the VM was faster.
#[test]
fn a_save_that_ends_for_another_reason_after_a_signal_says_so() {
    for (state, code, expected) in [
        ("canceled", "Ending", 143),
        ("canceled", "Reset", 143),
        ("failed", "FileNotWritten", 1),
    ] {
        let running = Box::new(|_: usize| job("running", "", "null"));
        let cancel = Box::new(move |_: usize| ended(state, code));
        let server = Server::new(vec![("GetJob", running), ("CancelJob", cancel)]);
        let command = server.save(&[]);
        server.wait_for_call("GetJob");
        signal(&command, libc::SIGTERM);
        let text = format!("the VM was not saved: {code}: text");
        check_end(command, expected, &[&text]);
        server.has_no_files();
    }
}

/// Whoever wanted to cancel this does not want the VM to end.
#[test]
fn a_signal_that_comes_too_late_keeps_the_data_and_the_vm() {
    for (arguments, code) in [(&[][..], 0), (&["--terminate"], 3)] {
        let running = Box::new(|_: usize| job("running", "", "null"));
        let cancel = Box::new(|_: usize| succeeded());
        let server = Server::new(vec![("GetJob", running), ("CancelJob", cancel)]);
        let command = server.save(arguments);
        server.wait_for_call("GetJob");
        signal(&command, libc::SIGTERM);
        check_end(command, code, &["the VM was saved in"]);
        server.check_files(COMPLETE);
        assert!(!server.was_called("Terminate"));
    }
}

/// A terminal and the parent process can both pass the same signal on.
#[test]
fn the_same_signal_twice_only_cancels() {
    let canceling = Box::new(|_: usize| job("running", "", "null"));
    let get = Box::new(|count: usize| match count {
        0..5 => job("running", "", "null"),
        _ => ended("canceled", "Canceled"),
    });
    let server = Server::new(vec![("GetJob", get), ("CancelJob", canceling)]);
    let command = server.save(&[]);
    server.wait_for_call("GetJob");
    signal(&command, libc::SIGTERM);
    thread::sleep(Duration::from_millis(20));
    signal(&command, libc::SIGTERM);
    check_end(command, 143, &["was not saved, and is as before"]);
    server.has_no_files();
}

/// As with `nohup`.
#[test]
fn a_signal_that_the_parent_ignores_does_nothing() {
    let get = Box::new(|count: usize| match count {
        0..3 => job("running", "", "null"),
        _ => succeeded(),
    });
    let server = Server::new(vec![("GetJob", get)]);
    let mut command = command(
        &server.directory.socket(),
        &server.saved(),
        &["--terminate"],
    );
    // SAFETY: the call is allowed between fork and exec.
    unsafe {
        command.pre_exec(|| {
            libc::signal(libc::SIGHUP, libc::SIG_IGN);
            Ok(())
        });
    }
    let command = command.spawn().unwrap();
    server.wait_for_call("GetJob");
    signal(&command, libc::SIGHUP);
    check_end(command, 0, &["The VM ends"]);
    assert!(!server.was_called("CancelJob"));
}

/// Until the last moment that a test can hit.
#[test]
fn a_signal_just_before_the_end_of_the_vm_keeps_it() {
    let process = Arc::new(Mutex::new(0));
    let id = Arc::clone(&process);
    let answer = move |count: usize| {
        if count == 0 {
            // SAFETY: the command waits for this reply, so the ID is still its own.
            assert_eq!(unsafe { libc::kill(*id.lock().unwrap(), libc::SIGTERM) }, 0);
            thread::sleep(Duration::from_millis(100));
        }
        succeeded()
    };
    let server = Server::new(vec![("GetJob", Box::new(answer))]);
    let mut id = process.lock().unwrap();
    let command = server.save(&["--terminate"]);
    *id = command.id() as i32;
    drop(id);
    check_end(command, 3, &["are complete", "SIGTERM has come", PAUSED]);
    server.check_files(COMPLETE);
    assert!(!server.was_called("Terminate"));
}

/// The data are complete, and the command only finds out what to tell about the VM.
#[test]
fn signals_after_a_complete_save_change_nothing() {
    let process = Arc::new(Mutex::new(0));
    let id = Arc::clone(&process);
    let answer = move |count: usize| {
        if count > 0 {
            for signal in [libc::SIGTERM, libc::SIGINT] {
                // SAFETY: the command waits for this reply, so the ID is still its own.
                assert_eq!(unsafe { libc::kill(*id.lock().unwrap(), signal) }, 0);
                thread::sleep(Duration::from_millis(100));
            }
        }
        status("i-1", SUMMARY)
    };
    let server = Server::new(vec![("GetStatus", Box::new(answer))]);
    let mut id = process.lock().unwrap();
    let command = server.save(&[]);
    *id = command.id() as i32;
    drop(id);
    check_end(command, 0, &["the VM was saved in", PAUSED]);
    server.check_files(COMPLETE);
}

/// The command waits to write its last message, and its exit code is certain already.
#[test]
fn a_signal_ends_a_command_that_cannot_print() {
    let server = Server::new(vec![]);
    let (reader, writer) = std::io::pipe().unwrap();
    let set_flags = |flags: libc::c_int| {
        // SAFETY: the call only changes the flags of this pipe.
        assert_eq!(
            unsafe { libc::fcntl(writer.as_raw_fd(), libc::F_SETFL, flags) },
            0
        );
    };
    set_flags(libc::O_NONBLOCK);
    while (&writer).write(&[b'x'; 4096]).is_ok() {}
    set_flags(0);
    let mut command = command(&server.directory.socket(), &server.saved(), &[]);
    let mut command = command.stderr(writer).spawn().unwrap();
    let start = Instant::now();
    while !server.saved().join("state").exists() {
        assert!(start.elapsed() < TIMEOUT);
        thread::sleep(Duration::from_millis(1));
    }
    thread::sleep(Duration::from_millis(200));
    assert!(command.try_wait().unwrap().is_none());
    // The first ones can come before the code is certain. All of them are the same signal.
    let code = loop {
        assert!(start.elapsed() < TIMEOUT);
        signal(&command, libc::SIGTERM);
        thread::sleep(Duration::from_millis(10));
        if let Some(status) = command.try_wait().unwrap() {
            break status.code();
        }
    };
    assert_eq!(code, Some(0));
    server.check_files(COMPLETE);
    drop(reader);
}

/// The user would not find the files, so this is no success.
#[test]
fn a_directory_that_was_moved_has_no_saved_vm() {
    let place = Arc::new(Mutex::new(PathBuf::new()));
    let path = Arc::clone(&place);
    let get = move |count: usize| {
        let path = path.lock().unwrap();
        if count > 0 {
            return succeeded();
        }
        fs::rename(&*path, path.with_extension("moved")).unwrap();
        succeeded()
    };
    let server = Server::new(vec![("GetJob", Box::new(get))]);
    *place.lock().unwrap() = server.saved();
    let command = server.save(&["--terminate"]);
    check_end(command, 4, &["not the same directory", PAUSED]);
    assert_eq!(names(&server.saved().with_extension("moved")), COMPLETE);
    assert!(!server.was_called("Terminate"));
}

/// Its name gets into messages, so it must not control the terminal.
#[test]
fn a_process_with_a_strange_name_is_refused() {
    let strange = Box::new(|_: usize| status("\\u001b[2J", SUMMARY));
    let server = Server::new(vec![("GetStatus", strange)]);
    let (code, errors) = end(server.save(&["--instance=i-1"]));
    assert_eq!(code, Some(1), "{errors}");
    assert!(!errors.contains('\x1b'), "{errors:?}");
    server.has_no_files();
}

#[test]
fn a_second_signal_ends_the_command_at_once() {
    let running = || Box::new(|_: usize| job("running", "", "null"));
    let server = Server::new(vec![("GetJob", running()), ("CancelJob", running())]);
    let command = server.save(&[]);
    server.wait_for_call("GetJob");
    signal(&command, libc::SIGTERM);
    server.wait_for_call("CancelJob");
    signal(&command, libc::SIGINT);
    let (code, errors) = end(command);
    assert_eq!(code, Some(4), "{errors}");
    let texts = ["stopped without waiting", "keys and passwords"];
    assert_contains(&errors, &texts);
    // The save can still go on.
    let wait = "shows the instance i-1, do not give the files other names, and do not end the VM";
    assert_contains(&errors, &[wait]);
    // The old files can be the only data until then.
    let order = "save it again to a new directory, and delete these files when the new save has \
                 ended with exit code 0 or 3";
    assert_contains(&errors, &[order]);
    let failed = "If the VM has failed, it cannot be saved again: then keep the files. Also keep them if \
                  tivisor status shows another instance or finds none";
    assert_contains(&errors, &[failed, "delete them", WITHOUT_LATER_SAVE]);
    check_unknown_files(&errors);
    server.check_files(PARTIAL);
}

/// The files stay, because they can be complete.
#[test]
fn a_job_that_nobody_knows_any_more_has_no_result() {
    for (name, reason) in [
        ("OtherInstance", "the process of the VM has ended"),
        ("JobNotFound", "the VM does not know this save any more"),
    ] {
        let server = Server::new(vec![("GetJob", Box::new(move |_| error(name)))]);
        let texts = [
            "nobody knows whether the VM was saved",
            reason,
            "are not deleted",
            "instance i-1,",
        ];
        let (code, errors) = end(server.save(&["--terminate"]));
        assert_eq!(code, Some(4), "{errors}");
        assert_contains(&errors, &texts);
        check_unknown_files(&errors);
        let is_replaced = name == "OtherInstance";
        assert_eq!(errors.contains(SAME_DISKS), is_replaced, "{errors}");
        server.check_files(PARTIAL);
        assert!(!server.was_called("Terminate"));
    }

    // The process removes its socket when it ends.
    let place = Arc::new(Mutex::new(PathBuf::new()));
    let path = Arc::clone(&place);
    let remove = Box::new(move |_: usize| {
        fs::remove_file(&*path.lock().unwrap()).unwrap();
        None
    });
    let server = Server::new(vec![("GetJob", remove)]);
    *place.lock().unwrap() = server.directory.socket();
    check_end(server.save(&[]), 4, &["the process of the VM has ended"]);
    server.check_files(PARTIAL);
}

#[test]
fn a_lost_reply_does_not_end_or_repeat_the_save() {
    let first_is_lost = |count: usize, answer: Answer| match count {
        0 => None,
        _ => answer,
    };
    let server = Server::new(vec![
        (
            "Save",
            Box::new(move |count| first_is_lost(count, job("running", "", "null"))),
        ),
        (
            "GetJob",
            Box::new(move |count| first_is_lost(count, succeeded())),
        ),
    ]);
    check_end(server.save(&["--timeout-seconds", "7"]), 0, &["was saved"]);
    server.check_files(COMPLETE);
    let calls = server.calls.lock().unwrap();
    let saves: Vec<_> = calls.iter().filter(|c| c.contains(".Save\"")).collect();
    assert_eq!(saves.len(), 2);
    // Both have the same name.
    assert_eq!(saves[0], saves[1]);
    assert_contains(saves[0], &["\"timeout_ms\":7000,"]);
}

#[test]
fn a_save_that_fails_leaves_nothing() {
    let refuse = || -> (_, Rule) { ("Save", Box::new(|_| error("OperationBlocked"))) };
    let fail = || -> (_, Rule) { ("GetJob", Box::new(|_| ended("failed", "TimedOut"))) };
    for (rule, text) in [
        (refuse as fn() -> _, "OperationBlocked: text"),
        (fail, "the VM was not saved: TimedOut: text"),
    ] {
        let server = Server::new(vec![rule()]);
        check_end(server.save(&["--terminate"]), 1, &[text]);
        server.has_no_files();
        assert!(!server.was_called("Terminate"));

        // What was there before stays.
        let server = Server::new(vec![rule()]);
        fs::create_dir(server.saved()).unwrap();
        fs::write(server.saved().join("note"), "").unwrap();
        check_end(server.save(&[]), 1, &[text]);
        server.check_files(&["note"]);
    }
}

#[test]
fn nothing_begins_with_a_wrong_vm_or_a_directory_that_is_used() {
    let server = Server::new(vec![]);
    check_end(server.save(&["--instance=i-2"]), 1, &["another process"]);
    server.has_no_files();
    for name in ["state", "ram", "state.partial", "ram.partial"] {
        let _ = fs::remove_dir_all(server.saved());
        fs::create_dir(server.saved()).unwrap();
        fs::write(server.saved().join(name), "old").unwrap();
        let (code, errors) = end(server.save(&["--instance=i-1"]));
        assert_eq!(code, Some(1), "{errors}");
        assert_contains(&errors, &["the VM was not saved: ", "exists"]);
        if name.ends_with(".partial") {
            // It can be the only data of the guest, until a later save has succeeded.
            let texts = [
                "save that VM again to a new directory, and delete the files of the old save when the \
                 new one has ended with exit code 0 or 3",
                "a VM that was started again since then is another one",
                "If that VM has ended or failed, keep them",
                WITHOUT_LATER_SAVE,
            ];
            assert_contains(&errors, &texts);
            check_unknown_files(&errors);
        }
        server.check_files(&[name]);
        assert_eq!(fs::read(server.saved().join(name)).unwrap(), b"old");
    }
    // SAFETY: the call has no preconditions.
    if unsafe { libc::geteuid() } != 0 {
        let _ = fs::remove_dir_all(server.saved());
        fs::create_dir(server.saved()).unwrap();
        fs::set_permissions(server.saved(), fs::Permissions::from_mode(0o500)).unwrap();
        check_end(server.save(&[]), 1, &["Permission denied"]);
        server.check_files(&[]);
    } else {
        println!("NOT TESTED, because root can write everywhere");
    }
    assert_eq!(server.methods(), ["GetStatus"]);

    let directory = directory();
    let saved = directory.0.join("saved");
    check_end(
        begin(&directory.socket(), &saved, &[]),
        1,
        &["No such file"],
    );
    assert!(!saved.exists());
}

/// The files of a real VM are complete.
#[track_caller]
fn check_saved(path: &Path) {
    assert_eq!(names(path), COMPLETE);
    let mode = |path: &Path| path.metadata().unwrap().permissions().mode() & 0o077;
    assert_eq!(mode(path), 0);
    for name in COMPLETE {
        assert_eq!(mode(&path.join(name)), 0, "{name}");
    }
    let state = SavedState::read_from_file(&File::open(path.join("state")).unwrap()).unwrap();
    let ram = path.join("ram").metadata().unwrap().len();
    assert!(ram > state.contents.configuration.ram(), "{ram}");
}

#[test]
fn the_command_saves_a_real_vm() {
    let directory = directory();
    let (mut vmm, before) = start(&directory, write_memory());
    let path = |name: &str| directory.0.join(name);
    let (code, errors) = end(begin(&vmm.socket, &path("one"), &[]));
    assert_eq!(code, Some(0), "{errors}");
    check_saved(&path("one"));
    // What another command finds in the files.
    let show = Command::new(env!("CARGO_BIN_EXE_tivisor"))
        .args(["saved", "show"])
        .arg(path("one"))
        .output()
        .unwrap();
    let id = value(std::str::from_utf8(&show.stdout).unwrap(), "Saved VM:").to_owned();
    let line = format!("The ID of the saved data is {id}. tivisor saved show");
    assert_contains(&errors, &["still paused", &line]);
    assert_eq!(state_of(&vmm), "paused");
    // Into the same place again. The VM stays as it is.
    check_end(begin(&vmm.socket, &path("one"), &[]), 1, &["exists"]);
    check_saved(&path("one"));
    assert_eq!(state_of(&vmm), "paused");
    resume(&mut vmm);
    vmm.wait_for_guest();
    wait_for_descriptors(&mut vmm, before);
    // Somebody who has copied the disks learns that they do not fit to the saved VM, also if the VM is
    // paused again.
    let status = in_time("status", &vmm.socket, &[]).1;
    let instance = value(&status, "Instance:").to_owned();
    let condition = ["--instance", &instance, "--unchanged-since", "job-1"];
    for command in ["resume", "pause"] {
        if command == "pause" {
            in_time(command, &vmm.socket, &[]);
            assert_eq!(state_of(&vmm), "paused");
        }
        let (code, _, errors) = in_time("terminate", &vmm.socket, &condition);
        assert_eq!(code, Some(1), "{errors}");
        assert_contains(&errors, &["the VM was not ended: it has continued"]);
    }
    resume(&mut vmm);
    vmm.wait_for_guest();

    // At any moment.
    for i in 0..10_u64 {
        let place = path(&format!("signal-{i}"));
        let command = begin(&vmm.socket, &place, &[]);
        thread::sleep(Duration::from_millis(i * 10));
        signal(&command, libc::SIGTERM);
        let (code, errors) = end(command);
        match code {
            Some(0) => {
                check_saved(&place);
                resume(&mut vmm);
            }
            // Without a code, the signal has come before the command could handle it.
            Some(143) | None => assert!(!place.exists(), "{errors}"),
            _ => panic!("{code:?}: {errors}"),
        }
        assert_eq!(state_of(&vmm), "running");
        vmm.wait_for_guest();
        wait_for_descriptors(&mut vmm, before);
    }

    let command = begin(&vmm.socket, &path("last"), &["--terminate"]);
    check_end(command, 0, &["The VM ends"]);
    check_saved(&path("last"));
    assert_eq!(vmm.wait().code(), Some(0), "{}", vmm.errors());

    // The same in two steps.
    let (mut vmm, _) = start(&directory, write_memory());
    check_end(begin(&vmm.socket, &path("two"), &[]), 0, &["still paused"]);
    let status = in_time("status", &vmm.socket, &[]).1;
    let instance = value(&status, "Instance:").to_owned();
    let condition = ["--instance", &instance, "--unchanged-since", "job-1"];
    terminate(&vmm.socket, &condition);
    assert_eq!(vmm.wait().code(), Some(0), "{}", vmm.errors());
}

/// As if the file system was full.
#[test]
fn a_real_vm_goes_on_if_its_files_cannot_be_written() {
    let directory = directory();
    let (mut vmm, before) = start(&directory, tick());
    let place = directory.0.join("saved");
    limit_file_size(&vmm, 4096);
    let command = begin(&vmm.socket, &place, &["--terminate"]);
    check_end(command, 1, &["the VM was not saved: FileNotWritten: "]);
    assert!(!place.exists());
    assert_eq!(state_of(&vmm), "running");
    wait_for_descriptors(&mut vmm, before);
}
