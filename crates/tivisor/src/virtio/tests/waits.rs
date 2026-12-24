//! How long the control thread waits for the device thread (D-28).

use super::requests::LoneDisk;
use super::*;
use crate::host_work::UnfinishedIo;
use crate::pci::PciFunction;

/// A driver that always has more requests than the device processes in one turn.
struct Flood {
    ended: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Flood {
    const AVAILABLE: u64 = 0x10_4002;
    const USED: u64 = 0x10_6002;

    /// The queue of the disk has just started.
    fn new(disk: &LoneDisk) -> Self {
        const SIZE: u16 = Disk::QUEUE_SIZE;
        (0..SIZE).for_each(|number| disk.add_request(number));
        let ended = Arc::<AtomicBool>::default();
        let memory = Arc::clone(disk.device.memory_for_test());
        let for_thread = Arc::clone(&ended);
        let device = Arc::clone(&disk.device);
        let thread = std::thread::spawn(move || {
            // The requests end in order, so the rest of the ring can stay as it is.
            while !for_thread.load(Ordering::SeqCst) {
                let used = memory.guest_load_u16(Self::USED);
                memory.guest_store_u16(Self::AVAILABLE, used.wrapping_add(SIZE));
                assert_eq!(device.bar_write(pci::BAR, pci::NOTIFY, &[0, 0]), None);
            }
        });
        Self {
            ended,
            thread: Some(thread),
        }
    }
}

impl Drop for Flood {
    fn drop(&mut self) {
        self.ended.store(true, Ordering::SeqCst);
        let _ = self.thread.take().unwrap().join();
    }
}

/// The device thread takes its lock again right after each turn. The control thread must get
/// the lock anyway, before many other turns.
#[test]
fn a_flood_of_requests_does_not_delay_the_control_thread() {
    const ROUNDS: usize = 200;
    let mut disk = LoneDisk::started();
    let state = Arc::clone(&disk.state);
    state.immediate.store(true, Ordering::SeqCst);
    let turns = || state.turns.load(Ordering::SeqCst);
    let mut waits = Vec::new();
    let mut measure = |disk: &mut LoneDisk, act: fn(&mut LoneDisk)| {
        let before = turns();
        wait_until("the flood", || turns() >= before + 10);
        let (before, start) = (turns(), Instant::now());
        act(disk);
        waits.push((turns() - before, start.elapsed()));
        assert!(disk.work.io.iter().all(UnfinishedIo::is_done));
    };
    for _ in 0..ROUNDS {
        let flood = Flood::new(&disk);
        measure(&mut disk, LoneDisk::stop);
        disk.device.bus_master_enabled(&mut disk.work.operations);
        assert!(disk.write(common::STATUS, &[0]));
        measure(&mut disk, LoneDisk::apply_registers);
        drop(flood);
        for index in [Flood::AVAILABLE, Flood::USED] {
            disk.device.memory_for_test().guest_store_u16(index, 0);
        }
        disk.start();
    }
    let longest = waits.iter().map(|w| w.1).max();
    waits.sort_unstable();
    let at = |percent| waits[(waits.len() - 1) * percent / 100];
    println!(
        "turns and time: {:?}, longest {longest:?}",
        [50, 90, 99, 100].map(at)
    );
    // Something can happen between two steps of the test, but not often.
    assert!(at(95).0 <= 2);
}
