//! The host takes the tap back, although the guest still has the interface (4.2 in `07-hotplug.md`).

use super::control::set_offloads;
use super::*;
use crate::hotplug::{End, Flushed, NotMade, Wanted};
use crate::virtio::tests::disk::removal::Test;

const FEATURES: u64 = GUEST_CHECKSUM | CONTROL_QUEUE | 1 << 2 | 1 << 16;

/// The interface is only in the machine.
fn test() -> (Test, Arc<FakeTap>, Weak<DeviceFile>) {
    let (nic, tap) = nic();
    let file = nic.file_for_test();
    (Test::new(build(&nic)), tap, file)
}

/// Whether the cable is connected, as the guest sees it.
fn link(device: Device<'_>) -> bool {
    device.read16(pci::CONFIG + 6) & 1 != 0
}

/// Offers a frame, but leaves the work to the device thread.
fn offer_frame(driver: &mut Driver<'_>, head: u16) {
    driver.prepare(head, &frame(60, 7), &[]);
    driver.transmit.offer(head);
    driver.device.notify(TRANSMIT);
}

/// Frames go nowhere, commands fail, and the guest sees that the cable is not connected.
#[track_caller]
fn check_without_tap(driver: &mut Driver<'_>) {
    assert!(!link(driver.device));
    driver.offer(0..4, 2000);
    let network = |tap: &FakeTap| {
        let network = tap.network();
        (
            network.reads,
            network.outgoing.len(),
            network.offloads.len(),
        )
    };
    let before = network(driver.tap);
    for head in 0..100 {
        offer_frame(driver, head);
        assert_eq!(driver.transmit.wait_for_used(), (head.into(), 0));
    }
    assert_ne!(driver.execute(&set_offloads(GUEST_CHECKSUM)), 0);
    assert_eq!(driver.received(), None);
    assert_eq!(network(driver.tap), before);
}

/// The host can give the tap to somebody else, while the guest does whatever it wants with the device.
#[test]
fn a_detached_interface_does_not_use_its_tap() {
    let (test, tap, file) = test();
    let device = test.machine.first();
    let mut driver = Driver::new(&test.machine, &tap, FEATURES);
    offer_frame(&mut driver, 0);
    assert_eq!(driver.transmit.wait_for_used(), (0, 0));
    assert_eq!(driver.outgoing(), [frame(60, 7)]);
    assert!(link(device));
    device.messages();

    let result = test.detach();
    test.check_detached(&result, &Flushed::NotNeeded, 0, 0);
    assert_eq!(file.strong_count(), 0, "the tap is open");
    assert_eq!(Arc::strong_count(&tap), 1);
    // The guest learns of the link by an interrupt.
    wait_until("the interrupt", || device.messages().contains(&0x40));
    check_without_tap(&mut driver);
    driver.reset();
    check_without_tap(&mut Driver::start(device, &tap, FEATURES, 256));
    device.config_write(COMMAND, MEMORY);
    device.enable_pci();
    device.reset();
    check_without_tap(&mut Driver::start(device, &tap, FEATURES, 256));
    assert_eq!(device.status() & NEEDS_RESET, 0);
    assert!(test.machine.events.lock().unwrap().try_recv().is_err());
    test.machine.end();
}

/// Somebody who still has the interface changes its link. The cable of the guest stays out, and nobody hears
/// that the tap is closed before that is true.
#[test]
fn a_detached_interface_does_not_follow_the_link() {
    let (nic, tap) = nic();
    let test = Test::new(build(&nic));
    let device = test.machine.first();
    let mut driver = Driver::new(&test.machine, &tap, FEATURES);
    let result = test.detach();
    wait_until("the decision", || !link(device));
    for is_up in [false, true] {
        nic.set_link(is_up);
        assert!(!link(device));
    }
    test.is_not_over(&result);
    drop(nic);
    test.check_detached(&result, &Flushed::NotNeeded, 0, 0);
    check_without_tap(&mut driver);
}

/// The two threads never work at the same time, and the tap is open until the old one has ended. Until
/// then, nobody hears that it is closed. No vCPU waits for the thread, also not one that resets the
/// device.
#[test]
fn the_tap_is_open_until_its_thread_has_ended() {
    for resets in [false, true] {
        let (test, tap, file) = test();
        let device = test.machine.first();
        let mut driver = Driver::new(&test.machine, &tap, FEATURES);
        let blocked = test.machine.functions[0].block_thread_for_test();
        let result = test.detach();
        wait_until("the decision", || !link(device));
        if resets {
            driver.reset();
            driver = Driver::start(device, &tap, FEATURES, 256);
        }
        offer_frame(&mut driver, 0);
        test.is_not_over(&result);
        assert_ne!(file.strong_count(), 0);
        assert_eq!(driver.transmit.used_index(), 0, "both threads work");
        assert!(!test.machine.functions[0].has_next_thread_for_test());
        drop(blocked);
        // Without another signal of the guest.
        assert_eq!(driver.transmit.wait_for_used(), (0, 0));
        test.check_detached(&result, &Flushed::NotNeeded, 0, 0);
        assert_eq!(file.strong_count(), 0);
        check_without_tap(&mut driver);
        assert_eq!(tap.network().outgoing.len(), 0);
        test.machine.end();
    }
}

/// The old thread does not end. The end of the VM does not wait for it either, but nobody hears that the
/// tap is closed, and the RAM is not free.
#[test]
fn the_vm_can_end_before_the_old_thread() {
    let (test, tap, file) = test();
    let device = test.machine.first();
    Driver::new(&test.machine, &tap, FEATURES);
    let blocked = test.machine.functions[0].block_thread_for_test();
    let result = test.detach();
    wait_until("the decision", || !link(device));
    let machine = test.machine;
    let (_, memory) = machine.end();
    let ram = Arc::downgrade(&memory);
    drop(memory);
    assert!(result.recv_timeout(WATCH).is_err());
    assert_ne!(file.strong_count(), 0);
    assert!(ram.upgrade().is_some());
    drop(blocked);
    let end = result.recv_timeout(TIMEOUT).unwrap();
    assert!(matches!(end, End::Detached(_)), "{end:?}");
    assert_eq!(file.strong_count(), 0);
    wait_until("the RAM", || ram.upgrade().is_none());
}

/// The tap is not taken back while the host still changes it. If that takes too long, or somebody takes the
/// change back, the interface works as before, with its old thread.
#[test]
fn an_interface_that_was_not_detached_works_as_before() {
    for is_canceled in [false, true] {
        let (test, tap, file) = test();
        let mut driver = Driver::new(&test.machine, &tap, FEATURES);
        let function = &test.machine.functions[0];
        let busy = tap.busy.lock().unwrap();
        // The device thread waits for the host.
        driver.command(0, &set_offloads(0));
        driver.device.notify(CONTROL);
        wait_until("the change", || tap.network().offloads.len() == 2);
        let timeout = if is_canceled { TIMEOUT } else { WATCH };
        let result = test.begin(Wanted::Detach(timeout));
        let reason = if is_canceled {
            test.is_not_over(&result);
            assert!(function.has_next_thread_for_test());
            test.cancel();
            NotMade::Canceled
        } else {
            NotMade::TimedOut
        };
        test.check_not_made(&result, reason);
        assert!(!function.has_next_thread_for_test(), "a thread is left");
        drop(busy);
        assert_eq!(driver.result(), (0, 0));
        assert!(link(driver.device));
        offer_frame(&mut driver, 0);
        assert_eq!(driver.transmit.wait_for_used(), (0, 0));
        assert_eq!(driver.outgoing(), [frame(60, 7)]);
        driver.offer([1], 2000);
        driver.arrive([frame(60, 3)]);
        assert_eq!(driver.received_frame(), Some(frame(60, 3)));
        assert_ne!(file.strong_count(), 0);

        let result = test.detach();
        test.check_detached(&result, &Flushed::NotNeeded, 0, 0);
        assert_eq!(file.strong_count(), 0);
        check_without_tap(&mut driver);
        test.machine.end();
    }
}

/// Nothing has changed then, not even for a moment.
#[test]
fn an_interface_is_not_detached_without_a_thread() {
    let (test, tap, file) = test();
    let mut driver = Driver::new(&test.machine, &tap, FEATURES);
    let function = &test.machine.functions[0];
    function.refuse_next_thread_for_test(true);
    let result = test.detach();
    test.check_not_made(&result, NotMade::NoThread(Some(libc::EAGAIN)));
    assert_ne!(file.strong_count(), 0);
    offer_frame(&mut driver, 0);
    assert_eq!(driver.transmit.wait_for_used(), (0, 0));
    assert_eq!(driver.outgoing(), [frame(60, 7)]);
    function.refuse_next_thread_for_test(false);
    let result = test.detach();
    test.check_detached(&result, &Flushed::NotNeeded, 0, 0);
    check_without_tap(&mut driver);
}
