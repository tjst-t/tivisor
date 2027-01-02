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
    table
        .request_removal(port, false, LIMIT, listener, false)
        .unwrap();
    steps
}

/// What has begun, with the value of a new device.
fn begin(table: &mut Table, is_held: bool, guest_is_ready: bool) -> Vec<(u8, Option<u32>)> {
    let begun = table.begin(is_held, guest_is_ready).into_iter();
    begun
        .map(|begin| match begin {
            Begin::Show(port, device) => (port, Some(*device)),
            Begin::Ask(port) | Begin::Detach(port, _) => (port, None),
        })
        .collect()
}

/// As the thread `hotplug` does it.
fn ran(table: &mut Table, time: Duration) -> Vec<(u8, Arc<u32>)> {
    table.vm_ran(time);
    plain(table.end_late())
}

fn plain(unused: Unused<u32>) -> Vec<(u8, Arc<u32>)> {
    unused.into_iter().map(|u| (u.port, u.device)).collect()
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
    let remove = |table: &mut Table, port| {
        table
            .request_removal(port, false, LIMIT, listener().0, false)
            .map(drop)
    };
    assert_eq!(add(&mut table, 7), Err(Refusal::NoPort));
    assert_eq!(remove(&mut table, 7), Err(Refusal::NoPort));
    assert_eq!(add(&mut table, PORT), Err(Refusal::HasDevice));
    assert_eq!(remove(&mut table, 6), Err(Refusal::Empty));
    let number = add(&mut table, 6).unwrap();
    let both = |table: &mut Table, port, expected: Refusal| {
        assert_eq!(add(table, port).as_ref(), Err(&expected));
        assert_eq!(remove(table, port), Err(expected));
    };
    // Whoever wants it away takes it back, which nobody can do twice.
    let hidden = Err(Refusal::Adding { is_shown: false });
    assert_eq!(add(&mut table, 6), hidden);
    remove(&mut table, 6).unwrap();
    both(&mut table, 6, Refusal::Removing);
    table.closed(number, Holder::Check, 0);
    let number = add(&mut table, 6).unwrap();
    table.check_ended(6, number, Ok(2));
    assert_eq!(add(&mut table, 6), hidden);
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
            .request_removal(PORT, false, LIMIT, listener, is_held)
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
    table
        .request_removal(PORT, false, LIMIT, listener, false)
        .unwrap();
    begin(&mut table, false, true);
    table.given_back(PORT).unwrap();
    let destroy = std::panic::AssertUnwindSafe(|| table.destroyed(PORT, 1));
    assert!(std::panic::catch_unwind(destroy).is_err());
    for _ in 0..2 {
        assert_eq!(table.next_number(PORT), Err(Refusal::Stuck));
        let removal = table
            .request_removal(PORT, false, LIMIT, self::listener().0, false)
            .map(drop);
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
        assert_eq!(values(&plain(unused)), [(2, 20), (5, 50)]);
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
    let reason = Failure::NotCreated(reason);
    assert_eq!(table.not_shown(6, reason).map(|u| *u.device), Some(2));
    assert_eq!(take(&steps).last(), Some(&failed(Cause::Host, "no thread")));
    // The result of an old check is not the one of this one.
    let (listener, steps) = self::listener();
    table.request_device(6, LIMIT, listener).unwrap();
    assert_eq!(table.check_ended(6, number, Ok(2)), Some(2));
    assert_eq!(take(&steps), [Step::Phase(Phase::Checking)]);
    // Nor does this take away one that the guest has.
    assert!(table.not_shown(PORT, Failure::VmFailed).is_none());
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

fn detach(table: &mut Table, port: u8) -> (u64, Steps) {
    let (listener, steps) = listener();
    let result = table.request_removal(port, true, LIMIT, listener, false);
    (result.unwrap().0, steps)
}

/// The host has taken the files of the first device, and nobody has closed them yet.
fn cut() -> (Table, Steps) {
    let mut table = with_device();
    let (_, steps) = detach(&mut table, PORT);
    assert_eq!(begin(&mut table, false, false), [(PORT, None)]);
    assert_eq!(table.may_detach(PORT, true), MayDetach::Yes);
    assert_eq!(table.detached(PORT).as_deref(), Some(&1));
    let phases = [Phase::WaitingForIo, Phase::Destroying];
    assert_eq!(take(&steps), phases.map(Step::Phase));
    (table, steps)
}

/// The answers of chapter 5 for a device whose files the host has taken.
#[test]
fn the_rest_of_a_device_without_files_keeps_the_port() {
    let (mut table, steps) = cut();
    let add = |table: &mut Table| table.request_device(PORT, LIMIT, listener().0);
    assert_eq!(add(&mut table), Err(Refusal::Removing));
    // No other VM gets it or has it in its boot order.
    assert_eq!(table.devices().count(), 0);
    assert!(!table.can_be_in_boot_order(PORT));
    assert!(!table.is_last_part(PORT, Part::Files));
    table.files_closed(PORT, 7);
    assert_eq!(take(&steps), [Step::Removed(7)]);
    assert_eq!(add(&mut table), Err(Refusal::Detached));
    // It is done already for whoever wants only the files.
    let (_, steps) = detach(&mut table, PORT);
    assert_eq!(
        take(&steps),
        [Step::Phase(Phase::Destroying), Step::Removed(7)]
    );
    // Others can wait for the guest, which is asked each time.
    for _ in 0..2 {
        let steps = remove(&mut table, PORT);
        assert_eq!(begin(&mut table, true, true), []);
        assert_eq!(begin(&mut table, false, true), [(PORT, None)]);
        assert_eq!(begin(&mut table, false, true), []);
        assert!(ran(&mut table, LIMIT).is_empty());
        assert_eq!(
            take(&steps),
            [
                Step::Phase(Phase::WaitingForGuest),
                Step::Phase(Phase::WaitingForResume),
                Step::Phase(Phase::WaitingForGuest),
                Step::Failed(Failure::GuestDidNotRespond)
            ]
        );
    }
    let steps = remove(&mut table, PORT);
    assert_eq!(table.given_back(PORT), None);
    assert!(table.is_last_part(PORT, Part::Device));
    // The clean-up of a device without files knows nothing of them.
    assert!(table.destroyed(PORT, 0));
    assert_eq!(take(&steps).last(), Some(&Step::Removed(7)));
    assert!(add(&mut table).is_ok());
}

/// The guest or a reset can be faster than the host.
#[test]
fn a_port_is_free_when_both_parts_of_a_device_have_gone() {
    for is_reset in [false, true] {
        let (mut table, steps) = cut();
        if is_reset {
            assert_eq!(table.freed_by_reset().count(), 0);
            let next = table.next_vm();
            assert!(next.devices.is_empty() && next.leaving.is_empty());
        } else {
            assert_eq!(table.given_back(PORT), None);
            assert!(!table.is_last_part(PORT, Part::Device));
            assert!(table.destroyed(PORT, 0));
        }
        let add = |table: &mut Table| table.request_device(PORT, LIMIT, listener().0);
        assert_eq!(add(&mut table), Err(Refusal::Removing));
        assert_eq!(take(&steps), []);
        assert!(table.is_last_part(PORT, Part::Files));
        table.files_closed(PORT, 7);
        assert_eq!(take(&steps), [Step::Removed(7)]);
        assert!(add(&mut table).is_ok());
    }
    let (mut table, _) = cut();
    table.files_closed(PORT, 7);
    let steps = remove(&mut table, PORT);
    assert_eq!(Vec::from_iter(table.freed_by_reset()), [PORT]);
    table.next_vm();
    assert_eq!(take(&steps).last(), Some(&Step::Removed(7)));
    assert_eq!(table.next_number(PORT), Ok(3));
}

/// Until the decision, a failure of the VM decides. After it, the file is closed whatever happens, and the
/// job tells that, but not before.
#[test]
fn a_failure_does_not_hide_that_the_files_are_taken() {
    let mut table = with_device();
    let (_, steps) = detach(&mut table, PORT);
    begin(&mut table, false, false);
    table.given_back(PORT).unwrap();
    table.vm_failed();
    assert_eq!(take(&steps).last(), Some(&Step::Failed(Failure::VmFailed)));

    let (mut table, steps) = cut();
    table.vm_failed();
    assert_eq!(take(&steps), []);
    table.files_closed(PORT, 7);
    assert_eq!(take(&steps), [Step::Removed(7)]);
    // Whoever waits for the guest waits for nothing now.
    let steps = remove(&mut table, PORT);
    table.vm_failed();
    assert_eq!(take(&steps).last(), Some(&Step::Failed(Failure::VmFailed)));

    let (mut table, steps) = cut();
    table.vm_ends();
    assert_eq!(take(&steps), [Step::Ending]);
    table.files_closed(PORT, 7);
    assert_eq!(take(&steps), []);
}

/// A device that works again has no trace of it. Only an earlier request to the guest stays.
#[test]
fn a_device_that_keeps_its_files_works_as_before() {
    for was_asked in [false, true] {
        for is_canceled in [false, true] {
            let mut table = with_device();
            if was_asked {
                let steps = remove(&mut table, PORT);
                begin(&mut table, false, true);
                ran(&mut table, LIMIT);
                take(&steps);
            }
            let (number, steps) = detach(&mut table, PORT);
            begin(&mut table, false, true);
            // The time of the guest has nothing to do with it.
            assert!(!table.waits_for_guest());
            assert_eq!(table.may_detach(PORT, false), MayDetach::Yes);
            if is_canceled {
                assert_eq!(table.cancel(number).0, Cancel::Asked);
                assert_eq!(table.cancel(number).0, Cancel::Asked);
                assert_eq!(table.may_detach(PORT, true), MayDetach::Canceled);
                assert_eq!(Vec::from_iter(table.canceled()), [PORT]);
                // Also in a VM that somebody has paused meanwhile.
                assert!(table.look(true, true));
            }
            take(&steps);
            table.not_detached(PORT, Failure::IoNotFinished);
            let expected = match is_canceled {
                true => Step::Canceled,
                false => Step::Failed(Failure::IoNotFinished),
            };
            assert_eq!(take(&steps), [expected]);
            assert_eq!(table.canceled().count(), 0);
            assert_eq!(table.next_vm().devices.len(), usize::from(!was_asked));
        }
    }
}

/// What the control thread has not begun yet ends at once, and what is decided does not.
#[test]
fn a_detach_can_be_canceled_until_the_decision() {
    let mut table = with_device();
    let (number, steps) = detach(&mut table, PORT);
    assert_eq!(table.cancel(number).0, Cancel::Done);
    assert_eq!(take(&steps).last(), Some(&Step::Canceled));
    assert_eq!(begin(&mut table, false, true), []);
    let (number, steps) = detach(&mut table, PORT);
    begin(&mut table, false, true);
    assert_eq!(table.may_detach(PORT, true), MayDetach::Yes);
    assert_eq!(table.cancel(number).0, Cancel::TooLate);
    // The device needs more time, so it is not decided any more.
    table.not_stopped(PORT);
    assert_eq!(table.cancel(number).0, Cancel::Asked);
    table.not_detached(PORT, Failure::IoNotFinished);
    assert_eq!(take(&steps).last(), Some(&Step::Canceled));
    assert_eq!(table.cancel(number).0, Cancel::Unknown);
    let (mut table, _) = cut();
    assert_eq!(table.cancel(2).0, Cancel::Unknown);
    assert_eq!(table.cancel(1).0, Cancel::TooLate);
}

/// The documents have these numbers: 3.1 in `07-hotplug.md`, and the table of all threads in 5.1 of
/// `05-isolation/02-design.md`. Change them together.
#[test]
fn the_documents_have_the_limit_for_new_devices() {
    const DEVICES: usize = 4 + 26;
    const OTHERS: usize = 12 + 255 + 256 + 4 + 52 + 1 + 1 + 1 + 4 + 26;
    assert_eq!(MOST_UNSEEN, 8);
    let clean_ups = 2 * DEVICES + 2 * MOST_UNSEEN;
    assert_eq!(clean_ups, 76);
    assert_eq!(OTHERS + clean_ups, 688);
}

/// A device that was chosen counts until the guest can find it, because it can still go without that.
#[test]
fn a_chosen_device_counts_until_it_is_shown() {
    let mut table = Table::new((0..10).map(|port| (port, None))).unwrap();
    for port in 0..8 {
        add(&mut table, port, port.into());
    }
    assert_eq!(table.next_number(8), Err(Refusal::TooMany));
    assert_eq!(begin(&mut table, false, true).len(), 8);
    assert_eq!(table.next_number(8), Err(Refusal::TooMany));
    table.shown(0).unwrap();
    add(&mut table, 8, 8);
    assert_eq!(table.next_number(9), Err(Refusal::TooMany));
}

/// The ports whose files can be open although no VM has them.
#[test]
fn additions_without_a_vm_are_known_until_they_are_closed() {
    let open = |table: &Table| table.with_open_additions().collect::<Vec<_>>();
    let mut table = with_device();
    assert_eq!(open(&table), []);
    let number = table.request_device(6, LIMIT, listener().0).unwrap();
    assert_eq!(open(&table), [6]);
    table.vm_ends();
    assert_eq!(open(&table), [6]);
    table.closed(number, Holder::Check, 0);
    assert_eq!(open(&table), []);
    // One that waits for the guest is like those that the next VM gets. It changes when it has to go.
    add(&mut table, 6, 2);
    assert_eq!(open(&table), []);
    let number = table.vm_failed().pop().unwrap().number;
    assert_eq!(open(&table), [6]);
    table.closed(number, Holder::CleanUp, 0);
    assert_eq!(open(&table), []);
}

/// Otherwise somebody who adds disks of a storage without answers and takes them back could fill the process
/// with open files.
#[test]
fn new_devices_that_are_open_have_a_limit() {
    let ports = (0..MOST_UNSEEN as u8 + 1).map(|port| (port, None));
    let mut table = Table::new(ports).unwrap();
    let mut numbers = Vec::new();
    for port in 0..MOST_UNSEEN as u8 {
        let number = table.request_device(port, LIMIT, listener().0).unwrap();
        // Half of them are ready, and nobody has closed any.
        let result = port.is_multiple_of(2).then_some(1);
        if let Some(device) = result {
            table.check_ended(port, number, Ok(device));
            table.closed(number, Holder::Check, 0);
        }
        numbers.push((number, result));
    }
    let next = MOST_UNSEEN as u8;
    assert_eq!(table.next_number(next), Err(Refusal::TooMany));
    for (number, result) in &numbers {
        let (answer, device) = table.cancel(*number);
        assert_eq!((answer, device.map(|u| *u.device)), (Cancel::Done, *result));
        // The port is free, but not the place of the file.
        assert_eq!(table.next_number(0), Err(Refusal::TooMany));
    }
    for (number, result) in &numbers {
        let holders = [Holder::Check, Holder::CleanUp];
        let (holder, other) = match result {
            None => (holders[0], holders[1]),
            Some(_) => (holders[1], holders[0]),
        };
        table.closed(*number, other, 0);
        assert!(table.is_closing(*number));
        table.closed(*number, holder, 0);
        assert!(!table.is_closing(*number));
        let number = table.request_device(next, LIMIT, listener().0).unwrap();
        assert_eq!(table.cancel(number).0, Cancel::Done);
        table.closed(number, Holder::Check, 0);
    }
    assert_eq!(table.unseen(), 0);
}

/// As in `a_port_whose_listener_panics_does_not_change_any_more`, where the host closes files.
#[test]
fn a_panic_about_closed_files_also_stops_the_port() {
    let panics = || -> Listener<u32> {
        Box::new(|step| {
            if let Step::Removed(_) = step {
                panic!("a part of the test");
            }
        })
    };
    let is_stuck = |table: &mut Table, act: &dyn Fn(&mut Table)| {
        let act = std::panic::AssertUnwindSafe(|| act(table));
        assert!(std::panic::catch_unwind(act).is_err());
        assert_eq!(table.next_number(PORT), Err(Refusal::Stuck));
        assert!(table.next_vm().devices.is_empty());
        assert_eq!(table.next_number(PORT), Err(Refusal::Stuck));
    };
    let mut table = with_device();
    let result = table.request_removal(PORT, true, LIMIT, panics(), false);
    result.unwrap();
    begin(&mut table, false, true);
    table.may_detach(PORT, true);
    table.detached(PORT).unwrap();
    is_stuck(&mut table, &|table| table.files_closed(PORT, 1));
    // The same for a device that never came.
    let mut table = empty();
    let number = table.request_device(PORT, LIMIT, listener().0).unwrap();
    let result = table.request_removal(PORT, false, LIMIT, panics(), false);
    result.unwrap();
    is_stuck(&mut table, &|table| table.closed(number, Holder::Check, 1));
}

/// A listener can also fail before the clean-up begins. No other VM gets a device that the last one has lost.
#[test]
fn a_panic_about_a_device_that_leaves_stops_the_port() {
    let fails = |at: fn(&Step<u32>) -> bool| -> Listener<u32> {
        Box::new(move |step| assert!(!at(&step), "a part of the test"))
    };
    let destroys = |step: &Step<u32>| *step == Step::Phase(Phase::Destroying);
    let panics = |table: &mut Table, act: &dyn Fn(&mut Table)| {
        let act = std::panic::AssertUnwindSafe(|| act(table));
        assert!(std::panic::catch_unwind(act).is_err());
    };
    let is_stuck = |table: &mut Table| {
        assert_eq!(table.next_number(PORT), Err(Refusal::Stuck));
        assert!(table.next_vm().devices.is_empty());
        assert!(table.devices().next().is_none());
        assert!(!table.can_be_in_boot_order(PORT));
    };
    for is_forced in [false, true] {
        let mut table = with_device();
        let listener = fails(destroys);
        let result = table.request_removal(PORT, is_forced, LIMIT, listener, false);
        result.unwrap();
        begin(&mut table, false, true);
        if is_forced {
            table.may_detach(PORT, true);
            panics(&mut table, &|table| _ = table.detached(PORT));
        } else {
            panics(&mut table, &|table| _ = table.given_back(PORT));
        }
        is_stuck(&mut table);
    }
    // The guest gives a new device back.
    let mut table = empty();
    let is_failure = |step: &Step<u32>| matches!(step, Step::Failed(_));
    let number = table.request_device(PORT, LIMIT, fails(is_failure));
    let result = table.check_ended(PORT, number.unwrap(), Ok(1));
    assert_eq!(result, None);
    assert_eq!(begin(&mut table, false, true), [(PORT, Some(1))]);
    table.shown(PORT).unwrap();
    panics(&mut table, &|table| _ = table.given_back(PORT));
    is_stuck(&mut table);
}

/// The port is free, but the thread of the check still has the file.
#[test]
fn a_panic_about_a_canceled_addition_forgets_no_file() {
    for is_removal in [false, true] {
        let mut table = empty();
        let fails: Listener<u32> = Box::new(|step| assert_ne!(step, Step::Canceled));
        let number = table.request_device(PORT, LIMIT, fails).unwrap();
        let act = std::panic::AssertUnwindSafe(|| match is_removal {
            true => {
                let result = table.request_removal(PORT, true, LIMIT, listener().0, false);
                result.unwrap();
            }
            false => _ = table.cancel(number),
        });
        assert!(std::panic::catch_unwind(act).is_err());
        assert!(table.is_closing(number));
        assert_eq!(table.check_ended(PORT, number, Ok(1)), Some(1));
        table.closed(number, Holder::Check, 1);
        assert!(!table.is_closing(number));
        assert_eq!(table.next_number(PORT), Ok(number + 1));
    }
}

/// The control thread could not even begin to let the device continue.
#[test]
fn a_failure_does_not_hide_that_a_change_was_taken_back() {
    let mut table = with_device();
    let (listener, steps) = listener();
    let result = table.request_removal(PORT, true, LIMIT, listener, false);
    begin(&mut table, false, true);
    assert_eq!(table.cancel(result.unwrap().0).0, Cancel::Asked);
    take(&steps);
    table.vm_failed();
    assert_eq!(take(&steps), [Step::Canceled]);
    assert_eq!(table.next_vm().devices.len(), 1);
}
