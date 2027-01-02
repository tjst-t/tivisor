//! Bugs of the VMM between the backend and the queues, on the threads that use a device directly: the
//! control thread, and whoever stops the devices or changes their configuration. Such a bug is a
//! failure of this device, like one on the thread of the device (S-Q5). The caller goes on, because
//! the other devices need it.
//!
//! The usual bug is that no interrupt of the first device can be sent. Then also the one that tells the
//! driver about the failure panics.

use super::faults::failure;
use super::moves::restore;
use super::stops::{Guest, RUNNING, SHORT, two_devices, unfinished};
use super::*;
use crate::devices::Health;
use crate::host_work::HostWork;
use crate::pci::PciFunction;

const FAILED_DEVICE: u8 = RUNNING | NEEDS_RESET;
/// The register of the first queue's vector that masks it.
const QUEUE_MASK: u64 = pci::VECTOR_TABLE + 16 + 12;

fn break_interrupts(machine: &Machine) {
    machine.logs[0].panics_in_send.store(0, Ordering::SeqCst);
    machine.logs[0].panic_in_send.store(true, Ordering::SeqCst);
}

fn repair_interrupts(machine: &Machine) {
    machine.logs[0].panic_in_send.store(false, Ordering::SeqCst);
}

fn has_failed(machine: &Machine) -> bool {
    machine.functions[0].health() == Health::Failed("a bug in the VMM".into())
}

/// The first device has failed, and the VMM has tried to send this many interrupts. Each step that
/// fails also tries to send the one for the failure.
#[track_caller]
fn assert_failed(machine: &Machine, sent: usize) {
    assert_eq!(machine.first().status(), FAILED_DEVICE);
    assert!(has_failed(machine), "{:?}", machine.functions[0].health());
    let panics = machine.logs[0].panics_in_send.load(Ordering::SeqCst);
    assert_eq!(panics, sent);
}

/// Only the first device does not work, and only until the guest resets it. All of this is still
/// possible: the control thread works, no lock is kept, and the devices can stop.
#[track_caller]
fn assert_only_a_reset_is_needed(machine: &Machine, state: &DiskState, devices: &mut Devices) {
    let other = machine.device(SLOT + 1);
    other.enable_pci();
    other.reset();
    other.messages();
    other.read_random(&mut other.start());
    drop(devices.stop(TIMEOUT).unwrap());
    other.reset();
    other.messages();
    other.read_random(&mut other.start());

    assert_ne!(machine.first().status() & NEEDS_RESET, 0);
    repair_interrupts(machine);
    machine.first().reset();
    assert_eq!(machine.functions[0].health(), Health::Works);
    machine.first().messages();
    let mut queue = machine.first().start();
    queue.offer_buffer(0, 64);
    machine.first().notify(0);
    wait_until("the request", || state.in_flight() == 1);
    state.finish_one();
    assert_eq!(queue.wait_for_used(), (0, 4));
    wait_until("the interrupt", || machine.first().messages() == [0x41]);
}

/// The last I/O ends right before the stop looks for it, so whoever stops the devices sends the
/// interrupt. The guest cannot learn of the result, so the device must not look as if it worked.
#[test]
fn a_stop_that_cannot_send_an_interrupt_succeeds_with_a_failed_device() {
    let (machine, state, mut devices) = two_devices();
    let mut guest = Guest::new(machine.first());
    guest.offer(1);
    wait_until("the request", || state.in_flight() == 1);
    let end_io = {
        let (log, state) = (Arc::clone(&machine.logs[0]), Arc::clone(&state));
        move || {
            log.panic_in_send.store(true, Ordering::SeqCst);
            state.finish_one();
        }
    };
    let io = machine.functions[0].io_for_test();
    io.before_next_look_for_test(end_io);
    let stopped = devices.stop(TIMEOUT).unwrap();
    // One for the request, and one for the failure.
    assert_failed(&machine, 2);
    assert_eq!(guest.queue.used_index(), 1);
    assert_eq!(failure(&machine), "a bug in the VMM");

    // The failure is a part of the saved state.
    let saved = Saved::of(&machine);
    let mut moved = restore(&saved);
    moved.restored.resume_for_test();
    assert_eq!(moved.machine.first().status(), FAILED_DEVICE);
    assert_only_a_reset_is_needed(&moved.machine, &moved.state, &mut moved.devices);

    drop(stopped);
    assert_failed(&machine, 2);
    assert_only_a_reset_is_needed(&machine, &state, &mut devices);
}

/// The device fails while it stops, but the kernel can still use the RAM.
#[test]
fn a_bug_does_not_end_a_stop_before_the_io() {
    let (machine, state, mut devices) = two_devices();
    let mut guest = Guest::new(machine.first());
    guest.offer(2);
    wait_until("the requests", || state.in_flight() == 2);
    state.panic_in("stop");
    break_interrupts(&machine);
    let list = unfinished(devices.stop(SHORT));
    assert_eq!(list.len(), 1);
    assert!(list[0].since.is_some());
    // The end of the stop also continued the device. The interrupt for the failure was tried twice.
    assert_failed(&machine, 2);
    std::thread::scope(|scope| {
        let stop = scope.spawn(|| devices.stop(TIMEOUT).map(drop));
        for _ in 0..2 {
            std::thread::sleep(WATCH);
            assert!(!stop.is_finished());
            state.finish_one();
        }
        stop.join().unwrap().unwrap();
    });
    // The queues are gone, so nothing was written to them.
    assert_eq!(guest.queue.used_index(), 0);
    state.panic_in(None);
    assert_only_a_reset_is_needed(&machine, &state, &mut devices);
}

/// What the first device does when it continues.
#[derive(Debug, Clone, Copy)]
enum Next {
    /// The interrupt of a queue waits.
    Pending,
    Config,
    Both,
    /// The host refuses the start.
    Start,
}

/// The devices continue one after the other. Without the containment, the later ones would stay stopped,
/// and nobody could stop them again.
#[test]
fn all_other_devices_continue_after_a_bug() {
    use Next::{Both, Config, Pending, Start};
    for (what, sent) in [(Pending, 2), (Config, 2), (Both, 4), (Start, 2)] {
        println!("{what:?}");
        let (machine, state, mut devices) = two_devices();
        let device = machine.first();
        let other = machine.device(SLOT + 1);
        let mut other_queue = other.start();
        if matches!(what, Pending | Both) {
            let mut guest = Guest::new(device);
            device.write32(QUEUE_MASK, 1);
            guest.offer(1);
            guest.finish(&state);
        } else if matches!(what, Config) {
            device.start();
        }
        let stopped = devices.stop(TIMEOUT).unwrap();
        match what {
            Pending => device.write32(QUEUE_MASK, 0),
            Both => {
                device.write32(QUEUE_MASK, 0);
                machine.functions[0].change_config(|config| config[0] = 7);
            }
            Config => machine.functions[0].change_config(|config| config[0] = 7),
            Start => {
                state.refuse_start.store(true, Ordering::SeqCst);
                device.start();
            }
        }
        assert_eq!(device.messages(), [0; 0]);
        break_interrupts(&machine);
        drop(stopped);
        if matches!(what, Start) {
            assert_eq!(device.status(), FAILED_DEVICE);
            assert!(matches!(machine.functions[0].health(), Health::Failed(_)));
            state.refuse_start.store(false, Ordering::SeqCst);
        } else {
            assert_failed(&machine, sent);
        }
        // It works although the guest does nothing for that.
        other.read_random(&mut other_queue);

        let config = || device.read_bytes::<4>(pci::CONFIG)[0];
        let changed = matches!(what, Config | Both);
        assert_eq!(config(), if changed { 7 } else { 0 });
        // The change from the stop does not come back.
        machine.functions[0].change_config(|config| config[0] = 8);
        drop(devices.stop(TIMEOUT).unwrap());
        assert_eq!(config(), 8);
        assert_only_a_reset_is_needed(&machine, &state, &mut devices);
    }
}

/// A restored device sends its interrupts again when it continues.
#[test]
fn a_bug_in_a_restored_device_does_not_keep_the_others() {
    let (machine, _, mut devices) = two_devices();
    machine.first().start();
    machine.device(SLOT + 1).start();
    let stopped = devices.stop(TIMEOUT).unwrap();
    machine.functions[0].change_config(|config| config[0] = 7);
    let saved = Saved::of(&machine);
    machine.end();
    drop(stopped);

    // Without a bug, the queues come before the configuration.
    let moved = restore(&saved);
    moved.restored.resume_for_test();
    assert_eq!(moved.machine.first().messages(), [0x41, 0x40]);

    let mut moved = restore(&saved);
    break_interrupts(&moved.machine);
    moved.restored.resume_for_test();
    assert_failed(&moved.machine, 4);
    let other = moved.machine.device(SLOT + 1);
    assert_eq!(other.messages(), [0x41]);
    assert_only_a_reset_is_needed(&moved.machine, &moved.state, &mut moved.devices);
}

/// The interrupts after a restore belong to the first start only, also if it fails before them.
#[test]
fn a_bug_in_a_restored_device_leaves_no_interrupt_for_later() {
    let (machine, state, mut devices) = two_devices();
    let device = machine.first();
    let mut guest = Guest::new(device);
    device.write32(QUEUE_MASK, 1);
    guest.offer(1);
    guest.finish(&state);
    let stopped = devices.stop(TIMEOUT).unwrap();
    // The interrupt waits for the end of the stop.
    device.write32(QUEUE_MASK, 0);
    let saved = Saved::of(&machine);
    machine.end();
    drop(stopped);

    let mut moved = restore(&saved);
    break_interrupts(&moved.machine);
    moved.restored.resume_for_test();
    assert_failed(&moved.machine, 2);
    repair_interrupts(&moved.machine);

    let device = moved.machine.first();
    device.reset();
    device.messages();
    device.start();
    drop(moved.devices.stop(TIMEOUT).unwrap());
    assert_eq!(device.messages(), [0; 0]);
}

/// The control thread works for all devices. Its end would end the VM.
#[test]
fn a_bug_on_the_control_thread_stops_only_this_device() {
    for what in ["start", "bus master"] {
        println!("{what}");
        let (machine, state, mut devices) = two_devices();
        let device = machine.first();
        if what == "start" {
            state.refuse_start.store(true, Ordering::SeqCst);
            break_interrupts(&machine);
            device.start();
            assert_eq!(device.status(), FAILED_DEVICE);
            state.refuse_start.store(false, Ordering::SeqCst);
        } else {
            let mut guest = Guest::new(device);
            device.config_write(COMMAND, MEMORY);
            // Its interrupt has to wait.
            machine.functions[0].change_config(|config| config[0] = 7);
            break_interrupts(&machine);
            device.enable_pci();
            assert_failed(&machine, 2);
            guest.offer(1);
            assert_eq!(state.in_flight(), 0);
        }
        assert_only_a_reset_is_needed(&machine, &state, &mut devices);
    }
}

/// Here a thread for a management request calls the device.
#[test]
fn a_bug_during_a_change_of_the_configuration_stops_only_this_device() {
    let (machine, state, mut devices) = two_devices();
    machine.first().start();
    break_interrupts(&machine);
    machine.functions[0].change_config(|config| config[0] = 7);
    assert_failed(&machine, 2);
    assert_only_a_reset_is_needed(&machine, &state, &mut devices);
}

/// Whoever waits for the end of the I/O waits for exactly that after a bug, not shorter and not
/// forever.
#[test]
fn a_bug_does_not_change_when_waits_for_io_end() {
    for what in ["reset", "bus master", "end"] {
        for has_io in [false, true] {
            println!("{what}, {has_io}");
            let (machine, state, mut devices) = two_devices();
            let device = machine.first();
            let mut guest = Guest::new(device);
            if has_io {
                guest.offer(1);
                wait_until("the request", || state.in_flight() == 1);
            }
            let (sender, panicked) = mpsc::channel();
            machine.functions[0].after_giving_up_for_test(move |_| {
                sender.send(()).unwrap();
                panic!("asked to panic");
            });
            break_interrupts(&machine);
            std::thread::scope(|scope| {
                let wait = scope.spawn(|| match what {
                    "reset" => machine.first().set_status(0),
                    "bus master" => machine.first().config_write(COMMAND, MEMORY),
                    _ => {
                        let function = &machine.functions[0];
                        let mut work = HostWork::without_control();
                        let io = work.wait_for_io(SLOT.into());
                        function.vm_ended(&mut work.operations, io);
                        wait_until("the end of the I/O", || work.io[0].is_done());
                    }
                });
                panicked.recv_timeout(TIMEOUT).unwrap();
                if has_io {
                    wait_until("the failure", || has_failed(&machine));
                    std::thread::sleep(WATCH);
                    assert!(!wait.is_finished());
                    state.finish_one();
                }
                wait.join().unwrap();
            });
            assert_eq!(guest.queue.used_index(), 0);
            match what {
                // This has helped already.
                "reset" => {
                    assert_eq!(device.status(), 0);
                    assert_eq!(machine.functions[0].health(), Health::Works);
                    repair_interrupts(&machine);
                    state.begun.store(0, Ordering::SeqCst);
                    let mut guest = Guest::new(device);
                    guest.offer(1);
                    guest.finish(&state);
                }
                "bus master" => {
                    assert!(has_failed(&machine));
                    assert_only_a_reset_is_needed(&machine, &state, &mut devices);
                }
                // The device begins nothing any more.
                _ => assert!(has_failed(&machine)),
            }
            assert_eq!(machine.end().0, ControlEnd::Unused);
        }
    }
}

/// Without I/O, the control thread does the whole reset. Nobody knows how much of it was done.
#[test]
fn a_bug_in_a_reset_on_the_control_thread_stops_only_this_device() {
    let (machine, _, mut devices) = two_devices();
    let device = machine.first();
    device.start();
    machine.functions[0].panic_in_next_reset_for_test();
    break_interrupts(&machine);
    device.set_status(0);
    assert_eq!(device.status(), FAILED_DEVICE);
    assert!(failure(&machine).contains("only a reset of the VM helps"));
    device.set_status(0);
    assert_eq!(device.status(), FAILED_DEVICE);
    let other = machine.device(SLOT + 1);
    other.read_random(&mut other.start());
    drop(devices.stop(TIMEOUT).unwrap());
    assert_eq!(machine.end().0, ControlEnd::Unused);
}
