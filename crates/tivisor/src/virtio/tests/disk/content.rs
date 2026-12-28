//! A saved VM does not continue with another content of its disk (S-J9).

use super::saved::{Restored, Snapshot, moved};
use super::*;
use crate::limit::Limit;
use crate::pci::{DeviceNotRestored, PartlyRecorded, RecordedContent};

const BLOCK: usize = 4096;
/// Of the disk.
const BLOCKS: usize = SECTORS as usize * 512 / BLOCK;

/// Stops the devices and flushes them, as a save does.
fn save(machine: Machine, mut devices: Devices) -> Snapshot {
    let stopped = devices.stop(TIMEOUT).unwrap();
    stopped.flush(&Limit::new(TIMEOUT)).unwrap();
    let snapshot = Snapshot::of(&machine);
    machine.end();
    drop(stopped);
    snapshot
}

fn discarding() -> DiskOptions {
    DiskOptions {
        discard: true,
        ..options()
    }
}

/// Sends requests, each with its data, and saves the VM.
fn saved_after(
    host: &Arc<FakeHost>,
    options: DiskOptions,
    requests: &[(u32, u64, &[u8])],
) -> Snapshot {
    let (machine, devices) = machine(&[&host.disk(options)]);
    let mut driver = Driver::new(machine.first(), FLUSH_FEATURE);
    for &(kind, sector, data) in requests {
        driver.send(0, kind, sector, data);
        assert_eq!(driver.result(), (OK, 1));
    }
    drop(driver);
    save(machine, devices)
}

/// A host whose disk has the same content.
fn copy(host: &FakeHost) -> Arc<FakeHost> {
    let copy = FakeHost::new(DIRECT);
    copy.lock().content = host.content();
    copy
}

fn check(snapshot: &Snapshot, disk: &Disk) -> Result<Vec<PartlyRecorded>, DeviceNotRestored> {
    match snapshot.restore(disk) {
        Ok(restored) => Ok(restored.machine.partly_compared.clone()),
        Err(PciNotRestored::Device {
            slot: PCI_SLOT,
            error,
        }) => Err(error),
        Err(other) => panic!("{other}"),
    }
}

/// How many blocks were compared, and how many differ.
fn difference(snapshot: &Snapshot, disk: &Disk) -> Option<(usize, usize)> {
    match check(snapshot, disk) {
        Ok(incomplete) => {
            assert_eq!(incomplete, []);
            None
        }
        Err(DeviceNotRestored::OtherContent {
            compared,
            different,
            flush_had_failed: false,
        }) => Some((compared, different)),
        Err(other) => panic!("{other}"),
    }
}

/// The save has the content after the last write of the guest, and a restore only reads.
#[test]
fn only_the_same_content_is_accepted() {
    let host = FakeHost::new(DIRECT);
    let writes: &[(u32, u64, &[u8])] = &[(WRITE, 100, &[1; 512]), (FLUSH, 0, &[])];
    let snapshot = saved_after(&host, options(), writes);
    assert_eq!(difference(&snapshot, &host.disk(options())), None);
    assert_eq!(difference(&snapshot, &copy(&host).disk(options())), None);
    host.calls();

    // This disk is so small that every block is among them.
    for block in 0..BLOCKS {
        let other = copy(&host);
        other.lock().content[block * BLOCK + 77] ^= 1;
        let other = other.disk(options());
        assert_eq!(difference(&snapshot, &other), Some((BLOCKS, 1)), "{block}");
    }
    let other = FakeHost::new(DIRECT);
    other.lock().content.fill(0x33);
    let found = difference(&snapshot, &other.disk(options()));
    assert_eq!(found, Some((BLOCKS, BLOCKS)));
    assert_eq!(other.calls(), []);
    assert_eq!(host.calls(), []);

    let error = check(&snapshot, &other.disk(options())).unwrap_err();
    let text = "the content of the disk is not the one with which the VM was saved: 32 of 32 \
                compared blocks differ";
    assert_eq!(error.to_string(), text);
}

/// Several VMs can share it, and it can be the wrong one all the same.
#[test]
fn a_read_only_disk_is_compared_too() {
    for discard in [false, true] {
        // The guest never sees DISCARD here, so every block has a certain content.
        check_read_only(DiskOptions {
            read_only: true,
            discard,
            ..options()
        });
    }
}

fn check_read_only(read_only: DiskOptions) {
    let host = FakeHost::new(DIRECT);
    let snapshot = saved_after(&host, read_only.clone(), &[]);
    assert_eq!(host.calls(), []);
    let [first, second] = [(); 2].map(|()| host.disk(read_only.clone()));
    let first = snapshot.restore(&first).unwrap();
    let second = snapshot.restore(&second).unwrap();
    drop((first, second));
    let other = copy(&host);
    other.lock().content[0] ^= 1;
    let found = difference(&snapshot, &other.disk(read_only));
    assert_eq!(found, Some((BLOCKS, 1)));
}

/// The host may return anything for a discarded block, even each time something else.
#[test]
fn a_discarded_block_is_not_compared() {
    let host = FakeHost::new(DIRECT);
    // The disk begins with blocks that are always compared, so this uses one behind them.
    let block = 25;
    let sector = block as u64 * 8;
    let discard = ranges(&[(sector, 8, 0)]);
    let write = (WRITE, sector, &[1; BLOCK][..]);
    let discard = (DISCARD, 0, &discard[..]);
    let other = |host: &Arc<FakeHost>| {
        let other = copy(host);
        other.lock().content[block * BLOCK..][..BLOCK].fill(0x99);
        other
    };
    // Without this one, nothing would be compared.
    let first = (WRITE, 0, &[1; BLOCK][..]);
    let snapshot = saved_after(&host, discarding(), &[first, write, discard]);
    let disk = other(&host).disk(discarding());
    assert_eq!(difference(&snapshot, &disk), None);
    // It has a certain content again.
    let snapshot = saved_after(&host, discarding(), &[write, discard, write]);
    let disk = other(&host).disk(discarding());
    assert!(difference(&snapshot, &disk).is_some());
}

/// The error does not tell what the host has done.
#[test]
fn a_block_whose_discard_has_failed_is_not_compared() {
    let block = 25;
    let sector = block as u64 * 8;
    for is_supported in [true, false] {
        let host = FakeHost::new(DIRECT);
        let (machine, devices) = machine(&[&host.disk(discarding())]);
        let mut driver = Driver::new(machine.first(), FLUSH_FEATURE);
        // The first one stays, so that there is something to compare.
        for sector in [0, sector] {
            driver.send(0, WRITE, sector, &[1; BLOCK]);
            assert_eq!(driver.result(), (OK, 1));
        }
        let status = if is_supported {
            host.lock().errors.push_back(Some(libc::EIO));
            IO_ERROR
        } else {
            host.lock().can_zero = false;
            UNSUPPORTED
        };
        driver.send(0, DISCARD, 0, &ranges(&[(sector, 8, 0)]));
        assert_eq!(driver.result(), (status, 1));
        drop(driver);
        let mut snapshot = save(machine, devices);
        assert_eq!(snapshot.disk().content.recent.len(), 1);
        let other = copy(&host);
        other.lock().content[block * BLOCK] ^= 1;
        let found = difference(&snapshot, &other.disk(discarding()));
        assert_eq!(found, None, "{is_supported}");
        other.lock().content[0] ^= 1;
        assert!(difference(&snapshot, &other.disk(discarding())).is_some());
    }
}

/// The rest of the write can still be discarded.
#[test]
fn a_write_that_fails_is_not_compared_after_a_discard() {
    let block = 25;
    let sector = block as u64 * 8;
    let place = ranges(&[(sector, 16, 0)]);
    let data = [1; 2 * BLOCK];
    for (kind, data, steps) in [
        // At once, and after the first block.
        (WRITE, &data[..], 0),
        (WRITE, &data, 1),
        (WRITE_ZEROES, &place, 0),
        (WRITE_ZEROES, &place, 2),
    ] {
        for discard in [true, false] {
            println!("{kind} {steps} {discard}");
            let host = FakeHost::new(DIRECT);
            {
                let mut medium = host.lock();
                medium.longest = BLOCK;
                medium.can_zero = steps == 0;
            }
            let options = DiskOptions {
                discard,
                ..options()
            };
            let (machine, devices) = machine(&[&host.disk(options.clone())]);
            let mut driver = Driver::new(machine.first(), FLUSH_FEATURE);
            // Before the failure, so that there is something to compare.
            driver.send(0, WRITE, 0, &[1; BLOCK]);
            assert_eq!(driver.result(), (OK, 1));
            {
                let mut medium = host.lock();
                medium.errors.extend(vec![None; steps]);
                medium.errors.push_back(Some(libc::EIO));
            }
            driver.send(0, kind, sector, data);
            assert_eq!(driver.result(), (IO_ERROR, 1));
            drop(driver);
            let mut snapshot = save(machine, devices);
            let content = snapshot.disk().content.clone();
            // Without DISCARD, every block has a certain content.
            assert_eq!(content.recent.len(), if discard { 1 } else { 2 });
            let other = copy(&host);
            other.lock().content[(block + 1) * BLOCK] ^= 1;
            let found = difference(&snapshot, &other.disk(options));
            assert_eq!(found.is_none(), discard);
        }
    }
}

/// The host can have lost the writes, and then the places are discarded again. That is also possible
/// for a write after the failure, and in a VM that was restored after it.
#[test]
fn nothing_is_compared_after_a_failed_flush_if_places_can_be_discarded() {
    for discard in [true, false] {
        println!("{discard}");
        let host = FakeHost::new(DIRECT);
        let options = DiskOptions {
            discard,
            ..options()
        };
        let (machine, devices) = machine(&[&host.disk(options.clone())]);
        let mut driver = Driver::new(machine.first(), FLUSH_FEATURE);
        driver.send(0, WRITE, 0, &[1; BLOCK]);
        assert_eq!(driver.result(), (OK, 1));
        host.lock().flush_errors.push_back(libc::EIO);
        driver.send(0, FLUSH, 0, &[]);
        assert_eq!(driver.result(), (IO_ERROR, 1));
        driver.send(0, WRITE, 25 * 8, &[1; BLOCK]);
        assert_eq!(driver.result(), (OK, 1));
        drop(driver);
        let mut first = save(machine, devices);
        let disk = host.disk(options.clone());
        let restored = first.restore(&disk).unwrap();
        restored.waiting.resume_for_test();
        let mut second = save(restored.machine, restored.devices);
        for snapshot in [&mut first, &mut second] {
            let content = &snapshot.disk().content;
            // Without DISCARD, a lost write leaves the content from before it.
            assert_eq!(content.recent.is_empty(), discard);
            assert_eq!(content.blocks.is_empty(), discard);
            assert!(!content.recorded().is_complete() || !discard);
        }
        if !discard {
            // The message names this reason too.
            let other = copy(&host);
            other.lock().content[0] ^= 1;
            let error = check(&second, &other.disk(options)).unwrap_err();
            let text = "1 of 32 compared blocks differ. A flush of this disk had failed before the \
                        save, so the host can also have lost what the VM had written";
            assert!(error.to_string().ends_with(text), "{error}");
        }
    }
}

/// Which of two requests the host does first is unknown, so the block can be discarded at the end.
#[test]
fn a_block_that_is_written_and_discarded_at_the_same_time_is_not_compared() {
    let sector = 25 * 8;
    let discard = ranges(&[(sector, 8, 0)]);
    let write = (WRITE, &[1; BLOCK][..]);
    let discard = (DISCARD, &discard[..]);
    let zeros = (WRITE_ZEROES, discard.1);
    // The first one waits in the host until the second one has ended.
    type Waits = fn(Call) -> bool;
    let cases: [(_, _, Waits); 4] = [
        (write, discard, |call| matches!(call, Call::Write(..))),
        (zeros, discard, |call| matches!(call, Call::Zero(..))),
        (discard, write, |call| matches!(call, Call::Discard(..))),
        (discard, zeros, |call| matches!(call, Call::Discard(..))),
    ];
    for (first, second, waits) in cases {
        let host = FakeHost::new(DIRECT);
        let _unblock = unblock_at_the_end(&host);
        let (machine, devices) = machine(&[&host.disk(discarding())]);
        let mut driver = Driver::new(machine.first(), FLUSH_FEATURE);
        host.block_only(waits);
        driver.send(0, first.0, sector, first.1);
        wait_until("the first request", || host.lock().blocked == 1);
        driver.send(1, second.0, sector, second.1);
        assert_eq!(driver.wait(), (1, OK, 1));
        host.unblock();
        assert_eq!(driver.wait(), (0, OK, 1));
        drop(driver);
        let content = save(machine, devices).disk().content.clone();
        assert_eq!(content.recent, [], "{} {}", first.0, second.0);
        assert_eq!(content.blocks, []);
    }
}

/// Nor are its neighbors a reason to compare it, or its place at the beginning of the disk.
#[test]
fn a_block_that_was_ever_discarded_is_not_compared() {
    let host = FakeHost::new(DIRECT);
    let all = ranges(&[(0, SECTORS as u32, 0)]);
    let write = |block: u64, sectors: usize| (WRITE, block * 8, &[1; BLOCK][..sectors * 512]);
    let requests = [
        (DISCARD, 0, &all[..]),
        write(24, 8),
        write(3, 8),
        write(9, 1),
    ];
    let mut snapshot = saved_after(&host, discarding(), &requests);
    let content = snapshot.disk().content.clone();
    let blocks: Vec<_> = content.blocks.iter().map(|b| b.block).collect();
    assert_eq!(blocks, [3, 24]);
    let other = copy(&host);
    for (n, byte) in other.lock().content.iter_mut().enumerate() {
        if ![3, 24].contains(&(n / BLOCK)) {
            *byte = 0x99;
        }
    }
    assert_eq!(difference(&snapshot, &other.disk(discarding())), None);
}

/// The guest gets zeros from then on, as if it had written them.
#[test]
fn zeros_are_a_write() {
    let host = FakeHost::new(DIRECT);
    let block = 25;
    let zeros = ranges(&[(block as u64 * 8, 8, 0)]);
    let snapshot = saved_after(&host, discarding(), &[(WRITE_ZEROES, 0, &zeros)]);
    assert_eq!(difference(&snapshot, &host.disk(discarding())), None);
    let other = copy(&host);
    other.lock().content[block * BLOCK] = 1;
    assert!(difference(&snapshot, &other.disk(discarding())).is_some());
}

/// Otherwise the first save after a restore or a reset would know nothing of the last writes.
#[test]
fn the_last_writes_are_remembered_after_restores_and_resets() {
    let host = FakeHost::new(DIRECT);
    let write: (u32, u64, &[u8]) = (WRITE, 200, &[1; 512]);
    let mut snapshot = saved_after(&host, options(), &[write, (FLUSH, 0, &[])]);
    let first = snapshot.disk().content.clone();
    assert_eq!(first.recent.len(), 1);
    assert_eq!(first.flushed.len(), 1);
    for _ in 0..5 {
        let disk = host.disk(options());
        let Restored {
            machine,
            devices,
            waiting,
        } = snapshot.restore(&disk).unwrap();
        waiting.resume_for_test();
        snapshot = save(machine, devices);
        assert_eq!(snapshot.disk().content, first);
        // Another VM with the same disk, as after a reset.
        let (machine, devices) = super::machine(&[&disk]);
        Driver::new(machine.first(), FLUSH_FEATURE);
        let mut after_reset = save(machine, devices);
        assert_eq!(after_reset.disk().content, first);
    }
}

/// The recorded blocks belong to the moment of the save, also if the VM goes on after it.
#[test]
fn each_save_records_the_content_again() {
    let host = FakeHost::new(DIRECT);
    let disk = host.disk(options());
    let (machine, mut devices) = machine(&[&disk]);
    let mut driver = Driver::new(machine.first(), FLUSH_FEATURE);
    for n in 1..5 {
        driver.send(0, WRITE, 0, &[n; 512]);
        assert_eq!(driver.result(), (OK, 1));
        let stopped = devices.stop(TIMEOUT).unwrap();
        stopped.flush(&Limit::new(TIMEOUT)).unwrap();
        let snapshot = Snapshot::of(&machine);
        assert_eq!(difference(&snapshot, &copy(&host).disk(options())), None);
        drop(stopped);
        // Nothing that is wrong now.
        driver.send(0, WRITE, 0, &[n + 100; 512]);
        assert_eq!(driver.result(), (OK, 1));
        let stopped = devices.stop(TIMEOUT).unwrap();
        assert_eq!(Snapshot::of(&machine).disk().content.blocks, []);
        drop(stopped);
        assert!(difference(&snapshot, &copy(&host).disk(options())).is_some());
    }
}

/// A block that cannot be read is no reason to give up the save, but the restore cannot say that
/// it is the same disk.
#[test]
fn read_errors_leave_a_block_out_of_a_save_and_end_a_restore() {
    let host = FakeHost::new(DIRECT);
    host.lock().bad_blocks = vec![5];
    let mut snapshot = saved_after(&host, options(), &[]);
    let content = snapshot.disk().content.recorded();
    let expected = RecordedContent {
        recorded: BLOCKS - 1,
        chosen: BLOCKS,
    };
    assert_eq!(content, expected);
    let incomplete = check(&snapshot, &host.disk(options())).unwrap();
    assert_eq!(incomplete.len(), 1);
    assert_eq!(
        (incomplete[0].slot, incomplete[0].content),
        (SLOT.into(), expected)
    );

    host.lock().bad_blocks = vec![6];
    let error = check(&snapshot, &host.disk(options())).unwrap_err();
    assert!(
        matches!(error, DeviceNotRestored::ContentNotRead(_)),
        "{error}"
    );

    // With nothing to compare, the operator learns it, and the VM continues.
    host.lock().bad_blocks = (0..BLOCKS as u64).collect();
    let snapshot = saved_after(&host, options(), &[]);
    let incomplete = check(&snapshot, &FakeHost::new(DIRECT).disk(options())).unwrap();
    assert_eq!(incomplete[0].content.recorded, 0);
}

/// The guest is stopped meanwhile.
#[test]
fn a_slow_disk_ends_the_recording_after_a_second() {
    let host = FakeHost::new(DIRECT);
    host.lock().content_delay = Duration::from_millis(600);
    // One read for the blocks at the beginning, and one for each of the others.
    let (machine, mut devices) = machine(&[&host.disk(options())]);
    let mut driver = Driver::new(machine.first(), FLUSH_FEATURE);
    for sector in [160, 176, 192] {
        driver.send(0, WRITE, sector, &[1; 512]);
        assert_eq!(driver.result(), (OK, 1));
    }
    let stopped = devices.stop(TIMEOUT).unwrap();
    stopped.flush(&Limit::new(TIMEOUT)).unwrap();
    let reads = host.lock().content_reads.clone();
    // Less on a busy host.
    assert!((1..=2).contains(&reads.len()), "{reads:?}");
    let last_write = 192 * 512;
    assert_eq!(reads[0], (last_write, 2 * BLOCK as u64));
    let snapshot = Snapshot::of(&machine);
    drop(stopped);
    host.lock().content_delay = Duration::ZERO;
    let incomplete = check(&snapshot, &copy(&host).disk(options())).unwrap();
    let content = incomplete[0].content;
    assert!(content.recorded >= 2 && content.recorded < content.chosen);
}

/// The content is no reason to miss the limit of a save.
#[test]
fn a_slow_disk_leaves_time_for_the_save() {
    let host = FakeHost::new(DIRECT);
    let (machine, mut devices) = machine(&[&host.disk(options())]);
    let mut driver = Driver::new(machine.first(), FLUSH_FEATURE);
    for sector in [160, 176, 192] {
        driver.send(0, WRITE, sector, &[1; 512]);
        assert_eq!(driver.result(), (OK, 1));
    }
    host.lock().content_delay = Duration::from_millis(800);
    let stopped = devices.stop(TIMEOUT).unwrap();
    // A second read would end too late.
    let limit = Limit::new(Duration::from_millis(1500));
    stopped.flush(&limit).unwrap();
    assert_eq!(host.lock().content_reads.len(), 1);
}

/// A read that does not return has the limit of the save. The VM goes on, and what the read finds
/// then belongs to no save.
#[test]
fn a_read_that_hangs_ends_a_save_and_not_the_vm() {
    let host = FakeHost::new(DIRECT);
    let _unblock = unblock_at_the_end(&host);
    let (machine, mut devices) = machine(&[&host.disk(options())]);
    let mut driver = Driver::new(machine.first(), FLUSH_FEATURE);
    host.lock().content_hangs = true;
    let stopped = devices.stop(TIMEOUT).unwrap();
    let limit = Limit::new(Duration::from_millis(20));
    assert!(stopped.flush(&limit).is_err());
    wait_until("the read", || !host.lock().content_reads.is_empty());
    drop(stopped);
    // Also the flushes of the guest.
    for (kind, data) in [(WRITE, &[7; 512][..]), (FLUSH, &[])] {
        driver.send(0, kind, 0, data);
        assert_eq!(driver.result(), (OK, 1));
    }
    host.unblock();
    let stopped = devices.stop(TIMEOUT).unwrap();
    assert_eq!(Snapshot::of(&machine).disk().content.blocks, []);
    stopped.flush(&Limit::new(TIMEOUT)).unwrap();
    let snapshot = Snapshot::of(&machine);
    drop(stopped);
    assert_eq!(difference(&snapshot, &host.disk(options())), None);
}

/// The data can come from anywhere, so no place in them may be behind the end of the disk.
#[test]
fn blocks_behind_the_end_are_refused() {
    use crate::virtio::{DiskContent, RecordedBlock, WrittenBlocks};
    type Change = fn(&mut DiskContent, u64);
    let host = FakeHost::new(DIRECT);
    let snapshot = saved_after(&host, options(), &[(WRITE, 0, &[1; 512]), (FLUSH, 0, &[])]);
    let changes: [Change; 3] = [
        |c, last| c.recent[0].last = last,
        |c, last| {
            c.flushed[0] = WrittenBlocks { first: last, last };
        },
        |c, block| {
            c.blocks[0] = RecordedBlock { block, checksum: 0 };
        },
    ];
    for change in changes {
        for (block, is_possible) in [
            (BLOCKS as u64 - 1, true),
            (BLOCKS as u64, false),
            (u64::MAX, false),
        ] {
            let mut changed = snapshot.clone();
            change(&mut changed.disk().content, block);
            let error = check(&changed, &host.disk(options())).err();
            let is_refused = error.is_some_and(|e| e.to_string().contains("the place of a block"));
            assert_eq!(is_refused, !is_possible, "{block}");
        }
    }
}

/// Requests of a restored VM reach the disk as before.
#[test]
fn a_disk_that_was_compared_works() {
    let host = FakeHost::new(DIRECT);
    let (machine, devices) = machine(&[&host.disk(options())]);
    let queue = Driver::new(machine.first(), FLUSH_FEATURE).queue;
    let snapshot = save(machine, devices);
    let Restored {
        machine, waiting, ..
    } = snapshot.restore(&host.disk(options())).unwrap();
    waiting.resume_for_test();
    let mut driver = moved(queue, &machine);
    driver.send(0, WRITE, 3, &[9; 512]);
    assert_eq!(driver.wait(), (0, OK, 1));
    assert_eq!(host.content()[3 * 512..][..512], [9; 512]);
}

/// How much longer the VM stops for a save, and how long a restore compares. For D-46. The file is
/// next to the test program.
#[test]
#[ignore = "only measures"]
fn time_to_record_and_compare() {
    const SIZE: u64 = 2 << 30;
    let program = std::env::current_exe().unwrap();
    let mut open = File::options();
    open.read(true).write(true).custom_flags(libc::O_TMPFILE);
    let file = open.open(program.parent().unwrap()).unwrap();
    for mib in 0..SIZE >> 20 {
        file.write_all_at(&vec![mib as u8 | 1; 1 << 20], mib << 20)
            .unwrap();
    }
    file.sync_all().unwrap();
    open.custom_flags(libc::O_DIRECT);
    let path = format!("/proc/self/fd/{}", file.as_raw_fd());
    let new_disk = || Disk::new(open.open(&path).unwrap().into(), options()).unwrap();
    // The writes are far from each other, so nothing can be read together.
    for writes in [0, 300] {
        let mut times = Vec::new();
        let mut blocks = 0;
        for seed in 1..=21 {
            let disk = new_disk();
            let (machine, mut devices) = machine(&[&disk]);
            let mut driver = Driver::new(machine.first(), FLUSH_FEATURE);
            let mut random = Random(seed);
            for n in 0..writes {
                let sector = random.within(0..SIZE / 4096) * 8;
                driver.send(0, WRITE, sector, &[seed as u8; BLOCK]);
                assert_eq!(driver.result(), (OK, 1));
                if n % 30 == 0 || n == writes - 1 {
                    driver.send(0, FLUSH, 0, &[]);
                    assert_eq!(driver.result(), (OK, 1));
                }
            }
            drop(driver);
            let stopped = devices.stop(TIMEOUT).unwrap();
            let start = Instant::now();
            stopped.flush(&Limit::new(TIMEOUT)).unwrap();
            let save = start.elapsed();
            let mut snapshot = Snapshot::of(&machine);
            machine.end();
            drop(stopped);
            let disk = new_disk();
            let start = Instant::now();
            let restored = snapshot.restore(&disk).unwrap();
            times.push((save, start.elapsed()));
            drop(restored);
            blocks = snapshot.disk().content.blocks.len();
        }
        let mut save: Vec<_> = times.iter().map(|t| t.0).collect();
        let mut restore: Vec<_> = times.iter().map(|t| t.1).collect();
        save.sort();
        restore.sort();
        println!(
            "{writes} writes, {blocks} blocks: save {:?} ({:?} to {:?}), restore {:?} ({:?} to \
             {:?})",
            save[10], save[0], save[20], restore[10], restore[0], restore[20],
        );
    }
}
