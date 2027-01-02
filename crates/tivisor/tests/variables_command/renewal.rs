//! A reset after the process with the UEFI variables has failed (7.3 in
//! `docs/spec/05-isolation/03-launcher.md`). The test plays `tivisor-variables keep` too.

use std::ffi::CString;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::path::Path;

use tivisor_common::variables::restart::{Answer, Restart, RestartServer};

use super::*;

/// The number of the connection to `keep` in the new process.
const RENEWAL: i32 = 951;
/// How the VMM tells that it waits.
const WAITS: &str = "waits up to 3600 seconds for tivisor reset or tivisor terminate";

/// A VM whose guest runs, or has run until the variables failed.
struct Running {
    vm: Vm,
    process: Process,
    keep: RestartServer,
    leaves: Leaves,
}

impl Running {
    fn new() -> Self {
        let vm = Vm::new();
        let command = vm.command("continues");
        Self::start(vm, command, "+")
    }

    /// `output` tells that the guest runs.
    fn start(vm: Vm, mut command: Command, output: &str) -> Self {
        let is_restored = output == ".";
        let (own, other) = pair();
        let (keep, its) = pair();
        let leaves = Leaves(Arc::new(Mutex::new(Some(own.try_clone().unwrap()))));
        command.arg("--failure-timeout=3600");
        command.arg(format!(
            "--variables-with=renew-fd={RENEWAL},fd={CONNECTION}"
        ));
        pass(&mut command, &other, CONNECTION);
        pass(&mut command, &its, RENEWAL);
        let mut process = Process::start(&mut command, vm.path("api"));
        process.service = Some(Service::start(own, is_restored, script("", Fault::None).0));
        drop((other, its));
        wait_until("the guest runs", || {
            let ended = process.child.try_wait().unwrap();
            assert!(ended.is_none(), "{ended:?}: {}", process.errors.text());
            process.output.text().contains(output)
        });
        Self {
            vm,
            process,
            keep: RestartServer::new(keep).unwrap(),
            leaves,
        }
    }

    fn fail(&mut self) {
        // The message of an earlier failure is still there, and says nothing about this one (#394).
        let count = || self.process.errors.text().matches(WAITS).count();
        let before = count();
        self.leaves.now();
        wait_until("another failure", || count() > before);
    }

    /// The operator resets the VM, and the VMM asks for a process.
    fn reset(&mut self) {
        assert_eq!(self.process.ask("reset"), (0, String::new()));
        wait_until("the VMM asks for a process", || {
            self.keep.is_asked().unwrap()
        });
    }

    /// Starts that process. The last one has ended. This one can only leave if its script says so.
    fn start_service(&mut self, script: Script) {
        let (own, other) = pair();
        let service = Service::start(own, false, script);
        if let Some(last) = self.process.service.replace(service) {
            last.end();
        }
        self.answer(Restart::Started(other), 5);
    }

    fn answer(&mut self, result: Restart, left: u32) {
        self.keep.answer(Answer { result, left }).unwrap();
    }

    fn status(&self) -> String {
        let mut command = tivisor(&[&"status", &"--json", &"--api", &self.process.socket]);
        run_to_end(&mut command).1
    }

    /// The exit code, and the messages from the reset on, without what is different in each run.
    fn messages(mut self) -> (i32, String) {
        self.process.wait_for_end();
        let directory = self.vm.0.0.to_str().unwrap().to_owned();
        let (code, _, errors, _) = self.process.wait();
        let (_, errors) = errors.split_once("tivisor: the VM restarts\n").unwrap();
        (code, errors.replace(&directory, "DIR"))
    }
}

/// Where the renewal is when something happens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum At {
    /// Nobody has asked for the reset.
    Waits,
    /// `keep` has the request.
    Keep,
    /// The new process has this request.
    Request(&'static str),
    /// The new generation waits for the lock of the record.
    Record,
    /// The next guest runs.
    Runs,
}
use At::{Keep, Record as InRecord, Request as Asked, Runs as Again};

/// Who ends it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum By {
    /// `keep` gives this answer.
    NoneLeft,
    NotEnded,
    NotStarted,
    /// It goes away.
    KeepEnds,
    /// The process with the variables.
    Fault(Fault),
    /// The process with the variables does not answer.
    Silence,
    /// The record stays locked.
    Lock,
    Term,
    TwoSignals,
    Terminate,
    /// The VMM was killed.
    Kill,
    /// The guest turns the power off.
    PowerOff,
}

/// The generation that the record has after the end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Has {
    Old,
    New,
}
use Has::{New, Old};

/// The table in 7.3. In all rows but the last one, the exit code is 3, and the record says that the VM is in
/// use. Who ends it does not matter.
const CASES: &[(At, By, Has)] = &[
    (At::Waits, By::Term, Old),
    (At::Waits, By::Terminate, Old),
    (At::Waits, By::Kill, Old),
    (At::Waits, By::KeepEnds, Old),
    //
    (Keep, By::NoneLeft, Old),
    (Keep, By::NotEnded, Old),
    (Keep, By::NotStarted, Old),
    (Keep, By::KeepEnds, Old),
    (Keep, By::Term, Old),
    (Keep, By::TwoSignals, Old),
    (Keep, By::Terminate, Old),
    (Keep, By::Kill, Old),
    //
    (Asked("Open"), By::Fault(Refuses), Old),
    (Asked("Open"), By::Fault(Ends), Old),
    (Asked("Open"), By::Silence, Old),
    (Asked("Open"), By::Term, Old),
    (Asked("Open"), By::TwoSignals, Old),
    (Asked("Open"), By::Terminate, Old),
    (Asked("Open"), By::Kill, Old),
    //
    (Asked("Prepare"), By::Fault(Refuses), Old),
    (Asked("Prepare"), By::Fault(Ends), Old),
    (Asked("Prepare"), By::Term, Old),
    (Asked("Prepare"), By::TwoSignals, Old),
    (Asked("Prepare"), By::Terminate, Old),
    (Asked("Prepare"), By::Kill, Old),
    //
    (InRecord, By::Lock, Old),
    (InRecord, By::Kill, Old),
    // It is written nevertheless.
    (InRecord, By::Term, New),
    (InRecord, By::TwoSignals, New),
    (InRecord, By::Terminate, New),
    //
    (Asked("Activate"), By::Fault(Refuses), New),
    (Asked("Activate"), By::Fault(Ends), New),
    (Asked("Activate"), By::Term, New),
    (Asked("Activate"), By::TwoSignals, New),
    (Asked("Activate"), By::Terminate, New),
    (Asked("Activate"), By::Kill, New),
    //
    (Again, By::PowerOff, New),
    (Again, By::Terminate, New),
    (Again, By::Kill, New),
];

#[test]
fn every_end_of_a_renewal_is_as_in_the_table() {
    let cases = CASES
        .iter()
        .flat_map(|case| [(1, *case), (3, *case)])
        .collect::<Vec<_>>();
    in_parallel(cases.into_iter(), |(newest, (at, by, has))| {
        check(newest, at, by, has);
    });
}

/// Tells when somebody opens a file.
struct OpenWatch(fs::File);

impl OpenWatch {
    fn new(path: &Path) -> Self {
        let path = CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: this call has no pointers.
        let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) };
        assert!(fd >= 0, "{}", io::Error::last_os_error());
        // SAFETY: the descriptor is new, so nobody else owns it.
        let events = unsafe { OwnedFd::from_raw_fd(fd) };
        // SAFETY: the path ends with a zero.
        let watch = unsafe { libc::inotify_add_watch(fd, path.as_ptr(), libc::IN_OPEN) };
        assert!(watch >= 0, "{}", io::Error::last_os_error());
        Self(events.into())
    }

    fn wait(mut self) {
        // Without an event, reading is an error.
        wait_until("the file is opened", || {
            self.0.read(&mut [0; 4096]).is_ok_and(|len| len > 0)
        });
    }
}

/// With `newest`, the last process has written variables that the record does not know. The VM then gets a
/// new generation.
fn check(newest: u64, at: At, by: By, has: Has) {
    let mut running = Running::new();
    running.fail();
    // Some ends begin as soon as the request is there.
    let before_the_end = running.process.errors.text().len();
    let before = running.vm.record();
    let new = generation(if newest == 1 { 1 } else { newest + 1 });
    let (wanted, fault) = match (at, by) {
        (Asked(name), By::Fault(fault)) => (name, fault),
        (Asked(name), _) => (name, Waits),
        _ => ("", Fault::None),
    };
    let (script, go_on, moments) = script_with(generation(newest), wanted, fault);
    let wait_for = |wanted| {
        while moments.recv_timeout(TIMEOUT).expect("the request comes") != wanted {}
    };
    let (mut lock, mut opened) = (None, None);
    if at != At::Waits {
        running.reset();
    }
    if at == InRecord {
        let file = fs::File::open(running.vm.path("record").join("lock")).unwrap();
        file.lock().unwrap();
        // Only the VMM opens it from now on, and it does that just before it waits for the lock.
        opened = Some(OpenWatch::new(&running.vm.path("record").join("lock")));
        lock = Some(file);
    }
    if !matches!(at, At::Waits | Keep) {
        running.start_service(script);
    }
    match at {
        At::Waits | Keep => {}
        Asked(name) => wait_for(name),
        InRecord => {
            wait_for("Prepare");
            running.process.wait_for_message(PREPARED);
            opened.take().unwrap().wait();
        }
        Again => running.process.wait_for_output("++"),
    }

    let process = &mut running.process;
    match by {
        By::NoneLeft => running.answer(Restart::NoneLeft, 0),
        By::NotEnded => running.answer(Restart::NotEnded, 4),
        By::NotStarted => running.answer(Restart::NotStarted, 4),
        By::KeepEnds => running.keep.close(),
        // The process does it, and the lock is kept until the end.
        By::Fault(_) | By::Silence | By::Lock => {}
        By::Term => process.signal(libc::SIGTERM),
        By::TwoSignals => {
            process.signal(libc::SIGTERM);
            process.signal(libc::SIGINT);
        }
        By::Terminate => assert_eq!(process.ask("terminate"), (0, String::new())),
        By::Kill => process.child.kill().unwrap(),
        By::PowerOff => process.send(b"\x04"),
    }
    if matches!(by, By::Term | By::TwoSignals | By::Terminate) {
        // What was asked for still happens, if it can. Without the lock, a VM that does not know of the
        // end yet would run.
        running.process.wait_until_it_ends_soon();
        drop(lock.take());
    }
    running.process.wait_for_end();
    drop((go_on, lock));
    let errors = running.process.errors.text();
    let status = running.process.child.wait().unwrap();
    let all = format!("{newest}, {at:?}, {by:?}: {status}\n{errors}");
    println!("{all}");
    if let Some(service) = running.process.service.take()
        && !matches!(at, At::Waits | Keep)
    {
        // The connection is closed, so the process ends.
        service.end();
    }

    let record = running.vm.record();
    let contents = record.contents();
    let is_normal = at == Again && by != By::Kill;
    let used = if has == New { new } else { generation(1) };
    assert_eq!(contents.generations.variables, Some(used), "{all}");
    let usage = if is_normal {
        Usage::Stopped
    } else {
        Usage::InUse
    };
    assert_eq!(contents.usage, usage, "{all}");
    assert_eq!(contents.owner, before.contents().owner, "{all}");
    let id = before.contents().generation_id;
    assert_eq!(contents.generation_id, id, "{all}");
    if by != By::Kill {
        assert_eq!(status.code(), Some(if is_normal { 0 } else { 3 }), "{all}");
        let messages = &errors[before_the_end..];
        assert_eq!(
            messages.contains("the record can now say"),
            !is_normal,
            "{all}"
        );
    }
    let output = running.process.output.text();
    assert_eq!(output, if at == Again { "++" } else { "+" }, "{all}");
    // The lock and the files are free, and the next start takes whatever the record has.
    let newest = contents.generations.variables.clone().unwrap();
    let (script, ..) = script_with(newest, "", Fault::None);
    let _ = fs::remove_file(running.vm.path("api"));
    let command = running.vm.command("continues");
    let mut next = running.vm.start(command, script);
    next.wait_for_output("+");
    next.send(b"\x04");
    let (code, _, errors, _) = next.wait();
    assert_eq!(code, 0, "{errors}");
    assert_eq!(
        errors.contains("was not stopped properly"),
        !is_normal,
        "{errors}"
    );
}

/// What the user reads. Nobody may learn from it that saved data fit to the disks if they may not, or what to
/// do without the documentation.
#[test]
fn the_messages_about_a_renewal_are_known() {
    let mut all = String::new();
    let mut add = |name: &str, running: Running| {
        let (code, messages) = running.messages();
        assert_eq!(code, 3, "{messages}");
        let steps = messages.contains("docs/uefi-variables.md has the steps");
        all += &format!("# {name}\n{messages}\n");
        steps
    };
    let fails = |running: &mut Running, script: Script| {
        running.fail();
        running.reset();
        running.start_service(script);
    };

    let mut running = Running::new();
    fails(&mut running, script("Open", Refuses).0);
    assert!(add("The new process does not open the store", running));

    // The last process has closed its connection too. The user has to see that this is about another one.
    for at in ["Open", "Prepare", "Activate"] {
        let mut running = Running::new();
        fails(&mut running, script(at, Ends).0);
        add(&format!("The new process ends at {at}"), running);
    }

    // Another store, or an older one.
    let mut running = Running::new();
    let opens_earlier = |opened: &mut Opened| {
        opened.candidate.as_mut().unwrap().generation = earlier();
    };
    fails(&mut running, opens(opens_earlier));
    assert!(add("The store has only older variables", running));

    let mut running = Running::new();
    fails(&mut running, script("Prepare", Refuses).0);
    add("The new process does not prepare them", running);

    // Somebody writes something else while the new process prepares the variables.
    for (name, change) in [
        (
            "Somebody else has the VM now",
            &(|vm: &Vm| {
                vm.change_record(|contents| contents.owner.number += 1);
            }) as &dyn Fn(&Vm),
        ),
        ("Somebody has removed the record", &|vm| {
            fs::remove_file(vm.path("record").join("record")).unwrap();
        }),
    ] {
        for is_restored in [false, true] {
            let mut running = match is_restored {
                false => Running::new(),
                true => Running::restored(),
            };
            running.fail();
            running.reset();
            let (script, go_on, moments) = script("Prepare", Waits);
            running.start_service(script);
            while moments.recv_timeout(TIMEOUT).unwrap() != "Prepare" {}
            change(&running.vm);
            go_on.send(()).unwrap();
            let name = match is_restored {
                false => name.into(),
                true => format!("{name}, and the VM was restored"),
            };
            add(&name, running);
        }
    }

    let mut running = Running::restored();
    fails(&mut running, script("Activate", Refuses).0);
    add("The last step of a restored VM", running);

    for line in all.lines() {
        // These are for VMs that have not run.
        for wrong in [
            "The disks still fit to",
            "rolled-back",
            "has not run the guest",
        ] {
            assert!(!line.contains(wrong), "{line}");
        }
    }
    let expected = include_str!("renewal.txt");
    if all != expected {
        let path = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("renewal.txt");
        fs::write(&path, &all).unwrap();
        panic!("the messages have changed: {path:?}\n{all}");
    }
}

impl Running {
    fn restored() -> Self {
        let saved = restore::Saved::new();
        let command = saved.command("continues");
        Self::start(saved.vm, command, ".")
    }
}

/// However often the operator asks, there is one process, and it gets one reset only after it has begun.
#[test]
fn several_resets_need_one_process() {
    let mut running = Running::new();
    running.fail();
    // Whoever has got no answer sends the same request again.
    let socket = running.process.socket.clone();
    let repeat = || {
        let mut client = UnixStream::connect(&socket).unwrap();
        let request = concat!(
            r#"{"method":"io.github.tjst-t.tivisor.vm0.Reset","#,
            r#""parameters":{"request_id":"again"}}"#,
            "\0"
        );
        client.write_all(request.as_bytes()).unwrap();
        let mut reply = Vec::new();
        BufReader::new(client).read_until(0, &mut reply).unwrap();
        let reply = String::from_utf8(reply).unwrap();
        assert!(reply.contains(r#""boot":1"#), "{reply}");
    };
    repeat();
    let resets: Vec<_> = (0..4)
        .map(|_| {
            tivisor(&[&"reset", &"--api", &running.process.socket])
                .spawn()
                .unwrap()
        })
        .collect();
    for mut reset in resets {
        assert_eq!(reset.wait().unwrap().code(), Some(0));
    }
    wait_until("the VMM asks for a process", || {
        running.keep.is_asked().unwrap()
    });
    // Also while `keep` is busy.
    assert_eq!(running.process.ask("reset"), (0, String::new()));
    repeat();
    running.start_service(script("", Fault::None).0);
    running.process.wait_for_output("++");
    // This one was done already.
    repeat();
    assert!(!running.keep.is_asked().unwrap());

    // An ordinary reset.
    running.process.send(b"r");
    running.process.wait_for_output("+++");
    assert!(!running.keep.is_asked().unwrap());
    running.process.send(b"\x04");
    let (code, _, errors, requests) = running.process.wait();
    assert_eq!(code, 0, "{errors}");
    assert!(errors.contains("the VM was restarted 2 times"), "{errors}");
    let requests: Vec<_> = requests.iter().map(name).collect();
    assert_eq!(requests, ["Open", "Prepare", "Activate", "Reset", "Finish"]);
}

/// The clients learn about each failure once, and what they can do.
#[test]
fn the_api_tells_what_a_reset_can_do() {
    let has = |status: &str, parts: &[&str]| {
        for part in parts {
            assert!(status.contains(part), "{part}: {status}");
        }
    };
    let mut running = Running::new();
    let events = Bytes::default();
    let reader = events.collect(subscribe(&running.process.socket));
    has(
        &running.status(),
        &[r#""state":"active","can_restart":true"#],
    );

    for round in 1..3 {
        running.fail();
        has(
            &running.status(),
            &[
                r#""state":"failed","error":"#,
                r#""can_restart":true"#,
                r#""code":"uefi_vars_fault","#,
                r#""actions":["reset","terminate"]}"#,
                r#""code":"vm_failed","#,
            ],
        );
        running.reset();
        let status = running.status();
        has(
            &status,
            &[r#""actions":["wait","terminate"]}"#, "resetting"],
        );
        assert!(!status.contains("vm_failed"), "{status}");
        let (own, other) = pair();
        running.leaves = Leaves(Arc::new(Mutex::new(Some(own.try_clone().unwrap()))));
        let service = Service::start(own, false, script("", Fault::None).0);
        running.process.service.replace(service).unwrap().end();
        // There are no more after the second one.
        running.answer(Restart::Started(other), 2 - round);
        running
            .process
            .wait_for_output(&"+".repeat(1 + round as usize));
    }
    running
        .process
        .wait_for_message("no other process can be started for the UEFI variables");
    has(
        &running.status(),
        &[r#""state":"active","can_restart":false"#],
    );
    // Now it is as without `keep`.
    running.leaves.now();
    let (code, _, errors, _) = running.process.wait();
    assert_eq!(code, 3, "{errors}");
    assert_eq!(errors.matches(WAITS).count(), 2, "{errors}");
    reader.join().unwrap();
    let text = events.text();
    let count = |part: &str| text.matches(part).count();
    // The last one comes with the end.
    assert_eq!(
        count(r#""kind":"device_failed","code":"uefi_variables""#),
        3,
        "{text}"
    );
    assert_eq!(
        count(r#""kind":"warning","code":"uefi_variables_not_renewable""#),
        1,
        "{text}"
    );
    assert_eq!(count(r#""kind":"started""#), 2, "{text}");
}

/// `keep` takes the end of its connection for the end of the VMM, and then kills the process with the
/// variables.
#[test]
fn the_connection_to_keep_stays_open_until_the_end() {
    let is_open = |keep: &OwnedFd| {
        let mut byte = 0u8;
        // SAFETY: the byte is valid for the call.
        let result = unsafe {
            let data = (&raw mut byte).cast();
            libc::recv(
                keep.as_raw_fd(),
                data,
                1,
                libc::MSG_DONTWAIT | libc::MSG_PEEK,
            )
        };
        result == -1 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::WouldBlock
    };
    for timeout in ["3600", "0"] {
        let vm = Vm::new();
        let (own, other) = pair();
        let (keep, its) = pair();
        let mut command = vm.command("continues");
        command.arg(format!("--failure-timeout={timeout}"));
        command.arg(format!(
            "--variables-with=renew-fd={RENEWAL},fd={CONNECTION}"
        ));
        pass(&mut command, &other, CONNECTION);
        pass(&mut command, &its, RENEWAL);
        let mut process = Process::start(&mut command, vm.path("api"));
        process.service = Some(Service::usual(own, false));
        drop((other, its));
        process.wait_for_output("+");
        // `tivisor-launch` always gives the connection, so this is nothing to warn about.
        assert!(!process.errors.text().contains("renew-fd"));
        // Without the time, the VMM never uses it.
        if timeout != "0" {
            variable_peer::Raw::new(keep.try_clone().unwrap())
                .send(b"something else")
                .unwrap();
            // This is wrong, so the thread has closed its own descriptor.
            process.wait_for_message("no other process can be started for the UEFI variables");
        }
        assert!(is_open(&keep));
        process.send(b"r");
        process.wait_for_output("++");
        assert!(is_open(&keep));
        process.send(b"\x04");
        let (code, _, errors, _) = process.wait();
        assert_eq!(code, 0, "{errors}");
        assert!(!is_open(&keep));
    }
}

#[test]
fn the_connection_to_keep_has_to_be_right() {
    let vm = Vm::new();
    let before = vm.record();
    let (own, other) = pair();
    let service = Service::usual(own, false);
    let file = fs::File::open(vm.path("image")).unwrap();
    let fails = |expected: i32, argument: &str| {
        let mut command = vm.command("continues");
        command.arg("--failure-timeout=60").arg(argument);
        pass(&mut command, &other, CONNECTION);
        pass(&mut command, &file, RENEWAL);
        let (code, output, errors) = run_to_end(&mut command);
        assert_eq!((code, &*output), (expected, ""), "{errors}");
        assert_eq!(vm.record(), before);
        errors
    };
    let both = format!("--variables-with=renew-fd={RENEWAL},fd={CONNECTION}");
    let errors = fails(1, &both);
    assert!(errors.contains("cannot use renew-fd= of"), "{errors}");
    let twice = format!("--variables-with=renew-fd={CONNECTION},fd={CONNECTION}");
    let errors = fails(2, &twice);
    assert!(errors.contains("is given twice"), "{errors}");
    let wrong = format!("--variables-with=renew-fd={RENEWAL},socket=s");
    let errors = fails(2, &wrong);
    assert!(errors.contains("needs fd=N after renew-fd="), "{errors}");
    drop(other);
    assert_eq!(service.end().1, []);
}
