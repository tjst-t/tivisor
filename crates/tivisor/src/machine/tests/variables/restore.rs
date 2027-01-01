//! Saving and restoring a VM whose UEFI variables are kept by another process (7.5).

use std::sync::atomic::AtomicUsize;

use tivisor_common::variables::{MAX_SAVED, Note, Outcome, Phase as StartPhase, Refusal};

use super::activation::{held, resets};
use super::*;
use crate::saved::VariablesState;
use crate::uefi_variables::tests::{END_OF_DXE, message};

/// A VM whose guest has used the variables and told this phase of its start.
fn saved_in(phase: StartPhase, vcpus: u32) -> Snapshot {
    let guest = Options {
        vcpus,
        ..Options::default()
    }
    .start();
    guest.assert_works();
    guest.set_phase(phase);
    let snapshot = Snapshot::new(&guest.handle);
    guest.assert_ended_by_operator();
    snapshot
}

fn saved() -> Snapshot {
    saved_in(StartPhase::Start, 1)
}

fn restored(saved: Snapshot) -> Options {
    Options {
        saved: Some(saved),
        ..Options::default()
    }
}

impl Guest {
    fn attached<T>(&self, look: impl FnOnce(&crate::uefi_variables::VariableDevice) -> T) -> T {
        let state = self.handle.0.lock();
        let Phase::Running { source, .. } = &state.phase else {
            panic!("there is no VM");
        };
        look(source.firmware.as_ref().unwrap().variable_device_for_test())
    }

    fn device(&self) -> crate::uefi_variables::VariableDeviceState {
        self.attached(|device| device.state().unwrap())
    }

    /// The guest does nothing more until it gets another order.
    pub(super) fn finish_requests(&self) {
        self.order(IDLE);
        let orders = &self.orders;
        let ends = [&orders.done, &orders.elsewhere, &orders.was_busy];
        wait_until("all requests end", || {
            let sent = orders.sent.load(SeqCst);
            ends.map(|count| count.load(SeqCst)).iter().sum::<u64>() == sent
        });
    }

    /// The guest tells that phase, and the next request is as before.
    fn set_phase(&self, phase: StartPhase) {
        self.finish_requests();
        let request = match phase {
            StartPhase::Start => return,
            // There is no result, so the guest sees its own zeros.
            StartPhase::EndOfDxe => [&message(END_OF_DXE, &[])[..], &[0; 16]].concat(),
            StartPhase::ReadyToBoot => variable(5, &[]),
            StartPhase::Runtime => variable(6, &[]),
        };
        self.set_template(&request);
        self.order(SEND);
        wait_until("the phase is known", || {
            self.attached(|device| device.state().is_some_and(|state| state.phase == phase))
        });
        self.finish_requests();
        self.set_template(&variable(3, &[]));
    }

    fn set_template(&self, request: &[u8]) {
        assert_eq!(request.len(), 40);
        self.write_ram(TEMPLATE, request);
    }

    fn write_ram(&self, address: u64, data: &[u8]) {
        let state = self.handle.0.lock();
        let Phase::Running { source, .. } = &state.phase else {
            panic!("there is no VM");
        };
        source.vm.write_ram(address, data).unwrap();
    }

    /// Neither its vCPUs nor its devices.
    #[track_caller]
    fn assert_nothing_ran(&self) {
        thread::sleep(Duration::from_millis(100));
        let counts = [&self.orders.reads, &self.orders.resumes].map(|n| n.load(SeqCst));
        assert_eq!(counts, [0, 0]);
    }

    #[track_caller]
    fn assert_ended_by_operator(self) -> Vec<Request> {
        self.handle.end();
        assert_requested(&self.result);
        self.end()
    }
}

#[test]
fn a_restored_vm_goes_on_with_its_variables() {
    for (phase, vcpus) in [
        (StartPhase::Start, 1),
        (StartPhase::EndOfDxe, 3),
        (StartPhase::ReadyToBoot, 1),
        (StartPhase::Runtime, 3),
    ] {
        let snapshot = saved_in(phase, vcpus);
        assert_eq!(snapshot.state.machine, MachineVersion::UefiVariables1);
        let VariablesState {
            image_info,
            device,
            generation: saved_generation,
            state,
        } = snapshot.state.contents.variables.clone().unwrap();
        let image = snapshot.state.contents.firmware.clone().unwrap().image.0;
        assert_eq!(image_info, info_about(&image));
        assert_eq!((device.phase, device.was_used), (phase, true));
        assert_eq!(device.size, 40);
        assert_eq!(saved_generation, generation(2));
        assert_eq!(state, b"the variables");

        let guest = Options {
            vcpus,
            ..restored(snapshot)
        }
        .start();
        wait_until("the guest runs", || {
            guest.orders.reads.load(SeqCst) > 100 * u64::from(vcpus)
        });
        assert_eq!(guest.orders.resumes.load(SeqCst), 1);
        // Nobody has changed the registers since then.
        let now = guest.device();
        assert_eq!(now, device);
        guest.assert_works();
        // A reset begins at the start again, for both sides, and with the same image.
        guest.finish_requests();
        guest.handle.reset().unwrap();
        wait_until("the next VM", || {
            guest.handle.reset_statistics().count == 1
                && guest.handle.0.lock().announced_vcpus().is_some()
        });
        assert_eq!(guest.device().phase, StartPhase::Start);
        assert!(!guest.device().was_used);
        guest.assert_works();
        let requests = guest.assert_ended_by_operator();
        assert_eq!(resets(&requests), 1);
        // The first one after the restore is of the guest.
        assert!(matches!(requests[0], Request::Guest(_) | Request::Reset));
    }
}

/// The other process gets exactly what was saved, and the VM can be saved again.
#[test]
fn a_restored_vm_can_be_saved_again() {
    let first = saved_in(StartPhase::ReadyToBoot, 1);
    let expected = first.state.contents.variables.clone().unwrap();
    let guest = restored(first).start();
    guest.assert_works();
    guest.finish_requests();
    let second = Snapshot::new(&guest.handle);
    let now = second.state.contents.variables.as_ref().unwrap();
    assert_eq!(now.device.phase, StartPhase::ReadyToBoot);
    assert_eq!(now.image_info, expected.image_info);
    guest.assert_ended_by_operator();
    let guest = restored(second).start();
    guest.assert_works();
    guest.assert_ended_by_operator();
}

/// Between a restore and the first start nothing has changed, so the same VM is saved.
#[test]
fn a_new_vm_that_has_not_run_can_be_saved() {
    let guest = Options {
        is_paused: true,
        ..Options::default()
    }
    .start();
    wait_until("the VM is there", || guest.handle.has_started());
    let snapshot = Snapshot::new(&guest.handle);
    assert!(!guest.handle.has_continued());
    assert!(!guest.orders.is_active.load(SeqCst));
    guest.assert_ended_by_operator();
    let device = &snapshot.state.contents.variables.as_ref().unwrap().device;
    assert!(!device.was_used);
    let guest = restored(snapshot).start();
    guest.assert_works();
    guest.assert_ended_by_operator();
}

#[test]
fn nothing_continues_before_the_answer() {
    for waits in [false, true] {
        let (activate, held) = held(|reply| reply);
        let guest = Options {
            activate,
            is_paused: waits,
            ..restored(saved())
        }
        .start();
        let handle = guest.handle.clone();
        let resume = waits.then(|| {
            wait_until("the VM waits", || handle.state() == VmState::Prepared);
            assert!(held.asked.try_recv().is_err());
            assert!(!handle.has_continued());
            thread::spawn(move || handle.resume(TIMEOUT))
        });
        held.wait_until_asked();
        assert!(guest.handle.has_continued());
        // Nobody else has to wait.
        let start = Instant::now();
        assert_eq!(guest.handle.status().variables, Some(Health::Works));
        assert_eq!(guest.handle.state(), VmState::Running);
        guest.assert_nothing_ran();
        assert!(resume.as_ref().is_none_or(|resume| !resume.is_finished()));
        assert!(start.elapsed() < SOON);
        held.answer();
        if let Some(resume) = resume {
            resume.join().unwrap().unwrap();
        }
        guest.assert_works();
        assert_eq!(guest.orders.resumes.load(SeqCst), 1);
        guest.assert_ended_by_operator();
    }
}

/// What ends the wait for the answer.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Ends {
    Operator,
    Signal,
    Fault,
    Refusal,
    TimeOver,
}

/// It ends at once, and nothing of the VM has run. But the other process can have changed something.
#[test]
fn the_wait_for_the_answer_can_end() {
    for ends in [
        Ends::Operator,
        Ends::Signal,
        Ends::Fault,
        Ends::Refusal,
        Ends::TimeOver,
    ] {
        for waits in [false, true] {
            let (activate, held) = held(move |reply| match ends {
                Ends::Refusal => Reply::Refused(Refusal {
                    outcome: Outcome::Unchanged,
                    note: Note::new("the disk is full"),
                }),
                _ => reply,
            });
            let storing = match ends {
                Ends::TimeOver => Duration::from_millis(300),
                _ => TIMEOUT,
            };
            let guest = Options {
                activate,
                is_paused: waits,
                failure_timeout: Duration::MAX,
                timeouts: Timeouts {
                    storing,
                    ..Timeouts::USUAL
                },
                ..restored(saved())
            }
            .start();
            let handle = guest.handle.clone();
            let resume = waits.then(|| {
                wait_until("the VM waits", || handle.state() == VmState::Prepared);
                thread::spawn(move || handle.resume(TIMEOUT))
            });
            held.wait_until_asked();
            let start = Instant::now();
            match ends {
                Ends::Operator => assert!(guest.handle.end()),
                Ends::Signal => {
                    assert!(guest.handle.cancel_operations());
                    assert!(!guest.handle.end_unless_started());
                }
                Ends::Fault => guest.cut(),
                Ends::Refusal => held.answer(),
                Ends::TimeOver => {}
            }
            let result = guest.result();
            assert!(start.elapsed() < SOON, "{ends:?}");
            if let Some(resume) = resume {
                let interrupted = Err(OperationError::ResumeInterrupted);
                assert_eq!(resume.join().unwrap(), interrupted, "{ends:?}");
            }
            guest.assert_nothing_ran();
            assert!(guest.handle.has_continued());
            assert!(!guest.handle.was_not_restored());
            assert!(guest.handle.has_only_begun_variables());
            if let Ends::Operator | Ends::Signal = ends {
                assert_eq!(result.unwrap(), End::Requested);
            } else {
                assert!(matches!(result, Err(MachineError::VariablesFailed(_))));
                guest.assert_no_other_vm();
            }
            drop(held);
            guest.end();
        }
    }
}

/// The devices of the restored VM go on, and it ends before its vCPUs do. The devices can have changed
/// a disk, so the saved data are used up.
#[test]
fn devices_that_go_on_use_up_the_saved_data() {
    let (at_point, is_there) = channel();
    let (go, wait) = channel::<()>();
    let guest = restored(saved()).start_with(|mut machine, result| {
        thread::spawn(move || {
            hook::set(Point::Restored, move || {
                at_point.send(()).unwrap();
                wait.recv().unwrap();
            });
            result.send(machine.run())
        });
    });
    is_there.recv_timeout(TIMEOUT).unwrap();
    assert!(guest.handle.end());
    go.send(()).unwrap();
    assert_requested(&guest.result);
    let counts = [&guest.orders.reads, &guest.orders.resumes].map(|n| n.load(SeqCst));
    assert_eq!(counts, [0, 1]);
    assert!(guest.handle.has_continued());
    assert!(!guest.handle.has_only_begun_variables());
    guest.end();
}

/// The answer comes when somebody relies on the guest not running.
#[test]
fn an_answer_after_a_cancellation_lets_nothing_continue() {
    let (activate, held) = held(|reply| reply);
    let guest = Options {
        activate,
        ..restored(saved())
    }
    .start();
    held.wait_until_asked();
    assert!(guest.handle.cancel_operations());
    held.answer();
    wait_until("the answer is known", || {
        guest.handle.0.lock().activation == Activation::DoneTooLate
    });
    assert!(guest.handle.cancel_operations());
    guest.assert_nothing_ran();
    assert!(!guest.handle.end_unless_started());
    assert_requested(&guest.result);
    guest.assert_nothing_ran();
    guest.end();
}

/// Whoever asks for a reset wants a new guest. It gets the same variables.
#[test]
fn a_reset_during_the_wait_starts_the_next_vm() {
    let (activate, held) = held(|reply| reply);
    let guest = Options {
        activate,
        ..restored(saved())
    }
    .start();
    held.wait_until_asked();
    let start = Instant::now();
    guest.handle.reset().unwrap();
    wait_until("the restored VM ends", || {
        guest.handle.reset_statistics().count == 1
    });
    assert!(start.elapsed() < SOON);
    guest.assert_nothing_ran();
    held.answer();
    guest.assert_works();
    // The new VM has no devices that continue.
    assert_eq!(guest.orders.resumes.load(SeqCst), 0);
    // But its guest has run with the disks of the saved one.
    assert!(!guest.handle.has_only_begun_variables());
    assert_eq!(resets(&guest.assert_ended_by_operator()), 1);
}

/// The other process was not asked, so whoever has the saved data can use them again.
#[test]
fn a_fault_before_the_vm_continues_changes_nothing() {
    // While it waits for the operator.
    let guest = Options {
        is_paused: true,
        failure_timeout: Duration::MAX,
        ..restored(saved())
    }
    .start();
    let handle = guest.handle.clone();
    wait_until("the VM waits", || handle.state() == VmState::Prepared);
    guest.cut();
    let result = guest.result();
    assert!(handle.was_not_restored());
    assert!(!handle.has_continued());
    let resumed = handle.resume(TIMEOUT);
    assert!(resumed.is_err());
    guest.assert_nothing_ran();
    guest.assert_failed_with(result);

    // At every moment before it is asked.
    for point in [
        Point::Begun,
        Point::Continues,
        Point::Starting,
        Point::Announced,
    ] {
        let (at_point, is_there) = channel();
        let (go, wait) = channel::<()>();
        let guest = restored(saved()).start_with(|mut machine, result| {
            thread::spawn(move || {
                hook::set(point, move || {
                    at_point.send(()).unwrap();
                    wait.recv().unwrap();
                });
                result.send(machine.run())
            });
        });
        is_there.recv_timeout(TIMEOUT).unwrap();
        guest.cut_and_wait();
        go.send(()).unwrap();
        let result = guest.result();
        assert!(
            matches!(result, Err(MachineError::VariablesFailed(_))),
            "{point:?}: {result:?}"
        );
        assert!(guest.handle.was_not_restored(), "{point:?}");
        assert!(!guest.handle.has_continued(), "{point:?}");
        guest.assert_nothing_ran();
        guest.assert_no_other_vm();
        guest.end();
    }
}

/// The generation can become known as late as the ownership record. Without one, nothing continues.
#[test]
fn the_generation_can_come_just_before_the_vm_continues() {
    for comes in [true, false] {
        let guest = Options {
            is_prepared: false,
            ..restored(saved())
        }
        .start_with(|mut machine, result| {
            let handle = machine.handle();
            machine.before_continuing(move || {
                assert!(!handle.has_continued());
                if comes {
                    handle.use_variables(generation(2));
                }
                Ok(())
            });
            thread::spawn(move || result.send(machine.run()));
        });
        if comes {
            guest.assert_works();
            guest.assert_ended_by_operator();
        } else {
            let result = guest.result();
            assert!(
                matches!(
                    result,
                    Err(MachineError::VariablesFailed(VariablesFault::NotPrepared))
                ),
                "{result:?}"
            );
            assert!(guest.handle.was_not_restored());
            guest.assert_nothing_ran();
            guest.assert_failed_with(result);
        }
    }
}

/// The connection of the restored VM is missing, or there is one that nobody needs.
#[test]
fn the_connection_must_fit_the_saved_vm() {
    let snapshot = saved();
    let restore = |state: &SavedState, variables| {
        let boot = BootSource::SavedFirmware { variables };
        let topology = Topology::one_package(1);
        let config = Config::new(topology, 256 << 20, boot, Duration::ZERO);
        let saved = SavedVm {
            state: state.clone(),
            ram: &snapshot.ram,
            generation_id: OnRestore::New,
            waits: false,
            time: GuestTime::Saved,
        };
        Machine::restore(Host::open().unwrap(), config, saved, &|| false).unwrap_err()
    };
    let error = restore(&snapshot.state, None);
    assert!(matches!(error, MachineError::OtherVariables), "{error}");

    let (ours, theirs) = pair();
    let _service = Service::usual(theirs, true);
    let variables = Variables::start(Client::new(ours, Timeouts::USUAL).unwrap()).unwrap();
    let mut state = snapshot.state.clone();
    state.contents.variables = None;
    let error = restore(&state, Some(variables.clone()));
    assert!(matches!(error, MachineError::OtherVariables), "{error}");

    // The image is not the one of the information.
    let mut state = snapshot.state.clone();
    let state_of_variables = state.contents.variables.as_mut().unwrap();
    state_of_variables.image_info = info_about(b"another image");
    let error = restore(&state, Some(variables.clone()));
    let other = crate::firmware::info::Problem::OtherImage;
    assert!(
        matches!(&error, MachineError::FirmwareInfo(e) if *e == other),
        "{error}"
    );
    drop(variables);
}

/// How the other process can answer a save.
#[test]
fn a_save_that_gets_no_variables_fails() {
    let [state, ram] = [(); 2].map(|()| memory_file());
    let files = SaveFiles {
        state: &state,
        ram: &ram,
    };
    // It does not answer, but the save can be canceled. The guest continues after the answer.
    let (release, wait) = channel::<()>();
    let count = Arc::new(AtomicUsize::new(0));
    let arrived = Arc::clone(&count);
    let guest = Options::with_script(Box::new(move |request, _, reply| {
        if let Request::Save = request {
            arrived.fetch_add(1, SeqCst);
            let _ = wait.recv();
        }
        answer(reply)
    }))
    .start();
    guest.assert_works();
    guest.finish_requests();
    let start = Instant::now();
    let canceled = || count.load(SeqCst) == 1;
    let result = guest.handle.save(&files, TIMEOUT, &canceled);
    assert!(matches!(result, Err(SaveError::Canceled)), "{result:?}");
    assert!(start.elapsed() < SOON);
    release.send(()).unwrap();
    guest.assert_works();
    guest.assert_ended_by_operator();

    // The connection ends meanwhile, and the VM with it.
    let guest = Options::with_script(Box::new(|request, _, reply| match request {
        Request::Save => vec![Step::End],
        _ => answer(reply),
    }))
    .start();
    guest.assert_works();
    guest.finish_requests();
    let result = guest.handle.save(&files, TIMEOUT, &|| false);
    assert!(result.is_err(), "{result:?}");
    guest.assert_failed();
}

/// The guest does not run any more, so the data stay correct. But nobody can say so with the exit code.
#[test]
fn a_fault_after_a_save_does_not_change_the_saved_data() {
    let guest = Options::default().start();
    guest.assert_works();
    guest.finish_requests();
    let snapshot = Snapshot::new(&guest.handle);
    let reads = guest.orders.reads.load(SeqCst);
    guest.cut();
    let result = guest.result();
    assert_eq!(guest.orders.reads.load(SeqCst), reads);
    // The messages at the end depend on this.
    assert!(guest.handle.is_unchanged_since(snapshot.moment));
    guest.assert_failed_with(result);

    let guest = restored(snapshot).start();
    guest.assert_works();
    guest.finish_requests();
    // It has continued.
    let snapshot = Snapshot::new(&guest.handle);
    guest.handle.resume(TIMEOUT).unwrap();
    guest.cut();
    let result = guest.result();
    assert!(!guest.handle.is_unchanged_since(snapshot.moment));
    guest.assert_failed_with(result);
}

/// A state that almost fills the message.
#[test]
fn a_long_state_can_be_saved() {
    const LEN: usize = MAX_SAVED - 256;
    let guest = Options::with_script(Box::new(|_, _, reply| match reply {
        Reply::Saved(saved) => vec![Step::Reply(Reply::Saved(
            tivisor_common::variables::Saved {
                state: vec![0xa5; LEN],
                ..saved
            },
        ))],
        reply => answer(reply),
    }))
    .start();
    guest.assert_works();
    guest.finish_requests();
    let snapshot = Snapshot::new(&guest.handle);
    let state = &snapshot.state.contents.variables.as_ref().unwrap().state;
    assert_eq!(*state, vec![0xa5; LEN]);
    guest.assert_ended_by_operator();
    let guest = restored(snapshot).start();
    guest.assert_works();
    guest.assert_ended_by_operator();
}

/// The clocks are set before the other process is asked, and go on. They show the time of the wait
/// afterwards, and no timer is lost, also if the answer comes at the last moment.
#[test]
fn the_time_of_the_wait_passes_for_the_guest() {
    /// The other process may need 15 seconds.
    const WAIT: Duration = Duration::from_millis(14_500);
    let check = |timer: Duration| {
        let guest = Options::default().start();
        guest.assert_works();
        guest.finish_requests();
        let count = u32::try_from(timer.as_nanos() / 128).unwrap();
        guest.write_ram(TIMER_COUNT, &count.to_le_bytes());
        guest.order(START_TIMER);
        wait_until("the timer has started", || {
            guest.orders.timer_started.load(SeqCst) > 0
        });
        guest.order(IDLE);
        // The guest repeats an order until it reads another one. If the save came between its last
        // read and the start of the timer, the restored guest would start the timer again.
        let reads = guest.orders.reads.load(SeqCst);
        wait_until("the guest has read the new order", || {
            guest.orders.reads.load(SeqCst) > reads
        });
        let before = Snapshot::new(&guest.handle);
        guest.assert_ended_by_operator();
        let clocks = before.state.contents.clocks.clone();

        let (activate, held) = held(|reply| reply);
        let start = Instant::now();
        let guest = Options {
            activate,
            ..restored(before)
        }
        .start();
        held.wait_until_asked();
        thread::sleep(WAIT);
        held.answer();
        guest.assert_works();
        guest.finish_requests();
        assert_eq!(guest.orders.timer_ended.load(SeqCst), 0);
        guest.order(AWAIT_TIMER);
        if timer < WAIT {
            wait_until("the timer has ended", || {
                guest.orders.timer_ended.load(SeqCst) > 0
            });
        } else {
            let reads = guest.orders.reads.load(SeqCst);
            wait_until("the guest has looked at the timer", || {
                guest.orders.reads.load(SeqCst) > reads + 2
            });
            assert_eq!(guest.orders.timer_ended.load(SeqCst), 0);
        }
        assert_eq!(guest.orders.timer_started.load(SeqCst), 0);
        let after = Snapshot::new(&guest.handle);
        let most = start.elapsed().as_secs_f64();
        guest.assert_ended_by_operator();
        let now = &after.state.contents.clocks;
        let kvmclock = (now.kvmclock - clocks.kvmclock) as f64 / 1e9;
        let cycles = now.tsc[0].wrapping_sub(clocks.tsc[0]) as f64;
        let tsc = cycles / f64::from(clocks.tsc_khz) / 1e3;
        for passed in [kvmclock, tsc] {
            assert!(
                (WAIT.as_secs_f64()..most + 0.01).contains(&passed),
                "{passed}, {most}"
            );
        }
        let left = after.state.contents.vcpus[0].lapic.timer().remaining;
        let left = f64::from(left) * 128e-9;
        let expected = (timer.as_secs_f64() - kvmclock).max(0.0);
        // The timer began a moment before the first save.
        assert!((left - expected).abs() < 1.0, "{left}, {expected}");
    };
    thread::scope(|scope| {
        for timer in [3, 20] {
            scope.spawn(move || check(Duration::from_secs(timer)));
        }
    });
}
