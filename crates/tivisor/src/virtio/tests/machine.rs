//! The end and the reset of a real VM, while the kernel works on a request of its disk.

use std::sync::mpsc::Receiver;

use super::requests::LoneDisk;
use super::*;
use crate::control::ResetReason;
use crate::linux;
use crate::machine::{Config, End, Machine, MachineError, MachineHandle};
use crate::topology::Topology;
use crate::vm::RamAllocation;

/// The machine waits this long for I/O, so everything that does not wait for it must be
/// much faster.
const IO_TIMEOUT: Duration = Duration::from_secs(30);

/// A machine whose guest does nothing. Each VM has a disk with one request in flight, whose
/// bus master bit stays on.
struct Guest {
    /// The disk of each VM.
    disks: Receiver<Arc<DiskState>>,
    events: Receiver<Event>,
    handle: MachineHandle,
}

impl Guest {
    fn create() -> (Self, Machine) {
        // The entry point is in the kernel, after the setup sectors.
        const SETUP: usize = 3 * 512;
        const JUMP_TO_ITSELF: [u8; 2] = [0xeb, 0xfe];
        let mut kernel = linux::tests::image();
        kernel[SETUP..].as_chunks_mut().0.fill(JUMP_TO_ITSELF);
        let (sender, disks) = mpsc::channel();
        let (for_events, events) = mpsc::channel();
        let config = Config {
            topology: Topology::one_package(1),
            ram: 64 << 20,
            ram_allocation: RamAllocation::OnDemand,
            kernel,
            initramfs: Vec::new(),
            command_line: Vec::new(),
            serial: Box::new(io::sink()),
            clock_offset: 0,
            add_devices: Box::new(move |vm, root, _| {
                let ((description, create), state) = Disk::device();
                let thread = DeviceThread::new()?;
                let device = VirtioPci::new(pci::Host::of(vm), &thread, &description, create)?;
                // The test does what the driver would do.
                let disk = LoneDisk::from((device, state));
                disk.begin_request();
                root.add(SLOT, disk.device)?;
                sender.send(disk.state)?;
                Ok(())
            }),
            on_event: Box::new(move |event| {
                let _ = for_events.send(event);
            }),
        };
        let host = crate::host::Host::open().unwrap();
        let machine = Machine::new(host, config).unwrap();
        let handle = machine.handle();
        let guest = Self {
            disks,
            events,
            handle,
        };
        (guest, machine)
    }

    /// Waits for the next VM, which has begun its I/O already. Returns its disk.
    fn wait_for_start(&self) -> Arc<DiskState> {
        while !matches!(self.event(), Event::Started(_)) {}
        // Until the VM runs, which is soon after the event, a reset has no effect.
        let deadline = Instant::now() + TIMEOUT;
        while self.handle.press_power_button().is_err() {
            assert!(Instant::now() < deadline, "the VM does not run");
            std::thread::sleep(Duration::from_millis(1));
        }
        self.disks.try_recv().unwrap()
    }

    fn event(&self) -> Event {
        self.events.recv_timeout(TIMEOUT).unwrap()
    }

    /// Runs the machine while `act` controls it.
    fn run(&self, machine: &mut Machine, act: impl FnOnce()) -> Result<End, MachineError> {
        std::thread::scope(|scope| {
            let running = scope.spawn(|| machine.run());
            // A failed test must not wait for the guest.
            let guard = OnDrop(|| {
                self.handle.end();
            });
            act();
            std::mem::forget(guard);
            running.join().unwrap()
        })
    }

    /// Ends the machine. Returns how long that took.
    fn end(&self) -> Instant {
        assert!(self.handle.end());
        Instant::now()
    }
}

#[track_caller]
fn assert_no_wait(start: Instant) {
    let time = start.elapsed();
    println!("ended after {time:?}");
    assert!(time < IO_TIMEOUT / 2, "{time:?}");
}

#[test]
fn a_vm_can_be_ended_while_io_is_in_flight() {
    let (guest, mut machine) = Guest::create();
    machine.wait_until_unused(Duration::ZERO).unwrap();
    let mut first = None;
    let mut ended = None;
    let result = guest.run(&mut machine, || {
        first = Some(guest.wait_for_start());
        ended = Some(guest.end());
    });
    assert_no_wait(ended.unwrap());
    assert_eq!(result.unwrap(), End::Requested);

    // The caller can find out whether the disk is still in use, and is the only one to know.
    for _ in 0..2 {
        let error = machine.wait_until_unused(WATCH).unwrap_err();
        assert!(
            matches!(&error, MachineError::IoNotFinished { slots } if *slots == [SLOT]),
            "{error}"
        );
    }
    assert!(guest.events.try_recv().is_err());
    let first = first.unwrap();
    first.finish_one();
    first.finished.lock().unwrap().clear();
    machine.wait_until_unused(Duration::MAX).unwrap();

    // The power can be turned on again.
    let result = guest.run(&mut machine, || {
        guest.wait_for_start();
        guest.end();
    });
    assert_eq!(result.unwrap(), End::Requested);
}

#[test]
fn a_reset_waits_for_io_and_can_be_ended() {
    let (guest, mut machine) = Guest::create();
    let mut ended = None;
    let result = guest.run(&mut machine, || {
        let first = guest.wait_for_start();
        assert!(guest.handle.reset());
        std::thread::sleep(4 * WATCH);
        assert!(guest.disks.try_recv().is_err(), "there is a second VM");
        first.finish_one();
        // Only after the last request of the old VM.
        first.finished.lock().unwrap().clear();
        assert_eq!(guest.event(), Event::Reset(ResetReason::Operator));
        guest.wait_for_start();

        assert!(guest.handle.reset());
        std::thread::sleep(4 * WATCH);
        assert!(guest.disks.try_recv().is_err(), "there is a third VM");
        ended = Some(guest.end());
    });
    assert_no_wait(ended.unwrap());
    assert_eq!(result.unwrap(), End::Requested);
    assert_eq!(guest.handle.reset_statistics().count, 1);
}

/// The first attempt fails after 30 seconds. Nobody has waited for the I/O since.
#[test]
fn a_reset_can_be_tried_again_after_late_io() {
    let (guest, mut machine) = Guest::create();
    let mut first = None;
    let mut reset = None;
    let result = guest.run(&mut machine, || {
        first = Some(guest.wait_for_start());
        reset = Some(Instant::now());
        assert!(guest.handle.reset());
        assert_eq!(guest.event(), Event::IoNotFinished { slot: SLOT });
    });
    assert!(reset.unwrap().elapsed() >= IO_TIMEOUT);
    let error = result.unwrap_err();
    assert!(
        matches!(&error, MachineError::IoNotFinished { slots } if *slots == [SLOT]),
        "{error}"
    );
    let first = first.unwrap();
    first.finish_one();
    first.finished.lock().unwrap().clear();
    let result = guest.run(&mut machine, || {
        guest.wait_for_start();
        guest.end();
    });
    assert_eq!(result.unwrap(), End::Requested);
}
