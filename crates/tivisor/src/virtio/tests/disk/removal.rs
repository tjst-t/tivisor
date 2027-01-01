//! Real disks and network interfaces behind a port for hotplug, from the removal until their files are
//! closed (4.3 in `07-hotplug.md`). The devices are those of the product, only the host is not real.

use std::collections::BTreeSet;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Mutex, Weak};

use super::super::net::unused_nic;
use super::*;
use crate::control::DeviceChanges;
use crate::hotplug::{
    Change, Cleaner, End, Flushed, Gone, LeftOpen, LostWrites, NotChanged, PortDevice, PortInUse,
    Ports, Removed, RemovedDevice, Wanted,
};
use crate::pci::PciFunction;

mod detach;

const HOTPLUG_SLOT: PciSlot = PciSlot::behind_port(SLOT, 0);
const ENOSPC: &str = "No space left";

/// Lets a test remove the device of a [`Machine`], and cleans it up as the product does.
pub(in crate::virtio::tests) struct Removals {
    requests: Arc<Requests>,
    cleaner: Cleaner,
}

/// What a test asks for, and what it learns.
#[derive(Default)]
struct Requests {
    wanted: Mutex<Vec<Change>>,
    canceled: Mutex<BTreeSet<u8>>,
    detached: Mutex<Vec<u8>>,
    /// For the next device that the guest gives back.
    by_guest: Mutex<Option<Change>>,
    /// The control thread calls this once, before it learns of a new change.
    before_changes: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl DeviceChanges for Removals {
    fn begin(&mut self) -> Vec<Change> {
        std::mem::take(&mut *self.requests.wanted.lock().unwrap())
    }
    fn begin_removal_by_guest(&mut self, _: u8) -> Option<Change> {
        self.requests.by_guest.lock().unwrap().take()
    }
    fn canceled(&mut self) -> BTreeSet<u8> {
        let before = self.requests.before_changes.lock().unwrap().take();
        if let Some(act) = before {
            act();
        }
        std::mem::take(&mut *self.requests.canceled.lock().unwrap())
    }
    fn detached(&mut self, port: u8) -> Option<Arc<PortDevice>> {
        self.requests.detached.lock().unwrap().push(port);
        None
    }
    fn clean_up(&mut self, device: RemovedDevice, reply: Sender<End>) {
        self.cleaner.clean(device, reply);
    }
    fn discard(&mut self, _: u8, _: Vec<Arc<dyn PciFunction>>) {}
}

/// What the port learns.
#[derive(Default)]
struct Port {
    is_free: std::sync::atomic::AtomicBool,
    events: Mutex<Vec<Event>>,
    lost: Mutex<Vec<PciSlot>>,
}

impl Ports for Port {
    fn change_ended(&self, _: u8, _: Option<Gone>) {
        self.is_free.store(true, Ordering::SeqCst);
    }
    fn discard_ended(&self, _: u8, _: Option<u64>) {}
    fn has_lost_writes(&self, slot: PciSlot) {
        assert!(!self.is_free.load(Ordering::SeqCst));
        self.lost.lock().unwrap().push(slot);
    }
    fn report(&self, event: Event) {
        self.events.lock().unwrap().push(event);
    }
}

pub(in crate::virtio::tests) struct Test {
    pub(in crate::virtio::tests) machine: Machine,
    requests: Arc<Requests>,
    port: Arc<Port>,
}

impl Test {
    pub(in crate::virtio::tests) fn new(device: Build) -> Self {
        let requests = Arc::<Requests>::default();
        let removals = Removals {
            requests: Arc::clone(&requests),
            cleaner: Cleaner::new().unwrap(),
        };
        let behind_port = move |host| {
            let behind_port = true;
            device(Host {
                behind_port,
                ..host
            })
        };
        Self {
            machine: Machine::with_hotplug(Box::new(behind_port), removals),
            requests,
            port: Arc::default(),
        }
    }

    fn with_disk(disk: &Disk) -> Self {
        let disk = disk.clone();
        Self::new(Box::new(move |host| {
            disk.connect(|description, create| VirtioPci::new(host, description, create))
        }))
    }

    fn change(&self, wanted: Wanted) -> (Change, Receiver<End>) {
        let (reply, result) = channel();
        let ports = Arc::downgrade(&self.port) as Weak<dyn Ports>;
        self.port.is_free.store(false, Ordering::SeqCst);
        let in_use = PortInUse::new(SLOT, ports);
        let change = Change {
            port: SLOT,
            wanted,
            reply,
            in_use,
        };
        (change, result)
    }

    pub(in crate::virtio::tests) fn begin(&self, wanted: Wanted) -> Receiver<End> {
        let (change, result) = self.change(wanted);
        self.requests.wanted.lock().unwrap().push(change);
        self.machine.handle.look_at_device_changes();
        result
    }

    /// Whether the guest finds the device.
    fn is_there(&self) -> bool {
        let mut data = [0xff; 4];
        let address = 0xe000_0000 | 1 << 20;
        let change = self.machine.bus().mmio_read(address, &mut data);
        self.machine.finish(change);
        data != [0xff; 4]
    }

    /// Returns when the guest cannot find the device any more.
    fn remove(&mut self) -> Receiver<End> {
        // Those of the test. The machine has only the list.
        self.machine.functions.clear();
        let result = self.begin(Wanted::Remove);
        wait_until("the device is gone", || !self.is_there());
        result
    }

    #[track_caller]
    pub(in crate::virtio::tests) fn is_not_over(&self, result: &Receiver<End>) {
        std::thread::sleep(WATCH);
        assert!(result.try_recv().is_err());
        assert!(!self.port.is_free.load(Ordering::SeqCst));
    }

    #[track_caller]
    fn check(&self, result: &Receiver<End>, flushed: &Flushed, failed: u64, unknown: u64) {
        let end = result.recv_timeout(TIMEOUT).unwrap();
        let expected = Removed {
            flushed: flushed.clone(),
            lost: LostWrites { failed, unknown },
        };
        assert!(
            matches!(&end, End::Removed(removed) if *removed == expected),
            "{end:?}"
        );
        assert!(self.port.is_free.load(Ordering::SeqCst));
        let lost = self.port.lost.lock().unwrap();
        let expected = (failed + unknown > 0).then_some(HOTPLUG_SLOT);
        assert_eq!(*lost, Vec::from_iter(expected));
    }

    /// The disk of the slot, whose writes are lost with it.
    #[track_caller]
    fn check_lost(&self, is_lost: bool) {
        let expected = FailedWrites {
            removed: Vec::from_iter(is_lost.then_some(HOTPLUG_SLOT)),
            ..FailedWrites::default()
        };
        assert_eq!(self.machine.pausing.failed_writes(), expected);
    }

    /// The events until the control thread has done everything.
    fn events(&self) -> Vec<Event> {
        self.machine.update();
        self.machine.events.lock().unwrap().try_iter().collect()
    }
}

fn pausing() -> DiskOptions {
    DiskOptions {
        write_errors: WriteErrors::Pause,
        ..DiskOptions::default()
    }
}

/// The data that no flush of the guest has made durable is durable at the end.
#[test]
fn a_removed_disk_keeps_everything() {
    for (read_only, expected) in [(false, Flushed::Done), (true, Flushed::NotNeeded)] {
        let host = FakeHost::new(DIRECT);
        let disk = host.disk(DiskOptions {
            read_only,
            ..options()
        });
        let file = disk.file_for_test();
        let mut test = Test::with_disk(&disk);
        drop(disk);
        let mut driver = Driver::new(test.machine.first(), FLUSH_FEATURE);
        if read_only {
            driver.receive(0, READ, 0, 512);
            assert_eq!(driver.result(), (OK, 513));
        } else {
            driver.send(0, WRITE, 0, &[1; 512]);
            assert_eq!(driver.result(), (OK, 1));
            assert_ne!(host.durable(), host.content());
        }
        host.calls();
        let result = test.remove();
        test.check(&result, &expected, 0, 0);
        assert_eq!(file.strong_count(), 0);
        assert_eq!(host.durable(), host.content());
        let flushes = Vec::from_iter((!read_only).then_some(Call::Flush));
        assert_eq!(host.calls(), flushes);
        test.check_lost(false);
        assert_eq!(test.events(), []);
        assert_eq!(*test.port.events.lock().unwrap(), []);
        test.machine.end();
    }
}

/// The last flush can fail, or an earlier one has. The file is closed all the same.
#[test]
fn a_failed_flush_is_in_the_result() {
    for (guest_flushes, panics) in [(false, false), (true, false), (false, true)] {
        let host = FakeHost::new(DIRECT);
        let disk = host.disk(options());
        let file = disk.file_for_test();
        let mut test = Test::with_disk(&disk);
        drop(disk);
        let mut driver = Driver::new(test.machine.first(), FLUSH_FEATURE);
        if panics {
            host.lock().flush_panics = true;
        } else {
            host.lock().flush_errors.push_back(libc::EIO);
        }
        if guest_flushes {
            driver.send(0, FLUSH, 0, &[]);
            assert_eq!(driver.result(), (IO_ERROR, 1));
            assert_eq!(test.events().len(), 1);
            host.calls();
        }
        let result = test.remove();
        let End::Removed(removed) = result.recv_timeout(TIMEOUT).unwrap() else {
            panic!("the disk is not removed");
        };
        let Flushed::Failed(error) = &removed.flushed else {
            panic!("{removed:?}");
        };
        let expected = if panics { "panicked" } else { "error" };
        assert!(error.contains(expected), "{error}");
        assert_eq!(file.strong_count(), 0);
        let events = test.port.events.lock().unwrap();
        if guest_flushes {
            // A second one could wrongly succeed, and the operator knows it.
            assert_eq!(host.calls(), []);
            assert_eq!(*events, []);
        } else {
            let is_expected = |event: &Event| matches!(event, Event::DiskError { slot, .. } if *slot == HOTPLUG_SLOT);
            assert!(events.len() == 1 && is_expected(&events[0]), "{events:?}");
        }
    }
}

/// As long as anybody has the disk, nobody else can lock the file. So the result has to wait.
#[test]
fn the_result_comes_after_the_lock_is_gone() {
    let host = FakeHost::new(DIRECT);
    let path = std::env::current_exe().unwrap();
    let name = format!("removal-lock-test-{}", std::process::id());
    let path = path.parent().unwrap().join(name);
    let open = || {
        let mut options = File::options();
        options.read(true).write(true).create(true).truncate(false);
        options.open(&path).unwrap()
    };
    let try_lock = |file: &File| {
        // SAFETY: all bytes of this structure can be zero.
        let mut lock: libc::flock = unsafe { std::mem::zeroed() };
        lock.l_type = libc::F_WRLCK as _;
        // SAFETY: the kernel only reads the structure.
        unsafe { libc::fcntl(file.as_raw_fd(), libc::F_OFD_SETLK, &lock) == 0 }
    };
    let (file, other) = (open(), open());
    std::fs::remove_file(&path).unwrap();
    assert!(try_lock(&file));
    let disk = host.disk_with_file(file.into(), options());
    let mut test = Test::with_disk(&disk);
    let result = test.remove();
    wait_until("the flush", || host.lock().calls == [Call::Flush]);
    test.is_not_over(&result);
    assert!(!try_lock(&other));
    drop(disk);
    test.check(&result, &Flushed::Done, 0, 0);
    assert!(try_lock(&other), "the file is still open");
}

/// The writes were in flight when the guest gave the disk back. Nobody waits for the operator then, but
/// the operator learns what is lost, and a new disk has nothing to do with it.
#[test]
fn writes_that_fail_during_the_removal_are_lost() {
    for (threads, fails) in THREAD_COUNTS
        .into_iter()
        .flat_map(|n| [(n, true), (n, false)])
    {
        let host = FakeHost::new(DIRECT);
        let disk = host.disk(DiskOptions {
            write_errors: WriteErrors::Pause,
            ..options_with(threads)
        });
        let mut test = Test::with_disk(&disk);
        drop(disk);
        let _unblock = unblock_at_the_end(&host);
        let mut driver = Driver::new(test.machine.first(), FLUSH_FEATURE);
        host.block();
        for n in 0..threads as u16 {
            driver.send(n, WRITE, n.into(), &[1; 512]);
        }
        wait_until("the I/O", || host.lock().blocked == threads);
        let result = test.remove();
        test.is_not_over(&result);
        test.check_lost(false);
        host.lock().full = fails;
        host.unblock();
        let count = if fails { threads as u64 } else { 0 };
        test.check(&result, &Flushed::Done, count, 0);
        test.check_lost(fails);
        assert_eq!(test.machine.pausing.slots(), []);
        assert!(!test.machine.pausing.take_new(), "nobody can continue");
        let events = test.events();
        // The threads can fail while the last event is sent.
        assert_eq!(!events.is_empty(), fails, "{events:?}");
        for event in events {
            let is_expected = matches!(&event, Event::DiskError { slot, error }
                if *slot == HOTPLUG_SLOT && error.contains(ENOSPC));
            assert!(is_expected, "{event:?}");
        }
    }
}

/// The writes that wait for the operator, those of an earlier life of the device, and one that somebody
/// had tried again when it was removed.
#[test]
fn all_lost_writes_since_the_beginning_are_counted() {
    // More than a request can do without a look whether somebody waits.
    const LEN: usize = 8 << 20;
    let host = FakeHost::new(DIRECT);
    host.lock().content = vec![1; LEN];
    host.lock().can_zero = false;
    let file = File::open("/dev/null").unwrap().into();
    let storage = Arc::clone(&host) as _;
    let disk = Disk::with_storage(file, storage, LEN as u64, DIRECT, pausing()).unwrap();
    let mut test = Test::with_disk(&disk);
    let _unblock = unblock_at_the_end(&host);
    let fail = |driver: &mut Driver<'_>, count: u16| {
        host.lock().full = true;
        for n in 0..count {
            driver.send(n, WRITE, 0, &[1; 512]);
            wait_until("the failure", || disk.is_waiting());
            // The next one begins only if nothing waits.
            host.block();
            assert!(disk.retry());
            wait_until("another attempt", || host.lock().blocked > usize::from(n));
        }
        host.unblock();
        wait_until("the failures", || {
            disk.is_waiting() && !test.machine.pausing.is_trying()
        });
    };
    let device = test.machine.first();
    fail(&mut Driver::new(device, FLUSH_FEATURE), 1);
    device.reset();
    assert_eq!(test.machine.pausing.failed_writes().dropped, [HOTPLUG_SLOT]);

    // This one takes so long that the removal interrupts it.
    let mut driver = Driver::new(device, FLUSH_FEATURE);
    driver.send(0, WRITE_ZEROES, 0, &ranges(&[(0, LEN as u32 / 512, 0)]));
    wait_until("the failure", || disk.is_waiting());
    host.block();
    host.lock().full = false;
    assert!(disk.retry());
    wait_until("the next attempt", || host.lock().blocked == 1);
    drop(disk);
    let result = test.remove();
    host.unblock();
    test.check(&result, &Flushed::Done, 1, 1);
    test.check_lost(true);
    assert!(
        host.content().ends_with(&[1]),
        "the attempt was not interrupted"
    );
}

/// The tap stays open as long as anybody has the interface.
#[test]
fn a_removed_interface_closes_its_tap() {
    let nic = unused_nic();
    let file = nic.file_for_test();
    let for_device = nic.clone();
    let mut test = Test::new(Box::new(move |host| {
        for_device.connect(|description, create| VirtioPci::new(host, description, create))
    }));
    let result = test.remove();
    test.is_not_over(&result);
    drop(nic);
    test.check(&result, &Flushed::NotNeeded, 0, 0);
    assert_eq!(file.strong_count(), 0);
}

/// The disk outlasts a reset of the VM, and the next VM does not know what the disk has lost with it. But
/// the machine learns it at the end, once, also if the guest had lost the write before with a reset of the
/// device.
#[test]
fn writes_that_an_earlier_vm_has_lost_are_known_after_the_removal() {
    for guest_resets in [false, true] {
        let host = FakeHost::new(DIRECT);
        let disk = host.disk(pausing());
        let mut first = Test::with_disk(&disk);
        host.lock().full = true;
        let device = first.machine.first();
        Driver::new(device, FLUSH_FEATURE).send(0, WRITE, 0, &[1; 512]);
        wait_until("the failure", || disk.is_waiting());
        if guest_resets {
            device.reset();
        }
        let writes = first.machine.pausing.failed_writes();
        let (waiting, dropped) = match guest_resets {
            false => (vec![HOTPLUG_SLOT], vec![]),
            true => (vec![], vec![HOTPLUG_SLOT]),
        };
        assert_eq!((writes.waiting, writes.dropped), (waiting, dropped));
        first.machine.functions.clear();
        first.machine.end();

        host.lock().full = false;
        let mut second = Test::with_disk(&disk);
        drop(disk);
        let result = second.remove();
        second.check(&result, &Flushed::Done, 1, 0);
        second.check_lost(false);
    }
}

/// A device of the last VM can have the same file as one that was never in this VM. The cleanup of both
/// has to end, although each one wants to be the last user of the file.
#[test]
fn two_cleanups_do_not_wait_for_each_other() {
    let disk = FakeHost::new(DIRECT).disk(options());
    let nic = unused_nic();
    let files: [&dyn Fn() -> LeftOpen; 2] = [&|| disk.left_open(), &|| nic.left_open()];
    let left = files.map(|file| [file(), file()]);
    let closed = disk.file_for_test();
    drop((disk, nic));
    let (cleaner, port) = (Cleaner::new().unwrap(), Arc::<Port>::default());
    for [removed, discarded] in left {
        let ports = || Arc::downgrade(&port) as Weak<dyn Ports>;
        let results = [
            (removed, PortInUse::new(6, ports())),
            (discarded, PortInUse::discarded(7, None, ports())),
        ]
        .map(|(left, in_use)| {
            let (reply, result) = channel();
            let device = RemovedDevice::detached(left, Instant::now() + TIMEOUT, in_use);
            cleaner.clean(device, reply);
            result
        });
        for result in results {
            result.recv_timeout(TIMEOUT).unwrap();
        }
    }
    assert_eq!(closed.strong_count(), 0);
}
