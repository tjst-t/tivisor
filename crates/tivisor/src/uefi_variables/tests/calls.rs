use super::*;

/// Sends a reply for each value that arrives.
fn stepwise(timeouts: Timeouts) -> (Setup, Service, Sender<()>) {
    let (release, wait) = channel::<()>();
    let (setup, service) = Setup::new(timeouts, move |_, _, reply| {
        // The test has ended if there is an error.
        let _ = wait.recv();
        vec![Step::Reply(reply)]
    });
    (setup, service, release)
}

/// The VM is gone, but the other process still has to be known to have answered.
#[test]
fn a_call_comes_after_the_reply_to_the_guest() {
    let (setup, service, release) = stepwise(Timeouts::USUAL);
    let request = variable(3, &[]);
    assert!(setup.begin(&request));
    // The vCPU ends.
    let start = Instant::now();
    assert_eq!(setup.device.wait(|| true), Waited::Ended);
    assert!(start.elapsed() < Duration::from_secs(2));
    assert_eq!((setup.status(), setup.fault()), (BUSY, None));
    thread::scope(|scope| {
        let reset = scope.spawn(|| setup.variables.call(Request::Reset, None, || false));
        thread::sleep(Duration::from_millis(100));
        assert!(!reset.is_finished());
        release.send(()).unwrap();
        release.send(()).unwrap();
        assert_eq!(reset.join().unwrap(), Ok(Reply::Reset));
    });
    // The reply of the last VM goes nowhere, and the next one begins again.
    assert_eq!(setup.ram(BUFFER, request.len()), request);
    let next = VariableDevice::new(Arc::clone(&setup.memory), setup.variables.clone());
    assert_eq!((status(&next), next.was_used()), (SUCCESS, false));
    setup.memory.guest_write(BUFFER, &message(END_OF_DXE, &[0]));
    write_u32(&next, 0x04, 25);
    write_u32(&next, 0x08, BUFFER as u32);
    assert!(command(&next, 2));
    release.send(()).unwrap();
    assert_eq!(next.wait(|| false), Waited::Done);
    drop(next);
    let requests = setup.end(service);
    assert!(matches!(
        requests[..],
        [
            Request::Guest(_),
            Request::Reset,
            Request::Phase(Phase::EndOfDxe)
        ]
    ));
}

/// While the thread waits for the reply to the last VM, the operator resets it again and again and
/// gives up each time. Only the last call is left.
#[test]
fn canceled_calls_are_never_sent() {
    let (setup, service, release) = stepwise(Timeouts::USUAL);
    assert!(setup.begin(&variable(3, &[])));
    assert_eq!(setup.device.wait(|| true), Waited::Ended);
    for _ in 0..20 {
        let start = Instant::now();
        let reset = setup.variables.call(Request::Reset, None, || true);
        assert_eq!(reset, Err(CallError::Canceled));
        assert!(start.elapsed() < Duration::from_secs(2));
    }
    for _ in 0..3 {
        release.send(()).unwrap();
    }
    let next = setup.next_device(40);
    assert!(command(&next, 2));
    assert_eq!(next.wait(|| false), Waited::Done);
    drop(next);
    let finished = setup.variables.call(Request::Finish, None, || false);
    assert!(matches!(finished, Ok(Reply::Finished(Some(_)))));
    // This is no fault, but nothing else can be sent.
    assert_eq!(setup.fault(), None);
    let after = setup.variables.call(Request::Reset, None, || false);
    assert_eq!(after, Err(CallError::Ended));
    assert!(setup.notices.try_recv().is_err());
    let requests = setup.end(service);
    assert!(matches!(
        requests[..],
        [Request::Guest(_), Request::Guest(_), Request::Finish]
    ));
}

/// The VM has gone during a request, and the thread does nothing until the last value is dropped. The
/// process only answers the request if `is_answered`.
fn with_busy_thread(is_answered: bool) -> (Setup, Service, Sender<()>) {
    let (setup, service) = Setup::new(Timeouts::USUAL, move |request, _, reply| match request {
        Request::Guest(_) if is_answered => vec![Step::Saving(true), Step::Reply(reply)],
        Request::Guest(_) => vec![Step::Saving(true)],
        _ => vec![Step::Reply(reply)],
    });
    let (at_notice, is_there) = channel();
    let (go, wait) = channel::<()>();
    let wait = Mutex::new(wait);
    setup.variables.on_notice(move |_| {
        let _ = at_notice.send(());
        let _ = wait.lock().unwrap().recv();
    });
    assert!(setup.begin(&variable(3, &[])));
    is_there.recv_timeout(LONG).unwrap();
    assert_eq!(setup.device.wait(|| true), Waited::Ended);
    (setup, service, go)
}

/// The last VM is gone, so its request is not sent if the thread had no time for it yet.
#[test]
fn a_call_replaces_a_request_that_was_not_sent() {
    let (setup, service, go) = with_busy_thread(true);
    let next = setup.next_device(40);
    assert!(command(&next, 2));
    let (at_call, is_added) = channel();
    thread::scope(|scope| {
        let reset = scope.spawn(|| {
            // This is only asked when the call waits.
            let is_canceled = || {
                let _ = at_call.send(());
                false
            };
            setup.variables.call(Request::Reset, None, is_canceled)
        });
        // Whether or not the call has begun when that is noticed.
        assert_eq!(next.wait(|| true), Waited::Ended);
        // Otherwise the thread could still send the request of the guest first.
        is_added.recv_timeout(LONG).unwrap();
        drop(go);
        assert_eq!(reset.join().unwrap(), Ok(Reply::Reset));
    });
    drop(next);
    let requests = setup.end(service);
    assert!(matches!(requests[..], [Request::Guest(_), Request::Reset]));
}

/// The caller gives up at the same time as another one begins, so it must not take the new request away.
#[test]
fn a_canceled_call_does_not_remove_a_later_one() {
    let (setup, service, go) = with_busy_thread(true);
    let (at_call, is_added) = channel();
    thread::scope(|scope| {
        let (begin, begins) = channel::<()>();
        let (variables, at_call) = (&setup.variables, &at_call);
        let later = scope.spawn(move || {
            begins.recv().unwrap();
            let is_canceled = || {
                let _ = at_call.send(());
                false
            };
            let limit = Instant::now() + LONG;
            variables.call(Request::Finish, Some(limit), is_canceled)
        });
        let is_canceled = || {
            begin.send(()).unwrap();
            is_added.recv_timeout(LONG).unwrap();
            true
        };
        let earlier = setup.variables.call(Request::Reset, None, is_canceled);
        assert_eq!(earlier, Err(CallError::Canceled));
        drop(go);
        let later = later.join().unwrap();
        assert!(matches!(later, Ok(Reply::Finished(_))), "{later:?}");
    });
    let requests = setup.end(service);
    assert!(matches!(requests[..], [Request::Guest(_), Request::Finish]));
}

/// Two calls come before the thread looks at the first one.
#[test]
fn a_later_limit_does_not_replace_an_earlier_one() {
    let (setup, service, go) = with_busy_thread(false);
    let start = Instant::now();
    let limit = Some(start + Duration::from_millis(300));
    let first = setup.variables.call(Request::Reset, limit, || true);
    assert_eq!(first, Err(CallError::Canceled));
    let go = Mutex::new(Some(go));
    // Only when the second call is there, the thread continues.
    let is_canceled = || {
        drop(go.lock().unwrap().take());
        false
    };
    let limit = Some(start + LONG);
    let second = setup.variables.call(Request::Finish, limit, is_canceled);
    let failed = CallError::Failed(VariablesFault::Connection(Fault::TimedOut));
    assert_eq!(second, Err(failed));
    // Without the first limit, a change has 15 seconds.
    assert!(start.elapsed() < Duration::from_secs(10));
    setup.end(service);
}

/// Also if nothing else is in progress.
#[test]
fn a_limit_is_for_the_call_itself() {
    let (setup, service) = Setup::new(Timeouts::USUAL, |_, _, _| vec![]);
    let start = Instant::now();
    let limit = start + Duration::from_millis(300);
    let finished = setup.variables.call(Request::Finish, Some(limit), || false);
    let failed = CallError::Failed(VariablesFault::Connection(Fault::TimedOut));
    assert_eq!(finished, Err(failed));
    assert!(start.elapsed() >= Duration::from_millis(300));
    assert!(start.elapsed() < Duration::from_secs(4));
    assert_eq!(setup.end(service), [Request::Finish]);
}

/// A reset that was sent already has to be answered before the last request.
#[test]
fn the_end_comes_after_a_reset_that_nobody_waits_for() {
    let (arrived, arrives) = channel();
    let (release, wait) = channel::<()>();
    let (setup, service) = Setup::new(Timeouts::USUAL, move |_, _, reply| {
        arrived.send(()).unwrap();
        // The test has ended if there is an error.
        let _ = wait.recv();
        vec![Step::Reply(reply)]
    });
    let is_canceled = AtomicBool::new(false);
    thread::scope(|scope| {
        let reset = scope.spawn(|| {
            let is_canceled = || is_canceled.load(Ordering::SeqCst);
            setup.variables.call(Request::Reset, None, is_canceled)
        });
        // One that was not sent would be given up.
        arrives.recv_timeout(LONG).unwrap();
        is_canceled.store(true, Ordering::SeqCst);
        assert_eq!(reset.join().unwrap(), Err(CallError::Canceled));
    });
    for _ in 0..2 {
        release.send(()).unwrap();
    }
    let finished = setup.variables.call(Request::Finish, None, || false);
    assert!(matches!(finished, Ok(Reply::Finished(_))));
    assert_eq!(setup.end(service), [Request::Reset, Request::Finish]);
}

/// The end has less time than a change usually has, which is for both together.
#[test]
fn a_limit_is_also_for_the_request_in_progress() {
    let (setup, service) = Setup::new(Timeouts::USUAL, |_, _, _| vec![Step::Saving(false)]);
    assert!(setup.begin(&variable(3, &[])));
    assert_eq!(setup.device.wait(|| true), Waited::Ended);
    let start = Instant::now();
    let limit = start + Duration::from_millis(300);
    let finished = setup.variables.call(Request::Finish, Some(limit), || false);
    let failed = CallError::Failed(VariablesFault::Connection(Fault::TimedOut));
    assert_eq!(finished, Err(failed));
    let time = start.elapsed();
    assert!(
        time >= Duration::from_millis(300) && time < Duration::from_secs(4),
        "{time:?}"
    );
    assert_eq!(setup.end(service).len(), 1);
}

/// A call without a limit does not remove the one of the call before.
#[test]
fn a_limit_is_never_extended() {
    let (setup, service) = Setup::new(Timeouts::USUAL, |_, _, _| vec![Step::Saving(false)]);
    assert!(setup.begin(&variable(3, &[])));
    assert_eq!(setup.device.wait(|| true), Waited::Ended);
    let start = Instant::now();
    let limit = start + Duration::from_millis(300);
    let first = setup.variables.call(Request::Reset, Some(limit), || true);
    assert_eq!(first, Err(CallError::Canceled));
    let second = setup.variables.call(Request::Finish, None, || false);
    assert!(matches!(second, Err(CallError::Failed(_))));
    assert!(start.elapsed() < Duration::from_secs(4));
    setup.end(service);
}

/// The other process then ends too, also during a request.
#[test]
fn the_connection_ends_with_its_last_user() {
    for has_request in [false, true] {
        let (setup, service) = Setup::new(Timeouts::USUAL, |_, _, _| vec![]);
        if has_request {
            assert!(setup.begin(&variable(3, &[])));
        }
        let Setup {
            variables, device, ..
        } = setup;
        drop(variables);
        drop(device);
        assert_eq!(service.end().0, Fault::Closed);
    }
}

/// vCPUs, resets and the end come at any time. Everything ends soon, nothing waits forever, and no
/// change is reported to a guest that was not stored.
#[test]
fn everything_at_the_same_time() {
    for round in 0..60_u64 {
        let stored = Arc::new(AtomicUsize::new(0));
        let for_service = Arc::clone(&stored);
        let fails = round % 4 == 3;
        let (setup, service) = Setup::new(timeouts(2000, 2000), move |request, number, reply| {
            if fails && number == 5 + round % 13 {
                return vec![Step::End];
            }
            thread::sleep(Duration::from_micros(
                (number * 7919 + round * 104_729) % 3000,
            ));
            if matches!(request, Request::Guest(_)) {
                for_service.fetch_add(1, Ordering::SeqCst);
            }
            vec![Step::Reply(reply)]
        });
        let told = AtomicUsize::new(0);
        let start = Instant::now();
        for vm in 0..4 {
            let device = VariableDevice::new(Arc::clone(&setup.memory), setup.variables.clone());
            setup.memory.guest_write(BUFFER, &variable(3, &[]));
            write_u32(&device, 0x04, 40);
            write_u32(&device, 0x08, BUFFER as u32);
            let is_over = AtomicBool::new(false);
            thread::scope(|scope| {
                for _ in 0..4 {
                    scope.spawn(|| {
                        while !is_over.load(Ordering::SeqCst) {
                            if command(&device, 2) {
                                match device.wait(|| is_over.load(Ordering::SeqCst)) {
                                    Waited::Done => told.fetch_add(1, Ordering::SeqCst),
                                    Waited::Ended | Waited::Failed => break,
                                };
                            }
                        }
                    });
                }
                thread::sleep(Duration::from_micros((round * 7 + vm * 13) * 97 % 9000));
                is_over.store(true, Ordering::SeqCst);
            });
            // The end can come during the reset.
            let gives_up = vm == 3;
            match setup.variables.call(Request::Reset, None, || gives_up) {
                Ok(Reply::Reset) => {}
                Err(CallError::Canceled) if gives_up => {}
                Err(CallError::Failed(_)) if fails => break,
                other => panic!("{other:?}"),
            }
        }
        let limit = Instant::now() + Duration::from_secs(5);
        match setup.variables.call(Request::Finish, Some(limit), || false) {
            Ok(Reply::Finished(_)) => {}
            Err(CallError::Failed(_)) if fails => {}
            other => panic!("{other:?}"),
        }
        assert!(start.elapsed() < LONG, "{:?}", start.elapsed());
        setup.end(service);
        assert!(told.into_inner() <= stored.load(Ordering::SeqCst));
    }
}
