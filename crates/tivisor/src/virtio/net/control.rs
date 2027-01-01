//! Commands of the driver (S-N4).

use std::fmt;
use std::io;
use std::mem::ManuallyDrop;
use std::os::fd::AsRawFd;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use super::header::Offloads;
use super::{Nic, feature, guest_offloads, lock};
use crate::host_work::UnfinishedChange;
use crate::on_panic;
use crate::pci::FailureReporter;
use crate::seccomp::{self, Allowed, Argument};
use crate::virtio::in_flight::{HostWork, IoInFlight, KeepVm};
use crate::virtio::{Batch, Fault, IoTracker, Queue, Signal, Turn};
use crate::virtqueue::{Request, Taken, Written};

/// Class and number of the commands. After them comes what the command needs.
const ANNOUNCED: [u8; 2] = [3, 0];
const SET_OFFLOADS: [u8; 2] = [5, 0];

/// What the driver gets for a command.
const OK: u8 = 0;
pub(in crate::virtio) const ERROR: u8 = 1;

/// How often guests can change the offloads of a tap, with a command or because a driver starts
/// the device with others (D-28). The host may have to lock all of its networks for that, so more
/// interfaces must not allow more changes.
///
/// All interfaces of a VM get clones of one limit. It exists longer than the VM, so that a
/// reset does not allow more either. What exceeds the limit is done later.
#[derive(Debug, Clone, Default)]
pub struct OffloadLimit(Arc<Mutex<Option<Instant>>>);

impl OffloadLimit {
    /// The numbers are provisional: 10 changes at once, and then 10 per second.
    const COST: Duration = Duration::from_millis(100);
    const BURST: u32 = 10;

    /// A limit without any changes until now.
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether this is a clone of the other one.
    pub(crate) fn is_same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    /// Forgets all changes until now.
    #[cfg(test)]
    pub(crate) fn clear_for_test(&self) {
        *lock(&self.0) = None;
    }

    /// Allows the next change only after this time.
    #[cfg(test)]
    pub(crate) fn exhaust_for_test(&self, time: Duration) {
        let others = Self::COST * (Self::BURST - 1);
        *lock(&self.0) = Some(Instant::now() + time + others);
    }

    /// Counts a change. If it would exceed the limit, returns when to ask again.
    fn take(&self, now: Instant) -> Result<(), Instant> {
        // When all changes until now are paid for.
        let mut paid = lock(&self.0);
        let next = paid.map_or(now, |paid| paid.max(now)) + Self::COST;
        let burst = Self::COST * Self::BURST;
        if next > now + burst {
            // Never before `now`, because of the comparison.
            return Err(next - burst);
        }
        *paid = Some(next);
        Ok(())
    }
}

/// A command that the device can execute.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Command {
    /// The guest has told the network its addresses.
    Announced,
    SetOffloads(Offloads),
}

/// Reads a command. `None` if it is unknown, or wrong for the features of the driver.
fn parse(request: &Request, features: u64) -> Option<Command> {
    let mut kind = [0; 2];
    request.read(0, &mut kind)?;
    let len = request.readable_len();
    match kind {
        ANNOUNCED if features & feature::GUEST_ANNOUNCE != 0 && len == 2 => {
            Some(Command::Announced)
        }
        SET_OFFLOADS if features & feature::CONTROL_OFFLOADS != 0 && len == 10 => {
            let mut offloads = [0; 8];
            request.read(2, &mut offloads)?;
            let offloads = u64::from_le_bytes(offloads);
            let possible = feature::GUEST_CHECKSUM | feature::GUEST_TSO4 | feature::GUEST_TSO6;
            if offloads & !(features & possible) != 0 {
                return None;
            }
            let offloads = guest_offloads(offloads);
            offloads
                .is_possible()
                .then_some(Command::SetOffloads(offloads))
        }
        _ => None,
    }
}

/// What the thread works on, or has finished without the device knowing it.
#[derive(Debug, Clone, Copy)]
enum Change {
    /// A command. The guest gets its result.
    Command(Offloads),
    /// The start of the device.
    Start,
    /// The start of the device before the last reset. A reset does not wait for it (D-37), so the
    /// next start has to.
    OldStart,
}

/// The state of the control queue, and the offloads of the tap.
pub(super) struct Control {
    worker: Worker,
    tracker: IoTracker,
    /// Learns about changes that take too long. `None` until there is a control thread.
    failures: Option<FailureReporter>,
    /// Identifies this device among all that the interface has had.
    device: u64,
    /// What the frames for the guest may leave to it, as far as the guest knows.
    offloads: Offloads,
    /// The tap has had `offloads` since the start. Before that, the device does nothing else.
    is_ready: bool,
    change: Option<Change>,
    /// A change has failed, so the tap can have other offloads than the guest thinks.
    has_failed: bool,
    /// A command that waits for the limit.
    held: Option<(Request, Offloads)>,
}

impl Control {
    pub(super) fn new(nic: &Nic, signal: Signal, tracker: IoTracker) -> io::Result<Self> {
        Ok(Self {
            worker: Worker::new(nic, signal, tracker.keep_vm())?,
            tracker,
            failures: None,
            // Never 0, which nobody has.
            device: nic.0.devices.fetch_add(1, Ordering::Relaxed) + 1,
            offloads: Offloads::default(),
            is_ready: false,
            change: None,
            has_failed: false,
            held: None,
        })
    }

    /// Keeps the first one ([`Backend::connect`](crate::virtio::Backend::connect)).
    pub(super) fn connect(&mut self, failures: &FailureReporter) {
        self.failures.get_or_insert_with(|| failures.clone());
    }

    /// The driver starts the device with these offloads. [`Self::offloads`] sets them.
    pub(super) fn start(&mut self, offloads: Offloads) {
        self.reset();
        self.offloads = offloads;
    }

    /// Continues with the offloads of a saved VM, after [`Self::start`] if the device was running.
    /// They are set like those of a start.
    pub(super) fn restore(&mut self, offloads: Offloads) {
        self.offloads = offloads;
    }

    /// What the frames for the guest may leave to it, as far as the guest knows. The device is
    /// stopped, so no command is in progress. But the last one can have ended after the last turn.
    pub(super) fn known_offloads(&self) -> Offloads {
        match self.change {
            Some(Change::Command(new)) if self.worker.has_succeeded() => new,
            _ => self.offloads,
        }
    }

    /// Forgets everything. No command is in progress now, but the change for a start can be.
    pub(super) fn reset(&mut self) {
        self.offloads = Offloads::default();
        self.is_ready = false;
        self.has_failed = false;
        self.held = None;
        self.change = match self.change {
            Some(Change::Start | Change::OldStart) => Some(Change::OldStart),
            Some(Change::Command(_)) | None => {
                self.worker.take_result();
                None
            }
        };
    }

    /// Puts the command that waits back into the queue. One in progress ends by itself.
    pub(super) fn stop(&mut self, queue: &mut Queue) -> Result<(), Fault> {
        if let Some((request, _)) = self.held.take() {
            queue.put_back(request)?;
        }
        Ok(())
    }

    /// What the frames for the guest may leave to it now. During a command, that is only what is
    /// allowed before and after it.
    ///
    /// After a start, this lets the thread set the tap, within the limit. Until that has
    /// succeeded, the result is `None`. A signal comes when this has to be called again. If the
    /// change has failed or panicked, the device does.
    pub(super) fn offloads(&mut self, nic: &Nic) -> Result<Option<Offloads>, Fault> {
        if let Some(change) = self.change
            && let Some(result) = self.worker.take_result()
        {
            self.change = None;
            match change {
                Change::Command(new) => {
                    self.has_failed = result.is_err();
                    if result.is_ok() {
                        self.offloads = new;
                    }
                }
                Change::Start => {
                    result?;
                    self.is_ready = true;
                }
                // What the tap has now is known to `nic`.
                Change::OldStart => {}
            }
        }
        if !self.is_ready {
            if self.change.is_some() {
                return Ok(None);
            }
            if !nic.0.has_offloads(self.device, self.offloads) {
                if let Err(later) = nic.0.limit.take(Instant::now()) {
                    self.worker.wake_at(later);
                    return Ok(None);
                }
                self.change = Some(Change::Start);
                self.worker.start(Job {
                    reason: Reason::Start {
                        _reported: self.begin_change(),
                        _work: self.tracker.begin_host_work(),
                    },
                    device: self.device,
                    offloads: self.offloads,
                });
                return Ok(None);
            }
            self.is_ready = true;
        }
        Ok(Some(match self.change {
            Some(Change::Command(new)) => self.offloads.common(new),
            _ => self.offloads,
        }))
    }

    /// From now on, the operator learns if the change takes too long.
    fn begin_change(&self) -> Option<UnfinishedChange> {
        self.failures.as_ref().map(FailureReporter::begin_change)
    }

    /// Executes commands, until there are no more or one of them takes time.
    pub(super) fn process(
        &mut self,
        queue: &mut Queue,
        batch: &mut Batch,
        nic: &Nic,
        features: u64,
    ) -> Result<Turn, Fault> {
        // The commands are executed in their order, so the others wait for this one.
        if self.change.is_some() {
            return Ok(Turn::Finished);
        }
        loop {
            queue.pause_notifications();
            loop {
                let (request, offloads) = match self.held.take() {
                    Some(held) => held,
                    None => {
                        let (request, command) = match queue.take(batch)? {
                            Taken::Request(request) => {
                                let command = parse(&request, features);
                                (request, command)
                            }
                            Taken::TooLong(request) => (request, None),
                            Taken::Empty => break,
                            Taken::BatchLimit => return Ok(Turn::Again),
                            Taken::DataLimit | Taken::Stopped => return Ok(Turn::Finished),
                        };
                        if request.writable_len() == 0 {
                            return Err(Fault::Driver("a command has no place for the result"));
                        }
                        let is_set = |new| new == self.offloads && !self.has_failed;
                        let result = match command {
                            Some(Command::SetOffloads(new)) if !is_set(new) => Err(new),
                            Some(_) => Ok(OK),
                            None => Ok(ERROR),
                        };
                        match result {
                            Err(offloads) => (request, offloads),
                            Ok(result) => {
                                request.write(0, &[result]).ok_or(Fault::Bug)?;
                                let written = Written::Ranges(std::slice::from_ref(&(0..1)));
                                queue.complete([request.finish(written, 1)])?;
                                continue;
                            }
                        }
                    }
                };
                if let Err(later) = nic.0.limit.take(Instant::now()) {
                    self.held = Some((request, offloads));
                    self.worker.wake_at(later);
                    return Ok(Turn::Finished);
                }
                self.change = Some(Change::Command(offloads));
                let command = CommandInProgress {
                    io: self.tracker.begin(request, &nic.0.file),
                    reported: ManuallyDrop::new(self.begin_change()),
                };
                self.worker.start(Job {
                    reason: Reason::Command(command),
                    device: self.device,
                    offloads,
                });
                return Ok(Turn::Finished);
            }
            if !queue.resume_notifications()? {
                return Ok(Turn::Finished);
            }
        }
    }
}

/// A change of the offloads for the thread.
struct Job {
    reason: Reason,
    /// [`Control::device`].
    device: u64,
    offloads: Offloads,
}

/// Why the offloads change, and what to do in the end.
enum Reason {
    Command(CommandInProgress),
    /// A stop waits for it, but a reset does not. Both end with the drop.
    Start {
        /// First, because the end of the work makes the device continue.
        _reported: Option<UnfinishedChange>,
        _work: HostWork,
    },
}

/// A command that the guest waits for. If this is dropped because of a panic, the command stays in
/// progress, and so does the change, so that the operator learns about it (D-35).
struct CommandInProgress {
    io: IoInFlight,
    reported: ManuallyDrop<Option<UnfinishedChange>>,
}

impl CommandInProgress {
    /// Ends the change, and returns the request for its result.
    fn end(self) -> IoInFlight {
        // First, because the end of the request makes the device continue.
        drop(ManuallyDrop::into_inner(self.reported));
        self.io
    }
}

#[derive(Default)]
struct State {
    job: Option<Job>,
    /// That of the last change.
    result: Option<Result<(), Fault>>,
    /// When the device has to run again.
    wake_at: Option<Instant>,
    closing: bool,
}

/// What the thread has to do.
enum Next {
    Change(Job),
    Wake,
    End,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

impl Shared {
    fn next(&self) -> Next {
        let mut state = lock(&self.state);
        loop {
            if state.closing {
                return Next::End;
            }
            if let Some(job) = state.job.take() {
                return Next::Change(job);
            }
            state = match state.wake_at {
                None => {
                    let state = self.changed.wait(state);
                    state.unwrap_or_else(PoisonError::into_inner)
                }
                Some(time) => {
                    let left = time.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        state.wake_at = None;
                        return Next::Wake;
                    }
                    let result = self.changed.wait_timeout(state, left);
                    result.unwrap_or_else(PoisonError::into_inner).0
                }
            };
        }
    }

    fn run(&self, nic: &Nic, signal: &Signal) {
        loop {
            match self.next() {
                Next::End => return,
                Next::Wake => signal.send(),
                Next::Change(mut job) => {
                    let change = || nic.0.set_offloads(job.device, job.offloads);
                    let result = match job.reason {
                        // A panic ends this thread and leaves the command in progress, as with
                        // the threads of a disk (D-35).
                        Reason::Command(_) => Ok(change()),
                        // Nothing waits for a start, so the device has to learn about a panic
                        // here. This thread goes on, for the next start after a reset.
                        Reason::Start { .. } => on_panic::contain(change).ok_or(Fault::Bug),
                    };
                    let result = result.and_then(|result| result.map_err(Fault::Host));
                    if let Reason::Command(command) = &mut job.reason {
                        // The device has checked that there is a place for the result.
                        let status = if result.is_ok() { OK } else { ERROR };
                        let _ = command.io.parts().0.write(0, &[status]);
                    }
                    // First, because the signal for the end makes the device look for this.
                    //
                    // From here on, the device can execute the next command, and even return it
                    // to the driver before this one. So the commands take effect in their order,
                    // but the driver can get the results in another one. That is allowed without
                    // `VIRTIO_F_IN_ORDER`.
                    lock(&self.state).result = Some(result);
                    match job.reason {
                        Reason::Command(command) => {
                            command
                                .end()
                                .finish(Written::Ranges(std::slice::from_ref(&(0..1))), 1);
                        }
                        start @ Reason::Start { .. } => drop(start),
                    }
                }
            }
        }
    }
}

/// What the thread keeps, in the order of the drops.
struct Kept {
    nic: Nic,
    /// Whoever waits for the end of the VM may then use the tap for another one.
    _vm: Option<KeepVm>,
}

/// The system calls of the thread.
fn allowed(nic: &Nic) -> Allowed {
    let mut allowed = Allowed::common().always();
    let mut add = |operation: libc::Ioctl| {
        let tap = nic.0.file.as_raw_fd();
        allowed.add(
            libc::SYS_ioctl,
            [
                Argument::Is(0, tap as u32),
                Argument::Is(1, operation as u32),
            ],
        );
    };
    add(libc::TUNSETOFFLOAD);
    // Only after a restore. Otherwise the process has done that before its restrictions, and the
    // list of the process does not have this call.
    if nic.0.tap.needs_header_len() {
        add(libc::TUNSETVNETHDRSZ);
    }
    allowed
}

/// The thread that changes the offloads. The device thread must not do that, because it can take
/// long (D-35).
///
/// The drop does not wait for a change (D-37).
struct Worker(Arc<Shared>);

impl fmt::Debug for Worker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Worker").finish_non_exhaustive()
    }
}

impl Worker {
    fn new(nic: &Nic, signal: Signal, vm: Option<KeepVm>) -> io::Result<Self> {
        let worker = Self(Arc::default());
        let shared = Arc::clone(&worker.0);
        let kept = Kept {
            nic: nic.clone(),
            _vm: vm,
        };
        seccomp::spawn("nic", allowed(nic), move || {
            // The whole value, not only the part that is used.
            let kept = kept;
            shared.run(&kept.nic, &signal);
        })?;
        Ok(worker)
    }

    /// Begins a change. The last one must have ended.
    fn start(&self, job: Job) {
        lock(&self.0.state).job = Some(job);
        self.0.changed.notify_one();
    }

    /// The result of the change, if it has ended since the last call.
    fn take_result(&self) -> Option<Result<(), Fault>> {
        lock(&self.0.state).result.take()
    }

    /// Whether there is such a result that nobody has taken yet.
    fn has_succeeded(&self) -> bool {
        matches!(lock(&self.0.state).result, Some(Ok(())))
    }

    fn wake_at(&self, time: Instant) {
        lock(&self.0.state).wake_at = Some(time);
        self.0.changed.notify_one();
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let job = {
            let mut state = lock(&self.0.state);
            state.closing = true;
            state.job.take()
        };
        self.0.changed.notify_one();
        // The host has not begun with it. Whoever waits for its end must not wait forever.
        if let Some(Job {
            reason: Reason::Command(command),
            ..
        }) = job
        {
            command.end().put_back(Written::Ranges(&[]));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs::File;
    use std::sync::Weak;

    use super::*;
    use crate::address_map::AddressMap;
    use crate::filter::Evaluate;
    use crate::host_work::{ReportedFailures, Wake};
    use crate::lists;
    use crate::memory::GuestMemory;
    use crate::virtio::DataBudget;
    use crate::virtio::net::{NicError, NicOptions, Tap};
    use crate::virtio::tests::wait_until;
    use crate::virtqueue::{QueueOptions, Ring, RingAddresses};

    #[test]
    fn the_list_is_known() {
        let needs_header_len = false;
        let nic = nic_with(NoTap { needs_header_len });
        lists::check("nic", &allowed(&nic), &[(nic.0.file.as_raw_fd(), "TAP")]);
        let needs_header_len = true;
        let nic = nic_with(NoTap { needs_header_len });
        let files = [(nic.0.file.as_raw_fd(), "TAP")];
        lists::check("nic after a restore", &allowed(&nic), &files);
    }

    #[test]
    fn the_limit_allows_ten_changes_and_then_ten_per_second() {
        let limit = OffloadLimit::new();
        let start = Instant::now();
        let ms = |ms| start + Duration::from_millis(ms);
        // The clones are the same limit.
        for _ in 0..5 {
            assert_eq!(limit.take(start), Ok(()));
            assert_eq!(limit.clone().take(start), Ok(()));
        }
        // What was refused does not count.
        for _ in 0..3 {
            assert_eq!(limit.take(start), Err(ms(100)));
        }
        assert_eq!(limit.take(ms(99)), Err(ms(100)));
        assert_eq!(limit.take(ms(100)), Ok(()));
        assert_eq!(limit.take(ms(100)), Err(ms(200)));
        assert_eq!(limit.take(ms(350)), Ok(()));
        assert_eq!(limit.take(ms(350)), Ok(()));
        assert_eq!(limit.take(ms(350)), Err(ms(400)));
        // A long break allows no more than ten.
        for _ in 0..10 {
            assert_eq!(limit.take(ms(100_000)), Ok(()));
        }
        assert_eq!(limit.take(ms(100_000)), Err(ms(100_100)));
    }

    #[test]
    fn the_process_has_all_calls_of_the_thread() {
        for needs_header_len in [false, true] {
            let nic = nic_with(NoTap { needs_header_len });
            crate::isolation::tests::check_list_of_nics(&allowed(&nic), needs_header_len);
        }
    }

    /// Only a restore leaves the length of the header to the thread.
    #[test]
    fn the_thread_changes_only_the_offloads_of_its_tap() {
        for needs_header_len in [false, true] {
            let nic = nic_with(NoTap { needs_header_len });
            let tap = nic.0.file.as_raw_fd() as u64;
            let allowed = allowed(&nic);
            let is_allowed =
                |file, operation| allowed.permits(libc::SYS_ioctl, [file, operation, 0]);
            for (operation, expected) in [
                (libc::TUNSETOFFLOAD, true),
                (libc::TUNSETVNETHDRSZ, needs_header_len),
                (libc::TUNSETIFF, false),
            ] {
                assert_eq!(is_allowed(tap, operation), expected, "{operation:#x}");
                assert!(!is_allowed(tap + 1, operation));
            }
            for call in [libc::SYS_readv, libc::SYS_writev, libc::SYS_read] {
                assert!(!allowed.permits(call, [tap, 0, 1]));
            }
        }
    }

    struct NoControl;

    impl Wake for NoControl {
        fn wake(&self) {}
    }

    struct NoTap {
        needs_header_len: bool,
    }

    impl Tap for NoTap {
        unsafe fn receive(&self, _: &[libc::iovec]) -> io::Result<usize> {
            unreachable!()
        }
        unsafe fn send(&self, _: &[libc::iovec]) -> io::Result<usize> {
            unreachable!()
        }
        fn check(&self) -> Result<(), NicError> {
            unreachable!()
        }
        fn set_offloads(&self, _: Offloads) -> io::Result<()> {
            Ok(())
        }
        fn needs_header_len(&self) -> bool {
            self.needs_header_len
        }
    }

    fn nic() -> Nic {
        nic_with(NoTap {
            needs_header_len: false,
        })
    }

    fn nic_with(tap: NoTap) -> Nic {
        let file = Arc::new(File::open("/dev/null").unwrap().into());
        let options = NicOptions {
            mac: [2, 0, 0, 0, 0, 1],
            mtu: 1500,
        };
        Nic::with_tap(file, Arc::new(tap), options, OffloadLimit::new()).unwrap()
    }

    /// The thread of the old VM has taken the change, but gets a CPU only after the next VM has
    /// begun.
    #[test]
    fn a_late_change_of_an_old_vm_has_no_effect() {
        let nic = nic();
        assert!(!nic.0.has_offloads(1, Offloads::ALL));
        nic.0.set_offloads(1, Offloads::ALL).unwrap();
        assert!(nic.0.has_offloads(1, Offloads::ALL));
        assert!(nic.0.has_offloads(2, Offloads::ALL));
        assert!(nic.0.set_offloads(1, Offloads::default()).is_err());
        assert!(nic.0.has_offloads(2, Offloads::ALL));
        nic.0.set_offloads(2, Offloads::default()).unwrap();
        assert!(!nic.0.has_offloads(2, Offloads::ALL));
    }

    /// Whoever waits for the end of the VM may use the tap for another one.
    #[test]
    fn the_thread_keeps_the_vm_until_it_no_longer_has_the_tap() {
        for _ in 0..20 {
            let nic = nic();
            let vm: KeepVm = Arc::new(());
            let kept = Some(Arc::clone(&vm));
            let worker = Worker::new(&nic, Signal::new().unwrap(), kept).unwrap();
            assert_eq!((Arc::strong_count(&vm), Arc::strong_count(&nic.0)), (2, 2));
            drop(worker);
            wait_until("the end of the thread", || Arc::strong_count(&vm) == 1);
            assert_eq!(Arc::strong_count(&nic.0), 1);
        }
    }

    /// The VM ends just after the command has come.
    #[test]
    fn a_change_that_has_not_begun_ends_with_the_device() {
        let map = AddressMap::direct_boot(4 << 20, 46).unwrap();
        let memory = Arc::new(GuestMemory::new(&map.ram_ranges()).unwrap());
        let addresses = RingAddresses {
            size: 8,
            descriptors: 0x10_0000,
            available: 0x10_1000,
            used: 0x10_2000,
        };
        let options = QueueOptions {
            event_index: false,
            max_request: 4096,
            budget: DataBudget::new(u64::MAX, || {}),
        };
        let ring = Ring::new(&memory, 8, &addresses).unwrap();
        let mut queue = Queue::start(ring, options);
        queue.allow_access(true);
        // One buffer of 1 byte.
        memory.guest_write(0x10_0000, &0x10_3000_u64.to_le_bytes());
        memory.guest_write(0x10_0008, &[1, 0, 0, 0, 2, 0, 0, 0]);
        memory.guest_store_u16(0x10_1002, 1);
        let Taken::Request(request) = queue.take(&mut Batch::new(1)).unwrap() else {
            panic!("there is a request");
        };
        let tracker = IoTracker::new(Signal::new().unwrap(), Arc::new(()));
        let failures = ReportedFailures::default();
        let control = Weak::<NoControl>::new();
        // The thread has not looked for work yet, so none is needed.
        let worker = Worker(Arc::default());
        worker.start(Job {
            reason: Reason::Command(CommandInProgress {
                io: tracker.begin(request, &nic().0.file),
                reported: ManuallyDrop::new(Some(
                    failures.reporter(1.into(), control).begin_change(),
                )),
            }),
            device: 1,
            offloads: Offloads::ALL,
        });
        assert!(tracker.has_io());
        assert_eq!(failures.unreported_changes().len(), 1);
        drop(worker);
        assert!(!tracker.has_io());
        assert_eq!(failures.unreported_changes().len(), 0);
    }
}
