//! A new connection after a fault, with `RestartServer` as `tivisor-variables keep`.

use std::cell::RefCell;
use std::os::unix::process::ExitStatusExt;
use std::process::Command;

use tivisor_common::variables::restart::{Answer, Restart, RestartClient, RestartServer};

use super::super::RenewError;
use super::*;

/// The side of `keep`.
struct Keep(RestartServer);

impl Keep {
    /// Waits for a request.
    fn is_asked(&mut self) {
        let start = Instant::now();
        while !self.0.is_asked().unwrap() {
            assert!(start.elapsed() < LONG);
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn answer(&mut self, result: Restart, left: u32) {
        self.0.answer(Answer { result, left }).unwrap();
    }

    /// Starts another process that does everything right.
    fn restart(&mut self, left: u32) -> Service {
        self.is_asked();
        let (ours, theirs) = pair();
        self.answer(Restart::Started(ours), left);
        Service::usual(theirs, false)
    }
}

/// The variables with `keep`. The process does not answer the guest, and ends then.
fn setup() -> (Setup, Service, Keep) {
    let (ours, theirs) = pair();
    let client = RestartClient::new(ours).unwrap();
    let keep = Keep(RestartServer::new(theirs).unwrap());
    let script = |_: &Request, _, _| vec![Step::End];
    let (setup, service) = Setup::with(Timeouts::USUAL, Some(client), script);
    (setup, service, keep)
}

fn limit() -> Instant {
    Instant::now() + LONG
}

impl Setup {
    /// The guest makes a request, which ends the process.
    fn fail(&self, connection: u64) {
        assert_eq!(self.send(&variable(3, &[])), Waited::Failed);
        let fault = VariablesFault::Connection(Fault::Closed);
        let expected = Notice::Failed { fault, connection };
        assert_eq!(self.notices.recv_timeout(LONG), Ok(expected));
    }

    fn renew(&self) -> Result<u64, RenewError> {
        self.variables.renew(limit(), || false)
    }

    /// The same, but nobody waits any more as soon as `keep` has the request.
    fn give_up(&self, keep: &mut Keep) {
        let keep = RefCell::new(keep);
        let is_asked = || keep.borrow_mut().0.is_asked().unwrap();
        let canceled = self.variables.renew(limit(), is_asked);
        assert_eq!(canceled, Err(RenewError::Canceled));
    }

    fn is_told(&self, notice: Notice) {
        assert_eq!(self.notices.recv_timeout(LONG), Ok(notice));
    }

    fn device_works(&self, device: &VariableDevice) {
        let request = variable(3, &[7; 9]);
        self.memory.guest_write(BUFFER, &request);
        write_u32(device, 0x04, request.len() as u32);
        write_u32(device, 0x08, BUFFER as u32);
        assert!(command(device, 2));
        assert_eq!(device.wait(|| false), Waited::Done);
    }
}

#[test]
fn another_process_takes_over_after_a_fault() {
    let (setup, service, mut keep) = setup();
    assert!(setup.variables.can_renew());
    assert_eq!(setup.variables.connection(), 1);
    let last_device = setup.next_device(40);
    setup.fail(1);
    service.end();
    // The fault stays until the other process is there.
    assert!(setup.variables.fault().is_some());
    let service = thread::scope(|scope| {
        let service = scope.spawn(|| {
            let service = keep.restart(5);
            keep.0.is_asked().unwrap();
            service
        });
        assert_eq!(setup.renew(), Ok(2));
        service.join().unwrap()
    });
    assert_eq!(setup.variables.connection(), 2);
    assert_eq!(setup.variables.fault(), None);
    let generation = prepare(&setup.variables);
    setup.variables.activate(generation).unwrap();
    setup.is_told(Notice::Activated);
    // The device of the last VM has nothing to do with the new process.
    assert!(command(&last_device, 2));
    assert_eq!(last_device.wait(|| false), Waited::Failed);
    drop(last_device);
    setup.device_works(&setup.next_device(0));
    assert!(setup.variables.can_renew());
    assert!(setup.notices.try_recv().is_err());
    assert_eq!(setup.end(service).len(), 1);
}

/// What the last process has answered belongs to the last VM, also if that takes it later.
#[test]
fn a_reply_of_the_last_connection_stays_there() {
    let (ours, theirs) = pair();
    let mut keep = Keep(RestartServer::new(theirs).unwrap());
    let script = |_: &Request, _, reply| vec![Step::Reply(reply), Step::End];
    let client = RestartClient::new(ours).unwrap();
    let (setup, service) = Setup::with(Timeouts::USUAL, Some(client), script);
    assert!(setup.begin(&variable(3, &[])));
    service.end();
    let fault = VariablesFault::Connection(Fault::Closed);
    setup.is_told(Notice::Failed {
        fault,
        connection: 1,
    });
    let next = thread::scope(|scope| {
        let next = scope.spawn(|| keep.restart(5));
        assert_eq!(setup.renew(), Ok(2));
        next.join().unwrap()
    });
    let device = setup.next_device(40);
    let buffer = variable(3, &[1; 16]);
    setup.memory.guest_write(BUFFER, &buffer);
    // Nobody has asked for anything here.
    assert_eq!(device.wait(|| false), Waited::Failed);
    assert_eq!(status(&device), SUCCESS);
    assert_eq!(setup.ram(BUFFER, buffer.len()), buffer);
    assert_eq!(setup.device.wait(|| false), Waited::Done);
    drop(device);
    drop(next);
}

/// Whatever goes wrong, the last fault stays, and there is exactly one request.
#[test]
fn a_failed_renewal_changes_nothing() {
    type Act = fn(&mut Keep);
    let cases: [(&str, Act, RenewError, bool); 7] = [
        (
            "none left",
            |keep| keep.answer(Restart::NoneLeft, 0),
            RenewError::NoneLeft,
            false,
        ),
        (
            "not ended",
            |keep| keep.answer(Restart::NotEnded, 3),
            RenewError::NotEnded,
            true,
        ),
        (
            "not started",
            |keep| keep.answer(Restart::NotStarted, 3),
            RenewError::NotStarted,
            true,
        ),
        (
            "the last one is not started",
            |keep| keep.answer(Restart::NotStarted, 0),
            RenewError::NotStarted,
            false,
        ),
        (
            "another file",
            |keep| {
                let file = std::fs::File::open("/dev/null").unwrap();
                keep.answer(Restart::Started(file.into()), 3);
            },
            RenewError::WrongSocket,
            true,
        ),
        (
            "keep ends",
            |keep| keep.0.close(),
            RenewError::Connection(Fault::Closed),
            false,
        ),
        (
            "no answer",
            |_| {},
            RenewError::Connection(Fault::TimedOut),
            false,
        ),
    ];
    for (name, act, expected, is_possible) in cases {
        let (setup, service, mut keep) = setup();
        setup.fail(1);
        service.end();
        let limit = match name {
            // Long enough for the request.
            "no answer" => Duration::from_secs(2),
            _ => LONG,
        };
        thread::scope(|scope| {
            scope.spawn(|| {
                keep.is_asked();
                act(&mut keep);
            });
            let result = setup.variables.renew(Instant::now() + limit, || false);
            assert_eq!(result, Err(expected), "{name}");
        });
        assert_eq!(setup.variables.can_renew(), is_possible, "{name}");
        let notice = setup.notices.try_recv();
        assert_eq!(notice == Ok(Notice::NotRenewable), !is_possible, "{name}");
        assert!(setup.variables.fault().is_some(), "{name}");
        assert_eq!(setup.variables.connection(), 1, "{name}");
        let call = setup.variables.call(Request::Reset, None, || false);
        assert!(matches!(call, Err(CallError::Failed(_))), "{name}");
        if is_possible {
            // Nothing else was asked for, and the next request is the second one.
            assert_eq!(keep.0.is_asked(), Ok(false), "{name}");
            thread::scope(|scope| {
                let next = scope.spawn(|| keep.restart(1));
                assert_eq!(setup.renew(), Ok(2), "{name}");
                drop(next.join().unwrap());
            });
        } else {
            assert_eq!(setup.renew(), Err(RenewError::NotPossible), "{name}");
        }
    }
}

#[test]
fn only_a_fault_can_be_renewed() {
    let (ours, theirs) = pair();
    let mut keep = RestartServer::new(theirs).unwrap();
    let client = RestartClient::new(ours).unwrap();
    let script = |_: &Request, _, reply| vec![Step::Reply(reply)];
    let (setup, service) = Setup::with(Timeouts::USUAL, Some(client), script);
    assert_eq!(setup.renew(), Err(RenewError::NotPossible));
    assert_eq!(keep.is_asked(), Ok(false));
    let finished = setup.variables.call(Request::Finish, None, || false);
    assert!(matches!(finished, Ok(Reply::Finished(_))));
    service.end();
    assert_eq!(setup.renew(), Err(RenewError::NotPossible));

    // Without `keep`, nothing changes.
    let (setup, service) = Setup::new(Timeouts::USUAL, |_, _, _| vec![Step::End]);
    assert!(!setup.variables.can_renew());
    setup.fail(1);
    assert_eq!(setup.renew(), Err(RenewError::NotPossible));
    assert!(setup.notices.try_recv().is_err());
    setup.end(service);
}

/// Somebody gives up, and the next one gets the answer to the same request.
#[test]
fn nobody_asks_twice() {
    let (setup, service, mut keep) = setup();
    setup.fail(1);
    service.end();
    setup.give_up(&mut keep);
    let variables = &setup.variables;
    thread::scope(|scope| {
        let (sender, waits) = channel();
        let first = scope.spawn(move || {
            variables.renew(limit(), || {
                let _ = sender.send(());
                false
            })
        });
        waits.recv_timeout(LONG).unwrap();
        // Another one takes its place.
        let second = scope.spawn(|| variables.renew(limit(), || false));
        while !first.is_finished() {
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(first.join().unwrap(), Err(RenewError::Canceled));
        let (ours, theirs) = pair();
        keep.answer(Restart::Started(ours), 5);
        assert_eq!(second.join().unwrap(), Ok(2));
        assert_eq!(keep.0.is_asked(), Ok(false));
        drop(Service::usual(theirs, false));
    });
}

/// The new process would stay otherwise.
#[test]
fn a_connection_that_nobody_wants_is_closed() {
    for is_dropped in [false, true] {
        let (setup, service, mut keep) = setup();
        setup.fail(1);
        service.end();
        setup.give_up(&mut keep);
        let (ours, theirs) = pair();
        let setup = (!is_dropped).then_some(setup);
        // The thread may have ended by now.
        let _ = keep.0.answer(Answer {
            result: Restart::Started(ours),
            left: 5,
        });
        assert_eq!(Service::usual(theirs, false).end().0, Fault::Closed);
        if let Some(setup) = setup {
            assert!(setup.variables.fault().is_some());
            assert_eq!(setup.variables.connection(), 1);
        }
    }
}

/// The VM goes on. Only the next fault is the last one.
#[test]
fn the_end_of_keep_is_told_while_the_variables_work() {
    let (setup, service, keep) = setup();
    drop(keep);
    setup.is_told(Notice::NotRenewable);
    assert!(!setup.variables.can_renew());
    assert_eq!(setup.variables.fault(), None);
    // Whoever begins to listen later learns it too, before the fault.
    setup.fail(1);
    let (sender, notices) = channel();
    setup
        .variables
        .on_notice(move |notice| sender.send(notice).unwrap());
    assert_eq!(notices.try_recv(), Ok(Notice::NotRenewable));
    assert!(matches!(notices.try_recv(), Ok(Notice::Failed { .. })));
    setup.end(service);
}

/// Whoever learns about the fault must know by then that nobody can wait for a reset.
#[test]
fn if_both_end_together_the_fault_comes_last() {
    let (ours, theirs) = pair();
    let keep = Mutex::new(Some(RestartServer::new(theirs).unwrap()));
    let script = |_: &Request, _, _| vec![Step::Saving(true), Step::End];
    let client = RestartClient::new(ours).unwrap();
    let (setup, service) = Setup::with(Timeouts::USUAL, Some(client), script);
    let (sender, notices) = channel();
    let service = Mutex::new(Some(service));
    setup.variables.on_notice(move |notice| {
        if notice == Notice::Delayed {
            // So the thread finds the end of both without a wait.
            service.lock().unwrap().take().unwrap().end();
            drop(keep.lock().unwrap().take());
        }
        sender.send(notice).unwrap();
    });
    assert_eq!(setup.send(&variable(3, &[])), Waited::Failed);
    let notices: Vec<_> = notices.try_iter().collect();
    let gone = notices.iter().position(|n| *n == Notice::NotRenewable);
    let failed = matches!(notices.last(), Some(Notice::Failed { .. }));
    assert!(gone.is_some() && failed, "{notices:?}");
}

/// The thread does not wait for a reset that nobody can want any more.
#[test]
fn the_connection_to_keep_ends_with_the_last_user() {
    for has_failed in [false, true] {
        let (setup, service, mut keep) = setup();
        if has_failed {
            setup.fail(1);
        }
        drop(setup);
        service.end();
        let start = Instant::now();
        while keep.0.is_asked().is_ok() {
            assert!(start.elapsed() < LONG);
            thread::sleep(Duration::from_millis(1));
        }
    }
}

/// The new connection works, but it is the last one.
#[test]
fn the_last_restart_is_told() {
    let (setup, service, mut keep) = setup();
    setup.fail(1);
    service.end();
    thread::scope(|scope| {
        let next = scope.spawn(|| keep.restart(0));
        assert_eq!(setup.renew(), Ok(2));
        setup.is_told(Notice::NotRenewable);
        assert!(!setup.variables.can_renew());
        assert_eq!(setup.variables.fault(), None);
        prepare(&setup.variables);
        drop(next.join().unwrap());
    });
}

/// Nobody knows what the thread would do next.
#[test]
fn a_defect_cannot_be_renewed() {
    let (ours, theirs) = pair();
    let client = RestartClient::new(ours).unwrap();
    let script = |_: &Request, _, _| vec![Step::Saving(true)];
    let (setup, service) = Setup::with(Timeouts::USUAL, Some(client), script);
    let (sender, notices) = channel();
    setup.variables.on_notice(move |notice| match notice {
        Notice::Delayed => panic!("expected"),
        notice => sender.send(notice).unwrap(),
    });
    assert_eq!(setup.send(&variable(3, &[])), Waited::Failed);
    assert_eq!(notices.try_recv(), Ok(Notice::NotRenewable));
    let (fault, connection) = (VariablesFault::Defect, 1);
    assert_eq!(notices.try_recv(), Ok(Notice::Failed { fault, connection }));
    assert_eq!(setup.renew(), Err(RenewError::NotPossible));
    drop(theirs);
    setup.end(service);
}

/// A call that only the connection to `keep` needs, without an effect. The last one is not one of these.
fn call_of_keep(name: &str) {
    let none = std::ptr::null_mut::<libc::c_void>();
    let flags = libc::MSG_DONTWAIT | libc::MSG_CMSG_CLOEXEC;
    // SAFETY: there is no file with this number, and the kernel refuses a list at this address.
    let result = unsafe {
        match name {
            "receive" => libc::recvmsg(-1, none.cast(), flags) as libc::c_int,
            "domain" => libc::getsockopt(-1, libc::SOL_SOCKET, libc::SO_DOMAIN, none, none.cast()),
            "type" => libc::getsockopt(-1, libc::SOL_SOCKET, libc::SO_TYPE, none, none.cast()),
            "three files" => libc::poll(none.cast(), 3, 0),
            _ => libc::poll(none.cast(), 2, 0),
        }
    };
    assert_eq!(result, -1);
}

/// The lists are known (`the_list_is_known`), but this thread also has to get the right one of them: if the
/// VM has no connection to `keep`, a call for that ends the process.
#[test]
fn the_calls_for_keep_are_only_allowed_with_it() {
    const CASE: &str = "TIVISOR_TEST_CALL_OF_KEEP";
    const TEST: &str =
        "uefi_variables::tests::renewal::the_calls_for_keep_are_only_allowed_with_it";
    if let Ok(case) = std::env::var(CASE) {
        let (name, has_keep) = case.split_once(',').unwrap();
        let (ours, theirs) = pair();
        let client = (has_keep == "true").then(|| RestartClient::new(ours).unwrap());
        // The thread of the variables calls this.
        let script = |_: &Request, _, reply| vec![Step::Saving(true), Step::Reply(reply)];
        let (setup, service) = Setup::with(Timeouts::USUAL, client, script);
        let (sender, results) = channel();
        let name = name.to_owned();
        setup.variables.on_notice(move |_| {
            call_of_keep(&name);
            sender.send(()).unwrap();
        });
        assert_eq!(setup.send(&variable(3, &[])), Waited::Done);
        results.recv_timeout(LONG).unwrap();
        drop(theirs);
        setup.end(service);
        return;
    }
    for name in ["receive", "domain", "type", "three files", "two files"] {
        for has_keep in [true, false] {
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "--nocapture", TEST])
                .env(CASE, format!("{name},{has_keep}"))
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&output.stdout);
            let errors = String::from_utf8_lossy(&output.stderr);
            let what = format!("{name}, {has_keep}: {}: {text}{errors}", output.status);
            if has_keep || name == "two files" {
                assert!(
                    output.status.success() && text.contains("1 passed"),
                    "{what}"
                );
            } else {
                assert_eq!(output.status.signal(), Some(libc::SIGSYS), "{what}");
            }
        }
    }
}
