//! The requests between the device thread and the threads of the disk. The test takes the place
//! of the device thread.

use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use super::*;
use crate::address_map::AddressMap;
use crate::host_work::{FlushResult, HostWork};
use crate::memory::GuestMemory;
use crate::pci::PciSlot;
use crate::virtio::in_flight::{EndedIo, KeepVm};
use crate::virtio::tests::disk::{
    Call, DIRECT, FLUSH, FakeHost, IO_ERROR, OK, WRITE, options, unblock_at_the_end,
};
use crate::virtio::tests::wait_until;
use crate::virtqueue::{Queue, QueueOptions, Ring, RingAddresses};

const THREADS: usize = *DiskOptions::IO_THREADS.start();
const MOST_THREADS: usize = *DiskOptions::IO_THREADS.end();
/// More requests than the fewest threads.
const MANY: usize = 40;

/// A device without its thread, and its driver.
struct Direct {
    memory: Arc<GuestMemory>,
    queues: Queues,
    tracker: IoTracker,
    blk: Blk,
    requests: u16,
}

impl Direct {
    const DESCRIPTORS: u64 = 0x10_0000;
    const AVAILABLE: u64 = 0x10_4000;
    const USED: u64 = 0x10_6000;
    const NO_STATUS: u8 = 0xaa;

    fn new(disk: Disk, vm: KeepVm, threads: usize, features: u64) -> Self {
        let map = AddressMap::direct_boot(4 << 20, 46).unwrap();
        let memory = Arc::new(GuestMemory::new(&map.ram_ranges()).unwrap());
        let addresses = RingAddresses {
            size: QUEUE_SIZE,
            descriptors: Self::DESCRIPTORS,
            available: Self::AVAILABLE,
            used: Self::USED,
        };
        let options = QueueOptions {
            event_index: false,
            max_request: 4096,
            budget: DataBudget::new(u64::MAX, || {}),
        };
        let ring = Ring::new(&memory, QUEUE_SIZE, &addresses).unwrap();
        let mut queue = Queue::start(ring, options);
        queue.allow_access(true);
        let queues = Queues {
            list: vec![Some(queue)],
            first: 0,
        };
        let signal = Signal::new().unwrap();
        let tracker = IoTracker::new(signal.clone(), vm);
        let mut blk = Blk::new(disk, signal, tracker.clone(), threads).unwrap();
        if threads == 0 {
            // It accepts requests, but nothing happens to them.
            blk.pool = Pool::idle_for_test(MOST_THREADS);
        }
        blk.start(features, &mut SlowOperations::default()).unwrap();
        Self {
            memory,
            queues,
            tracker,
            blk,
            requests: 0,
        }
    }

    fn with_host(host: &Arc<FakeHost>, threads: usize) -> Self {
        let disk = host.disk(options());
        Self::new(disk, Arc::new(()), threads, feature::FLUSH)
    }

    fn status_at(n: u16) -> u64 {
        0x20_0000 + u64::from(n) * 0x4000 + 0x800
    }

    /// Offers a request with zeros as data.
    fn offer(&mut self, kind: u32, len: u32) {
        let n = self.requests;
        self.requests += 1;
        let status = Self::status_at(n);
        let header = status - 0x800;
        self.memory.guest_write(header, &[0; 0x3000]);
        self.memory.guest_write(header, &kind.to_le_bytes());
        self.memory.guest_write(status, &[Self::NO_STATUS]);
        let first = n * 3;
        for (i, (address, len, flags)) in (first..).zip([
            (header, 16, 1),
            (header + 0x1000, len, 1),
            (status, 1_u32, 2_u32),
        ]) {
            let mut bytes = address.to_le_bytes().to_vec();
            bytes.extend(len.to_le_bytes());
            bytes.extend((flags | u32::from(i + 1) << 16).to_le_bytes());
            let place = Self::DESCRIPTORS + u64::from(i) * 16;
            self.memory.guest_write(place, &bytes);
        }
        let place = Self::AVAILABLE + 4 + u64::from(n) * 2;
        self.memory.guest_store_u16(place, first);
        self.memory.guest_store_u16(Self::AVAILABLE + 2, n + 1);
    }

    /// Offers these requests and begins them.
    fn send(&mut self, kinds: &[u32]) {
        for &kind in kinds {
            self.offer(kind, if kind == WRITE { 512 } else { 0 });
        }
        self.process();
    }

    fn process(&mut self) {
        let mut batch = Batch::new(1000);
        let turn = self.blk.process(&mut self.queues, &mut batch).unwrap();
        assert_eq!(turn, Turn::Finished);
    }

    fn status(&self, n: u16) -> u8 {
        let mut status = [0];
        let place = Self::status_at(n);
        self.memory.read(place, &mut status).unwrap();
        status[0]
    }

    /// Waits for the end of all I/O. Returns how many requests have a result, and how many go
    /// back to the queue.
    fn ends(&self) -> (usize, usize) {
        wait_until("the end of the I/O", || !self.tracker.has_io());
        count(&self.tracker)
    }
}

fn count(tracker: &IoTracker) -> (usize, usize) {
    let ended = tracker.take_ended();
    let finished = |ended: &&EndedIo| matches!(ended, EndedIo::Finished(_));
    let finished = ended.iter().filter(finished).count();
    (finished, ended.len() - finished)
}

/// The end of the I/O makes the device look for a free thread, and nothing does that later.
#[test]
fn a_thread_is_free_before_its_request_ends() {
    for (kind, features) in [(WRITE, feature::FLUSH), (WRITE, 0), (FLUSH, feature::FLUSH)] {
        let host = FakeHost::new(DIRECT);
        let _unblock = unblock_at_the_end(&host);
        let disk = host.disk(options());
        let mut device = Direct::new(disk, Arc::new(()), THREADS, features);
        host.block();
        device.send(&[kind]);
        wait_until("the I/O", || host.lock().blocked == 1);
        assert_eq!(device.blk.pool.busy(), 1);
        let blocked = device.tracker.block_for_test();
        host.unblock();
        wait_until("a free thread", || device.blk.pool.busy() == 0);
        drop(blocked);
        assert_eq!(device.ends(), (1, 0));
    }
}

/// Whoever waits for the end of the I/O would otherwise wait forever.
#[test]
fn requests_that_have_not_begun_go_back_at_the_end() {
    let host = FakeHost::new(DIRECT);
    let mut device = Direct::with_host(&host, 0);
    device.send(&[WRITE, FLUSH].repeat(MANY / 2));
    let Direct { blk, tracker, .. } = &device;
    assert!(tracker.has_io());
    assert_eq!(blk.pool.busy(), MANY);
    let (tracker, memory) = (tracker.clone(), Arc::clone(&device.memory));
    drop(device);
    assert!(!tracker.has_io());
    assert_eq!(count(&tracker), (0, MANY));
    for n in 0..MANY as u16 {
        let mut status = [0];
        memory.read(Direct::status_at(n), &mut status).unwrap();
        assert_eq!(status, [Direct::NO_STATUS]);
    }
    assert_eq!(host.calls(), []);

    // The same for those that wait for a flush.
    let _unblock = unblock_at_the_end(&host);
    let mut device = Direct::with_host(&host, MOST_THREADS);
    host.block();
    device.send(&[FLUSH; MANY + 1]);
    let pool = &device.blk.pool;
    wait_until("the flushes", || pool.waiting_for_flush() == MANY);
    wait_until("the call", || host.lock().blocked == 1);
    let tracker = device.tracker.clone();
    drop(device);
    assert!(tracker.has_io());
    assert_eq!(count(&tracker), (0, MANY));
    host.unblock();
    wait_until("the last flush", || !tracker.has_io());
    assert_eq!(count(&tracker), (1, 0));
    assert_eq!(host.calls(), [Call::Flush]);
}

/// Asks for a flush as whoever saves the VM does.
fn flush_for_save(device: &mut Direct) -> Receiver<(PciSlot, FlushResult)> {
    let (sender, results) = channel();
    device
        .blk
        .flush(FlushCompletion::new(7.into(), sender, None));
    results
}

/// After a save that took too long, the guest goes on. It must not wait for the content, and the
/// device must not find more busy threads than it has begun to use.
#[test]
fn a_guest_does_not_wait_until_the_content_is_recorded() {
    let host = FakeHost::new(DIRECT);
    let _unblock = unblock_at_the_end(&host);
    let mut device = Direct::with_host(&host, THREADS);
    host.block();
    let results = flush_for_save(&mut device);
    wait_until("the flush", || host.lock().blocked == 1);
    device.send(&[FLUSH]);
    wait_until("the guest", || device.blk.pool.waiting_for_flush() == 1);
    wait_until("a free thread", || device.blk.pool.busy() == 1);
    host.lock().content_hangs = true;
    // Both flushes.
    host.end_one();
    host.end_one();
    wait_until("the read", || !host.lock().content_reads.is_empty());
    assert_eq!(host.calls(), [Call::Flush; 2]);
    wait_until("the guest", || count(&device.tracker) == (1, 0));
    assert_eq!(device.blk.pool.busy(), 1);
    assert!(results.try_recv().is_err());
    // Others can flush meanwhile.
    host.end_one();
    device.send(&[FLUSH]);
    wait_until("the guest", || count(&device.tracker) == (1, 0));
    host.unblock();
    let result = results.recv_timeout(Duration::from_secs(60));
    assert_eq!(result.unwrap(), (7.into(), FlushResult::Flushed));
    wait_until("the thread", || device.blk.pool.busy() == 0);
}

/// A slow disk does not keep the file until everything is read.
#[test]
fn the_end_of_the_vm_ends_the_recording() {
    let host = FakeHost::new(DIRECT);
    let mut device = Direct::with_host(&host, THREADS);
    device.send(&[WRITE]);
    wait_until("the write", || device.blk.pool.busy() == 0);
    host.lock().content_delay = Duration::from_millis(400);
    let results = flush_for_save(&mut device);
    wait_until("the read", || !host.lock().content_reads.is_empty());
    let tracker = device.tracker.clone();
    drop(device);
    wait_until("the end", || !tracker.has_work());
    assert_eq!(host.lock().content_reads.len(), 1);
    drop(results);
}

/// The device has a free thread and can stop again as soon as somebody learns the result.
#[test]
fn a_flush_for_a_save_leaves_nothing_behind() {
    let host = FakeHost::new(DIRECT);
    let _unblock = unblock_at_the_end(&host);
    let mut device = Direct::with_host(&host, THREADS);
    host.block();
    let results = flush_for_save(&mut device);
    wait_until("the flush", || host.lock().blocked == 1);
    // A reset does not wait for it, but a stop does.
    assert!(!device.tracker.has_io() && device.tracker.has_work());
    assert_eq!(device.blk.pool.busy(), 1);
    // The thread itself looks before the end of the work, so this needs no luck.
    let (sender, looks) = channel();
    let shared = Arc::downgrade(&device.blk.pool.0);
    device.tracker.before_work_ends_for_test(move || {
        let busy = shared.upgrade().map(|s| s.busy.load(Ordering::Acquire));
        let _ = sender.send((busy, results.try_recv().is_ok(), results));
    });
    host.unblock();
    let look = looks.recv_timeout(Duration::from_secs(60));
    let (busy, has_result, results) = look.unwrap();
    assert_eq!(busy, Some(0), "the thread is not free yet");
    assert!(!has_result, "the device still has work");
    let result = results.recv_timeout(Duration::from_secs(60));
    assert_eq!(result.unwrap(), (7.into(), FlushResult::Flushed));
    assert!(!device.tracker.has_work());

    // The VM ends before a thread takes it.
    let mut device = Direct::with_host(&host, 0);
    let results = flush_for_save(&mut device);
    let tracker = device.tracker.clone();
    drop(device);
    assert_eq!(results.recv().unwrap(), (7.into(), FlushResult::Ended));
    assert!(!tracker.has_work());
    assert_eq!(host.calls(), [Call::Flush]);
}

/// A flush of the guest runs, and others wait for the next one. The device stops, so only the save
/// needs that, but it has a result for everybody.
#[test]
fn a_flush_for_a_save_begins_after_that_of_the_guest() {
    for error in [None, Some(libc::EIO)] {
        let host = FakeHost::new(DIRECT);
        let _unblock = unblock_at_the_end(&host);
        let mut device = Direct::with_host(&host, THREADS);
        host.block();
        device.send(&[FLUSH]);
        wait_until("the first flush", || host.lock().blocked == 1);
        device.send(&[FLUSH; 2]);
        let results = flush_for_save(&mut device);
        wait_until("the flushes", || {
            device.blk.pool.waiting_for_flush() == 3 && host.lock().blocked == 1
        });
        device.tracker.set_stopping(true);
        host.end_one();
        wait_until("the second flush", || {
            host.lock().calls.len() == 1 && host.lock().blocked == 1
        });
        assert!(results.try_recv().is_err());
        host.lock().flush_errors.extend(error);
        host.unblock();
        assert_eq!(device.ends(), (3, 0));
        let text = |e| std::io::Error::from_raw_os_error(e).to_string();
        let expected = match error {
            None => FlushResult::Flushed,
            Some(error) => FlushResult::Failed(text(error)),
        };
        let result = results.recv_timeout(Duration::from_secs(60));
        assert_eq!(result.unwrap(), (7.into(), expected));
        assert_eq!(host.calls(), [Call::Flush; 2]);
    }
}

/// Somebody waits for the end of the I/O while a save waits for the same flush. Only the requests
/// of the guest go back.
#[test]
fn a_save_keeps_its_flush_when_the_requests_go_back() {
    let host = FakeHost::new(DIRECT);
    let _unblock = unblock_at_the_end(&host);
    let mut device = Direct::with_host(&host, MOST_THREADS);
    host.block();
    device.send(&[FLUSH]);
    wait_until("the first flush", || host.lock().blocked == 1);
    device.send(&[FLUSH; MANY]);
    let results = flush_for_save(&mut device);
    wait_until("the flushes", || {
        device.blk.pool.waiting_for_flush() == MANY + 1
    });
    device.blk.give_up_waiting();
    assert_eq!(count(&device.tracker), (0, MANY));
    assert_eq!(device.blk.pool.waiting_for_flush(), 1);
    assert!(device.tracker.has_work());
    host.unblock();
    let result = results.recv_timeout(Duration::from_secs(60));
    assert_eq!(result.unwrap(), (7.into(), FlushResult::Flushed));
    assert_eq!(host.calls(), [Call::Flush; 2]);
}

/// The same if somebody begins to wait when the thread has already taken them for its next flush.
#[test]
fn a_save_does_not_hold_requests_that_somebody_waits_for() {
    let host = FakeHost::new(DIRECT);
    let _unblock = unblock_at_the_end(&host);
    let mut device = Direct::with_host(&host, MOST_THREADS);
    host.block();
    device.send(&[FLUSH]);
    wait_until("the first flush", || host.lock().blocked == 1);
    device.send(&[FLUSH; MANY]);
    let results = flush_for_save(&mut device);
    wait_until("the flushes", || {
        device.blk.pool.waiting_for_flush() == MANY + 1
    });
    // As if `give_up_waiting` had come after the thread and found nothing.
    let mut work = HostWork::without_control();
    device.tracker.wait(work.wait_for_io(1.into()));
    host.end_one();
    wait_until("the second flush", || {
        host.lock().calls.len() == 1 && host.lock().blocked == 1
    });
    assert_eq!(count(&device.tracker), (1, MANY));
    assert!(!device.tracker.has_io() && device.tracker.has_work());
    host.unblock();
    let result = results.recv_timeout(Duration::from_secs(60));
    assert_eq!(result.unwrap(), (7.into(), FlushResult::Flushed));
    assert_eq!(host.calls(), [Call::Flush; 2]);
}

/// A save that was given up can share its flush with the guest, which continues. Otherwise the next
/// save would be refused too early, because of a request that seems to be older than it is.
#[test]
fn a_request_counts_from_its_flush_also_together_with_a_save() {
    let host = FakeHost::new(DIRECT);
    let _unblock = unblock_at_the_end(&host);
    let mut device = Direct::with_host(&host, THREADS);
    host.block();
    device.send(&[FLUSH]);
    wait_until("the first flush", || host.lock().blocked == 1);
    device.send(&[FLUSH]);
    let before_save = Instant::now();
    let _results = flush_for_save(&mut device);
    wait_until("the others", || device.blk.pool.waiting_for_flush() == 2);
    host.end_one();
    wait_until("the second flush", || {
        host.lock().calls.len() == 1 && host.lock().blocked == 1
    });
    // The save counts from its begin.
    assert!(device.tracker.oldest_io().unwrap() >= before_save);
}

/// A stop and the end of the VM wait for one flush of the host, and not for a second one.
#[test]
fn flushes_that_have_not_begun_go_back() {
    let host = FakeHost::new(DIRECT);
    let _unblock = unblock_at_the_end(&host);
    let mut device = Direct::with_host(&host, THREADS);
    host.block();
    device.send(&[FLUSH; 5]);
    wait_until("the flushes", || {
        device.blk.pool.waiting_for_flush() == 4 && host.lock().blocked == 1
    });
    // Those that wait need no thread. It is free a moment after they have joined the others.
    wait_until("free threads", || device.blk.pool.busy() == 1);
    device.tracker.set_stopping(true);
    host.unblock();
    assert_eq!(device.ends(), (1, 4));
    assert_eq!(host.calls(), [Call::Flush]);
    // Whatever begins makes progress, however often the device stops.
    device.send(&[FLUSH]);
    assert_eq!(device.ends(), (1, 0));
    device.send(&[WRITE]);
    assert_eq!(device.ends(), (1, 0));
    // Together, if nobody waits.
    device.tracker.set_stopping(false);
    host.calls();
    host.block();
    device.send(&[FLUSH; 5]);
    wait_until("the flushes", || {
        device.blk.pool.waiting_for_flush() == 4 && host.lock().blocked == 1
    });
    host.unblock();
    assert_eq!(device.ends(), (5, 0));
    assert_eq!(host.calls(), [Call::Flush; 2]);
    // Nobody needs the results after the end of the VM, also if nobody waited for the I/O
    // before.
    host.block();
    device.send(&[FLUSH; 5]);
    wait_until("the flushes", || {
        device.blk.pool.waiting_for_flush() == 4 && host.lock().blocked == 1
    });
    device.tracker.close();
    host.unblock();
    assert_eq!(device.ends(), (1, 4));
    assert_eq!(host.calls(), [Call::Flush]);
}

/// The flushes of others do not count. The device can stop before the flush for the request, but
/// not while it waits for them.
#[test]
fn a_request_counts_from_its_flush_if_it_has_waited_for_another_one() {
    let host = FakeHost::new(DIRECT);
    let _unblock = unblock_at_the_end(&host);
    // This guest does not know flushes, so its writes need one.
    let disk = host.disk(options());
    let mut device = Direct::new(disk, Arc::new(()), THREADS, 0);
    let tracker = device.tracker.clone();
    let oldest = || tracker.oldest_io().unwrap();
    let wait = |device: &Direct, blocked, waiting| {
        wait_until("the calls", || {
            // In this order, because a request leaves the list before its flush begins.
            device.blk.pool.waiting_for_flush() == waiting && host.lock().blocked == blocked
        });
    };
    host.block();
    device.send(&[WRITE; 2]);
    wait(&device, 2, 0);
    let writes = oldest();
    device.send(&[FLUSH]);
    wait(&device, 3, 0);
    assert_eq!(oldest(), writes);
    // The writes end, and wait for another flush than the one that has begun.
    host.block_flushes();
    wait(&device, 1, 2);
    assert_eq!(oldest(), writes);
    let before = Instant::now();
    host.end_one();
    wait(&device, 1, 0);
    assert!(oldest() > before);
    host.unblock();
    assert_eq!(device.ends(), (3, 0));
    let write = Call::Write(0, 512);
    assert_eq!(host.calls(), [write, write, Call::Flush, Call::Flush]);

    // Without others, the device cannot stop between the write and the flush.
    host.block();
    device.send(&[WRITE]);
    wait(&device, 1, 0);
    let before = oldest();
    host.block_flushes();
    wait_until("the flush", || {
        let host = host.lock();
        host.calls == [Call::Write(0, 512)] && host.blocked == 1
    });
    assert_eq!(oldest(), before);
    host.unblock();
    assert_eq!(device.ends(), (1, 0));
}

#[test]
fn a_request_that_is_too_long_is_an_error() {
    let host = FakeHost::new(DIRECT);
    let mut device = Direct::with_host(&host, THREADS);
    // The header and the data have more than the limit.
    device.offer(WRITE, 4096);
    device.offer(WRITE, 512);
    device.process();
    assert_eq!(device.ends(), (1, 0));
    assert_eq!([0, 1].map(|n| device.status(n)), [IO_ERROR, OK]);
    // The first one ended at once.
    assert_eq!(device.memory.guest_load_u16(Direct::USED + 2), 1);
    assert_eq!(host.calls(), [Call::Write(0, 512)]);
}

/// The failure can come while the device takes requests.
#[test]
fn no_request_begins_after_a_failed_write() {
    let host = FakeHost::new(DIRECT);
    host.lock().full = true;
    let disk = host.disk(DiskOptions::default());
    let mut device = Direct::new(disk.clone(), Arc::new(()), THREADS, feature::FLUSH);
    let io = Arc::downgrade(&device.blk.io);
    let act = move || {
        wait_until("the failure", || io.upgrade().is_some_and(|io| io.waits()));
    };
    let _ = host.request_begun.set(Box::new(act));
    device.send(&[WRITE; 4]);
    assert_eq!(device.ends(), (0, 1));
    assert_eq!(host.calls().len(), 1);
}

/// Whoever waits for the end of the VM may give the file to another one at once (S-J6).
#[test]
fn the_file_is_closed_before_the_vm_is_gone() {
    let host = FakeHost::new(DIRECT);
    let _unblock = unblock_at_the_end(&host);
    for round in 0..300 {
        let disk = host.disk(options());
        let file = Arc::downgrade(&disk.0.file);
        let vm = Arc::new(());
        let last = Arc::downgrade(&vm);
        let mut device = Direct::new(disk, vm, THREADS, feature::FLUSH);
        let tracker = device.tracker.clone();
        let has_io = round % 2 == 0;
        if has_io {
            host.block();
            device.send(&[WRITE]);
            wait_until("the I/O", || host.lock().blocked == 1);
        }
        tracker.close();
        drop(device);
        if has_io {
            assert!(last.upgrade().is_some());
            host.unblock();
        }
        let start = Instant::now();
        while last.strong_count() != 0 {
            assert!(start.elapsed() < Duration::from_secs(60), "timeout");
            std::hint::spin_loop();
        }
        assert!(file.upgrade().is_none(), "the file is still in use");
    }
}
