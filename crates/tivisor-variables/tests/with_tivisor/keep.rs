//! `tivisor reset` after a failure of the process with the variables, with the real `keep`.

use tivisor_common::variables::Phase;

use super::children::{children_of, is_running};
use super::*;

/// What `tivisor status` tells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// The VM has its variables. This is not so between a reset and the next VM.
    Works,
    /// It waits for the operator.
    Failed,
    Other,
    /// There is no process any more.
    Ended,
}

/// The name, the GUID and the attributes of each variable, and its value.
type Variables = Vec<(Vec<u8>, Vec<u8>)>;

impl Vm {
    fn with_keep() -> Self {
        Self {
            has_keep: true,
            ..Self::new()
        }
    }

    /// Everything in the store of the stopped VM, as the firmware of the next start would see it.
    fn variables(&self) -> Variables {
        self.ask_with(Phase::EndOfDxe, |ask| {
            let mut all = Vec::new();
            let (mut guid, mut name) = ([0; 16], vec![0; 2]);
            loop {
                let mut room = name.clone();
                room.resize(1024, 0);
                let reply = ask(requests::next(guid, 1024, &room));
                if long(&reply, 32) == requests::error(14) {
                    return all;
                }
                assert_eq!(long(&reply, 32), 0);
                guid = reply[40..56].try_into().unwrap();
                name = reply[64..][..long(&reply, 56) as usize].to_vec();

                let rest = [&name[..], &[0; 8192]].concat();
                let mut request =
                    requests::request(1, &requests::access(8192, name.len() as u64, 0, &rest));
                request[40..56].copy_from_slice(&guid);
                let reply = ask(request);
                assert_eq!(long(&reply, 32), 0);
                let (len, value) = (long(&reply, 56) as usize, 76 + name.len());
                let key = [&name[..], &guid, &reply[72..76]].concat();
                all.push((key, reply[value..value + len].to_vec()));
            }
        })
    }
}

impl Processes {
    /// The only child of `keep`.
    #[track_caller]
    fn serve(&self) -> u32 {
        let mut children = Vec::new();
        wait_until("there is one process with the variables", || {
            children = children_of(self.service.child.id());
            children.len() == 1
        });
        children[0]
    }

    /// Ends the process with the variables by force. Returns its number.
    fn kill_serve(&self) -> u32 {
        let serve = self.serve();
        // SAFETY: the call has no memory operand, and the process belongs to this test.
        assert_eq!(
            unsafe { libc::kill(serve as libc::pid_t, libc::SIGKILL) },
            0
        );
        serve
    }

    fn state(&mut self) -> State {
        if self.vmm.has_ended() {
            return State::Ended;
        }
        let mut status = tivisor();
        let (_, status, _) = run_to_end(status.args(["status", "--api"]).arg(&self.api));
        let value = |name| status.lines().find_map(|line| line.strip_prefix(name));
        let words = ["State:", "Activity:", "UEFI variables:"].map(value);
        match words
            .map(|word: Option<&str>| word.map(|word| word.split(',').next().unwrap().trim()))
        {
            [Some("running"), None, Some("active")] => State::Works,
            [Some("failed"), None, Some("failed")] => State::Failed,
            _ => State::Other,
        }
    }

    #[track_caller]
    fn wait_for_any(&mut self, states: &[State]) -> State {
        let mut last = State::Other;
        wait_until("the state", || {
            last = self.state();
            assert!(
                last != State::Ended || states.contains(&last),
                "{}",
                self.vmm.errors()
            );
            states.contains(&last)
        });
        last
    }

    /// Does this with the VM, which must succeed.
    #[track_caller]
    fn ask(&self, command: &str) {
        let (code, _, errors) = run_to_end(tivisor().args([command, "--api"]).arg(&self.api));
        assert_eq!(code, Some(0), "{command}: {errors}");
    }

    fn reset(&self) -> (Option<i32>, String) {
        let mut reset = tivisor();
        let (code, _, errors) = run_to_end(reset.args(["reset", "--api"]).arg(&self.api));
        (code, errors)
    }

    /// Kills the process and resets the VM. Everything must work again. The VM is paused before, because
    /// it cannot wait for the operator while the guest restarts.
    #[track_caller]
    fn renew(&mut self) {
        self.ask("pause");
        let old = self.kill_serve();
        self.wait_for_any(&[State::Failed]);
        assert_eq!(self.reset(), (Some(0), String::new()));
        self.ask("resume");
        self.wait_for_any(&[State::Works]);
        assert!(!is_running(old));
        assert_ne!(self.serve(), old);
    }

    /// Waits until the guest has done another step after this much output.
    #[track_caller]
    fn wait_for_step(&mut self, from: usize) {
        wait_until("the next step", || {
            assert!(!self.vmm.has_ended(), "{}", self.vmm.errors());
            !steps(&self.vmm.output()[from..]).is_empty()
        });
    }
}

/// The VM continues with what was confirmed, whatever the moment of the failure is. Sometimes the new
/// process fails at once too, and sometimes the VMM ends. Then another start continues.
///
/// This is about the variables. It depends on chance how often the VMM ends in which way, so the test only
/// prints that. `every_end_of_a_renewal_is_as_in_the_table` of `tivisor` checks each way at each step.
#[test]
#[ignore = "needs the firmware and minutes"]
fn linux_continues_after_a_reset_with_another_process() {
    let number = |name: &str, default| {
        std::env::var(name).map_or(default, |value| value.parse().expect("it is a number"))
    };
    let rounds = number("TIVISOR_VARIABLE_RESETS", 20);
    let seed = number("TIVISOR_VARIABLE_RESETS_SEED", 1);
    println!("TIVISOR_VARIABLE_RESETS_SEED={seed}");
    let mut random = Random(seed);
    let vm = Vm::with_keep();
    let mut order = Order::default();
    let mut counts = [0; 4];
    let mut round = 0;
    while round < rounds {
        let mut processes = vm.start("continues", false);
        processes.wait_for_any(&[State::Works]);
        let mut from = 0;
        let is_over = loop {
            if round == rounds {
                break false;
            }
            round += 1;
            let limit = if round % 2 == 0 { 1500 } else { 12_000 };
            thread::sleep(Duration::from_millis(random.next() % limit));
            processes.kill_serve();
            // The guest restarts all the time. Between two VMs, nothing is there that could wait.
            if processes.wait_for_any(&[State::Failed, State::Ended]) == State::Ended {
                break true;
            }
            let output = processes.vmm.output();
            println!("{round}: {:?}", steps(&output[from..]));
            order.add(&output[from..]);
            from = output.len();
            assert_eq!(processes.reset(), (Some(0), String::new()));

            let kind = random.below(5);
            thread::sleep(Duration::from_millis(random.next() % 60));
            match kind {
                0 => {
                    // It may not be there yet, or the VM may not be there.
                    for serve in children_of(processes.service.child.id()) {
                        // SAFETY: as above. If it has ended, `keep` still has its number.
                        unsafe { libc::kill(serve as libc::pid_t, libc::SIGKILL) };
                    }
                }
                1 => processes.vmm.child.kill().unwrap(),
                2 => {
                    let mut terminate = tivisor();
                    run_to_end(terminate.args(["terminate", "--api"]).arg(&processes.api));
                }
                _ => {}
            }
            // A new failure needs another reset.
            let all = [State::Works, State::Failed, State::Ended];
            match processes.wait_for_any(if kind == 2 { &all[2..] } else { &all }) {
                State::Ended => break true,
                State::Failed => {
                    assert_eq!(kind, 0);
                    processes.reset();
                    processes.wait_for_any(&[State::Works]);
                }
                _ => {}
            }
            counts[0] += 1;
            if kind > 2 {
                processes.wait_for_step(from);
            }
        };
        let keep = processes.service.child.id();
        let children = children_of(keep);
        if is_over {
            let Processes { service, vmm, .. } = processes;
            let (code, output, errors) = vmm.wait();
            println!("{round}: {code:?}: {errors}");
            let count = match code {
                None => 1,
                Some(0) => 2,
                Some(3) => 3,
                _ => panic!("{code:?}"),
            };
            counts[count] += 1;
            order.add(&output[from..]);
            service.wait();
        } else {
            processes.wait_for_step(from);
            let output = processes.terminate();
            order.add(&output[from..]);
            assert_eq!(vm.record().contents().usage, Usage::Stopped);
        }
        // Nothing is left that could still write.
        for child in children {
            assert!(!is_running(child));
        }
        assert!(fs::File::open(&vm.store).unwrap().try_lock().is_ok());
    }
    let [works, killed, asked, errors] = counts;
    println!(
        "{rounds} failures: {works} times the VM worked again, and the VMM ended {killed} times by force, \
         {asked} times with the exit code 0 and {errors} times with 3"
    );
    assert!(rounds < 20 || works > 0);
}

/// The firmware and the guest find the same after a reset and after another start of all processes.
#[test]
#[ignore = "needs the firmware and minutes"]
fn a_reset_gives_the_same_variables_as_another_start() {
    let mut vm = Vm::with_keep();
    for delay in [0, 700, 2500] {
        let mut attempts = 0;
        let mut processes = loop {
            let mut processes = vm.start("continues", false);
            processes.wait_for_step(0);
            thread::sleep(Duration::from_millis(delay));
            processes.kill_serve();
            if processes.wait_for_any(&[State::Failed, State::Ended]) == State::Failed {
                break processes;
            }
            // The guest was restarting, and then there is no VM that could wait.
            let (code, _, errors) = processes.vmm.wait();
            println!("another attempt: {errors}");
            assert_eq!(code, Some(3), "{errors}");
            // Otherwise, it has ended for another reason, or after it has waited.
            let is_gap = errors.contains("the UEFI variables cannot be used any more")
                && !errors.contains("for tivisor reset or tivisor terminate");
            assert!(is_gap, "{errors}");
            processes.service.wait();
            attempts += 1;
            assert!(attempts < 5);
        };
        let before = vm.copy();
        let from = processes.vmm.output().len();
        assert_eq!(processes.reset(), (Some(0), String::new()));
        processes.wait_for_step(from);
        let after_reset = processes.terminate()[from..].to_string();
        let variables = vm.variables();

        vm.set_back(&before);
        vm.has_keep = false;
        let mut processes = vm.start("continues", false);
        processes.wait_for_step(0);
        let after_start = processes.terminate();
        vm.has_keep = true;
        println!("{} variables after {delay} ms", variables.len());
        assert!(variables.len() > 10);
        assert_eq!(steps(&after_reset), steps(&after_start));
        let other = vm.variables();
        for (a, b) in [(&variables, &other), (&other, &variables)] {
            for variable in a.iter() {
                let name = String::from_utf8_lossy(&variable.0);
                assert!(b.contains(variable), "{name} {:x?}", variable.1);
            }
        }
    }
}

/// From the first reset on, a restored VM goes its own way. The saved data need the disks from then, as
/// after any other continuation.
#[test]
#[ignore = "needs the firmware and minutes"]
fn a_restored_vm_gets_another_process() {
    let vm = Vm::with_keep();
    let mut order = Order::default();
    let mut processes = vm.start("continues", false);
    processes.wait_for_step(0);
    processes.renew();
    processes.wait_for_step(0);
    order.add(&vm.save(processes, "saved"));

    let mut processes = vm.restore("saved", "continues", &["--for-restore"]);
    processes.wait_for_any(&[State::Works]);
    processes.wait_for_step(0);
    let output = processes.vmm.output().len();
    processes.renew();
    processes.wait_for_step(output);
    processes.terminate();
    assert_eq!(vm.record().contents().saved_state, None);
    vm.is_restore_refused("saved", "continues", "do not have the last state of the VM");

    let mut processes = vm.restore("saved", "rolled-back", &["--for-restore"]);
    processes.wait_for_any(&[State::Works]);
    processes.wait_for_step(0);
    order.add(&processes.terminate());
}
