//! The disk, with a host whose I/O the test controls.

mod content;
mod flushes;
pub(crate) mod in_machine;
mod long;
mod long_in_vm;
pub(super) mod removal;
mod saved;

use std::collections::VecDeque;
use std::ops::Range;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::sync::{Condvar, OnceLock, PoisonError};

use super::super::blk::{Alignment, Disk, Storage};
use super::super::{DiskError, DiskOptions, WriteErrors};
use super::*;
use crate::devices::Health;
use crate::host_work::{HostWork, StopCompletion, StopResult, UnfinishedIo, WaitCause};
use crate::machine::FailedWrites;
use crate::pci::PciFunction as _;
use crate::virtio::thread::DeviceThread;
use crate::virtqueue::Random;

const SECTORS: u64 = 256;
const FLUSH_FEATURE: u64 = 1 << 9;

const READ: u32 = 0;
pub(crate) const WRITE: u32 = 1;
pub(crate) const FLUSH: u32 = 4;
const GET_ID: u32 = 8;
const DISCARD: u32 = 11;
const WRITE_ZEROES: u32 = 13;

pub(crate) const OK: u8 = 0;
pub(crate) const IO_ERROR: u8 = 1;
const UNSUPPORTED: u8 = 2;

/// What the host was asked to do, with the position and the length.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Call {
    Read(u64, u64),
    Write(u64, u64),
    Flush,
    Zero(u64, u64, Unmap),
    Discard(u64, u64),
}
pub(crate) type Unmap = bool;

pub(crate) struct Medium {
    /// The kernel's number of the last thread that made a call.
    thread: libc::pid_t,
    /// What a read returns.
    content: Vec<u8>,
    /// What is left after a power failure.
    durable: Vec<u8>,
    /// All calls that began to have an effect.
    pub(crate) calls: Vec<Call>,
    /// Calls that wait for `open`.
    pub(crate) blocked: usize,
    /// The calls that do not end yet.
    waits: fn(Call) -> bool,
    /// How many of them end anyway.
    passes: usize,
    /// The errors of the next calls, except for flushes. `None` for success.
    errors: VecDeque<Option<libc::c_int>>,
    pub(crate) flush_errors: VecDeque<libc::c_int>,
    /// The next flush does not return, because of a bug.
    pub(crate) flush_panics: bool,
    /// Error of every write until the operator removes the reason.
    pub(crate) full: bool,
    /// Most bytes for one call.
    longest: usize,
    writes: usize,
    /// The number of the write that never reaches the disk. The next flush that ends gets the
    /// error, and nobody else.
    loses: Option<usize>,
    has_news: bool,
    lost: Vec<Range<usize>>,
    can_zero: bool,
    /// The reads that recognize the content. They are not among the calls.
    pub(crate) content_reads: Vec<(u64, u64)>,
    /// Blocks of 4 KiB with a read error for them.
    pub(crate) bad_blocks: Vec<u64>,
    /// How long each of these reads takes.
    pub(crate) content_delay: Duration,
    /// None of them ends.
    pub(crate) content_hangs: bool,
}

/// The host. Its cache loses everything at a power failure that was not flushed.
pub(crate) struct FakeHost {
    medium: Mutex<Medium>,
    changed: Condvar,
    alignment: Alignment,
    /// What the device thread does after it has passed on a request.
    pub(crate) request_begun: OnceLock<Box<dyn Fn() + Send + Sync>>,
}

impl FakeHost {
    pub(crate) fn new(alignment: Alignment) -> Arc<Self> {
        let content: Vec<_> = (0..SECTORS * 512).map(|i| (i / 512 + i) as u8).collect();
        Arc::new(Self {
            medium: Mutex::new(Medium {
                thread: 0,
                durable: content.clone(),
                content,
                calls: Vec::new(),
                blocked: 0,
                waits: |_| false,
                passes: 0,
                errors: VecDeque::new(),
                flush_errors: VecDeque::new(),
                flush_panics: false,
                full: false,
                longest: usize::MAX,
                writes: 0,
                loses: None,
                has_news: false,
                lost: Vec::new(),
                can_zero: true,
                content_reads: Vec::new(),
                bad_blocks: Vec::new(),
                content_delay: Duration::ZERO,
                content_hangs: false,
            }),
            changed: Condvar::new(),
            alignment,
            request_begun: OnceLock::new(),
        })
    }

    pub(crate) fn lock(&self) -> std::sync::MutexGuard<'_, Medium> {
        // A test that fails with this lock must not cause more failures in the other threads.
        self.medium.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A copy, so that a comparison that fails does not hold the lock.
    pub(crate) fn content(&self) -> Vec<u8> {
        self.lock().content.clone()
    }

    pub(crate) fn durable(&self) -> Vec<u8> {
        self.lock().durable.clone()
    }

    pub(crate) fn disk(self: &Arc<Self>, options: DiskOptions) -> Disk {
        let file = File::open("/dev/null").unwrap().into();
        self.disk_with_file(file, options)
    }

    pub(crate) fn disk_with_file(self: &Arc<Self>, file: OwnedFd, options: DiskOptions) -> Disk {
        let storage = Arc::clone(self) as _;
        Disk::with_storage(file.into(), storage, SECTORS * 512, self.alignment, options).unwrap()
    }

    pub(crate) fn block(&self) {
        self.block_only(|_| true);
    }

    pub(crate) fn block_flushes(&self) {
        self.block_only(|call| call == Call::Flush);
    }

    pub(crate) fn unblock(&self) {
        self.lock().content_hangs = false;
        self.block_only(|_| false);
    }

    /// Lets one blocked call end.
    pub(crate) fn end_one(&self) {
        self.lock().passes += 1;
        self.changed.notify_all();
    }

    /// Lets all other calls end.
    fn block_only(&self, waits: fn(Call) -> bool) {
        self.lock().waits = waits;
        self.changed.notify_all();
    }

    pub(crate) fn calls(&self) -> Vec<Call> {
        std::mem::take(&mut self.lock().calls)
    }

    /// Waits until the call may have an effect.
    fn enter(&self, call: Call) -> io::Result<std::sync::MutexGuard<'_, Medium>> {
        let mut medium = self.lock();
        medium.blocked += 1;
        while (medium.waits)(call) {
            if let Some(left) = medium.passes.checked_sub(1) {
                medium.passes = left;
                break;
            }
            let result = self.changed.wait(medium);
            medium = result.unwrap_or_else(PoisonError::into_inner);
        }
        medium.blocked -= 1;
        // SAFETY: the call has no memory operand.
        medium.thread = unsafe { libc::gettid() };
        medium.calls.push(call);
        let writes = matches!(call, Call::Write(..) | Call::Zero(..));
        let error = if medium.full && writes {
            Some(libc::ENOSPC)
        } else if call == Call::Flush {
            medium.flush_errors.pop_front()
        } else {
            medium.errors.pop_front().flatten()
        };
        match error {
            Some(error) => Err(io::Error::from_raw_os_error(error)),
            None => Ok(medium),
        }
    }

    fn check_ranges(&self, ranges: &[libc::iovec], position: u64) -> u64 {
        let Alignment { memory, offset } = self.alignment;
        assert!(position.is_multiple_of(offset.into()));
        for range in ranges {
            assert!((range.iov_base as usize).is_multiple_of(memory as usize));
            assert!(range.iov_len.is_multiple_of(offset as usize));
        }
        ranges.iter().map(|r| r.iov_len as u64).sum()
    }
}

impl Storage for FakeHost {
    unsafe fn read(
        &self,
        _: BorrowedFd<'_>,
        ranges: &[libc::iovec],
        position: u64,
    ) -> io::Result<usize> {
        let len = self.check_ranges(ranges, position);
        let medium = self.enter(Call::Read(position, len))?;
        let mut data = medium.content.get(position as usize..).unwrap_or(&[]);
        data = &data[..data.len().min(medium.longest)];
        let mut count = 0;
        for range in ranges {
            let (now, later) = data.split_at(range.iov_len.min(data.len()));
            // SAFETY: the caller guarantees that the range is valid for writes.
            unsafe { std::ptr::copy(now.as_ptr(), range.iov_base.cast(), now.len()) };
            data = later;
            count += now.len();
        }
        Ok(count)
    }

    unsafe fn write(
        &self,
        _: BorrowedFd<'_>,
        ranges: &[libc::iovec],
        position: u64,
    ) -> io::Result<usize> {
        let len = self.check_ranges(ranges, position);
        let mut medium = self.enter(Call::Write(position, len))?;
        let mut data = Vec::new();
        for range in ranges {
            let start = data.len();
            data.resize(start + range.iov_len, 0);
            // SAFETY: the caller guarantees that the range is valid for reads.
            unsafe {
                std::ptr::copy(
                    range.iov_base.cast(),
                    data[start..].as_mut_ptr(),
                    range.iov_len,
                );
            }
        }
        data.truncate(medium.longest);
        let place = position as usize..position as usize + data.len();
        medium.content[place.clone()].copy_from_slice(&data);
        medium.writes += 1;
        if medium.loses == Some(medium.writes) {
            medium.lost.push(place);
            medium.has_news = true;
        }
        Ok(data.len())
    }

    fn flush(&self, _: BorrowedFd<'_>) -> io::Result<()> {
        // Not what is written while this waits.
        let mut content = self.lock().content.clone();
        let mut medium = self.enter(Call::Flush)?;
        assert!(
            !std::mem::take(&mut medium.flush_panics),
            "expected in a test"
        );
        for place in medium.lost.clone() {
            content[place.clone()].copy_from_slice(&medium.durable[place]);
        }
        medium.durable = content;
        if std::mem::take(&mut medium.has_news) {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        }
        Ok(())
    }

    fn zero(&self, _: BorrowedFd<'_>, position: u64, len: u64, unmap: bool) -> io::Result<bool> {
        let mut medium = self.enter(Call::Zero(position, len, unmap))?;
        if medium.can_zero {
            medium.content[position as usize..][..len as usize].fill(0);
        }
        Ok(medium.can_zero)
    }

    fn discard(&self, _: BorrowedFd<'_>, position: u64, len: u64) -> io::Result<bool> {
        let medium = self.enter(Call::Discard(position, len))?;
        Ok(medium.can_zero)
    }

    fn loses_discarded(&self) -> bool {
        true
    }

    fn read_content(&self, _: BorrowedFd<'_>, buffer: &mut [u8], position: u64) -> io::Result<()> {
        let mut medium = self.lock();
        let len = buffer.len() as u64;
        medium.content_reads.push((position, len));
        let delay = medium.content_delay;
        if !delay.is_zero() {
            drop(medium);
            std::thread::sleep(delay);
            medium = self.lock();
        }
        while medium.content_hangs {
            let result = self.changed.wait(medium);
            medium = result.unwrap_or_else(PoisonError::into_inner);
        }
        let blocks = position / 4096..(position + len).div_ceil(4096);
        if medium.bad_blocks.iter().any(|bad| blocks.contains(bad)) {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        }
        // A disk can be larger than what the host has.
        let start = medium.content.len().min(position as usize);
        let data = &medium.content[start..];
        let len = data.len().min(buffer.len());
        buffer[..len].copy_from_slice(&data[..len]);
        buffer[len..].fill(0);
        Ok(())
    }

    fn request_begun(&self) {
        if let Some(act) = self.request_begun.get() {
            act();
        }
    }
}

pub(crate) const DIRECT: Alignment = Alignment {
    memory: 512,
    offset: 512,
};

fn machine(disks: &[&Disk]) -> (Machine, Devices) {
    Machine::build(disks.iter().map(|&disk| -> Build {
        let disk = disk.clone();
        Box::new(move |host| {
            disk.connect(|description, create| VirtioPci::new(host, description, create))
        })
    }))
}

/// Lets blocked I/O end, also if the test fails. Otherwise the end of the test would wait.
pub(crate) fn unblock_at_the_end(host: &Arc<FakeHost>) -> impl Drop + use<> {
    let host = Arc::clone(host);
    OnDrop(move || host.unblock())
}

/// The fewest and the most threads that a disk can have. The tests that use up all of them do so
/// with both.
pub(crate) const THREAD_COUNTS: [usize; 2] = [
    *DiskOptions::IO_THREADS.start(),
    *DiskOptions::IO_THREADS.end(),
];

/// A driver whose requests have a number each, with 3 descriptors and 32 KiB of RAM. A request with
/// more descriptors uses those of the next number too.
struct Driver<'a> {
    device: Device<'a>,
    queue: DriverQueue,
}

impl<'a> Driver<'a> {
    /// More than the most threads, so that some have to wait.
    const COUNT: u16 = 85;
    const DESCRIPTORS: u16 = 3;
    const MAX_DATA: u64 = 0x6000;

    fn new(device: Device<'a>, features: u64) -> Self {
        Self {
            device,
            queue: device.start_with(VERSION_1 | features, 256),
        }
    }

    fn header(n: u16) -> u64 {
        0x20_0000 + u64::from(n) * 0x8000
    }
    fn status_at(n: u16) -> u64 {
        Self::header(n) + 0x800
    }
    fn data(n: u16) -> u64 {
        Self::header(n) + 0x1000
    }

    /// Offers a chain. Each part has an address, a length, and whether the device can write.
    fn offer(&mut self, n: u16, parts: &[(u64, u64, bool)]) {
        self.write_chain(n, parts);
        self.queue.offer(n * Self::DESCRIPTORS);
    }

    /// Changes a chain, also if it is offered already.
    fn write_chain(&self, n: u16, parts: &[(u64, u64, bool)]) {
        let first = n * Self::DESCRIPTORS;
        for (i, &(address, len, write)) in (first..).zip(parts) {
            let more = usize::from(i - first) + 1 < parts.len();
            let flags = u64::from(more) | u64::from(write) << 1 | u64::from(i + 1) << 16;
            let mut bytes = address.to_le_bytes().to_vec();
            bytes.extend((len | flags << 32).to_le_bytes());
            let place = self.queue.descriptors() + u64::from(i) * 16;
            self.queue.memory.guest_write(place, &bytes);
        }
    }

    fn write_header(&self, n: u16, kind: u32, sector: u64) {
        let memory = &self.queue.memory;
        let header = u128::from(kind) | u128::from(sector) << 64;
        memory.guest_write(Self::header(n), &header.to_le_bytes());
        // Neither success nor any other status.
        memory.guest_write(Self::status_at(n), &[0xaa; 2]);
    }

    /// Offers a request that writes `data`.
    fn send(&mut self, n: u16, kind: u32, sector: u64, data: &[u8]) {
        self.queue.memory.guest_write(Self::data(n), data);
        self.write_header(n, kind, sector);
        let (header, status) = ((Self::header(n), 16, false), (Self::status_at(n), 1, true));
        let data = (Self::data(n), data.len() as u64, false);
        if data.1 == 0 {
            self.offer(n, &[header, status]);
        } else {
            self.offer(n, &[header, data, status]);
        }
        self.device.notify(0);
    }

    /// Offers a request that reads.
    fn receive(&mut self, n: u16, kind: u32, sector: u64, len: u64) {
        self.queue
            .memory
            .guest_write(Self::data(n), &[0x55; Self::MAX_DATA as usize]);
        self.write_header(n, kind, sector);
        self.offer(
            n,
            &[
                (Self::header(n), 16, false),
                (Self::data(n), len, true),
                (Self::status_at(n), 1, true),
            ],
        );
        self.device.notify(0);
    }

    fn status(&self, n: u16) -> u8 {
        let mut status = [0; 2];
        let memory = &self.queue.memory;
        memory.read(Self::status_at(n), &mut status).unwrap();
        assert_eq!(status[1], 0xaa, "wrote more than the status");
        status[0]
    }

    fn content(&self, n: u16, len: usize) -> Vec<u8> {
        let mut data = vec![0; len];
        let memory = &self.queue.memory;
        memory.read(Self::data(n), &mut data).unwrap();
        data
    }

    /// Waits for the end of any request. Returns its number, status and length.
    #[track_caller]
    fn wait(&mut self) -> (u16, u8, u32) {
        let (head, len) = self.queue.wait_for_used();
        let n = head as u16 / Self::DESCRIPTORS;
        (n, self.status(n), len)
    }

    /// The status and the length of the only request.
    #[track_caller]
    fn result(&mut self) -> (u8, u32) {
        let (_, status, len) = self.wait();
        (status, len)
    }
}

/// The ranges of DISCARD and WRITE_ZEROES.
fn ranges(ranges: &[(u64, u32, u32)]) -> Vec<u8> {
    let bytes = ranges.iter().flat_map(|&(sector, count, flags)| {
        let numbers = u64::from(count) | u64::from(flags) << 32;
        [sector.to_le_bytes(), numbers.to_le_bytes()].concat()
    });
    bytes.collect()
}

pub(crate) fn options() -> DiskOptions {
    DiskOptions {
        write_errors: WriteErrors::Report,
        ..DiskOptions::default()
    }
}

/// The same with so many threads.
pub(crate) fn options_with(io_threads: usize) -> DiskOptions {
    DiskOptions {
        io_threads,
        ..options()
    }
}

#[test]
fn the_guest_sees_the_properties_of_the_disk() {
    let host = FakeHost::new(DIRECT);
    let base = 1 << 2 | 1 << 6 | 1 << 9 | 1 << 10;
    for (options, features, config) in [
        (DiskOptions::default(), base | 1 << 14, [512, 3, 8, 0]),
        (
            DiskOptions {
                logical_block: 4096,
                physical_block: 8192,
                optimal_io: 1 << 20,
                discard: true,
                ..DiskOptions::default()
            },
            base | 1 << 13 | 1 << 14,
            [4096, 1, 2, 256],
        ),
        (
            DiskOptions {
                read_only: true,
                discard: true,
                ..DiskOptions::default()
            },
            base | 1 << 5,
            [512, 3, 8, 0],
        ),
    ] {
        let disk = host.disk(options.clone());
        let (machine, _) = machine(&[&disk]);
        let device = machine.first();
        device.enable_pci();
        let id = device.config_read(0);
        assert_eq!(id, 0x1042_1af4);
        assert_eq!(device.config_read(8) >> 8, 0x01_0000);
        let offered = [0, 1].map(|half| {
            device.write32(common::DEVICE_FEATURE_SELECT, half);
            u64::from(device.read32(common::DEVICE_FEATURE))
        });
        let offered = offered[0] | offered[1] << 32;
        let queues = INDIRECT_DESCRIPTORS | EVENT_INDEX | VERSION_1;
        assert_eq!(offered, features | queues);
        let read32 = |offset| device.read32(pci::CONFIG + offset);
        assert_eq!((read32(0), read32(4)), (SECTORS as u32, 0));
        assert_eq!(read32(12), 254);
        let topology = read32(24);
        let seen = [read32(20), topology & 0xff, topology >> 16, read32(28)];
        assert_eq!(seen, config);
        let zeroes = [read32(48), read32(52), read32(56)];
        if options.read_only {
            assert_eq!(zeroes, [0; 3]);
        } else {
            // Without DISCARD, the space stays allocated.
            assert_eq!(zeroes, [1 << 17, 1, u32::from(options.discard)]);
        }
        let discard = [read32(36), read32(40), read32(44)];
        if features & 1 << 13 == 0 {
            assert_eq!(discard, [0; 3]);
        } else {
            assert_eq!(discard, [1 << 17, 16, 16]);
        }
    }
}

#[test]
fn valid_requests_reach_the_host() {
    let host = FakeHost::new(DIRECT);
    let disk = host.disk(DiskOptions {
        id: "12345678901234567890".into(),
        discard: true,
        ..options()
    });
    let (machine, _) = machine(&[&disk]);
    let mut driver = Driver::new(machine.first(), FLUSH_FEATURE);
    let original = host.lock().content.clone();

    driver.receive(0, READ, 3, 1024);
    assert_eq!(driver.result(), (OK, 1025));
    assert_eq!(driver.content(0, 1024), original[1536..2560]);
    assert_eq!(driver.content(0, 1025)[1024], 0x55);
    // The last sector, and nothing at the end.
    driver.receive(0, READ, SECTORS - 1, 512);
    assert_eq!(driver.result(), (OK, 513));
    driver.send(0, WRITE, SECTORS, &[]);
    assert_eq!(driver.result(), (OK, 1));
    host.calls();

    driver.send(0, WRITE, 4, &[7; 1024]);
    assert_eq!(driver.result(), (OK, 1));
    assert_eq!(host.content()[2048..3072], [7; 1024]);
    assert_eq!(host.content()[3072..], original[3072..]);
    driver.send(0, FLUSH, 0, &[]);
    assert_eq!(driver.result(), (OK, 1));
    driver.send(0, WRITE_ZEROES, 0, &ranges(&[(4, 1, 0)]));
    assert_eq!(driver.result(), (OK, 1));
    driver.send(0, WRITE_ZEROES, 0, &ranges(&[(5, 1, 1)]));
    assert_eq!(driver.result(), (OK, 1));
    assert_eq!(host.content()[2048..3072], [0; 1024]);
    driver.send(0, DISCARD, 0, &ranges(&[(8, 8, 0), (0, 0, 0), (32, 1, 0)]));
    assert_eq!(driver.result(), (OK, 1));
    assert_eq!(
        host.calls(),
        [
            Call::Write(2048, 1024),
            Call::Flush,
            Call::Zero(2048, 512, false),
            Call::Zero(2560, 512, true),
            Call::Discard(4096, 4096),
            Call::Discard(16384, 512),
        ]
    );

    driver.receive(0, GET_ID, 0, 20);
    assert_eq!(driver.result(), (OK, 21));
    assert_eq!(driver.content(0, 21), *b"12345678901234567890\x55");
    // A longer buffer has a gap before the status.
    driver.receive(0, GET_ID, 0, 30);
    assert_eq!(driver.result(), (OK, 20));
}

#[test]
fn wrong_requests_have_no_effect() {
    let host = FakeHost::new(DIRECT);
    let writable = host.disk(DiskOptions {
        discard: true,
        ..options()
    });
    let large = host.disk(DiskOptions {
        logical_block: 4096,
        discard: true,
        ..options()
    });
    let read_only = host.disk(DiskOptions {
        read_only: true,
        discard: true,
        ..options()
    });
    let plain = host.disk(options());
    let (machine, _) = machine(&[&writable, &large, &read_only, &plain]);
    const WRITABLE: usize = 0;
    const LARGE: usize = 1;
    const READ_ONLY: usize = 2;
    const PLAIN: usize = 3;
    let mut drivers = [0, 1, 2, 3].map(|i| Driver::new(machine.device(SLOT + i), 0));
    let sector = &[0; 512][..];
    for (driver, kind, position, data, status) in [
        (WRITABLE, WRITE, SECTORS, sector, IO_ERROR),
        (WRITABLE, WRITE, SECTORS - 1, &[0; 1024], IO_ERROR),
        (WRITABLE, WRITE, u64::MAX, sector, IO_ERROR),
        (WRITABLE, WRITE, 1 << 55, sector, IO_ERROR),
        (WRITABLE, WRITE, SECTORS + 1, &[], IO_ERROR),
        (WRITABLE, WRITE, 0, &[0; 511], IO_ERROR),
        (LARGE, WRITE, 1, &[0; 4096], IO_ERROR),
        (LARGE, WRITE, 8, sector, IO_ERROR),
        (LARGE, WRITE_ZEROES, 0, &ranges(&[(8, 1, 0)]), IO_ERROR),
        (READ_ONLY, WRITE, 0, sector, IO_ERROR),
        (READ_ONLY, DISCARD, 0, &ranges(&[(0, 1, 0)]), IO_ERROR),
        (READ_ONLY, WRITE_ZEROES, 0, &ranges(&[(0, 1, 0)]), IO_ERROR),
        (PLAIN, DISCARD, 0, &ranges(&[(0, 1, 0)]), UNSUPPORTED),
        (WRITABLE, 2, 0, sector, UNSUPPORTED),
        (WRITABLE, 14, 0, &ranges(&[(0, 1, 0)]), UNSUPPORTED),
        (WRITABLE, u32::MAX, 0, &[], UNSUPPORTED),
        (WRITABLE, DISCARD, 0, &ranges(&[(0, 1, 1)]), UNSUPPORTED),
        (
            WRITABLE,
            WRITE_ZEROES,
            0,
            &ranges(&[(0, 1, 2)]),
            UNSUPPORTED,
        ),
        (WRITABLE, DISCARD, 0, &[0; 17], IO_ERROR),
        (WRITABLE, WRITE_ZEROES, 0, &[0; 32], IO_ERROR),
        (WRITABLE, DISCARD, 0, &[0; 17 * 16], IO_ERROR),
        // The first range is not used either.
        (
            WRITABLE,
            DISCARD,
            0,
            &ranges(&[(0, 1, 0), (SECTORS, 1, 0)]),
            IO_ERROR,
        ),
        (
            WRITABLE,
            WRITE_ZEROES,
            0,
            &ranges(&[(0, u32::MAX, 0)]),
            IO_ERROR,
        ),
    ] {
        let driver = &mut drivers[driver];
        driver.send(0, kind, position, data);
        assert_eq!(driver.result(), (status, 1), "{kind} {position}");
    }
    let [mut writable, ..] = drivers;
    writable.receive(0, READ, SECTORS - 1, 1024);
    assert_eq!(writable.result(), (IO_ERROR, 0));
    assert_eq!(writable.content(0, 1024), [0x55; 1024]);
    // The header is too short, but the place for the status is known.
    writable.write_header(0, READ, 0);
    let (header, status) = (Driver::header(0), Driver::status_at(0));
    writable.offer(0, &[(header, 15, false), (status, 1, true)]);
    writable.device.notify(0);
    assert_eq!(writable.result(), (IO_ERROR, 1));
    assert_eq!(host.calls(), []);

    // Without that place, the device stops.
    writable.offer(0, &[(header, 16, false)]);
    writable.device.notify(0);
    let status = || writable.device.status();
    wait_until("the failure", || status() & NEEDS_RESET != 0);
    writable.device.reset();
    let mut driver = Driver::new(writable.device, 0);
    driver.receive(0, READ, 0, 512);
    assert_eq!(driver.result(), (OK, 513));
}

/// How the guest divides a request does not matter, and neither does where its memory is.
#[test]
fn any_layout_of_a_request_works() {
    let alignment = Alignment {
        memory: 4,
        offset: 512,
    };
    for alignment in [DIRECT, alignment] {
        let host = FakeHost::new(alignment);
        let disk = host.disk(options());
        let (machine, _) = machine(&[&disk]);
        let mut driver = Driver::new(machine.first(), 0);
        let memory = Arc::clone(&driver.queue.memory);
        let expected = host.lock().content[..2048].to_vec();
        let (header, data) = (Driver::header(0), Driver::data(0));
        for (first, second) in [(0, 512), (2, 512), (4, 1024), (1, 700), (0, 1)] {
            // The header and the first data share a descriptor. The status follows the data.
            let start = data + first;
            memory.guest_write(data, &[0x55; 0x3000]);
            driver.write_header(0, READ, 0);
            driver.offer(
                0,
                &[
                    (header, 16, false),
                    (start, second, true),
                    (data + 0x2000, 2048 - second + 1, true),
                ],
            );
            driver.device.notify(0);
            assert_eq!(driver.queue.wait_for_used(), (0, 2049));
            let mut read = vec![0; 2049];
            memory.read(start, &mut read[..second as usize]).unwrap();
            let rest = &mut read[second as usize..];
            memory.read(data + 0x2000, rest).unwrap();
            assert_eq!(read[..2048], expected);
            assert_eq!(read[2048], OK);

            let new: Vec<_> = (0..1024).map(|i| (i * 7 + first) as u8).collect();
            driver.write_header(0, WRITE, 8);
            let mut both = vec![0; 16];
            memory.read(header, &mut both).unwrap();
            both.extend(&new[..second.min(1023) as usize]);
            memory.guest_write(start, &both);
            memory.guest_write(data + 0x2001, &new[second.min(1023) as usize..]);
            driver.offer(
                0,
                &[
                    (start, 5, false),
                    (start + 5, both.len() as u64 - 5, false),
                    (data + 0x2001, 1024 - second.min(1023), false),
                    (Driver::status_at(0), 1, true),
                ],
            );
            driver.device.notify(0);
            assert_eq!(driver.result(), (OK, 1));
            assert_eq!(host.content()[4096..5120], new);
        }
    }
}

/// More than a buffer of the VMM, from memory that is not aligned.
#[test]
fn long_requests_are_complete() {
    for short in [false, true] {
        let host = FakeHost::new(DIRECT);
        {
            let mut medium = host.lock();
            medium.content = (0..4 << 20).map(|i| (i / 512 + i) as u8).collect();
            medium.durable = medium.content.clone();
            if short {
                medium.longest = 100_000;
            }
        }
        let file = File::open("/dev/null").unwrap().into();
        let storage = Arc::clone(&host) as _;
        let disk = Disk::with_storage(file, storage, 4 << 20, DIRECT, options()).unwrap();
        let (machine, _) = machine(&[&disk]);
        let mut driver = Driver::new(machine.first(), 0);
        const LEN: u64 = 1_400_832;
        for offset in [0, 1] {
            let start = Driver::data(8) + offset;
            driver.write_header(0, READ, 0);
            let parts = [
                (Driver::header(0), 16),
                (start, LEN),
                (Driver::status_at(0), 1),
            ];
            let [header, data, status] = parts;
            driver.offer(
                0,
                &[
                    (header.0, header.1, false),
                    (data.0, data.1, true),
                    (status.0, status.1, true),
                ],
            );
            driver.device.notify(0);
            assert_eq!(driver.result(), (OK, LEN as u32 + 1));
            let mut read = vec![0; LEN as usize];
            driver.queue.memory.read(start, &mut read).unwrap();
            assert!(read == host.content()[..LEN as usize]);
            driver.write_header(0, WRITE, 2048);
            driver.offer(
                0,
                &[
                    (header.0, header.1, false),
                    (data.0, data.1, false),
                    (status.0, status.1, true),
                ],
            );
            driver.device.notify(0);
            assert_eq!(driver.result(), (OK, 1));
            assert!(read == host.content()[1 << 20..][..LEN as usize]);
            host.lock().content[1 << 20..].fill(0);
        }
    }
}

/// The host does less than it was asked for (S-J4).
#[test]
fn short_transfers_continue_until_there_is_no_progress() {
    let host = FakeHost::new(DIRECT);
    let disk = host.disk(options());
    let (machine, _) = machine(&[&disk]);
    let mut driver = Driver::new(machine.first(), 0);
    host.lock().longest = 1000;
    driver.receive(0, READ, 0, 2048);
    assert_eq!(driver.result(), (OK, 2049));
    assert_eq!(driver.content(0, 2048), host.content()[..2048]);
    let calls = (0..4).map(|i| Call::Read(i * 512, 2048 - i * 512));
    assert_eq!(host.calls(), calls.collect::<Vec<_>>());
    driver.send(0, WRITE, 0, &[9; 2048]);
    assert_eq!(driver.result(), (OK, 1));
    assert_eq!(host.content()[..2048], [9; 2048]);
    host.lock().longest = 511;
    driver.receive(0, READ, 0, 512);
    assert_eq!(driver.result(), (IO_ERROR, 0));
    driver.send(0, WRITE, 0, &[1; 512]);
    assert_eq!(driver.result(), (IO_ERROR, 1));
    // The file has become shorter. The guest gets what there is.
    {
        let mut medium = host.lock();
        medium.longest = usize::MAX;
        medium.content.truncate(1100);
    }
    driver.receive(0, READ, 0, 2048);
    assert_eq!(driver.result(), (IO_ERROR, 1024));
    assert!(matches!(
        machine.next_event(),
        Event::DiskError { slot: PCI_SLOT, .. }
    ));
}

/// The threads use their buffers again. If the host returns less than it should, the rest of
/// the buffer must not reach the guest, because it is from another request.
#[test]
fn a_short_read_returns_nothing_of_other_requests() {
    for threads in THREAD_COUNTS {
        let host = FakeHost::new(DIRECT);
        let disk = host.disk(options_with(threads));
        let (machine, _) = machine(&[&disk]);
        let _unblock = unblock_at_the_end(&host);
        let mut driver = Driver::new(machine.first(), FLUSH_FEATURE);
        // The addresses are not aligned, so the threads need their buffers.
        let send = |driver: &mut Driver, n: u16, kind: u32| {
            driver.write_header(n, kind, 0);
            driver.offer(
                n,
                &[
                    (Driver::header(n), 16, false),
                    (Driver::data(n) + 1, 512, kind == READ),
                    (Driver::status_at(n), 1, true),
                ],
            );
            driver.device.notify(0);
        };
        let count = threads as u16;
        // Every thread has one of these at the same time.
        host.block();
        for n in 0..count {
            let secret = [0x55; 512];
            let memory = &driver.queue.memory;
            memory.write(Driver::data(n) + 1, &secret).unwrap();
            send(&mut driver, n, WRITE);
        }
        wait_until("all threads", || host.lock().blocked == threads);
        host.unblock();
        for _ in 0..count {
            assert_eq!(driver.wait().1, OK);
        }
        {
            let mut medium = host.lock();
            medium.content.fill(0x11);
            medium.longest = 100;
        }
        let memory = &driver.queue.memory;
        memory.write(Driver::data(0) + 1, &[0x22; 512]).unwrap();
        send(&mut driver, 0, READ);
        assert_eq!(driver.result().0, IO_ERROR);
        let mut data = [0; 512];
        let memory = &driver.queue.memory;
        memory.read(Driver::data(0) + 1, &mut data).unwrap();
        assert_eq!(data[..100], [0x11; 100]);
        assert_eq!(data[100..], [0x22; 412]);
    }
}

/// If the guest does not know flushes, each change is durable before its end (S-J3).
#[test]
fn changes_are_durable_at_once_without_flushes() {
    let host = FakeHost::new(DIRECT);
    let disk = host.disk(options());
    let (machine, _) = machine(&[&disk]);
    for features in [0, FLUSH_FEATURE, 0] {
        let durable = features == 0;
        let mut driver = Driver::new(machine.first(), features);
        driver.send(0, WRITE, 0, &[1; 512]);
        assert_eq!(driver.result(), (OK, 1));
        driver.send(0, WRITE_ZEROES, 0, &ranges(&[(1, 1, 0)]));
        assert_eq!(driver.result(), (OK, 1));
        host.lock().can_zero = false;
        driver.send(0, WRITE_ZEROES, 0, &ranges(&[(2, 200, 1)]));
        assert_eq!(driver.result(), (OK, 1));
        let mut medium = host.lock();
        medium.can_zero = true;
        assert_eq!(medium.content[512..][..201 * 512], [0; 201 * 512]);
        assert_eq!(medium.durable == medium.content, durable);
        let mut expected = vec![
            Call::Write(0, 512),
            Call::Zero(512, 512, false),
            // The space must stay allocated, although the guest allows to free it.
            Call::Zero(1024, 200 * 512, false),
            Call::Write(1024, 200 * 512),
        ];
        if durable {
            expected.insert(1, Call::Flush);
            expected.insert(3, Call::Flush);
            expected.push(Call::Flush);
        }
        assert_eq!(std::mem::take(&mut medium.calls), expected);
        medium.content.fill(0xee);
        drop(medium);
        driver.device.reset();
    }
}

/// A host that cannot zero must not be mistaken for success, and the guest learns that it
/// cannot discard.
#[test]
fn unsupported_operations_are_no_success() {
    let host = FakeHost::new(DIRECT);
    let disk = host.disk(DiskOptions {
        discard: true,
        ..options()
    });
    let (machine, _) = machine(&[&disk]);
    let mut driver = Driver::new(machine.first(), FLUSH_FEATURE);
    host.lock().can_zero = false;
    driver.send(0, DISCARD, 0, &ranges(&[(0, 8, 0)]));
    assert_eq!(driver.result(), (UNSUPPORTED, 1));
    driver.send(0, WRITE_ZEROES, 0, &ranges(&[(0, 8, 0)]));
    assert_eq!(driver.result(), (OK, 1));
    assert_eq!(host.content()[..4096], [0; 4096]);
}

impl Machine {
    #[track_caller]
    fn next_event(&self) -> Event {
        self.events.lock().unwrap().recv_timeout(TIMEOUT).unwrap()
    }
}

/// A failed flush means that earlier writes can be lost. It is never repeated, whoever asks
/// for it, and never waits (S-J3).
#[test]
fn a_failed_flush_reaches_the_guest() {
    for error in [libc::EIO, libc::ENOSPC, libc::EDQUOT, libc::EINTR] {
        let host = FakeHost::new(DIRECT);
        let disk = host.disk(DiskOptions::default());
        let (machine, _) = machine(&[&disk]);
        let mut driver = Driver::new(machine.first(), FLUSH_FEATURE);
        host.lock().flush_errors.push_back(error);
        driver.send(0, FLUSH, 0, &[]);
        assert_eq!(driver.result(), (IO_ERROR, 1));
        assert_eq!(host.calls(), [Call::Flush]);
        assert!(!disk.is_waiting());
        let event = machine.next_event();
        let expected = io::Error::from_raw_os_error(error);
        assert_eq!(
            event,
            Event::DiskError {
                slot: SLOT.into(),
                error: format!("cannot flush the disk: {expected}"),
            }
        );
        // The host would say that all is well now.
        driver.send(0, FLUSH, 0, &[]);
        assert_eq!(driver.result(), (IO_ERROR, 1));
        assert_eq!(host.calls(), []);
    }
}

#[test]
fn failed_writes_wait_for_the_operator() {
    let host = FakeHost::new(DIRECT);
    let disk = host.disk(DiskOptions::default());
    let (machine, mut devices) = machine(&[&disk]);
    for features in [0, FLUSH_FEATURE] {
        host.calls();
        let mut driver = Driver::new(machine.first(), features);
        assert!(!disk.retry(), "nothing waits");
        // The first part of the write succeeds.
        {
            let mut medium = host.lock();
            medium.longest = 512;
            medium.errors.extend([None, Some(libc::EIO)]);
        }
        driver.send(0, WRITE, 0, &[3; 1024]);
        wait_until("the failure", || disk.is_waiting());
        host.lock().longest = usize::MAX;
        // Before the failure, the device thread may have decided to take one more request. The
        // guest cannot tell that from a request that came earlier. The stop waits for the thread.
        drop(devices.stop(TIMEOUT).unwrap());
        // Nothing else begins, whatever the guest does.
        driver.send(1, FLUSH, 0, &[]);
        driver.receive(2, READ, 0, 512);
        std::thread::sleep(WATCH);
        assert_eq!(host.calls().len(), 2);
        assert_eq!(driver.queue.used_index(), 0);
        // The reason is still there.
        host.lock().full = true;
        assert!(disk.retry());
        wait_until("the second failure", || {
            disk.is_waiting() && host.lock().calls.contains(&Call::Write(0, 1024))
        });
        // The others may have ended.
        assert_eq!(driver.status(0), 0xaa);
        host.lock().full = false;
        assert!(disk.retry());
        // All of it is written again, and the guest sees one end for each request.
        let mut ends: Vec<_> = (0..3).map(|_| driver.wait()).collect();
        ends.sort_unstable();
        assert_eq!(ends, [(0, OK, 1), (1, OK, 1), (2, OK, 513)]);
        assert_eq!(host.content()[..1024], [3; 1024]);
        let write = Call::Write(0, 1024);
        assert_eq!(host.calls().iter().filter(|&&c| c == write).count(), 2);
        assert!(!disk.is_waiting());

        // The same for zeros.
        host.lock().errors.push_back(Some(libc::ENOSPC));
        driver.send(0, WRITE_ZEROES, 0, &ranges(&[(0, 2, 0)]));
        wait_until("the failure", || disk.is_waiting());
        assert_eq!(driver.queue.used_index(), 3);
        assert!(disk.retry());
        assert_eq!(driver.result(), (OK, 1));
        assert_eq!(host.content()[..1024], [0; 1024]);
        driver.device.reset();
    }
    let Event::DiskWaits {
        slot: PCI_SLOT,
        error,
        ..
    } = machine.next_event()
    else {
        panic!("no event");
    };
    assert!(error.starts_with("cannot write to the disk: "), "{error}");
}

/// A request that the guest sends before it knows the end of a write can overtake the write, also
/// if the write fails. The success of a flush then says nothing about the write, which has no
/// result yet.
#[test]
fn a_flush_does_not_hide_a_failed_write() {
    let host = FakeHost::new(DIRECT);
    let disk = host.disk(DiskOptions::default());
    let (machine, mut devices) = machine(&[&disk]);
    let _unblock = unblock_at_the_end(&host);
    for (value, features, flush_ends_first) in [
        (3, 0, true),
        (4, 0, false),
        (5, FLUSH_FEATURE, true),
        (6, FLUSH_FEATURE, false),
    ] {
        let mut driver = Driver::new(machine.first(), features);
        host.block();
        driver.send(0, WRITE, 0, &[value; 1024]);
        driver.send(1, FLUSH, 0, &[]);
        wait_until("both", || host.lock().blocked == 2);
        host.lock().errors.push_back(Some(libc::EIO));
        if flush_ends_first {
            host.block_only(|call| call != Call::Flush);
            assert_eq!(driver.wait(), (1, OK, 1));
            host.unblock();
            wait_until("the failure", || disk.is_waiting());
        } else {
            host.block_flushes();
            wait_until("the failure", || disk.is_waiting());
            host.unblock();
            assert_eq!(driver.wait(), (1, OK, 1));
        }
        drop(devices.stop(TIMEOUT).unwrap());
        let mut calls = [Call::Flush, Call::Write(0, 1024)];
        if !flush_ends_first {
            calls.reverse();
        }
        assert_eq!(host.calls(), calls);
        // The next one waits, as the write does.
        driver.send(1, FLUSH, 0, &[]);
        std::thread::sleep(WATCH);
        assert_eq!(host.calls(), []);
        assert_eq!((driver.queue.used_index(), driver.status(0)), (1, 0xaa));
        assert_ne!(host.content()[..1024], [value; 1024]);
        assert!(disk.retry());
        let mut ends = [driver.wait(), driver.wait()];
        ends.sort_unstable();
        assert_eq!(ends, [(0, OK, 1), (1, OK, 1)]);
        if features == FLUSH_FEATURE {
            driver.send(1, FLUSH, 0, &[]);
            assert_eq!(driver.result(), (OK, 1));
        }
        // Without flushes, the end of the write is the promise.
        assert_eq!(host.durable()[..1024], [value; 1024]);
        host.calls();
        driver.device.reset();
    }
}

/// As soon as the guest knows the end of a write, it can write to the same place again. No later
/// attempt brings the old data back.
#[test]
fn a_failed_write_is_not_repeated_after_its_end() {
    for threads in THREAD_COUNTS {
        // The new writes have other numbers, and then there is one more request.
        let count = threads.min(usize::from(Driver::COUNT) / 2) as u16;
        let host = FakeHost::new(DIRECT);
        let disk = host.disk(DiskOptions {
            write_errors: WriteErrors::Wait,
            ..options_with(threads)
        });
        let (machine, mut devices) = machine(&[&disk]);
        let _unblock = unblock_at_the_end(&host);
        for (turn, features) in (0..10_u8).zip([0, FLUSH_FEATURE].into_iter().cycle()) {
            let mut driver = Driver::new(machine.first(), features);
            let (old, new) = (2 * turn + 1, 2 * turn + 2);
            // All of them fail, and return to the queue in any order.
            host.block();
            for n in 0..count {
                driver.send(n, WRITE, n.into(), &[old; 512]);
            }
            wait_until("all threads", || host.lock().blocked == usize::from(count));
            host.lock().full = true;
            host.unblock();
            wait_until("the failure", || disk.is_waiting());
            drop(devices.stop(TIMEOUT).unwrap());
            assert_eq!(driver.queue.used_index(), 0);
            assert_eq!(host.calls().len(), usize::from(count));
            host.lock().full = false;
            assert!(disk.retry());
            for _ in 0..2 * count {
                let (n, status, _) = driver.wait();
                assert_eq!(status, OK, "{n}");
                if n < count {
                    driver.send(n + count, WRITE, n.into(), &[new; 512]);
                }
            }
            // Anything left in the queue would begin before this one. The stop waits for its end.
            assert!(!disk.retry());
            driver.receive(2 * count, READ, 0, 512);
            assert_eq!(driver.wait(), (2 * count, OK, 513));
            drop(devices.stop(TIMEOUT).unwrap());
            assert_eq!(driver.queue.used_index(), 2 * count + 1);
            let len = usize::from(count) * 512;
            assert_eq!(host.content()[..len], vec![new; len]);
            let calls = host.calls();
            let writes = calls.iter().filter(|call| matches!(call, Call::Write(..)));
            assert_eq!(writes.count(), 2 * usize::from(count));
            driver.device.reset();
        }
    }
}

/// The operator can remove each of these causes, and learns which one it is.
#[test]
fn the_cause_of_a_wait_is_reported() {
    for (code, expected) in [
        (libc::ENOSPC, WaitCause::NoSpace),
        (libc::EDQUOT, WaitCause::QuotaExceeded),
        (libc::EIO, WaitCause::IoError),
    ] {
        for kind in [WRITE, WRITE_ZEROES] {
            let host = FakeHost::new(DIRECT);
            let disk = host.disk(DiskOptions::default());
            let (machine, _) = machine(&[&disk]);
            let mut driver = Driver::new(machine.first(), FLUSH_FEATURE);
            host.lock().errors.push_back(Some(code));
            let data = ranges(&[(0, 1, 0); 32]);
            let len = if kind == WRITE { 512 } else { 16 };
            driver.send(0, kind, 0, &data[..len]);
            let error = io::Error::from_raw_os_error(code);
            assert_eq!(
                machine.next_event(),
                Event::DiskWaits {
                    slot: SLOT.into(),
                    cause: expected,
                    error: format!("cannot write to the disk: {error}"),
                }
            );
            assert_eq!(driver.queue.used_index(), 0);
            assert!(disk.retry());
            assert_eq!(driver.result(), (OK, 1));
        }
    }
}

/// The limit for events delays the second one, and then there is nothing to do any more.
#[test]
fn a_wait_that_is_over_is_not_reported_late() {
    let host = FakeHost::new(DIRECT);
    let disk = host.disk(DiskOptions::default());
    let (machine, _) = machine(&[&disk]);
    let mut driver = Driver::new(machine.first(), FLUSH_FEATURE);
    for turn in 0..2 {
        host.lock().errors.push_back(Some(libc::ENOSPC));
        driver.send(0, WRITE, 0, &[1; 512]);
        wait_until("the failure", || disk.is_waiting());
        if turn == 0 {
            let event = machine.next_event();
            assert!(matches!(event, Event::DiskWaits { .. }), "{event:?}");
        }
        assert!(disk.retry());
        assert_eq!(driver.result(), (OK, 1));
    }
    drop(driver);
    let no_events = mpsc::channel().1;
    let events = std::mem::replace(&mut *machine.events.lock().unwrap(), no_events);
    // This reports what the limit has delayed.
    machine.end();
    assert_eq!(events.try_recv().ok(), None);
}

/// Everything else is an error for the guest.
#[test]
fn other_errors_reach_the_guest() {
    let host = FakeHost::new(DIRECT);
    for (write_errors, error, kind) in [
        (WriteErrors::Report, libc::ENOSPC, WRITE),
        (WriteErrors::Report, libc::EDQUOT, WRITE),
        (WriteErrors::Report, libc::EIO, WRITE),
        (WriteErrors::Report, libc::EIO, WRITE_ZEROES),
        (WriteErrors::Wait, libc::EINVAL, WRITE),
        (WriteErrors::Wait, libc::EIO, READ),
        (WriteErrors::Wait, libc::EDQUOT, DISCARD),
        (WriteErrors::Wait, libc::EIO, DISCARD),
        (WriteErrors::Pause, libc::ENOSPC, DISCARD),
        (WriteErrors::Pause, libc::EIO, DISCARD),
    ] {
        let disk = host.disk(DiskOptions {
            write_errors,
            discard: true,
            ..DiskOptions::default()
        });
        let (machine, _) = machine(&[&disk]);
        let mut driver = Driver::new(machine.first(), FLUSH_FEATURE);
        host.lock().errors.push_back(Some(error));
        if kind == READ {
            driver.receive(0, kind, 0, 512);
            assert_eq!(driver.result(), (IO_ERROR, 0));
        } else {
            let data = ranges(&[(0, 1, 0); 32]);
            let len = if kind == WRITE { 512 } else { 16 };
            driver.send(0, kind, 0, &data[..len]);
            assert_eq!(driver.result(), (IO_ERROR, 1));
        }
        assert!(!disk.is_waiting());
        assert!(matches!(machine.next_event(), Event::DiskError { .. }));
        driver.receive(0, READ, 0, 512);
        assert_eq!(driver.result(), (OK, 513));
    }
}

/// The used length is only what the guest can read, whatever the host has written before.
#[test]
fn a_write_that_fails_later_has_no_length() {
    let host = FakeHost::new(DIRECT);
    for errors in [WriteErrors::Report, WriteErrors::Wait] {
        let disk = host.disk(DiskOptions {
            write_errors: errors,
            ..options()
        });
        let (machine, _) = machine(&[&disk]);
        let mut driver = Driver::new(machine.first(), FLUSH_FEATURE);
        // The status alone, and behind memory that the request leaves as it is.
        for rest in [0, 1024] {
            for (kind, len) in [(WRITE, 1024), (WRITE_ZEROES, 16)] {
                {
                    let mut medium = host.lock();
                    medium.longest = 512;
                    // The host has no operation for zeros, so these are written.
                    medium.can_zero = false;
                    if kind == WRITE_ZEROES {
                        medium.errors.push_back(None);
                    }
                    // Not one of the errors for which the disk waits.
                    medium.errors.extend([None, Some(libc::EINVAL)]);
                }
                let memory = &driver.queue.memory;
                memory.guest_write(Driver::data(0), &ranges(&[(0, 2, 0); 64]));
                driver.write_header(0, kind, 0);
                let mut parts = vec![(Driver::header(0), 16, false)];
                parts.push((Driver::data(0), len, false));
                if rest != 0 {
                    parts.push((Driver::data(1), rest, true));
                }
                parts.push((Driver::status_at(0), 1, true));
                driver.offer(0, &parts);
                driver.device.notify(0);
                // Only without a gap, the length has the status too.
                let used = u32::from(rest == 0);
                assert_eq!(driver.result(), (IO_ERROR, used), "{kind} {rest}");
                assert_eq!(host.lock().errors, []);
            }
        }
    }
}

/// Requests of the old queue never reach the disk after the reset (S-Q4).
#[test]
fn a_reset_waits_for_all_threads() {
    for threads in THREAD_COUNTS {
        let host = FakeHost::new(DIRECT);
        let disk = host.disk(options_with(threads));
        let (machine, _) = machine(&[&disk]);
        let _unblock = unblock_at_the_end(&host);
        let device = machine.first();
        let mut driver = Driver::new(device, FLUSH_FEATURE);
        host.block();
        for n in 0..threads as u16 + 8 {
            driver.send(n, WRITE, n.into(), &[1; 512]);
        }
        wait_until("all threads", || host.lock().blocked == threads);
        std::thread::scope(|scope| {
            let reset = scope.spawn(|| machine.first().reset());
            device.wait_for_reset_during_io();
            assert!(!reset.is_finished(), "did not wait");
            assert_eq!(host.calls(), []);
            host.unblock();
            reset.join().unwrap();
        });
        // Those that had begun, and no others.
        assert_eq!(host.calls().len(), threads);
        let mut driver = Driver::new(device, FLUSH_FEATURE);
        driver.send(0, WRITE, 0, &[2; 512]);
        assert_eq!(driver.result(), (OK, 1));
        device.reset();
        let medium = host.lock();
        assert_eq!(medium.calls, [Call::Write(0, 512)]);
        let begun = 512..threads * 512;
        assert_eq!(medium.content[begun.clone()], vec![1; begun.len()]);
        let later = &medium.content[begun.end..];
        assert_eq!(*later, medium.durable[begun.end..]);
    }
}

/// Whoever creates the next VM waits only for the requests that had begun, and nobody would know
/// about others. The guest does not learn about their ends either.
#[test]
fn a_vm_that_has_ended_begins_no_more_requests() {
    for threads in THREAD_COUNTS {
        let host = FakeHost::new(DIRECT);
        let _unblock = unblock_at_the_end(&host);
        let (machine, _devices) = machine(&[&host.disk(options_with(threads))]);
        let mut driver = Driver::new(machine.first(), FLUSH_FEATURE);
        host.block();
        for n in 0..threads as u16 + 4 {
            driver.send(n, WRITE, n.into(), &[1; 512]);
        }
        wait_until("all threads", || host.lock().blocked == threads);
        let device = &machine.functions[0];
        let mut work = HostWork::without_control();
        let io = work.wait_for_io(SLOT.into());
        device.vm_ended(&mut work.operations, io);
        assert!(!work.io[0].is_done());
        host.unblock();
        wait_until("the end of the I/O", || work.io[0].is_done());
        // The threads are free again. If a request could begin, it would do so here at the latest.
        device.run_for_test();
        wait_until("the other requests", || !device.io_for_test().has_io());
        assert_eq!(host.calls().len(), threads);
        assert_eq!(driver.queue.used_index(), 0);
    }
}

/// A save stops the devices and lets them continue on another thread than the one that ends the VM. So
/// a device can be told either after its end, and must not begin anything then.
#[test]
fn a_vm_that_has_ended_does_not_continue() {
    for is_stopped_first in [false, true] {
        let host = FakeHost::new(DIRECT);
        let (machine, _devices) = machine(&[&host.disk(options_with(THREAD_COUNTS[0]))]);
        let mut driver = Driver::new(machine.first(), FLUSH_FEATURE);
        let device = &machine.functions[0];
        let mut work = HostWork::without_control();
        let (sender, stopped) = mpsc::channel();
        let stop = || {
            device.stop(StopCompletion::new(SLOT.into(), sender.clone()));
            let result = stopped.recv_timeout(TIMEOUT).unwrap().1;
            assert_eq!(result, StopResult::Stopped);
        };
        if is_stopped_first {
            stop();
            driver.send(0, WRITE, 0, &[1; 512]);
        }
        let io = work.wait_for_io(SLOT.into());
        device.vm_ended(&mut work.operations, io);
        if !is_stopped_first {
            stop();
            driver.send(0, WRITE, 0, &[1; 512]);
        }
        device.resume(&mut work.operations);
        driver.send(1, WRITE, 1, &[1; 512]);
        // If a request could begin, it would do so here at the latest.
        device.run_for_test();
        assert!(!device.io_for_test().has_io());
        assert!(work.io.iter().all(UnfinishedIo::is_done));
        assert_eq!(host.calls(), []);
        assert_eq!(driver.queue.used_index(), 0);
    }
}

/// Any number of requests end, although only a few can be in progress.
#[test]
fn more_requests_than_threads_all_end() {
    for threads in THREAD_COUNTS {
        let host = FakeHost::new(DIRECT);
        let disk = host.disk(options_with(threads));
        let (machine, mut devices) = machine(&[&disk]);
        let mut driver = Driver::new(machine.first(), FLUSH_FEATURE);
        for turn in 0..20_u8 {
            for n in 0..Driver::COUNT {
                driver.send(n, WRITE, n.into(), &[turn.wrapping_add(n as u8); 512]);
            }
            // The device stops in the middle, and nothing is lost.
            drop(devices.stop(TIMEOUT).unwrap());
            let mut ends: Vec<_> = (0..Driver::COUNT).map(|_| driver.wait()).collect();
            ends.sort_unstable();
            let expected = (0..Driver::COUNT).map(|n| (n, OK, 1));
            assert_eq!(ends, expected.collect::<Vec<_>>());
            for n in 0..Driver::COUNT {
                let content = &host.lock().content[usize::from(n) * 512..][..512];
                assert_eq!(content, [turn.wrapping_add(n as u8); 512]);
            }
        }
        assert_eq!(host.calls().len(), 20 * usize::from(Driver::COUNT));
    }
}

/// A reset forgets the failed requests, and the disk works again.
#[test]
fn a_reset_ends_the_wait_for_the_operator() {
    let host = FakeHost::new(DIRECT);
    let disk = host.disk(DiskOptions {
        write_errors: WriteErrors::Pause,
        ..DiskOptions::default()
    });
    let (machine, mut devices) = machine(&[&disk]);
    let device = machine.first();
    let pausing = || {
        let writes = machine.pausing.failed_writes();
        assert_eq!(writes.unknown, []);
        (writes.waiting, writes.dropped)
    };
    let for_facts = devices.clone();
    // What the list of the reasons against a save gets.
    let failed_io = || {
        let facts = for_facts.facts().unwrap();
        facts
            .iter()
            .find(|f| f.slot == SLOT.into())
            .unwrap()
            .failed_io
    };
    let health = || {
        let all = for_facts.health().unwrap();
        all.into_iter()
            .find(|(slot, _)| *slot == SLOT.into())
            .unwrap()
            .1
    };
    let mut driver = Driver::new(device, FLUSH_FEATURE);
    assert_eq!(failed_io(), None);
    assert_eq!(health(), Health::Works);
    let before = Instant::now();
    host.lock().full = true;
    driver.send(0, WRITE, 0, &[1; 512]);
    wait_until("the failure", || disk.is_waiting());
    let since = failed_io();
    assert!(since.is_some_and(|since| (before..=Instant::now()).contains(&since)));
    let Health::Waits(error) = health() else {
        panic!("{:?}", health());
    };
    assert!(error.starts_with("cannot write to the disk: "), "{error}");
    // A stop does not end it, and does not wait for it.
    drop(devices.stop(TIMEOUT).unwrap());
    assert!(disk.is_waiting());
    assert_eq!(failed_io(), since);
    // Another attempt loses nothing.
    disk.retry();
    wait_until("the next failure", || disk.is_waiting());
    wait_until("the control side knows it", || pausing().0 == [PCI_SLOT]);
    assert_eq!(pausing(), (vec![PCI_SLOT], vec![]));
    device.reset();
    assert!(!disk.is_waiting());
    // Whoever ends the VM has to know that the write is lost.
    assert_eq!(pausing(), (vec![], vec![PCI_SLOT]));
    assert_eq!(failed_io(), None);
    assert_eq!(health(), Health::Works);
    let writes = host.calls().len();
    assert_eq!(writes, 2);
    // The disk has forgotten the old write: when the new one works, nothing is missing.
    let mut driver = Driver::new(device, FLUSH_FEATURE);
    driver.send(1, WRITE, 0, &[1; 512]);
    wait_until("another failure", || pausing().0 == [PCI_SLOT]);
    host.lock().full = false;
    machine.functions[0].retry_failed_io();
    assert_eq!(driver.wait(), (1, OK, 1));
    wait_until("the result", || !machine.pausing.is_trying());
    host.calls();
    driver.receive(0, READ, 0, 512);
    assert_eq!(driver.result(), (OK, 513));
    // A reset without failed requests loses nothing, and the disk that works now does not change
    // what was lost.
    device.reset();
    assert_eq!(pausing(), (vec![], vec![PCI_SLOT]));
    assert_eq!(host.calls(), [Call::Read(0, 512)]);
}

/// Whoever ends the VM can look at any time. The guest still waits for a write, or it has lost it.
#[test]
fn a_reset_never_shows_a_write_as_waiting_and_lost() {
    let host = FakeHost::new(DIRECT);
    let is_over = std::sync::atomic::AtomicBool::new(false);
    let see = |pausing: &PausingDisks| {
        while !is_over.load(Ordering::SeqCst) {
            let FailedWrites {
                waiting,
                unknown,
                dropped,
                removed,
            } = pausing.failed_writes();
            assert_eq!((unknown, removed), (vec![], vec![]));
            // In neither, nobody would learn that it is lost.
            assert_ne!(waiting.is_empty(), dropped.is_empty(), "{waiting:?}");
        }
    };
    for _ in 0..30 {
        let disk = host.disk(DiskOptions {
            write_errors: WriteErrors::Pause,
            ..DiskOptions::default()
        });
        let (machine, _) = machine(&[&disk]);
        host.lock().full = true;
        let mut driver = Driver::new(machine.first(), FLUSH_FEATURE);
        driver.send(0, WRITE, 0, &[1; 512]);
        wait_until("the failure", || !machine.pausing.slots().is_empty());
        is_over.store(false, Ordering::SeqCst);
        std::thread::scope(|scope| {
            let seen = scope.spawn(|| see(&machine.pausing));
            // Also if the assertion fails.
            let over = OnDrop(|| is_over.store(true, Ordering::SeqCst));
            machine.first().reset();
            drop(over);
            seen.join().unwrap();
        });
        let expected = FailedWrites {
            dropped: vec![PCI_SLOT],
            ..FailedWrites::default()
        };
        assert_eq!(machine.pausing.failed_writes(), expected);
    }
}

/// The same when another attempt begins: the result is not known then.
#[test]
fn another_attempt_always_shows_the_write() {
    let host = FakeHost::new(DIRECT);
    for by_disk in [false, true].repeat(15) {
        let disk = host.disk(DiskOptions {
            write_errors: WriteErrors::Pause,
            ..DiskOptions::default()
        });
        let (machine, _) = machine(&[&disk]);
        let _unblock = unblock_at_the_end(&host);
        host.lock().full = true;
        let mut driver = Driver::new(machine.first(), FLUSH_FEATURE);
        driver.send(0, WRITE, 0, &[1; 512]);
        wait_until("the failure", || !machine.pausing.slots().is_empty());
        host.lock().full = false;
        host.block_only(|call| matches!(call, Call::Write(..)));
        let is_over = std::sync::atomic::AtomicBool::new(false);
        let has_begun = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            let seen = scope.spawn(|| {
                has_begun.store(true, Ordering::SeqCst);
                while !is_over.load(Ordering::SeqCst) {
                    let writes = machine.pausing.failed_writes();
                    assert_ne!(writes.waiting.is_empty(), writes.unknown.is_empty());
                    assert_eq!(writes.dropped, []);
                }
            });
            // Also if the assertion fails.
            let over = OnDrop(|| is_over.store(true, Ordering::SeqCst));
            wait_until("the other thread", || has_begun.load(Ordering::SeqCst));
            if by_disk {
                assert!(disk.retry());
            } else {
                machine.functions[0].retry_failed_io();
            }
            drop(over);
            seen.join().unwrap();
        });
        assert_eq!(machine.pausing.failed_writes().unknown, [PCI_SLOT]);
        host.unblock();
        assert_eq!(driver.wait(), (0, OK, 1));
        assert_eq!(machine.pausing.failed_writes(), FailedWrites::default());
    }
}

/// Whoever tries the failed writes again wants to know whether all of them work. Other requests, and the
/// first one that works, do not tell that.
#[test]
fn another_attempt_lasts_until_all_failed_writes_have_a_result() {
    let host = FakeHost::new(DIRECT);
    let disk = host.disk(DiskOptions {
        write_errors: WriteErrors::Pause,
        ..DiskOptions::default()
    });
    let (machine, mut devices) = machine(&[&disk]);
    let _unblock = unblock_at_the_end(&host);
    let mut driver = Driver::new(machine.first(), FLUSH_FEATURE);
    let pausing = &machine.pausing;
    // Until both are back in the queue.
    let mut wait_for_failures = || {
        wait_until("a failure", || pausing.slots() == [PCI_SLOT]);
        drop(devices.stop(TIMEOUT).unwrap());
        assert!(!pausing.is_trying());
    };
    let retry = || {
        host.block_only(|call| matches!(call, Call::Write(..)));
        machine.functions[0].retry_failed_io();
        wait_until("both attempts", || host.lock().blocked == 2);
        assert_eq!(pausing.slots(), []);
        assert!(pausing.is_trying());
    };

    // Both have to begin before the first one fails.
    host.block();
    driver.send(0, WRITE, 0, &[1; 512]);
    driver.send(1, WRITE, 1, &[1; 512]);
    wait_until("both writes", || host.lock().blocked == 2);
    host.lock().full = true;
    host.unblock();
    wait_for_failures();

    retry();
    driver.receive(2, READ, 0, 512);
    assert_eq!(driver.wait(), (2, OK, 513));
    driver.send(3, FLUSH, 0, &[]);
    assert_eq!(driver.wait().1, OK);
    assert!(pausing.is_trying());
    host.unblock();
    wait_for_failures();

    retry();
    host.lock().full = false;
    host.end_one();
    assert_eq!(driver.wait().1, OK);
    assert!(pausing.is_trying());
    host.unblock();
    assert_eq!(driver.wait().1, OK);
    assert!(!pausing.is_trying());
    assert_eq!(pausing.slots(), []);
}

/// As many writes as there are threads can fail at the same time. Here, the one that has failed last is
/// also the last one without a result.
#[test]
fn every_failed_write_counts_until_its_result() {
    // More than a request can do without a look whether somebody waits.
    const LEN: usize = 8 << 20;
    const FIRST: u64 = SECTORS / 2;
    let is_last = |call| match call {
        Call::Write(position, _) | Call::Zero(position, ..) => position >= FIRST * 512,
        _ => false,
    };
    for (threads, is_reset) in THREAD_COUNTS
        .into_iter()
        .flat_map(|n| [(n, false), (n, true)])
    {
        let host = FakeHost::new(DIRECT);
        host.lock().content = vec![1; LEN];
        host.lock().can_zero = false;
        let options = DiskOptions {
            write_errors: WriteErrors::Pause,
            ..options_with(threads)
        };
        let file = File::open("/dev/null").unwrap().into();
        let storage = Arc::clone(&host) as _;
        let disk = Disk::with_storage(file, storage, LEN as u64, DIRECT, options).unwrap();
        let (machine, _) = machine(&[&disk]);
        let _unblock = unblock_at_the_end(&host);
        let device = machine.first();
        let io = machine.functions[0].io_for_test();
        let mut driver = Driver::new(device, FLUSH_FEATURE);

        // All have to begin before the first one fails.
        host.block();
        let last = threads as u16 - 1;
        for n in 0..last {
            driver.send(n, WRITE, n.into(), &[2; 512]);
        }
        let long = ranges(&[(FIRST, (LEN as u64 / 512 - FIRST) as u32, 0)]);
        driver.send(last, WRITE_ZEROES, 0, &long);
        wait_until("all writes", || host.lock().blocked == threads);
        host.lock().full = true;
        host.block_only(is_last);
        wait_until("the other failures", || io.io_count_for_test() == 1);
        host.unblock();
        wait_until("the last failure", || !io.has_io());

        let retry = || {
            host.lock().full = false;
            host.block_only(is_last);
            machine.functions[0].retry_failed_io();
            wait_until("the last one", || host.lock().blocked == 1);
        };
        retry();
        for _ in 0..last {
            assert_eq!(driver.wait().1, OK);
        }
        let only_last = || vec![SLOT.into()];
        let expected = FailedWrites {
            unknown: only_last(),
            ..FailedWrites::default()
        };
        assert_eq!(machine.pausing.failed_writes(), expected, "{threads}");
        if is_reset {
            std::thread::scope(|scope| {
                let reset = scope.spawn(|| machine.first().reset());
                device.wait_for_reset_during_io();
                host.unblock();
                reset.join().unwrap();
            });
            assert!(host.content().ends_with(&[1]), "it was written");
            let expected = FailedWrites {
                dropped: only_last(),
                ..FailedWrites::default()
            };
            assert_eq!(machine.pausing.failed_writes(), expected, "{threads}");
        } else {
            host.lock().full = true;
            host.unblock();
            wait_until("another failure", || !io.has_io());
            let expected = FailedWrites {
                waiting: only_last(),
                ..FailedWrites::default()
            };
            assert_eq!(machine.pausing.failed_writes(), expected, "{threads}");
            retry();
            host.unblock();
            assert_eq!(driver.wait(), (last, OK, 1));
            assert_eq!(machine.pausing.failed_writes(), FailedWrites::default());
        }
    }
}

/// A result is also an error for the guest, and a write that still needs a flush. A reset loses none of
/// them.
#[test]
fn another_attempt_ends_with_every_kind_of_result() {
    for write_errors in [WriteErrors::Pause, WriteErrors::Wait] {
        for (features, error, status) in [
            (FLUSH_FEATURE, None, OK),
            (0, None, OK),
            (FLUSH_FEATURE, Some(libc::EFBIG), IO_ERROR),
        ] {
            let host = FakeHost::new(DIRECT);
            let disk = host.disk(DiskOptions {
                write_errors,
                ..DiskOptions::default()
            });
            let (machine, _) = machine(&[&disk]);
            let _unblock = unblock_at_the_end(&host);
            let mut driver = Driver::new(machine.first(), features);
            host.lock().full = true;
            driver.send(0, WRITE, 0, &[1; 512]);
            wait_until("the failure", || disk.is_waiting());
            host.block_only(|call| matches!(call, Call::Write(..)));
            {
                let mut medium = host.lock();
                medium.full = false;
                medium.errors.push_back(error);
            }
            machine.functions[0].retry_failed_io();
            // Nobody asks for the others.
            let is_trying = write_errors == WriteErrors::Pause;
            assert_eq!(machine.pausing.is_trying(), is_trying);
            host.unblock();
            assert_eq!(driver.wait().1, status);
            let case = format!("{write_errors:?} {features} {error:?}");
            assert!(!machine.pausing.is_trying(), "{case}");
            machine.first().reset();
            let lists = machine.pausing.failed_writes();
            assert_eq!(lists, FailedWrites::default(), "{case}");
        }
    }
}

/// A guest that breaks the rules can change a request that waits. If it is too long then, it gets an
/// error, and the disk does not wait for it any more.
#[test]
fn a_failed_write_that_becomes_too_long_has_a_result() {
    const LEN: u64 = 32 << 20;
    let host = FakeHost::new(DIRECT);
    let disk = host.disk(DiskOptions {
        write_errors: WriteErrors::Pause,
        ..DiskOptions::default()
    });
    let (machine, _) = machine(&[&disk]);
    let mut driver = Driver::new(machine.first(), FLUSH_FEATURE);
    host.lock().full = true;
    driver.send(0, WRITE, 0, &[1; 512]);
    wait_until("the failure", || !machine.pausing.slots().is_empty());
    // The same RAM again and again, 4 GiB in all.
    let mut parts = vec![(1 << 20, LEN, false); ((4 << 30) / LEN) as usize];
    parts.insert(0, (Driver::header(0), 16, false));
    parts.push((Driver::status_at(0), 1, true));
    driver.write_chain(0, &parts);
    machine.functions[0].retry_failed_io();
    assert_eq!(driver.wait().1, IO_ERROR);
    assert_eq!(machine.pausing.failed_writes(), FailedWrites::default());
    machine.first().reset();
    assert_eq!(machine.pausing.failed_writes(), FailedWrites::default());
    // Only the first attempt.
    assert_eq!(host.calls().len(), 1);
}

/// The same if the guest puts another request into the place of the one that waits.
#[test]
fn a_request_that_replaces_a_failed_write_is_its_result() {
    let host = FakeHost::new(DIRECT);
    let disk = host.disk(DiskOptions {
        write_errors: WriteErrors::Pause,
        ..DiskOptions::default()
    });
    let (machine, _) = machine(&[&disk]);
    let mut driver = Driver::new(machine.first(), FLUSH_FEATURE);
    host.lock().full = true;
    driver.send(0, WRITE, 0, &[1; 512]);
    wait_until("the failure", || !machine.pausing.slots().is_empty());
    driver.write_header(1, FLUSH, 0);
    driver.write_chain(
        1,
        &[
            (Driver::header(1), 16, false),
            (Driver::status_at(1), 1, true),
        ],
    );
    let first_entry = driver.queue.available() + 4;
    driver
        .queue
        .memory
        .guest_store_u16(first_entry, Driver::DESCRIPTORS);
    machine.functions[0].retry_failed_io();
    assert_eq!(driver.wait(), (1, OK, 1));
    assert_eq!(machine.pausing.failed_writes(), FailedWrites::default());
    machine.first().reset();
    assert_eq!(machine.pausing.failed_writes(), FailedWrites::default());
}

/// The guest can reset the disk while the failed writes are being tried again. Those that are written
/// by then are not lost, but all others are, also if the disk has done something else since.
#[test]
fn a_reset_during_another_attempt_can_lose_writes() {
    // More than a request can do without a look whether somebody waits.
    const LEN: usize = 8 << 20;
    for (write_errors, is_long) in [
        (WriteErrors::Pause, true),
        (WriteErrors::Pause, false),
        // Nobody asks for these: such a VM does not end with a warning.
        (WriteErrors::Wait, true),
    ] {
        let host = FakeHost::new(DIRECT);
        host.lock().content = vec![1; LEN];
        host.lock().can_zero = false;
        let options = DiskOptions {
            write_errors,
            ..DiskOptions::default()
        };
        let file = File::open("/dev/null").unwrap().into();
        let storage = Arc::clone(&host) as _;
        let disk = Disk::with_storage(file, storage, LEN as u64, DIRECT, options).unwrap();
        let (machine, _) = machine(&[&disk]);
        let _unblock = unblock_at_the_end(&host);
        let device = machine.first();
        let mut driver = Driver::new(device, FLUSH_FEATURE);
        host.lock().full = true;
        let sectors = match is_long {
            true => LEN as u32 / 512,
            false => 8,
        };
        driver.send(0, WRITE_ZEROES, 0, &ranges(&[(0, sectors, 0)]));
        wait_until("the failure", || disk.is_waiting());
        host.block_only(|call| !matches!(call, Call::Read(..)));
        host.lock().full = false;
        // As the machine does it.
        machine.functions[0].retry_failed_io();
        wait_until("the next attempt", || host.lock().blocked == 1);
        // This one works, but says nothing about the other one.
        driver.receive(1, READ, 0, 512);
        assert_eq!(driver.wait(), (1, OK, 513));
        assert_eq!(machine.pausing.slots(), []);
        let expected = match write_errors {
            WriteErrors::Pause => vec![PCI_SLOT],
            _ => vec![],
        };
        assert_eq!(machine.pausing.failed_writes().unknown, expected);
        std::thread::scope(|scope| {
            let reset = scope.spawn(|| machine.first().reset());
            device.wait_for_reset_during_io();
            assert_eq!(machine.pausing.failed_writes().dropped, []);
            host.unblock();
            reset.join().unwrap();
        });
        let is_lost = host.content().ends_with(&[1]) && is_long;
        assert_eq!(is_lost, is_long, "the attempt was not interrupted");
        let expected = match write_errors {
            WriteErrors::Pause if is_lost => vec![PCI_SLOT],
            _ => vec![],
        };
        assert_eq!(machine.pausing.failed_writes().dropped, expected);
        assert!(!machine.pausing.is_trying());
        if !is_long {
            assert_eq!(host.content()[..4096], [0; 4096]);
        }
        // The next reset has nothing to lose.
        let mut driver = Driver::new(device, FLUSH_FEATURE);
        driver.receive(0, READ, 0, 512);
        assert_eq!(driver.result(), (OK, 513));
        device.reset();
        assert_eq!(machine.pausing.failed_writes().dropped, expected);
    }
}

/// The end of the VM does not wait for the host. The file, and with it the lock on it, stays
/// until the I/O has ended (S-J6, D-37).
#[test]
fn the_file_stays_locked_until_the_io_ends() {
    for threads in THREAD_COUNTS {
        let host = FakeHost::new(DIRECT);
        let _unblock = unblock_at_the_end(&host);
        let path = std::env::current_exe().unwrap();
        let directory = path.parent().unwrap();
        let path = directory.join(format!("lock-test-{}", std::process::id()));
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
        let disk = host.disk_with_file(file.into(), options_with(threads));
        let (machine, _) = machine(&[&disk]);
        let mut driver = Driver::new(machine.first(), 0);
        host.block();
        for n in 0..threads as u16 + 1 {
            driver.send(n, WRITE, 0, &[1; 512]);
        }
        wait_until("the I/O", || host.lock().blocked == threads);
        drop(driver);
        let (_, memory) = machine.end();
        drop(disk);
        assert!(!try_lock(&other), "the lock was lost");
        assert!(Arc::strong_count(&memory) > 1);
        host.unblock();
        wait_until("the end of the I/O", || try_lock(&other));
        wait_until("the RAM", || Arc::strong_count(&memory) == 1);
        let calls = host.calls();
        let writes = calls.iter().filter(|call| **call != Call::Flush);
        assert_eq!(writes.count(), threads);
    }
}

#[test]
fn the_disk_can_grow() {
    let host = FakeHost::new(DIRECT);
    let disk = host.disk(options());
    let (machine, mut devices) = machine(&[&disk]);
    let device = machine.first();
    let mut driver = Driver::new(device, 0);
    device.messages();
    let capacity = || device.read32(pci::CONFIG);
    driver.receive(0, READ, SECTORS, 512);
    assert_eq!(driver.result(), (IO_ERROR, 0));
    wait_until("an interrupt", || device.messages() == [0x41]);

    host.lock().content.resize((SECTORS as usize + 8) * 512, 7);
    let size = (SECTORS + 8) * 512;
    assert_eq!(disk.set_size(size).unwrap(), size);
    assert_eq!((disk.size(), capacity()), (size, SECTORS as u32 + 8));
    assert_eq!(device.messages(), [0x40]);
    driver.receive(0, READ, SECTORS, 512);
    assert_eq!(driver.result(), (OK, 513));
    wait_until("an interrupt", || device.messages() == [0x41]);
    // The same size is no change, and nothing else is possible.
    assert_eq!(disk.set_size(size).unwrap(), size);
    for wrong in [0, size - 512, size + 1] {
        let error = disk.set_size(wrong).unwrap_err();
        assert_eq!(
            matches!(error, DiskError::Shrunk { .. }),
            wrong == size - 512
        );
    }
    assert_eq!((disk.size(), device.messages()), (size, vec![]));

    // While the VM is stopped, the guest does not learn it.
    let stopped = devices.stop(TIMEOUT).unwrap();
    disk.set_size(size + 512).unwrap();
    assert_eq!(
        (capacity(), device.messages()),
        (SECTORS as u32 + 8, vec![])
    );
    drop(stopped);
    assert_eq!(
        (capacity(), device.messages()),
        (SECTORS as u32 + 9, vec![0x40])
    );
    // The next VM has the new size from the beginning.
    drop(driver);
    machine.end();
    let (machine, _) = self::machine(&[&disk]);
    machine.first().enable_pci();
    let capacity = machine.first().read32(pci::CONFIG);
    assert_eq!(capacity, SECTORS as u32 + 9);
}

/// The host loses its power while the guest writes. What was flushed is still there, and what
/// was written later is either old or new.
#[test]
fn flushed_data_survives_a_power_failure() {
    const BLOCKS: u64 = 16;
    let mut random = Random(0x5eed_cafe);
    for turn in 0..40 {
        let features = if turn % 4 == 0 { 0 } else { FLUSH_FEATURE };
        let host = FakeHost::new(DIRECT);
        {
            let mut medium = host.lock();
            medium.content.fill(0);
            medium.durable.fill(0);
        }
        let disk = host.disk(options());
        let (machine, _) = machine(&[&disk]);
        let mut driver = Driver::new(machine.first(), features);
        // The first value that must be there after a failure, and the last one that can be.
        let mut safe = [0_u8; BLOCKS as usize];
        let mut newest = safe;
        for value in 1..=8 {
            let block = random.within(0..BLOCKS);
            driver.send(0, WRITE, block, &[value; 512]);
            assert_eq!(driver.result(), (OK, 1));
            newest[block as usize] = value;
            if features == 0 {
                safe = newest;
            } else if random.one_in(3) {
                driver.send(0, FLUSH, 0, &[]);
                assert_eq!(driver.result(), (OK, 1));
                safe = newest;
            }
            let durable = host.lock().durable.clone();
            for (block, (&safe, &newest)) in safe.iter().zip(&newest).enumerate() {
                let found = durable[block * 512];
                assert!((safe..=newest).contains(&found), "{found}: {safe} {newest}");
            }
        }
    }
}

/// How many filters for system calls this thread has. The tests can already have some, for
/// example from a container.
fn filters(thread: libc::pid_t) -> u32 {
    let status = std::fs::read_to_string(format!("/proc/self/task/{thread}/status")).unwrap();
    let mut lines = status.lines();
    let count = lines.find_map(|line| line.strip_prefix("Seccomp_filters:"));
    count.unwrap().trim().parse().unwrap()
}

/// The threads that process requests of the guest (D-35).
#[test]
fn the_threads_are_restricted() {
    struct Recorder(Arc<std::sync::atomic::AtomicI32>);
    impl super::super::thread::Work for Recorder {
        fn run(&self) -> bool {
            // SAFETY: the call has no memory operand.
            self.0.store(unsafe { libc::gettid() }, Ordering::SeqCst);
            false
        }
    }
    // SAFETY: the call has no memory operand.
    let own = filters(unsafe { libc::gettid() });
    let number = Arc::default();
    let recorder = Recorder(Arc::clone(&number));
    let signal = Signal::new().unwrap();
    signal.send();
    let _thread = DeviceThread::start(Arc::new(recorder), signal, None, None).unwrap();
    wait_until("the device thread", || number.load(Ordering::SeqCst) != 0);
    assert_eq!(filters(number.load(Ordering::SeqCst)), own + 1);

    let host = FakeHost::new(DIRECT);
    let disk = host.disk(options());
    let (machine, _) = machine(&[&disk]);
    let mut driver = Driver::new(machine.first(), FLUSH_FEATURE);
    driver.send(0, FLUSH, 0, &[]);
    assert_eq!(driver.result(), (OK, 1));
    assert_eq!(filters(host.lock().thread), own + 1);
}

/// How fast a guest writes 4 KiB each to a real file, which is next to the test program. For
/// D-36.
#[test]
#[ignore = "only measures"]
fn speed_of_writes() {
    const SIZE: u64 = 64 << 20;
    const TIME: Duration = Duration::from_secs(5);
    let program = std::env::current_exe().unwrap();
    let mut open = File::options();
    open.read(true).write(true);
    open.custom_flags(libc::O_TMPFILE);
    let file = open.open(program.parent().unwrap()).unwrap();
    // Later writes do not have to allocate anything.
    file.write_all_at(&vec![1; SIZE as usize], 0).unwrap();
    file.sync_all().unwrap();
    open.custom_flags(libc::O_DIRECT);
    let path = format!("/proc/self/fd/{}", file.as_raw_fd());
    for features in [0, FLUSH_FEATURE] {
        for depth in [1, 8, 32] {
            let file = open.open(&path).unwrap().into();
            let disk = Disk::new(file, options()).unwrap();
            let (machine, _) = machine(&[&disk]);
            let mut driver = Driver::new(machine.first(), features);
            let mut random = Random(1);
            let mut sector = || random.within(0..SIZE / 4096) * 8;
            for n in 0..depth {
                driver.send(n, WRITE, sector(), &[7; 4096]);
            }
            let start = Instant::now();
            let mut count = 0;
            while start.elapsed() < TIME {
                // `wait` sleeps between its looks.
                while driver.queue.used_index() == driver.queue.next_used {
                    std::hint::spin_loop();
                }
                let (n, status, _) = driver.wait();
                assert_eq!(status, OK);
                count += 1;
                driver.send(n, WRITE, sector(), &[7; 4096]);
            }
            let speed = f64::from(count) / start.elapsed().as_secs_f64();
            println!("features {features:#x}, depth {depth}: {speed:.0} writes per second");
            for _ in 0..depth {
                driver.wait();
            }
        }
    }
}
