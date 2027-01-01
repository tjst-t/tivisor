//! A disk that is saved and continues in another VM (S-J3, S-J5, S-Q9).

use super::super::super::blk::DiskState as SavedDisk;
use super::*;
use crate::device_state::InvalidState;
use crate::devices::StoppedDevices;
use crate::pci::{DeviceNotRestored, DeviceState};

/// The RAM with the buffers of a [`Driver`], which [`Saved`] does not have.
const BUFFERS: u64 = 0x20_0000;

/// What is left of a VM with one disk.
#[derive(Clone)]
pub(super) struct Snapshot {
    saved: Saved,
    buffers: Vec<u8>,
}

impl Snapshot {
    /// The devices must be stopped.
    pub(super) fn of(machine: &Machine) -> Self {
        let mut buffers = vec![0; usize::from(Driver::COUNT) * 0x8000];
        machine.memory.read(BUFFERS, &mut buffers).unwrap();
        Self {
            saved: Saved::of(machine),
            buffers,
        }
    }

    fn device(&mut self) -> &mut VirtioState {
        let function = self.saved.pci.functions.last_mut().unwrap();
        match &mut function.device {
            DeviceState::Virtio(state) => state,
            other => panic!("{other:?}"),
        }
    }

    pub(super) fn disk(&mut self) -> &mut SavedDisk {
        match &mut self.device().backend {
            BackendState::Disk(state) => state,
            other => panic!("{other:?}"),
        }
    }

    pub(super) fn restore(&self, disk: &Disk) -> Result<Restored, PciNotRestored> {
        let disk = disk.clone();
        let build: Build = Box::new(move |host| {
            disk.connect(|description, create| VirtioPci::new(host, description, create))
        });
        let (machine, devices, waiting) = Machine::build_from([build], Some(&self.saved))?;
        machine.memory.write(BUFFERS, &self.buffers).unwrap();
        Ok(Restored {
            machine,
            devices,
            waiting: waiting.unwrap(),
        })
    }

    #[track_caller]
    fn error(&self, disk: &Disk) -> DeviceNotRestored {
        match self.restore(disk).map(|_| ()) {
            Err(PciNotRestored::Device {
                slot: PCI_SLOT,
                error,
            }) => error,
            other => panic!("{other:?}"),
        }
    }
}

/// A new VM whose disk waits.
pub(super) struct Restored {
    pub(super) machine: Machine,
    pub(super) devices: Devices,
    pub(super) waiting: RestoredDevices,
}

fn save(machine: Machine, mut devices: Devices) -> Snapshot {
    let stopped = devices.stop(TIMEOUT).unwrap();
    let snapshot = Snapshot::of(&machine);
    machine.end();
    drop(stopped);
    snapshot
}

pub(super) fn moved(queue: DriverQueue, machine: &Machine) -> Driver<'_> {
    Driver {
        device: machine.first(),
        queue: queue.moved(machine),
    }
}

/// Stops the devices while the host works on requests. `end` lets these end.
fn stop_during_io(machine: &Machine, devices: &mut Devices, end: impl FnOnce()) -> StoppedDevices {
    std::thread::scope(|scope| {
        let stop = scope.spawn(|| devices.stop(TIMEOUT).unwrap());
        wait_until("the wait for the I/O", || {
            machine.functions[0].io_for_test().wants_end()
        });
        end();
        stop.join().unwrap()
    })
}

fn writes(calls: &[Call]) -> Vec<u64> {
    let positions = calls.iter().filter_map(|call| match call {
        Call::Write(position, _) => Some(*position),
        _ => None,
    });
    let mut positions: Vec<_> = positions.collect();
    positions.sort_unstable();
    positions
}

/// The numbers of threads before and after a move. They do not have to be the same.
fn moves() -> [(usize, usize); 4] {
    let [fewest, most] = THREAD_COUNTS;
    [
        (fewest, fewest),
        (fewest, most),
        (most, fewest),
        (most, most),
    ]
}

/// More requests than threads go back to the queue, because they wait for a flush. The saved data
/// have all of them, whatever the number of threads is.
#[test]
fn any_number_of_threads_continues_with_the_requests_that_went_back() {
    const COUNT: u16 = Driver::COUNT - 1;
    for (threads, others) in moves() {
        let host = FakeHost::new(DIRECT);
        let _unblock = unblock_at_the_end(&host);
        let (machine, mut devices) = machine(&[&host.disk(options_with(threads))]);
        // Without flushes, each write needs one.
        let mut driver = Driver::new(machine.first(), 0);
        host.block_flushes();
        for n in 0..COUNT {
            driver.send(n, WRITE, n.into(), &[n as u8 + 1; 512]);
        }
        wait_until("the writes", || {
            writes(&host.lock().calls).len() == usize::from(COUNT)
        });
        // Those that wait need no thread, so this has one again.
        driver.receive(COUNT, READ, 0, 512);
        assert_eq!(driver.wait(), (COUNT, OK, 513));
        // One that came only after the first flush would get its own.
        wait_until("the writes that need the next flush", || {
            machine.functions[0].waiting_for_flush_for_test() == usize::from(COUNT) - 1
        });
        let queue = driver.queue;
        let stopped = stop_during_io(&machine, &mut devices, || host.unblock());
        // The first flush was for one of them.
        assert_eq!(queue.used_index(), 2);
        let mut snapshot = Snapshot::of(&machine);
        let ring = snapshot.device().rings[0].clone().unwrap();
        assert_eq!(ring.put_back.len(), usize::from(COUNT) - 1);
        machine.end();
        drop(stopped);
        host.calls();

        let Restored {
            machine, waiting, ..
        } = snapshot.restore(&host.disk(options_with(others))).unwrap();
        waiting.resume_for_test();
        let mut driver = moved(queue, &machine);
        let mut ends: Vec<_> = (0..COUNT).map(|_| driver.wait()).collect();
        ends.sort_unstable();
        let expected: Vec<_> = (0..COUNT).map(|n| (n, OK, 1)).collect();
        assert_eq!(ends, expected);
        assert_eq!(writes(&host.calls()).len(), usize::from(COUNT) - 1);
        for n in 0..COUNT {
            let place = usize::from(n) * 512;
            assert_eq!(host.durable()[place..][..512], [n as u8 + 1; 512]);
        }
    }
}

/// More writes than threads. Those that the host has end before the save, and the others begin in
/// the new VM. Each reaches the disk once.
#[test]
fn a_save_during_writes_loses_and_repeats_none() {
    for (threads, others) in moves() {
        let count = threads as u16 + 12;
        let host = FakeHost::new(DIRECT);
        let _unblock = unblock_at_the_end(&host);
        let (machine, mut devices) = machine(&[&host.disk(options_with(threads))]);
        let mut driver = Driver::new(machine.first(), FLUSH_FEATURE);
        host.block();
        for n in 0..count {
            driver.send(n, WRITE, u64::from(n), &[n as u8 + 1; 512]);
        }
        wait_until("the writes", || host.lock().blocked == threads);
        let queue = driver.queue;
        let stopped = stop_during_io(&machine, &mut devices, || host.unblock());
        let first = writes(&host.calls());
        assert_eq!(first.len(), threads);
        let snapshot = Snapshot::of(&machine);
        machine.end();
        drop(stopped);

        let Restored {
            machine, waiting, ..
        } = snapshot.restore(&host.disk(options_with(others))).unwrap();
        std::thread::sleep(WATCH);
        assert_eq!(host.calls(), [], "the disk has not waited");
        waiting.resume_for_test();
        let mut driver = moved(queue, &machine);
        let mut ends: Vec<_> = (0..count).map(|_| driver.wait()).collect();
        ends.sort_unstable();
        let expected: Vec<_> = (0..count).map(|n| (n, OK, 1)).collect();
        assert_eq!(ends, expected);
        let all = [first, writes(&host.calls())].concat();
        let mut sorted = all.clone();
        sorted.sort_unstable();
        let expected: Vec<_> = (0..count).map(|n| u64::from(n) * 512).collect();
        assert_eq!(sorted, expected, "{all:?}");
        for n in 0..count {
            let place = usize::from(n) * 512;
            assert_eq!(host.content()[place..][..512], [n as u8 + 1; 512]);
        }
    }
}

/// A write has failed, and the disk tries it again. It is so long that a stop can interrupt it. Then it
/// is not known in the old VM whether it works, but it is in the saved data, so nothing is lost.
#[test]
fn a_save_during_another_attempt_has_the_write() {
    const LEN: usize = 8 << 20;
    const DATA: u64 = 16 << 20;
    let host = FakeHost::new(DIRECT);
    let _unblock = unblock_at_the_end(&host);
    host.lock().content.resize(LEN, 0);
    let make_disk = || {
        let options = DiskOptions {
            write_errors: WriteErrors::Pause,
            ..options()
        };
        let file = File::open("/dev/null").unwrap().into();
        let storage = Arc::clone(&host) as _;
        Disk::with_storage(file, storage, LEN as u64, DIRECT, options).unwrap()
    };
    let data: Vec<_> = (0..LEN).map(|i| (i / 512 + i + 1) as u8).collect();
    let (machine, mut devices) = machine(&[&make_disk()]);
    machine.memory.write(DATA, &data).unwrap();
    let mut driver = Driver::new(machine.first(), FLUSH_FEATURE);
    host.lock().full = true;
    driver.write_header(0, WRITE, 0);
    let parts = [
        (Driver::header(0), 16, false),
        (DATA, LEN as u64, false),
        (Driver::status_at(0), 1, true),
    ];
    driver.offer(0, &parts);
    driver.device.notify(0);
    wait_until("the failure", || !machine.pausing.slots().is_empty());
    host.lock().full = false;
    host.block();
    machine.functions[0].retry_failed_io();
    wait_until("the other attempt", || host.lock().blocked == 1);
    host.calls();
    let queue = driver.queue;
    let stopped = stop_during_io(&machine, &mut devices, || host.unblock());
    assert_eq!(host.calls().len(), 1, "the write has ended");
    assert!(host.content() != data);
    assert_eq!(machine.pausing.failed_writes().unknown, [PCI_SLOT]);
    let snapshot = Snapshot::of(&machine);
    machine.end();
    drop(stopped);

    let Restored {
        machine, waiting, ..
    } = snapshot.restore(&make_disk()).unwrap();
    machine.memory.write(DATA, &data).unwrap();
    waiting.resume_for_test();
    assert_eq!(moved(queue, &machine).wait(), (0, OK, 1));
    assert!(host.content() == data);
    assert_eq!(machine.pausing.failed_writes(), FailedWrites::default());
}

/// The guest cannot flush, so it relies on it that every write that has ended is durable. The new
/// VM knows that from the saved features.
#[test]
fn writes_of_a_guest_without_flushes_are_durable_after_a_restore() {
    for (threads, others) in moves() {
        let count = threads as u16 + 12;
        let host = FakeHost::new(DIRECT);
        let _unblock = unblock_at_the_end(&host);
        let (machine, mut devices) = machine(&[&host.disk(options_with(threads))]);
        let mut driver = Driver::new(machine.first(), 0);
        host.block();
        for n in 0..count {
            driver.send(n, WRITE, u64::from(n), &[n as u8 + 1; 512]);
        }
        wait_until("the writes", || host.lock().blocked == threads);
        let queue = driver.queue;
        let stopped = stop_during_io(&machine, &mut devices, || host.unblock());
        let snapshot = Snapshot::of(&machine);
        machine.end();
        drop(stopped);

        let Restored {
            machine, waiting, ..
        } = snapshot.restore(&host.disk(options_with(others))).unwrap();
        waiting.resume_for_test();
        let mut driver = moved(queue, &machine);
        let check = |driver: &mut Driver| {
            let (n, status, _) = driver.wait();
            assert_eq!(status, OK);
            let place = usize::from(n) * 512;
            assert_eq!(host.durable()[place..][..512], [n as u8 + 1; 512], "{n}");
        };
        // Those that are left.
        (0..count).for_each(|_| check(&mut driver));
        // New ones.
        for n in count..count + 3 {
            driver.send(n, WRITE, u64::from(n), &[n as u8 + 1; 512]);
            check(&mut driver);
        }
    }
}

/// The guest forbids access to RAM while the host has requests, so it cannot get the results
/// before the save. A success, an error, data that went through a buffer, and flushes.
#[test]
fn results_without_the_bus_master_bit_come_after_a_restore() {
    fn fails(call: Call) -> bool {
        call == Call::Write(8 * 512, 512)
    }
    let host = FakeHost::new(DIRECT);
    let _unblock = unblock_at_the_end(&host);
    let (machine, mut devices) = machine(&[&host.disk(options())]);
    let mut driver = Driver::new(machine.first(), FLUSH_FEATURE);
    driver.device.messages();
    host.block();
    driver.send(0, WRITE, 8, &[8; 512]);
    driver.send(1, WRITE, 9, &[9; 512]);
    driver.receive(2, READ, 3, 512);
    // The host cannot write to this address.
    let place = Driver::data(3) + 1;
    driver.queue.memory.guest_write(place, &[0x55; 512]);
    driver.write_header(3, READ, 4);
    let (header, status) = (Driver::header(3), Driver::status_at(3));
    driver.offer(
        3,
        &[(header, 16, false), (place, 512, true), (status, 1, true)],
    );
    driver.send(4, FLUSH, 0, &[]);
    driver.send(5, FLUSH, 0, &[]);
    // The second flush waits for the first one, unless both share it.
    wait_until("the requests", || host.lock().blocked == 5);
    std::thread::scope(|scope| {
        let forbid = scope.spawn(|| machine.first().config_write(COMMAND, MEMORY));
        machine.first().wait_for_stop_during_io();
        host.lock().errors.push_back(Some(libc::EIO));
        host.block_only(|call| !fails(call));
        wait_until("the error", || host.lock().calls.iter().any(|&c| fails(c)));
        host.unblock();
        forbid.join().unwrap();
    });
    assert_eq!(driver.queue.used_index(), 0);
    let queue = driver.queue;
    let stopped = devices.stop(TIMEOUT).unwrap();
    let mut snapshot = Snapshot::of(&machine);
    machine.end();
    drop(stopped);
    let ring = snapshot.device().rings[0].clone().unwrap();
    assert!(ring.ended.len() >= 5, "{ring:?}");
    // The second flush has shared the first one, was put back, or has just ended too.
    let calls = host.calls().len();
    assert!((5..=ring.ended.len()).contains(&calls), "{calls} {ring:?}");

    let Restored {
        machine,
        mut devices,
        waiting,
    } = snapshot.restore(&host.disk(options())).unwrap();
    waiting.resume_for_test();
    let mut driver = moved(queue, &machine);
    std::thread::sleep(WATCH);
    assert_eq!(driver.queue.used_index(), 0);
    assert_eq!(driver.device.messages(), []);
    // Another stop writes no results either, and keeps them for the next save.
    let stopped = devices.stop(TIMEOUT).unwrap();
    assert_eq!(driver.queue.used_index(), 0);
    let again = Snapshot::of(&machine).device().rings[0].clone();
    assert_eq!(again, Some(ring.clone()));
    drop(stopped);
    driver.device.enable_pci();
    let mut ends: Vec<_> = (0..6).map(|_| driver.wait()).collect();
    ends.sort_unstable();
    let write = |n, status| (n, status, 1);
    let read = |n| (n, OK, 513);
    assert_eq!(
        ends,
        [
            write(0, IO_ERROR),
            write(1, OK),
            read(2),
            read(3),
            write(4, OK),
            write(5, OK)
        ]
    );
    let content = host.content();
    assert_eq!(driver.content(2, 512), content[3 * 512..][..512]);
    assert_eq!(driver.content(3, 513)[1..], content[4 * 512..][..512]);
    assert_eq!(content[9 * 512..][..512], [9; 512]);
    // Nothing is repeated, except for a flush that has not begun.
    let calls = host.calls();
    assert_eq!(calls.len(), 6 - ring.ended.len());
    assert!(calls.iter().all(|&call| call == Call::Flush), "{calls:?}");
}

/// The disk of the new host has no error, but what was lost stays lost.
#[test]
fn a_failed_flush_stays_failed_after_a_restore() {
    let host = FakeHost::new(DIRECT);
    let disk = host.disk(options());
    let (machine, devices) = machine(&[&disk]);
    let mut driver = Driver::new(machine.first(), FLUSH_FEATURE);
    host.lock().flush_errors.push_back(libc::ENOSPC);
    driver.send(0, FLUSH, 0, &[]);
    assert_eq!(driver.result(), (IO_ERROR, 1));
    let queue = driver.queue;
    let mut snapshot = save(machine, devices);
    assert_eq!(snapshot.disk().flush_error, Some(libc::ENOSPC as u32));
    let error = io::Error::from_raw_os_error(libc::ENOSPC).to_string();
    let event = Event::DiskError {
        slot: SLOT.into(),
        error: format!("an earlier flush of the disk has failed: {error}"),
    };

    host.calls();
    let disk = host.disk(options());
    assert_eq!(disk.flush_error(), None);
    let Restored {
        machine,
        devices,
        waiting,
    } = snapshot.restore(&disk).unwrap();
    assert_eq!(disk.flush_error(), Some(&*error));
    // The operator of this host learns it before the guest does anything.
    assert_eq!(machine.next_event(), event);
    waiting.resume_for_test();
    let mut driver = moved(queue, &machine);
    driver.send(1, FLUSH, 0, &[]);
    assert_eq!(driver.wait(), (1, IO_ERROR, 1));
    driver.send(2, WRITE, 0, &[2; 512]);
    assert_eq!(driver.wait(), (2, OK, 1));
    assert_eq!(host.calls(), [Call::Write(0, 512)]);

    // Neither a reset of the device nor one of the VM ends it.
    driver.device.reset();
    let mut driver = Driver::new(machine.first(), 0);
    driver.send(0, WRITE, 0, &[3; 512]);
    assert_eq!(driver.result(), (IO_ERROR, 1));
    let again = save(machine, devices);
    // Only the last write is another one.
    let mut last = again.clone();
    last.disk().content = snapshot.disk().content.clone();
    assert_eq!(last.disk(), snapshot.disk());
    let (machine, _) = self::machine(&[&disk]);
    let mut driver = Driver::new(machine.first(), FLUSH_FEATURE);
    driver.send(0, FLUSH, 0, &[]);
    assert_eq!(driver.result(), (IO_ERROR, 1));
    assert_eq!(host.calls(), []);
    machine.end();

    // A second restore has it too, and a VM without it does not remove it.
    let third = host.disk(options());
    again.restore(&third).unwrap();
    snapshot.disk().flush_error = None;
    snapshot.restore(&third).unwrap();
    assert_eq!(third.flush_error(), Some(&*error));
}

/// The guest never asks again for what it knows. The error comes before the new VM does anything,
/// and the old one continues with the same disk.
#[test]
fn another_disk_is_refused() {
    type Change = fn(&mut DiskOptions);
    let host = FakeHost::new(DIRECT);
    let _unblock = unblock_at_the_end(&host);
    let original = DiskOptions {
        id: "disk 1".to_owned(),
        discard: true,
        ..options()
    };
    let io_threads = original.io_threads;
    let (machine, mut devices) = machine(&[&host.disk(original.clone())]);
    let mut driver = Driver::new(machine.first(), FLUSH_FEATURE);
    host.block();
    for n in 0..12 {
        driver.send(n, WRITE, u64::from(n), &[7; 512]);
    }
    wait_until("the writes", || host.lock().blocked == io_threads);
    let stopped = stop_during_io(&machine, &mut devices, || host.unblock());
    let snapshot = Snapshot::of(&machine);
    host.calls();

    let size = SECTORS * 512;
    let bytes = |bytes: u64| format!("{bytes} bytes");
    let check = |disk: &Disk, name: &str, saved: &str, new: &str| {
        let error = snapshot.error(disk);
        let expected = DeviceNotRestored::Differs {
            device: "disk",
            property: match &error {
                DeviceNotRestored::Differs { property, .. } => *property,
                other => panic!("{name}: {other}"),
            },
            saved: saved.to_owned(),
            new: new.to_owned(),
        };
        assert_eq!(error, expected);
        let text = error.to_string();
        assert!(text.starts_with(&format!("{name} of the disk differs: ")));
        assert!(text.contains(saved) && text.contains(new), "{text}");
    };
    for new in [size + 512, size - 512] {
        let file = File::open("/dev/null").unwrap().into();
        let storage = Arc::clone(&host) as _;
        let disk = Disk::with_storage(file, storage, new, DIRECT, original.clone()).unwrap();
        check(&disk, "the size", &bytes(size), &bytes(new));
    }
    let cases: [(&str, &str, &str, Change); 7] = [
        ("the logical block", "512 bytes", "4096 bytes", |o| {
            o.logical_block = 4096;
        }),
        ("the physical block", "8 logical", "16 logical", |o| {
            o.physical_block = 8192;
        }),
        ("the optimal length of I/O", "0 logical", "8 logical", |o| {
            o.optimal_io = 4096;
        }),
        ("the access", "writable", "read-only", |o| {
            o.read_only = true;
        }),
        ("the option for DISCARD", "enabled", "disabled", |o| {
            o.discard = false;
        }),
        ("the identifier", "\"disk 1\"", "\"disk 2\"", |o| {
            o.id = "disk 2".to_owned();
        }),
        ("the identifier", "\"disk 1\"", "\"\"", |o| o.id.clear()),
    ];
    for (name, saved, new, change) in cases {
        let mut options = original.clone();
        change(&mut options);
        let DeviceNotRestored::Differs {
            property,
            saved: found,
            new: disk,
            ..
        } = snapshot.error(&host.disk(options))
        else {
            panic!("{name}");
        };
        assert_eq!(property.to_string(), name);
        assert!(found.starts_with(saved), "{name}: {found}");
        assert!(disk.starts_with(new), "{name}: {disk}");
    }
    // This one would be possible, but it is given up.
    let given_up = snapshot.restore(&host.disk(original.clone())).unwrap();
    std::thread::sleep(WATCH);
    let Restored {
        machine: new,
        waiting,
        ..
    } = given_up;
    drop(waiting);
    new.end();
    assert_eq!(host.calls(), [], "a restore has used the disk");

    // What only the host needs can be different, and so can the reaction to errors.
    let other = FakeHost::new(Alignment {
        memory: 64,
        offset: 256,
    });
    let options = DiskOptions {
        write_errors: WriteErrors::Wait,
        io_threads: 64,
        ..original
    };
    drop(snapshot.restore(&other.disk(options)).unwrap());

    drop(stopped);
    for _ in 0..12 {
        let (_, status, _) = driver.wait();
        assert_eq!(status, OK);
    }
    assert_eq!(writes(&host.calls()).len(), 12 - io_threads);
}

/// The other direction of the last test, for what the features show.
#[test]
fn a_read_only_disk_stays_read_only() {
    let host = FakeHost::new(DIRECT);
    let read_only = DiskOptions {
        read_only: true,
        ..options()
    };
    let (machine, devices) = machine(&[&host.disk(read_only.clone())]);
    Driver::new(machine.first(), FLUSH_FEATURE);
    let mut snapshot = save(machine, devices);
    let error = snapshot.error(&host.disk(options()));
    let text = "the access of the disk differs: it was read-only when the VM was saved, and is \
                writable now";
    assert_eq!(error.to_string(), text);
    snapshot.restore(&host.disk(read_only.clone())).unwrap();
    // Nobody has written to it.
    snapshot.disk().flush_error = Some(5);
    let error = snapshot.error(&host.disk(read_only));
    let item = "the error of a flush";
    let expected = InvalidState {
        device: "disk",
        item,
    };
    assert_eq!(error, DeviceNotRestored::Invalid(expected));
}

/// Data from anywhere, with values that no disk has.
#[test]
fn impossible_states_of_a_disk_are_errors() {
    type Change = fn(&mut Snapshot);
    let host = FakeHost::new(DIRECT);
    let (machine, devices) = machine(&[&host.disk(options())]);
    Driver::new(machine.first(), FLUSH_FEATURE);
    let snapshot = save(machine, devices);
    let config = "the device configuration";
    let cases: [(&str, Change); 9] = [
        ("the error of a flush", |s| s.disk().flush_error = Some(0)),
        ("the error of a flush", |s| {
            s.disk().flush_error = Some(4096)
        }),
        ("the error of a flush", |s| {
            s.disk().flush_error = Some(u32::MAX)
        }),
        // The limit for segments, the queues, and the limit for zeros.
        (config, |s| s.device().registers.config[12] += 1),
        (config, |s| s.device().registers.config[34] = 2),
        (config, |s| s.device().registers.config[51] = 0xff),
        // No feature allows this.
        (config, |s| s.device().registers.config[32] = 1),
        (config, |s| s.device().registers.config.push(0)),
        ("the size of the device configuration", |s| {
            s.device().registers.config.truncate(31);
        }),
    ];
    for (number, (item, change)) in cases.into_iter().enumerate() {
        let mut wrong = snapshot.clone();
        change(&mut wrong);
        let expected = InvalidState {
            device: "disk",
            item,
        };
        let error = wrong.error(&host.disk(options()));
        assert_eq!(error, DeviceNotRestored::Invalid(expected), "{number}");
    }
    let mut wrong = snapshot.clone();
    wrong.device().registers.config[..8].fill(0xff);
    let error = wrong.error(&host.disk(options())).to_string();
    assert!(error.starts_with("the size of the disk differs"), "{error}");
    wrong = snapshot.clone();
    wrong.disk().id = b"\0\xff\n".to_vec();
    let error = wrong.error(&host.disk(options())).to_string();
    assert!(error.contains(r#"was "\x00\xff\n" when"#), "{error}");

    // The state of another kind of device, in both directions.
    let mut wrong = snapshot.clone();
    wrong.device().backend = BackendState::Empty;
    let error = wrong.error(&host.disk(options()));
    assert_eq!(error, DeviceNotRestored::OtherKind);
    let (machine, mut devices) = Machine::with_devices([rng()]);
    let _stopped = devices.stop(TIMEOUT).unwrap();
    let mut saved = Snapshot::of(&machine);
    saved.device().backend = snapshot.clone().device().backend.clone();
    let (description, create) = rng();
    let build: Build = Box::new(move |host| VirtioPci::new(host, &description, create));
    let result = Machine::build_from([build], Some(&saved.saved)).map(|_| ());
    let error = DeviceNotRestored::OtherKind;
    assert_eq!(
        result,
        Err(PciNotRestored::Device {
            slot: SLOT.into(),
            error
        })
    );
    assert_eq!(host.calls(), []);
}

/// The operator enlarges the disk after the VM has stopped for the save. The guest learns it in
/// the new VM.
#[test]
fn a_disk_can_grow_during_a_save() {
    let host = FakeHost::new(DIRECT);
    let disk = host.disk(options());
    let (machine, mut devices) = machine(&[&disk]);
    let driver = Driver::new(machine.first(), FLUSH_FEATURE);
    let size = (SECTORS + 8) * 512;
    let read_generation = |device: Device| device.read8(common::GENERATION);
    let generation = read_generation(driver.device);
    let queue = driver.queue;
    let stopped = devices.stop(TIMEOUT).unwrap();
    host.lock().content.resize(size as usize, 7);
    disk.set_size(size).unwrap();
    let snapshot = Snapshot::of(&machine);
    machine.end();
    drop(stopped);

    let error = snapshot.error(&host.disk(options()));
    let text = error.to_string();
    assert!(text.contains(&format!("was {size} bytes")), "{text}");

    let mut snapshot = snapshot;
    // Also after a second save, before the device has continued.
    for _ in 0..2 {
        assert!(snapshot.device().config_changed);
        let new = host.disk(options());
        new.set_size(size).unwrap();
        let Restored {
            machine, waiting, ..
        } = snapshot.restore(&new).unwrap();
        let again = Snapshot::of(&machine);
        assert!(again.saved == snapshot.saved);
        snapshot = again;
        drop(waiting);
        machine.end();
    }
    let new = host.disk(options());
    new.set_size(size).unwrap();
    let Restored {
        machine,
        waiting,
        mut devices,
    } = snapshot.restore(&new).unwrap();
    let mut driver = moved(queue, &machine);
    assert_eq!(driver.device.messages(), []);
    waiting.resume_for_test();
    let mut messages = driver.device.messages();
    messages.sort_unstable();
    assert_eq!(messages, [0x40, 0x41]);
    assert_ne!(read_generation(driver.device), generation);
    let capacity = driver.device.read32(pci::CONFIG);
    assert_eq!(u64::from(capacity), SECTORS + 8);
    driver.receive(0, READ, SECTORS, 512);
    assert_eq!(driver.result(), (OK, 513));
    assert_eq!(driver.content(0, 512), [7; 512]);
    // Only once.
    let _stopped = devices.stop(TIMEOUT).unwrap();
    assert!(!Snapshot::of(&machine).device().config_changed);
}

/// The guest writes, reads and flushes all the time, and sometimes forbids access to its RAM.
#[test]
fn the_content_is_the_same_after_100_moves() {
    const COUNT: u16 = 32;
    /// Each request has a part of the disk for itself.
    const PART: usize = SECTORS as usize / COUNT as usize;
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Sent {
        Write(u8),
        Read,
        Flush,
    }
    let host = FakeHost::new(DIRECT);
    let random = &mut Random(81);
    let mut model = host.content();
    let (mut machine, mut devices) = machine(&[&host.disk(options())]);
    let mut queue = Driver::new(machine.first(), FLUSH_FEATURE).queue;
    let mut sent = [None; COUNT as usize];
    let mut left = [0; 3];
    let end = |driver: &mut Driver, sent: &mut [Option<Sent>], model: &mut [u8]| {
        let (n, status, len) = driver.wait();
        let place = usize::from(n) * PART * 512..(usize::from(n) + 1) * PART * 512;
        let request = sent[usize::from(n)].take();
        let expected = match request.expect("each request ends once") {
            Sent::Write(value) => {
                model[place].fill(value);
                1
            }
            Sent::Read => {
                assert_eq!(driver.content(n, PART * 512), model[place]);
                PART as u32 * 512 + 1
            }
            Sent::Flush => 1,
        };
        assert_eq!((status, len), (OK, expected));
    };
    let _unblock = unblock_at_the_end(&host);
    // Whether the host has a request, while it lets none end.
    let is_busy = |host: &FakeHost, driver: &Driver, sent: &[Option<Sent>]| {
        let sent = sent.iter().flatten().count();
        let mut is_busy = false;
        wait_until("a request", || {
            is_busy = host.lock().blocked > 0;
            let ended = driver
                .queue
                .used_index()
                .wrapping_sub(driver.queue.next_used);
            is_busy || usize::from(ended) == sent
        });
        is_busy
    };
    let forbid = |machine: &Machine, host: &FakeHost, is_busy: bool| {
        if !is_busy {
            host.unblock();
            machine.first().config_write(COMMAND, MEMORY);
            return;
        }
        std::thread::scope(|scope| {
            scope.spawn(|| machine.first().config_write(COMMAND, MEMORY));
            machine.first().wait_for_stop_during_io();
            host.unblock();
        });
    };
    for round in 0..100 {
        let mut driver = moved(queue, &machine);
        let forbids = random.one_in(3);
        // Then requests are certain to be in all states.
        let blocks = random.one_in(3);
        if blocks {
            host.block();
        }
        let tries = random.within(10..60);
        for i in 0..tries {
            if forbids && i == tries / 2 {
                forbid(&machine, &host, blocks && is_busy(&host, &driver, &sent));
            }
            let n = random.within(0..COUNT.into()) as u16;
            let sector = u64::from(n) * PART as u64;
            if sent[usize::from(n)].is_some() {
                if driver.queue.used_index() != driver.queue.next_used {
                    end(&mut driver, &mut sent, &mut model);
                }
                continue;
            }
            let request = match random.within(0..8) {
                0..5 => Sent::Write(random.next() as u8),
                5..7 => Sent::Read,
                _ => Sent::Flush,
            };
            match request {
                Sent::Write(value) => driver.send(n, WRITE, sector, &[value; PART * 512]),
                Sent::Read => driver.receive(n, READ, sector, PART as u64 * 512),
                Sent::Flush => driver.send(n, FLUSH, 0, &[]),
            }
            sent[usize::from(n)] = Some(request);
        }
        let is_busy = blocks && !forbids && is_busy(&host, &driver, &sent);
        queue = driver.queue;
        let stopped = if is_busy {
            stop_during_io(&machine, &mut devices, || host.unblock())
        } else {
            host.unblock();
            devices.stop(TIMEOUT).unwrap()
        };
        let mut snapshot = Snapshot::of(&machine);
        machine.end();
        drop(stopped);
        let ring = snapshot.device().rings[0].clone().unwrap();
        let taken = ring.position.next_available;
        left[0] += usize::from(!ring.ended.is_empty());
        left[1] += usize::from(!ring.put_back.is_empty());
        left[2] += usize::from(taken != queue.next_available);
        let restored = snapshot.restore(&host.disk(options()));
        let waiting;
        Restored {
            machine,
            devices,
            waiting,
        } = restored.unwrap_or_else(|e| panic!("{round}: {e}"));
        waiting.resume_for_test();
        if forbids {
            machine.first().enable_pci();
        }
    }
    println!("ended, put back, not taken: {left:?} of 100 saves");
    assert!(left.iter().all(|&count| count > 0), "{left:?}");
    let mut driver = moved(queue, &machine);
    while sent.iter().any(Option::is_some) {
        end(&mut driver, &mut sent, &mut model);
    }
    assert!(host.content() == model, "the content differs");
}
