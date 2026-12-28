//! The offloads that the tap gets when a driver starts the device.

use super::*;
use crate::devices::NotStopped;
use crate::host_work::HostWork;
use crate::pci::PciFunction as _;

const ALL: Offloads = Offloads::ALL;
const NONE: Offloads = Offloads {
    checksum: false,
    tcp4: false,
    tcp6: false,
};
/// The features for [`ALL`].
const EVERYTHING: u64 = GUEST_CHECKSUM | GUEST_TSO4 | 1 << 8 | MERGEABLE;

/// Starts the device while the host is busy with the change for it.
fn begin<'a>(machine: &'a Machine, tap: &'a FakeTap, features: u64) -> Driver<'a> {
    let before = tap.network().offloads.len();
    let driver = Driver::start(machine.first(), tap, features, 256);
    wait_until("the change", || tap.network().offloads.len() > before);
    driver
}

fn settings(tap: &FakeTap) -> Vec<Offloads> {
    tap.network().offloads.clone()
}

/// The device, its offers and frames in both directions work.
#[track_caller]
fn assert_works(driver: &mut Driver<'_>) {
    driver.offer([100], 2000);
    // Those from before the start are dropped.
    wait_until("a frame", || {
        let mut network = driver.tap.network();
        if network.incoming.is_empty() {
            network.incoming.push_back(frame(60, 1));
        }
        drop(network);
        driver.settle();
        driver.receive.used_index() != driver.receive.next_used
    });
    assert_eq!(driver.received_frame(), Some(frame(60, 1)));
    driver.send(100, &frame(60, 2), &[]);
    assert_eq!(driver.sent(), [100]);
    assert_eq!(driver.outgoing(), [frame(60, 2)]);
}

/// The frames could be of another kind than the driver allows.
#[test]
fn nothing_begins_before_the_tap_has_its_offloads() {
    let (nic, tap) = nic();
    let (machine, _) = machine(&nic);
    let busy = tap.busy.lock().unwrap();
    // The vCPU that starts the device does not wait for the host either.
    let mut driver = begin(&machine, &tap, EVERYTHING | CONTROL_QUEUE);
    let reads = tap.network().reads;
    driver.offer([0], 2000);
    driver.arrive([frame(60, 1)]);
    driver.send(0, &frame(60, 2), &[]);
    std::thread::sleep(WATCH);
    driver.settle();
    assert_eq!(tap.network().reads, reads);
    assert_eq!((driver.received(), driver.sent()), (None, vec![]));

    // The device thread gets a signal for the end.
    drop(busy);
    assert_eq!(driver.transmit.wait_for_used(), (0, 0));
    assert_eq!(driver.outgoing(), [frame(60, 2)]);
    // The frame was from before the start.
    assert_eq!(driver.received(), None);
    assert_works(&mut driver);
    assert_eq!(settings(&tap), [ALL]);
}

#[test]
fn offloads_that_the_host_refuses_stop_the_device() {
    let (nic, tap) = nic();
    let (machine, _) = machine(&nic);
    tap.network().refuses_offloads = Some(libc::EINVAL);
    let driver = Driver::start(machine.first(), &tap, 0, 256);
    let error = failure(&machine);
    assert!(error.contains("the host returned an error"), "{error}");
    assert_ne!(driver.device.status() & NEEDS_RESET, 0);
    assert_eq!(tap.network().reads, 0);
    driver.reset();
    // The host is asked again, because nobody knows what the tap has.
    tap.network().refuses_offloads = None;
    assert_works(&mut Driver::new(&machine, &tap, 0));
    assert_eq!(settings(&tap), [NONE, NONE]);
}

/// Without a failure, the device would do nothing, and nobody would know why.
#[test]
fn a_panic_during_the_change_stops_the_device() {
    let (nic, tap) = nic();
    let (machine, _) = machine(&nic);
    tap.network().panics = true;
    // The failure of the second one comes only after a minute, so it has no event here.
    for round in 0..2 {
        let driver = Driver::start(machine.first(), &tap, 0, 256);
        wait_until("the failure", || driver.device.status() & NEEDS_RESET != 0);
        if round == 0 {
            let error = failure(&machine);
            assert_eq!(error, Fault::Bug.to_string());
        }
        assert_eq!(tap.network().reads, 0);
        driver.reset();
    }
    // The thread for the changes still exists.
    tap.network().panics = false;
    assert_works(&mut Driver::new(&machine, &tap, EVERYTHING));
    assert_eq!(settings(&tap), [NONE, NONE, ALL]);
}

/// Resets and stops do not make it one either.
#[test]
fn a_panic_for_the_last_driver_is_no_failure_of_the_next_one() {
    let (nic, tap) = nic();
    let (machine, mut devices) = machine(&nic);
    tap.network().panics = true;
    // The change panics only after this is released.
    let busy = tap.busy.lock().unwrap();
    begin(&machine, &tap, EVERYTHING).reset();
    tap.network().panics = false;
    let mut driver = Driver::start(machine.first(), &tap, 0, 256);
    assert!(devices.stop(WATCH).is_err());
    drop(busy);
    drop(devices.stop(TIMEOUT).unwrap());
    wait_until("the new change", || settings(&tap) == [ALL, NONE]);
    assert_works(&mut driver);
    assert_eq!(driver.device.status() & NEEDS_RESET, 0);
}

/// The VM ends before the change panics.
#[test]
fn a_panic_for_an_ended_vm_does_not_affect_the_next_one() {
    let (nic, tap) = nic();
    tap.network().panics = true;
    let busy = tap.busy.lock().unwrap();
    {
        let (machine, _) = machine(&nic);
        let _ = begin(&machine, &tap, EVERYTHING);
    }
    tap.network().panics = false;
    let (machine, _) = machine(&nic);
    let mut driver = Driver::start(machine.first(), &tap, 0, 256);
    drop(busy);
    wait_until("the new change", || settings(&tap) == [ALL, NONE]);
    assert_works(&mut driver);
    assert_eq!(driver.device.status() & NEEDS_RESET, 0);
    assert!(machine.events.lock().unwrap().try_recv().is_err());
}

/// The operator learns that the host does not answer. The guest cannot delay that with resets, and
/// the interface works as soon as the host has finished.
#[test]
fn a_change_that_takes_too_long_is_reported() {
    let (nic, tap) = nic();
    let (machine, _) = machine(&nic);
    let busy = tap.busy.lock().unwrap();
    let start = Instant::now();
    begin(&machine, &tap, EVERYTHING).reset();
    std::thread::sleep(Duration::from_secs(20));
    let restart = Instant::now();
    let mut driver = Driver::start(machine.first(), &tap, EVERYTHING, 256);
    let events = machine.events.lock().unwrap();
    let event = events.recv_timeout(TIMEOUT);
    let time = start.elapsed();
    assert_eq!(event, Ok(Event::IoNotFinished { slot: SLOT.into() }));
    assert!(time >= Duration::from_secs(30), "{time:?}");
    // The time did not begin again with the second start.
    let time = restart.elapsed();
    assert!(time < Duration::from_secs(30), "{time:?}");
    assert_eq!(driver.device.status() & NEEDS_RESET, 0);
    drop(busy);
    assert_works(&mut driver);
    // It was no failure, and there is only one event.
    assert!(events.try_recv().is_err());
}

/// A guest cannot avoid the limit with resets, and the control thread never waits for it.
#[test]
fn a_start_counts_for_the_limit() {
    let limit = OffloadLimit::new();
    let (nics, taps): (Vec<_>, Vec<_>) = (0..2).map(|_| nic_with(limit.clone())).unzip();
    let start = Instant::now();
    let (machine, mut devices) = machine_with([&nics[0], &nics[1]]);
    let features = |index| if index % 2 == 0 { 0 } else { EVERYTHING };
    let mut count = 0;
    // Two devices with one limit. The first 10 changes are free.
    for index in 0..9 {
        for slot in [0, 1] {
            let device = machine.device(SLOT + slot);
            let tap = &taps[usize::from(slot)];
            Driver::of(device, tap, features(index), 256).reset();
            // The same again costs nothing.
            Driver::of(device, tap, features(index), 256).reset();
            count += 1;
        }
    }
    let time = start.elapsed();
    assert!(
        time >= Duration::from_millis(100) * (count - 10),
        "{time:?}"
    );
    let total = || taps.iter().map(|tap| settings(tap).len()).sum::<usize>();
    assert_eq!(total(), count as usize);

    // While a start waits, everything else goes on.
    let device = machine.first();
    for index in 1..200 {
        Driver::start(device, &taps[0], features(index), 256).reset();
        // A stop does not wait for the limit, however often somebody asks.
        drop(devices.stop(TIMEOUT).unwrap());
    }
    let allowed = 10 + start.elapsed().as_millis() / 100 + 1;
    assert!(total() as u128 <= allowed, "{} of {allowed}", total());
    // The last one is not lost.
    let driver = Driver::start(device, &taps[0], EVERYTHING, 256);
    wait_until("the last start", || settings(&taps[0]).last() == Some(&ALL));
    drop(devices.stop(TIMEOUT).unwrap());
    assert_works(&mut { driver });
}

/// Nobody but the device thread does the work here.
#[test]
fn a_start_that_waits_for_the_limit_continues_by_itself() {
    let limit = OffloadLimit::new();
    let (nic, tap) = nic_with(limit.clone());
    let (machine, _) = machine(&nic);
    let mut driver = Driver::start(machine.first(), &tap, 0, 256);
    wait_until("the first start", || tap.network().reads > 0);
    driver.device.reset();
    let start = Instant::now();
    limit.exhaust_for_test(Duration::from_secs(1));
    driver = Driver::start(machine.first(), &tap, EVERYTHING, 256);
    driver.prepare(0, &frame(60, 1), &[]);
    driver.transmit.offer(0);
    driver.device.notify(TRANSMIT);
    assert_eq!(driver.transmit.wait_for_used(), (0, 0));
    let time = start.elapsed();
    assert!(time >= Duration::from_secs(1), "{time:?}");
    assert_eq!(settings(&tap), [NONE, ALL]);
}

/// The host never answers, as far as the guest and the operator can see.
#[test]
fn a_reset_does_not_wait_for_the_change_of_a_start() {
    let (nic, tap) = nic();
    let (machine, _) = machine(&nic);
    let busy = tap.busy.lock().unwrap();
    begin(&machine, &tap, EVERYTHING).reset();
    assert_eq!(machine.first().status(), 0);
    // Neither do the next ones, and none of them makes another change begin.
    Driver::start(machine.first(), &tap, EVERYTHING, 256).reset();
    let mut driver = Driver::start(machine.first(), &tap, 0, 256);
    driver.offer([0], 2000);
    driver.arrive([frame(60, 1)]);
    std::thread::sleep(WATCH);
    assert_eq!(settings(&tap), [ALL]);
    assert_eq!(tap.network().reads, 0);

    // The result of the old change is not the one of the new start.
    drop(busy);
    wait_until("the new change", || settings(&tap) == [ALL, NONE]);
    assert_works(&mut driver);
    assert_eq!(settings(&tap), [ALL, NONE]);
}

/// The device must not take the end of the old change for that of its own.
#[test]
fn a_start_after_a_reset_waits_for_its_own_change() {
    for error in [None, Some(libc::EIO)] {
        let (nic, tap) = nic();
        let (machine, _) = machine(&nic);
        tap.network().unfinished_from = Some(0);
        tap.network().refuses_offloads = error;
        begin(&machine, &tap, EVERYTHING).reset();
        let mut driver = Driver::start(machine.first(), &tap, 0, 256);
        driver.settle();
        tap.network().unfinished_from = Some(1);
        wait_until("the new change", || settings(&tap) == [ALL, NONE]);
        std::thread::sleep(WATCH);
        driver.settle();
        assert_eq!(tap.network().reads, 0);
        assert_eq!(driver.device.status() & NEEDS_RESET, 0);
        tap.network().refuses_offloads = None;
        tap.network().unfinished_from = None;
        assert_works(&mut driver);
    }
}

/// An error for the old driver is none for the next one.
#[test]
fn a_failed_change_from_before_a_reset_is_no_failure() {
    let (nic, tap) = nic();
    let (machine, _) = machine(&nic);
    tap.network().refuses_offloads = Some(libc::EIO);
    let busy = tap.busy.lock().unwrap();
    begin(&machine, &tap, EVERYTHING).reset();
    let mut driver = Driver::start(machine.first(), &tap, EVERYTHING, 256);
    tap.network().refuses_offloads = None;
    drop(busy);
    wait_until("the new change", || settings(&tap) == [ALL, ALL]);
    assert_works(&mut driver);
    assert_eq!(driver.device.status() & NEEDS_RESET, 0);
}

/// Whoever saves the VM may use the tap afterwards, so nothing may change there any more. But a
/// host that does not answer cannot keep the VM from continuing.
#[test]
fn a_stop_waits_for_the_change_up_to_its_limit() {
    let (nic, tap) = nic();
    let (machine, mut devices) = machine(&nic);
    let busy = tap.busy.lock().unwrap();
    let mut driver = begin(&machine, &tap, EVERYTHING);
    let Err(NotStopped::Unfinished(list)) = devices.stop(WATCH) else {
        panic!("the device has stopped");
    };
    assert_eq!(list.len(), 1);
    assert!(
        list[0].slot == SLOT.into() && list[0].since.is_some(),
        "{list:?}"
    );
    // The operator tries again until the host has finished.
    drop(busy);
    let stopped = devices.stop(TIMEOUT).unwrap();
    assert_eq!(settings(&tap), [ALL]);
    // Nothing begins in a stopped device. It can have begun between the two stops.
    let reads = tap.network().reads;
    std::thread::sleep(WATCH);
    assert_eq!(tap.network().reads, reads);
    drop(stopped);
    assert_works(&mut driver);
    assert_eq!(settings(&tap), [ALL]);
}

/// The driver starts the device while it is stopped.
#[test]
fn a_stopped_device_does_not_change_the_tap() {
    let (nic, tap) = nic();
    let (machine, mut devices) = machine(&nic);
    let stopped = devices.stop(TIMEOUT).unwrap();
    let mut driver = Driver::start(machine.first(), &tap, EVERYTHING, 256);
    std::thread::sleep(WATCH);
    driver.settle();
    assert_eq!(settings(&tap), []);
    drop(stopped);
    assert_works(&mut driver);
    assert_eq!(settings(&tap), [ALL]);
}

/// The end does not wait for the change, and the next VM gets its own offloads after it.
#[test]
fn the_change_of_an_ended_vm_does_not_affect_the_next_one() {
    let (nic, tap) = nic();
    let busy = tap.busy.lock().unwrap();
    {
        let (machine, _) = machine(&nic);
        let _ = begin(&machine, &tap, EVERYTHING);
    }
    let (machine, _) = machine(&nic);
    let mut driver = Driver::start(machine.first(), &tap, 0, 256);
    std::thread::sleep(WATCH);
    assert_eq!(settings(&tap), [ALL]);
    assert_eq!(tap.network().reads, 0);
    drop(busy);
    wait_until("the change", || settings(&tap) == [ALL, NONE]);
    assert_works(&mut driver);
    // Once more, because the thread of the old VM has ended now.
    assert_eq!(settings(&tap), [ALL, NONE]);
}

/// Whoever creates the next VM has to wait, and tells the operator for which device.
#[test]
fn the_end_of_the_vm_counts_the_change_as_unfinished() {
    let (nic, tap) = nic();
    let (machine, _) = machine(&nic);
    let busy = tap.busy.lock().unwrap();
    let _driver = begin(&machine, &tap, EVERYTHING);
    let mut work = HostWork::without_control();
    let io = work.wait_for_io(SLOT.into());
    machine.functions[0].vm_ended(&mut work.operations, io);
    // Also without the device.
    machine.end();
    assert!(!work.io[0].is_done());
    drop(busy);
    wait_until("the end of the change", || work.io[0].is_done());
}

/// The network never makes a pause, so the tap is never empty.
#[test]
fn a_device_can_start_during_a_flood() {
    let (nic, tap) = nic();
    let (machine, _) = machine(&nic);
    let _end = OnDrop(|| tap.is_flooded.store(false, Ordering::SeqCst));
    tap.is_flooded.store(true, Ordering::SeqCst);
    let mut driver = Driver::start(machine.first(), &tap, 0, 256);
    driver.receive.descriptor(0, FRAMES, 2000, WRITE);
    driver.receive.offer(0);
    driver.device.notify(RECEIVE);
    wait_until("a frame", || {
        // It comes before those of the flood. The first ones are dropped as old frames.
        let mut network = tap.network();
        if network.incoming.is_empty() {
            network.incoming.push_back(frame(60, 1));
        }
        drop(network);
        driver.receive.used_index() != driver.receive.next_used
    });
    assert_eq!(driver.received_frame(), Some(frame(60, 1)));
}
