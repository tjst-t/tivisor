//! A real VM whose guest sends a long request to its disk, while the operator pauses, resets and
//! ends it, and while it fails (S-L5, D-5, D-9).

#[macro_use]
#[path = "../../../../tests/common/long_request.rs"]
mod long_request;

use std::sync::mpsc::Receiver;

use super::long::{Endless, endless};
use super::*;
use crate::blockers::{Blocker, Code, IO_LIMIT};
use crate::control::ResetReason;
use crate::linux::{self, Kernel};
use crate::machine::{BootSource, Config, End, Machine, MachineError, MachineHandle, VmState};
use crate::topology::Topology;

/// The slot that the guest uses.
const SLOT: u8 = 2;
const PORT: u16 = 0x320;
/// What the guest reads: 254 parts of 16 MiB.
const LEN: u64 = 254 << 24;

// Reads a port until the value is 1, and continues at an address without RAM. KVM cannot fetch
// instructions there, so the VM fails.
long_request!(
    read_and_fail,
    "mov edx, 0x320",
    "6: in al, dx",
    "cmp al, 1",
    "jne 6b",
    "mov eax, 0xd0000000",
    "jmp rax",
);

#[derive(Default)]
struct Port {
    fails: AtomicBool,
    /// Grows as long as the guest runs.
    reads: AtomicUsize,
}

impl crate::bus::Device for Port {
    fn read(&self, _: u64, data: &mut [u8]) -> Option<ConfigChange> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        data.fill(u8::from(self.fails.swap(false, Ordering::SeqCst)));
        None
    }
    fn write(&self, _: u64, _: &[u8]) -> Option<ConfigChange> {
        None
    }
}

struct Guest {
    handle: MachineHandle,
    events: Receiver<Event>,
    result: Receiver<Result<End, MachineError>>,
    host: Arc<Endless>,
    port: Arc<Port>,
    /// Of the newest VM.
    tracker: Arc<Mutex<Option<IoTracker>>>,
    /// What the disk of the last VM has read when all of that VM was gone.
    last_sum: Arc<Mutex<u64>>,
}

impl Guest {
    /// In every VM, the first call to the host waits for [`Self::open`].
    fn start() -> Self {
        const ENTRY: usize = 3 * 512 + 0x200;
        let mut kernel = linux::tests::image();
        kernel[ENTRY..][..read_and_fail().len()].copy_from_slice(read_and_fail());
        let topology = Topology::one_package(1);
        let boot = BootSource::Kernel(Kernel::new(kernel));
        let mut config = Config::new(topology, 64 << 20, boot, Duration::MAX);
        let (sender, events) = mpsc::channel();
        config.on_event = Box::new(move |_, event| {
            let _ = sender.send(event);
        });
        let (host, disk) = endless();
        let port = Arc::new(Port::default());
        let tracker = Arc::new(Mutex::new(None));
        let last_sum = Arc::new(Mutex::new(0));
        let for_devices = (
            Arc::clone(&host),
            Arc::clone(&port),
            Arc::clone(&tracker),
            Arc::clone(&last_sum),
        );
        config.add_devices = Box::new(move |vm, root, editor| {
            let (host, port, tracker, last_sum) = &for_devices;
            *last_sum.lock().unwrap() = host.sum();
            host.open.store(false, Ordering::SeqCst);
            host.calls.lock().unwrap().clear();
            port.fails.store(false, Ordering::SeqCst);
            let thread = DeviceThread::new()?;
            let device = disk.connect(|description, create| {
                VirtioPci::new(pci::Host::of(vm), &thread, description, create)
            })?;
            *tracker.lock().unwrap() = Some(device.io_for_test().clone());
            root.add(SLOT, device)?;
            editor.add_ports(PORT, 1, Arc::clone(port) as _)?;
            Ok(())
        });
        let mut machine = Machine::new(crate::host::Host::open().unwrap(), config).unwrap();
        let handle = machine.handle();
        let (sender, result) = mpsc::channel();
        std::thread::spawn(move || sender.send(machine.run()));
        Self {
            handle,
            events,
            result,
            host,
            port,
            tracker,
            last_sum,
        }
    }

    /// The host works on the first part of the request, and does not finish it.
    fn wait_for_request(&self) {
        wait_until("the request", || self.host.calls() == 1);
        let reads = self.reads();
        wait_until("the guest runs", || self.reads() > reads);
    }

    fn reads(&self) -> usize {
        self.port.reads.load(Ordering::SeqCst)
    }

    /// Whether I/O of the disk prevents a save, and since when.
    fn late_io(&self, limit: Duration) -> Option<Instant> {
        let blockers = self.handle.blockers(limit);
        let late: Vec<Blocker> = blockers
            .into_iter()
            .filter(|b| b.code == Code::IoNotFinished)
            .collect();
        let first = late.first()?;
        assert_eq!((late.len(), first.slot), (1, Some(SLOT.into())));
        Some(first.since.unwrap())
    }

    fn assert_paused(&self) {
        let reads = self.reads();
        std::thread::sleep(WATCH);
        assert_eq!(self.reads(), reads);
        assert_eq!(self.handle.state(), VmState::Paused);
    }

    /// Ends the call when somebody waits for that. All later ones end at once.
    fn open_for_the_end(&self) {
        let tracker = self.tracker.lock().unwrap().clone().unwrap();
        wait_until("the wait for the I/O", || tracker.wants_end());
        self.host.open.store(true, Ordering::SeqCst);
    }

    /// The next event about a reset or a failure.
    fn event(&self) -> Event {
        loop {
            let event = self.events.recv_timeout(TIMEOUT).unwrap();
            if matches!(event, Event::Reset(_) | Event::Failed { .. }) {
                return event;
            }
        }
    }

    /// The next VM begins only after the I/O of this one, which does not do all of the request.
    fn assert_reset(&self) {
        std::thread::sleep(WATCH);
        assert_eq!(self.host.calls(), 1);
        self.open_for_the_end();
        assert_eq!(self.event(), Event::Reset(ResetReason::Operator));
        wait_until("the next VM", || {
            !self.host.open.load(Ordering::SeqCst) && self.handle.state() != VmState::Failed
        });
        self.assert_short();
    }

    fn assert_short(&self) {
        let sum = *self.last_sum.lock().unwrap();
        assert!(sum > 0 && sum <= 8 << 20, "{sum}");
    }
}

impl Drop for Guest {
    fn drop(&mut self) {
        self.handle.end();
        self.host.open.store(true, Ordering::SeqCst);
    }
}

/// A pause does not stop the devices, and does not wait for them.
#[test]
fn a_long_request_continues_during_a_pause() {
    let guest = Guest::start();
    guest.wait_for_request();
    guest.handle.pause(TIMEOUT).unwrap();
    guest.assert_paused();
    assert_eq!(guest.host.calls(), 1);
    guest.host.open.store(true, Ordering::SeqCst);
    wait_until("the end of the request", || guest.host.sum() == LEN);
    guest.assert_paused();
    guest.handle.resume(TIMEOUT).unwrap();
    let reads = guest.reads();
    wait_until("the guest runs", || guest.reads() > reads);
    assert!(guest.handle.end());
    let end = guest.result.recv_timeout(TIMEOUT).unwrap();
    assert_eq!(end.unwrap(), End::Requested);
}

/// The operator learns which I/O does not end, and since when, without a stop. The limit is
/// shorter than for a save.
#[test]
fn io_that_does_not_end_prevents_a_save() {
    let before = Instant::now();
    let guest = Guest::start();
    guest.wait_for_request();
    let after = Instant::now();
    for is_paused in [false, true] {
        if is_paused {
            guest.handle.pause(TIMEOUT).unwrap();
        }
        assert_eq!(guest.late_io(Duration::MAX), None);
        wait_until("the limit", || guest.late_io(WATCH).is_some());
        let since = guest.late_io(WATCH).unwrap();
        assert!((before..=after).contains(&since) && since.elapsed() > WATCH);
    }
    // Nothing was changed, so the I/O can still end.
    assert_eq!(guest.host.calls(), 1);
    guest.host.open.store(true, Ordering::SeqCst);
    wait_until("the end of the request", || {
        guest.late_io(Duration::ZERO).is_none()
    });
    assert_eq!(guest.host.sum(), LEN);

    // The device of the next VM is another one.
    guest.handle.reset().unwrap();
    guest.handle.resume(TIMEOUT).unwrap();
    guest.wait_for_request();
    wait_until("the I/O", || guest.late_io(Duration::ZERO).is_some());
    assert!(guest.late_io(Duration::ZERO).unwrap() > after);
    assert!(guest.late_io(IO_LIMIT).is_none() || after.elapsed() > IO_LIMIT);
}

/// Every way to the next VM, in different orders.
#[test]
fn a_long_request_does_not_delay_a_reset() {
    #[derive(Debug, Clone, Copy)]
    enum Act {
        Reset,
        PauseAndReset,
        /// The reset comes when the VM has failed, and before the I/O has ended.
        FailAndReset,
        /// The I/O has ended before the reset.
        FailAndWait,
        /// The VM fails at about the same time as the reset.
        FailDuringReset,
    }
    use Act::{FailAndReset, FailAndWait, FailDuringReset, PauseAndReset, Reset};
    let guest = Guest::start();
    let handle = &guest.handle;
    let fail = || {
        guest.port.fails.store(true, Ordering::SeqCst);
        assert!(matches!(guest.event(), Event::Failed { .. }));
        assert_eq!(handle.state(), VmState::Failed);
    };
    let acts = [
        Reset,
        PauseAndReset,
        FailAndReset,
        PauseAndReset,
        FailAndWait,
        FailDuringReset,
        FailAndReset,
        FailAndWait,
        Reset,
        FailDuringReset,
        PauseAndReset,
        Reset,
    ];
    for (resets, act) in (1..).zip(acts) {
        println!("{act:?}");
        guest.wait_for_request();
        match act {
            Reset => {
                handle.reset().unwrap();
                guest.assert_reset();
            }
            PauseAndReset => {
                handle.pause(TIMEOUT).unwrap();
                handle.reset().unwrap();
                assert_eq!(handle.state(), VmState::Paused);
                guest.assert_reset();
                // The next guest has not sent its request.
                guest.assert_paused();
                assert_eq!(guest.host.calls(), 0);
                handle.resume(TIMEOUT).unwrap();
            }
            FailAndReset => {
                fail();
                handle.reset().unwrap();
                guest.assert_reset();
            }
            FailAndWait => {
                fail();
                guest.open_for_the_end();
                let tracker = guest.tracker.lock().unwrap().clone().unwrap();
                wait_until("the end of the I/O", || !tracker.has_io());
                assert_eq!(handle.state(), VmState::Failed);
                handle.reset().unwrap();
                assert_eq!(guest.event(), Event::Reset(ResetReason::Operator));
                wait_until("the next VM", || !guest.host.open.load(Ordering::SeqCst));
                guest.assert_short();
            }
            FailDuringReset => {
                guest.port.fails.store(true, Ordering::SeqCst);
                handle.reset().unwrap();
                guest.open_for_the_end();
                let mut event = guest.event();
                if let Event::Failed { .. } = event {
                    event = guest.event();
                }
                assert_eq!(event, Event::Reset(ResetReason::Operator));
                wait_until("the next VM", || !guest.host.open.load(Ordering::SeqCst));
                guest.assert_short();
            }
        }
        assert_eq!(handle.reset_statistics().count, resets);
    }

    // The end does not wait for the I/O at all, also after a failure.
    guest.wait_for_request();
    fail();
    assert!(handle.end());
    let error = guest.result.recv_timeout(TIMEOUT).unwrap().unwrap_err();
    assert!(matches!(error, MachineError::Failed(_)), "{error}");
    assert_eq!(guest.host.calls(), 1);
}
