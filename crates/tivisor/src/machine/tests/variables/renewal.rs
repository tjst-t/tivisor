//! Resets after a fault, with another process for the variables (chapter 7 in `03-launcher.md`).

use tivisor_common::variables::restart::{Answer, Restart, RestartClient, RestartServer};
use tivisor_common::variables::{Note, Outcome, Refusal};

use super::*;
use crate::blockers::Remedy;
use crate::hotplug::Wanted;
use crate::hotplug::ready_tests::{disk, is_locked, new_file, open_again, wait_until_unlocked};
use crate::machine::activation::Activation;
use crate::machine::devices::{Failure, Phase as JobPhase};
use crate::machine::renewal::{NotReopened, Recovery};
use crate::machine::tests::device_changes::{Walker, Wishes, check_made};
use crate::machine::tests::port_devices::{FIRST, SECOND, Steps, hotplug};
use crate::uefi_variables::{RenewError, VariablesFault};

const LONG: Duration = Duration::from_secs(3600);

/// The side of `tivisor-variables keep`.
pub(super) struct Keep(Mutex<Option<RestartServer>>);

impl Keep {
    /// And that of the VMM, if the VM has it.
    pub(super) fn new(exists: bool) -> (Self, Option<RestartClient>) {
        if !exists {
            return (Self(Mutex::new(None)), None);
        }
        let (ours, theirs) = pair();
        let server = RestartServer::new(theirs).unwrap();
        let client = RestartClient::new(ours).unwrap();
        (Self(Mutex::new(Some(server))), Some(client))
    }

    fn is_asked(&self) -> bool {
        let mut server = self.0.lock().unwrap();
        // The connection ends with the machine.
        server.as_mut().unwrap().is_asked() == Ok(true)
    }

    fn wait_for_request(&self) {
        wait_until("the VMM asks for a process", || self.is_asked());
    }

    fn answer(&self, result: Restart, left: u32) {
        let mut server = self.0.lock().unwrap();
        let server = server.as_mut().unwrap();
        server.answer(Answer { result, left }).unwrap();
    }

    /// `keep` ends.
    fn end(&self) {
        *self.0.lock().unwrap() = None;
    }
}

/// What the caller of the machine does for a new process, without a record.
pub(super) fn reopen(
    variables: &Variables,
    is_canceled: &dyn Fn() -> bool,
) -> Result<Generation, NotReopened> {
    let call = |request| {
        let reply = variables.call(request, None, is_canceled);
        reply.map_err(|_| NotReopened)
    };
    call(Request::Hello(Hello::new(Image::Variables)))?;
    call(Request::Open(Recorded {
        owner: 1,
        generation: Some(generation(1)),
    }))?;
    match call(Request::Prepare { creates: true })? {
        Reply::Prepared { generation, .. } => Ok(generation),
        _ => Err(NotReopened),
    }
}

/// The VM works, and the operator has an hour for a reset after a fault.
fn with_keep() -> Options {
    Options {
        failure_timeout: LONG,
        has_keep: true,
        ..Options::default()
    }
}

/// A process that answers everything until this request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Until {
    Open,
    Prepare,
    Activate,
    Reset,
}

/// What it does then.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Then {
    Nothing,
    Ends,
    Refuses,
    /// It ends after its answer.
    EndsLater,
}

impl Guest {
    /// The connection fails, and the VM waits for the operator.
    fn fail(&self, service: Option<&OwnedFd>) {
        self.order(IDLE);
        // SAFETY: this call only needs a descriptor.
        let result = unsafe {
            let socket = service.unwrap_or(&self.socket);
            libc::shutdown(socket.as_raw_fd(), libc::SHUT_RDWR)
        };
        assert_eq!(result, 0, "{}", io::Error::last_os_error());
        wait_until("the VM has failed", || {
            self.handle.state() == VmState::Failed
        });
        // Nothing of a VM may run until the next process has confirmed.
        self.orders.is_active.store(false, SeqCst);
    }

    /// Starts another process after the request for it. Returns its end of the connection too.
    fn start_process(&self, left: u32, fault: Option<(Until, Then)>) -> (Service, OwnedFd) {
        let (ours, theirs) = pair();
        let socket = theirs.try_clone().unwrap();
        let orders = Arc::clone(&self.orders);
        let mut usual = Usual::default();
        let service = Service::start(theirs, false, move |request, _| {
            let reply = usual.answer(request);
            let point = match request {
                Request::Open(_) => Some(Until::Open),
                Request::Prepare { .. } => Some(Until::Prepare),
                Request::Activate(_) => Some(Until::Activate),
                Request::Reset => Some(Until::Reset),
                _ => None,
            };
            if let Some((until, then)) = fault
                && point == Some(until)
            {
                let (outcome, note) = (Outcome::Unchanged, Note::default());
                return match then {
                    Then::Nothing => vec![],
                    Then::Ends => vec![Step::End],
                    Then::EndsLater => vec![Step::Reply(reply), Step::End],
                    Then::Refuses => vec![Step::Reply(Reply::Refused(Refusal { outcome, note }))],
                };
            }
            match request {
                Request::Activate(_) => orders.is_active.store(true, SeqCst),
                Request::Guest(_) => drop(orders.arrived.fetch_add(1, SeqCst)),
                _ => {}
            }
            answer(reply)
        });
        self.keep.answer(Restart::Started(ours), left);
        (service, socket)
    }

    /// The operator resets the VM, and everything works.
    fn renew(&self, left: u32) -> (Service, OwnedFd) {
        let boot = self.handle.status().boot;
        assert_eq!(self.handle.reset(), Ok(boot + 1));
        self.keep.wait_for_request();
        let process = self.start_process(left, None);
        wait_until("the next VM runs", || {
            let status = self.handle.status();
            status.boot == boot + 1 && !status.vcpus.is_empty()
        });
        process
    }

    fn is_waiting(&self) {
        assert_eq!(self.handle.state(), VmState::Failed);
        assert!(self.result.try_recv().is_err());
    }

    fn faults(&self) -> Vec<Event> {
        let is_about_them = |event: &Event| {
            let Event::Failed { .. } = event else {
                return matches!(
                    event,
                    Event::VariablesFailed { .. } | Event::VariablesNotRenewable
                );
            };
            true
        };
        self.events.try_iter().filter(is_about_them).collect()
    }
}

/// The machine has ended because of the variables.
#[track_caller]
fn assert_over(guest: &Guest) -> VariablesFault {
    let result = guest.result();
    let Err(MachineError::VariablesFailed(fault)) = result else {
        panic!("{result:?}");
    };
    let ended = OperationError::NotAllowed(VmState::Ended);
    assert_eq!(guest.handle.reset(), Err(ended));
    assert_eq!(guest.orders.too_early.load(SeqCst), 0);
    assert_eq!(guest.orders.wrong.load(SeqCst), 0);
    fault
}

/// The next VM works like the first one, and its variables can fail again.
#[test]
fn a_reset_gets_another_process() {
    let guest = with_keep().start();
    guest.assert_works();
    let mut process: Option<(Service, OwnedFd)> = None;
    for round in 1..4 {
        guest.fail(process.as_ref().map(|(_, socket)| socket));
        guest.is_waiting();
        assert!(matches!(
            guest.handle.status().variables,
            Some(Health::Failed(_))
        ));
        // The events come later than the state.
        let mut events = Vec::new();
        wait_until("the failure is told", || {
            events.extend(guest.faults());
            matches!(events.last(), Some(Event::Failed { .. }))
        });
        assert!(
            matches!(
                events[..],
                [Event::VariablesFailed { .. }, Event::Failed { .. }]
            ),
            "{events:?}"
        );
        // Nothing is asked for before the reset.
        assert!(!guest.keep.is_asked());
        let next = guest.renew(9 - round);
        if let Some((service, _)) = process.replace(next) {
            service.end();
        }
        let status = guest.handle.status();
        assert_eq!(status.state, VmState::Running);
        assert_eq!(status.variables, Some(Health::Works));
        assert_eq!(status.error, None);
        assert_eq!(status.boot, round.into());
        assert_eq!(guest.handle.result(), None);
        assert!(!guest.handle.variables_have_failed());
        guest.assert_works();
        // An ordinary reset keeps the new process, and tells it.
        assert!(!guest.keep.is_asked());
    }
    guest.order(IDLE);
    let boot = guest.handle.reset().unwrap();
    wait_until("the VM is reset", || {
        let status = guest.handle.status();
        status.boot == boot && !status.vcpus.is_empty()
    });
    guest.assert_works();
    assert!(!guest.keep.is_asked());
    assert_eq!(guest.faults(), []);

    // The control thread of this VM can still change its devices, and close their files.
    let memory = {
        let state = guest.handle.0.lock();
        let Phase::Running { source, .. } = &state.phase else {
            panic!("no VM");
        };
        source.vm.ram()
    };
    let wishes = Arc::<Wishes>::default();
    let walker = Walker::new(&memory, 6, &wishes);
    let added = guest
        .handle
        .change_device(6, Wanted::Add(vec![walker]), boot);
    check_made(added.unwrap(), true);
    drop(memory);

    guest.handle.end();
    assert_requested(&guest.result);
    guest.end();
    let requests = process.unwrap().0.end().1;
    assert!(
        matches!(
            requests[..4],
            [
                Request::Open(_),
                Request::Prepare { .. },
                Request::Activate(_),
                Request::Guest(_)
            ]
        ),
        "{requests:?}"
    );
    let resets = requests.iter().filter(|r| **r == Request::Reset).count();
    assert_eq!(resets, 1);
}

/// The operator learns what would be accepted now.
#[test]
fn the_status_tells_whether_a_reset_helps() {
    let guest = with_keep().start();
    guest.assert_works();
    let blockers = || {
        let blockers = guest.handle.blockers(IO_LIMIT).into_iter();
        let blockers = blockers.map(|b| (b.code, b.remedies.to_vec()));
        blockers.collect::<Vec<_>>()
    };
    assert_eq!(blockers(), []);
    assert!(guest.handle.status().variables_can_restart);

    guest.fail(None);
    let reset = vec![Remedy::Reset, Remedy::Terminate];
    let both = [
        (Code::UefiVarsFault, reset.clone()),
        (Code::VmFailed, reset.clone()),
    ];
    assert_eq!(blockers(), both);
    assert!(guest.handle.status().variables_can_restart);
    assert!(!guest.handle.renews_variables());

    guest.handle.reset().unwrap();
    guest.keep.wait_for_request();
    let wait = vec![Remedy::Wait, Remedy::Terminate];
    assert_eq!(blockers(), [(Code::UefiVarsFault, wait)]);
    let status = guest.handle.status();
    assert!(status.variables_can_restart);
    assert!(matches!(status.variables, Some(Health::Failed(_))));
    assert_eq!(status.activity, Some(Activity::Resetting));
    assert!(guest.handle.renews_variables());
    assert!(matches!(guest.handle.result(), Some(Err(_))));
    // That of the last process says nothing about the next one.
    let is_reset = guest.handle.0.lock().activation == Activation::NotPrepared;
    assert!(is_reset);

    let process = guest.start_process(0, None);
    wait_until("the next VM runs", || {
        !guest.handle.status().vcpus.is_empty()
    });
    assert_eq!(blockers(), []);
    assert!(!guest.handle.renews_variables());
    guest.assert_works();

    // Nobody can get another process any more.
    guest.keep.end();
    wait_until("the VMM notices it", || {
        !guest.handle.status().variables_can_restart
    });
    guest.handle.end();
    assert_requested(&guest.result);
    drop(process);
}

/// Each step can fail, and the process can be too slow, or the operator can end the VM meanwhile. The
/// machine always ends, no guest runs, and the operator cannot try it again.
#[test]
fn a_renewal_that_fails_ends_the_machine() {
    #[derive(Debug, Clone, Copy)]
    enum Case {
        Keep(RenewError),
        Process(Until, Then),
    }
    let mut cases = vec![
        Case::Keep(RenewError::NoneLeft),
        Case::Keep(RenewError::NotEnded),
        Case::Keep(RenewError::NotStarted),
        Case::Keep(RenewError::Connection(Fault::Closed)),
        // The operator does not wait for an answer.
        Case::Keep(RenewError::Canceled),
    ];
    for until in [Until::Open, Until::Prepare, Until::Activate] {
        for then in [Then::Nothing, Then::Ends, Then::Refuses] {
            cases.push(Case::Process(until, then));
        }
    }
    for case in cases {
        println!("{case:?}");
        let guest = with_keep().start();
        guest.assert_works();
        guest.fail(None);
        let reads = guest.orders.reads.load(SeqCst);
        guest.handle.reset().unwrap();
        guest.keep.wait_for_request();
        // The reset is not over, and another one is the same.
        assert_eq!(
            guest.handle.status().activity,
            Some(Activity::Resetting),
            "{case:?}"
        );
        assert_eq!(guest.handle.reset(), Ok(1), "{case:?}");
        let start = Instant::now();
        let mut process = None;
        let mut is_ended = false;
        match case {
            Case::Keep(RenewError::NoneLeft) => guest.keep.answer(Restart::NoneLeft, 0),
            Case::Keep(RenewError::NotEnded) => guest.keep.answer(Restart::NotEnded, 3),
            Case::Keep(RenewError::NotStarted) => guest.keep.answer(Restart::NotStarted, 3),
            Case::Keep(RenewError::Canceled) => is_ended = true,
            Case::Keep(_) => guest.keep.end(),
            Case::Process(until, then) => {
                process = Some(guest.start_process(3, Some((until, then))).0);
                is_ended = then == Then::Nothing;
            }
        }
        if is_ended {
            thread::sleep(Duration::from_millis(100));
            assert!(guest.result.try_recv().is_err(), "{case:?}");
            guest.handle.end();
        }
        let fault = assert_over(&guest);
        assert!(start.elapsed() < SOON, "{case:?}");
        let is_right = match case {
            // Why the VM had to be reset.
            _ if is_ended => fault == VariablesFault::Connection(Fault::Closed),
            Case::Keep(error) => fault == VariablesFault::NotRenewed(error),
            Case::Process(Until::Activate, Then::Refuses) => fault == VariablesFault::Refused,
            Case::Process(_, Then::Refuses) => fault == VariablesFault::NotReopened,
            Case::Process(..) => fault == VariablesFault::NewConnection(Fault::Closed),
        };
        assert!(is_right, "{case:?}: {fault:?}");
        assert_eq!(guest.orders.reads.load(SeqCst), reads, "{case:?}");
        // There was only one request, and nobody waits again.
        if !matches!(
            case,
            Case::Keep(RenewError::Canceled | RenewError::Connection(_))
        ) {
            assert!(!guest.keep.is_asked(), "{case:?}");
        }
        guest.end();
        if let Some(service) = process {
            service.end();
        }
    }
}

/// Nobody has to wait for a reset that could not help.
#[test]
fn a_fault_ends_the_machine_if_a_reset_cannot_help() {
    type Prepare = fn(&Guest);
    let cases: [(&str, Duration, Prepare); 4] = [
        ("no time for a reset", Duration::ZERO, |guest| {
            guest.assert_works();
            guest.cut();
        }),
        ("keep has ended before", LONG, |guest| {
            guest.assert_works();
            guest.keep.end();
            wait_until("the operator knows it", || {
                guest.faults() == [Event::VariablesNotRenewable]
            });
            guest.assert_works();
            guest.cut();
        }),
        ("keep ends while the VM waits", LONG, |guest| {
            guest.assert_works();
            guest.fail(None);
            guest.is_waiting();
            guest.keep.end();
        }),
        ("the time is over", Duration::from_secs(1), |guest| {
            guest.assert_works();
            guest.fail(None);
        }),
    ];
    for (name, failure_timeout, prepare) in cases {
        println!("{name}");
        let guest = Options {
            failure_timeout,
            ..with_keep()
        }
        .start();
        prepare(&guest);
        let start = Instant::now();
        assert_over(&guest);
        assert!(start.elapsed() < SOON, "{name}");
        let faults = guest.faults();
        let count = |is_it: fn(&Event) -> bool| faults.iter().filter(|e| is_it(e)).count();
        assert!(
            count(|e| matches!(e, Event::VariablesFailed { .. })) <= 1,
            "{name}: {faults:?}"
        );
        guest.end();
    }
}

/// On a slow host, `keep` needs up to 20 seconds. The operator does not wait much longer for one that does
/// not answer at all, and then the disks are free again.
#[test]
fn keep_has_thirty_seconds_for_its_answer() {
    let guest = with_keep().start();
    guest.assert_works();
    guest.fail(None);
    guest.handle.reset().unwrap();
    guest.keep.wait_for_request();
    let start = Instant::now();
    wait_until("the end of the machine", || {
        guest.handle.state() == VmState::Ended || start.elapsed() > Duration::from_secs(40)
    });
    let time = start.elapsed();
    // The request was a moment before the start.
    let expected = Duration::from_secs(29)..Duration::from_secs(40);
    assert!(expected.contains(&time), "{time:?}");
    let fault = RenewError::Connection(Fault::TimedOut);
    assert_eq!(assert_over(&guest), VariablesFault::NotRenewed(fault));
    guest.end();
}

/// Another call of `run` is another start, which does not wait for a reset of the last VM.
#[test]
fn another_call_does_not_wait_for_a_reset() {
    let guest = Options {
        failure_timeout: SOON + Duration::from_secs(2),
        ..with_keep()
    }
    .start_with(|mut machine, result| {
        thread::spawn(move || {
            result.send(machine.run()).unwrap();
            result.send(machine.run())
        });
    });
    guest.assert_works();
    guest.fail(None);
    let first = guest.result();
    assert!(matches!(first, Err(MachineError::VariablesFailed(_))));
    let start = Instant::now();
    assert_over(&guest);
    assert!(start.elapsed() < SOON);
    guest.end();
}

/// Before the first process has begun, its failure means that the VM has not started.
#[test]
fn the_first_activation_is_never_repeated() {
    let (at_activation, asked) = channel();
    let (_go, wait) = channel::<()>();
    let guest = Options {
        activate: Box::new(move |reply| {
            at_activation.send(()).unwrap();
            let _ = wait.recv_timeout(Duration::from_secs(1));
            reply
        }),
        ..with_keep()
    }
    .start();
    asked.recv_timeout(TIMEOUT).unwrap();
    guest.cut();
    assert_over(&guest);
    assert!(!guest.keep.is_asked());
    guest.end();
}

/// The new process belongs to a VM that the operator had reset already.
#[test]
fn a_fault_during_a_reset_is_final() {
    let script = |request: &Request, _, reply| match request {
        Request::Reset => vec![Step::End],
        _ => answer(reply),
    };
    let guest = Options {
        script: Box::new(script),
        ..with_keep()
    }
    .start();
    guest.assert_works();
    guest.order(IDLE);
    guest.handle.reset().unwrap();
    assert_over(&guest);
    assert!(!guest.keep.is_asked());
    guest.end();
}

/// The operator has asked for the reset before the variables failed, and the VM is still there. They do not
/// have to ask again.
#[test]
fn a_fault_before_the_end_of_the_vm_does_not_stop_its_reset() {
    let guest = with_keep().start();
    guest.assert_works();
    guest.order(IDLE);
    let open = guest.block();
    let boot = guest.handle.reset().unwrap();
    guest.cut();
    wait_until("the VMM notices it", || {
        guest.handle.variables_have_failed()
    });
    guest.orders.is_active.store(false, SeqCst);
    assert!(!guest.keep.is_asked());
    let after: Vec<_> = guest
        .handle
        .blockers(IO_LIMIT)
        .iter()
        .map(|b| b.remedies[0])
        .collect();
    assert_eq!(after[0], Remedy::Wait);
    drop(open);
    guest.keep.wait_for_request();
    let (_service, _socket) = guest.start_process(3, None);
    wait_until("the next VM runs", || {
        let status = guest.handle.status();
        status.boot == boot && !status.vcpus.is_empty()
    });
    guest.assert_works();
    guest.handle.end();
    assert_requested(&guest.result);
}

/// The saved data belong to the VM that is gone after the reset.
#[test]
fn no_saved_data_belong_to_a_renewal() {
    for resets in [false, true] {
        let guest = with_keep().start();
        guest.assert_works();
        guest.finish_requests();
        let snapshot = Snapshot::new(&guest.handle);
        guest.fail(None);
        assert!(guest.handle.is_unchanged_since(snapshot.moment));
        if resets {
            guest.handle.reset().unwrap();
            guest.keep.wait_for_request();
        }
        guest.handle.end();
        assert_over(&guest);
        let is_unchanged = guest.handle.is_unchanged_since(snapshot.moment);
        assert_eq!(is_unchanged, !resets);
        guest.end();
    }
}

/// After the renewal, nothing remains of the fault: the VM can be saved, those data are its last state, and
/// the end is an ordinary one.
#[test]
fn the_fault_is_forgotten_after_a_renewal() {
    let guest = with_keep().start();
    guest.assert_works();
    // One that the fault interrupts would never end.
    guest.finish_requests();
    guest.fail(None);
    let (service, _) = guest.renew(3);
    // A late notice about the last connection says nothing about this one.
    guest.handle.0.note_variables(Notice::Failed {
        fault: VariablesFault::Connection(Fault::Closed),
        connection: 1,
    });
    assert!(!guest.handle.variables_have_failed());
    guest.assert_works();
    guest.finish_requests();
    let snapshot = Snapshot::new(&guest.handle);
    assert!(guest.handle.is_unchanged_since(snapshot.moment));
    guest.handle.end();
    assert_requested(&guest.result);
    assert!(guest.handle.is_unchanged_since(snapshot.moment));
    guest.end();
    service.end();
}

/// A disk waits for the operator when the variables fail. As after every reset, the next VM knows nothing of
/// that.
#[test]
fn a_disk_that_waits_does_not_stop_a_renewal() {
    let newest = Arc::new(Mutex::new(Weak::new()));
    let guest = Options {
        disk: Some(Arc::clone(&newest)),
        ..with_keep()
    }
    .start();
    let disk = || newest.lock().unwrap().upgrade().unwrap();
    guest.assert_works();
    guest.order(IDLE);
    let mut process: Option<(Service, OwnedFd)> = None;
    for _ in 0..2 {
        disk().fail();
        wait_until("the disk waits", || {
            guest.handle.status().pause_reasons == PauseReasons::DISK_ERROR
        });
        assert_eq!(guest.handle.failed_writes().waiting.len(), 1);
        guest.fail(process.as_ref().map(|(_, socket)| socket));
        guest.is_waiting();
        let next = guest.renew(3);
        if let Some((service, _)) = process.replace(next) {
            service.end();
        }
        guest.assert_works();
        guest.order(IDLE);
        let status = guest.handle.status();
        assert_eq!(status.state, VmState::Running);
        assert!(status.pause_reasons.is_empty(), "{status:?}");
        assert_eq!(guest.handle.failed_writes(), FailedWrites::default());
    }
    guest.handle.end();
    assert_requested(&guest.result);
    guest.end();
    process.unwrap().0.end();
}

/// The process ends during a save. Nobody gets half a save, and the next VM can be saved.
#[test]
fn a_save_during_the_fault_fails_and_the_next_one_works() {
    let guest = Options {
        script: Box::new(|request, _, reply| match request {
            Request::Save => vec![Step::End],
            _ => answer(reply),
        }),
        ..with_keep()
    }
    .start();
    guest.assert_works();
    guest.finish_requests();
    let [state, ram] = [(); 2].map(|()| memory_file());
    let files = SaveFiles {
        state: &state,
        ram: &ram,
    };
    let result = guest.handle.save(&files, TIMEOUT, &|| false);
    assert!(result.is_err(), "{result:?}");
    wait_until("the VM has failed", || {
        guest.handle.state() == VmState::Failed
    });
    guest.orders.is_active.store(false, SeqCst);
    guest.is_waiting();
    let (service, _) = guest.renew(3);
    guest.assert_works();
    guest.finish_requests();
    let snapshot = Snapshot::new(&guest.handle);
    assert!(guest.handle.is_unchanged_since(snapshot.moment));
    guest.handle.end();
    assert_requested(&guest.result);
    guest.end();
    service.end();
}

/// Before the process has begun to use the variables, its failure ends the machine at once.
#[test]
fn nobody_hears_that_a_reset_helps_before_the_start() {
    let guest = Options {
        is_paused: true,
        ..with_keep()
    }
    .start();
    wait_until("the VM waits", || guest.handle.state() == VmState::Paused);
    assert!(!guest.handle.status().variables_can_restart);
    guest.handle.resume(TIMEOUT).unwrap();
    guest.assert_works();
    assert!(guest.handle.status().variables_can_restart);
    guest.handle.end();
    assert_requested(&guest.result);
    guest.end();

    let guest = Options {
        is_paused: true,
        ..with_keep()
    }
    .start();
    wait_until("the VM waits", || guest.handle.state() == VmState::Paused);
    guest.cut();
    assert_over(&guest);
    guest.end();
}

/// The time for a reset is over, but the operator has asked for it before.
#[test]
fn the_time_for_a_reset_ends_with_the_reset() {
    const LIMIT: Duration = Duration::from_secs(1);
    // On a busy host, the reset can come too late. Then this has shown nothing.
    let was_in_time = (0..10).any(|_| {
        let guest = Options {
            failure_timeout: LIMIT,
            ..with_keep()
        }
        .start();
        guest.assert_works();
        guest.order(IDLE);
        let start = Instant::now();
        guest.cut();
        wait_until("the VM has failed", || {
            matches!(guest.handle.state(), VmState::Failed | VmState::Ended)
        });
        guest.orders.is_active.store(false, SeqCst);
        let result = guest.handle.reset();
        if result.is_err() {
            assert!(start.elapsed() >= LIMIT, "{result:?}");
            assert_over(&guest);
            guest.end();
            return false;
        }
        guest.keep.wait_for_request();
        // Nothing may happen in this time.
        thread::sleep(LIMIT * 2);
        let (service, _) = guest.start_process(3, None);
        guest.assert_works();
        guest.handle.end();
        assert_requested(&guest.result);
        guest.end();
        service.end();
        true
    });
    assert!(was_in_time);
}

/// The VM has failed already. A reset replaces that VM, and the process too.
#[test]
fn the_variables_can_fail_after_the_vm() {
    for (keep_ends, is_renewed) in [(false, true), (true, false), (false, false)] {
        let guest = Options {
            end_timeout: Some(Duration::from_millis(300)),
            ..with_keep()
        }
        .start();
        guest.assert_works();
        guest.order(IDLE);
        // The vCPU does not end in time.
        let open = guest.block();
        guest.handle.reset().unwrap();
        wait_until("the VM has failed", || {
            guest.handle.state() == VmState::Failed
        });
        drop(open);
        guest.orders.is_active.store(false, SeqCst);
        guest.cut();
        wait_until("the machine knows the fault", || {
            guest.handle.variables_have_failed()
        });
        if keep_ends {
            guest.keep.end();
            let result = guest.result();
            assert!(
                matches!(result, Err(MachineError::NotEnded(_))),
                "{result:?}"
            );
            guest.end();
            continue;
        }
        wait_until("the operator knows it", || {
            let mut events = guest.events.try_iter();
            events.any(|e| matches!(e, Event::VariablesFailed { .. }))
        });
        guest.is_waiting();
        if !is_renewed {
            // From the reset on, only the variables count.
            guest.handle.reset().unwrap();
            guest.keep.wait_for_request();
            guest.keep.answer(Restart::NotStarted, 3);
            let fault = assert_over(&guest);
            assert_eq!(fault, VariablesFault::NotRenewed(RenewError::NotStarted));
            guest.end();
            continue;
        }
        let (service, _) = guest.renew(1);
        guest.assert_works();
        guest.handle.end();
        assert_requested(&guest.result);
        guest.end();
        service.end();
    }
}

/// A pause of the operator stays, and another one can come during the renewal.
#[test]
fn the_next_vm_stays_paused() {
    for is_before in [true, false] {
        let guest = with_keep().start();
        guest.assert_works();
        guest.order(IDLE);
        if is_before {
            guest.handle.pause(TIMEOUT).unwrap();
        }
        guest.fail(None);
        let reads = guest.orders.reads.load(SeqCst);
        guest.handle.reset().unwrap();
        guest.keep.wait_for_request();
        let service = thread::scope(|scope| {
            let pause = (!is_before).then(|| {
                let pause = scope.spawn(|| guest.handle.pause(TIMEOUT));
                thread::sleep(Duration::from_millis(100));
                assert!(!pause.is_finished());
                pause
            });
            let (service, _) = guest.start_process(3, None);
            if let Some(pause) = pause {
                assert_eq!(pause.join().unwrap(), Ok(()));
            }
            service
        });
        wait_until("the next VM is there", || {
            let status = guest.handle.status();
            status.state == VmState::Paused && status.activity.is_none() && status.boot == 1
        });
        thread::sleep(Duration::from_millis(50));
        assert_eq!(guest.orders.reads.load(SeqCst), reads);
        guest.handle.resume(TIMEOUT).unwrap();
        guest.assert_works();
        guest.handle.end();
        assert_requested(&guest.result);
        guest.end();
        service.end();
    }
}

/// The new process works, but it is the last one. Its failure ends the machine.
#[test]
fn the_last_process_is_told() {
    let guest = with_keep().start();
    guest.assert_works();
    guest.fail(None);
    let (service, socket) = guest.renew(0);
    guest.assert_works();
    // The events come later than the state.
    let mut faults = Vec::new();
    wait_until("the operator knows it", || {
        faults.extend(guest.faults());
        faults.contains(&Event::VariablesNotRenewable)
    });
    let [failures @ .., Event::VariablesNotRenewable] = &faults[..] else {
        panic!("{faults:?}");
    };
    let is_right =
        |event: &Event| matches!(event, Event::VariablesFailed { .. } | Event::Failed { .. });
    assert!(
        !failures.is_empty() && failures.iter().all(is_right),
        "{faults:?}"
    );
    // SAFETY: this call only needs a descriptor.
    unsafe { libc::shutdown(socket.as_raw_fd(), libc::SHUT_RDWR) };
    assert_over(&guest);
    let faults = guest.faults();
    assert!(
        matches!(faults[..], [Event::VariablesFailed { .. }]),
        "{faults:?}"
    );
    guest.end();
    service.end();
}

/// The process fails again after it has confirmed, and before the next VM exists. Whatever the moment
/// is, no guest runs without its variables.
#[test]
fn a_new_process_that_fails_soon_stops_the_guest() {
    let mut random = random_numbers(394);
    let mut outcomes = [0; 2];
    for round in 0..60 {
        let guest = with_keep().start();
        guest.assert_works();
        guest.fail(None);
        guest.handle.reset().unwrap();
        guest.keep.wait_for_request();
        let (service, socket) = guest.start_process(3, None);
        let wait = Duration::from_micros(random() % [5_000, 50_000, 500_000][round % 3]);
        let start = Instant::now();
        while start.elapsed() < wait {
            std::hint::spin_loop();
        }
        // SAFETY: this call only needs a descriptor.
        unsafe { libc::shutdown(socket.as_raw_fd(), libc::SHUT_RDWR) };
        // It ends, or it waits for another reset.
        wait_until("the fault has stopped the VM", || {
            guest.handle.state() == VmState::Failed || guest.handle.state() == VmState::Ended
        });
        let reads = guest.orders.reads.load(SeqCst);
        if guest.handle.state() == VmState::Failed {
            outcomes[0] += 1;
            assert_eq!(guest.handle.0.lock().recovery, Recovery::Possible);
            guest.orders.is_active.store(false, SeqCst);
            let (_service, _) = guest.renew(1);
            guest.assert_works();
            guest.handle.end();
            assert_requested(&guest.result);
        } else {
            outcomes[1] += 1;
            assert_over(&guest);
            assert_eq!(guest.orders.reads.load(SeqCst), reads);
        }
        guest.end();
        service.end();
    }
    println!("waits for another reset, ended: {outcomes:?}");
    assert!(outcomes.iter().all(|&count| count > 0), "{outcomes:?}");
}

/// The new process confirms and ends at once. The machine learns both at the same time.
#[test]
fn a_confirmation_does_not_hide_a_failure() {
    let guest = with_keep().start_with(|mut machine, result| {
        let handle = machine.handle();
        thread::spawn(move || {
            hook::set(Point::ActivationAsked, move || {
                wait_until("the machine has both notices", || {
                    let state = handle.0.lock();
                    state.activation == Activation::Done && state.recovery == Recovery::None
                });
            });
            result.send(machine.run())
        });
    });
    guest.assert_works();
    guest.fail(None);
    guest.handle.reset().unwrap();
    guest.keep.wait_for_request();
    let fault = Some((Until::Activate, Then::EndsLater));
    let service = guest.start_process(3, fault).0;
    let fault = assert_over(&guest);
    assert_eq!(fault, VariablesFault::NewConnection(Fault::Closed));
    guest.end();
    service.end();
}

/// A reset fails because something of the last VM is left. The operator can try it again, and no process
/// was wasted.
#[test]
fn a_reset_that_waits_too_long_for_the_last_vm_can_be_repeated() {
    for keep_ends in [false, true] {
        let guest = with_keep().start_with(|mut machine, result| {
            machine.leave_timeout = Duration::from_millis(50);
            thread::spawn(move || result.send(machine.run()));
        });
        guest.assert_works();
        let ram = {
            let state = guest.handle.0.lock();
            let Phase::Running { source, .. } = &state.phase else {
                panic!("no VM");
            };
            source.vm.ram()
        };
        guest.fail(None);
        for _ in 0..2 {
            let boot = guest.handle.status().boot;
            assert_eq!(guest.handle.reset(), Ok(boot + 1));
            wait_until("the reset has failed", || {
                let status = guest.handle.status();
                status.state == VmState::Failed && status.boot == boot + 1
            });
            assert!(!guest.keep.is_asked());
            assert!(!guest.handle.renews_variables());
            assert!(guest.handle.status().variables_can_restart);
            let remedies: Vec<_> = (guest.handle.blockers(IO_LIMIT).iter())
                .map(|blocker| blocker.remedies[0])
                .collect();
            assert_eq!(remedies, [Remedy::Reset; 2]);
        }
        guest.is_waiting();
        if keep_ends {
            // Nobody waits any more for a reset that could not help.
            guest.keep.end();
            let result = guest.result();
            assert!(
                matches!(result, Err(MachineError::StillInUse)),
                "{result:?}"
            );
            drop(ram);
            guest.end();
            continue;
        }
        drop(ram);
        let (service, _) = guest.renew(3);
        guest.assert_works();
        guest.handle.end();
        assert_requested(&guest.result);
        guest.end();
        service.end();
    }
}

/// The variables fail when a later VM is complete, but its vCPUs do not run yet. A reset then is not the
/// start of that VM, which never runs.
#[test]
fn a_reset_after_a_fault_before_the_start_is_done() {
    for point in [Point::Starting, Point::Announced, Point::Restored] {
        for is_before in [false, true] {
            println!("{point:?}, the reset comes first: {is_before}");
            let (at_point, is_there) = channel();
            let (go, wait) = channel::<()>();
            let guest = with_keep().start_with(|mut machine, result| {
                thread::spawn(move || {
                    hook::set(point, move || {
                        // That was the first VM.
                        hook::set(point, move || {
                            at_point.send(()).unwrap();
                            wait.recv().unwrap();
                        });
                    });
                    result.send(machine.run())
                });
            });
            guest.assert_works();
            guest.order(IDLE);
            assert_eq!(guest.handle.reset(), Ok(1));
            is_there.recv_timeout(TIMEOUT).unwrap();
            if is_before {
                // That is still the start of this VM.
                assert_eq!(guest.handle.reset(), Ok(1));
            }
            guest.cut_and_wait();
            guest.orders.is_active.store(false, SeqCst);
            if !is_before {
                assert_eq!(guest.handle.reset(), Ok(2));
            }
            go.send(()).unwrap();
            guest.keep.wait_for_request();
            let (service, _) = guest.start_process(3, None);
            wait_until("the next VM runs", || {
                let status = guest.handle.status();
                status.boot == 2 && !status.vcpus.is_empty()
            });
            guest.assert_works();
            guest.handle.end();
            assert_requested(&guest.result);
            guest.end();
            service.end();
        }
    }
}

/// `keep` ends while the machine learns how to get another process. Whichever of them is first at the lock,
/// the machine knows it afterwards. Between the question and the lock must be nothing else: this test
/// cannot notice that.
#[test]
fn the_end_of_keep_is_not_missed_before_the_start() {
    for _ in 0..3 {
        let mut kept = None;
        let guest = with_keep().start_with(|machine, result| kept = Some((machine, result)));
        let (mut machine, result) = kept.unwrap();
        let state = guest.handle.0.lock();
        let caller = thread::spawn(move || {
            machine.renew_variables_with(Box::new(reopen));
            machine
        });
        // Both wait for the lock then, or nearly.
        thread::sleep(Duration::from_millis(10));
        guest.keep.end();
        thread::sleep(Duration::from_millis(20));
        drop(state);
        let mut machine = caller.join().unwrap();
        wait_until("the machine has the notice", || {
            guest.handle.0.lock().must_tell_not_renewable
        });
        assert!(!guest.handle.0.lock().variables_are_renewable);
        thread::spawn(move || result.send(machine.run()));
        guest.handle.end();
        assert_requested(&guest.result);
        guest.end();
    }
}

/// A process that does not answer may still run. Its connection is closed before anybody asks for another
/// one, or `keep` would wait for its end.
#[test]
fn the_last_connection_is_closed_before_the_request() {
    let guest = Options {
        timeouts: timeouts(200, 400),
        script: Box::new(|request, _, reply| match request {
            Request::Guest(_) => vec![],
            _ => answer(reply),
        }),
        ..with_keep()
    }
    .start();
    guest.begin();
    wait_until("the VM has failed", || {
        guest.handle.state() == VmState::Failed
    });
    guest.orders.is_active.store(false, SeqCst);
    guest.handle.reset().unwrap();
    guest.keep.wait_for_request();
    let mut socket = libc::pollfd {
        fd: guest.socket.as_raw_fd(),
        events: 0,
        revents: 0,
    };
    // SAFETY: this is one entry, and the call does not wait.
    assert_eq!(unsafe { libc::poll(&mut socket, 1, 0) }, 1);
    assert_ne!(socket.revents & libc::POLLHUP, 0);
    guest.handle.end();
    let fault = assert_over(&guest);
    assert_eq!(fault, VariablesFault::Connection(Fault::TimedOut));
    guest.end();
}

/// What the last process has still answered belongs to the last VM. The vCPU of the next one only gets
/// answers of the new process, which are for its own requests.
#[test]
fn an_answer_to_the_last_vm_stays_there() {
    for ends_first in [false, true] {
        let mut guest = Options {
            script: Box::new(move |request: &Request, _, reply| match request {
                Request::Guest(_) if ends_first => vec![Step::End],
                Request::Guest(_) => {
                    let mut steps = answer(reply);
                    steps.push(Step::End);
                    steps
                }
                _ => answer(reply),
            }),
            ..with_keep()
        }
        .start();
        // Only the process has its end now, so the connection ends with it.
        guest.socket = File::open("/dev/null").unwrap().into();
        guest.begin();
        wait_until("the VM has failed", || {
            guest.handle.state() == VmState::Failed
        });
        guest.orders.is_active.store(false, SeqCst);
        let done = guest.done();
        assert!(done <= u64::from(!ends_first));
        let sent = guest.orders.sent.load(SeqCst);
        let (service, _) = guest.renew(3);
        thread::sleep(Duration::from_millis(50));
        assert_eq!(guest.done(), done);
        for count in 1..4 {
            guest.begin();
            wait_until("the guest has its reply", || guest.done() >= done + count);
        }
        guest.handle.end();
        assert_requested(&guest.result);
        assert_eq!(guest.orders.was_busy.load(SeqCst), 0);
        let sent = guest.orders.sent.load(SeqCst) - sent;
        guest.end();
        let requests = service.end().1;
        let of_guest = requests.iter().filter(|r| matches!(r, Request::Guest(_)));
        // A vCPU can read an order twice, and then sends two requests.
        assert!(sent >= 3);
        let received = of_guest.count() as u64;
        // The end of the machine can cancel the last one before it is sent. There is never one more.
        assert!(
            received == sent || received + 1 == sent,
            "{received} of {sent}"
        );
    }
}

/// A restored VM can be reset too, and starts from its firmware then.
#[test]
fn a_restored_vm_gets_another_process() {
    // The same devices.
    let first = with_keep().start();
    first.assert_works();
    first.order(IDLE);
    let saved = Snapshot::new(&first.handle);
    first.handle.end();
    assert_requested(&first.result);
    first.end();

    let guest = Options {
        saved: Some(saved),
        ..with_keep()
    }
    .start();
    guest.assert_works();
    guest.fail(None);
    // It has run, so nobody may say that the saved data still fit to the disks.
    assert!(!guest.handle.has_only_begun_variables());
    let (service, _) = guest.renew(3);
    guest.assert_works();
    guest.handle.end();
    assert_requested(&guest.result);
    assert!(!guest.handle.has_only_begun_variables());
    guest.end();
    service.end();
}

/// Faults, resets and pauses at any time. In the end, either the machine has ended because of a fault, or
/// it works. No guest ever runs without a process for its variables.
#[test]
fn random_faults_and_resets() {
    let rounds = std::env::var("TIVISOR_STRESS_ROUNDS").map_or(8, |n| n.parse().unwrap());
    let mut counts = [0u64; 4];
    for round in 0..rounds {
        let mut random = random_numbers(round + 5000);
        let guest = Options {
            vcpus: [1, 4][round as usize % 2],
            ..with_keep()
        }
        .start();
        let handle = guest.handle.clone();
        wait_until("the VM runs", || handle.has_started());
        guest.order(SEND);
        let mut socket = guest.socket.try_clone().unwrap();
        let mut services = Vec::new();
        for _ in 0..150 {
            // Most faults come while a VM runs, because a reset cannot get over the others.
            let status = handle.status();
            let is_resetting = status.activity == Some(Activity::Resetting);
            match random() % 8 {
                0 | 1 if !is_resetting || random().is_multiple_of(200) => {
                    // SAFETY: this call only needs a descriptor.
                    unsafe { libc::shutdown(socket.as_raw_fd(), libc::SHUT_RDWR) };
                    counts[0] += 1;
                }
                2..5 => counts[1] += u64::from(handle.reset().is_ok()),
                5 => drop(handle.pause(Duration::from_micros(random() % 4000))),
                _ => {}
            }
            let start = Instant::now();
            let wait = Duration::from_micros(random() % 20_000);
            while start.elapsed() < wait {
                if guest.keep.is_asked() {
                    // Everything of the last VM is gone.
                    guest.orders.is_active.store(false, SeqCst);
                    let (service, new) = guest.start_process(9, None);
                    socket = new;
                    services.push(service);
                    counts[2] += 1;
                }
                thread::sleep(Duration::from_micros(200));
            }
            let _ = handle.resume(Duration::from_millis(random() % 20));
        }
        let limit = Instant::now() + TIMEOUT;
        loop {
            assert!(Instant::now() < limit, "{round}: {:?}", handle.status());
            if handle.state() == VmState::Ended {
                counts[3] += 1;
                assert_over(&guest);
                break;
            }
            if guest.keep.is_asked() {
                guest.orders.is_active.store(false, SeqCst);
                services.push(guest.start_process(9, None).0);
            }
            match handle.state() {
                VmState::Failed => drop(handle.reset()),
                VmState::Paused => drop(handle.resume(Duration::from_millis(1))),
                _ => {
                    let before = guest.done();
                    thread::sleep(Duration::from_millis(5));
                    if guest.done() > before && !handle.variables_have_failed() {
                        handle.end();
                        let result = guest.result();
                        assert!(matches!(result, Ok(End::Requested)), "{round}: {result:?}");
                        break;
                    }
                }
            }
        }
        assert_eq!(guest.orders.wrong.load(SeqCst), 0);
        guest.end();
        for service in services {
            service.end();
        }
    }
    println!("faults, resets, new processes, ends after a fault: {counts:?}");
    assert!(counts[2] > 0);
}

/// What goes on behind the ports when the variables fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Going {
    Check,
    /// The device is ready, but the guest is not.
    Wait,
    CleanUp,
}

/// The failure ends the jobs, and a device that no guest has seen does not come into the next VM. Nothing of
/// this waits for the next process or keeps it waiting, and the next VM has the other devices.
#[test]
fn devices_come_and_go_around_a_reset_with_another_process() {
    for going in [Going::Check, Going::Wait, Going::CleanUp] {
        println!("{going:?}");
        let first = new_file();
        let hotplug = hotplug(Some(&first));
        let (files, names) = (hotplug.files.clone(), hotplug.names.clone());
        let options = Options {
            hotplug: Some(hotplug),
            ..with_keep()
        };
        let guest = options.start();
        guest.assert_works();
        let handle = &guest.handle;
        let add = |file: &OwnedFd, name| {
            let (listener, steps) = Steps::new();
            let device = disk(open_again(file, false), false);
            let result = handle.add_device(SECOND, device, names.reserve(name), LONG, listener);
            assert!(result.is_ok());
            steps.expect_phases(&[JobPhase::Checking]);
            steps
        };
        let new = new_file();
        let mut held = None;
        let steps = match going {
            Going::Check => {
                // The check cannot register its file.
                held = Some(files.hold_for_test());
                add(&new, "new")
            }
            Going::Wait => {
                let steps = add(&new, "new");
                steps.expect_phases(&[JobPhase::WaitingForOs]);
                steps
            }
            Going::CleanUp => {
                let (listener, steps) = Steps::new();
                handle.remove_device(FIRST, LONG, listener).unwrap();
                steps.expect_phases(&[JobPhase::WaitingForGuest]);
                // The disk cannot end its registration.
                held = Some(files.hold_for_test());
                let boot = handle.status().boot;
                // As if the guest had given it back. Nobody waits for this answer.
                drop(handle.change_device(FIRST, Wanted::Remove, boot).unwrap());
                steps.expect_phases(&[JobPhase::Destroying]);
                steps
            }
        };
        guest.fail(None);
        steps.expect_end(crate::machine::devices::Step::Failed(Failure::VmFailed));
        if going == Going::Wait {
            wait_until_unlocked(&new);
        }
        let (service, _) = guest.renew(5);
        wait_until("everybody knows of the VM", || {
            handle.0.lock().announced_vcpus().is_some()
        });
        guest.assert_works();
        drop(held);
        wait_until("one disk is open at most", || {
            files.len() == usize::from(going != Going::CleanUp)
        });
        let ids = || -> Vec<_> { names.all().into_iter().map(|(_, d)| d.id).collect() };
        if going == Going::CleanUp {
            wait_until_unlocked(&first);
            wait_until("the name is gone", || ids().is_empty());
        } else {
            assert!(is_locked(&first));
            assert_eq!(ids(), ["first"]);
        }
        wait_until_unlocked(&new);

        // The next one comes with the next reset, because this guest never allows the event. It is another
        // file, because the last check can still close its own.
        let next = new_file();
        let steps = add(&next, "next");
        steps.expect_phases(&[JobPhase::WaitingForOs]);
        guest.order(IDLE);
        handle.reset().unwrap();
        steps.expect_phases(&[JobPhase::WaitingForGuest]);
        guest.assert_works();
        wait_until("the disk has its name", || {
            ids().last().is_some_and(|id| id == "next")
        });
        handle.end();
        assert_requested(&guest.result);
        guest.end();
        service.end();
        wait_until("all files are closed", || files.len() == 0);
        for file in [new, next] {
            wait_until_unlocked(&file);
        }
    }
}
