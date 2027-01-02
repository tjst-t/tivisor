use super::*;

fn failed(fault: VariablesFault) -> Notice {
    Notice::Failed {
        fault,
        connection: 1,
    }
}

/// Every way in which the connection can fail during a request (5.1 in `06-variable-service.md`). The
/// guest never gets an answer.
#[test]
fn the_guest_gets_no_answer_after_a_fault() {
    type Script = fn(u64) -> Vec<Step>;
    let checking = Duration::from_millis(200);
    let saving = Duration::from_millis(400);
    let cases: [(&str, Script, Option<Fault>, Duration); 7] = [
        (
            "the process ends",
            |_| vec![Step::End],
            Some(Fault::Closed),
            Duration::ZERO,
        ),
        (
            "it does not answer",
            |_| vec![],
            Some(Fault::TimedOut),
            checking,
        ),
        (
            "it stores for too long",
            |_| vec![Step::Saving(false)],
            Some(Fault::TimedOut),
            saving,
        ),
        (
            "it ends while it stores",
            |_| vec![Step::Saving(false), Step::End],
            Some(Fault::Closed),
            Duration::ZERO,
        ),
        (
            "the reply has another length",
            |number| {
                vec![Step::Packet(
                    Packet::new(0x8006, number, &[0; 41]).to_bytes(),
                )]
            },
            None,
            Duration::ZERO,
        ),
        (
            "the reply is for another request",
            |number| {
                vec![Step::Packet(
                    Packet::new(0x8006, number - 1, &[0; 40]).to_bytes(),
                )]
            },
            None,
            Duration::ZERO,
        ),
        (
            "the reply is for another kind",
            |number| vec![Step::Packet(Packet::new(0x8007, number, &[]).to_bytes())],
            None,
            Duration::ZERO,
        ),
    ];
    for (name, script, fault, least) in cases {
        let (setup, service) = Setup::new(timeouts(200, 400), move |_, number, _| script(number));
        let request = variable(3, &[]);
        let start = Instant::now();
        assert_eq!(setup.send(&request), Waited::Failed, "{name}");
        assert!(start.elapsed() >= least, "{name}");
        let found = setup.fault().unwrap();
        match fault {
            Some(fault) => assert_eq!(found, fault, "{name}"),
            None => assert!(matches!(found, Fault::Invalid(_)), "{name}: {found}"),
        }
        assert_eq!(setup.ram(BUFFER, 40), request, "{name}");
        assert_eq!(setup.status(), BUSY, "{name}");
        // Whoever learns it before the vCPU can stop all of them.
        let notice = failed(VariablesFault::Connection(found));
        assert_eq!(setup.notices.try_recv(), Ok(notice), "{name}");
        // Nothing works again, and nothing waits.
        let error = CallError::Failed(VariablesFault::Connection(found));
        for request in [Request::Reset, Request::Save, Request::Finish] {
            assert_eq!(
                setup.variables.call(request, None, || false),
                Err(error),
                "{name}"
            );
        }
        // Also if the VM ends at the same time.
        for is_over in [false, true] {
            let next = setup.next_device(40);
            assert!(command(&next, 2));
            assert_eq!(next.wait(|| is_over), Waited::Failed, "{name}");
        }
        assert!(setup.notices.try_recv().is_err(), "{name}");
        // The phase cannot go on without the other process either.
        setup.end(service);
    }
}

/// The vCPU that waits, and with it the guest, comes after everybody who can stop the VM.
#[test]
fn the_notice_is_over_before_the_wait() {
    let (setup, service) = Setup::new(Timeouts::USUAL, |_, _, _| vec![Step::End]);
    let is_over = Arc::new(AtomicBool::new(false));
    let for_notice = Arc::clone(&is_over);
    setup.variables.on_notice(move |notice| {
        assert!(matches!(notice, Notice::Failed { .. }));
        thread::sleep(Duration::from_millis(200));
        for_notice.store(true, Ordering::SeqCst);
    });
    assert_eq!(setup.send(&variable(3, &[])), Waited::Failed);
    assert!(is_over.load(Ordering::SeqCst));
    setup.end(service);
}

/// The notice begins, and is not over before the test wants it.
fn slow_notice(setup: &Setup) -> (Receiver<()>, Sender<()>) {
    let (sender, begun) = channel();
    let (end, ends) = channel();
    let ends = Mutex::new(ends);
    setup.variables.on_notice(move |_| {
        sender.send(()).unwrap();
        ends.lock().unwrap().recv_timeout(LONG).unwrap();
    });
    (begun, end)
}

/// A request that does not wait for the notice is over in this time, except on a very busy computer.
const WATCH: Duration = Duration::from_millis(200);

/// Also if the vCPU asks while the notice is on its way.
#[test]
fn a_request_after_a_fault_waits_for_the_notice() {
    let (setup, service) = Setup::new(Timeouts::USUAL, |_, _, _| vec![Step::End]);
    let (begun, end) = slow_notice(&setup);
    assert!(setup.begin(&variable(3, &[])));
    begun.recv_timeout(LONG).unwrap();
    let next = setup.next_device(40);
    assert!(command(&next, 2));
    thread::scope(|scope| {
        let waits = scope.spawn(|| next.wait(|| false));
        thread::sleep(WATCH);
        assert!(!waits.is_finished());
        end.send(()).unwrap();
        assert_eq!(waits.join().unwrap(), Waited::Failed);
    });
    assert_eq!(setup.device.wait(|| false), Waited::Failed);
    setup.end(service);
}

/// Also if the request waits behind one of the VMM.
#[test]
fn a_request_that_has_not_begun_waits_for_the_notice() {
    let (sender, received) = channel();
    let (fail, fails) = channel();
    let mut fails = Some(fails);
    let (setup, service) = Setup::new(Timeouts::USUAL, move |request, _, _| {
        assert_eq!(request, &Request::Reset);
        sender.send(()).unwrap();
        vec![Step::WaitFor(fails.take().unwrap()), Step::End]
    });
    let (begun, end) = slow_notice(&setup);
    thread::scope(|scope| {
        let reset = scope.spawn(|| setup.variables.call(Request::Reset, None, || false));
        received.recv_timeout(LONG).unwrap();
        assert!(setup.begin(&variable(3, &[])));
        let waits = scope.spawn(|| setup.device.wait(|| false));
        fail.send(()).unwrap();
        begun.recv_timeout(LONG).unwrap();
        thread::sleep(WATCH);
        assert!(!waits.is_finished());
        end.send(()).unwrap();
        assert_eq!(waits.join().unwrap(), Waited::Failed);
        assert!(matches!(reset.join().unwrap(), Err(CallError::Failed(_))));
    });
    setup.end(service);
}

#[test]
fn a_fault_is_noticed_without_a_request() {
    let (setup, service) = Setup::new(Timeouts::USUAL, |_, _, reply| {
        vec![
            Step::Reply(reply),
            Step::Wait(Duration::from_millis(50)),
            Step::End,
        ]
    });
    assert_eq!(setup.send(&variable(3, &[])), Waited::Done);
    let failed = failed(VariablesFault::Connection(Fault::Closed));
    assert_eq!(setup.notices.recv_timeout(LONG), Ok(failed.clone()));
    // Whoever begins to listen later learns it too.
    let (sender, notices) = channel();
    setup
        .variables
        .on_notice(move |notice| sender.send(notice).unwrap());
    assert_eq!(notices.try_recv(), Ok(failed));
    setup.end(service);
}

/// A reply that was correct tells that the change is stored, so the guest gets it. The fault that
/// follows does not change that, and stops the VM a moment later.
#[test]
fn a_reply_before_a_fault_still_counts() {
    let (setup, service) = Setup::new(Timeouts::USUAL, |request, _, _| {
        let Request::Guest(request) = request else {
            panic!("another request");
        };
        let reply = Reply::Guest(vec![0x11; request.bytes().len()]);
        vec![Step::Reply(reply), Step::End]
    });
    assert!(setup.begin(&variable(3, &[])));
    // The vCPU looks only after both.
    assert!(matches!(
        setup.notices.recv_timeout(LONG),
        Ok(Notice::Failed { .. })
    ));
    assert_eq!(setup.device.wait(|| true), Waited::Done);
    assert_eq!(setup.ram(BUFFER, 40), [0x11; 40]);
    assert_eq!(setup.status(), SUCCESS);
    // The next request gets no answer.
    assert_eq!(setup.send(&variable(3, &[])), Waited::Failed);
    setup.end(service);
}

/// The firmware ignores an error here, so it must not get one.
#[test]
fn a_phase_that_cannot_be_sent_is_a_fault() {
    for request in [message(EXIT_BOOT_SERVICES, &[0]), variable(6, &[])] {
        let (setup, service) = Setup::new(Timeouts::USUAL, |_, _, _| vec![Step::End]);
        assert_eq!(setup.send(&request), Waited::Failed);
        assert_eq!(setup.ram(BUFFER, request.len()), request);
        assert_eq!(setup.status(), BUSY);
        setup.end(service);
    }
}

/// A panic of the thread must not leave a vCPU that waits forever.
#[test]
fn a_defect_of_the_thread_is_a_fault() {
    let (setup, service) = Setup::new(Timeouts::USUAL, |_, _, _| vec![Step::Saving(true)]);
    let (sender, notices) = channel();
    setup.variables.on_notice(move |notice| match notice {
        Notice::Delayed => panic!("expected"),
        notice => sender.send(notice).unwrap(),
    });
    assert_eq!(setup.send(&variable(3, &[])), Waited::Failed);
    assert_eq!(setup.variables.fault(), Some(VariablesFault::Defect));
    assert_eq!(notices.try_recv(), Ok(failed(VariablesFault::Defect)));
    setup.end(service);
}

#[test]
fn a_delay_is_told() {
    let (setup, service) = Setup::new(Timeouts::USUAL, |_, number, reply| {
        vec![Step::Saving(number % 2 == 0), Step::Reply(reply)]
    });
    // The first number after the start is 5.
    for expected in [None, Some(Notice::Delayed), None] {
        assert_eq!(setup.send(&variable(3, &[])), Waited::Done);
        assert_eq!(setup.notices.try_recv().ok(), expected);
    }
    setup.end(service);
}
