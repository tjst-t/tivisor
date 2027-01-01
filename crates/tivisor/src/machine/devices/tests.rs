//! The tables of 3.2, 5 and 6 in `07-hotplug.md`, and random sequences of everything that can happen.

use std::sync::Mutex;

use super::*;

const LIMIT: Duration = Duration::from_secs(60);
const PORT: u8 = 5;

type Steps = Arc<Mutex<Vec<Step<u32>>>>;
type Table = Ports<u32, u32>;

fn table<const N: usize>(ports: [(u8, Option<u32>); N]) -> Table {
    Table::new(ports).unwrap()
}

fn listener() -> (Listener<u32>, Steps) {
    let steps = Steps::default();
    let ours = Arc::clone(&steps);
    (Box::new(move |step| ours.lock().unwrap().push(step)), steps)
}

fn take(steps: &Steps) -> Vec<Step<u32>> {
    mem::take(&mut steps.lock().unwrap())
}

fn add(table: &mut Table, port: u8, device: u32) -> Steps {
    let (listener, steps) = listener();
    let number = table.request_device(port, LIMIT, listener).unwrap();
    assert_eq!(table.check_ended(port, number, Ok(device)), None);
    table.look(false, false);
    assert_eq!(
        take(&steps),
        [Phase::Checking, Phase::WaitingForOs].map(Step::Phase)
    );
    steps
}

fn remove(table: &mut Table, port: u8) -> Steps {
    let (listener, steps) = listener();
    table.request_removal(port, LIMIT, listener, false).unwrap();
    steps
}

/// What has begun, with the value of a new device.
fn begin(table: &mut Table, is_held: bool, guest_is_ready: bool) -> Vec<(u8, Option<u32>)> {
    let begun = table.begin(is_held, guest_is_ready).into_iter();
    begun
        .map(|begin| match begin {
            Begin::Show(port, device) => (port, Some(*device)),
            Begin::Ask(port) => (port, None),
        })
        .collect()
}

/// As the thread `hotplug` does it.
fn ran(table: &mut Table, time: Duration) -> Vec<(u8, Arc<u32>)> {
    table.vm_ran(time);
    table.end_late()
}

fn values(devices: &[(u8, Arc<u32>)]) -> Vec<(u8, u32)> {
    devices.iter().map(|(port, d)| (*port, **d)).collect()
}

fn empty() -> Table {
    table([(PORT, None), (6, None)])
}

fn with_device() -> Table {
    table([(PORT, Some(1)), (6, None)])
}

#[test]
fn a_device_comes_when_the_guest_is_ready_and_leaves_when_it_agrees() {
    let mut table = empty();
    let steps = add(&mut table, PORT, 1);
    assert_eq!(begin(&mut table, false, false), []);
    assert_eq!(take(&steps), []);
    assert_eq!(begin(&mut table, false, true), [(PORT, Some(1))]);
    assert_eq!(take(&steps), [Step::Phase(Phase::WaitingForGuest)]);
    assert_eq!(table.shown(PORT), Some(&1));
    assert_eq!(table.shown(PORT), None);
    table.is_used(PORT);
    assert_eq!(take(&steps), [Step::Added]);

    let steps = remove(&mut table, PORT);
    assert_eq!(begin(&mut table, false, true), [(PORT, None)]);
    assert_eq!(begin(&mut table, false, true), []);
    assert_eq!(take(&steps), [Step::Phase(Phase::WaitingForGuest)]);
    let device = table.given_back(PORT).unwrap();
    // Whoever cleans up has the last reference, so that the file is closed there.
    assert_eq!(Arc::try_unwrap(device), Ok(1));
    assert_eq!(take(&steps), [Step::Phase(Phase::Destroying)]);
    assert_eq!(
        table.request_device(PORT, LIMIT, listener().0),
        Err(Refusal::Removing)
    );
    table.destroyed(PORT, 7);
    assert_eq!(take(&steps), [Step::Removed(7)]);
    add(&mut table, PORT, 2);
}

#[test]
fn only_what_can_change_is_accepted() {
    let mut table = with_device();
    let add = |table: &mut Table, port| table.request_device(port, LIMIT, listener().0);
    let remove = |table: &mut Table, port| table.request_removal(port, LIMIT, listener().0, false);
    assert_eq!(add(&mut table, 7), Err(Refusal::NoPort));
    assert_eq!(remove(&mut table, 7), Err(Refusal::NoPort));
    assert_eq!(add(&mut table, PORT), Err(Refusal::HasDevice));
    assert_eq!(remove(&mut table, 6), Err(Refusal::Empty));
    let number = add(&mut table, 6).unwrap();
    let both = |table: &mut Table, port, expected: Refusal| {
        assert_eq!(add(table, port).as_ref(), Err(&expected));
        assert_eq!(remove(table, port), Err(expected));
    };
    both(&mut table, 6, Refusal::Adding { is_shown: false });
    table.check_ended(6, number, Ok(2));
    both(&mut table, 6, Refusal::Adding { is_shown: false });
    begin(&mut table, false, true);
    both(&mut table, 6, Refusal::Adding { is_shown: true });
    remove(&mut table, PORT).unwrap();
    both(&mut table, PORT, Refusal::Removing);
    begin(&mut table, false, true);
    both(&mut table, PORT, Refusal::Removing);
    table.given_back(PORT).unwrap();
    both(&mut table, PORT, Refusal::Removing);
    // Somebody can wait for the rest of a device that the guest has given back on its own.
    let mut table = with_device();
    table.given_back(PORT).unwrap();
    assert_eq!(add(&mut table, PORT), Err(Refusal::Removing));
    remove(&mut table, PORT).unwrap();
    both(&mut table, PORT, Refusal::Removing);
}

#[test]
fn a_port_cannot_be_there_twice() {
    let twice = Table::new([(PORT, Some(1)), (6, None), (PORT, None)]);
    assert_eq!(twice.err(), Some(PORT));
}

/// A phase never says that somebody has to continue the VM if that is not so, also before the control thread
/// has told the guest.
#[test]
fn a_removal_waits_for_a_resume_only_while_the_vm_is_held() {
    for is_held in [false, true] {
        let mut table = with_device();
        let (listener, steps) = listener();
        table
            .request_removal(PORT, LIMIT, listener, is_held)
            .unwrap();
        let first = phase_of_removal(is_held);
        assert_eq!(take(&steps), [Step::Phase(first)]);
        // Somebody stops or continues the VM before the guest knows.
        assert_eq!(table.look(!is_held, true), is_held);
        assert_eq!(take(&steps), [Step::Phase(phase_of_removal(!is_held))]);
        table.look(false, true);
        assert_eq!(begin(&mut table, false, true), [(PORT, None)]);
        take(&steps);
        // The guest knows now, and can answer as soon as the VM continues.
        assert!(!table.look(true, true));
        assert_eq!(take(&steps), []);
        assert_eq!(begin(&mut table, false, true), []);
    }
}

/// Nobody knows what whoever has asked believes. So the port stays as it is, whatever happens.
#[test]
fn a_port_whose_listener_panics_does_not_change_any_more() {
    let mut table = with_device();
    let listener = Box::new(|step| {
        if let Step::Removed(_) = step {
            panic!("a part of the test");
        }
    });
    table.request_removal(PORT, LIMIT, listener, false).unwrap();
    begin(&mut table, false, true);
    table.given_back(PORT).unwrap();
    let destroy = std::panic::AssertUnwindSafe(|| table.destroyed(PORT, 1));
    assert!(std::panic::catch_unwind(destroy).is_err());
    for _ in 0..2 {
        assert_eq!(table.next_number(PORT), Err(Refusal::Stuck));
        let removal = table.request_removal(PORT, LIMIT, self::listener().0, false);
        assert_eq!(removal, Err(Refusal::Stuck));
        assert!(table.given_back(PORT).is_none());
        assert!(!table.destroyed(PORT, 1));
        assert!(table.next_vm().devices.is_empty());
        table.vm_failed();
    }
}

/// The phases of everything that can wait while the VM is paused, and the order after that.
#[test]
fn a_pause_holds_everything_except_the_checks() {
    let mut table = table([(1, None), (2, None), (3, Some(30)), (4, None)]);
    let (listener, checking) = listener();
    let number = table.request_device(4, LIMIT, listener).unwrap();
    // The second port is ready first.
    let second = add(&mut table, 2, 20);
    let first = add(&mut table, 1, 10);
    let removal = remove(&mut table, 3);
    take(&removal);
    assert_eq!(begin(&mut table, true, true), []);
    for steps in [&second, &first, &removal] {
        assert_eq!(take(steps), [Step::Phase(Phase::WaitingForResume)]);
    }
    // The time does not count, and nothing is lost.
    assert!(!table.waits_for_guest());
    assert!(ran(&mut table, LIMIT * 2).is_empty());
    assert_eq!(table.check_ended(4, number, Ok(40)), None);
    assert_eq!(begin(&mut table, true, true), []);
    assert_eq!(
        take(&checking).last(),
        Some(&Step::Phase(Phase::WaitingForResume))
    );
    assert_eq!(
        begin(&mut table, false, true),
        [(3, None), (2, Some(20)), (1, Some(10)), (4, Some(40))]
    );
    assert!(table.waits_for_guest());
}

#[test]
fn a_guest_has_a_limit_for_each_step_that_a_reset_does_not_change() {
    let second = Duration::from_secs(1);
    let mut table = empty();
    let steps = add(&mut table, PORT, 1);
    begin(&mut table, false, false);
    assert!(ran(&mut table, LIMIT - second).is_empty());
    assert_eq!(values(&ran(&mut table, second)), [(PORT, 1)]);
    assert_eq!(take(&steps), [Step::Failed(Failure::GuestNotStarted)]);
    assert!(table.next_vm().devices.is_empty());

    // Once the guest can see the device, it has the whole time for the other step, but only once.
    let steps = add(&mut table, PORT, 2);
    begin(&mut table, false, false);
    assert!(ran(&mut table, LIMIT - second).is_empty());
    for _ in 0..3 {
        assert_eq!(values(&table.next_vm().devices), [(PORT, 2)]);
        table.vm_begins();
        begin(&mut table, false, false);
        // The reset has not begun another wait.
        assert!(ran(&mut table, LIMIT / 4).is_empty());
    }
    assert_eq!(take(&steps), [Step::Phase(Phase::WaitingForGuest)]);
    ran(&mut table, LIMIT / 4);
    assert_eq!(take(&steps), [Step::Failed(Failure::GuestDidNotRespond)]);
    // The device stays, and the guest can still use it.
    table.is_used(PORT);
    assert_eq!(take(&steps), []);

    let steps = remove(&mut table, PORT);
    begin(&mut table, false, true);
    ran(&mut table, LIMIT - second);
    assert_eq!(
        take(&steps).last(),
        Some(&Step::Phase(Phase::WaitingForGuest))
    );
    ran(&mut table, second);
    assert_eq!(take(&steps), [Step::Failed(Failure::GuestDidNotRespond)]);
    // The guest still has the request, and so the next VM does not get the device.
    let next = table.next_vm();
    assert!(next.devices.is_empty());
    assert_eq!(values(&next.leaving), [(PORT, 1 + 1)]);
}

/// Each pause ends the wait for a guest that is not ready. Its time before and after counts together.
#[test]
fn many_short_waits_are_a_long_one() {
    let mut table = empty();
    let steps = add(&mut table, PORT, 1);
    for _ in 0..100 {
        begin(&mut table, true, false);
        assert!(ran(&mut table, LIMIT).is_empty());
        assert_eq!(take(&steps), [Step::Phase(Phase::WaitingForResume)]);
        begin(&mut table, false, false);
        assert_eq!(take(&steps), [Step::Phase(Phase::WaitingForOs)]);
        assert!(ran(&mut table, LIMIT / 101).is_empty());
    }
    assert_eq!(values(&ran(&mut table, LIMIT / 99)), [(PORT, 1)]);
    assert_eq!(take(&steps), [Step::Failed(Failure::GuestNotStarted)]);
}

/// At each moment until the lock, the next VM gets nothing, and the check goes on.
#[test]
fn a_reset_takes_only_devices_that_are_ready() {
    for (is_held, guest_is_ready) in [(false, false), (false, true), (true, true)] {
        let mut table = empty();
        let (listener, steps) = listener();
        let number = table.request_device(PORT, LIMIT, listener).unwrap();
        begin(&mut table, is_held, guest_is_ready);
        assert!(table.next_vm().devices.is_empty());
        table.vm_begins();
        table.check_ended(PORT, number, Ok(1));
        begin(&mut table, false, false);
        let phases = [Phase::Checking, Phase::WaitingForOs];
        assert_eq!(take(&steps), phases.map(Step::Phase));
        // This one is ready, so the reset after this takes it, also from a paused VM.
        begin(&mut table, is_held, false);
        assert_eq!(values(&table.next_vm().devices), [(PORT, 1)]);
        assert_eq!(
            take(&steps).last(),
            Some(&Step::Phase(Phase::WaitingForGuest))
        );
        table.vm_begins();
        table.is_used(PORT);
        assert_eq!(take(&steps), [Step::Added]);
    }
}

/// A removal that the guest does not know of yet, because the VM is paused.
#[test]
fn a_reset_makes_the_removals() {
    for is_held in [false, true] {
        let mut table = with_device();
        let steps = remove(&mut table, PORT);
        begin(&mut table, is_held, true);
        let next = table.next_vm();
        assert!(next.devices.is_empty());
        assert_eq!(values(&next.leaving), [(PORT, 1)]);
        assert_eq!(take(&steps).last(), Some(&Step::Phase(Phase::Destroying)));
        // Nor does any later VM.
        assert!(table.next_vm().leaving.is_empty());
        table.destroyed(PORT, 3);
        assert_eq!(take(&steps), [Step::Removed(3)]);
    }
}

#[test]
fn a_failed_vm_ends_all_jobs_and_keeps_only_what_a_guest_has_seen() {
    for is_last in [false, true] {
        let mut table = table([
            (1, None),
            (2, None),
            (3, Some(30)),
            (4, Some(40)),
            (5, None),
            (6, Some(60)),
        ]);
        let (listener, checking) = listener();
        let number = table.request_device(1, LIMIT, listener).unwrap();
        let ready = add(&mut table, 2, 20);
        let removal = remove(&mut table, 3);
        let destroyed = remove(&mut table, 4);
        begin(&mut table, false, false);
        table.given_back(4).unwrap();
        // A reset has chosen this one, but the next VM could not be created.
        let chosen = add(&mut table, 5, 50);
        table.choose(5).unwrap();
        for steps in [&checking, &ready, &removal, &destroyed, &chosen] {
            take(steps);
        }
        let (unused, step) = match is_last {
            false => (table.vm_failed(), Step::Failed(Failure::VmFailed)),
            true => (table.vm_ends(), Step::Ending),
        };
        assert_eq!(values(&unused), [(2, 20), (5, 50)]);
        for steps in [&checking, &ready, &removal, &destroyed, &chosen] {
            assert_eq!(take(steps), std::slice::from_ref(&step));
        }
        // The check ends later. Whoever did it closes the file.
        assert_eq!(table.check_ended(1, number, Ok(10)), Some(10));
        // The clean-up goes on, also without the job.
        assert_eq!(
            table.request_device(4, LIMIT, self::listener().0),
            Err(Refusal::Removing)
        );
        table.destroyed(4, 1);
        let next = table.next_vm();
        assert_eq!(values(&next.devices), [(6, 60)]);
        assert_eq!(values(&next.leaving), [(3, 30)]);
    }
}

/// A guest that was not ready yet does not keep others from giving devices back, and the other way round.
#[test]
fn each_change_waits_only_for_its_own_reason() {
    let mut table = with_device();
    let new = add(&mut table, 6, 2);
    let removal = remove(&mut table, PORT);
    assert!(!table.look(true, false));
    assert!(table.look(false, false));
    assert_eq!(begin(&mut table, false, false), [(PORT, None)]);
    assert_eq!(take(&new).last(), Some(&Step::Phase(Phase::WaitingForOs)));
    assert_eq!(
        take(&removal).last(),
        Some(&Step::Phase(Phase::WaitingForGuest))
    );
    assert!(!table.look(false, false));
    assert!(table.look(false, true));
    assert_eq!(begin(&mut table, false, true), [(6, Some(2))]);
}

/// The guest of a restored VM was asked for a device before the save, and nobody waits for that.
#[test]
fn a_restored_guest_can_still_give_a_device_back() {
    let mut table = table([(PORT, Some(1)), (6, Some(2)), (7, None)]);
    table.set_restored(PORT, true, false);
    table.set_restored(6, false, true);
    table.set_restored(7, false, true);
    let boots = [PORT, 6, 7].map(|port| table.can_be_in_boot_order(port));
    assert_eq!(boots, [true, false, false]);
    // A reset does what the guest was asked for.
    assert_eq!(values(&table.next_vm().devices), [(6, 2)]);

    let mut table = with_device();
    table.set_restored(PORT, true, false);
    let steps = remove(&mut table, PORT);
    begin(&mut table, false, true);
    assert!(table.given_back(PORT).is_some());
    assert!(table.destroyed(PORT, 1));
    assert!(!table.destroyed(PORT, 1));
    assert_eq!(take(&steps).last(), Some(&Step::Removed(1)));
}

#[test]
fn errors_of_the_host_end_only_this_change() {
    let mut table = with_device();
    let (listener, steps) = listener();
    let number = table.request_device(6, LIMIT, listener).unwrap();
    table.check_ended(6, number, Err(Cause::Locked.with("locked")));
    let failed = |cause: Cause, text| Step::Failed(Failure::NotCreated(cause.with(text)));
    assert_eq!(
        take(&steps),
        [
            Step::Phase(Phase::Checking),
            failed(Cause::Locked, "locked")
        ]
    );
    // The same one comes again, and the host has no thread.
    let steps = add(&mut table, 6, 2);
    begin(&mut table, false, true);
    let reason = Cause::Host.with("no thread");
    assert_eq!(table.not_shown(6, reason).as_deref(), Some(&2));
    assert_eq!(take(&steps).last(), Some(&failed(Cause::Host, "no thread")));
    // The result of an old check is not the one of this one.
    let (listener, steps) = self::listener();
    table.request_device(6, LIMIT, listener).unwrap();
    assert_eq!(table.check_ended(6, number, Ok(2)), Some(2));
    assert_eq!(take(&steps), [Step::Phase(Phase::Checking)]);
    // Nor does this take away one that the guest has.
    assert!(table.not_shown(PORT, Cause::Host.with("")).is_none());
    assert_eq!(values(&table.next_vm().devices), [(PORT, 1)]);
}

#[test]
fn a_guest_can_give_back_what_it_has_never_used() {
    let mut table = empty();
    let steps = add(&mut table, PORT, 1);
    begin(&mut table, false, true);
    table.shown(PORT);
    take(&steps);
    assert!(table.given_back(PORT).is_some());
    assert_eq!(take(&steps), [Step::Failed(Failure::RemovedByGuest)]);
    assert!(table.given_back(PORT).is_none());
    table.destroyed(PORT, 1);
    assert!(table.given_back(PORT).is_none());
}

#[test]
fn a_disk_that_was_away_is_no_boot_disk_any_more() {
    let mut table = with_device();
    assert!(table.can_be_in_boot_order(PORT));
    assert!(!table.can_be_in_boot_order(6));
    table.next_vm();
    assert!(table.can_be_in_boot_order(PORT));
    table.given_back(PORT).unwrap();
    table.destroyed(PORT, 0);
    add(&mut table, PORT, 1);
    table.next_vm();
    table.vm_begins();
    assert!(!table.can_be_in_boot_order(PORT));
}

/// Nothing gets lost and nothing comes twice: no device, and no end of a job.
#[test]
fn no_sequence_loses_a_device_or_a_job() {
    let mut seed = 0x2545_f491_4f6c_dd1d_u64;
    let mut random = move |below: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % below
    };
    let is_end = |step: &Step<u32>| !matches!(step, Step::Phase(_));
    for _ in 0..2000 {
        let mut table = table([(0, Some(1000)), (1, Some(1001)), (2, None), (3, None)]);
        let mut next_value = 0;
        let mut checks = Vec::new();
        let mut jobs: Vec<Steps> = Vec::new();
        // Those outside the table that somebody has to close.
        let mut closed: Vec<u32> = Vec::new();
        let mut accepted = vec![1000, 1001];
        let mut leaving = BTreeSet::new();
        for _ in 0..60 {
            let port = random(4) as u8;
            let mut close = |device: Arc<u32>| {
                closed.push(Arc::try_unwrap(device).expect("the last reference"));
            };
            match random(12) {
                0 | 1 => {
                    let (listener, steps) = listener();
                    if let Ok(number) = table.request_device(port, LIMIT, listener) {
                        jobs.push(steps);
                        checks.push((port, number));
                    }
                }
                2 | 3 if !checks.is_empty() => {
                    let (port, number) = checks.swap_remove(random(checks.len() as u64) as usize);
                    if random(4) == 0 {
                        table.check_ended(port, number, Err(Cause::Host.with("")));
                    } else {
                        next_value += 1;
                        accepted.push(next_value);
                        closed.extend(table.check_ended(port, number, Ok(next_value)));
                    }
                }
                4 | 5 => {
                    let (listener, steps) = listener();
                    if table
                        .request_removal(port, LIMIT, listener, random(2) == 0)
                        .is_ok()
                    {
                        jobs.push(steps);
                    }
                }
                6 => {
                    for begun in table.begin(random(3) == 0, random(3) != 0) {
                        let Begin::Show(port, device) = begun else {
                            continue;
                        };
                        drop(device);
                        if random(4) == 0 {
                            close(table.not_shown(port, Cause::Host.with("")).unwrap());
                        } else {
                            table.shown(port);
                        }
                    }
                }
                7 => table.is_used(port),
                8 => {
                    if let Some(device) = table.given_back(port) {
                        close(device);
                        assert!(leaving.insert(port));
                    }
                }
                9 => {
                    if leaving.remove(&port) {
                        table.destroyed(port, 0);
                    }
                }
                10 => {
                    let next = table.next_vm();
                    drop(next.devices);
                    for (port, device) in next.leaving {
                        close(device);
                        assert!(leaving.insert(port));
                    }
                    if random(3) != 0 {
                        table.vm_begins();
                    } else {
                        let unused = table.vm_failed();
                        unused.into_iter().for_each(|(_, device)| close(device));
                        // Every job has its end.
                        let has_ended = |steps: &Steps| steps.lock().unwrap().iter().any(is_end);
                        assert!(jobs.iter().all(has_ended));
                    }
                }
                _ => {
                    let unused = ran(&mut table, LIMIT / 2);
                    unused.into_iter().for_each(|(_, device)| close(device));
                }
            }
            let mut all: Vec<u32> = table.devices().map(|(_, device)| *device).collect();
            all.extend(&closed);
            all.sort_unstable();
            accepted.sort_unstable();
            assert_eq!(all, accepted);
        }
        for (_, device) in table.vm_ends() {
            closed.push(Arc::try_unwrap(device).expect("the last reference"));
        }
        for steps in &jobs {
            let steps = steps.lock().unwrap();
            assert_eq!(steps.iter().filter(|s| is_end(s)).count(), 1, "{steps:?}");
            assert!(is_end(steps.last().unwrap()), "{steps:?}");
        }
    }
}
